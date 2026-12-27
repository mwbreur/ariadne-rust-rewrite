//! Size-rotated file logbook for `ariadne`.
//!
//! Avoids the two bugs found in upstream `ITERFORM/Ariadne@23b7bf6` (`logbook.cpp`):
//! - Reads `std::process::id()` fresh on every write (never caches PID across `fork()`).
//! - Rotates and writes under a single `Mutex<()>` (no stale fd or busy-spin).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB
pub const DEFAULT_LOG_BACKUPS: usize = 3;

#[derive(Clone)]
pub struct Logbook {
    path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
    lock: Arc<Mutex<()>>,
}

impl Logbook {
    pub fn new(path: impl Into<PathBuf>, max_bytes: u64, max_backups: usize) -> Self {
        Self {
            path: path.into(),
            max_bytes: max_bytes.max(1),
            max_backups,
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

    pub fn path(&self) -> &Path {
        &self.path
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
        {
            let _ = f.write_all(line.as_bytes());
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
}
