//! Small helpers shared by every module.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Make a name safe for Windows / macOS / Linux file systems.
pub fn safe_filename(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 32 => '_',
            c => c,
        })
        .collect();
    out = out.trim().trim_matches('.').trim().to_string();
    if out.chars().count() > 180 {
        out = out.chars().take(180).collect();
    }
    let upper = out.to_uppercase();
    let stem = upper.split('.').next().unwrap_or("");
    let reserved = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "LPT1", "LPT2"];
    if out.is_empty() || reserved.contains(&stem) {
        out = format!("download_{}", out);
    }
    out
}

/// `folder/name`, or `folder/name (1)` etc. if that already exists.
pub fn unique_path(folder: &Path, name: &str) -> PathBuf {
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("download").to_string();
    let ext = p.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    let mut path = folder.join(name);
    let mut i = 1;
    while path.exists() || part_path(&path).exists() {
        path = folder.join(format!("{stem} ({i}){ext}"));
        i += 1;
    }
    path
}

pub fn part_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Folder name used when "sort downloads into folders" is on.
pub fn category_for(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "flv" | "m4v" | "ts" | "3gp" | "wmv" | "mpg" | "mpeg" => "Video",
        "mp3" | "m4a" | "aac" | "flac" | "wav" | "ogg" | "opus" | "wma" => "Music",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "epub" | "rtf" | "csv" | "odt" => "Documents",
        "exe" | "msi" | "apk" | "dmg" | "deb" | "rpm" | "appimage" | "iso" | "msix" | "pkg" => "Programs",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "zst" => "Compressed",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "heic" => "Images",
        _ => "Other",
    }
}

/// Write `buf` at `offset` without moving a shared cursor (safe from many threads).
#[cfg(unix)]
pub fn write_at(f: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, offset)
}

#[cfg(windows)]
pub fn write_at(f: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "disk write failed"));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// A child process that never flashes a console window on Windows.
pub fn hidden_command(program: &Path) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(program);
    c.stdin(std::process::Stdio::null());
    c.kill_on_drop(true);
    #[cfg(windows)]
    {
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// Open a file or folder with the system's default app.
pub fn open_path(path: &Path, select: bool) {
    #[cfg(windows)]
    {
        let mut c = std::process::Command::new("explorer");
        if select && path.is_file() {
            c.arg(format!("/select,{}", path.display()));
        } else {
            c.arg(path);
        }
        let _ = c.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let mut c = std::process::Command::new("open");
        if select && path.is_file() {
            c.arg("-R");
        }
        let _ = c.arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if select && path.is_file() {
            path.parent().unwrap_or(path).to_path_buf()
        } else {
            path.to_path_buf()
        };
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

pub fn short_err(e: impl std::fmt::Display) -> String {
    let s = e.to_string().split_whitespace().collect::<Vec<_>>().join(" ");
    s.chars().take(220).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names() {
        assert_eq!(safe_filename("a/b:c?.mp4"), "a_b_c_.mp4");
        assert_eq!(safe_filename("con.txt"), "download_con.txt");
        assert_eq!(category_for("x.MP4"), "Video");
        assert_eq!(category_for("x.bin"), "Other");
    }
}
