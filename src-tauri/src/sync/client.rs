//! The phone's side: finds the laptop on the Wi-Fi, pairs with it once, then keeps
//! the two in step in the background.

use std::collections::BTreeSet;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use super::engine;
use super::wire::{self, pake, Key};
use super::{SyncState, DATA_CHANGED, STATUS_CHANGED};
use crate::crypto::Vault;
use crate::db::{AppPaths, Db};
use crate::error::{AppError, AppResult};

/// How often the phone checks the laptop for changes while the app is open.
const POLL: Duration = Duration::from_secs(20);

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct PhoneCfg {
    pub hub_id: String,
    pub hub_name: String,
    pub host: String,
    pub port: u16,
    pub device_id: String,
    secret: String,
    /// The copy of the laptop's data this phone is working on.
    pub epoch: String,
    pub last_version: String,
    /// Files both devices had at the last sync.
    pub known_files: Vec<String>,
    pub last_sync: Option<String>,
    /// Don't send this phone's existing files on the first sync (it took the laptop's data).
    #[serde(default)]
    pub skip_upload_once: bool,
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PhoneStatus {
    pub paired: bool,
    pub hub_name: Option<String>,
    pub host: Option<String>,
    /// "idle", "syncing", "offline" (laptop not found) or "error".
    pub state: String,
    pub message: Option<String>,
    pub last_sync: Option<String>,
    pub pending: i64,
}

pub struct Phone {
    file: PathBuf,
    cfg: Mutex<Option<PhoneCfg>>,
    state: Mutex<(String, Option<String>)>,
    busy: Mutex<()>,
}

impl Phone {
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("sync-phone.json");
        let cfg = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok());
        Phone { file, cfg: Mutex::new(cfg), state: Mutex::new(("idle".into(), None)), busy: Mutex::new(()) }
    }

    pub fn is_paired(&self) -> bool {
        self.cfg.lock().map(|c| c.is_some()).unwrap_or(false)
    }

    pub fn epoch(&self) -> String {
        self.cfg.lock().ok().and_then(|c| c.as_ref().map(|c| c.epoch.clone())).unwrap_or_default()
    }

    fn get(&self) -> Option<PhoneCfg> {
        self.cfg.lock().ok().and_then(|c| c.clone())
    }

    fn set(&self, cfg: Option<PhoneCfg>) -> AppResult<()> {
        match &cfg {
            Some(c) => {
                let tmp = self.file.with_extension("json.tmp");
                std::fs::write(&tmp, serde_json::to_vec_pretty(c)?)?;
                std::fs::rename(tmp, &self.file)?;
            }
            None => {
                let _ = std::fs::remove_file(&self.file);
            }
        }
        *self.cfg.lock().map_err(|_| AppError::msg("lock"))? = cfg;
        Ok(())
    }

    fn set_state(&self, app: &AppHandle, state: &str, message: Option<String>) {
        if let Ok(mut s) = self.state.lock() {
            *s = (state.into(), message);
        }
        let _ = app.emit(STATUS_CHANGED, ());
    }

    pub fn status(&self, db: &Db) -> PhoneStatus {
        let cfg = self.get();
        let (state, message) = self.state.lock().map(|s| s.clone()).unwrap_or_default();
        PhoneStatus {
            paired: cfg.is_some(),
            hub_name: cfg.as_ref().map(|c| c.hub_name.clone()),
            host: cfg.as_ref().map(|c| c.host.clone()),
            state,
            message,
            last_sync: cfg.and_then(|c| c.last_sync),
            pending: db.conn().ok().and_then(|c| engine::outbox_len(&c).ok()).unwrap_or(0),
        }
    }
}

// ---- Network -----------------------------------------------------------------

