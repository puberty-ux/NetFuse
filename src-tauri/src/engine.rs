//! The multi-network download engine.
//!
//! A file is cut into pieces that are fetched with HTTP Range requests. Every
//! network gets its own HTTP client bound to that network's IP address, and
//! runs several streams. Fast networks simply take more pieces. When no pieces
//! are left, idle streams split the biggest piece still downloading (racing
//! slow chunks), so a slow phone link never holds up the end of a download.

use crate::limiter::Limiter;
use crate::net::Network;
use crate::util::{category_for, part_path, short_err, unique_path, write_at};
use reqwest::{header, Client, StatusCode};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub const CHUNK: u64 = 4 * 1024 * 1024;
const MIN_SPLIT: u64 = 1024 * 1024;
const STALL: Duration = Duration::from_secs(30);
const MAX_FAILS: u32 = 6;
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

// ---------------------------------------------------------------- shared state

/// App-wide counters and limiters, shared by every download.
pub struct Shared {
    pub global: Limiter,
    net_limits: Mutex<HashMap<String, Arc<Limiter>>>,
    net_bytes: Mutex<HashMap<String, Arc<AtomicU64>>>,
}

impl Shared {
    pub fn new() -> Self {
        Shared { global: Limiter::new(0), net_limits: Mutex::new(HashMap::new()), net_bytes: Mutex::new(HashMap::new()) }
    }
    pub fn limiter_for(&self, id: &str) -> Arc<Limiter> {
        self.net_limits.lock().unwrap().entry(id.to_string()).or_insert_with(|| Arc::new(Limiter::new(0))).clone()
    }
    pub fn bytes_for(&self, id: &str) -> Arc<AtomicU64> {
        self.net_bytes.lock().unwrap().entry(id.to_string()).or_default().clone()
    }
    pub fn net_bytes_snapshot(&self) -> HashMap<String, u64> {
        self.net_bytes.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.load(Ordering::Relaxed))).collect()
    }
}

/// How much one network contributed to one download.
pub struct NetUse {
    pub id: String,
    pub name: String,
    pub bytes: AtomicU64,
    pub status: Mutex<String>,
}

/// Where a download got to, saved so a crash loses at most a few seconds.
///
/// Two versions, because two kinds of crash lose different things:
/// - NetFuse crashes or is force-closed: everything it wrote is still kept by Windows,
///   so `remaining` (refreshed every 5 s, cheap) is right.
/// - Power cut or Windows crash: only data flushed to the disk survives, so
///   `flushed` (refreshed every 10 s, after a flush) is the one to trust.
/// Flushing every 5 s was tested and made big downloads up to 15x slower.
#[derive(Clone, Debug)]
pub struct Checkpoint {
    pub size: u64,
    /// byte ranges still missing (inclusive ends), counting what was written
    pub remaining: Vec<(u64, u64)>,
    /// byte ranges still missing, counting only what was flushed to the disk
    pub flushed: Option<Vec<(u64, u64)>>,
}

/// How often the checkpoint is refreshed.
pub const CHECKPOINT_EVERY: Duration = Duration::from_secs(5);
/// How often written data is flushed to the disk (every Nth checkpoint).
pub const FLUSH_EVERY_N: u32 = 2;

/// Live progress of one download, read by the window every half second.
#[derive(Default)]
pub struct Progress {
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub name: Mutex<String>,
    pub path: Mutex<String>,
    pub phase: Mutex<String>,
    pub nets: Mutex<Vec<Arc<NetUse>>>,
    pub checkpoint: Mutex<Option<Checkpoint>>,
    /// the server allows only one connection: a pause or crash means starting over
    pub no_resume: AtomicBool,
}

impl Progress {
    pub fn set_phase(&self, p: &str) {
        *self.phase.lock().unwrap() = p.to_string();
    }
}

#[derive(Clone)]
pub struct Ctx {
    pub cancel: CancellationToken,
    pub progress: Arc<Progress>,
    pub shared: Arc<Shared>,
}

// ---------------------------------------------------------------- jobs

pub enum Dest {
    /// exact final path (resume, or video parts)
    File(PathBuf),
    /// pick a name from the server inside this folder
    Folder { dir: PathBuf, sort: bool, name_hint: Option<String> },
}

pub struct DirectJob {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub dest: Dest,
    /// byte ranges still missing, when resuming
    pub resume: Option<Vec<(u64, u64)>>,
    pub expected_size: Option<u64>,
    pub streams: usize,
    /// false when several files add up to one progress bar (videos)
    pub set_total: bool,
    /// save checkpoints so a pause or crash can continue this file
    pub checkpoint: bool,
}

