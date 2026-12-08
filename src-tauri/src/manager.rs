//! Keeps the download list, runs the queue and sends live progress to the window.

use crate::engine::{self, Ctx, DirectJob, Dest, Outcome, Progress, Shared};
use crate::media::{self, Entry, MediaInfo, MediaJob, ToolStatus, Tools};
use crate::net::{list_networks, Network};
use crate::settings::Settings;
use crate::torrent::{self, Aria, TorrentJob, TorrentSource};
use crate::util::{category_for, now_secs, part_path, short_err};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio_util::sync::CancellationToken;

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub struct Item {
    pub id: u64,
    /// "direct", "media", "torrent"
    pub kind: String,
    pub url: String,
    pub name: String,
    pub folder: String,
    pub path: String,
    pub total: u64,
    pub done: u64,
    /// "queued", "downloading", "paused", "completed", "failed"
    pub status: String,
    pub error: String,
    pub added: u64,
    pub finished: u64,
    pub quality: String,
    pub audio_only: bool,
    pub headers: Vec<(String, String)>,
    pub remaining: Option<Vec<(u64, u64)>>,
    /// last checkpoint that is surely on the disk (only while downloading)
    pub remaining_flushed: Option<Vec<(u64, u64)>>,
    /// when the checkpoint above was saved (Unix seconds; 0 = remaining is fully safe)
    pub checkpoint_at: u64,
    /// size of the file (or video part) that `remaining` belongs to
    pub resume_size: u64,
    pub thumbnail: String,
    pub torrent_file: String,
}

#[derive(Serialize, Clone)]
pub struct NetUseView {
    pub id: String,
    pub name: String,
    pub bytes: u64,
    pub status: String,
}

#[derive(Serialize, Clone)]
pub struct ItemView {
    pub id: u64,
    pub kind: String,
    pub url: String,
    pub name: String,
    pub path: String,
    pub total: u64,
    pub done: u64,
    pub status: String,
    pub error: String,
    pub added: u64,
    pub finished: u64,
    pub quality: String,
    pub audio_only: bool,
    pub thumbnail: String,
    pub category: String,
    pub resumable: bool,
    pub speed: f64,
    pub eta: f64,
    pub phase: String,
    pub nets: Vec<NetUseView>,
}

#[derive(Serialize, Clone)]
pub struct NetView {
    #[serde(flatten)]
    pub net: Network,
    pub enabled: bool,
    pub speed: f64,
    pub limit_kbps: u64,
}

#[derive(Serialize, Clone)]
pub struct StateEvent {
    pub items: Vec<ItemView>,
    pub networks: Vec<NetView>,
    pub total_speed: f64,
    pub active: usize,
}

#[derive(Deserialize, Debug)]
pub struct AddRequest {
    pub url: String,
    pub kind: String,
    pub name: Option<String>,
    pub quality: Option<String>,
    pub audio_only: Option<bool>,
    pub folder: Option<String>,
    pub start: Option<bool>,
    pub thumbnail: Option<String>,
    pub headers: Option<Vec<(String, String)>>,
    pub entries: Option<Vec<Entry>>,
    pub torrent_file: Option<String>,
}

#[derive(Serialize, Default)]
pub struct Analysis {
    /// "direct", "media", "torrent"
    pub kind: String,
    pub url: String,
    pub name: String,
    pub size: u64,
    pub content_type: String,
    pub resumable: bool,
    pub media: Option<MediaInfo>,
}

struct RunHandle {
    cancel: CancellationToken,
    progress: Arc<Progress>,
}

struct SpeedState {
    last_done: u64,
    last_t: Instant,
    speed: f64,
}

pub struct Manager {
    app: AppHandle,
    data_dir: PathBuf,
    pub settings: RwLock<Settings>,
    items: Mutex<Vec<Item>>,
    running: Mutex<HashMap<u64, RunHandle>>,
    removing: Mutex<HashMap<u64, bool>>,
    speeds: Mutex<HashMap<u64, SpeedState>>,
    net_speed: Mutex<(HashMap<String, u64>, Instant, HashMap<String, f64>)>,
    networks: Mutex<Vec<Network>>,
    pub shared: Arc<Shared>,
    pub tools: Tools,
    pub aria: Aria,
    next_id: AtomicU64,
    dirty: AtomicBool,
    exiting: AtomicBool,
}

