//! The laptop's side: a small HTTP server on the local network that pairs phones and
//! answers their sync requests. It only starts once pairing is opened or a phone is
//! paired, so Windows asks about the firewall only when sync is actually used.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use super::engine::{self, OutItem};
use super::wire::{self, pake, Key};
use super::{SyncState, DATA_CHANGED, STATUS_CHANGED};
use crate::db::{AppPaths, Db};
use crate::error::{AppError, AppResult};

const PAIRING_MINUTES: i64 = 5;
const PAIRING_TRIES: u32 = 5;
const MAX_BODY: u64 = 1 << 30;

#[derive(Clone, Serialize, Deserialize)]
pub struct Peer {
    pub device_id: String,
    pub name: String,
    secret: String,
    pub paired_at: String,
    #[serde(default)]
    pub last_seen: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    id: String,
    peers: Vec<Peer>,
}

struct Pairing {
    pin: String,
    expires_ms: i64,
    tries: u32,
    pending: HashMap<String, (Key, String)>,
}

pub struct Hub {
    file: PathBuf,
    pub id: String,
    pub name: String,
    peers: Mutex<Vec<Peer>>,
    pairing: Mutex<Option<Pairing>>,
    running: AtomicBool,
    pub port: Mutex<Option<u16>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubInfo {
    pub name: String,
    pub address: Option<String>,
    pub port: Option<u16>,
    pub pin: Option<String>,
    pub pin_expires_ms: Option<i64>,
    pub phones: Vec<PhoneInfo>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneInfo {
    pub device_id: String,
    pub name: String,
    pub paired_at: String,
    pub last_seen: Option<String>,
}

fn now_text() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M").to_string()
}

impl Hub {
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("sync-hub.json");
        let mut saved: Saved = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        if saved.id.is_empty() {
            saved.id = wire::b64(&wire::random::<9>().unwrap_or_default());
        }
        let name = std::env::var("COMPUTERNAME").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "Laptop".into());
        Hub {
            file,
            id: saved.id,
            name,
            peers: Mutex::new(saved.peers),
            pairing: Mutex::new(None),
            running: AtomicBool::new(false),
            port: Mutex::new(None),
        }
    }

    fn save(&self) -> AppResult<()> {
        let peers = self.peers.lock().map_err(|_| AppError::msg("lock"))?.clone();
        let saved = Saved { id: self.id.clone(), peers };
        let tmp = self.file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&saved)?)?;
        std::fs::rename(tmp, &self.file)?;
        Ok(())
    }

    pub fn has_peers(&self) -> bool {
        self.peers.lock().map(|p| !p.is_empty()).unwrap_or(false)
    }

    fn peer_key(&self, device: &str) -> Option<Key> {
        let peers = self.peers.lock().ok()?;
        let p = peers.iter().find(|p| p.device_id == device)?;
        wire::key_from(&wire::unb64(&p.secret).ok()?).ok()
    }

    fn seen(&self, device: &str) {
        if let Ok(mut peers) = self.peers.lock() {
            if let Some(p) = peers.iter_mut().find(|p| p.device_id == device) {
                p.last_seen = Some(now_text());
            }
        }
        let _ = self.save();
    }

    pub fn info(&self) -> HubInfo {
        let pairing = self.pairing.lock().ok();
        let open = pairing.as_ref().and_then(|p| p.as_ref()).filter(|p| p.expires_ms > wire::now_ms());
        HubInfo {
            name: self.name.clone(),
            address: super::client::local_ip().map(|ip| ip.to_string()),
            port: self.port.lock().ok().and_then(|p| *p),
            pin: open.map(|p| p.pin.clone()),
            pin_expires_ms: open.map(|p| p.expires_ms),
            phones: self
                .peers
                .lock()
                .map(|ps| {
                    ps.iter()
                        .map(|p| PhoneInfo { device_id: p.device_id.clone(), name: p.name.clone(), paired_at: p.paired_at.clone(), last_seen: p.last_seen.clone() })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Shows a new 6-digit PIN for five minutes.
    pub fn open_pairing(&self) -> AppResult<()> {
        let r = wire::random::<4>()?;
        let pin = format!("{:06}", u32::from_be_bytes(r) % 1_000_000);
        *self.pairing.lock().map_err(|_| AppError::msg("lock"))? =
            Some(Pairing { pin, expires_ms: wire::now_ms() + PAIRING_MINUTES * 60_000, tries: 0, pending: HashMap::new() });
        Ok(())
    }

    pub fn close_pairing(&self) {
        if let Ok(mut p) = self.pairing.lock() {
            *p = None;
        }
    }

    pub fn forget(&self, device: &str) -> AppResult<()> {
        self.peers.lock().map_err(|_| AppError::msg("lock"))?.retain(|p| p.device_id != device);
        self.save()
    }
}

/// Starts the server if a phone is already paired.
pub fn start_if_paired(app: &AppHandle) {
    if app.state::<SyncState>().hub.has_peers() {
        let _ = start(app);
    }
}

/// Listens on the local network (first free port from 47863).
pub fn start(app: &AppHandle) -> AppResult<()> {
    let state = app.state::<SyncState>();
    if state.hub.running.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    // Development builds can listen on this PC only (no firewall prompt while testing).
    let host = match std::env::var("STUDYMED_SYNC_BIND") {
        Ok(h) if cfg!(debug_assertions) => h,
        _ => "0.0.0.0".to_string(),
    };
    let mut server = None;
    for port in wire::PORT..wire::PORT + 5 {
        if let Ok(s) = tiny_http::Server::http((host.as_str(), port)) {
            server = Some((s, port));
            break;
        }
    }
    let Some((server, port)) = server else {
        state.hub.running.store(false, Ordering::SeqCst);
        return Err(AppError::msg("Couldn't open a network port for sync"));
    };
    if let Ok(mut p) = state.hub.port.lock() {
        *p = Some(port);
    }
    let app = app.clone();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let app = app.clone();
            std::thread::spawn(move || handle(&app, req));
        }
    });
    Ok(())
}

