//! Settings → Sync.

use serde::Serialize;
use tauri::{AppHandle, State};

use super::{client, hub, Role, SyncState};
use crate::db::Db;
use crate::error::AppResult;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncInfo {
    role: Role,
    hub: Option<hub::HubInfo>,
    phone: Option<client::PhoneStatus>,
}

#[tauri::command]
pub fn sync_info(sync: State<'_, SyncState>, db: State<'_, Db>) -> SyncInfo {
    match sync.role {
        Role::Hub => SyncInfo { role: sync.role, hub: Some(sync.hub.info()), phone: None },
        Role::Phone => SyncInfo { role: sync.role, hub: None, phone: Some(sync.phone.status(&db)) },
    }
}

/// Laptop: show a PIN for pairing a phone (and start listening on the Wi-Fi).
#[tauri::command]
pub fn sync_pair_open(app: AppHandle, sync: State<'_, SyncState>) -> AppResult<hub::HubInfo> {
    hub::start(&app)?;
    sync.hub.open_pairing()?;
    Ok(sync.hub.info())
}

#[tauri::command]
pub fn sync_pair_close(sync: State<'_, SyncState>) {
    sync.hub.close_pairing();
}

/// Laptop: stop syncing with a phone.
#[tauri::command]
pub fn sync_forget(sync: State<'_, SyncState>, device_id: String) -> AppResult<()> {
    sync.hub.forget(&device_id)
}

/// Phone: pair with the laptop showing `pin`. `keep` is "laptop" or "phone": whose data both keep.
#[tauri::command(async)]
pub fn sync_connect(app: AppHandle, pin: String, keep: String, host: Option<String>) -> AppResult<()> {
    client::pair(&app, &pin, &keep, host)
}

/// Phone: sync now. Returns whether this phone's data changed.
#[tauri::command(async)]
pub fn sync_now(app: AppHandle) -> AppResult<bool> {
    client::sync_now(&app)
}

#[tauri::command(async)]
pub fn sync_disconnect(app: AppHandle) -> AppResult<()> {
    client::unpair(&app)
}
