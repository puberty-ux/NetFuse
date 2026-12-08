"use strict";
/* NetFuse window logic. Talks to the Rust side through Tauri commands and events. */

const TAURI = window.__TAURI__;
const invoke = (cmd, args) => TAURI.core.invoke(cmd, args);
const listen = (ev, cb) => TAURI.event.listen(ev, (e) => cb(e.payload));
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
const icon = (name, cls = "") => `<svg class="${cls}"><use href="#i-${name}"/></svg>`;

// ------------------------------------------------------------------ formatting
function fmtSize(n) {
  if (!n || n < 0) return "0 B";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return i === 0 ? `${Math.round(n)} B` : `${n >= 100 ? n.toFixed(0) : n.toFixed(1)} ${u[i]}`;
}
const fmtSpeed = (b) => `${fmtSize(b)}/s`;
function fmtTime(s) {
  if (s == null || s < 0 || !isFinite(s)) return "";
  s = Math.round(s);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60), h = Math.floor(m / 60);
  if (h) return `${h}h ${m % 60}m`;
  return `${m}m ${String(s % 60).padStart(2, "0")}s`;
}
function fmtDuration(sec) {
  if (!sec) return "";
  sec = Math.round(sec);
  const h = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60), s = sec % 60;
  return h ? `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}` : `${m}:${String(s).padStart(2, "0")}`;
}
function fmtAgo(ts) {
  if (!ts) return "";
  const d = Date.now() / 1000 - ts;
  if (d < 60) return "just now";
  if (d < 3600) return `${Math.floor(d / 60)} min ago`;
  if (d < 86400) return `${Math.floor(d / 3600)} h ago`;
  return new Date(ts * 1000).toLocaleDateString();
}

const CAT_ICON = { Video: "video", Music: "music", Torrents: "magnet", Programs: "app", Compressed: "box", Documents: "doc", Images: "image", Other: "file" };
const NET_ICON = { wifi: "wifi", ethernet: "ethernet", phone: "phone", other: "net" };
const NET_COLORS = ["#4f6cf7", "#10b981", "#f59e0b", "#ec4899", "#06b6d4", "#8b5cf6", "#ef4444"];
const colorMap = new Map([["torrent", "#16a34a"], ["default", "#4f6cf7"]]);
function netColor(id) {
  if (!colorMap.has(id)) colorMap.set(id, NET_COLORS[(colorMap.size - 2 + NET_COLORS.length) % NET_COLORS.length]);
  return colorMap.get(id);
}
const MEDIA_HOSTS = ["youtube.com", "youtu.be", "instagram.com", "tiktok.com", "facebook.com", "fb.watch", "twitter.com", "x.com",
  "vimeo.com", "dailymotion.com", "reddit.com", "soundcloud.com", "twitch.tv", "pinterest.com", "bilibili.com", "vk.com",
  "aparat.com", "rumble.com", "threads.net", "snapchat.com", "ok.ru", "streamable.com", "bandcamp.com", "mixcloud.com", "kick.com"];
function isMediaUrl(u) {
  try {
    const h = new URL(u).hostname.toLowerCase();
    return MEDIA_HOSTS.some((m) => h === m || h.endsWith("." + m));
  } catch { return false; }
}

// ------------------------------------------------------------------ state
const S = {
  settings: {},
  items: [],
  networks: [],
  totalSpeed: 0,
  active: 0,
  tools: [],
  version: "",
  filter: "all",
  search: "",
  page: "downloads",
  modal: false,
  browserUrl: "",
  history: [],
  netPrev: new Map(),
  netSpeed: new Map(),
};

// ------------------------------------------------------------------ toasts
function toast(msg, opts = {}) {
  const el = document.createElement("div");
  el.className = "toast" + (opts.bad ? " bad" : "");
  el.innerHTML = `${icon(opts.bad ? "alert" : "check")}<span>${esc(msg)}</span>`;
  if (opts.action) {
    const b = document.createElement("button");
    b.textContent = opts.action.label;
    b.onclick = () => { opts.action.fn(); el.remove(); };
    el.appendChild(b);
  }
  $("#toasts").appendChild(el);
  setTimeout(() => el.remove(), opts.ms || 4500);
}
const errText = (e) => (typeof e === "string" ? e : e?.message || JSON.stringify(e));

// ------------------------------------------------------------------ pages
function showPage(name) {
  S.page = name;
  $$(".nav-btn").forEach((b) => b.classList.toggle("active", b.dataset.page === name));
  $$(".page").forEach((p) => p.classList.toggle("active", p.id === `page-${name}`));
  if (name === "browser") {
    requestAnimationFrame(layoutBrowser);
    if (!$("#addr").value) $("#addr").value = S.settings.home_page || "";
  } else {
    hideBrowser();
  }
  if (name === "networks") { renderNetworks(true); drawChart(); }
}

// ------------------------------------------------------------------ state from Rust
function applyState(st) {
  S.items = st.items;
  S.networks = st.networks;
  S.totalSpeed = st.total_speed;
  S.active = st.active;
  S.networks.forEach((n) => netColor(n.id));

  // per-download, per-network speed from byte deltas
  const now = performance.now();
  for (const it of S.items) {
    for (const n of it.nets) {
      const key = `${it.id}|${n.id}`;
      const prev = S.netPrev.get(key);
      if (prev && now > prev.t) {
        const inst = Math.max(0, n.bytes - prev.b) / ((now - prev.t) / 1000);
        const old = S.netSpeed.get(key) || 0;
        S.netSpeed.set(key, old ? old * 0.5 + inst * 0.5 : inst);
      }
      S.netPrev.set(key, { b: n.bytes, t: now });
    }
  }
  S.history.push({ total: S.totalSpeed, nets: Object.fromEntries(S.networks.map((n) => [n.id, n.speed])) });
  if (S.history.length > 100) S.history.shift();

  renderList();
  renderSide();
  if (S.page === "networks") { renderNetworks(); drawChart(); }
}

