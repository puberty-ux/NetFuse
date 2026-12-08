// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser;
mod commands;
mod engine;
mod limiter;
mod manager;
mod media;
mod net;
mod settings;
mod torrent;
mod util;

use manager::Manager;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{Manager as _, RunEvent};

/// Where yt-dlp, ffmpeg, deno and aria2c live: next to the .exe (portable) or in the installed resources.
fn bin_dir(app: &tauri::App) -> PathBuf {
    let exe_bin = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("bin")));
    if let Some(b) = &exe_bin {
        if b.is_dir() {
            return b.clone();
        }
    }
    if let Ok(r) = app.path().resource_dir() {
        let b = r.join("bin");
        if b.is_dir() {
            return b;
        }
    }
    exe_bin.unwrap_or_else(|| PathBuf::from("bin"))
}

fn main() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let _ = std::fs::create_dir_all(&data_dir);
            util::init_log(&data_dir);
            util::log(format!("NetFuse {} started on {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS));
            let downloads = app
                .path()
                .download_dir()
                .or_else(|_| app.path().home_dir())
                .unwrap_or_else(|_| PathBuf::from("."));
            let manager = Manager::new(app.handle().clone(), data_dir, bin_dir(app), downloads);
            app.manage(manager.clone());
            manager.clone().start_ticker();
            manager.schedule();
            browser::create_main_window(app.handle())?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_state,
            commands::save_settings,
            commands::analyze,
            commands::add_download,
            commands::pause,
            commands::resume,
            commands::remove,
            commands::pause_all,
            commands::resume_all,
            commands::clear_completed,
            commands::open_item,
            commands::open_folder,
            commands::pick_folder,
            commands::pick_torrent,
            commands::refresh_networks,
            commands::update_ytdlp,
            commands::browser_show,
            commands::browser_hide,
            commands::browser_go,
            commands::browser_action,
            commands::browser_url,
            commands::open_log,
        ])
        .build(tauri::generate_context!())
        .expect("NetFuse failed to start");

    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            let m = handle.state::<Arc<Manager>>().inner().clone();
            tauri::async_runtime::block_on(async move { m.shutdown().await });
        }
    });
}