#[derive(Debug)]
pub enum Outcome {
    Done(PathBuf),
    Paused { path: Option<PathBuf>, remaining: Option<Vec<(u64, u64)>> },
    Failed { path: Option<PathBuf>, error: String, remaining: Option<Vec<(u64, u64)>> },
}

#[derive(Clone, Debug)]
pub struct ProbeInfo {
    pub final_url: String,
    pub size: Option<u64>,
    pub ranges: bool,
    pub filename: String,
    pub content_type: String,
}

// ---------------------------------------------------------------- http helpers

pub fn client_for(ip: Option<IpAddr>) -> Client {
    Client::builder()
        .user_agent(USER_AGENT)
        .no_proxy()
        .connect_timeout(Duration::from_secs(12))
        .pool_idle_timeout(Duration::from_secs(20))
        .local_address(ip)
        .build()
        .unwrap_or_else(|_| Client::new())
}

fn with_headers(mut req: reqwest::RequestBuilder, headers: &[(String, String)]) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        let lk = k.to_lowercase();
        if lk == "range" || lk == "accept-encoding" || lk == "host" || lk == "content-length" {
            continue;
        }
        req = req.header(k.as_str(), v.as_str());
    }
    req
}

pub fn filename_from(url: &reqwest::Url, headers: &header::HeaderMap) -> String {
    if let Some(cd) = headers.get(header::CONTENT_DISPOSITION).and_then(|v| v.to_str().ok()) {
        let re_star = regex::Regex::new(r#"(?i)filename\*\s*=\s*[^']*'[^']*'([^;]+)"#).unwrap();
        if let Some(m) = re_star.captures(cd) {
            let raw = m[1].trim().trim_matches('"');
            let dec = percent_encoding::percent_decode_str(raw).decode_utf8_lossy().to_string();
            if !dec.is_empty() {
                return crate::util::safe_filename(&dec);
            }
        }
        let re = regex::Regex::new(r#"(?i)filename\s*=\s*"?([^";]+)"?"#).unwrap();
        if let Some(m) = re.captures(cd) {
            return crate::util::safe_filename(m[1].trim());
        }
    }
    let last = url.path_segments().and_then(|s| s.filter(|p| !p.is_empty()).last()).unwrap_or("");
    let dec = percent_encoding::percent_decode_str(last).decode_utf8_lossy().to_string();
    if dec.is_empty() {
        let host = url.host_str().unwrap_or("download");
        return crate::util::safe_filename(&format!("{host}.html"));
    }
    crate::util::safe_filename(&dec)
}

/// Ask the server for size, name and whether it allows split downloads.
pub async fn probe(client: &Client, url: &str, headers: &[(String, String)]) -> Result<ProbeInfo, String> {
    let req = with_headers(client.get(url).header(header::RANGE, "bytes=0-0"), headers);
    let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
        .await
        .map_err(|_| "no answer (timed out)".to_string())?
        .map_err(short_err)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("server answered {status}"));
    }
    let h = resp.headers();
    let content_type = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let (size, ranges) = if status == StatusCode::PARTIAL_CONTENT {
        let total = h
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|t| t.trim().parse::<u64>().ok());
        (total, total.is_some())
    } else {
        let len = h.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
        (len, false)
    };
    Ok(ProbeInfo {
        final_url: resp.url().to_string(),
        size,
        ranges,
        filename: filename_from(resp.url(), h),
        content_type,
    })
}

// ---------------------------------------------------------------- the plan

struct Seg {
    /// next byte to hand out to a stream
    pos: u64,
    /// bytes before this are written to the file (pos can be ahead while a write is in flight)
    committed: u64,
    end: u64, // inclusive
}

struct Plan {
    segs: Vec<Seg>,
    queue: VecDeque<usize>,
    active: HashSet<usize>,
}

impl Plan {
    fn remaining(&self, i: usize) -> u64 {
        let s = &self.segs[i];
        if s.pos > s.end { 0 } else { s.end - s.pos + 1 }
    }
    fn all_done(&self) -> bool {
        self.segs.iter().all(|s| s.pos > s.end)
    }
    /// Ranges not yet written to the file.
    fn left(&self) -> Vec<(u64, u64)> {
        self.segs.iter().filter(|s| s.committed <= s.end).map(|s| (s.committed, s.end)).collect()
    }
    fn next(&mut self) -> Option<usize> {
        while let Some(i) = self.queue.pop_front() {
            if self.remaining(i) > 0 {
                self.active.insert(i);
                return Some(i);
            }
        }
        // nothing queued: split the biggest piece still downloading
        let best = self.active.iter().copied().max_by_key(|&i| self.remaining(i))?;
        let rem = self.remaining(best);
        if rem < 2 * MIN_SPLIT {
            return None;
        }
        let mid = self.segs[best].pos + rem / 2;
        let end = self.segs[best].end;
        self.segs[best].end = mid - 1;
        self.segs.push(Seg { pos: mid, committed: mid, end });
        let i = self.segs.len() - 1;
        self.active.insert(i);
        Some(i)
    }
}