// ------------------------------------------------------------------ downloads list
const cards = new Map();

function itemMatches(it) {
  const f = S.filter;
  if (f === "active" && it.status === "completed") return false;
  if (f === "done" && it.status !== "completed") return false;
  if (["Video", "Music", "Torrents"].includes(f) && it.category !== f) return false;
  if (f === "files" && ["Video", "Music", "Torrents"].includes(it.category)) return false;
  if (S.search && !it.name.toLowerCase().includes(S.search.toLowerCase())) return false;
  return true;
}

function statusLabel(it) {
  switch (it.status) {
    case "queued": return "Waiting";
    case "downloading":
      if (it.phase === "connecting") return "Connecting";
      if (it.phase === "processing") return "Finishing";
      if (it.phase === "metadata") return "Starting";
      return "Downloading";
    case "paused": return "Paused";
    case "completed": return "Done";
    case "failed": return "Failed";
    default: return it.status;
  }
}

function metaText(it) {
  const pct = it.total > 0 ? Math.min(100, Math.floor((it.done / it.total) * 100)) : null;
  const amount = it.total > 0 ? `${fmtSize(it.done)} of ${fmtSize(it.total)}` : it.done > 0 ? fmtSize(it.done) : "";
  const parts = [];
  if (it.status === "downloading") {
    if (it.phase === "connecting") return `Checking your connections…`;
    if (it.phase === "metadata") return `Getting torrent information…`;
    if (it.phase === "processing") return it.kind === "media" ? "Joining video and audio…" : "Finishing…";
    if (pct != null) parts.push(`${pct}%`);
    if (amount) parts.push(amount);
    parts.push(fmtSpeed(it.speed));
    const eta = fmtTime(it.eta);
    if (eta) parts.push(`${eta} left`);
    if (it.kind === "direct" && !it.resumable) parts.push("this site can't continue after a pause");
  } else if (it.status === "queued") {
    parts.push("Waiting for a free slot…");
  } else if (it.status === "completed") {
    parts.push(fmtSize(it.total || it.done));
    parts.push(fmtAgo(it.finished));
  } else {
    if (pct != null && it.done > 0) parts.push(`${pct}%`);
    if (amount) parts.push(amount);
    if (it.status === "paused" && !it.resumable) parts.push("will start over");
  }
  return parts.filter(Boolean).map(esc).join(`<span class="sep">•</span>`);
}

function barHtml(it) {
  const running = it.status === "downloading";
  if (running && (it.total === 0 || it.phase === "connecting" || it.phase === "metadata")) return { cls: "bar indet", html: "<i></i>" };
  const total = it.total || 1;
  const pct = Math.min(100, (it.done / total) * 100);
  if (running && it.nets.length && it.kind !== "torrent") {
    const attributed = it.nets.reduce((a, n) => a + n.bytes, 0);
    const base = Math.max(0, it.done - attributed);
    let html = base > 0 ? `<i style="width:${(base / total) * 100}%;background:var(--line-2)"></i>` : "";
    for (const n of it.nets) {
      if (n.bytes > 0) html += `<i style="width:${(n.bytes / total) * 100}%;background:${netColor(n.id)}"></i>`;
    }
    return { cls: "bar", html };
  }
  const color = { completed: "var(--good)", paused: "var(--warn)", failed: "var(--bad)" }[it.status] || "linear-gradient(90deg,var(--accent-2),var(--accent))";
  return { cls: "bar", html: `<i style="width:${it.status === "completed" ? 100 : pct}%;background:${color}"></i>` };
}

function netsHtml(it) {
  if (it.status !== "downloading" || !it.nets.length || it.phase === "processing") return "";
  return it.nets.map((n) => {
    const sp = S.netSpeed.get(`${it.id}|${n.id}`) || 0;
    const working = n.status === "downloading" || n.status === "ready";
    const label = it.kind === "torrent" ? n.status : working ? fmtSpeed(sp) : n.status;
    return `<span class="net-chip${working || it.kind === "torrent" ? "" : " off"}"><i class="dot" style="background:${netColor(n.id)}"></i>${esc(n.name)} · ${esc(label)}</span>`;
  }).join("");
}

function actionsHtml(it) {
  const b = (act, ic, title) => `<button class="icon-btn" data-act="${act}" title="${title}">${icon(ic)}</button>`;
  switch (it.status) {
    case "downloading":
    case "queued":
      return b("pause", "pause", "Pause") + b("remove", "trash", "Remove");
    case "paused":
      return b("resume", "play", "Continue") + b("folder", "folder", "Show folder") + b("remove", "trash", "Remove");
    case "failed":
      return b("resume", "retry", "Try again") + b("remove", "trash", "Remove");
    case "completed":
      return b("open", "open", "Open") + b("folder", "folder", "Show in folder") + b("remove", "trash", "Remove");
    default:
      return b("remove", "trash", "Remove");
  }
}