fn handle(app: &AppHandle, mut req: tiny_http::Request) {
    let url = req.url().to_string();
    let device = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("x-device"))
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();
    let mut body = Vec::new();
    let read = req.as_reader().take(MAX_BODY).read_to_end(&mut body);
    let result = match read {
        Ok(_) => route(app, &url, &device, &body),
        Err(e) => Err(AppError::msg(e.to_string())),
    };
    let resp = match result {
        Ok(bytes) => tiny_http::Response::from_data(bytes).with_status_code(200),
        Err(e) => tiny_http::Response::from_data(e.to_string().into_bytes()).with_status_code(400),
    };
    let _ = req.respond(resp);
}

fn route(app: &AppHandle, url: &str, device: &str, body: &[u8]) -> AppResult<Vec<u8>> {
    let state = app.state::<SyncState>();
    let hub = &state.hub;
    match url {
        "/hello" => {
            let pairing = hub.pairing.lock().ok().and_then(|p| p.as_ref().map(|p| p.expires_ms > wire::now_ms())).unwrap_or(false);
            Ok(serde_json::to_vec(&json!({"app": "studymed", "hub": hub.id, "name": hub.name, "pairing": pairing}))?)
        }
        "/pair1" => {
            #[derive(Deserialize)]
            struct P1 {
                device: String,
                name: String,
                msg: String,
            }
            let p: P1 = serde_json::from_slice(body)?;
            let mut guard = hub.pairing.lock().map_err(|_| AppError::msg("lock"))?;
            let pairing = guard
                .as_mut()
                .filter(|p| p.expires_ms > wire::now_ms())
                .ok_or_else(|| AppError::msg("Pairing isn't open on the laptop. Open Settings → Sync there and choose Pair a phone."))?;
            if pairing.tries >= PAIRING_TRIES {
                *guard = None;
                return Err(AppError::msg("Too many wrong PINs. Start pairing again on the laptop."));
            }
            pairing.tries += 1;
            let (start, msg) = pake::laptop(&pairing.pin);
            let key = start.finish(&wire::unb64(&p.msg)?)?;
            pairing.pending.insert(p.device.clone(), (key, p.name));
            Ok(serde_json::to_vec(&json!({"msg": wire::b64(&msg), "hub": hub.id, "name": hub.name}))?)
        }
        "/pair2" => {
            let (key, name) = {
                let guard = hub.pairing.lock().map_err(|_| AppError::msg("lock"))?;
                guard
                    .as_ref()
                    .and_then(|p| p.pending.get(device).cloned())
                    .ok_or_else(|| AppError::msg("Pairing isn't open on the laptop"))?
            };
            wire::open(&key, "pair2", body).map_err(|_| AppError::msg("That PIN isn't right. Check the PIN on the laptop and try again."))?;
            let secret = wire::random::<32>()?;
            {
                let mut peers = hub.peers.lock().map_err(|_| AppError::msg("lock"))?;
                peers.retain(|p| p.device_id != device);
                peers.push(Peer { device_id: device.to_string(), name, secret: wire::b64(&secret), paired_at: now_text(), last_seen: Some(now_text()) });
            }
            hub.save()?;
            hub.close_pairing();
            let _ = app.emit(STATUS_CHANGED, ());
            wire::seal(&key, "pair2/reply", &serde_json::to_vec(&json!({"secret": wire::b64(&secret)}))?)
        }
        _ if url.starts_with("/rpc/") => {
            let name = &url[5..];
            let key = hub.peer_key(device).ok_or_else(|| AppError::msg("This phone isn't paired with this laptop any more. Pair it again."))?;
            let payload = wire::open(&key, &format!("rpc/{name}"), body)?;
            hub.seen(device);
            let reply = rpc(app, &state, device, name, &payload)?;
            wire::seal(&key, &format!("rpc/{name}/reply"), &reply)
        }
        _ => Err(AppError::msg("not found")),
    }
}

