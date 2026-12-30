//! Content-addressed artifact store for large execution outputs (>256 KiB).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ExecError;

pub const DEFAULT_ARTIFACT_THRESHOLD_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub sha256: String,
    pub bytes: usize,
}

#[derive(Debug, Clone)]
pub struct ArtifactStore {
    dir: PathBuf,
}

impl ArtifactStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn store(&self, bytes: &[u8]) -> Result<ArtifactRef, ExecError> {
        let hash = sha256_hex(bytes);
        let bucket = self.dir.join(&hash[..2]);
        fs::create_dir_all(&bucket).map_err(|source| ExecError::Io {
            path: bucket.display().to_string(),
            source,
        })?;
        let target = bucket.join(format!("{hash}.blob"));
        if !target.exists() {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = bucket.join(format!(".{hash}.tmp-{}-{n}", std::process::id()));
            let res = (|| -> std::io::Result<()> {
                let mut f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)?;
                f.write_all(bytes)?;
                f.sync_all()?;
                Ok(())
            })();
            if let Err(source) = res {
                let _ = fs::remove_file(&tmp);
                return Err(ExecError::Io {
                    path: tmp.display().to_string(),
                    source,
                });
            }
            if let Err(source) = fs::rename(&tmp, &target) {
                let _ = fs::remove_file(&tmp);
                return Err(ExecError::Io {
                    path: target.display().to_string(),
                    source,
                });
            }
        }
        Ok(ArtifactRef {
            sha256: hash,
            bytes: bytes.len(),
        })
    }

    pub fn load(&self, sha256: &str) -> Result<Vec<u8>, ExecError> {
        let h = sha256.trim().to_ascii_lowercase();
        if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ExecError::Integrity(format!("invalid artifact sha256 '{sha256}'")));
        }
        let path = self.dir.join(&h[..2]).join(format!("{h}.blob"));
        let bytes = fs::read(&path).map_err(|source| ExecError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let actual = sha256_hex(&bytes);
        if actual != h {
            return Err(ExecError::Integrity(format!(
                "artifact hash mismatch: expected {h}, got {actual}"
            )));
        }
        Ok(bytes)
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-exec-art-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn store_and_load_verify_sha256_integrity() {
        let dir = temp_dir("store");
        let store = ArtifactStore::new(&dir);
        let data = vec![b'A'; DEFAULT_ARTIFACT_THRESHOLD_BYTES + 128];
        let r = store.store(&data).unwrap();
        assert_eq!(r.bytes, data.len());
        assert_eq!(r.sha256.len(), 64);

        let loaded = store.load(&r.sha256).unwrap();
        assert_eq!(loaded, data);

        // Corrupt on disk and ensure integrity check catches it.
        let blob = dir.join(&r.sha256[..2]).join(format!("{}.blob", r.sha256));
        fs::write(&blob, b"corrupted").unwrap();
        assert!(store.load(&r.sha256).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