function makeCard(it) {
  const el = document.createElement("div");
  el.className = "card";
  el.dataset.id = it.id;
  el.innerHTML = `<div class="thumb"></div>
    <div class="card-body">
      <div class="card-top"><div class="card-name"></div><span class="pill"></span><div class="card-actions"></div></div>
      <div class="bar"></div>
      <div class="card-meta"></div>
      <div class="err" hidden></div>
      <div class="nets"></div>
    </div>`;
  el.addEventListener("dblclick", () => { const i = S.items.find((x) => x.id === it.id); if (i?.status === "completed") invoke("open_item", { id: i.id, folder: false }); });
  el.querySelector(".card-actions").addEventListener("click", (e) => {
    const btn = e.target.closest("button[data-act]");
    if (!btn) return;
    const cur = S.items.find((x) => x.id === it.id);
    if (cur) itemAction(cur, btn.dataset.act);
  });
  return el;
}

function updateCard(el, it) {
  const thumbSig = `${it.category}|${it.thumbnail}`;
  if (el.dataset.thumb !== thumbSig) {
    const t = el.querySelector(".thumb");
    t.className = `thumb c-${it.category}`;
    t.innerHTML = it.thumbnail ? `<img src="${esc(it.thumbnail)}" alt="" onerror="this.replaceWith(document.createRange().createContextualFragment('${icon(CAT_ICON[it.category] || "file").replace(/'/g, "\\'")}'))">` : icon(CAT_ICON[it.category] || "file");
    if (it.thumbnail) t.classList.add("wide");
    el.dataset.thumb = thumbSig;
  }
  const name = el.querySelector(".card-name");
  const n = it.name || it.url;
  if (name.textContent !== n) { name.textContent = n; name.title = n; }
  const pill = el.querySelector(".pill");
  pill.className = `pill ${it.status}`;
  pill.textContent = statusLabel(it);
  if (el.dataset.status !== it.status) {
    el.querySelector(".card-actions").innerHTML = actionsHtml(it);
    el.dataset.status = it.status;
  }
  const bar = barHtml(it);
  const barEl = el.querySelector(".bar");
  barEl.className = bar.cls;
  barEl.innerHTML = bar.html;
  el.querySelector(".card-meta").innerHTML = metaText(it);
  const err = el.querySelector(".err");
  err.hidden = !(it.status === "failed" && it.error);
  err.textContent = it.error;
  el.querySelector(".nets").innerHTML = netsHtml(it);
}

function renderList() {
  const list = $("#list");
  const shown = S.items.filter(itemMatches);
  const ids = new Set(shown.map((i) => i.id));
  for (const [id, el] of cards) {
    if (!ids.has(id)) { el.remove(); cards.delete(id); }
  }
  let prev = null;
  for (const it of shown) {
    let el = cards.get(it.id);
    if (!el) { el = makeCard(it); cards.set(it.id, el); }
    updateCard(el, it);
    const want = prev ? prev.nextSibling : list.firstChild;
    if (want !== el) list.insertBefore(el, want);
    prev = el;
  }
  const empty = $("#empty");
  empty.hidden = S.items.length > 0;
  let none = $("#no-match");
  if (S.items.length && !shown.length) {
    if (!none) { none = document.createElement("div"); none.id = "no-match"; none.className = "muted"; none.style.padding = "30px 4px"; list.appendChild(none); }
    none.textContent = "No downloads match this filter.";
  } else if (none) none.remove();

  // chip counts
  const count = (f) => S.items.filter((it) => { const o = S.filter, q = S.search; S.filter = f; S.search = ""; const r = itemMatches(it); S.filter = o; S.search = q; return r; }).length;
  $$("#filters .chip").forEach((c) => {
    const n = c.dataset.f === "all" ? S.items.length : count(c.dataset.f);
    const label = c.dataset.label || (c.dataset.label = c.textContent);
    c.innerHTML = `${esc(label)}${n ? `<span class="n">${n}</span>` : ""}`;
  });
  const badge = $("#badge-active");
  badge.hidden = !S.active;
  badge.textContent = S.active;
}

function itemAction(it, act) {
  if (act === "pause" && it.kind === "direct" && !it.resumable && it.status === "downloading") {
    askConfirm("Pause this download?",
      "This website doesn't allow a download to continue later. If you pause now, it will start again from the beginning.",
      "Pause anyway", () => invoke("pause", { id: it.id }));
    return;
  }
  if (act === "pause") invoke("pause", { id: it.id });
  else if (act === "resume") invoke("resume", { id: it.id });
  else if (act === "open") invoke("open_item", { id: it.id, folder: false });
  else if (act === "folder") invoke("open_item", { id: it.id, folder: true });
  else if (act === "remove") confirmRemove(it);
}

function askConfirm(title, text, okLabel, onOk) {
  $("#confirm-title").textContent = title;
  $("#confirm-text").textContent = text;
  $("#confirm-check-line").hidden = true;
  $("#confirm-ok").textContent = okLabel;
  openModal("#confirm");
  $("#confirm-ok").onclick = () => { closeModal("#confirm"); onOk(); };
}

function confirmRemove(it) {
  $("#confirm-ok").textContent = "Remove";
  const done = it.status === "completed";
  $("#confirm-title").textContent = "Remove this download?";
  $("#confirm-text").textContent = `“${it.name || it.url}” will be removed from the list.` + (!done && it.kind !== "torrent" ? " The unfinished part will be deleted." : "");
  const showCheck = done || it.kind === "torrent";
  $("#confirm-check-line").hidden = !showCheck;
  $("#confirm-check").checked = false;
  openModal("#confirm");
  $("#confirm-ok").onclick = () => {
    invoke("remove", { id: it.id, delete: showCheck && $("#confirm-check").checked });
    closeModal("#confirm");
  };
}

