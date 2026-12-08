//! Functions the window can call.

use crate::browser;
use crate::manager::{AddRequest, Analysis, Manager, NetView, StateEvent};
use crate::media::{self, ToolStatus};
use crate::settings::Settings;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, LogicalPosition, LogicalSize, State};
use tauri_plugin_dialog::DialogExt;

type M<'a> = State<'a, Arc<Manager>>;

#[derive(Serialize)]
pub struct Init {
    settings: Settings,
    state: StateEvent,
    tools: Vec<ToolStatus>,
    version: String,
    platform: String,
}

#[tauri::command]
pub fn get_state(m: M) -> Init {
    Init {
        settings: m.settings.read().unwrap().clone(),
        state: m.snapshot(),
        tools: m.tool_status(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        platform: std::env::consts::OS.to_string(),
    }
}

#[tauri::command]
pub async fn save_settings(m: M<'_>, settings: Settings) -> Result<(), String> {
    let limit = settings.speed_limit_kbps;
    m.save_settings(settings);
    m.aria.set_limit(limit).await;
    m.emit_state();
    Ok(())
}

#[tauri::command]
pub async fn analyze(m: M<'_>, url: String) -> Result<Analysis, String> {
    m.analyze(&url).await
}

#[tauri::command]
pub fn add_download(m: M, req: AddRequest) -> Result<Vec<u64>, String> {
    let ids = m.inner().add(req)?;
    m.emit_state();
    Ok(ids)
}

#[tauri::command]
pub fn pause(m: M, id: u64) {
    m.inner().pause(id);
    m.emit_state();
}

#[tauri::command]
pub fn resume(m: M, id: u64) {
    m.inner().resume(id);
    m.emit_state();
}

#[tauri::command]
pub fn remove(m: M, id: u64, delete: bool) {
    m.inner().remove(id, delete);
    m.emit_state();
}

#[tauri::command]
pub fn pause_all(m: M) {
    m.inner().pause_all();
    m.emit_state();
}

#[tauri::command]
pub fn resume_all(m: M) {
    m.inner().resume_all();
    m.emit_state();
}

#[tauri::command]
pub fn clear_completed(m: M) {
    m.clear_completed();
    m.emit_state();
}

#[tauri::command]
pub fn open_item(m: M, id: u64, folder: bool) {
    m.open(id, folder);
}

#[tauri::command]
pub fn open_folder(m: M, path: Option<String>) {
    let p = path.filter(|p| !p.is_empty()).unwrap_or_else(|| m.settings.read().unwrap().download_dir.clone());
    let pb = PathBuf::from(&p);
    let _ = std::fs::create_dir_all(&pb);
    crate::util::open_path(&pb, false);
}

#[tauri::command]
pub async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    let r = tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_folder())
        .await
        .map_err(|e| e.to_string())?;
    Ok(r.map(|p| p.to_string()))
}

#[tauri::command]
pub async fn pick_torrent(app: AppHandle) -> Result<Option<String>, String> {
    let r = tauri::async_runtime::spawn_blocking(move || {
        app.dialog().file().add_filter("Torrent file", &["torrent"]).blocking_pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(r.map(|p| p.to_string()))
}

#[tauri::command]
pub fn refresh_networks(m: M) -> Vec<NetView> {
    m.refresh_networks();
    m.snapshot().networks
}

#[tauri::command]
pub async fn update_ytdlp(m: M<'_>) -> Result<String, String> {
    media::update_ytdlp(&m.tools).await
}

// ---------------------------------------------------------------- browser

#[tauri::command]
pub async fn browser_show(app: AppHandle, x: f64, y: f64, w: f64, h: f64) -> Result<(), String> {
    let web = browser::web(&app)?;
    web.set_position(LogicalPosition::new(x, y)).map_err(|e| e.to_string())?;
    web.set_size(LogicalSize::new(w.max(1.0), h.max(1.0))).map_err(|e| e.to_string())?;
    let _ = web.show();
    Ok(())
}

#[tauri::command]
pub async fn browser_hide(app: AppHandle) -> Result<(), String> {
    if let Some(web) = tauri::Manager::get_webview(&app, browser::WEB) {
        let _ = web.hide();
        let _ = web.set_position(LogicalPosition::new(-10000.0, -10000.0));
    }
    Ok(())
}

#[tauri::command]
pub async fn browser_go(app: AppHandle, m: M<'_>, input: String) -> Result<String, String> {
    let url = {
        let s = m.settings.read().unwrap();
        browser::to_url(&input, |q| s.search_url(q))
    };
    let parsed = tauri::Url::parse(&url).map_err(|_| "Not a valid address".to_string())?;
    browser::web(&app)?.navigate(parsed).map_err(|e| e.to_string())?;
    Ok(url)
}

#[tauri::command]
pub async fn browser_action(app: AppHandle, action: String) -> Result<(), String> {
    let web = browser::web(&app)?;
    match action.as_str() {
        "back" => web.eval("history.back()").map_err(|e| e.to_string()),
        "forward" => web.eval("history.forward()").map_err(|e| e.to_string()),
        "reload" => web.reload().map_err(|e| e.to_string()),
        "stop" => web.eval("window.stop()").map_err(|e| e.to_string()),
        _ => Ok(()),
    }
}

#[tauri::command]
pub async fn browser_url(app: AppHandle) -> Result<String, String> {
    Ok(browser::web(&app)?.url().map(|u| u.to_string()).unwrap_or_default())
}

#[tauri::command]
pub fn open_log(m: M) {
    let path = crate::util::log_path().unwrap_or_else(|| m.data_dir().join("netfuse.log"));
    if path.exists() {
        crate::util::open_path(&path, true);
    } else {
        crate::util::open_path(&m.data_dir(), false);
    }
}
