//! Size-rotated file logbook for `ariadne`.
//!
//! Avoids the two bugs found in upstream `ITERFORM/Ariadne@23b7bf6` (`logbook.cpp`):
//! - Reads `std::process::id()` fresh on every write (never caches PID across `fork()`).
//! - Rotates and writes under a single `Mutex<()>` (no stale fd or busy-spin).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB
pub const DEFAULT_LOG_BACKUPS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Off = 0,
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Full = 5,
}

impl LogLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "error" | "err" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            "full" | "trace" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Full => "full",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Off,
            1 => Self::Error,
            2 => Self::Warn,
            4 => Self::Debug,
            5 => Self::Full,
            _ => Self::Info,
        }
    }

    fn from_tag(tag: &str) -> Self {
        match tag.trim().to_ascii_uppercase().as_str() {
            "ERROR" => Self::Error,
            "WARN" | "WARNING" => Self::Warn,
            "DEBUG" => Self::Debug,
            "FULL" | "TRACE" => Self::Full,
            _ => Self::Info,
        }
    }
}

#[derive(Clone)]
pub struct Logbook {
    path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
    level: Arc<AtomicU8>,
    written: Arc<AtomicU64>,
    lock: Arc<Mutex<()>>,
}

impl Logbook {
    pub fn new(path: impl Into<PathBuf>, max_bytes: u64, max_backups: usize) -> Self {
        Self {
            path: path.into(),
            max_bytes: max_bytes.max(1),
            max_backups,
            level: Arc::new(AtomicU8::new(LogLevel::Info as u8)),
            written: Arc::new(AtomicU64::new(0)),
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn default_at(logs_dir: &Path) -> Self {
        Self::new(
            logs_dir.join("ariadne.log"),
            DEFAULT_LOG_MAX_BYTES,
            DEFAULT_LOG_BACKUPS,
        )
    }

    pub fn for_config(logs_dir: &Path, logging: &crate::config::LoggingConfig) -> Self {
        let path = if logging.path.trim().is_empty() {
            logs_dir.join("ariadne.log")
        } else {
            crate::expand_tilde(logging.path.trim())
        };
        let lb = Self::new(path, DEFAULT_LOG_MAX_BYTES, DEFAULT_LOG_BACKUPS);
        if let Some(lvl) = LogLevel::parse(&logging.level) {
            lb.set_level(lvl);
        }
        lb
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn jsonl_path(&self) -> PathBuf {
        if self.path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            self.path.clone()
        } else {
            self.path.with_file_name("harness.jsonl")
        }
    }

    /// Append one structured JSONL event to `harness.jsonl` (rotated to `.1` at `max_bytes`).
    pub fn write_jsonl(
        &self,
        level: &str,
        cat: &str,
        ev: &str,
        session: Option<&str>,
        fields: serde_json::Map<String, serde_json::Value>,
    ) {
        let cur = self.level();
        if cur == LogLevel::Off || cur < LogLevel::from_tag(level) {
            return;
        }
        let jpath = self.jsonl_path();
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parent) = jpath.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(&jpath)
            && meta.len() >= self.max_bytes
        {
            let backup = jpath.with_file_name(format!(
                "{}.1",
                jpath
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("harness.jsonl")
            ));
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(&jpath, &backup);
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut obj = serde_json::Map::new();
        obj.insert("t".to_owned(), serde_json::json!(ts));
        obj.insert("pid".to_owned(), serde_json::json!(std::process::id()));
        obj.insert(
            "lvl".to_owned(),
            serde_json::json!(level.trim().to_ascii_lowercase()),
        );
        obj.insert("cat".to_owned(), serde_json::json!(cat));
        obj.insert("ev".to_owned(), serde_json::json!(ev));
        if let Some(s) = session.filter(|s| !s.is_empty()) {
            obj.insert("session".to_owned(), serde_json::json!(s));
        }
        for (k, v) in fields {
            obj.insert(k, v);
        }
        if let Ok(line) = serde_json::to_string(&serde_json::Value::Object(obj))
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&jpath)
            && writeln!(f, "{line}").is_ok()
        {
            self.written.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn set_level(&self, level: LogLevel) {
        self.level.store(level as u8, Ordering::Relaxed);
    }

    pub fn level(&self) -> LogLevel {
        LogLevel::from_u8(self.level.load(Ordering::Relaxed))
    }

    pub fn entries_written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    fn backup_path(&self, idx: usize) -> PathBuf {
        let name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ariadne.log");
        self.path.with_file_name(format!("{name}.{idx}"))
    }

    fn rotate_locked(&self) {
        if self.max_backups == 0 {
            let _ = fs::remove_file(&self.path);
            return;
        }
        let oldest = self.backup_path(self.max_backups);
        let _ = fs::remove_file(&oldest);
        for i in (1..self.max_backups).rev() {
            let src = self.backup_path(i);
            let dst = self.backup_path(i + 1);
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        if self.path.exists() {
            let _ = fs::rename(&self.path, self.backup_path(1));
        }
    }

    /// Append one structured log line, rotating `.1..=.N` when `max_bytes` is reached.
    pub fn write(&self, level: &str, target: &str, msg: &str) {
        let cur = self.level();
        if cur == LogLevel::Off || cur < LogLevel::from_tag(level) {
            return;
        }
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(&self.path)
            && meta.len() >= self.max_bytes
        {
            self.rotate_locked();
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let pid = std::process::id();
        let clean_msg = msg.replace(['\r', '\n'], " ");
        let line = format!("[{ts} pid={pid} {level} {target}] {clean_msg}\n");
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            && f.write_all(line.as_bytes()).is_ok()
        {
            self.written.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn info(&self, target: &str, msg: &str) {
        self.write("INFO", target, msg);
    }

    pub fn warn(&self, target: &str, msg: &str) {
        self.write("WARN", target, msg);
    }

    pub fn error(&self, target: &str, msg: &str) {
        self.write("ERROR", target, msg);
    }

    pub fn debug(&self, target: &str, msg: &str) {
        self.write("DEBUG", target, msg);
    }

    pub fn full(&self, target: &str, msg: &str) {
        self.write("FULL", target, msg);
    }

    /// Return up to the last `max_lines` lines from the active log file.
    pub fn tail(&self, max_lines: usize) -> Vec<String> {
        if max_lines == 0 {
            return Vec::new();
        }
        let Ok(text) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let all: Vec<String> = text.lines().map(str::to_owned).collect();
        let start = all.len().saturating_sub(max_lines);
        all[start..].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-log-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn rotates_log_files_when_max_bytes_exceeded() {
        let dir = temp_dir("rotate");
        let log_path = dir.join("ariadne.log");
        let lb = Logbook::new(&log_path, 80, 2);

        lb.info("test", "first entry with enough text to pass eighty bytes easily 11111111");
        lb.info("test", "second entry with enough text to trigger rotation to backup one 22222");
        lb.info("test", "third entry with enough text to trigger rotation to backup two 333333");

        assert!(log_path.exists());
        assert!(dir.join("ariadne.log.1").exists());
        assert!(dir.join("ariadne.log.2").exists());
        assert!(!dir.join("ariadne.log.3").exists());

        let cur = fs::read_to_string(&log_path).unwrap();
        assert!(cur.contains("third entry"));
        assert!(cur.contains(&format!("pid={}", std::process::id())));

        let b1 = fs::read_to_string(dir.join("ariadne.log.1")).unwrap();
        assert!(b1.contains("second entry"));

        let b2 = fs::read_to_string(dir.join("ariadne.log.2")).unwrap();
        assert!(b2.contains("first entry"));

        assert_eq!(lb.tail(1).len(), 1);
        assert!(lb.tail(1)[0].contains("third entry"));
        assert!(lb.tail(0).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_entries_by_log_level_and_counts_written() {
        let dir = temp_dir("levels");
        let log_path = dir.join("ariadne.log");
        let lb = Logbook::new(&log_path, 4096, 1);

        assert_eq!(LogLevel::parse("WARN"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("trace"), Some(LogLevel::Full));
        assert_eq!(LogLevel::parse("nope"), None);

        lb.set_level(LogLevel::Warn);
        lb.info("test", "ignored info");
        lb.debug("test", "ignored debug");
        lb.warn("test", "kept warn");
        assert_eq!(lb.entries_written(), 1);

        lb.set_level(LogLevel::Off);
        lb.error("test", "ignored while off");
        assert_eq!(lb.entries_written(), 1);

        lb.set_level(LogLevel::Full);
        lb.debug("test", "kept debug");
        lb.full("test", "kept full");
        assert_eq!(lb.entries_written(), 3);

        let lines = lb.tail(10);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("kept warn"));
        assert!(lines[1].contains("kept debug"));
        assert!(lines[2].contains("kept full"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_jsonl_produces_records_readable_by_history_parser() {
        let dir = temp_dir("jsonl");
        let lb = Logbook::default_at(&dir);
        let mut f = serde_json::Map::new();
        f.insert("prompt".to_owned(), serde_json::json!("test replay"));
        lb.write_jsonl("INFO", "agent", "turn.start", Some("s-42"), f);

        let idx = crate::history::load_session_history(
            &lb.jsonl_path(),
            &crate::history::HistoryLoadOptions::default(),
        );
        assert_eq!(idx.sessions.len(), 1);
        assert_eq!(idx.sessions[0].id, "s-42");
        assert_eq!(idx.sessions[0].preview, "test replay");

        let _ = fs::remove_dir_all(&dir);
    }
}