// ------------------------------------------------------------------ sidebar
function renderSide() {
  $("#total-speed").textContent = fmtSpeed(S.totalSpeed);
  const on = S.networks.filter((n) => n.enabled);
  $("#side-nets").innerHTML = on.slice(0, 5).map((n) =>
    `<div><i class="dot" style="background:${netColor(n.id)}"></i><span>${esc(n.name)}</span><span class="v">${n.speed > 1 ? fmtSpeed(n.speed) : ""}</span></div>`).join("")
    || `<div class="muted">No connections found</div>`;
  const nb = $("#badge-nets");
  const online = on.filter((n) => n.internet).length;
  nb.hidden = !online;
  nb.textContent = online;
}

// ------------------------------------------------------------------ connections page
let netSig = "";
function renderNetworks(force) {
  const on = S.networks.filter((n) => n.enabled && n.internet);
  $("#hero-speed").textContent = fmtSpeed(S.totalSpeed);
  $("#hero-sub").textContent = on.length > 1 ? `Combining ${on.length} connections` : on.length === 1 ? "Using 1 connection — add another to go faster" : "No connection is switched on";
  const grid = $("#net-grid");
  const sig = S.networks.map((n) => `${n.id}|${n.enabled}|${n.internet}`).join(",");
  if (force || sig !== netSig || !grid.children.length) {
    netSig = sig;
    grid.innerHTML = S.networks.length ? S.networks.map((n) => `
      <div class="net-card${n.enabled ? "" : " off"}" data-id="${esc(n.id)}">
        <div class="net-head">
          <div class="net-ico" style="background:${netColor(n.id)}">${icon(NET_ICON[n.kind] || "net")}</div>
          <div class="grow"><div class="net-title">${esc(n.name)}</div>
            <div class="net-sub">${esc(n.ip)} · ${n.internet ? "Online" : "No internet"}${n.kind === "phone" ? " · Phone" : ""}</div></div>
          <label class="sw" title="Use this connection"><input type="checkbox" data-k="enabled" ${n.enabled ? "checked" : ""}><span class="switch"></span></label>
        </div>
        <div class="net-speed" data-speed>${fmtSpeed(n.speed)}</div>
        <div class="net-row">Speed limit <input class="input num" type="number" min="0" step="100" data-k="limit" value="${n.limit_kbps || ""}" placeholder="No limit"> KB/s</div>
      </div>`).join("")
      : `<div class="muted">No network connections found. Connect to Wi-Fi, plug in a cable, or turn on USB tethering on your phone.</div>`;
  } else {
    for (const n of S.networks) {
      const card = grid.querySelector(`.net-card[data-id="${CSS.escape(n.id)}"] [data-speed]`);
      if (card) card.textContent = fmtSpeed(n.speed);
    }
  }
}

$("#net-grid").addEventListener("change", (e) => {
  const card = e.target.closest(".net-card");
  if (!card) return;
  const id = card.dataset.id;
  const s = S.settings;
  if (e.target.dataset.k === "enabled") {
    s.disabled_networks = (s.disabled_networks || []).filter((x) => x !== id);
    if (!e.target.checked) s.disabled_networks.push(id);
    card.classList.toggle("off", !e.target.checked);
  } else if (e.target.dataset.k === "limit") {
    s.network_limits = s.network_limits || {};
    const v = Math.max(0, parseInt(e.target.value || "0", 10) || 0);
    if (v) s.network_limits[id] = v; else delete s.network_limits[id];
  }
  saveSettings();
});

function drawChart() {
  const c = $("#hero-chart");
  const dpr = window.devicePixelRatio || 1;
  const w = c.clientWidth, h = c.clientHeight;
  if (!w || !h) return;
  if (c.width !== Math.round(w * dpr)) { c.width = Math.round(w * dpr); c.height = Math.round(h * dpr); }
  const g = c.getContext("2d");
  g.setTransform(dpr, 0, 0, dpr, 0, 0);
  g.clearRect(0, 0, w, h);
  const hist = S.history;
  if (hist.length < 2) return;
  const max = Math.max(1, ...hist.map((p) => p.total)) * 1.15;
  const step = w / (100 - 1);
  const x0 = w - (hist.length - 1) * step;
  const ids = S.networks.map((n) => n.id);
  let lower = hist.map(() => 0);
  ids.forEach((id, k) => {
    const upper = hist.map((p, i) => lower[i] + (p.nets[id] || 0));
    g.beginPath();
    upper.forEach((v, i) => { const x = x0 + i * step, y = h - (v / max) * h; i ? g.lineTo(x, y) : g.moveTo(x, y); });
    for (let i = lower.length - 1; i >= 0; i--) g.lineTo(x0 + i * step, h - (lower[i] / max) * h);
    g.closePath();
    g.fillStyle = `rgba(255,255,255,${0.16 + 0.12 * (k % 3)})`;
    g.fill();
    lower = upper;
  });
  g.beginPath();
  hist.forEach((p, i) => { const x = x0 + i * step, y = h - (p.total / max) * h; i ? g.lineTo(x, y) : g.moveTo(x, y); });
  g.strokeStyle = "rgba(255,255,255,.95)";
  g.lineWidth = 2;
  g.stroke();
}