fn rpc(app: &AppHandle, state: &SyncState, device: &str, name: &str, payload: &[u8]) -> AppResult<Vec<u8>> {
    let db = app.state::<Db>();
    let paths = app.state::<AppPaths>();
    let schema = crate::db::SCHEMA_VERSION;
    match name {
        "status" => Ok(serde_json::to_vec(&json!({"version": state.version(), "schema": schema, "name": state.hub.name}))?),
        "push" => {
            #[derive(Deserialize)]
            struct Push {
                schema: usize,
                items: Vec<OutItem>,
            }
            let p: Push = serde_json::from_slice(payload)?;
            if p.schema != schema {
                return Err(AppError::msg("The laptop and phone run different StudyMed versions. Update both."));
            }
            let result = {
                let conn = db.conn()?;
                engine::apply_push(&conn, &paths.data_dir, device, &p.items)?
            };
            state.bump();
            let _ = app.emit(DATA_CHANGED, ());
            let _ = app.emit(crate::scheduler::REMINDERS_CHANGED, ());
            Ok(serde_json::to_vec(&json!({"acked": result.acked, "skipped": result.skipped, "remapped": result.remapped.len(), "version": state.version()}))?)
        }
        "snapshot" => {
            let (bytes, version) = {
                let conn = db.conn()?;
                (engine::snapshot(&conn, &paths.data_dir.join("sync-outgoing.db"))?, state.version())
            };
            let files = engine::list_files(&paths.data_dir);
            wire::frame(&json!({"version": version, "files": files}), &bytes)
        }
        "file_get" => {
            let rel: String = serde_json::from_slice::<Value>(payload)?["rel"].as_str().unwrap_or_default().to_string();
            let p = crate::commands::files::resolve_in(&paths.data_dir, &rel)?;
            Ok(std::fs::read(p)?)
        }
        "file_put" => {
            let (h, bytes) = wire::unframe(payload)?;
            let rel = h["rel"].as_str().unwrap_or_default();
            let p = crate::commands::files::resolve_in(&paths.data_dir, rel)?;
            if !rel.starts_with("files/") {
                return Err(AppError::msg("invalid stored path"));
            }
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            if !p.exists() {
                std::fs::write(p, bytes)?;
            }
            Ok(b"{}".to_vec())
        }
        "replace" => {
            // First pairing, "keep the phone's data": the laptop takes the phone's copy.
            engine::check_db_bytes(payload)?;
            {
                let mut conn = db.conn()?;
                let dir = paths.data_dir.join("backups");
                std::fs::create_dir_all(&dir)?;
                let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
                conn.execute("VACUUM INTO ?1", [dir.join(format!("studymed-before-phone-data-{stamp}.db")).to_string_lossy()])?;
                let tmp = paths.data_dir.join("sync-incoming.db");
                std::fs::write(&tmp, payload)?;
                let r = conn.restore(rusqlite::MAIN_DB, &tmp, None::<fn(rusqlite::backup::Progress)>);
                let _ = std::fs::remove_file(&tmp);
                r?;
                conn.execute_batch("PRAGMA foreign_keys = ON; DELETE FROM sync_outbox; DELETE FROM sync_idmap; DELETE FROM sync_applied;")?;
                crate::db::migrate(&mut conn)?;
            }
            state.bump();
            let _ = app.emit(DATA_CHANGED, ());
            let _ = app.emit(crate::scheduler::REMINDERS_CHANGED, ());
            Ok(b"{}".to_vec())
        }
        "unpair" => {
            state.hub.forget(device)?;
            let _ = app.emit(STATUS_CHANGED, ());
            Ok(b"{}".to_vec())
        }
        _ => Err(AppError::msg("unknown request")),
    }
}
