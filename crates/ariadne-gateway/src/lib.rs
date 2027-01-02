//! Local device pairing and token registry (`ariadne-gateway`).
//!
//! Stores paired devices in `<dir>/devices.json` protected by an OS file lock
//! (`fs2::FileExt::lock_exclusive`) on `<dir>/LOCK` with atomic temp+sync+rename
//! writes. Only SHA-256 hashes of device tokens are stored on disk.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

const DEVICES_FILE: &str = "devices.json";
const LOCK_FILE: &str = "LOCK";
pub const DEFAULT_MAX_SKEW_SECS: i64 = 300;
pub const DEFAULT_MAX_NONCES: usize = 8192;

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("OS randomness error: {0}")]
    Random(String),
    #[error("invalid device name: {0}")]
    InvalidName(String),
    #[error("invalid scope: {0}")]
    InvalidScope(String),
    #[error("invalid nonce")]
    InvalidNonce,
    #[error("replayed nonce detected")]
    ReplayDetected,
}

/// Bounded in-memory replay cache for gateway handshake nonces.
#[derive(Debug, Default)]
pub struct NonceCache {
    seen: Mutex<HashMap<String, u64>>,
}

impl NonceCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reject empty/overlong or already-seen nonces within `ttl_secs`.
    pub fn check_and_record(
        &self,
        nonce: &str,
        now_unix: u64,
        ttl_secs: u64,
    ) -> Result<(), GatewayError> {
        let trimmed = nonce.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return Err(GatewayError::InvalidNonce);
        }
        let mut map = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, exp| *exp > now_unix);
        if map.contains_key(trimmed) {
            return Err(GatewayError::ReplayDetected);
        }
        if map.len() >= DEFAULT_MAX_NONCES {
            // Evict the earliest-expiring entry to stay strictly bounded.
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, exp)| *exp)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(trimmed.to_owned(), now_unix.saturating_add(ttl_secs));
        Ok(())
    }
}

pub const ALL_SCOPES: &[&str] = &["chat", "memory", "tools", "admin"];

fn default_all_scopes() -> Vec<String> {
    ALL_SCOPES.iter().map(|s| (*s).to_owned()).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub token_sha256: String,
    pub paired_unix: u64,
    pub revoked: bool,
    #[serde(default = "default_all_scopes")]
    pub scopes: Vec<String>,
}

impl Device {
    /// True when this device holds `scope` or `"admin"`.
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes
            .iter()
            .any(|s| s == "admin" || s == scope)
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Constant-time byte slice comparison to avoid timing leaks on token hashes.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Overflow-safe check that `|ts - now| <= max_skew_s`.
pub fn verify_timestamp_skew(ts: i64, now: i64, max_skew_s: i64) -> bool {
    if max_skew_s < 0 {
        return false;
    }
    ts.abs_diff(now) <= max_skew_s as u64
}

fn random_bytes<const N: usize>() -> Result<[u8; N], GatewayError> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| GatewayError::Random(e.to_string()))?;
    Ok(buf)
}

struct FileLock {
    file: File,
}

impl FileLock {
    fn acquire(dir: &Path) -> Result<Self, GatewayError> {
        fs::create_dir_all(dir).map_err(|source| GatewayError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let lock_path = dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| GatewayError::Io {
                path: lock_path.display().to_string(),
                source,
            })?;
        file.lock_exclusive().map_err(|source| GatewayError::Io {
            path: lock_path.display().to_string(),
            source,
        })?;
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[derive(Debug, Clone)]
pub struct DeviceStore {
    dir: PathBuf,
}

impl DeviceStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn devices_path(&self) -> PathBuf {
        self.dir.join(DEVICES_FILE)
    }

    fn load_unlocked(&self) -> Result<Vec<Device>, GatewayError> {
        let path = self.devices_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(&path).map_err(|source| GatewayError::Io {
            path: path.display().to_string(),
            source,
        })?;
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_str::<Vec<Device>>(&text)?)
    }

    fn save_unlocked(&self, devices: &[Device]) -> Result<(), GatewayError> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let target = self.devices_path();
        let tmp = self
            .dir
            .join(format!(".{DEVICES_FILE}.tmp-{}-{seq}", std::process::id()));
        let data = serde_json::to_vec_pretty(devices)?;

