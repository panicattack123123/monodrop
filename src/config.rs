use serde::{Deserialize, Serialize};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::i18n::Lang;

pub const DEFAULT_PORT: u16 = 8765;
pub const MAX_HISTORY_ITEMS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub lang: Lang,
    pub port: u16,
    pub token: String,
    pub save_dir: Option<String>,
    pub server_enabled: bool,
    pub hotkey_enabled: bool,
    pub auto_copy_text: bool,
    pub preferred_ip: Option<String>,
    pub check_updates: bool,
    pub skipped_update_tag: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            lang: Lang::Ru,
            port: DEFAULT_PORT,
            token: generate_token(),
            save_dir: None,
            server_enabled: true,
            hotkey_enabled: false,
            auto_copy_text: true,
            preferred_ip: None,
            check_updates: true,
            skipped_update_tag: String::new(),
        }
    }
}

impl AppConfig {
    pub fn data_dir() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            PathBuf::from(appdata).join("monodrop")
        } else {
            PathBuf::from(".").join("monodrop_data")
        }
    }

    pub fn config_path() -> PathBuf {
        Self::data_dir().join("config.json")
    }

    pub fn history_path() -> PathBuf {
        Self::data_dir().join("history.json")
    }

    pub fn default_save_dir() -> PathBuf {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            PathBuf::from(profile).join("Downloads").join("monodrop")
        } else {
            Self::data_dir().join("files")
        }
    }

    pub fn resolved_save_dir(&self) -> PathBuf {
        self.save_dir
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(Self::default_save_dir)
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(mut cfg) =
                serde_json::from_str::<AppConfig>(raw.trim_start_matches('\u{feff}'))
            {
                let needs_save = cfg.sanitize();
                if needs_save {
                    cfg.save();
                }
                return cfg;
            }
        }
        let cfg = Self::default();
        cfg.save();
        cfg
    }

    pub fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = mono_core::win::atomic_write(&Self::config_path(), json.as_bytes());
        }
    }

    /// Clamps invalid values; returns true if anything was repaired (e.g. missing token).
    pub fn sanitize(&mut self) -> bool {
        let mut changed = false;
        if self.port < 1024 {
            self.port = DEFAULT_PORT;
            changed = true;
        }
        if self.token.len() < 8 || !self.token.bytes().all(|b| b.is_ascii_alphanumeric()) {
            self.token = generate_token();
            changed = true;
        }
        if let Some(ref d) = self.save_dir {
            if d.trim().is_empty() {
                self.save_dir = None;
                changed = true;
            }
        }
        if let Some(ref ip) = self.preferred_ip {
            if ip.trim().is_empty() {
                self.preferred_ip = None;
                changed = true;
            }
        }
        changed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DropSource {
    Phone,
    Pc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DropKind {
    Text,
    Image,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DropItem {
    pub id: String,
    pub source: DropSource,
    pub kind: DropKind,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Local path on disk (never serialized to web clients).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<PathBuf>,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

/// Safe public projection sent to mobile web clients (omits local PC filesystem path).
#[derive(Debug, Clone, Serialize)]
pub struct PublicDropItem {
    pub id: String,
    pub source: DropSource,
    pub kind: DropKind,
    pub timestamp_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

impl From<&DropItem> for PublicDropItem {
    fn from(item: &DropItem) -> Self {
        Self {
            id: item.id.clone(),
            source: item.source,
            kind: item.kind,
            timestamp_ms: item.timestamp_ms,
            text: item.text.clone(),
            file_name: item.file_name.clone(),
            size_bytes: item.size_bytes,
            mime: item.mime.clone(),
        }
    }
}

pub fn load_history() -> Vec<DropItem> {
    let path = AppConfig::history_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut items: Vec<DropItem> =
        serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default();
    // Drop stale file entries whose files no longer exist on disk
    items.retain(|it| match it.kind {
        DropKind::Text => true,
        DropKind::Image | DropKind::File => it
            .file_path
            .as_ref()
            .map(|p| p.is_file())
            .unwrap_or(false),
    });
    items.truncate(MAX_HISTORY_ITEMS);
    items
}

pub fn save_history(items: &[DropItem]) {
    let slice = if items.len() > MAX_HISTORY_ITEMS {
        &items[..MAX_HISTORY_ITEMS]
    } else {
        items
    };
    if let Ok(json) = serde_json::to_string_pretty(slice) {
        let _ = mono_core::win::atomic_write(&AppConfig::history_path(), json.as_bytes());
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn new_item_id() -> String {
    format!("{:x}_{}", now_ms(), random_hex(4))
}

pub fn generate_token() -> String {
    random_hex(8)
}

fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    let ok = unsafe {
        windows_sys::Win32::Security::Cryptography::BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            windows_sys::Win32::Security::Cryptography::BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        ) == 0
    };
    if !ok {
        // Fallback mixing time + pid only if BCryptGenRandom unexpectedly fails
        let mut seed = now_ms() ^ ((std::process::id() as u64) << 32);
        for b in &mut buf {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *b = (seed >> 24) as u8;
        }
    }
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Sanitizes an untrusted filename from HTTP multipart uploads for safe Windows storage.
pub fn sanitize_filename(raw: &str) -> String {
    // Strip any directory prefix sent by buggy/malicious clients
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();

    let mut clean: String = base
        .chars()
        .filter(|&c| !c.is_control())
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect();

    // Trim trailing dots/spaces (invalid on Windows NTFS)
    clean = clean.trim_matches(|c| c == ' ' || c == '.').to_string();

    if clean.is_empty() {
        return "file".to_string();
    }

    // Guard Windows reserved device names (CON, PRN, AUX, NUL, COM1..9, LPT1..9)
    let stem_upper = clean
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    let is_reserved = matches!(
        stem_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        clean.insert(0, '_');
    }

    // Cap length at 160 chars while keeping extension intact
    if clean.chars().count() > 160 {
        let p = Path::new(&clean);
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.len() <= 16)
            .map(|e| format!(".{}", e))
            .unwrap_or_default();
        let max_stem = 160usize.saturating_sub(ext.chars().count());
        let stem: String = clean.chars().take(max_stem).collect();
        clean = format!("{}{}", stem.trim_end_matches('.'), ext);
    }

    clean
}

/// Returns a non-colliding file path in `dir` by appending `_1`, `_2`, ... if needed.
pub fn unique_save_path(dir: &Path, filename: &str) -> (String, PathBuf) {
    let safe = sanitize_filename(filename);
    let candidate = dir.join(&safe);
    if !candidate.exists() {
        return (safe, candidate);
    }
    let p = Path::new(&safe);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = p.extension().and_then(|e| e.to_str());

    for n in 1..10_000u32 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{}_{}.{}", stem, n, e),
            _ => format!("{}_{}", stem, n),
        };
        let path = dir.join(&name);
        if !path.exists() {
            return (name, path);
        }
    }
    let fallback = format!("{}_{}", now_ms(), safe);
    let path = dir.join(&fallback);
    (fallback, path)
}


/// Publish a completed same-directory staging file without replacing anything.
/// Windows std::fs::rename allows replacement, so use MoveFileExW without
/// MOVEFILE_REPLACE_EXISTING and retry the name choice after a collision.
pub fn publish_part(part: &Path, dir: &Path, filename: &str) -> std::io::Result<(String, PathBuf)> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let from: Vec<u16> = part.as_os_str().encode_wide().chain(Some(0)).collect();
    for _ in 0..100 {
        let (name, path) = unique_save_path(dir, filename);
        let to: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
            return Ok((name, path));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::AlreadyExists && !path.exists() {
            return Err(err);
        }
        // Another uploader won this name after our existence check.
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "could not allocate a unique file name"))
}

pub fn guess_mime_and_kind(file_name: &str) -> (&'static str, DropKind) {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "png" => ("image/png", DropKind::Image),
        "jpg" | "jpeg" => ("image/jpeg", DropKind::Image),
        "webp" => ("image/webp", DropKind::Image),
        "gif" => ("image/gif", DropKind::Image),
        "bmp" => ("image/bmp", DropKind::Image),
        "avif" => ("image/avif", DropKind::Image),
        "heic" | "heif" => ("image/heic", DropKind::Image),
        "mp4" | "m4v" => ("video/mp4", DropKind::File),
        "webm" => ("video/webm", DropKind::File),
        "mov" => ("video/quicktime", DropKind::File),
        "mkv" => ("video/x-matroska", DropKind::File),
        "mp3" => ("audio/mpeg", DropKind::File),
        "wav" => ("audio/wav", DropKind::File),
        "ogg" | "opus" => ("audio/ogg", DropKind::File),
        "flac" => ("audio/flac", DropKind::File),
        "pdf" => ("application/pdf", DropKind::File),
        "zip" => ("application/zip", DropKind::File),
        "7z" => ("application/x-7z-compressed", DropKind::File),
        "rar" => ("application/vnd.rar", DropKind::File),
        "txt" | "log" | "md" => ("text/plain; charset=utf-8", DropKind::File),
        "json" => ("application/json", DropKind::File),
        "apk" => ("application/vnd.android.package-archive", DropKind::File),
        _ => ("application/octet-stream", DropKind::File),
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

pub fn extract_first_url(text: &str) -> Option<&str> {
    for tok in text.split_whitespace() {
        let trimmed = tok.trim_matches(|c| matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\''));
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return Some(trimmed);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_blocks_traversal_and_reserved_names() {
        assert_eq!(sanitize_filename("../../evil.exe"), "evil.exe");
        assert_eq!(sanitize_filename(r"C:\Windows\System32\cmd.exe"), "cmd.exe");
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("..."), "file");
        assert_eq!(sanitize_filename("photo:2026*01?.jpg"), "photo_2026_01_.jpg");
        assert_eq!(sanitize_filename("привет мир.png"), "привет мир.png");
    }

    #[test]
    fn token_and_constant_time_eq_work() {
        let t1 = generate_token();
        let t2 = generate_token();
        assert_eq!(t1.len(), 16);
        assert_ne!(t1, t2);
        assert!(constant_time_eq(&t1, &t1));
        assert!(!constant_time_eq(&t1, &t2));
        assert!(!constant_time_eq("abc", "abcd"));
    }

    #[test]
    fn config_sanitize_repairs_bad_values() {
        let mut cfg = AppConfig {
            port: 80,
            token: "bad!".into(),
            save_dir: Some("   ".into()),
            preferred_ip: Some("".into()),
            ..Default::default()
        };
        assert!(cfg.sanitize());
        assert_eq!(cfg.port, DEFAULT_PORT);
        assert_eq!(cfg.token.len(), 16);
        assert!(cfg.save_dir.is_none());
        assert!(cfg.preferred_ip.is_none());
    }
}