/// This device's address on the local network.
pub fn local_ip() -> Option<IpAddr> {
    // Connecting a UDP socket sends nothing; it just picks the outgoing interface.
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("10.254.254.254:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

fn agent(read_secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(2500))
        .timeout_read(Duration::from_secs(read_secs))
        .timeout_write(Duration::from_secs(read_secs))
        .build()
}

fn read_body(resp: ureq::Response) -> AppResult<Vec<u8>> {
    let mut out = Vec::new();
    resp.into_reader().take(1 << 30).read_to_end(&mut out)?;
    Ok(out)
}

#[derive(Debug)]
enum NetErr {
    /// The laptop couldn't be reached.
    Offline,
    Other(AppError),
}

impl From<AppError> for NetErr {
    fn from(e: AppError) -> Self {
        NetErr::Other(e)
    }
}

fn post(base: &str, path: &str, device: &str, body: &[u8], read_secs: u64) -> Result<Vec<u8>, NetErr> {
    match agent(read_secs).post(&format!("{base}{path}")).set("x-device", device).send_bytes(body) {
        Ok(r) => Ok(read_body(r)?),
        Err(ureq::Error::Status(_, r)) => {
            let msg = r.into_string().unwrap_or_default();
            Err(NetErr::Other(AppError::msg(if msg.is_empty() { "The laptop refused the request".into() } else { msg })))
        }
        Err(_) => Err(NetErr::Offline),
    }
}

#[derive(Deserialize, Clone)]
struct Hello {
    app: String,
    hub: String,
    name: String,
    pairing: bool,
}

fn hello(base: &str) -> Option<Hello> {
    let r = agent(3).get(&format!("{base}/hello")).call().ok()?;
    let h: Hello = serde_json::from_slice(&read_body(r).ok()?).ok()?;
    (h.app == "studymed").then_some(h)
}

/// Looks for laptops running StudyMed on this Wi-Fi.
fn discover() -> Vec<(String, Hello)> {
    let mut candidates: Vec<IpAddr> = Vec::new();
    if let Some(IpAddr::V4(ip)) = local_ip() {
        let [a, b, c, _] = ip.octets();
        candidates.extend((1..=254u8).map(|d| IpAddr::V4(Ipv4Addr::new(a, b, c, d))).filter(|x| *x != IpAddr::V4(ip)));
    }
    // The Android emulator reaches the computer it runs on at 10.0.2.2.
    candidates.push(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)));
    let found = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for chunk in candidates.chunks(16) {
            let found = &found;
            s.spawn(move || {
                for ip in chunk {
                    for port in wire::PORT..wire::PORT + 2 {
                        let addr = SocketAddr::new(*ip, port);
                        if TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok() {
                            let base = format!("http://{addr}");
                            if let Some(h) = hello(&base) {
                                found.lock().unwrap().push((addr.to_string(), h));
                            }
                        }
                    }
                }
            });
        }
    });
    found.into_inner().unwrap_or_default()
}

fn base_of(host: &str) -> String {
    format!("http://{host}")
}

/// One sealed request to the paired laptop.
fn rpc(cfg: &PhoneCfg, name: &str, payload: &[u8], read_secs: u64) -> Result<Vec<u8>, NetErr> {
    let key: Key = wire::key_from(&wire::unb64(&cfg.secret)?)?;
    let body = wire::seal(&key, &format!("rpc/{name}"), payload)?;
    let reply = post(&base_of(&cfg.host), &format!("/rpc/{name}"), &cfg.device_id, &body, read_secs)?;
    Ok(wire::open(&key, &format!("rpc/{name}/reply"), &reply)?)
}

fn rpc_json(cfg: &PhoneCfg, name: &str, payload: &Value, read_secs: u64) -> Result<Value, NetErr> {
    let r = rpc(cfg, name, &serde_json::to_vec(payload).map_err(AppError::from)?, read_secs)?;
    Ok(serde_json::from_slice(&r).map_err(AppError::from)?)
}

// ---- Pairing -------------------------------------------------------------------