        let write_res = (|| -> std::io::Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            f.write_all(&data)?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(source) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(GatewayError::Io {
                path: tmp.display().to_string(),
                source,
            });
        }
        if let Err(source) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(GatewayError::Io {
                path: target.display().to_string(),
                source,
            });
        }
        Ok(())
    }

    /// Pair a new device with full scopes, storing only the SHA-256 hash of its CSPRNG token.
    /// Returns `(device, plaintext_token)` where `plaintext_token` is shown once.
    pub fn pair(&self, name: &str) -> Result<(Device, String), GatewayError> {
        self.pair_with_scopes(name, default_all_scopes())
    }

    /// Pair a new device restricted to `scopes` (subset of `ALL_SCOPES`).
    pub fn pair_with_scopes(
        &self,
        name: &str,
        scopes: Vec<String>,
    ) -> Result<(Device, String), GatewayError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(GatewayError::InvalidName("name cannot be empty".to_owned()));
        }
        if trimmed.len() > 128 {
            return Err(GatewayError::InvalidName("name exceeds 128 bytes".to_owned()));
        }
        let mut clean_scopes = Vec::new();
        for s in scopes {
            let norm = s.trim().to_ascii_lowercase();
            if !ALL_SCOPES.contains(&norm.as_str()) {
                return Err(GatewayError::InvalidScope(format!(
                    "'{norm}' (allowed: {})",
                    ALL_SCOPES.join(", ")
                )));
            }
            if !clean_scopes.contains(&norm) {
                clean_scopes.push(norm);
            }
        }
        if clean_scopes.is_empty() {
            return Err(GatewayError::InvalidScope(
                "at least one scope is required".to_owned(),
            ));
        }

        let _lk = FileLock::acquire(&self.dir)?;
        let mut devices = self.load_unlocked()?;

        let id_bytes: [u8; 8] = random_bytes()?;
        let token_bytes: [u8; 32] = random_bytes()?;
        let id = format!("dev-{}", hex_encode(&id_bytes));
        let token = format!("ard_{}", hex_encode(&token_bytes));
        let device = Device {
            id,
            name: trimmed.to_owned(),
            token_sha256: sha256_hex(token.as_bytes()),
            paired_unix: now_unix(),
            revoked: false,
            scopes: clean_scopes,
        };
        devices.push(device.clone());
        self.save_unlocked(&devices)?;
        Ok((device, token))
    }

    /// Verify a bearer token against non-revoked paired devices in constant time.
    pub fn verify_token(&self, token: &str) -> Result<Option<Device>, GatewayError> {
        if token.is_empty() {
            return Ok(None);
        }
        let candidate = sha256_hex(token.as_bytes());
        let devices = self.list()?;
        let mut matched: Option<Device> = None;
        for dev in devices {
            if dev.revoked {
                continue;
            }
            if constant_time_eq(dev.token_sha256.as_bytes(), candidate.as_bytes()) {
                matched = Some(dev);
            }
        }
        Ok(matched)
    }

    pub fn list(&self) -> Result<Vec<Device>, GatewayError> {
        let path = self.devices_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let _lk = FileLock::acquire(&self.dir)?;
        self.load_unlocked()
    }

    pub fn revoke(&self, id: &str) -> Result<Option<Device>, GatewayError> {
        let _lk = FileLock::acquire(&self.dir)?;
        let mut devices = self.load_unlocked()?;
        let Some(dev) = devices.iter_mut().find(|d| d.id == id) else {
            return Ok(None);
        };
        dev.revoked = true;
        let out = dev.clone();
        self.save_unlocked(&devices)?;
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-gw-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn pair_verify_and_revoke_lifecycle() {
        let dir = temp_dir("lifecycle");
        let store = DeviceStore::new(&dir);
        assert!(store.list().unwrap().is_empty());

        let (dev, token) = store.pair("laptop").unwrap();
        assert!(dev.id.starts_with("dev-"));
        assert!(token.starts_with("ard_"));
        assert!(!dev.revoked);
        assert_eq!(dev.token_sha256, sha256_hex(token.as_bytes()));

        // Plaintext token must never be persisted on disk.
        let disk = fs::read_to_string(dir.join(DEVICES_FILE)).unwrap();
        assert!(!disk.contains(&token));

        let ok = store.verify_token(&token).unwrap().unwrap();
        assert_eq!(ok.id, dev.id);
        assert!(store.verify_token("ard_wrong").unwrap().is_none());
        assert!(store.verify_token("").unwrap().is_none());

        let revoked = store.revoke(&dev.id).unwrap().unwrap();
        assert!(revoked.revoked);
        assert!(store.verify_token(&token).unwrap().is_none());
        assert!(store.revoke("dev-missing").unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn constant_time_eq_checks_exact_match() {
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn verify_timestamp_skew_is_overflow_safe() {
        assert!(verify_timestamp_skew(1000, 1000, DEFAULT_MAX_SKEW_SECS));
        assert!(verify_timestamp_skew(700, 1000, 300));
        assert!(verify_timestamp_skew(1300, 1000, 300));
        assert!(!verify_timestamp_skew(699, 1000, 300));
        assert!(!verify_timestamp_skew(1301, 1000, 300));
        assert!(!verify_timestamp_skew(i64::MIN, i64::MAX, 300));
        assert!(!verify_timestamp_skew(1000, 1000, -1));
    }

    #[test]
    fn nonce_cache_blocks_replays_until_ttl_expires() {
        let cache = NonceCache::new();
        assert!(cache.check_and_record("", 100, 60).is_err());
        assert!(cache.check_and_record("n-1", 100, 60).is_ok());
        assert!(matches!(
            cache.check_and_record("n-1", 120, 60),
            Err(GatewayError::ReplayDetected)
        ));
        assert!(cache.check_and_record("n-1", 160, 60).is_ok());
    }
}
