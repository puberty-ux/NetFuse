//! Video & music sites (YouTube, Instagram, TikTok, Facebook, X, Vimeo, ...).
//!
//! yt-dlp finds the real video/audio file links. When those links can be
//! fetched in pieces, NetFuse downloads them itself across all networks and
//! joins video + audio with ffmpeg. Otherwise (live streams, HLS, links locked
//! to one IP...) yt-dlp downloads them on the fastest network.

use crate::engine::{self, Ctx, DirectJob, Dest, Outcome};
use crate::net::Network;
use crate::settings::Settings;
use crate::util::{hidden_command, safe_filename, short_err, unique_path};
use serde::Serialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

// ---------------------------------------------------------------- bundled tools

pub struct Tools {
    pub bin: PathBuf,
}

#[derive(Serialize)]
pub struct ToolStatus {
    pub name: String,
    pub found: bool,
    pub bundled: bool,
}

impl Tools {
    fn file(name: &str) -> String {
        if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
    }

    pub fn exe(&self, name: &str) -> PathBuf {
        let p = self.bin.join(Self::file(name));
        if p.exists() { p } else { PathBuf::from(Self::file(name)) }
    }

    fn on_path(name: &str) -> bool {
        let f = Self::file(name);
        std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).any(|d| d.join(&f).is_file()))
            .unwrap_or(false)
    }

    pub fn has(&self, name: &str) -> bool {
        self.bin.join(Self::file(name)).exists() || Self::on_path(name)
    }

    pub fn status(&self) -> Vec<ToolStatus> {
        ["yt-dlp", "ffmpeg", "deno", "aria2c"]
            .iter()
            .map(|n| ToolStatus {
                name: n.to_string(),
                bundled: self.bin.join(Self::file(n)).exists(),
                found: self.has(n),
            })
            .collect()
    }

    /// Command with the bundled tools folder first on PATH (yt-dlp finds ffmpeg and deno there).
    pub fn command(&self, name: &str) -> tokio::process::Command {
        let mut c = hidden_command(&self.exe(name));
        let mut paths = vec![self.bin.clone()];
        if let Some(p) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&p));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            c.env("PATH", joined);
        }
        c.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
        c
    }
}

// ---------------------------------------------------------------- site detection

const MEDIA_HOSTS: &[&str] = &[
    "youtube.com", "youtu.be", "instagram.com", "tiktok.com", "facebook.com", "fb.watch", "twitter.com",
    "x.com", "vimeo.com", "dailymotion.com", "reddit.com", "redd.it", "soundcloud.com", "twitch.tv",
    "pinterest.com", "pin.it", "bilibili.com", "vk.com", "aparat.com", "rumble.com", "threads.net",
    "snapchat.com", "likee.video", "ok.ru", "streamable.com", "bandcamp.com", "mixcloud.com", "kick.com",
    "linkedin.com", "tumblr.com", "9gag.com", "imgur.com", "telegram.org", "t.me", "music.youtube.com",
];