// ---------------------------------------------------------------- run

struct Route {
    id: String,
    name: String,
    ip: Option<IpAddr>,
}

struct Lane {
    client: Client,
    limiter: Arc<Limiter>,
    counter: Arc<AtomicU64>,
    usage: Arc<NetUse>,
    fails: AtomicU32,
    dead: AtomicBool,
}

struct Multi {
    url: String,
    headers: Vec<(String, String)>,
    file: File,
    plan: Mutex<Plan>,
    ctx: Ctx,
    last_err: Mutex<String>,
}

pub async fn run_direct(job: DirectJob, nets: &[Network], ctx: Ctx) -> Outcome {
    let routes: Vec<Route> = if nets.is_empty() {
        vec![Route { id: "default".into(), name: "Default connection".into(), ip: None }]
    } else {
        nets.iter().map(|n| Route { id: n.id.clone(), name: n.name.clone(), ip: Some(n.ip_addr()) }).collect()
    };
    let p = ctx.progress.clone();
    p.set_phase("connecting");

    // 1. test every network against this link, all at once
    let usages: Vec<Arc<NetUse>> = routes
        .iter()
        .map(|r| {
            Arc::new(NetUse { id: r.id.clone(), name: r.name.clone(), bytes: AtomicU64::new(0), status: Mutex::new("checking".into()) })
        })
        .collect();
    *p.nets.lock().unwrap() = usages.clone();

    let mut set = JoinSet::new();
    for (i, r) in routes.iter().enumerate() {
        let client = client_for(r.ip);
        let url = job.url.clone();
        let headers = job.headers.clone();
        set.spawn(async move {
            let res = probe(&client, &url, &headers).await;
            (i, client, res)
        });
    }
    let mut results: Vec<Option<(Client, Result<ProbeInfo, String>)>> = (0..routes.len()).map(|_| None).collect();
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => {
                set.abort_all();
                return Outcome::Paused { path: None, remaining: job.resume.clone() };
            }
            next = set.join_next() => match next {
                Some(Ok((i, c, r))) => results[i] = Some((c, r)),
                Some(Err(_)) => {}
                None => break,
            }
        }
    }

    let mut lanes: Vec<Arc<Lane>> = Vec::new();
    let mut info: Option<ProbeInfo> = None;
    let mut first_err = String::new();
    for (i, r) in results.into_iter().enumerate() {
        let usage = usages[i].clone();
        match r {
            Some((client, Ok(pi))) => {
                *usage.status.lock().unwrap() = "ready".into();
                if info.is_none() {
                    info = Some(pi);
                }
                lanes.push(Arc::new(Lane {
                    client,
                    limiter: ctx.shared.limiter_for(&routes[i].id),
                    counter: ctx.shared.bytes_for(&routes[i].id),
                    usage,
                    fails: AtomicU32::new(0),
                    dead: AtomicBool::new(false),
                }));
            }
            Some((_, Err(e))) => {
                *usage.status.lock().unwrap() = "can't reach".into();
                if first_err.is_empty() {
                    first_err = e;
                }
            }
            None => *usage.status.lock().unwrap() = "can't reach".into(),
        }
    }
    {
        let st: Vec<String> = usages.iter().map(|u| format!("{}={}", u.name, u.status.lock().unwrap())).collect();
        match &info {
            Some(i) => crate::util::log(format!("  check: size={:?} split_allowed={} networks: {}", i.size, i.ranges, st.join(", "))),
            None => crate::util::log(format!("  check failed: {first_err} networks: {}", st.join(", "))),
        }
    }
    let Some(info) = info else {
        return Outcome::Failed {
            path: None,
            error: format!("None of your connections could reach this link ({first_err})"),
            remaining: job.resume.clone(),
        };
    };

    // 2. where to save
    let mut resume = job.resume.clone();
    if let (Some(exp), Some(sz)) = (job.expected_size, info.size) {
        if exp != sz {
            crate::util::log(format!("  file size changed on the server ({exp} -> {sz}): starting over"));
            resume = None; // the file changed on the server: start over
        }
    }
    let path = match &job.dest {
        Dest::File(p) => p.clone(),
        Dest::Folder { dir, sort, name_hint } => {
            let name = name_hint.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| info.filename.clone());
            let folder = if *sort { dir.join(category_for(&name)) } else { dir.clone() };
            if let Err(e) = std::fs::create_dir_all(&folder) {
                return Outcome::Failed { path: None, error: format!("Can't create folder: {e}"), remaining: None };
            }
            unique_path(&folder, &name)
        }
    };
    if job.set_total {
        *p.name.lock().unwrap() = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        *p.path.lock().unwrap() = path.to_string_lossy().to_string();
        p.total.store(info.size.unwrap_or(0), Ordering::Relaxed);
    }
    let part = part_path(&path);
    p.set_phase("");

    // 3. one stream only when the server can't split
    let size = match info.size {
        Some(s) if info.ranges && s > 0 => s,
        _ => {
            crate::util::log("  this server allows one connection only: a pause or crash will start over");
            p.no_resume.store(true, Ordering::Relaxed);
            for l in lanes.iter().skip(1) {
                *l.usage.status.lock().unwrap() = "not used".into();
            }
            return single(&path, &part, &lanes[0], &info.final_url, &job.headers, &ctx, job.set_total).await;
        }
    };

    // 4. split download
    let fresh = resume.is_none() || !part.exists();
    crate::util::log(format!(
        "  start: {} (saved ranges: {}, .part file present: {}) -> {}",
        path.display(),
        resume.as_ref().map(|r| r.len().to_string()).unwrap_or("none".into()),
        part.exists(),
        if fresh { "from the beginning" } else { "continuing" }
    ));
    let file = match OpenOptions::new().read(true).write(true).create(true).truncate(fresh).open(&part) {
        Ok(f) => f,
        Err(e) => return Outcome::Failed { path: Some(path), error: format!("Can't write file: {e}"), remaining: None },
    };
    if fresh {
        if let Err(e) = file.set_len(size) {
            return Outcome::Failed { path: Some(path), error: format!("Not enough disk space? {e}"), remaining: None };
        }
    }
    let ranges: Vec<(u64, u64)> = if fresh {
        (0..size).step_by(CHUNK as usize).map(|s| (s, (s + CHUNK).min(size) - 1)).collect()
    } else {
        resume.clone().unwrap_or_default()
    };
    let missing: u64 = ranges.iter().map(|(a, b)| b - a + 1).sum();
    if job.set_total {
        p.done.store(size - missing.min(size), Ordering::Relaxed);
    }
    let plan = Plan {
        queue: (0..ranges.len()).collect(),
        segs: ranges.into_iter().map(|(pos, end)| Seg { pos, committed: pos, end }).collect(),
        active: HashSet::new(),
    };
    let multi = Arc::new(Multi {
        url: info.final_url.clone(),
        headers: job.headers.clone(),
        file,
        plan: Mutex::new(plan),
        ctx: ctx.clone(),
        last_err: Mutex::new(String::new()),
    });

    if job.checkpoint {
        *p.checkpoint.lock().unwrap() = Some(Checkpoint { size, remaining: multi.plan.lock().unwrap().left(), flushed: None });
    }
    let saver_stop = CancellationToken::new();
    let saver = if job.checkpoint {
        let (m, stop) = (multi.clone(), saver_stop.clone());
        Some(tokio::spawn(async move {
            let mut tick = 0u32;
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(CHECKPOINT_EVERY) => {}
                }
                tick += 1;
                let remaining = m.plan.lock().unwrap().left();
                let mut flushed = m.ctx.progress.checkpoint.lock().unwrap().as_ref().and_then(|c| c.flushed.clone());
                if tick % FLUSH_EVERY_N == 0 {
                    // what was written before the flush is on the disk after it
                    let m2 = m.clone();
                    #[cfg(test)]
                    let skip = std::env::var("NF_NO_SYNC").is_ok();
                    #[cfg(not(test))]
                    let skip = false;
                    let ok = skip || matches!(tokio::task::spawn_blocking(move || m2.file.sync_data()).await, Ok(Ok(())));
                    if ok {
                        flushed = Some(remaining.clone());
                    }
                }
                *m.ctx.progress.checkpoint.lock().unwrap() = Some(Checkpoint { size, remaining, flushed });
            }
        }))
    } else {
        None
    };

    let mut workers = JoinSet::new();
    for lane in &lanes {
        *lane.usage.status.lock().unwrap() = "downloading".into();
        for _ in 0..job.streams.max(1) {
            let m = multi.clone();
            let l = lane.clone();
            workers.spawn(async move { worker(m, l).await });
        }
    }
    while workers.join_next().await.is_some() {}
    saver_stop.cancel();
    if let Some(h) = saver {
        let _ = h.await;
    }

    let (done, left) = {
        let plan = multi.plan.lock().unwrap();
        (plan.all_done(), plan.left())
    };
    let err = multi.last_err.lock().unwrap().clone();
    if !done {
        // stopping (pause, error, app closing): flush once so the saved ranges survive a power cut
        let m2 = multi.clone();
        let _ = tokio::task::spawn_blocking(move || m2.file.sync_data()).await;
        if job.checkpoint {
            *p.checkpoint.lock().unwrap() = Some(Checkpoint { size, remaining: left.clone(), flushed: Some(left.clone()) });
        }
    }
    {
        let missing: u64 = left.iter().map(|(a, b)| b - a + 1).sum();
        crate::util::log(format!("  stop: done={done} cancelled={} still missing={} MB ({} ranges) {err}",
            ctx.cancel.is_cancelled(), missing >> 20, left.len()));
    }
    drop(multi); // closes the file
    for lane in &lanes {
        let mut s = lane.usage.status.lock().unwrap();
        if *s == "downloading" {
            *s = if done { "done".into() } else { "stopped".into() };
        }
    }
    if done {
        let _ = std::fs::remove_file(&path);
        return match std::fs::rename(&part, &path) {
            Ok(_) => Outcome::Done(path),
            Err(e) => Outcome::Failed { path: Some(path), error: format!("Can't rename file: {e}"), remaining: Some(vec![]) },
        };
    }
    if ctx.cancel.is_cancelled() {
        Outcome::Paused { path: Some(path), remaining: Some(left) }
    } else {
        Outcome::Failed {
            path: Some(path),
            error: if err.is_empty() { "All connections failed".into() } else { format!("All connections failed: {err}") },
            remaining: Some(left),
        }
    }
}