/// "laptop": this phone takes the laptop's data. "phone": the laptop takes this phone's.
pub fn pair(app: &AppHandle, pin: &str, keep: &str, host: Option<String>) -> AppResult<()> {
    let state = app.state::<SyncState>();
    let pin: String = pin.chars().filter(|c| c.is_ascii_digit()).collect();
    if pin.len() != 6 {
        return Err(AppError::msg("The PIN has 6 digits"));
    }
    let _busy = state.phone.busy.lock().map_err(|_| AppError::msg("lock"))?;
    state.phone.set_state(app, "syncing", Some("Looking for the laptop…".into()));
    let found: Vec<(String, Hello)> = match host.filter(|h| !h.trim().is_empty()) {
        Some(h) => {
            let h = if h.contains(':') { h.trim().to_string() } else { format!("{}:{}", h.trim(), wire::PORT) };
            hello(&base_of(&h)).map(|x| vec![(h, x)]).unwrap_or_default()
        }
        None => discover(),
    };
    let Some((host, hub)) = found.iter().find(|(_, h)| h.pairing).or(found.first()).cloned() else {
        state.phone.set_state(app, "error", None);
        return Err(AppError::msg(
            "Couldn't find the laptop. Check both are on the same Wi-Fi and StudyMed is open on the laptop with Pair a phone showing.",
        ));
    };
    let device_id = wire::b64(&wire::random::<9>()?).replace(['/', '+'], "x");
    let (start, msg) = pake::phone(&pin);
    let r1 = post(&base_of(&host), "/pair1", &device_id, &serde_json::to_vec(&json!({"device": device_id, "name": "Phone", "msg": wire::b64(&msg)}))?, 10)
        .map_err(net_msg)?;
    let r1: Value = serde_json::from_slice(&r1)?;
    let key = start.finish(&wire::unb64(r1["msg"].as_str().unwrap_or_default())?)?;
    let r2 = post(&base_of(&host), "/pair2", &device_id, &wire::seal(&key, "pair2", device_id.as_bytes())?, 10).map_err(net_msg)?;
    let r2: Value = serde_json::from_slice(&wire::open(&key, "pair2/reply", &r2)?)?;
    let secret = r2["secret"].as_str().ok_or_else(|| AppError::msg("pairing failed"))?.to_string();

    let paths = app.state::<AppPaths>();
    let db = app.state::<Db>();
    // A copy of this phone's data before anything replaces it.
    {
        let conn = db.conn()?;
        let dir = paths.data_dir.join("backups");
        std::fs::create_dir_all(&dir)?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        conn.execute("VACUUM INTO ?1", [dir.join(format!("studymed-before-sync-{stamp}.db")).to_string_lossy()])?;
        conn.execute("DELETE FROM sync_outbox", [])?;
    }
    let mut cfg = PhoneCfg { hub_id: hub.hub, hub_name: hub.name, host, port: wire::PORT, device_id, secret, skip_upload_once: keep != "phone", ..Default::default() };
    if keep == "phone" {
        for rel in engine::list_files(&paths.data_dir) {
            upload(&cfg, &paths.data_dir, &rel).map_err(net_msg)?;
            cfg.known_files.push(rel);
        }
        let bytes = {
            let conn = db.conn()?;
            engine::snapshot(&conn, &paths.data_dir.join("sync-outgoing.db"))?
        };
        rpc(&cfg, "replace", &bytes, 120).map_err(net_msg)?;
    }
    state.phone.set(Some(cfg))?;
    drop(_busy);
    sync_now(app).map(|_| ())
}

fn net_msg(e: NetErr) -> AppError {
    match e {
        NetErr::Offline => AppError::msg("Lost touch with the laptop. Check both are on the same Wi-Fi."),
        NetErr::Other(e) => e,
    }
}

/// Forget the laptop (and tell it, if it can be reached).
pub fn unpair(app: &AppHandle) -> AppResult<()> {
    let state = app.state::<SyncState>();
    let _busy = state.phone.busy.lock().map_err(|_| AppError::msg("lock"))?;
    if let Some(cfg) = state.phone.get() {
        let _ = rpc(&cfg, "unpair", b"{}", 5);
    }
    state.phone.set(None)?;
    app.state::<Db>().conn()?.execute("DELETE FROM sync_outbox", [])?;
    state.phone.set_state(app, "idle", None);
    Ok(())
}

// ---- Syncing -------------------------------------------------------------------

fn upload(cfg: &PhoneCfg, data_dir: &Path, rel: &str) -> Result<(), NetErr> {
    let p = crate::commands::files::resolve_in(data_dir, rel)?;
    let bytes = std::fs::read(p).map_err(AppError::from)?;
    rpc(cfg, "file_put", &wire::frame(&json!({"rel": rel}), &bytes)?, 120)?;
    Ok(())
}

/// Finds the laptop again if its address changed.
fn locate(app: &AppHandle, cfg: &mut PhoneCfg) -> Result<Value, NetErr> {
    match rpc_json(cfg, "status", &json!({}), 10) {
        Err(NetErr::Offline) => {}
        other => return other,
    }
    let found = discover();
    let Some((host, _)) = found.into_iter().find(|(_, h)| h.hub == cfg.hub_id) else { return Err(NetErr::Offline) };
    cfg.host = host;
    app.state::<SyncState>().phone.set(Some(cfg.clone()))?;
    rpc_json(cfg, "status", &json!({}), 10)
}

/// One round: send this phone's changes and files, then take the laptop's data if it changed.
/// Returns whether this phone's data changed.
pub fn sync_now(app: &AppHandle) -> AppResult<bool> {
    let state = app.state::<SyncState>();
    let Ok(_busy) = state.phone.busy.try_lock() else { return Ok(false) };
    let Some(mut cfg) = state.phone.get() else { return Ok(false) };
    state.phone.set_state(app, "syncing", None);
    let result = sync_round(app, &mut cfg);
    match &result {
        Ok(_) => {
            cfg.last_sync = Some(chrono::Local::now().format("%Y-%m-%dT%H:%M").to_string());
            let _ = state.phone.set(Some(cfg));
            state.phone.set_state(app, "idle", None);
        }
        Err(NetErr::Offline) => state.phone.set_state(app, "offline", Some("The laptop isn't reachable. Changes wait here until it is.".into())),
        Err(NetErr::Other(e)) => state.phone.set_state(app, "error", Some(e.to_string())),
    }
    result.map_err(net_msg)
}