// ------------------------------------------------------------------ settings page
const SETTINGS = [
  { title: "Downloads", rows: [
    { k: "download_dir", label: "Save downloads to", type: "folder" },
    { k: "sort_into_folders", label: "Sort into folders", desc: "Videos, music, programs, documents and torrents each get their own folder", type: "bool" },
    { k: "max_active", label: "Downloads at the same time", desc: "The rest wait in line", type: "select", opts: [[1, "1"], [2, "2"], [3, "3"], [4, "4"], [5, "5"], [8, "8"]] },
    { k: "streams_per_network", label: "Streams per connection", desc: "More streams can help with slow servers. Auto works well for most people.", type: "select", opts: [[0, "Auto"], [1, "1"], [2, "2"], [4, "4"], [6, "6"], [8, "8"], [12, "12"], [16, "16"]] },
    { k: "speed_limit_kbps", label: "Speed limit", desc: "Keep some speed for other apps (0 = no limit)", type: "num", unit: "KB/s" },
    { k: "start_immediately", label: "Start new downloads right away", type: "bool" },
    { k: "notify_done", label: "Tell me when a download finishes", type: "bool" },
  ] },
  { title: "Video & music", rows: [
    { k: "video_quality", label: "Default video quality", type: "select", opts: [["best", "Best available"], ["2160", "4K (2160p)"], ["1440", "1440p"], ["1080", "1080p Full HD"], ["720", "720p HD"], ["480", "480p"], ["360", "360p"]] },
    { k: "prefer_mp4", label: "Prefer MP4 files", desc: "Plays on every phone, TV and PC", type: "bool" },
    { k: "audio_format", label: "Music format", type: "select", opts: [["mp3", "MP3"], ["m4a", "M4A (AAC)"], ["opus", "Opus"]] },
    { k: "subtitles", label: "Add subtitles", desc: "Put subtitles inside the video when the site has them", type: "bool" },
    { k: "subtitle_langs", label: "Subtitle languages", desc: "Example: en.* or en,fa,ar", type: "text", show: (s) => s.subtitles },
    { k: "embed_thumbnail", label: "Add cover picture", desc: "Save the video's thumbnail inside the file", type: "bool" },
    { k: "cookies_from_browser", label: "Use my logins from", desc: "For private or age-restricted videos. Close that browser first.", type: "select", opts: [["", "Don't use"], ["firefox", "Firefox"], ["edge", "Microsoft Edge"], ["chrome", "Google Chrome"], ["brave", "Brave"], ["opera", "Opera"]] },
    { type: "tools" },
  ] },
  { title: "Torrents", rows: [
    { k: "seed_after_download", label: "Share back after downloading", desc: "Uploads to others for up to 2 hours, or until you've shared as much as you downloaded", type: "bool" },
  ] },
  { title: "Browser", rows: [
    { k: "search_engine", label: "Search with", type: "select", opts: [["google", "Google"], ["duckduckgo", "DuckDuckGo"], ["bing", "Bing"], ["youtube", "YouTube"]] },
    { k: "home_page", label: "Home page", type: "text" },
    { k: "catch_browser_downloads", label: "Download files with NetFuse", desc: "When a site starts a download in the Browser, NetFuse takes it over and uses all your connections", type: "bool" },
  ] },
  { title: "Look", rows: [
    { k: "theme", label: "Theme", type: "select", opts: [["system", "Same as Windows"], ["light", "Light"], ["dark", "Dark"]] },
  ] },
  { title: "About", rows: [{ type: "about" }] },
];

function renderSettings() {
  const s = S.settings;
  $("#settings").innerHTML = SETTINGS.map((g) => `
    <div class="set-group"><h3>${esc(g.title)}</h3>${g.rows.map((r) => {
      if (r.show && !r.show(s)) return "";
      if (r.type === "tools") {
        const names = { "yt-dlp": "Video downloader", ffmpeg: "Video joiner", deno: "YouTube helper", aria2c: "Torrent engine" };
        return `<div class="set-row"><div class="set-text"><div class="set-label">Built-in tools</div>
          <div class="set-desc">Sites change often. If videos stop working, update the video downloader.</div>
          <div class="tool-list" style="margin-top:8px">${S.tools.map((t) => `<span class="tool${t.found ? "" : " missing"}">${esc(names[t.name] || t.name)}: ${t.found ? "ready" : "missing"}</span>`).join("")}</div></div>
          <div class="set-ctrl"><button class="btn" id="btn-update-ytdlp">${icon("reload")}Update video downloader</button></div></div>`;
      }
      if (r.type === "about") {
        return `<div class="set-row"><div class="set-text"><div class="set-label">NetFuse ${esc(S.version)}</div>
          <div class="set-desc">Combines your internet connections into one faster download. Free and open source.</div></div></div>
          <div class="set-row"><div class="set-text"><div class="set-label">Problem report</div>
          <div class="set-desc">If a download misbehaves, open this file and send a photo or copy of its last lines.</div></div>
          <div class="set-ctrl"><button class="btn" id="btn-open-log">${icon("doc")}Open log file</button></div></div>`;
      }
      let ctrl = "";
      const v = s[r.k];
      if (r.type === "bool") ctrl = `<label class="sw"><input type="checkbox" data-k="${r.k}" ${v ? "checked" : ""}><span class="switch"></span></label>`;
      else if (r.type === "select") ctrl = `<select class="input" data-k="${r.k}">${r.opts.map(([ov, ol]) => `<option value="${esc(ov)}" ${String(ov) === String(v) ? "selected" : ""}>${esc(ol)}</option>`).join("")}</select>`;
      else if (r.type === "num") ctrl = `<input class="input num" type="number" min="0" step="100" data-k="${r.k}" value="${esc(v)}"> ${esc(r.unit || "")}`;
      else if (r.type === "text") ctrl = `<input class="input" data-k="${r.k}" value="${esc(v)}" spellcheck="false">`;
      else if (r.type === "folder") ctrl = `<span class="path" title="${esc(v)}">${esc(v)}</span><button class="btn small" data-folder="${r.k}">${icon("folder")}Change</button><button class="btn ghost small" data-openfolder>Open</button>`;
      return `<div class="set-row"><div class="set-text"><div class="set-label">${esc(r.label)}</div>${r.desc ? `<div class="set-desc">${esc(r.desc)}</div>` : ""}</div><div class="set-ctrl">${ctrl}</div></div>`;
    }).join("")}</div>`).join("");
}

