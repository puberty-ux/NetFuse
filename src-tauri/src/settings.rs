//! User settings, saved as settings.json in the app's data folder.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    // downloads
    pub download_dir: String,
    pub sort_into_folders: bool,
    pub max_active: usize,
    /// parallel streams on each network; 0 = automatic
    pub streams_per_network: usize,
    /// whole-app speed limit in KB/s; 0 = unlimited
    pub speed_limit_kbps: u64,
    pub start_immediately: bool,
    pub notify_done: bool,

    // networks
    pub disabled_networks: Vec<String>,
    /// per-network limit in KB/s
    pub network_limits: HashMap<String, u64>,

    // video & music
    /// "best", "2160", "1440", "1080", "720", "480", "360", "audio"
    pub video_quality: String,
    pub prefer_mp4: bool,
    /// "mp3", "m4a", "opus"
    pub audio_format: String,
    pub subtitles: bool,
    pub subtitle_langs: String,
    pub embed_thumbnail: bool,
    /// "", "firefox", "edge", "chrome", "brave", "opera"
    pub cookies_from_browser: String,

    // torrents
    pub seed_after_download: bool,

    // browser
    /// "google", "duckduckgo", "bing", "youtube"
    pub search_engine: String,
    pub home_page: String,
    pub catch_browser_downloads: bool,

    // look
    /// "system", "light", "dark"
    pub theme: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            download_dir: String::new(),
            sort_into_folders: true,
            max_active: 3,
            streams_per_network: 0,
            speed_limit_kbps: 0,
            start_immediately: true,
            notify_done: true,
            disabled_networks: vec![],
            network_limits: HashMap::new(),
            video_quality: "1080".into(),
            prefer_mp4: true,
            audio_format: "mp3".into(),
            subtitles: false,
            subtitle_langs: "en.*".into(),
            embed_thumbnail: false,
            cookies_from_browser: String::new(),
            seed_after_download: false,
            search_engine: "google".into(),
            home_page: "https://www.google.com".into(),
            catch_browser_downloads: true,
            theme: "system".into(),
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Settings {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(tmp, path);
            }
        }
    }

    /// Streams per network: automatic = 4 when there are several networks, 8 when only one.
    pub fn streams(&self, networks: usize) -> usize {
        match self.streams_per_network {
            0 if networks <= 1 => 8,
            0 => 4,
            n => n.clamp(1, 32),
        }
    }

    pub fn search_url(&self, query: &str) -> String {
        let q: String = percent_encoding::utf8_percent_encode(query, percent_encoding::NON_ALPHANUMERIC).to_string();
        match self.search_engine.as_str() {
            "duckduckgo" => format!("https://duckduckgo.com/?q={q}"),
            "bing" => format!("https://www.bing.com/search?q={q}"),
            "youtube" => format!("https://www.youtube.com/results?search_query={q}"),
            _ => format!("https://www.google.com/search?q={q}"),
        }
    }
}
