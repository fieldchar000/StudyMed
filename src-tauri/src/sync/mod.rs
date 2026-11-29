//! Laptop ↔ phone sync over the home Wi-Fi.
//!
//! The laptop is the hub and holds the data both devices share. The phone records
//! every change it makes as an [`ops::Op`] in `sync_outbox`, with the ids of the rows
//! the change created. Whenever the two can reach each other, the phone sends those
//! changes; the laptop replays them through the same code (so its triggers derive the
//! same laurels, study logs and so on), turning the phone's new ids into its own, and
//! sends back a copy of its database, which becomes the phone's. Files under `files/`
//! are copied both ways. Nothing leaves the local network, and everything after
//! pairing is encrypted with a key only the two devices hold.

pub mod client;
pub mod commands;
pub mod engine;
pub mod hub;
pub mod ops;
pub mod wire;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use rusqlite::Connection;
use serde_json::Value;

use crate::db::Db;
use crate::error::{AppError, AppResult};
use ops::Op;

/// Sent to the webview when the data changed underneath it (applied from the other device).
pub const DATA_CHANGED: &str = "sync://data-changed";
/// Sent when sync's status changed (for Settings → Sync).
pub const STATUS_CHANGED: &str = "sync://status";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The laptop: holds the shared data and answers the phone.
    Hub,
    /// The phone: keeps a copy and sends its changes to the laptop.
    Phone,
}

pub struct SyncState {
    pub role: Role,
    pub data_dir: PathBuf,
    boot: String,
    counter: AtomicU64,
    pub hub: hub::Hub,
    pub phone: client::Phone,
    wake: (Mutex<bool>, Condvar),
}

impl SyncState {
    pub fn new(role: Role, data_dir: PathBuf) -> Self {
        let boot = wire::b64(&wire::random::<6>().unwrap_or_default()).replace(['/', '+', '='], "x");
        SyncState {
            role,
            hub: hub::Hub::load(&data_dir),
            phone: client::Phone::load(&data_dir),
            data_dir,
            boot,
            counter: AtomicU64::new(0),
            wake: (Mutex::new(false), Condvar::new()),
        }
    }

    /// Changes whenever the shared data does (the phone compares it to decide whether to fetch).
    pub fn version(&self) -> String {
        format!("{}-{}", self.boot, self.counter.load(Ordering::SeqCst))
    }

    pub fn bump(&self) {
        self.counter.fetch_add(1, Ordering::SeqCst);
    }

    fn recording(&self) -> bool {
        self.role == Role::Phone && self.phone.is_paired()
    }

    /// Asks the phone's sync loop to run soon.
    pub fn wake(&self) {
        if let Ok(mut w) = self.wake.0.lock() {
            *w = true;
            self.wake.1.notify_all();
        }
    }

    /// Waits up to `timeout` for [`wake`](Self::wake). Returns true if woken.
    pub fn wait(&self, timeout: Duration) -> bool {
        let Ok(guard) = self.wake.0.lock() else { return false };
        let Ok((mut g, _)) = self.wake.1.wait_timeout_while(guard, timeout, |w| !*w) else { return false };
        let woke = *g;
        *g = false;
        woke
    }

    /// Makes one change to the data. On a paired phone the change is also kept for the laptop.
    pub fn run(&self, db: &Db, op: Op) -> AppResult<Value> {
        let record = self.recording() && op.syncs();
        let out = {
            let conn = db.conn()?;
            let tx = conn.unchecked_transaction()?;
            let before = if record { Some(ops::max_ids(&tx, &ops::row_tables(&tx)?)?) } else { None };
            let out = op.exec(&tx, &self.data_dir)?;
            if let Some(b) = before {
                let created = ops::created_since(&tx, &b)?;
                engine::record(&tx, &self.phone.epoch(), &op, &created)?;
            }
            tx.commit()?;
            out
        };
        self.bump();
        if record {
            self.wake();
        }
        Ok(out)
    }

    /// For the vault's commands, which write encrypted rows only this device can make:
    /// the rows they change travel as they are.
    pub fn run_raw<T>(&self, db: &Db, f: impl FnOnce(&Connection) -> AppResult<T>) -> AppResult<T> {
        let record = self.recording();
        let out = {
            let conn = db.conn()?;
            let tx = conn.unchecked_transaction()?;
            let before = if record {
                let mut snaps = Vec::new();
                for t in ops::VAULT_TABLES {
                    snaps.push((*t, ops::table_rows(&tx, t)?));
                }
                Some((snaps, ops::max_ids(&tx, &ops::row_tables(&tx)?)?))
            } else {
                None
            };
            let out = f(&tx)?;
            if let Some((snaps, ids)) = before {
                let mut changes = Vec::new();
                for (t, old) in &snaps {
                    changes.extend(ops::raw_diff(t, old, &ops::table_rows(&tx, t)?));
                }
                if !changes.is_empty() {
                    let created = ops::created_since(&tx, &ids)?;
                    engine::record(&tx, &self.phone.epoch(), &Op::Raw { changes }, &created)?;
                }
            }
            tx.commit()?;
            out
        };
        self.bump();
        if record {
            self.wake();
        }
        Ok(out)
    }

    /// The vault's password can only change on the laptop while paired: the phone may
    /// not hold every entry the laptop has, and they all need re-encrypting together.
    pub fn check_can_rekey(&self) -> AppResult<()> {
        if self.recording() {
            return Err(AppError::msg("Change the master password on the laptop. The phone picks it up when it next syncs."));
        }
        Ok(())
    }
}

/// Starts whatever this device runs in the background for sync.
pub fn spawn(app: tauri::AppHandle) {
    use tauri::Manager;
    let state = app.state::<SyncState>();
    match state.role {
        Role::Hub => hub::start_if_paired(&app),
        Role::Phone => client::spawn_loop(app.clone()),
    }
}