let savedTimer;
async function saveSettings(quiet) {
  try {
    await invoke("save_settings", { settings: S.settings });
    if (!quiet) {
      const el = $("#saved");
      el.hidden = false;
      clearTimeout(savedTimer);
      savedTimer = setTimeout(() => (el.hidden = true), 1600);
    }
  } catch (e) { toast(`Couldn't save settings: ${errText(e)}`, { bad: true }); }
}

function applyTheme() {
  const t = S.settings.theme;
  if (t === "light" || t === "dark") document.documentElement.dataset.theme = t;
  else delete document.documentElement.dataset.theme;
}

$("#settings").addEventListener("change", (e) => {
  const k = e.target.dataset.k;
  if (!k) return;
  const row = SETTINGS.flatMap((g) => g.rows).find((r) => r.k === k);
  let v;
  if (e.target.type === "checkbox") v = e.target.checked;
  else if (row?.type === "num") v = Math.max(0, parseInt(e.target.value || "0", 10) || 0);
  else if (row?.type === "select" && typeof row.opts[0][0] === "number") v = Number(e.target.value);
  else v = e.target.value;
  S.settings[k] = v;
  if (k === "theme") applyTheme();
  if (k === "subtitles") renderSettings();
  saveSettings();
});
$("#settings").addEventListener("click", async (e) => {
  const f = e.target.closest("[data-folder]");
  if (f) {
    const p = await invoke("pick_folder").catch(() => null);
    if (p) { S.settings[f.dataset.folder] = p; renderSettings(); saveSettings(); }
    return;
  }
  if (e.target.closest("[data-openfolder]")) { invoke("open_folder", { path: S.settings.download_dir }); return; }
  if (e.target.closest("#btn-open-log")) { invoke("open_log"); return; }
  const up = e.target.closest("#btn-update-ytdlp");
  if (up) {
    up.disabled = true;
    up.innerHTML = `${icon("reload")}Updating…`;
    try { toast(await invoke("update_ytdlp") || "Video downloader is up to date"); }
    catch (err) { toast(`Update failed: ${errText(err)}`, { bad: true }); }
    up.disabled = false;
    up.innerHTML = `${icon("reload")}Update video downloader`;
  }
});

// ------------------------------------------------------------------ modals
function openModal(sel) {
  S.modal = true;
  hideBrowser();
  $(sel).hidden = false;
}
function closeModal(sel) {
  $(sel).hidden = true;
  S.modal = !$$(".overlay").every((o) => o.hidden);
  if (!S.modal && S.page === "browser") layoutBrowser();
}
$$(".overlay").forEach((o) => {
  o.addEventListener("click", (e) => {
    if (e.target === o || e.target.closest("[data-close]")) closeModal("#" + o.id);
  });
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") $$(".overlay").forEach((o) => { if (!o.hidden) closeModal("#" + o.id); });
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "n") { e.preventDefault(); openAdd(); }
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "l" && S.page === "browser") { e.preventDefault(); $("#addr").select(); }
});

// ------------------------------------------------------------------ add dialog
const A = { analysis: null, quality: null, audio: false, folder: "", torrentFile: null, headers: null, seq: 0, timer: 0 };

function openAdd(url = "", opts = {}) {
  Object.assign(A, { analysis: null, quality: null, audio: false, folder: "", torrentFile: null, headers: opts.headers || null });
  $("#add-url").value = url;
  $("#add-result").innerHTML = "";
  $("#add-go").disabled = true;
  $("#add-start").checked = S.settings.start_immediately !== false;
  openModal("#add");
  setTimeout(() => $("#add-url").focus(), 30);
  if (url) analyzeNow();
}

function looksLikeLink(v) {
  return /^(https?:\/\/|magnet:|www\.)/i.test(v) || /^[\w-]+(\.[\w-]+)+(\/|$)/.test(v);
}

$("#add-url").addEventListener("input", () => {
  A.torrentFile = null;
  clearTimeout(A.timer);
  const v = $("#add-url").value.trim();
  if (!v) { $("#add-result").innerHTML = ""; $("#add-go").disabled = true; return; }
  if (looksLikeLink(v)) A.timer = setTimeout(analyzeNow, 450);
});

async function analyzeNow() {
  const url = $("#add-url").value.trim();
  if (!url) return;
  const seq = ++A.seq;
  A.analysis = null;
  $("#add-go").disabled = true;
  $("#add-result").innerHTML = `<div class="loading"><span class="addr-spin"></span>${isMediaUrl(url) ? "Getting video details…" : "Checking the link…"}</div>`;
  try {
    const a = await invoke("analyze", { url });
    if (seq !== A.seq) return;
    A.analysis = a;
    const q = S.settings.video_quality || "1080";
    A.audio = q === "audio";
    A.quality = q === "audio" ? "best" : q;
    renderResult();
  } catch (e) {
    if (seq !== A.seq) return;
    $("#add-result").innerHTML = `<div class="result-err">${icon("alert")}<div>${esc(errText(e))}</div></div>`;
  }
}

