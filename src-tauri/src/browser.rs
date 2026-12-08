//! The main window and the built-in web browser.
//!
//! The window holds two webviews: "ui" (the app itself) and "web" (the web
//! page shown in the Browser tab). The UI tells Rust where the page area is,
//! and the web view is placed exactly there. Web pages have no access to the
//! app's commands. Downloads started on a page are caught and handed to NetFuse.

use crate::manager::Manager;
use serde_json::json;
use std::sync::Arc;
use tauri::webview::{DownloadEvent, NewWindowResponse, PageLoadEvent, WebviewBuilder};
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager as _, Webview, WebviewUrl};

pub const UI: &str = "ui";
pub const WEB: &str = "web";

pub fn create_main_window(app: &AppHandle) -> tauri::Result<()> {
    let window = tauri::window::WindowBuilder::new(app, "main")
        .title("NetFuse")
        .inner_size(1200.0, 780.0)
        .min_inner_size(900.0, 580.0)
        .center()
        .build()?;
    let scale = window.scale_factor()?;
    let size = window.inner_size()?.to_logical::<f64>(scale);
    window.add_child(
        WebviewBuilder::new(UI, WebviewUrl::App("index.html".into())).auto_resize(),
        LogicalPosition::new(0.0, 0.0),
        size,
    )?;
    Ok(())
}

/// File types that are downloads, not pages. Clicking such a link hands it to NetFuse right away.
const FILE_EXTS: &[&str] = &[
    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "tgz", "zst", "exe", "msi", "msix", "apk", "xapk", "iso", "img",
    "dmg", "pkg", "deb", "rpm", "appimage", "bin", "torrent", "mp4", "mkv", "avi", "mov", "wmv", "flv", "m4v",
    "mp3", "m4a", "flac", "wav", "aac", "ogg", "opus",
];

pub fn is_file_link(url: &tauri::Url) -> bool {
    if url.scheme() != "http" && url.scheme() != "https" {
        return false;
    }
    let last = url.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    match last.rsplit_once('.') {
        Some((_, ext)) => FILE_EXTS.contains(&ext.to_lowercase().as_str()),
        None => false,
    }
}

/// Address of the page currently shown (used as the Referer for caught downloads).
static CURRENT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn current_page() -> String {
    CURRENT.lock().map(|c| c.clone()).unwrap_or_default()
}

fn catching(app: &AppHandle) -> bool {
    app.state::<Arc<Manager>>().settings.read().unwrap().catch_browser_downloads
}

fn emit_download(app: &AppHandle, url: &str, referer: &str) {
    let _ = app.emit_to(UI, "browser-download", json!({"url": url, "referer": referer}));
}

fn emit_nav(app: &AppHandle, url: &str, loading: bool) {
    let _ = app.emit_to(UI, "browser-nav", json!({"url": url, "loading": loading}));
}

/// The web view, created the first time the Browser tab opens.
pub fn web(app: &AppHandle) -> Result<Webview, String> {
    if let Some(w) = app.get_webview(WEB) {
        return Ok(w);
    }
    let window = app.get_window("main").ok_or("main window missing")?;
    let home = {
        let m = app.state::<Arc<Manager>>();
        let s = m.settings.read().unwrap();
        s.home_page.clone()
    };
    let home_url = tauri::Url::parse(&home).or_else(|_| tauri::Url::parse("https://www.google.com")).map_err(|e| e.to_string())?;

    let a1 = app.clone();
    let a2 = app.clone();
    let a3 = app.clone();
    let a4 = app.clone();
    let a5 = app.clone();
    let builder = WebviewBuilder::new(WEB, WebviewUrl::External(home_url))
        .on_navigation(move |url| {
            if is_file_link(url) && catching(&a1) {
                emit_download(&a1, url.as_str(), &current_page());
                return false; // stay on the page; NetFuse downloads the file
            }
            emit_nav(&a1, url.as_str(), true);
            true
        })
        .on_page_load(move |_wv, payload| {
            let loading = matches!(payload.event(), PageLoadEvent::Started);
            if let Ok(mut c) = CURRENT.lock() {
                *c = payload.url().to_string();
            }
            emit_nav(&a2, payload.url().as_str(), loading);
        })
        .on_document_title_changed(move |_wv, title| {
            let _ = a3.emit_to(UI, "browser-title", json!({"title": title}));
        })
        .on_download(move |_wv, event| {
            if let DownloadEvent::Requested { url, .. } = event {
                let web_link = url.scheme() == "http" || url.scheme() == "https";
                if web_link && catching(&a4) {
                    emit_download(&a4, url.as_str(), &current_page());
                    return false; // NetFuse downloads it instead
                }
            }
            true
        })
        .on_new_window(move |url, _features| {
            // keep everything in one tab: open pop-ups in the same view
            if let Some(w) = a5.get_webview(WEB) {
                let _ = w.navigate(url);
            }
            NewWindowResponse::Deny
        });
    // On Linux the download handler only works on a web context of its own.
    #[cfg(target_os = "linux")]
    let builder = match app.path().app_data_dir() {
        Ok(d) => builder.data_directory(d.join("browser")),
        Err(_) => builder,
    };
    window
        .add_child(builder, LogicalPosition::new(-10000.0, -10000.0), LogicalSize::new(800.0, 600.0))
        .map_err(|e| e.to_string())
}

/// Turn what the user typed into a URL (or a search).
pub fn to_url(input: &str, search: impl Fn(&str) -> String) -> String {
    let t = input.trim();
    if t.contains("://") || t.starts_with("about:") {
        return t.to_string();
    }
    let looks_like_host = !t.contains(' ') && t.contains('.') && !t.ends_with('.') && !t.starts_with('.');
    if looks_like_host || t.starts_with("localhost") {
        return format!("https://{t}");
    }
    search(t)
}

#[cfg(test)]
mod tests {
    use super::{is_file_link, to_url};
    #[test]
    fn file_links() {
        let u = |s: &str| tauri::Url::parse(s).unwrap();
        assert!(is_file_link(&u("https://a.com/files/setup.EXE?x=1")));
        assert!(is_file_link(&u("http://a.com/movie.mp4")));
        assert!(!is_file_link(&u("https://a.com/watch?v=1")));
        assert!(!is_file_link(&u("https://a.com/page.html")));
        assert!(!is_file_link(&u("https://a.com/")));
    }
    #[test]
    fn urls() {
        let s = |q: &str| format!("S:{q}");
        assert_eq!(to_url("youtube.com", s), "https://youtube.com");
        assert_eq!(to_url("how to cook", s), "S:how to cook");
        assert_eq!(to_url("http://a.b/c", s), "http://a.b/c");
    }
}
