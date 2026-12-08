//! Torrents and magnet links, using the bundled aria2 engine (controlled over its local JSON-RPC).

use crate::engine::{Ctx, NetUse, Outcome};
use crate::media::Tools;
use base64::Engine as _;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Running {
    child: tokio::process::Child,
    port: u16,
    secret: String,
}

pub struct Aria {
    state: tokio::sync::Mutex<Option<Running>>,
    client: reqwest::Client,
}

pub enum TorrentSource {
    Magnet(String),
    File(PathBuf),
}

pub struct TorrentJob {
    pub source: TorrentSource,
    pub dir: PathBuf,
    pub seed: bool,
}

pub fn magnet_name(magnet: &str) -> String {
    reqwest::Url::parse(magnet)
        .ok()
        .and_then(|u| u.query_pairs().find(|(k, _)| k == "dn").map(|(_, v)| v.to_string()))
        .unwrap_or_else(|| "Torrent".into())
}

fn secret() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.write_u32(std::process::id());
    format!("nf{:x}", h.finish())
}

impl Aria {
    pub fn new() -> Self {
        Aria {
            state: tokio::sync::Mutex::new(None),
            client: reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(15)).build().unwrap_or_default(),
        }
    }

    async fn endpoint(&self, tools: &Tools, limit_kbps: u64) -> Result<(u16, String), String> {
        let mut st = self.state.lock().await;
        if let Some(r) = st.as_mut() {
            if matches!(r.child.try_wait(), Ok(None)) {
                return Ok((r.port, r.secret.clone()));
            }
        }
        if !tools.has("aria2c") {
            return Err("The torrent engine (aria2) is missing. Reinstall NetFuse.".into());
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .map_err(|e| e.to_string())?;
        let secret = secret();
        let mut cmd = tools.command("aria2c");
        cmd.args([
            "--enable-rpc=true",
            "--rpc-listen-all=false",
            &format!("--rpc-listen-port={port}"),
            &format!("--rpc-secret={secret}"),
            &format!("--stop-with-process={}", std::process::id()),
            "--seed-time=0",
            "--bt-save-metadata=true",
            "--continue=true",
            "--file-allocation=none",
            "--max-concurrent-downloads=20",
            "--enable-dht=true",
            "--bt-enable-lpd=true",
            "--enable-peer-exchange=true",
            "--bt-detach-seed-only=true",
            "--console-log-level=error",
            "--quiet=true",
            &format!("--max-overall-download-limit={}K", limit_kbps),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        let child = cmd.spawn().map_err(|e| format!("Couldn't start the torrent engine: {e}"))?;
        *st = Some(Running { child, port, secret: secret.clone() });
        drop(st);
        // wait until it answers
        for _ in 0..40 {
            if self.raw_call(port, &secret, "aria2.getVersion", vec![]).await.is_ok() {
                return Ok((port, secret));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        Err("The torrent engine didn't start".into())
    }

    async fn raw_call(&self, port: u16, secret: &str, method: &str, params: Vec<Value>) -> Result<Value, String> {
        let mut p = vec![json!(format!("token:{secret}"))];
        p.extend(params);
        let body = json!({"jsonrpc": "2.0", "id": "nf", "method": method, "params": p});
        let resp = self
            .client
            .post(format!("http://127.0.0.1:{port}/jsonrpc"))
            .json(&body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        if let Some(err) = v.get("error") {
            return Err(err.get("message").and_then(|m| m.as_str()).unwrap_or("torrent engine error").to_string());
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn call(&self, tools: &Tools, limit: u64, method: &str, params: Vec<Value>) -> Result<Value, String> {
        let (port, secret) = self.endpoint(tools, limit).await?;
        self.raw_call(port, &secret, method, params).await
    }

    /// Change the speed limit of a running engine (does nothing if not running).
    pub async fn set_limit(&self, kbps: u64) {
        let ep = {
            let st = self.state.lock().await;
            st.as_ref().map(|r| (r.port, r.secret.clone()))
        };
        if let Some((port, secret)) = ep {
            let _ = self
                .raw_call(port, &secret, "aria2.changeGlobalOption", vec![json!({"max-overall-download-limit": format!("{kbps}K")})])
                .await;
        }
    }

    pub async fn shutdown(&self) {
        let mut st = self.state.lock().await;
        if let Some(mut r) = st.take() {
            let _ = self.raw_call(r.port, &r.secret, "aria2.forceShutdown", vec![]).await;
            let _ = r.child.kill().await;
        }
    }
}

fn num(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(|x| x.as_str()).and_then(|x| x.parse().ok()).unwrap_or(0)
}

pub async fn run_torrent(aria: &Aria, tools: &Tools, job: TorrentJob, limit: u64, ctx: Ctx) -> Outcome {
    let p = ctx.progress.clone();
    p.set_phase("metadata");
    let _ = std::fs::create_dir_all(&job.dir);
    let mut opts = json!({"dir": job.dir.to_string_lossy()});
    if job.seed {
        opts["seed-time"] = json!("120");
        opts["seed-ratio"] = json!("1.0");
    }
    let added = match &job.source {
        TorrentSource::Magnet(m) => aria.call(tools, limit, "aria2.addUri", vec![json!([m]), opts]).await,
        TorrentSource::File(f) => match std::fs::read(f) {
            Ok(bytes) => {
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                aria.call(tools, limit, "aria2.addTorrent", vec![json!(b64), json!([]), opts]).await
            }
            Err(e) => Err(format!("Can't read the torrent file: {e}")),
        },
    };
    let mut gid = match added {
        Ok(v) => v.as_str().unwrap_or("").to_string(),
        Err(e) => return Outcome::Failed { path: None, error: e, remaining: None },
    };
    let usage = Arc::new(NetUse {
        id: "torrent".into(),
        name: "Torrent peers".into(),
        bytes: AtomicU64::new(0),
        status: Mutex::new("finding peers".into()),
    });
    *p.nets.lock().unwrap() = vec![usage.clone()];
    let mut path: Option<PathBuf> = None;
    let keys = json!(["status", "totalLength", "completedLength", "followedBy", "errorMessage", "bittorrent", "connections", "numSeeders"]);
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => {
                let _ = aria.call(tools, limit, "aria2.forceRemove", vec![json!(gid)]).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = aria.call(tools, limit, "aria2.removeDownloadResult", vec![json!(gid)]).await;
                *usage.status.lock().unwrap() = "stopped".into();
                return Outcome::Paused { path, remaining: None };
            }
            _ = tokio::time::sleep(Duration::from_millis(900)) => {}
        }
        let st = match aria.call(tools, limit, "aria2.tellStatus", vec![json!(gid), keys.clone()]).await {
            Ok(v) => v,
            Err(e) => return Outcome::Failed { path, error: e, remaining: None },
        };
        if let Some(next) = st.get("followedBy").and_then(|f| f.as_array()).and_then(|a| a.first()).and_then(|g| g.as_str()) {
            gid = next.to_string(); // the magnet's metadata finished: follow the real download
            continue;
        }
        let name = st
            .get("bittorrent")
            .and_then(|b| b.get("info"))
            .and_then(|i| i.get("name"))
            .and_then(|n| n.as_str())
            .map(|s| s.to_string());
        if let Some(n) = &name {
            let full = job.dir.join(n);
            *p.name.lock().unwrap() = n.clone();
            *p.path.lock().unwrap() = full.to_string_lossy().to_string();
            path = Some(full);
            p.set_phase("");
        }
        let total = num(&st, "totalLength");
        let done = num(&st, "completedLength");
        if name.is_some() {
            p.total.store(total, Ordering::Relaxed);
            p.done.store(done, Ordering::Relaxed);
            usage.bytes.store(done, Ordering::Relaxed);
        }
        let conns = num(&st, "connections");
        *usage.status.lock().unwrap() = if conns == 0 { "finding peers".into() } else { format!("{conns} peers") };
        let status = st.get("status").and_then(|s| s.as_str()).unwrap_or("");
        match status {
            "complete" => return Outcome::Done(path.unwrap_or(job.dir.clone())),
            "error" => {
                let e = st.get("errorMessage").and_then(|s| s.as_str()).unwrap_or("torrent failed").to_string();
                return Outcome::Failed { path, error: e, remaining: None };
            }
            "removed" => return Outcome::Paused { path, remaining: None },
            _ => {
                if name.is_some() && total > 0 && done >= total {
                    // finished; aria2 keeps seeding in the background if seeding is on
                    return Outcome::Done(path.unwrap_or(job.dir.clone()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Progress, Shared};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn magnet_start_and_pause() {
        if std::env::var("NF_ARIA").is_err() {
            return;
        }
        let tools = Tools { bin: PathBuf::from("/nonexistent") };
        let aria = Aria::new();
        let ctx = Ctx { cancel: CancellationToken::new(), progress: Arc::new(Progress::default()), shared: Arc::new(Shared::new()) };
        let c = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            c.cancel();
        });
        let magnet = "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Big+Buck+Bunny";
        assert_eq!(magnet_name(magnet), "Big Buck Bunny");
        let job = TorrentJob { source: TorrentSource::Magnet(magnet.into()), dir: std::env::temp_dir().join("nftor"), seed: false };
        let out = run_torrent(&aria, &tools, job, 0, ctx.clone()).await;
        println!("outcome: {out:?}, phase={:?}, peers status={:?}", ctx.progress.phase.lock().unwrap(),
            ctx.progress.nets.lock().unwrap().first().map(|u| u.status.lock().unwrap().clone()));
        assert!(matches!(out, Outcome::Paused { .. }));
        aria.set_limit(100).await;
        aria.shutdown().await;
    }
}