fn is_active(status: &str) -> bool {
    status == "downloading"
}

impl Manager {
    pub fn new(app: AppHandle, data_dir: PathBuf, bin_dir: PathBuf, default_downloads: PathBuf) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&data_dir);
        let mut settings = Settings::load(&data_dir.join("settings.json"));
        if settings.download_dir.is_empty() {
            settings.download_dir = default_downloads.join("NetFuse").to_string_lossy().to_string();
        }
        let mut items: Vec<Item> = std::fs::read_to_string(data_dir.join("downloads.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for it in items.iter_mut() {
            if is_active(&it.status) {
                // the app stopped mid-download (crash, power cut, forced close):
                // continue from the last checkpoint automatically
                it.status = "queued".into();
                let restarted = it.checkpoint_at > 0 && crate::util::restarted_since(it.checkpoint_at);
                if (it.kind == "direct" || it.kind == "media") && restarted {
                    // Windows restarted: data written but not flushed may be gone
                    it.remaining = it.remaining_flushed.take();
                    if it.kind == "direct" {
                        let missing: u64 = it.remaining.iter().flatten().map(|(a, b)| b - a + 1).sum();
                        it.done = if it.remaining.is_some() { it.total.saturating_sub(missing) } else { 0 };
                    }
                }
                crate::util::log(format!(
                    "startup: '{}' was interrupted; computer restarted since: {restarted}; saved ranges: {}",
                    it.name,
                    it.remaining.as_ref().map(|r| r.len().to_string()).unwrap_or("none".into())
                ));
                it.remaining_flushed = None;
                it.checkpoint_at = 0;
            }
        }
        let next = items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
        let m = Arc::new(Manager {
            app,
            data_dir,
            settings: RwLock::new(settings),
            items: Mutex::new(items),
            running: Mutex::new(HashMap::new()),
            removing: Mutex::new(HashMap::new()),
            speeds: Mutex::new(HashMap::new()),
            net_speed: Mutex::new((HashMap::new(), Instant::now(), HashMap::new())),
            networks: Mutex::new(list_networks()),
            shared: Arc::new(Shared::new()),
            tools: Tools { bin: bin_dir },
            aria: Aria::new(),
            next_id: AtomicU64::new(next),
            dirty: AtomicBool::new(true),
            exiting: AtomicBool::new(false),
        });
        m.apply_limits();
        m
    }

    // ------------------------------------------------------------ settings

    pub fn apply_limits(&self) {
        let s = self.settings.read().unwrap().clone();
        self.shared.global.set_rate(s.speed_limit_kbps * 1024);
        for n in self.networks.lock().unwrap().iter() {
            let kb = s.network_limits.get(&n.id).copied().unwrap_or(0);
            self.shared.limiter_for(&n.id).set_rate(kb * 1024);
        }
    }

    pub fn save_settings(&self, new: Settings) {
        new.save(&self.data_dir.join("settings.json"));
        *self.settings.write().unwrap() = new;
        self.apply_limits();
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    pub fn tool_status(&self) -> Vec<ToolStatus> {
        self.tools.status()
    }

    pub fn save_items(&self) {
        let items = self.items.lock().unwrap().clone();
        if let Ok(s) = serde_json::to_string(&items) {
            let path = self.data_dir.join("downloads.json");
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(tmp, path);
            }
        }
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    // ------------------------------------------------------------ networks

    pub fn refresh_networks(&self) {
        let list = list_networks();
        *self.networks.lock().unwrap() = list;
        self.apply_limits();
    }

    /// Networks the user left switched on (and that look connected).
    fn active_networks(&self) -> Vec<Network> {
        let s = self.settings.read().unwrap();
        let all: Vec<Network> =
            self.networks.lock().unwrap().iter().filter(|n| !s.disabled_networks.contains(&n.id)).cloned().collect();
        let online: Vec<Network> = all.iter().filter(|n| n.internet).cloned().collect();
        if online.is_empty() { all } else { online }
    }

    fn network_views(&self) -> Vec<NetView> {
        let idle = self.running.lock().unwrap().is_empty();
        let s = self.settings.read().unwrap();
        let bytes = self.shared.net_bytes_snapshot();
        let mut ns = self.net_speed.lock().unwrap();
        let now = Instant::now();
        let dt = now.duration_since(ns.1).as_secs_f64();
        if dt >= 0.3 {
            for (id, b) in &bytes {
                let prev = ns.0.get(id).copied().unwrap_or(*b);
                let inst = (b.saturating_sub(prev)) as f64 / dt;
                let old = ns.2.get(id).copied().unwrap_or(0.0);
                ns.2.insert(id.clone(), if old == 0.0 { inst } else { old * 0.5 + inst * 0.5 });
            }
            ns.0 = bytes;
            ns.1 = now;
        }
        self.networks
            .lock()
            .unwrap()
            .iter()
            .map(|n| NetView {
                net: n.clone(),
                enabled: !s.disabled_networks.contains(&n.id),
                speed: if idle { 0.0 } else { ns.2.get(&n.id).copied().unwrap_or(0.0) },
                limit_kbps: s.network_limits.get(&n.id).copied().unwrap_or(0),
            })
            .collect()
    }

    // ------------------------------------------------------------ snapshot

    pub fn snapshot(&self) -> StateEvent {
        let items = self.items.lock().unwrap().clone();
        let running = self.running.lock().unwrap();
        let mut speeds = self.speeds.lock().unwrap();
        let now = Instant::now();
        let mut views = Vec::with_capacity(items.len());
        let mut total_speed = 0.0;
        let mut active = 0;
        for it in items.iter().rev() {
            let (mut done, mut total, mut name, mut path) = (it.done, it.total, it.name.clone(), it.path.clone());
            let (mut phase, mut nets) = (String::new(), Vec::new());
            let mut speed = 0.0;
            let mut resumable = it.kind != "direct" || it.remaining.is_some() || it.done == 0;
            if let Some(h) = running.get(&it.id) {
                resumable = !h.progress.no_resume.load(Ordering::Relaxed);
                active += 1;
                let p = &h.progress;
                done = p.done.load(Ordering::Relaxed);
                total = p.total.load(Ordering::Relaxed);
                let n = p.name.lock().unwrap().clone();
                if !n.is_empty() {
                    name = n;
                }
                let pa = p.path.lock().unwrap().clone();
                if !pa.is_empty() {
                    path = pa;
                }
                phase = p.phase.lock().unwrap().clone();
                nets = p
                    .nets
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|u| NetUseView {
                        id: u.id.clone(),
                        name: u.name.clone(),
                        bytes: u.bytes.load(Ordering::Relaxed),
                        status: u.status.lock().unwrap().clone(),
                    })
                    .collect();
                let st = speeds.entry(it.id).or_insert(SpeedState { last_done: done, last_t: now, speed: 0.0 });
                let dt = now.duration_since(st.last_t).as_secs_f64();
                if dt >= 0.3 {
                    let inst = done.saturating_sub(st.last_done) as f64 / dt;
                    st.speed = if st.speed == 0.0 { inst } else { st.speed * 0.6 + inst * 0.4 };
                    st.last_done = done;
                    st.last_t = now;
                }
                speed = st.speed;
                total_speed += speed;
            }
            let eta = if speed > 1.0 && total > done { (total - done) as f64 / speed } else { -1.0 };
            views.push(ItemView {
                id: it.id,
                kind: it.kind.clone(),
                url: it.url.clone(),
                category: match it.kind.as_str() {
                    "torrent" => "Torrents".into(),
                    "media" if it.audio_only => "Music".into(),
                    "media" => "Video".into(),
                    _ => category_for(&name).to_string(),
                },
                name,
                path,
                total,
                done,
                status: it.status.clone(),
                error: it.error.clone(),
                added: it.added,
                finished: it.finished,
                quality: it.quality.clone(),
                audio_only: it.audio_only,
                thumbnail: it.thumbnail.clone(),
                resumable,
                speed,
                eta,
                phase,
                nets,
            });
        }
        speeds.retain(|id, _| running.contains_key(id));
        drop(running);
        drop(speeds);
        StateEvent { items: views, networks: self.network_views(), total_speed, active }
    }

    pub fn emit_state(&self) {
        let snap = self.snapshot();
        let _ = self.app.emit_to("ui", "state", snap);
    }

    /// Every ~0.6 s: push progress to the window, save the list now and then, refresh networks.
    pub fn start_ticker(self: Arc<Self>) {
        tauri::async_runtime::spawn(async move {
            let mut last_save = Instant::now();
            let mut last_net = Instant::now();
            let mut was_busy = false;
            loop {
                tokio::time::sleep(Duration::from_millis(600)).await;
                if last_net.elapsed() > Duration::from_secs(4) {
                    self.refresh_networks();
                    last_net = Instant::now();
                    self.mark_dirty();
                }
                let busy = !self.running.lock().unwrap().is_empty();
                let dirty = self.dirty.swap(false, Ordering::Relaxed);
                if busy || dirty || was_busy {
                    self.emit_state();
                }
                was_busy = busy;
                let new_file = if busy { self.sync_running_into_items() } else { false };
                if new_file || ((dirty || busy) && last_save.elapsed() >= engine::CHECKPOINT_EVERY) {
                    self.save_items();
                    last_save = Instant::now();
                }
            }
        });
    }

    /// Copy live progress into the saved list: name, file path and the last checkpoint.
    /// Returns true when a download got its file path for the first time (save right away,
    /// so a crash can never leave an unknown .part file behind).
    fn sync_running_into_items(&self) -> bool {
        let running = self.running.lock().unwrap();
        let mut items = self.items.lock().unwrap();
        let mut new_file = false;
        for it in items.iter_mut() {
            let Some(h) = running.get(&it.id) else { continue };
            let p = &h.progress;
            let name = p.name.lock().unwrap().clone();
            if !name.is_empty() {
                it.name = name;
            }
            let path = p.path.lock().unwrap().clone();
            if !path.is_empty() && it.path != path {
                it.path = path;
                new_file = true;
            }
            it.total = p.total.load(Ordering::Relaxed);
            it.done = p.done.load(Ordering::Relaxed);
            if it.kind == "direct" || it.kind == "media" {
                if let Some(cp) = p.checkpoint.lock().unwrap().clone() {
                    if it.kind == "direct" {
                        let missing: u64 = cp.remaining.iter().map(|(a, b)| b - a + 1).sum();
                        it.done = cp.size.saturating_sub(missing);
                    }
                    it.remaining = Some(cp.remaining);
                    it.remaining_flushed = cp.flushed;
                    it.resume_size = cp.size;
                    it.checkpoint_at = now_secs();
                }
            }
        }
        new_file
    }

    // ------------------------------------------------------------ analyze

    pub async fn analyze(&self, input: &str) -> Result<Analysis, String> {
        let mut url = input.trim().to_string();
        if url.is_empty() {
            return Err("Paste a link first".into());
        }
        if url.starts_with("magnet:") {
            return Ok(Analysis { kind: "torrent".into(), name: torrent::magnet_name(&url), url, ..Default::default() });
        }
        if Path::new(&url).is_file() && url.to_lowercase().ends_with(".torrent") {
            let name = Path::new(&url).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            return Ok(Analysis { kind: "torrent".into(), name, url, ..Default::default() });
        }
        if !url.contains("://") {
            url = format!("https://{url}");
        }
        if reqwest::Url::parse(&url).is_err() {
            return Err("That doesn't look like a link".into());
        }
        let settings = self.settings.read().unwrap().clone();
        if media::is_media_site(&url) {
            let info = media::analyze(&self.tools, &settings, &url).await?;
            return Ok(Analysis {
                kind: "media".into(),
                name: info.title.clone(),
                url: info.url.clone(),
                media: Some(info),
                ..Default::default()
            });
        }
        let client = engine::client_for(None);
        match engine::probe(&client, &url, &[]).await {
            Ok(p) => {
                let ct = p.content_type.to_lowercase();
                if ct.contains("bittorrent") || p.filename.to_lowercase().ends_with(".torrent") {
                    return Ok(Analysis { kind: "torrent".into(), name: p.filename, url: p.final_url, ..Default::default() });
                }
                if ct.starts_with("text/html") {
                    if let Ok(info) = media::analyze(&self.tools, &settings, &url).await {
                        if info.is_playlist || !info.heights.is_empty() {
                            return Ok(Analysis {
                                kind: "media".into(),
                                name: info.title.clone(),
                                url: info.url.clone(),
                                media: Some(info),
                                ..Default::default()
                            });
                        }
                    }
                    return Err("This link opens a web page, not a file. Open it in the Browser tab and press its download button there.".into());
                }
                Ok(Analysis {
                    kind: "direct".into(),
                    url: p.final_url,
                    name: p.filename,
                    size: p.size.unwrap_or(0),
                    content_type: p.content_type,
                    resumable: p.ranges,
                    media: None,
                })
            }
            Err(e) => match media::analyze(&self.tools, &settings, &url).await {
                Ok(info) => Ok(Analysis {
                    kind: "media".into(),
                    name: info.title.clone(),
                    url: info.url.clone(),
                    media: Some(info),
                    ..Default::default()
                }),
                Err(_) => Err(format!("Couldn't open this link: {e}")),
            },
        }
    }

    // ------------------------------------------------------------ add / control

    pub fn add(self: &Arc<Self>, req: AddRequest) -> Result<Vec<u64>, String> {
        let s = self.settings.read().unwrap().clone();
        let base = PathBuf::from(req.folder.clone().filter(|f| !f.is_empty()).unwrap_or(s.download_dir.clone()));
        let start = req.start.unwrap_or(true);
        let status = if start { "queued" } else { "paused" };
        let audio_only = req.audio_only.unwrap_or(false);
        let quality = req.quality.clone().unwrap_or(s.video_quality.clone());
        let kind = match req.kind.as_str() {
            "media" | "torrent" => req.kind.clone(),
            _ => "direct".to_string(),
        };
        let folder = match kind.as_str() {
            "media" if s.sort_into_folders => base.join(if audio_only { "Music" } else { "Video" }),
            "torrent" if s.sort_into_folders => base.join("Torrents"),
            _ => base.clone(),
        };
        let entries: Vec<Entry> = match &req.entries {
            Some(e) if !e.is_empty() => e.clone(),
            _ => vec![Entry { url: req.url.trim().to_string(), title: req.name.clone().unwrap_or_default() }],
        };
        let mut ids = Vec::new();
        {
            let mut items = self.items.lock().unwrap();
            for e in entries {
                if e.url.is_empty() {
                    continue;
                }
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let mut torrent_file = String::new();
                if let Some(tf) = &req.torrent_file {
                    let dir = self.data_dir.join("torrents");
                    let _ = std::fs::create_dir_all(&dir);
                    let dest = dir.join(format!("{id}.torrent"));
                    std::fs::copy(tf, &dest).map_err(|e| format!("Can't read the torrent file: {e}"))?;
                    torrent_file = dest.to_string_lossy().to_string();
                }
                items.push(Item {
                    id,
                    kind: kind.clone(),
                    url: e.url,
                    name: e.title,
                    folder: folder.to_string_lossy().to_string(),
                    status: status.into(),
                    added: now_secs(),
                    quality: quality.clone(),
                    audio_only,
                    headers: req.headers.clone().unwrap_or_default(),
                    thumbnail: req.thumbnail.clone().unwrap_or_default(),
                    torrent_file,
                    ..Default::default()
                });
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return Err("Nothing to download".into());
        }
        self.save_items();
        self.mark_dirty();
        self.schedule();
        Ok(ids)
    }

    fn with_item<T>(&self, id: u64, f: impl FnOnce(&mut Item) -> T) -> Option<T> {
        let mut items = self.items.lock().unwrap();
        items.iter_mut().find(|i| i.id == id).map(f)
    }

    pub fn item(&self, id: u64) -> Option<Item> {
        self.items.lock().unwrap().iter().find(|i| i.id == id).cloned()
    }

    pub fn pause(self: &Arc<Self>, id: u64) {
        if let Some(h) = self.running.lock().unwrap().get(&id) {
            h.cancel.cancel();
        }
        self.with_item(id, |it| {
            if it.status == "queued" || it.status == "downloading" {
                it.status = "paused".into();
            }
        });
        self.mark_dirty();
    }

    pub fn resume(self: &Arc<Self>, id: u64) {
        self.with_item(id, |it| {
            if it.status == "paused" || it.status == "failed" {
                it.status = "queued".into();
                it.error.clear();
            }
        });
        self.mark_dirty();
        self.schedule();
    }

    pub fn pause_all(self: &Arc<Self>) {
        let ids: Vec<u64> = self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|i| i.status == "queued" || i.status == "downloading")
            .map(|i| i.id)
            .collect();
        for id in ids {
            self.pause(id);
        }
    }

    pub fn resume_all(self: &Arc<Self>) {
        let ids: Vec<u64> = self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|i| i.status == "paused" || i.status == "failed")
            .map(|i| i.id)
            .collect();
        for id in ids {
            self.resume(id);
        }
    }

    pub fn clear_completed(&self) {
        self.items.lock().unwrap().retain(|i| i.status != "completed");
        self.save_items();
        self.mark_dirty();
    }

    pub fn remove(self: &Arc<Self>, id: u64, delete_files: bool) {
        let running = {
            let r = self.running.lock().unwrap();
            if let Some(h) = r.get(&id) {
                self.removing.lock().unwrap().insert(id, delete_files);
                h.cancel.cancel();
                true
            } else {
                false
            }
        };
        if !running {
            let item = {
                let mut items = self.items.lock().unwrap();
                let pos = items.iter().position(|i| i.id == id);
                pos.map(|p| items.remove(p))
            };
            if let Some(it) = item {
                delete_item_files(&it, delete_files);
            }
            self.save_items();
            self.mark_dirty();
        }
    }

    pub fn open(&self, id: u64, folder: bool) {
        if let Some(it) = self.item(id) {
            let p = PathBuf::from(&it.path);
            if !it.path.is_empty() && p.exists() {
                if folder || it.status != "completed" {
                    crate::util::open_path(&p, true);
                } else {
                    crate::util::open_path(&p, false);
                }
            } else {
                crate::util::open_path(Path::new(&it.folder), false);
            }
        }
    }

    // ------------------------------------------------------------ the queue

    pub fn schedule(self: &Arc<Self>) {
        let max = self.settings.read().unwrap().max_active.max(1);
        let to_start: Vec<u64> = {
            let running = self.running.lock().unwrap();
            let mut items = self.items.lock().unwrap();
            let mut active = items.iter().filter(|i| is_active(&i.status) || running.contains_key(&i.id)).count();
            let mut v = Vec::new();
            for it in items.iter_mut() {
                if active >= max {
                    break;
                }
                // still stopping from a pause: it is started again when that run has ended
                if it.status == "queued" && !running.contains_key(&it.id) {
                    it.status = "downloading".into();
                    active += 1;
                    v.push(it.id);
                }
            }
            v
        };
        for id in to_start {
            let me = self.clone();
            tauri::async_runtime::spawn(async move { me.run_item(id).await });
        }
        self.mark_dirty();
    }

    async fn run_item(self: Arc<Self>, id: u64) {
        let Some(mut item) = self.item(id) else { return };
        let progress = Arc::new(Progress::default());
        progress.total.store(item.total, Ordering::Relaxed);
        progress.done.store(item.done, Ordering::Relaxed);
        *progress.name.lock().unwrap() = item.name.clone();
        *progress.path.lock().unwrap() = item.path.clone();
        let cancel = CancellationToken::new();
        self.running.lock().unwrap().insert(id, RunHandle { cancel: cancel.clone(), progress: progress.clone() });
        self.mark_dirty();

        let ctx = Ctx { cancel: cancel.clone(), progress: progress.clone(), shared: self.shared.clone() };
        let settings = self.settings.read().unwrap().clone();
        let nets = self.active_networks();
        let streams = settings.streams(nets.len());
        crate::util::log(format!(
            "#{id} {} '{}' starting; saved ranges: {}; file: {}; networks: {}",
            item.kind,
            item.name,
            item.remaining.as_ref().map(|r| r.len().to_string()).unwrap_or("none".into()),
            if item.path.is_empty() { "(new)".to_string() } else { item.path.clone() },
            nets.iter().map(|n| n.name.clone()).collect::<Vec<_>>().join(", ")
        ));

        let outcome = match item.kind.as_str() {
            "media" => {
                let job = MediaJob {
                    url: item.url.clone(),
                    quality: item.quality.clone(),
                    audio_only: item.audio_only,
                    folder: PathBuf::from(&item.folder),
                    title_hint: item.name.clone(),
                    existing_path: (!item.path.is_empty()).then(|| PathBuf::from(&item.path)),
                    resume_piece: match (&item.remaining, item.resume_size) {
                        (Some(r), size) if size > 0 => Some((size, r.clone())),
                        _ => None,
                    },
                };
                media::run_media(&self.tools, &settings, job, &nets, ctx.clone(), streams).await
            }
            "torrent" => {
                if item.torrent_file.is_empty() && item.url.starts_with("http") {
                    match self.fetch_torrent_file(id, &item.url).await {
                        Ok(p) => {
                            item.torrent_file = p.clone();
                            self.with_item(id, |it| it.torrent_file = p);
                        }
                        Err(e) => {
                            self.finish(id, &progress, Outcome::Failed { path: None, error: e, remaining: None }, &item);
                            return;
                        }
                    }
                }
                let source = if item.torrent_file.is_empty() {
                    TorrentSource::Magnet(item.url.clone())
                } else {
                    TorrentSource::File(PathBuf::from(&item.torrent_file))
                };
                let job = TorrentJob { source, dir: PathBuf::from(&item.folder), seed: settings.seed_after_download };
                torrent::run_torrent(&self.aria, &self.tools, job, settings.speed_limit_kbps, ctx.clone()).await
            }
            _ => {
                let dest = if !item.path.is_empty() {
                    Dest::File(PathBuf::from(&item.path))
                } else {
                    Dest::Folder { dir: PathBuf::from(&item.folder), sort: settings.sort_into_folders, name_hint: None }
                };
                let job = DirectJob {
                    url: item.url.clone(),
                    headers: item.headers.clone(),
                    dest,
                    resume: item.remaining.clone(),
                    expected_size: (item.total > 0).then_some(item.total),
                    streams,
                    set_total: true,
                    checkpoint: true,
                };
                engine::run_direct(job, &nets, ctx.clone()).await
            }
        };
        self.finish(id, &progress, outcome, &item);
    }

    async fn fetch_torrent_file(&self, id: u64, url: &str) -> Result<String, String> {
        let client = engine::client_for(None);
        let bytes = client.get(url).send().await.map_err(short_err)?.bytes().await.map_err(short_err)?;
        let dir = self.data_dir.join("torrents");
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join(format!("{id}.torrent"));
        std::fs::write(&dest, &bytes).map_err(short_err)?;
        Ok(dest.to_string_lossy().to_string())
    }

    fn finish(self: &Arc<Self>, id: u64, progress: &Progress, outcome: Outcome, before: &Item) {
        self.running.lock().unwrap().remove(&id);
        let delete = self.removing.lock().unwrap().remove(&id);
        let name = progress.name.lock().unwrap().clone();
        let ppath = progress.path.lock().unwrap().clone();
        let mut notify: Option<(String, bool)> = None;
        let exiting = self.exiting.load(Ordering::Relaxed);
        let cp_size = progress.checkpoint.lock().unwrap().as_ref().map(|c| c.size).unwrap_or(0);
        crate::util::log(format!(
            "#{id} ended: {}",
            match &outcome {
                Outcome::Done(p) => format!("finished {}", p.display()),
                Outcome::Paused { remaining, .. } => format!("paused; saved ranges: {}", remaining.as_ref().map(|r| r.len().to_string()).unwrap_or("none (will start over)".into())),
                Outcome::Failed { error, remaining, .. } => format!("failed: {error}; saved ranges: {}", remaining.as_ref().map(|r| r.len().to_string()).unwrap_or("none".into())),
            }
        ));
        self.with_item(id, |it| {
            it.remaining_flushed = None;
            it.checkpoint_at = 0;
            if !name.is_empty() {
                it.name = name.clone();
            }
            if !ppath.is_empty() {
                it.path = ppath.clone();
            }
            it.total = progress.total.load(Ordering::Relaxed);
            it.done = progress.done.load(Ordering::Relaxed);
            match &outcome {
                Outcome::Done(path) => {
                    it.status = "completed".into();
                    it.path = path.to_string_lossy().to_string();
                    if it.kind == "direct" || it.name.is_empty() {
                        it.name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    }
                    if it.total < it.done {
                        it.total = it.done;
                    }
                    it.done = it.total.max(it.done);
                    it.remaining = None;
                    it.resume_size = 0;
                    it.error.clear();
                    it.finished = now_secs();
                    notify = Some((it.name.clone(), true));
                }
                Outcome::Paused { path, remaining } => {
                    // closed while downloading: continue automatically next time;
                    // Resume pressed while it was stopping: stay queued, it restarts below
                    it.status = if exiting || it.status == "queued" { "queued".into() } else { "paused".into() };
                    if let Some(p) = path {
                        it.path = p.to_string_lossy().to_string();
                    }
                    it.remaining = remaining.clone();
                    it.resume_size = if remaining.is_some() { cp_size } else { 0 };
                    if it.kind == "direct" && it.remaining.is_none() {
                        it.done = 0;
                    }
                }
                Outcome::Failed { path, error, remaining } => {
                    it.status = "failed".into();
                    it.error = error.clone();
                    if let Some(p) = path {
                        it.path = p.to_string_lossy().to_string();
                    }
                    it.remaining = remaining.clone();
                    it.resume_size = if remaining.is_some() { cp_size } else { 0 };
                    if it.kind == "direct" && it.remaining.is_none() {
                        it.done = 0;
                    }
                    notify = Some((it.name.clone(), false));
                }
            }
        });
        if let Some(del) = delete {
            let item = {
                let mut items = self.items.lock().unwrap();
                let pos = items.iter().position(|i| i.id == id);
                pos.map(|p| items.remove(p))
            };
            delete_item_files(item.as_ref().unwrap_or(before), del);
            notify = None;
        }
        self.save_items();
        if let Some((name, ok)) = notify {
            if self.settings.read().unwrap().notify_done {
                let _ = self.app.emit_to("ui", "finished", serde_json::json!({"id": id, "name": name, "ok": ok}));
            }
        }
        self.mark_dirty();
        if !exiting {
            self.schedule();
            self.emit_state();
        }
    }

    /// Stop everything cleanly when the app closes, saving where each download got to.
    pub async fn shutdown(self: &Arc<Self>) {
        self.exiting.store(true, Ordering::Relaxed);
        for h in self.running.lock().unwrap().values() {
            h.cancel.cancel();
        }
        for _ in 0..40 {
            if self.running.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.sync_running_into_items();
        self.save_items();
        self.aria.shutdown().await;
    }
}

/// Remove a download's files.
/// `delete_files` = also delete what was downloaded. Without it, only unfinished
/// temporary pieces of normal/video downloads are cleaned up.
fn delete_item_files(it: &Item, delete_files: bool) {
    if !it.torrent_file.is_empty() {
        let _ = std::fs::remove_file(&it.torrent_file);
    }
    if it.path.is_empty() {
        return;
    }
    let p = PathBuf::from(&it.path);
    if it.kind == "torrent" {
        if delete_files {
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
            let mut ctl = p.as_os_str().to_owned();
            ctl.push(".aria2");
            let _ = std::fs::remove_file(PathBuf::from(ctl));
        }
        return;
    }
    if it.status != "completed" || delete_files {
        let _ = std::fs::remove_file(part_path(&p));
        if it.kind == "media" {
            media::cleanup(&p);
        }
    }
    if delete_files {
        let _ = std::fs::remove_file(&p);
    }
}