async fn worker(m: Arc<Multi>, lane: Arc<Lane>) {
    loop {
        if m.ctx.cancel.is_cancelled() || lane.dead.load(Ordering::Relaxed) {
            return;
        }
        let next = {
            let mut plan = m.plan.lock().unwrap();
            if plan.all_done() {
                return;
            }
            plan.next()
        };
        let Some(i) = next else {
            tokio::select! {
                _ = m.ctx.cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(150)) => continue,
            }
        };
        match fetch(&m, &lane, i).await {
            Ok(()) => lane.fails.store(0, Ordering::Relaxed),
            Err(e) => {
                {
                    let mut plan = m.plan.lock().unwrap();
                    plan.active.remove(&i);
                    if plan.remaining(i) > 0 {
                        plan.queue.push_back(i);
                    }
                }
                *m.last_err.lock().unwrap() = format!("{}: {e}", lane.usage.name);
                let fails = lane.fails.fetch_add(1, Ordering::Relaxed) + 1;
                if fails >= MAX_FAILS {
                    if !lane.dead.swap(true, Ordering::Relaxed) {
                        *lane.usage.status.lock().unwrap() = "dropped".into();
                    }
                    return;
                }
                tokio::select! {
                    _ = m.ctx.cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(fails.min(5) as u64)) => {}
                }
            }
        }
    }
}