function qualityOptions(m) {
  const std = [2160, 1440, 1080, 720, 480, 360];
  let hs = m.heights?.length ? std.filter((h) => m.heights.some((x) => x >= h * 0.95 && x <= h * 1.34)) : (m.is_playlist ? std.slice(2) : []);
  if (m.heights?.length && !hs.length) hs = [m.heights[0]];
  return [["best", "Best"], ...hs.map((h) => [String(h), h >= 2160 ? "4K" : `${h}p`])];
}

function renderResult() {
  const a = A.analysis;
  if (!a) return;
  const folder = A.folder || S.settings.download_dir;
  let html = `<div class="result">`;
  if (a.kind === "media" && a.media) {
    const m = a.media;
    const opts = qualityOptions(m);
    if (!opts.some(([v]) => v === A.quality)) {
      const want = parseInt(A.quality, 10);
      const lower = opts.filter(([v]) => v !== "best" && parseInt(v, 10) <= want);
      A.quality = lower.length ? lower[0][0] : "best";
    }
    const sub = m.is_playlist ? `Playlist · ${m.entries.length} items` : [m.uploader, fmtDuration(m.duration), m.site].filter(Boolean).join(" · ");
    html += `<div class="result-top">${m.thumbnail ? `<img class="result-thumb" src="${esc(m.thumbnail)}" alt="" onerror="this.style.visibility='hidden'">` : `<div class="thumb c-Video">${icon("video")}</div>`}
      <div class="grow" style="min-width:0"><div class="result-title">${esc(m.title || "Video")}</div><div class="result-sub">${esc(sub)}</div></div></div>
      <div><div class="opt-label">Quality</div><div class="seg" id="seg-q">
        ${opts.map(([v, l]) => `<button type="button" data-q="${v}" class="${!A.audio && A.quality === v ? "on" : ""}">${esc(l)}</button>`).join("")}
        <button type="button" data-q="audio" class="${A.audio ? "on" : ""}">${icon("music")} Music only (${esc((S.settings.audio_format || "mp3").toUpperCase())})</button>
      </div></div>`;
  } else if (a.kind === "torrent") {
    html += `<div class="result-top"><div class="thumb c-Torrents">${icon("magnet")}</div>
      <div class="grow" style="min-width:0"><div class="result-title">${esc(a.name || "Torrent")}</div><div class="result-sub">Torrent · downloaded from other people sharing it</div></div></div>`;
  } else {
    const cat = guessCategory(a.name);
    html += `<div class="result-top"><div class="thumb c-${cat}">${icon(CAT_ICON[cat] || "file")}</div>
      <div class="grow" style="min-width:0"><div class="result-title">${esc(a.name)}</div>
      <div class="result-sub">${a.size ? fmtSize(a.size) : "Unknown size"} · ${a.resumable ? "Fast: uses all your connections, can pause and continue" : "This server allows only one connection"}</div></div></div>`;
  }
  html += `<div class="folder-line">${icon("folder")}<span class="path" title="${esc(folder)}">${esc(folder)}</span><button type="button" class="btn small" id="add-folder">Change</button></div></div>`;
  $("#add-result").innerHTML = html;
  $("#add-go").disabled = false;
  $("#add-go").innerHTML = `${icon("download")}${a.kind === "media" && a.media?.is_playlist ? `Download all ${a.media.entries.length}` : "Download"}`;
}

function guessCategory(name = "") {
  const ext = (name.split(".").pop() || "").toLowerCase();
  const map = { Video: "mp4 mkv webm avi mov flv m4v ts 3gp wmv", Music: "mp3 m4a aac flac wav ogg opus wma", Documents: "pdf doc docx xls xlsx ppt pptx txt epub rtf csv",
    Programs: "exe msi apk dmg deb rpm appimage iso", Compressed: "zip rar 7z tar gz bz2 xz tgz", Images: "jpg jpeg png gif webp bmp svg" };
  for (const [k, v] of Object.entries(map)) if (v.split(" ").includes(ext)) return k;
  return "Other";
}

$("#add-result").addEventListener("click", async (e) => {
  const q = e.target.closest("[data-q]");
  if (q) {
    if (q.dataset.q === "audio") A.audio = true; else { A.audio = false; A.quality = q.dataset.q; }
    renderResult();
    return;
  }
  if (e.target.closest("#add-folder")) {
    const p = await invoke("pick_folder").catch(() => null);
    if (p) { A.folder = p; renderResult(); }
  }
});

$("#add-torrent").addEventListener("click", async (e) => {
  e.preventDefault();
  const p = await invoke("pick_torrent").catch(() => null);
  if (!p) return;
  A.torrentFile = p;
  A.seq++;
  const name = p.split(/[\\/]/).pop().replace(/\.torrent$/i, "");
  $("#add-url").value = p;
  A.analysis = { kind: "torrent", name, url: p };
  renderResult();
});

