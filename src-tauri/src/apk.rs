//! The phone app's self-update. The phone can't use Tauri's updater, so it reads the
//! latest GitHub release itself, downloads its APK and hands it to Android's package
//! installer (ApkUpdaterPlugin.kt does the Android side). Android only accepts an
//! update signed with the same key as the installed app.

use serde::Serialize;
use serde_json::{json, Value};
use tauri::AppHandle;

use crate::error::{AppError, AppResult};

/// The GitHub repository releases are published to (owner/name).
pub const REPO: &str = "fieldchar000/StudyMed";

#[cfg(target_os = "android")]
pub struct Apk(pub tauri::plugin::PluginHandle<tauri::Wry>);

#[cfg(target_os = "android")]
pub fn plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    use tauri::Manager;
    tauri::plugin::Builder::new("apk-updater")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.studymed.app", "ApkUpdaterPlugin")?;
            app.manage(Apk(handle));
            Ok(())
        })
        .build()
}

#[cfg(target_os = "android")]
fn call(app: &AppHandle, cmd: &str, payload: Value) -> AppResult<Value> {
    use tauri::Manager;
    app.state::<Apk>()
        .0
        .run_mobile_plugin::<Value>(cmd, payload)
        .map_err(|e| AppError::msg(e.to_string()))
}

#[cfg(not(target_os = "android"))]
fn call(_: &AppHandle, _: &str, _: Value) -> AppResult<Value> {
    Err(AppError::msg("This only works in the phone app"))
}

fn version_parts(v: &str) -> Vec<u64> {
    v.trim_start_matches('v').split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// Whether version `a` is later than `b`.
pub fn newer(a: &str, b: &str) -> bool {
    version_parts(a) > version_parts(b)
}

#[derive(Serialize)]
pub struct ApkRelease {
    version: String,
    url: String,
}

/// The newest release, if it is newer than this app and has a phone APK.
#[tauri::command(async)]
pub fn apk_update_check(app: AppHandle) -> AppResult<Option<ApkRelease>> {
    let r = call(&app, "fetch", json!({ "url": format!("https://api.github.com/repos/{REPO}/releases/latest") }))?;
    let release: Value = serde_json::from_str(r["text"].as_str().unwrap_or_default())?;
    let version = release["tag_name"].as_str().unwrap_or_default().trim_start_matches('v').to_string();
    let assets = release["assets"].as_array().cloned().unwrap_or_default();
    let url_of = |want: &dyn Fn(&str) -> bool| {
        assets.iter().find_map(|a| {
            let name = a["name"].as_str()?;
            want(name).then(|| a["browser_download_url"].as_str().map(String::from)).flatten()
        })
    };
    let url = url_of(&|n| n.ends_with("_android-arm64.apk")).or_else(|| url_of(&|n| n.ends_with(".apk")));
    let current = app.package_info().version.to_string();
    Ok(match url {
        Some(url) if newer(&version, &current) => Some(ApkRelease { version, url }),
        _ => None,
    })
}

/// Downloads the APK into the app's cache. Returns where it is.
#[tauri::command(async)]
pub fn apk_update_download(app: AppHandle, url: String) -> AppResult<String> {
    if !url.starts_with(&format!("https://github.com/{REPO}/releases/download/")) {
        return Err(AppError::msg("Updates only come from StudyMed's GitHub releases"));
    }
    let r = call(&app, "download", json!({ "url": url }))?;
    Ok(r["path"].as_str().unwrap_or_default().to_string())
}

/// Hands the downloaded APK to Android, which replaces this app with it.
#[tauri::command(async)]
pub fn apk_update_install(app: AppHandle, path: String) -> AppResult<()> {
    call(&app, "install", json!({ "path": path }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn compares_versions() {
        assert!(super::newer("0.9.10", "0.9.9"));
        assert!(super::newer("v1.0.0", "0.9.5"));
        assert!(!super::newer("0.9.5", "0.9.5"));
        assert!(!super::newer("0.9.4", "0.9.5"));
    }
}