async fn fetch(m: &Multi, lane: &Lane, i: usize) -> Result<(), String> {
    let (start, end) = {
        let plan = m.plan.lock().unwrap();
        (plan.segs[i].pos, plan.segs[i].end)
    };
    if start > end {
        m.plan.lock().unwrap().active.remove(&i);
        return Ok(());
    }
    let req = with_headers(lane.client.get(&m.url).header(header::RANGE, format!("bytes={start}-{end}")), &m.headers);
    let mut resp = tokio::select! {
        _ = m.ctx.cancel.cancelled() => { m.plan.lock().unwrap().active.remove(&i); return Ok(()); }
        r = tokio::time::timeout(Duration::from_secs(20), req.send()) => {
            r.map_err(|_| "no answer".to_string())?.map_err(short_err)?
        }
    };
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return Err(format!("server answered {} instead of 206", resp.status()));
    }
    let cr_start = resp
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim_start_matches("bytes").trim().split('-').next().map(|s| s.trim().to_string()))
        .and_then(|s| s.parse::<u64>().ok());
    if cr_start != Some(start) {
        return Err("server sent the wrong part of the file".into());
    }
    loop {
        let chunk = tokio::select! {
            _ = m.ctx.cancel.cancelled() => break,
            r = tokio::time::timeout(STALL, resp.chunk()) => match r {
                Err(_) => return Err("connection stalled".into()),
                Ok(Err(e)) => return Err(short_err(e)),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(c))) => c,
            }
        };
        // reserve the bytes we are about to write
        let (off, len, reached_end) = {
            let mut plan = m.plan.lock().unwrap();
            let s = &mut plan.segs[i];
            if s.pos > s.end {
                (0, 0, true)
            } else {
                let allowed = s.end - s.pos + 1;
                let len = (chunk.len() as u64).min(allowed);
                let off = s.pos;
                s.pos += len;
                (off, len as usize, s.pos > s.end)
            }
        };
        if len == 0 {
            break;
        }
        let limited = async {
            m.ctx.shared.global.take(len).await;
            lane.limiter.take(len).await;
        };
        tokio::select! {
            _ = m.ctx.cancel.cancelled() => {
                m.plan.lock().unwrap().segs[i].pos = off; // not written: give the bytes back
                break;
            }
            _ = limited => {}
        }
        if let Err(e) = write_at(&m.file, &chunk[..len], off) {
            m.plan.lock().unwrap().segs[i].pos = off; // give the bytes back
            return Err(format!("disk error: {e}"));
        }
        let n = len as u64;
        m.plan.lock().unwrap().segs[i].committed = off + n;
        m.ctx.progress.done.fetch_add(n, Ordering::Relaxed);
        lane.usage.bytes.fetch_add(n, Ordering::Relaxed);
        lane.counter.fetch_add(n, Ordering::Relaxed);
        if reached_end {
            break;
        }
    }
    let left = {
        let mut plan = m.plan.lock().unwrap();
        plan.active.remove(&i);
        plan.remaining(i)
    };
    if left > 0 && !m.ctx.cancel.is_cancelled() {
        return Err("connection closed early".into());
    }
    Ok(())
}