pub fn is_media_site(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    let host = u.host_str().unwrap_or("").to_lowercase();
    MEDIA_HOSTS.iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

fn common_args(settings: &Settings, ip: Option<IpAddr>) -> Vec<String> {
    let mut a = vec!["--no-warnings".into(), "--no-color".into(), "--ignore-config".into()];
    if !settings.cookies_from_browser.is_empty() {
        a.push("--cookies-from-browser".into());
        a.push(settings.cookies_from_browser.clone());
    }
    if let Some(ip) = ip {
        a.push("--source-address".into());
        a.push(ip.to_string());
    }
    a
}

fn last_error(stderr: &str) -> String {
    let line = stderr
        .lines()
        .rev()
        .find(|l| l.contains("ERROR"))
        .or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("the video site refused the request");
    short_err(line.replace("ERROR:", "").trim())
}

async fn run_json(tools: &Tools, args: Vec<String>, secs: u64) -> Result<Value, String> {
    if !tools.has("yt-dlp") {
        return Err("The video downloader (yt-dlp) is missing. Reinstall NetFuse.".into());
    }
    let mut cmd = tools.command("yt-dlp");
    cmd.args(&args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(secs), cmd.output())
        .await
        .map_err(|_| "The video site took too long to answer".to_string())?
        .map_err(|e| format!("Couldn't start yt-dlp: {e}"))?;
    if !out.status.success() {
        return Err(last_error(&String::from_utf8_lossy(&out.stderr)));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return Ok(v);
    }
    let json = text.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or("");
    serde_json::from_str(json).map_err(|_| "Couldn't read the video information".to_string())
}

// ---------------------------------------------------------------- analyze

#[derive(Serialize, serde::Deserialize, Default, Clone, Debug)]
pub struct Entry {
    pub url: String,
    pub title: String,
}

#[derive(Serialize, Default)]
pub struct MediaInfo {
    pub title: String,
    pub thumbnail: String,
    pub duration: f64,
    pub uploader: String,
    pub site: String,
    pub heights: Vec<u32>,
    pub is_playlist: bool,
    pub entries: Vec<Entry>,
    pub url: String,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

pub async fn analyze(tools: &Tools, settings: &Settings, url: &str) -> Result<MediaInfo, String> {
    let mut args = common_args(settings, None);
    args.extend(["-J", "--flat-playlist", "--no-playlist", url].iter().map(|x| x.to_string()));
    let v = run_json(tools, args, 120).await?;
    let mut info = MediaInfo {
        title: s(&v, "title"),
        thumbnail: s(&v, "thumbnail"),
        duration: v.get("duration").and_then(|d| d.as_f64()).unwrap_or(0.0),
        uploader: { let u = s(&v, "uploader"); if u.is_empty() { s(&v, "channel") } else { u } },
        site: s(&v, "extractor_key"),
        url: { let w = s(&v, "webpage_url"); if w.is_empty() { url.to_string() } else { w } },
        ..Default::default()
    };
    if info.thumbnail.is_empty() {
        if let Some(t) = v.get("thumbnails").and_then(|t| t.as_array()).and_then(|a| a.last()) {
            info.thumbnail = s(t, "url");
        }
    }
    if s(&v, "_type") == "playlist" {
        info.is_playlist = true;
        for e in v.get("entries").and_then(|e| e.as_array()).cloned().unwrap_or_default() {
            let mut u = s(&e, "url");
            if !u.contains("://") {
                let id = s(&e, "id");
                if info.site.to_lowercase().contains("youtube") && !id.is_empty() {
                    u = format!("https://www.youtube.com/watch?v={id}");
                } else if u.is_empty() {
                    continue;
                }
            }
            info.entries.push(Entry { url: u, title: s(&e, "title") });
        }
        if info.thumbnail.is_empty() {
            if let Some(e) = v.get("entries").and_then(|e| e.as_array()).and_then(|a| a.first()) {
                if let Some(t) = e.get("thumbnails").and_then(|t| t.as_array()).and_then(|a| a.last()) {
                    info.thumbnail = s(t, "url");
                }
            }
        }
    } else {
        let mut hs: Vec<u32> = v
            .get("formats")
            .and_then(|f| f.as_array())
            .map(|fs| {
                fs.iter()
                    .filter(|f| s(f, "vcodec") != "none")
                    .filter_map(|f| f.get("height").and_then(|h| h.as_u64()).map(|h| h as u32))
                    .filter(|h| *h >= 144)
                    .collect()
            })
            .unwrap_or_default();
        if hs.is_empty() {
            if let Some(h) = v.get("height").and_then(|h| h.as_u64()) {
                hs.push(h as u32);
            }
        }
        hs.sort_unstable_by(|a, b| b.cmp(a));
        hs.dedup();
        info.heights = hs;
    }
    Ok(info)
}

// ---------------------------------------------------------------- download

pub struct MediaJob {
    pub url: String,
    pub quality: String,
    pub audio_only: bool,
    pub folder: PathBuf,
    pub title_hint: String,
    pub existing_path: Option<PathBuf>,
    /// saved state of the part (video or audio) that was downloading: its size and missing ranges
    pub resume_piece: Option<(u64, Vec<(u64, u64)>)>,
}

fn selector(settings: &Settings, quality: &str, audio_only: bool) -> Vec<String> {
    let f = if audio_only {
        match settings.audio_format.as_str() {
            "m4a" => "ba[ext=m4a]/ba/b".to_string(),
            "opus" => "ba[acodec=opus]/ba/b".to_string(),
            _ => "ba/b".to_string(),
        }
    } else {
        match quality.parse::<u32>() {
            Ok(h) => format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b"),
            Err(_) => "bv*+ba/b".to_string(),
        }
    };
    let mut a = vec!["-f".to_string(), f];
    if settings.prefer_mp4 && !audio_only {
        a.push("-S".into());
        a.push("res,ext:mp4:m4a".into());
    }
    a
}

/// Pieces live next to the final file as "<name>.nfpart<k>.<ext>".
fn piece_path(final_path: &Path, k: usize, ext: &str) -> PathBuf {
    let stem = final_path.file_stem().and_then(|s| s.to_str()).unwrap_or("video");
    final_path.with_file_name(format!("{stem}.nfpart{k}.{ext}"))
}

/// Remove leftover pieces of a cancelled video download.
pub fn cleanup(final_path: &Path) {
    let Some(dir) = final_path.parent() else { return };
    let Some(stem) = final_path.file_stem().and_then(|s| s.to_str()) else { return };
    let prefix = format!("{stem}.nfpart");
    let tmp = format!("{stem}.nftmp.");
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with(&prefix) || n.starts_with(&tmp) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

pub async fn run_media(
    tools: &Tools,
    settings: &Settings,
    job: MediaJob,
    nets: &[Network],
    ctx: Ctx,
    streams: usize,
) -> Outcome {
    let primary = nets.first().map(|n| n.ip_addr());
    *ctx.progress.name.lock().unwrap() = job.title_hint.clone();
    ctx.progress.set_phase("connecting");
    let needs_ytdlp = settings.subtitles || settings.embed_thumbnail;
    if !needs_ytdlp {
        match fused(tools, settings, &job, nets, primary, ctx.clone(), streams).await {
            Some(outcome) => return outcome,
            None => {
                if ctx.cancel.is_cancelled() {
                    // keep what was saved before: nothing new was downloaded
                    return Outcome::Paused {
                        path: job.existing_path.clone(),
                        remaining: job.resume_piece.as_ref().map(|(_, r)| r.clone()),
                    };
                }
            }
        }
    }
    ytdlp_download(tools, settings, &job, primary, ctx, streams).await
}

struct Piece {
    url: String,
    ext: String,
    acodec: String,
    headers: Vec<(String, String)>,
    size: Option<u64>,
}

/// Download the video/audio files with the multi-network engine.
/// Returns None when this isn't possible and yt-dlp should do it instead.
async fn fused(
    tools: &Tools,
    settings: &Settings,
    job: &MediaJob,
    nets: &[Network],
    primary: Option<IpAddr>,
    ctx: Ctx,
    streams: usize,
) -> Option<Outcome> {
    let mut args = common_args(settings, primary);
    args.extend(selector(settings, &job.quality, job.audio_only));
    args.extend(["-J", "--no-playlist", &job.url].iter().map(|x| x.to_string()));
    let v = tokio::select! {
        _ = ctx.cancel.cancelled() => return None,
        r = run_json(tools, args, 120) => match r {
            Ok(v) => v,
            Err(e) => return Some(Outcome::Failed { path: None, error: e, remaining: None }),
        }
    };
    let list: Vec<Value> = match v.get("requested_formats").and_then(|r| r.as_array()) {
        Some(a) if !a.is_empty() => a.clone(),
        _ => vec![v.clone()],
    };
    let mut pieces = Vec::new();
    for f in &list {
        let proto = s(f, "protocol");
        let url = s(f, "url");
        if !(proto == "https" || proto == "http") || url.is_empty() {
            return None; // streaming formats: let yt-dlp handle them
        }
        let headers = f
            .get("http_headers")
            .and_then(|h| h.as_object())
            .map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect())
            .unwrap_or_default();
        let size = f.get("filesize").and_then(|x| x.as_u64()).or_else(|| f.get("filesize_approx").and_then(|x| x.as_u64()));
        pieces.push(Piece { url, ext: s(f, "ext"), acodec: s(f, "acodec"), headers, size });
    }
    if pieces.is_empty() || pieces.len() > 2 {
        return None;
    }
    if (pieces.len() == 2 || job.audio_only) && !tools.has("ffmpeg") {
        return None;
    }

    let title = { let t = s(&v, "title"); if t.is_empty() { job.title_hint.clone() } else { t } };
    let out_ext = if job.audio_only {
        match settings.audio_format.as_str() {
            "m4a" => "m4a".to_string(),
            "opus" => "opus".to_string(),
            _ => "mp3".to_string(),
        }
    } else if pieces.len() == 2 {
        let (ve, ae) = (pieces[0].ext.as_str(), pieces[1].ext.as_str());
        if ve == "mp4" && (ae == "m4a" || ae == "mp4") {
            "mp4".into()
        } else if ve == "webm" && ae == "webm" {
            "webm".into()
        } else {
            "mkv".into()
        }
    } else {
        pieces[0].ext.clone()
    };
    let final_path = match &job.existing_path {
        Some(p) if p.extension().and_then(|e| e.to_str()) == Some(out_ext.as_str()) => p.clone(),
        _ => {
            let _ = std::fs::create_dir_all(&job.folder);
            unique_path(&job.folder, &format!("{}.{}", safe_filename(&title), out_ext))
        }
    };
    let p = ctx.progress.clone();
    *p.name.lock().unwrap() = final_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    *p.path.lock().unwrap() = final_path.to_string_lossy().to_string();
    let total: Option<u64> = pieces.iter().map(|x| x.size).sum();
    p.total.store(total.unwrap_or(0), Ordering::Relaxed);
    p.done.store(0, Ordering::Relaxed);

    let mut files = Vec::new();
    let mut first_missing = true;
    for (k, piece) in pieces.iter().enumerate() {
        let pp = piece_path(&final_path, k, &piece.ext);
        if pp.exists() {
            let len = std::fs::metadata(&pp).map(|m| m.len()).unwrap_or(0);
            p.done.fetch_add(len, Ordering::Relaxed);
            files.push(pp);
            continue;
        }
        // only the first unfinished part can have a saved state (parts download one after another)
        let (resume, expected) = match &job.resume_piece {
            Some((size, rem)) if first_missing && crate::util::part_path(&pp).exists() => (Some(rem.clone()), Some(*size)),
            _ => (None, None),
        };
        first_missing = false;
        if let (Some(rem), Some(size)) = (&resume, expected) {
            let missing: u64 = rem.iter().map(|(a, b)| b - a + 1).sum();
            p.done.fetch_add(size.saturating_sub(missing), Ordering::Relaxed);
        }
        crate::util::log(format!("  video part {k} ({}) {}", piece.ext, if resume.is_some() { "continuing" } else { "from the beginning" }));
        let dj = DirectJob {
            url: piece.url.clone(),
            headers: piece.headers.clone(),
            dest: Dest::File(pp.clone()),
            resume,
            expected_size: expected,
            streams,
            set_total: false,
            checkpoint: true,
        };
        match engine::run_direct(dj, nets, ctx.clone()).await {
            Outcome::Done(path) => files.push(path),
            Outcome::Paused { remaining, .. } => return Some(Outcome::Paused { path: Some(final_path), remaining }),
            Outcome::Failed { error, remaining, .. } => {
                if k == 0 && p.done.load(Ordering::Relaxed) == 0 {
                    return None; // links refused: try yt-dlp's own downloader
                }
                return Some(Outcome::Failed { path: Some(final_path), error, remaining });
            }
        }
    }
    // names in the per-network table were set by the engine; restore the title
    *p.name.lock().unwrap() = final_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    *p.path.lock().unwrap() = final_path.to_string_lossy().to_string();

    // join / convert
    if files.len() == 1 && !job.audio_only {
        let _ = std::fs::remove_file(&final_path);
        if let Err(e) = std::fs::rename(&files[0], &final_path) {
            return Some(Outcome::Failed { path: Some(final_path), error: format!("Can't rename file: {e}"), remaining: None });
        }
    } else {
        p.set_phase("processing");
        let stem = final_path.file_stem().and_then(|s| s.to_str()).unwrap_or("video").to_string();
        let tmp = final_path.with_file_name(format!("{stem}.nftmp.{out_ext}"));
        let mut a: Vec<String> = vec!["-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into()];
        for f in &files {
            a.push("-i".into());
            a.push(f.to_string_lossy().to_string());
        }
        if job.audio_only {
            a.push("-vn".into());
            let src_ext = pieces[0].ext.as_str();
            let codec: &[&str] = match out_ext.as_str() {
                "m4a" if src_ext == "m4a" || src_ext == "mp4" => &["-c:a", "copy"],
                "m4a" => &["-c:a", "aac", "-b:a", "192k"],
                "opus" if pieces[0].acodec.contains("opus") => &["-c:a", "copy"],
                "opus" => &["-c:a", "libopus", "-b:a", "160k"],
                _ => &["-c:a", "libmp3lame", "-q:a", "2"],
            };
            a.extend(codec.iter().map(|x| x.to_string()));
        } else {
            a.extend(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"].iter().map(|x| x.to_string()));
            if out_ext == "mp4" {
                a.extend(["-movflags", "+faststart"].iter().map(|x| x.to_string()));
            }
        }
        a.push(tmp.to_string_lossy().to_string());
        let mut cmd = tools.command("ffmpeg");
        cmd.args(&a).stdout(Stdio::null()).stderr(Stdio::piped());
        let out = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                let _ = std::fs::remove_file(&tmp);
                return Some(Outcome::Paused { path: Some(final_path), remaining: None });
            }
            r = cmd.output() => r,
        };
        match out {
            Ok(o) if o.status.success() => {
                let _ = std::fs::remove_file(&final_path);
                if let Err(e) = std::fs::rename(&tmp, &final_path) {
                    return Some(Outcome::Failed { path: Some(final_path), error: format!("Can't rename file: {e}"), remaining: None });
                }
                for f in &files {
                    let _ = std::fs::remove_file(f);
                }
            }
            Ok(o) => {
                let _ = std::fs::remove_file(&tmp);
                let err = last_error(&String::from_utf8_lossy(&o.stderr));
                return Some(Outcome::Failed { path: Some(final_path), error: format!("Couldn't join video and audio: {err}"), remaining: None });
            }
            Err(e) => {
                return Some(Outcome::Failed { path: Some(final_path), error: format!("ffmpeg is missing: {e}"), remaining: None })
            }
        }
    }
    let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    p.total.store(size, Ordering::Relaxed);
    p.done.store(size, Ordering::Relaxed);
    p.set_phase("");
    Some(Outcome::Done(final_path))
}

/// Let yt-dlp download it (single network, but handles every kind of stream).
async fn ytdlp_download(
    tools: &Tools,
    settings: &Settings,
    job: &MediaJob,
    primary: Option<IpAddr>,
    ctx: Ctx,
    streams: usize,
) -> Outcome {
    if !tools.has("yt-dlp") {
        return Outcome::Failed { path: None, error: "The video downloader (yt-dlp) is missing.".into(), remaining: None };
    }
    let p = ctx.progress.clone();
    let _ = std::fs::create_dir_all(&job.folder);
    let mut a = common_args(settings, primary);
    a.extend(selector(settings, &job.quality, job.audio_only));
    a.extend(
        [
            "--no-playlist", "--newline", "--progress", "--no-simulate", "--windows-filenames", "--no-mtime",
            "--progress-template", "download:NFP|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s",
            "--print", "after_move:NFPATH|%(filepath)s",
            "-P",
        ]
        .iter()
        .map(|x| x.to_string()),
    );
    a.push(job.folder.to_string_lossy().to_string());
    a.push("-o".into());
    a.push("%(title).150B.%(ext)s".into());
    a.push("--concurrent-fragments".into());
    a.push(streams.clamp(1, 16).to_string());
    let ff = tools.exe("ffmpeg");
    if ff.is_absolute() {
        a.push("--ffmpeg-location".into());
        a.push(ff.to_string_lossy().to_string());
    }
    let limit = settings.speed_limit_kbps;
    if limit > 0 {
        a.push("--limit-rate".into());
        a.push(format!("{limit}K"));
    }
    if job.audio_only {
        a.extend(["-x", "--audio-format", settings.audio_format.as_str(), "--audio-quality", "0"].iter().map(|x| x.to_string()));
    } else {
        a.push("--merge-output-format".into());
        a.push(if settings.prefer_mp4 { "mp4".into() } else { "mkv".into() });
    }
    if settings.subtitles && !job.audio_only {
        a.extend(["--write-subs", "--embed-subs", "--sub-langs", settings.subtitle_langs.as_str()].iter().map(|x| x.to_string()));
    }
    if settings.embed_thumbnail {
        a.extend(["--embed-thumbnail", "--convert-thumbnails", "jpg"].iter().map(|x| x.to_string()));
    }
    a.push("--".into());
    a.push(job.url.clone());

    let mut cmd = tools.command("yt-dlp");
    cmd.args(&a).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::Failed { path: None, error: format!("Couldn't start yt-dlp: {e}"), remaining: None },
    };
    let stderr_lines: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    if let Some(err) = child.stderr.take() {
        let store = stderr_lines.clone();
        tokio::spawn(async move {
            let mut r = BufReader::new(err);
            let mut buf = Vec::new();
            while let Ok(n) = r.read_until(b'\n', &mut buf).await {
                if n == 0 {
                    break;
                }
                let mut q = store.lock().unwrap();
                q.push_back(String::from_utf8_lossy(&buf).trim().to_string());
                if q.len() > 40 {
                    q.pop_front();
                }
                buf.clear();
            }
        });
    }
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut buf = Vec::new();
    let (mut base, mut last_done, mut last_total) = (0u64, 0u64, 0u64);
    let mut final_path: Option<PathBuf> = job.existing_path.clone();
    p.set_phase("");
    loop {
        buf.clear();
        let n = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                let _ = child.kill().await;
                return Outcome::Paused { path: final_path, remaining: None };
            }
            r = out.read_until(b'\n', &mut buf) => r.unwrap_or(0),
        };
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf).trim().to_string();
        if let Some(rest) = line.strip_prefix("NFP|") {
            let parts: Vec<&str> = rest.split('|').collect();
            let num = |i: usize| parts.get(i).and_then(|x| x.parse::<f64>().ok()).map(|f| f as u64);
            let done = num(0).unwrap_or(0);
            let total = num(1).or_else(|| num(2)).unwrap_or(0);
            if done + 1024 < last_done {
                base += last_total.max(last_done); // a new file (audio after video) started
            }
            last_done = done;
            last_total = total;
            p.done.store(base + done, Ordering::Relaxed);
            p.total.store(base + total.max(done), Ordering::Relaxed);
            p.set_phase(if total > 0 && done >= total { "processing" } else { "" });
        } else if let Some(path) = line.strip_prefix("NFPATH|") {
            final_path = Some(PathBuf::from(path));
            *p.path.lock().unwrap() = path.to_string();
            *p.name.lock().unwrap() =
                Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        }
    }
    let status = child.wait().await;
    let ok = status.map(|s| s.success()).unwrap_or(false);
    if ok {
        let path = final_path.unwrap_or_else(|| job.folder.clone());
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(p.done.load(Ordering::Relaxed));
        p.total.store(size, Ordering::Relaxed);
        p.done.store(size, Ordering::Relaxed);
        p.set_phase("");
        Outcome::Done(path)
    } else {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let text = stderr_lines.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n");
        Outcome::Failed { path: final_path, error: last_error(&text), remaining: None }
    }
}

