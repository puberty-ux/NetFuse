# NetFuse

**Combine your internet connections into one fast download.**

Plug in a LAN cable, connect Wi-Fi, and connect your phone by USB — NetFuse uses all of them at the same time for every download. It's a full download manager with a built-in web browser, video site downloads (YouTube, Instagram, TikTok and more), torrents, pause/resume, a download queue and speed limits.

Built in Rust with [Tauri](https://tauri.app). Inspired by [Plexo](https://github.com/anmolkapil/plexo).

## Download

Go to **[Releases](../../releases/latest)** and download:

- **`NetFuse-Setup-windows-x64.exe`** — installer. Run it and you're done. Everything is included; nothing else to install.
- **`NetFuse-portable-windows-x64.zip`** — no install. Unzip it and run `NetFuse.exe`.

The first time, Windows may show "Windows protected your PC" because the app isn't signed. Click **More info → Run anyway**.

## What it can do

- **Uses every connection at once.** Each file is cut into pieces and every network downloads pieces in parallel. Faster networks automatically take more pieces. When a slow link (like a phone) is still on the last piece, idle networks take over half of it, so the slow link never holds up the finish.
- **Built-in browser.** Search and browse inside the app. When a site starts a download, NetFuse catches it and downloads it with all your connections. On video pages, press **Download video**.
- **Video and music sites.** YouTube, Instagram, TikTok, Facebook, X, Vimeo, Reddit, SoundCloud and 1000+ more. Choose the quality (4K, 1080p, 720p…) or **Music only (MP3)**. Playlists download all at once.
- **Torrents and magnet links.**
- **Download manager features.** Pause and resume (even after closing the app), a queue with a "downloads at the same time" setting, an overall speed limit and a speed limit per connection, automatic sorting into Video / Music / Programs / Documents / Compressed / Torrents folders, and light and dark themes.

## How to add connections

1. **LAN:** plug a network cable into the PC.
2. **Wi-Fi:** connect to Wi-Fi as usual. A USB Wi-Fi adapter lets you join a second Wi-Fi network.
3. **Phone:** connect it with a USB cable, then on the phone turn on **Settings → Hotspot & tethering → USB tethering**.

Each connection must come from a **different internet source**. Two connections to the same router won't add speed.

Open the **Connections** tab to see every connection, its live speed, switch any of them off, or give one a speed limit.

## Good to know

- Combining works for files the server lets you download in pieces (most file hosts, software sites, Linux ISOs, game files, many video sites). If a server allows only one connection, NetFuse still downloads it, just on one connection.
- Some video links are locked to the IP address that asked for them (YouTube does this). NetFuse checks every connection first and uses the ones that work.
- If a video site stops working, open **Settings → Built-in tools → Update video downloader**.
- For private Instagram/Facebook videos, choose a browser in **Settings → Use my logins from** (works best with Firefox).

## Build it yourself

Every push to `main` builds the Windows installer automatically with GitHub Actions and publishes it under **Releases** (see `.github/workflows/build.yml`).

To build on your own PC you need [Rust](https://rustup.rs) and [Node.js](https://nodejs.org):

```
npx @tauri-apps/cli@^2 dev      # run it
npx @tauri-apps/cli@^2 build    # make the installer
```

For video and torrent downloads during development, put `yt-dlp`, `ffmpeg`, `ffprobe`, `deno` and `aria2c` in `src-tauri/bin/` (or on your PATH).

### Project layout

```
ui/                    the app window (HTML, CSS, JavaScript — no build step)
src-tauri/src/
  engine.rs            multi-connection download engine
  net.rs               finds your network connections
  limiter.rs           speed limits
  media.rs             video & music sites (yt-dlp + ffmpeg)
  torrent.rs           torrents (aria2)
  manager.rs           download list, queue, pause/resume, saving
  browser.rs           built-in browser
  commands.rs          functions the window calls
```

## Included tools and licenses

NetFuse itself is MIT licensed. The Windows build includes these separate programs, each under its own license:
[yt-dlp](https://github.com/yt-dlp/yt-dlp) (Unlicense),
[FFmpeg](https://ffmpeg.org) (GPL build from [yt-dlp/FFmpeg-Builds](https://github.com/yt-dlp/FFmpeg-Builds)),
[Deno](https://deno.com) (MIT),
[aria2](https://aria2.github.io) (GPL-2.0).

Only download things you have the right to download.