/// Plain single-connection download for servers that don't allow splitting.
async fn single(
    path: &PathBuf,
    part: &PathBuf,
    lane: &Lane,
    url: &str,
    headers: &[(String, String)],
    ctx: &Ctx,
    set_total: bool,
) -> Outcome {
    let p = &ctx.progress;
    if set_total {
        p.done.store(0, Ordering::Relaxed);
    }
    *lane.usage.status.lock().unwrap() = "downloading".into();
    let fail = |e: String| Outcome::Failed { path: Some(path.clone()), error: e, remaining: None };
    let mut file = match File::create(part) {
        Ok(f) => f,
        Err(e) => return fail(format!("Can't write file: {e}")),
    };
    let req = with_headers(lane.client.get(url), headers);
    let mut resp = match tokio::time::timeout(Duration::from_secs(20), req.send()).await {
        Ok(Ok(r)) if r.status().is_success() => r,
        Ok(Ok(r)) => return fail(format!("server answered {}", r.status())),
        Ok(Err(e)) => return fail(short_err(e)),
        Err(_) => return fail("no answer (timed out)".into()),
    };
    loop {
        let chunk = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                *lane.usage.status.lock().unwrap() = "stopped".into();
                return Outcome::Paused { path: Some(path.clone()), remaining: None };
            }
            r = tokio::time::timeout(STALL, resp.chunk()) => match r {
                Err(_) => return fail("connection stalled".into()),
                Ok(Err(e)) => return fail(short_err(e)),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(c))) => c,
            }
        };
        let limited = async {
            ctx.shared.global.take(chunk.len()).await;
            lane.limiter.take(chunk.len()).await;
        };
        tokio::select! {
            _ = ctx.cancel.cancelled() => {
                *lane.usage.status.lock().unwrap() = "stopped".into();
                return Outcome::Paused { path: Some(path.clone()), remaining: None };
            }
            _ = limited => {}
        }
        if let Err(e) = file.write_all(&chunk) {
            return fail(format!("disk error: {e}"));
        }
        let n = chunk.len() as u64;
        p.done.fetch_add(n, Ordering::Relaxed);
        lane.usage.bytes.fetch_add(n, Ordering::Relaxed);
        lane.counter.fetch_add(n, Ordering::Relaxed);
    }
    drop(file);
    *lane.usage.status.lock().unwrap() = "done".into();
    if set_total {
        p.total.store(p.done.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    let _ = std::fs::remove_file(path);
    match std::fs::rename(part, path) {
        Ok(_) => Outcome::Done(path.clone()),
        Err(e) => fail(format!("Can't rename file: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Network;

    fn nets() -> Vec<Network> {
        let ip: std::net::Ipv4Addr = std::env::var("NF_TEST_IP").unwrap().parse().unwrap();
        vec![
            Network { id: "a".into(), name: "Net A".into(), ip, kind: "ethernet".into(), internet: true },
            Network { id: "b".into(), name: "Net B".into(), ip, kind: "wifi".into(), internet: true },
            Network { id: "bad".into(), name: "Broken".into(), ip: "10.9.9.9".parse().unwrap(), kind: "phone".into(), internet: true },
        ]
    }

    fn ctx() -> Ctx {
        Ctx { cancel: CancellationToken::new(), progress: Arc::new(Progress::default()), shared: Arc::new(Shared::new()) }
    }

    fn rss_mb() -> u64 {
        std::fs::read_to_string("/proc/self/status").ok().and_then(|s| {
            s.lines().find(|l| l.starts_with("VmRSS")).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok())
        }).unwrap_or(0) / 1024
    }

    fn cpu_secs() -> f64 {
        let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let f: Vec<&str> = s.rsplit(')').next().unwrap_or("").split_whitespace().collect();
        let t = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        (t(11) + t(12)) / 100.0
    }

    /// Crash test: kill the download at ~30% (no pause, no cleanup), then continue
    /// from the last saved checkpoint and finish. The caller compares checksums.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn crash_resume_big() {
        let Ok(url) = std::env::var("NF_BIG_URL") else { return };
        let size: u64 = std::env::var("NF_BIG_SIZE").unwrap().parse().unwrap();
        let dir = PathBuf::from(std::env::var("NF_BIG_DIR").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t0 = std::time::Instant::now();
        let cpu0 = cpu_secs();

        let c = ctx();
        let job = DirectJob { url: url.clone(), headers: vec![], dest: Dest::Folder { dir: dir.clone(), sort: false, name_hint: None },
            resume: None, expected_size: None, streams: 4, set_total: true, checkpoint: true };
        let nets_v = nets();
        let c2 = c.clone();
        let task = tokio::spawn(async move { run_direct(job, &nets_v, c2).await });
        let mut peak = 0;
        let kill_at: f64 = std::env::var("NF_KILL_AT").ok().and_then(|v| v.parse().ok()).unwrap_or(0.3);
        while (c.progress.done.load(Ordering::Relaxed) as f64) < size as f64 * kill_at {
            tokio::time::sleep(Duration::from_millis(200)).await;
            peak = peak.max(rss_mb());
        }
        task.abort(); // like the app being killed: nothing is cleaned up or saved
        let _ = task.await;
        let reached = c.progress.done.load(Ordering::Relaxed);
        let cp = c.progress.checkpoint.lock().unwrap().clone().expect("a checkpoint was saved");
        let saved = cp.size - cp.remaining.iter().map(|(a, b)| b - a + 1).sum::<u64>();
        let path = PathBuf::from(c.progress.path.lock().unwrap().clone());
        println!("[{:>5.1}s] killed at {} MB; last checkpoint covers {} MB ({} MB to redo); file known: {}",
            t0.elapsed().as_secs_f64(), reached >> 20, saved >> 20, (reached - saved) >> 20, path.display());
        assert!(saved <= reached);
        assert!(crate::util::part_path(&path).exists(), ".part file must be where the checkpoint says");

        let c = ctx();
        let job = DirectJob { url, headers: vec![], dest: Dest::File(path.clone()), resume: Some(cp.remaining),
            expected_size: Some(size), streams: 4, set_total: true, checkpoint: true };
        let out = run_direct(job, &nets(), c.clone()).await;
        assert!(matches!(out, Outcome::Done(_)), "resume {out:?}");
        peak = peak.max(rss_mb());
        let secs = t0.elapsed().as_secs_f64();
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        println!("[{:>5.1}s] finished after resume; files in folder: {:?}", secs, leftovers);
        println!("LOWEND peak_rss_mb={} cpu_seconds={:.1} wall_seconds={:.1} avg_MBps={:.0}",
            peak, cpu_secs() - cpu0, secs, (size >> 20) as f64 / secs);
        assert_eq!(leftovers.len(), 1, "no orphan files");
    }

    /// 10 GB stress test: pause at 25%, resume, server outage mid-way, retry, finish.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stress_big() {
        let Ok(url) = std::env::var("NF_BIG_URL") else { return };
        let size: u64 = std::env::var("NF_BIG_SIZE").unwrap().parse().unwrap();
        let dir = PathBuf::from(std::env::var("NF_BIG_DIR").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t0 = std::time::Instant::now();
        let mut peak = 0u64;

        // phase 1: start, pause at 25%
        let c = ctx();
        let (cc, pp) = (c.cancel.clone(), c.progress.clone());
        let mon = tokio::spawn(async move {
            let mut peak = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                peak = peak.max(rss_mb());
                if pp.done.load(Ordering::Relaxed) > size / 4 { cc.cancel(); return peak; }
            }
        });
        let job = DirectJob { url: url.clone(), headers: vec![], dest: Dest::Folder { dir: dir.clone(), sort: false, name_hint: None },
            resume: None, expected_size: None, streams: 4, set_total: true, checkpoint: true };
        let out = run_direct(job, &nets(), c.clone()).await;
        peak = peak.max(mon.await.unwrap());
        let (path, rem) = match out { Outcome::Paused { path: Some(p), remaining: Some(r) } => (p, r), o => panic!("phase1 {o:?}") };
        println!("[{:>5.1}s] phase 1 paused at {} MB, {} ranges left, peak RSS {} MB",
            t0.elapsed().as_secs_f64(), c.progress.done.load(Ordering::Relaxed) >> 20, rem.len(), peak);

        // phase 2: resume; at ~50% the server goes down for 20 s
        let c = ctx();
        let pp = c.progress.clone();
        let outage = tokio::spawn(async move {
            let mut peak = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                peak = peak.max(rss_mb());
                if pp.done.load(Ordering::Relaxed) > size / 2 { break; }
            }
            println!("[outage] server stopped at {} MB", pp.done.load(Ordering::Relaxed) >> 20);
            std::process::Command::new("sh").arg("-c").arg(std::env::var("NF_STOP").unwrap()).status().unwrap();
            tokio::time::sleep(Duration::from_secs(20)).await;
            std::process::Command::new("sh").arg("-c").arg(std::env::var("NF_START").unwrap()).status().unwrap();
            println!("[outage] server back");
            peak
        });
        let job = DirectJob { url: url.clone(), headers: vec![], dest: Dest::File(path.clone()), resume: Some(rem),
            expected_size: Some(size), streams: 4, set_total: true, checkpoint: true };
        let out = run_direct(job, &nets(), c.clone()).await;
        println!("[{:>5.1}s] phase 2 outcome: {}", t0.elapsed().as_secs_f64(), match &out {
            Outcome::Done(_) => "DONE (survived outage)".to_string(),
            Outcome::Failed { error, remaining, .. } => format!("FAILED: {error} ({} ranges left)", remaining.as_ref().map(|r| r.len()).unwrap_or(0)),
            Outcome::Paused { .. } => "paused".into() });
        peak = peak.max(outage.await.unwrap());
        let rem = match out {
            Outcome::Done(_) => None,
            Outcome::Failed { remaining, .. } => remaining,
            Outcome::Paused { remaining, .. } => remaining,
        };

        tokio::time::sleep(Duration::from_secs(2)).await;
        // phase 3: user presses Retry
        if let Some(rem) = rem {
            let c = ctx();
            let job = DirectJob { url, headers: vec![], dest: Dest::File(path.clone()), resume: Some(rem),
                expected_size: Some(size), streams: 4, set_total: true, checkpoint: true };
            let out = run_direct(job, &nets(), c.clone()).await;
            assert!(matches!(out, Outcome::Done(_)), "phase3 {out:?}");
            println!("[{:>5.1}s] phase 3 (retry) finished", t0.elapsed().as_secs_f64());
        }
        peak = peak.max(rss_mb());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        println!("DONE file={} size={} peak RSS {} MB", path.display(), size, peak);
    }

    #[tokio::test]
    async fn split_pause_resume() {
        let Ok(url) = std::env::var("NF_TEST_URL") else { return };
        let original = std::fs::read(std::env::var("NF_TEST_FILE").unwrap()).unwrap();
        let dir = std::env::temp_dir().join(format!("nftest{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // start, then pause shortly after
        let c1 = ctx();
        let canceller = c1.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            canceller.cancel();
        });
        let job = DirectJob {
            url: url.clone(), headers: vec![], dest: Dest::Folder { dir: dir.clone(), sort: true, name_hint: None },
            resume: None, expected_size: None, streams: 3, set_total: true, checkpoint: true,
        };
        let out = run_direct(job, &nets(), c1.clone()).await;
        let (path, remaining) = match out {
            Outcome::Paused { path: Some(p), remaining: Some(r) } => (p, r),
            other => panic!("expected pause, got {other:?}"),
        };
        let left: u64 = remaining.iter().map(|(a, b)| b - a + 1).sum();
        let done1 = c1.progress.done.load(Ordering::Relaxed);
        println!("paused at {} of {} bytes, {} ranges left", done1, original.len(), remaining.len());
        assert!(left > 0 && done1 > 0);
        assert_eq!(done1 + left, original.len() as u64);
        for u in c1.progress.nets.lock().unwrap().iter() {
            println!("  {}: {} bytes, {}", u.name, u.bytes.load(Ordering::Relaxed), u.status.lock().unwrap());
        }

        // resume and finish
        let c2 = ctx();
        let job = DirectJob {
            url, headers: vec![], dest: Dest::File(path.clone()), resume: Some(remaining),
            expected_size: Some(original.len() as u64), streams: 3, set_total: true, checkpoint: true,
        };
        match run_direct(job, &nets(), c2.clone()).await {
            Outcome::Done(p) => assert_eq!(p, path),
            other => panic!("expected done, got {other:?}"),
        }
        assert_eq!(c2.progress.done.load(Ordering::Relaxed), original.len() as u64);
        let got = std::fs::read(&path).unwrap();
        assert!(got == original, "file differs");
        assert!(path.to_string_lossy().contains("Compressed"), "sorted into folder: {}", path.display());
        for u in c2.progress.nets.lock().unwrap().iter() {
            println!("  {}: {} bytes, {}", u.name, u.bytes.load(Ordering::Relaxed), u.status.lock().unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