$("#add-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  if (!A.analysis) { analyzeNow(); return; }
  const a = A.analysis;
  const req = {
    url: a.url || $("#add-url").value.trim(),
    kind: a.kind,
    name: a.kind === "media" ? a.media?.title : a.kind === "torrent" ? a.name : null,
    quality: A.quality,
    audio_only: A.audio,
    folder: A.folder || null,
    start: $("#add-start").checked,
    thumbnail: a.media?.thumbnail || null,
    headers: A.headers,
    entries: a.media?.is_playlist ? a.media.entries : null,
    torrent_file: A.torrentFile,
  };
  $("#add-go").disabled = true;
  try {
    const ids = await invoke("add_download", { req });
    closeModal("#add");
    toast(ids.length > 1 ? `Added ${ids.length} downloads` : `Added: ${req.name || a.name || "download"}`, {
      action: S.page !== "downloads" ? { label: "View", fn: () => showPage("downloads") } : null,
    });
  } catch (err) {
    $("#add-go").disabled = false;
    toast(errText(err), { bad: true });
  }
});

async function pasteInto(input) {
  try {
    const t = await navigator.clipboard.readText();
    if (t) { input.value = t.trim(); input.dispatchEvent(new Event("input")); return true; }
  } catch { /* clipboard blocked */ }
  input.focus();
  toast("Press Ctrl+V to paste");
  return false;
}
$("#add-paste").addEventListener("click", () => pasteInto($("#add-url")));

// ------------------------------------------------------------------ downloads page controls
$("#btn-add").addEventListener("click", () => openAdd());
$("#quick-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const v = $("#quick-input").value.trim();
  $("#quick-input").value = "";
  openAdd(v);
});
$("#quick-paste").addEventListener("click", async () => {
  if (await pasteInto($("#quick-input"))) $("#quick-form").requestSubmit();
});
$("#btn-pause-all").addEventListener("click", () => invoke("pause_all"));
$("#btn-resume-all").addEventListener("click", () => invoke("resume_all"));
$("#btn-clear").addEventListener("click", () => invoke("clear_completed"));
$("#filters").addEventListener("click", (e) => {
  const c = e.target.closest(".chip");
  if (!c) return;
  S.filter = c.dataset.f;
  $$("#filters .chip").forEach((x) => x.classList.toggle("active", x === c));
  renderList();
});
$("#search").addEventListener("input", (e) => { S.search = e.target.value.trim(); renderList(); });
document.addEventListener("click", (e) => {
  const g = e.target.closest("[data-goto]");
  if (g) { e.preventDefault(); showPage(g.dataset.goto); }
});
$$(".nav-btn").forEach((b) => b.addEventListener("click", () => showPage(b.dataset.page)));
$("#btn-refresh-nets").addEventListener("click", async () => {
  S.networks = await invoke("refresh_networks");
  renderNetworks(true);
  renderSide();
});

// ------------------------------------------------------------------ browser
function layoutBrowser() {
  if (S.page !== "browser" || S.modal) return;
  const r = $("#web-area").getBoundingClientRect();
  if (r.width < 10 || r.height < 10) return;
  invoke("browser_show", { x: r.left, y: r.top, w: r.width, h: r.height })
    .catch((e) => { $(".web-hint").textContent = `The browser couldn't start: ${errText(e)}`; });
}
function hideBrowser() { invoke("browser_hide").catch(() => {}); }
new ResizeObserver(() => layoutBrowser()).observe($("#web-area"));
window.addEventListener("resize", layoutBrowser);

function setGrab(url) {
  const b = $("#btn-grab");
  const media = isMediaUrl(url);
  b.classList.toggle("glow", media);
  b.innerHTML = `${icon(media ? "video" : "download")}${media ? "Download video" : "Download this"}`;
}
$("#addr-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const input = $("#addr").value.trim();
  if (!input) return;
  try {
    const url = await invoke("browser_go", { input });
    $("#addr").value = url;
    $("#addr").blur();
  } catch (err) { toast(errText(err), { bad: true }); }
});
$("#addr").addEventListener("focus", () => $("#addr").select());
$$(".browser-bar [data-act]").forEach((b) => b.addEventListener("click", () => invoke("browser_action", { action: b.dataset.act }).catch(() => {})));
$("#btn-home").addEventListener("click", () => invoke("browser_go", { input: S.settings.home_page || "https://www.google.com" }).catch(() => {}));
$("#btn-grab").addEventListener("click", async () => {
  let url = S.browserUrl;
  if (!url) url = await invoke("browser_url").catch(() => "");
  if (!url || url.startsWith("about:")) { toast("Open a page first", { bad: true }); return; }
  openAdd(url);
});

// ------------------------------------------------------------------ start
async function start() {
  try {
    const init = await invoke("get_state");
    S.settings = init.settings;
    S.tools = init.tools;
    S.version = init.version;
    applyTheme();
    renderSettings();
    applyState(init.state);
  } catch (e) {
    toast(`NetFuse couldn't start: ${errText(e)}`, { bad: true, ms: 15000 });
  }
  listen("state", applyState);
  listen("finished", ({ id, name, ok }) => {
    toast(ok ? `Finished: ${name}` : `Failed: ${name}`, {
      bad: !ok,
      action: ok ? { label: "Open", fn: () => invoke("open_item", { id, folder: false }) } : { label: "View", fn: () => showPage("downloads") },
    });
  });
  listen("browser-nav", ({ url, loading }) => {
    if (!url || url.startsWith("about:")) return;
    S.browserUrl = url;
    if (document.activeElement !== $("#addr")) $("#addr").value = url;
    $("#addr-spin").hidden = !loading;
    setGrab(url);
  });
  listen("browser-download", ({ url, referer }) => {
    openAdd(url, { headers: referer ? [["Referer", referer]] : null });
  });
}
start();