pub async fn update_ytdlp(tools: &Tools) -> Result<String, String> {
    let mut cmd = tools.command("yt-dlp");
    cmd.arg("-U").stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(180), cmd.output())
        .await
        .map_err(|_| "Update timed out".to_string())?
        .map_err(|e| format!("Couldn't start yt-dlp: {e}"))?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
    if out.status.success() { Ok(last) } else { Err(last) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Progress, Shared};
    use tokio_util::sync::CancellationToken;

    fn ctx() -> Ctx {
        Ctx { cancel: CancellationToken::new(), progress: Arc::new(Progress::default()), shared: Arc::new(Shared::new()) }
    }
    fn nets() -> Vec<Network> {
        let ip: std::net::Ipv4Addr = std::env::var("NF_IP").unwrap().parse().unwrap();
        vec![
            Network { id: "a".into(), name: "A".into(), ip, kind: "ethernet".into(), internet: true },
            Network { id: "b".into(), name: "B".into(), ip, kind: "wifi".into(), internet: true },
        ]
    }
    fn streams_of(path: &Path) -> String {
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>().join(",")
    }
    fn job(url: String, dir: &Path, audio: bool) -> MediaJob {
        MediaJob { url, quality: "1080".into(), audio_only: audio, folder: dir.to_path_buf(), title_hint: "t".into(), existing_path: None, resume_piece: None }
    }

    /// A video pauses in the middle of its first part, then continues from there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn video_pause_resume() {
        let Ok(bin) = std::env::var("NF_FAKEBIG") else { return };
        let tools = Tools { bin: PathBuf::from(bin) };
        let s = Settings::default();
        let dir = std::env::temp_dir().join(format!("nfvid{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = ctx();
        let cc = c.cancel.clone();
        let pp = c.progress.clone();
        tokio::spawn(async move {
            while pp.done.load(Ordering::Relaxed) < 300 << 20 { tokio::time::sleep(Duration::from_millis(100)).await; }
            cc.cancel();
        });
        let out = run_media(&tools, &s, job("https://www.youtube.com/watch?v=b1".into(), &dir, false), &nets(), c.clone(), 4).await;
        let Outcome::Paused { path: Some(path), remaining: Some(rem) } = out else { panic!("expected pause with saved ranges: {out:?}") };
        let size = c.progress.checkpoint.lock().unwrap().as_ref().map(|c| c.size).unwrap();
        let saved = size - rem.iter().map(|(a, b)| b - a + 1).sum::<u64>();
        println!("paused video at {} MB, saved {} MB of part 1 ({} MB)", c.progress.done.load(Ordering::Relaxed) >> 20, saved >> 20, size >> 20);
        // continue: it must start near where it stopped, not from 0
        let c2 = ctx();
        let cc = c2.cancel.clone();
        let pp = c2.progress.clone();
        let first = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let f2 = first.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let d = pp.done.load(Ordering::Relaxed);
                if d > 0 && f2.load(Ordering::Relaxed) == 0 { f2.store(d, Ordering::Relaxed); }
                if d > 600 << 20 { cc.cancel(); return; }
            }
        });
        let mut j = job("https://www.youtube.com/watch?v=b1".into(), &dir, false);
        j.existing_path = Some(path);
        j.resume_piece = Some((size, rem));
        let out = run_media(&tools, &s, j, &nets(), c2.clone(), 4).await;
        println!("after continuing, progress started at {} MB; outcome: {}", first.load(Ordering::Relaxed) >> 20,
            if matches!(out, Outcome::Paused { remaining: Some(_), .. }) { "paused again with saved ranges" } else { "other" });
        assert!(first.load(Ordering::Relaxed) >= saved, "must continue from the saved point");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real YouTube check (needs internet): analyze, then download at the default quality.
    #[tokio::test]
    async fn youtube_real() {
        let Ok(url) = std::env::var("NF_YT_URL") else { return };
        let tools = Tools { bin: PathBuf::from(std::env::var("NF_BIN").unwrap_or("/nonexistent".into())) };
        let s = Settings::default();
        let info = analyze(&tools, &s, &url).await.expect("analyze");
        println!("YT analyze: title={:?} duration={}s qualities={:?}", info.title, info.duration, info.heights);
        let dir = std::env::temp_dir().join(format!("nfyt{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let c = ctx();
        let out = run_media(&tools, &s, job(url.clone(), &dir, false), &[], c.clone(), 4).await;
        let Outcome::Done(p) = out else { panic!("YT download: {out:?}") };
        println!("YT video -> {} ({} KB) [{}]", p.file_name().unwrap().to_string_lossy(), std::fs::metadata(&p).unwrap().len() / 1024, streams_of(&p));
        let out = run_media(&tools, &s, job(url, &dir, true), &[], ctx(), 4).await;
        let Outcome::Done(p) = out else { panic!("YT music: {out:?}") };
        println!("YT music -> {} ({} KB) [{}]", p.file_name().unwrap().to_string_lossy(), std::fs::metadata(&p).unwrap().len() / 1024, streams_of(&p));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn real_ytdlp_and_merge() {
        let Ok(ip) = std::env::var("NF_IP") else { return };
        let real = Tools { bin: PathBuf::from("/nonexistent") };
        let s = Settings::default();
        let url = format!("http://{ip}:8765/clip.mp4");
        let dir = std::env::temp_dir().join(format!("nfmedia{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // 1. analyze
        let info = analyze(&real, &s, &url).await.expect("analyze");
        println!("analyze: title={:?} heights={:?}", info.title, info.heights);
        assert!(!info.title.is_empty());

        // 2. fused path: NetFuse downloads the file itself over both networks
        let c = ctx();
        let out = run_media(&real, &s, job(url.clone(), &dir, false), &nets(), c.clone(), 3).await;
        let Outcome::Done(p) = out else { panic!("fused: {out:?}") };
        println!("fused -> {} [{}]", p.display(), streams_of(&p));
        assert_eq!(streams_of(&p), "video,audio");
        for u in c.progress.nets.lock().unwrap().iter() {
            println!("  {}: {} bytes", u.name, u.bytes.load(Ordering::Relaxed));
        }

        // 3. music only -> mp3 via ffmpeg
        let out = run_media(&real, &s, job(url.clone(), &dir, true), &nets(), ctx(), 3).await;
        let Outcome::Done(p) = out else { panic!("audio: {out:?}") };
        println!("audio -> {} [{}]", p.display(), streams_of(&p));
        assert!(p.extension().unwrap() == "mp3");
        assert_eq!(streams_of(&p), "audio");

        // 4. yt-dlp's own downloader (forced by subtitles setting)
        let mut s2 = Settings::default();
        s2.subtitles = true;
        let c = ctx();
        let out = run_media(&real, &s2, job(url.clone(), &dir.join("y"), false), &nets()[..1], c.clone(), 3).await;
        let Outcome::Done(p) = out else { panic!("ytdlp path: {out:?}") };
        println!("yt-dlp path -> {} ({} bytes reported)", p.display(), c.progress.done.load(Ordering::Relaxed));
        assert!(p.exists());

        // 5. separate video + audio joined with ffmpeg (fake yt-dlp gives two formats)
        let fake = Tools { bin: PathBuf::from(std::env::var("NF_FAKEBIN").unwrap()) };
        let out = run_media(&fake, &s, job("https://www.youtube.com/watch?v=x1".into(), &dir.join("m"), false), &nets(), ctx(), 3).await;
        let Outcome::Done(p) = out else { panic!("merge: {out:?}") };
        println!("merged -> {} [{}]", p.display(), streams_of(&p));
        assert_eq!(streams_of(&p), "video,audio");
        let left: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 1, "temp pieces left behind: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