fn sync_round(app: &AppHandle, cfg: &mut PhoneCfg) -> Result<bool, NetErr> {
    let state = app.state::<SyncState>();
    let db = app.state::<Db>();
    let paths = app.state::<AppPaths>();
    let status = locate(app, cfg)?;
    if status["schema"].as_u64() != Some(crate::db::SCHEMA_VERSION as u64) {
        return Err(NetErr::Other(AppError::msg("The laptop and phone run different StudyMed versions. Update both.")));
    }

    // 1. Files made on this phone since the last sync.
    let local: BTreeSet<String> = engine::list_files(&paths.data_dir).into_iter().collect();
    let mut known: BTreeSet<String> = cfg.known_files.iter().cloned().collect();
    if !cfg.skip_upload_once {
        for rel in local.difference(&known.clone()) {
            upload(cfg, &paths.data_dir, rel)?;
            known.insert(rel.clone());
        }
    }

    // 2. This phone's changes.
    let items = {
        let conn = db.conn()?;
        engine::outbox(&conn)?
    };
    let mut remount = false;
    if !items.is_empty() {
        let r = rpc_json(cfg, "push", &json!({"schema": crate::db::SCHEMA_VERSION, "items": items}), 120)?;
        let acked = r["acked"].as_i64().unwrap_or(0);
        // Something made here got a new id on the laptop: screens holding the old one reload.
        remount = r["remapped"].as_u64().unwrap_or(0) > 0;
        let conn = db.conn()?;
        engine::ack(&conn, acked)?;
    }

    // 3. The laptop's data, if anything changed.
    let version = status["version"].as_str().unwrap_or_default();
    if items.is_empty() && version == cfg.last_version {
        cfg.known_files = known.into_iter().collect();
        return Ok(false);
    }
    let snap = rpc(cfg, "snapshot", b"{}", 300)?;
    let (head, bytes) = wire::unframe(&snap)?;
    {
        let mut conn = db.conn()?;
        if engine::outbox_len(&conn)? > 0 {
            // Something changed here meanwhile: send it first, then fetch again.
            state.wake();
            return Ok(false);
        }
        engine::restore(&mut conn, bytes, &paths.data_dir.join("sync-incoming.db"))?;
    }
    app.state::<Vault>().lock();
    let new_version = head["version"].as_str().unwrap_or_default().to_string();
    cfg.epoch = new_version.clone();
    cfg.last_version = new_version;

    // 4. Files: fetch the laptop's new ones, drop the ones it deleted.
    let hub_files: BTreeSet<String> = head["files"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    for rel in hub_files.difference(&local) {
        let bytes = rpc_json_bytes(cfg, "file_get", &json!({"rel": rel}))?;
        let p = crate::commands::files::resolve_in(&paths.data_dir, rel)?;
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).map_err(AppError::from)?;
        }
        std::fs::write(p, bytes).map_err(AppError::from)?;
    }
    for rel in local.intersection(&known) {
        if !hub_files.contains(rel) {
            if let Ok(p) = crate::commands::files::resolve_in(&paths.data_dir, rel) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    cfg.known_files = hub_files.into_iter().collect();
    cfg.skip_upload_once = false;
    state.bump();
    let _ = app.emit(DATA_CHANGED, json!({"remount": remount}));
    let _ = app.emit(crate::scheduler::REMINDERS_CHANGED, ());
    Ok(true)
}

fn rpc_json_bytes(cfg: &PhoneCfg, name: &str, payload: &Value) -> Result<Vec<u8>, NetErr> {
    rpc(cfg, name, &serde_json::to_vec(payload).map_err(AppError::from)?, 120)
}

/// Syncs shortly after launch, soon after each change, and every 20 seconds.
pub fn spawn_loop(app: AppHandle) {
    std::thread::spawn(move || {
        // Let the reminder scheduler catch up first (it fires what came due while closed).
        std::thread::sleep(Duration::from_secs(8));
        loop {
            let state = app.state::<SyncState>();
            if state.phone.is_paired() {
                let _ = sync_now(&app);
            }
            if state.wait(POLL) {
                // A change was just made: wait a moment so a burst goes in one round.
                std::thread::sleep(Duration::from_millis(1200));
            }
        }
    });
}
