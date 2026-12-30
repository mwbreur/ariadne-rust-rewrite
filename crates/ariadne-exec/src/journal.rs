//! Crash-recoverable CRC32C-framed, SHA-256 hash-chained WAL (`seg-NNNNNNNN.jnl`).

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ExecError;

const LOCK_FILE: &str = "LOCK";
const HEADER_BYTES: usize = 8; // len: u32 LE + crc32c: u32 LE
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    Buffered,
    Sync,
}

/// Generate a 128-bit CSPRNG task ID encoded as 32 lowercase hex characters.
pub fn new_task_id() -> String {
    let mut buf = [0u8; 16];
    let _ = getrandom::getrandom(&mut buf);
    let mut out = String::with_capacity(32);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JournalEntryKind {
    BatchStarted {
        node_count: usize,
        source_revision: String,
    },
    PreEffectBarrier {
        node_ids: Vec<String>,
    },
    NodeCompleted {
        node_id: String,
        tool: String,
        status: String,
        duration_ms: u64,
        artifact_hash: Option<String>,
    },
    /// Commit gate opened verification for this node (issue #31). A durable
    /// barrier plus this record means "effects happened, verdict pending".
    NodeVerifying {
        node_id: String,
    },
    /// An independent adapter verified the node's effects; commit is allowed.
    NodeVerified {
        node_id: String,
        adapters_passed: usize,
        duration_ms: u64,
    },
    /// The node's results are durable and acknowledged.
    NodeCommitted {
        node_id: String,
    },
    /// An adapter rejected the node's effects; the node failed its gate.
    NodeCheckFailed {
        node_id: String,
        adapter: String,
        reason: String,
    },
    BatchFinished {
        succeeded: usize,
        failed: usize,
        cancelled: usize,
        total_ms: u64,
    },
    BatchRefused {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    pub seq: u64,
    pub ts_unix: u64,
    pub task_id: String,
    pub prev_hash: String,
    pub hash: String,
    pub kind: JournalEntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryStatus {
    Clean,
    NeedsRecovery { pending_nodes: Vec<String> },
    BlockedForOperator { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalReport {
    pub records: usize,
    pub torn_bytes: u64,
    pub last_hash: String,
    pub status: RecoveryStatus,
}

struct FileLock {
    file: File,
}

impl FileLock {
    fn acquire(path: &Path) -> Result<Self, ExecError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|source| ExecError::Io {
                path: path.display().to_string(),
                source,
            })?;
        file.lock_exclusive().map_err(|source| ExecError::Io {
            path: path.display().to_string(),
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

pub struct Journal {
    dir: PathBuf,
    _lock: FileLock,
    last_seq: u64,
    last_hash: String,
    max_segment_bytes: u64,
}

impl Journal {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, ExecError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|source| ExecError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let lock = FileLock::acquire(&dir.join(LOCK_FILE))?;
        let report = Self::verify_and_recover(&dir)?;
        if let RecoveryStatus::BlockedForOperator { reason } = report.status {
            return Err(ExecError::Integrity(format!("journal blocked: {reason}")));
        }
        Ok(Self {
            dir,
            _lock: lock,
            last_seq: report.records as u64,
            last_hash: report.last_hash,
            max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES,
        })
    }

    pub fn last_hash(&self) -> &str {
        &self.last_hash
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn append(
        &mut self,
        task_id: &str,
        kind: JournalEntryKind,
        durability: Durability,
    ) -> Result<JournalRecord, ExecError> {
        let seq = self.last_seq + 1;
        let ts_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let prev_hash = self.last_hash.clone();
        let kind_json = serde_json::to_string(&kind)?;
        let hash = chain_hash(seq, &prev_hash, task_id, ts_unix, &kind_json);
        let rec = JournalRecord {
            seq,
            ts_unix,
            task_id: task_id.to_owned(),
            prev_hash,
            hash: hash.clone(),
            kind,
        };
        let payload = serde_json::to_vec(&rec)?;
        if payload.len() > MAX_FRAME_BYTES {
            return Err(ExecError::Integrity(format!(
                "journal record exceeds max size ({} B)",
                payload.len()
            )));
        }
        let crc = crc32c::crc32c(&payload);
        let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc.to_le_bytes());
        frame.extend_from_slice(&payload);

        let seg_path = match list_segments(&self.dir).last() {
            Some((idx, p)) => {
                let len = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                if len >= self.max_segment_bytes {
                    self.dir.join(format!("seg-{:08}.jnl", idx + 1))
                } else {
                    p.clone()
                }
            }
            None => self.dir.join("seg-00000001.jnl"),
        };

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&seg_path)
            .map_err(|source| ExecError::Io {
                path: seg_path.display().to_string(),
                source,
            })?;
        file.write_all(&frame).map_err(|source| ExecError::Io {
            path: seg_path.display().to_string(),
            source,
        })?;
        if durability == Durability::Sync {
            file.sync_data().map_err(|source| ExecError::Io {
                path: seg_path.display().to_string(),
                source,
            })?;
        }
        self.last_seq = seq;
        self.last_hash = hash;
        Ok(rec)
    }

    /// Read-only verification of CRC32C frames, SHA-256 chain integrity, and pending barriers.
    pub fn verify_and_recover(dir: &Path) -> Result<JournalReport, ExecError> {
        let scan = scan_segments(dir)?;
        let mut pending: BTreeSet<String> = BTreeSet::new();
        for rec in &scan.records {
            match &rec.kind {
                JournalEntryKind::PreEffectBarrier { node_ids } => {
                    for id in node_ids {
                        pending.insert(format!("{}:{id}", rec.task_id));
                    }
                }
                JournalEntryKind::NodeCompleted { node_id, .. } => {
                    pending.remove(&format!("{}:{node_id}", rec.task_id));
                }
                _ => {}
            }
        }
        let status = if let Some(reason) = scan.blocked_reason {
            RecoveryStatus::BlockedForOperator { reason }
        } else if scan.torn_bytes > 0 || !pending.is_empty() {
            RecoveryStatus::NeedsRecovery {
                pending_nodes: pending.into_iter().collect(),
            }
        } else {
            RecoveryStatus::Clean
        };

        Ok(JournalReport {
            records: scan.records.len(),
            torn_bytes: scan.torn_bytes,
            last_hash: scan.last_hash,
            status,
        })
    }
}

/// One pass over the segment frames: the chain-valid records in order, how many trailing bytes
/// were torn (last segment only), why a hard-corruption scan stopped early, and the chain head
/// after the last decoded record.
struct SegmentScan {
    records: Vec<JournalRecord>,
    torn_bytes: u64,
    blocked_reason: Option<String>,
    last_hash: String,
}

/// A single verified pass over every `seg-*.jnl` frame in `dir`: CRC32C per frame, the SHA-256
/// chain from GENESIS_HASH, and frame JSON decoded into records. Shared by verify_and_recover
/// and scan_records so both see byte-identical decode rules.
fn scan_segments(dir: &Path) -> Result<SegmentScan, ExecError> {
    let segments = list_segments(dir);
    let mut records: Vec<JournalRecord> = Vec::new();
    let mut torn_bytes = 0u64;
    let mut expected_prev = GENESIS_HASH.to_owned();
    let mut blocked_reason: Option<String> = None;

    'outer: for (seg_idx_pos, (_idx, seg_path)) in segments.iter().enumerate() {
        let is_last_seg = seg_idx_pos + 1 == segments.len();
        let mut bytes = Vec::new();
        File::open(seg_path)
            .and_then(|mut f| f.read_to_end(&mut bytes))
            .map_err(|source| ExecError::Io {
                path: seg_path.display().to_string(),
                source,
            })?;

        let mut pos = 0usize;
        while pos < bytes.len() {
            if bytes.len() - pos < HEADER_BYTES {
                if is_last_seg {
                    torn_bytes += (bytes.len() - pos) as u64;
                } else {
                    blocked_reason = Some("truncated frame in non-tail segment".to_owned());
                }
                break 'outer;
            }
            let len =
                u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                    as usize;
            let expected_crc = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]);
            if len > MAX_FRAME_BYTES || bytes.len() - pos - HEADER_BYTES < len {
                if is_last_seg {
                    torn_bytes += (bytes.len() - pos) as u64;
                } else {
                    blocked_reason = Some("corrupt frame length in non-tail segment".to_owned());
                }
                break 'outer;
            }
            let payload = &bytes[pos + HEADER_BYTES..pos + HEADER_BYTES + len];
            if crc32c::crc32c(payload) != expected_crc {
                if is_last_seg && pos + HEADER_BYTES + len == bytes.len() {
                    torn_bytes += (bytes.len() - pos) as u64;
                } else {
                    blocked_reason = Some(format!(
                        "CRC mismatch at record #{} (byte {pos})",
                        records.len() + 1
                    ));
                }
                break 'outer;
            }
            let Ok(rec) = serde_json::from_slice::<JournalRecord>(payload) else {
                blocked_reason = Some(format!("malformed JSON at record #{}", records.len() + 1));
                break 'outer;
            };
            if rec.prev_hash != expected_prev {
                blocked_reason = Some(format!(
                    "broken hash chain at seq {}: expected {expected_prev}, got {}",
                    rec.seq, rec.prev_hash
                ));
                break 'outer;
            }
            let kind_json = serde_json::to_string(&rec.kind)?;
            let recomputed = chain_hash(
                rec.seq,
                &rec.prev_hash,
                &rec.task_id,
                rec.ts_unix,
                &kind_json,
            );
            if rec.hash != recomputed {
                blocked_reason = Some(format!("record hash mismatch at seq {}", rec.seq));
                break 'outer;
            }
            expected_prev = rec.hash.clone();
            records.push(rec);
            pos += HEADER_BYTES + len;
        }
    }

    Ok(SegmentScan {
        records,
        torn_bytes,
        blocked_reason,
        last_hash: expected_prev,
    })
}

/// Every journal record in `dir`, decoded and chain-verified — the lab scorecard's only input.
/// Errs with `Integrity` when the scan hit hard corruption or a torn tail, so an Ok result is
/// always a complete, verified ledger. A NeedsRecovery journal (pending barriers, no corruption)
/// still decodes; recovery state stays verify_and_recover's business.
pub fn scan_records(dir: &Path) -> Result<Vec<JournalRecord>, ExecError> {
    let scan = scan_segments(dir)?;
    if let Some(reason) = scan.blocked_reason {
        return Err(ExecError::Integrity(format!("journal integrity: {reason}")));
    }
    if scan.torn_bytes > 0 {
        return Err(ExecError::Integrity(format!(
            "journal integrity: {} torn trailing bytes",
            scan.torn_bytes
        )));
    }
    Ok(scan.records)
}

fn chain_hash(seq: u64, prev_hash: &str, task_id: &str, ts_unix: u64, kind_json: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(seq.to_le_bytes());
    hasher.update(prev_hash.as_bytes());
    hasher.update(task_id.as_bytes());
    hasher.update(ts_unix.to_le_bytes());
    hasher.update(kind_json.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn list_segments(dir: &Path) -> Vec<(u64, PathBuf)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        if let Some(name) = entry.file_name().to_str()
            && let Some(rest) = name
                .strip_prefix("seg-")
                .and_then(|s| s.strip_suffix(".jnl"))
            && rest.len() == 8
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(idx) = rest.parse::<u64>()
        {
            out.push((idx, entry.path()));
        }
    }
    out.sort_by_key(|(idx, _)| *idx);
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-exec-jnl-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn generates_128_bit_unique_task_ids() {
        let a = new_task_id();
        let b = new_task_id();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert_ne!(a, b);
    }

    #[test]
    fn hash_chain_sync_barrier_and_torn_tail_recovery() {
        let dir = temp_dir("chain");
        let tid = new_task_id();
        {
            let mut j = Journal::open(&dir).unwrap();
            j.append(
                &tid,
                JournalEntryKind::BatchStarted {
                    node_count: 1,
                    source_revision: "abc123".to_owned(),
                },
                Durability::Buffered,
            )
            .unwrap();
            j.append(
                &tid,
                JournalEntryKind::PreEffectBarrier {
                    node_ids: vec!["n0".to_owned()],
                },
                Durability::Sync,
            )
            .unwrap();
        }
        let rep1 = Journal::verify_and_recover(&dir).unwrap();
        assert_eq!(rep1.records, 2);
        assert!(matches!(
            rep1.status,
            RecoveryStatus::NeedsRecovery { ref pending_nodes } if pending_nodes.len() == 1
        ));

        {
            let mut j = Journal::open(&dir).unwrap();
            j.append(
                &tid,
                JournalEntryKind::NodeCompleted {
                    node_id: "n0".to_owned(),
                    tool: "write_file".to_owned(),
                    status: "succeeded".to_owned(),
                    duration_ms: 4,
                    artifact_hash: None,
                },
                Durability::Buffered,
            )
            .unwrap();
        }
        assert_eq!(
            Journal::verify_and_recover(&dir).unwrap().status,
            RecoveryStatus::Clean
        );

        // Append torn tail bytes -> NeedsRecovery.
        let seg = dir.join("seg-00000001.jnl");
        let mut f = OpenOptions::new().append(true).open(&seg).unwrap();
        f.write_all(&[0x10, 0x00, 0x00, 0x00, 0xaa, 0xbb]).unwrap();
        drop(f);
        let rep2 = Journal::verify_and_recover(&dir).unwrap();
        assert_eq!(rep2.torn_bytes, 6);
        assert!(matches!(rep2.status, RecoveryStatus::NeedsRecovery { .. }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampered_mid_chain_blocks_for_operator() {
        let dir = temp_dir("tamper");
        let tid = new_task_id();
        {
            let mut j = Journal::open(&dir).unwrap();
            for i in 0..3 {
                j.append(
                    &tid,
                    JournalEntryKind::NodeCompleted {
                        node_id: format!("n{i}"),
                        tool: "read_file".to_owned(),
                        status: "succeeded".to_owned(),
                        duration_ms: 1,
                        artifact_hash: None,
                    },
                    Durability::Buffered,
                )
                .unwrap();
            }
        }
        let seg = dir.join("seg-00000001.jnl");
        let mut data = fs::read(&seg).unwrap();
        data[20] ^= 0xFF;
        fs::write(&seg, &data).unwrap();

        let rep = Journal::verify_and_recover(&dir).unwrap();
        assert!(matches!(
            rep.status,
            RecoveryStatus::BlockedForOperator { .. }
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_records_returns_the_whole_verified_ledger() {
        let dir = temp_dir("scan-ok");
        let task_id = new_task_id();
        {
            let mut j = Journal::open(&dir).unwrap();
            j.append(
                &task_id,
                JournalEntryKind::BatchStarted {
                    node_count: 1,
                    source_revision: "abc123".into(),
                },
                Durability::Sync,
            )
            .unwrap();
            j.append(
                &task_id,
                JournalEntryKind::PreEffectBarrier {
                    node_ids: vec!["n0".to_string()],
                },
                Durability::Sync,
            )
            .unwrap();
            j.append(
                &task_id,
                JournalEntryKind::NodeCompleted {
                    node_id: "n0".into(),
                    tool: "lab".into(),
                    status: "succeeded".into(),
                    duration_ms: 5,
                    artifact_hash: None,
                },
                Durability::Sync,
            )
            .unwrap();
            j.append(
                &task_id,
                JournalEntryKind::BatchFinished {
                    succeeded: 1,
                    failed: 0,
                    cancelled: 0,
                    total_ms: 5,
                },
                Durability::Sync,
            )
            .unwrap();
        }

        let recs = scan_records(&dir).unwrap();
        assert_eq!(recs.len(), 4);
        assert!(matches!(
            &recs[2].kind,
            JournalEntryKind::NodeCompleted { node_id, status, .. }
                if node_id == "n0" && status == "succeeded"
        ));

        // scan and verify agree: same record count, same chain head, clean verdict.
        let rep = Journal::verify_and_recover(&dir).unwrap();
        assert_eq!(rep.records, 4);
        assert!(matches!(rep.status, RecoveryStatus::Clean));
        assert_eq!(recs.last().unwrap().hash, rep.last_hash);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_records_refuses_torn_and_blocked_journals() {
        // Torn tail: a frame header promising payload that never arrived.
        let dir = temp_dir("scan-torn");
        {
            let mut j = Journal::open(&dir).unwrap();
            j.append(
                &new_task_id(),
                JournalEntryKind::BatchStarted {
                    node_count: 0,
                    source_revision: "abc".into(),
                },
                Durability::Sync,
            )
            .unwrap();
        }
        let seg = dir.join("seg-00000001.jnl");
        let mut f = OpenOptions::new().append(true).open(&seg).unwrap();
        // Header claiming a 7-byte payload; no payload follows.
        f.write_all(&[7, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        drop(f);

        assert!(scan_records(&dir).is_err());
        let rep = Journal::verify_and_recover(&dir).unwrap();
        assert!(matches!(rep.status, RecoveryStatus::NeedsRecovery { .. }));
        assert!(rep.torn_bytes > 0);
        let _ = fs::remove_dir_all(&dir);

        // Blocked: a tampered mid-chain payload must refuse both readers.
        let dir2 = temp_dir("scan-blocked");
        {
            let mut j = Journal::open(&dir2).unwrap();
            for i in 0..3 {
                j.append(
                    &format!("task-{i}"),
                    JournalEntryKind::NodeCompleted {
                        node_id: format!("n{i}"),
                        tool: "lab".into(),
                        status: "succeeded".into(),
                        duration_ms: 1,
                        artifact_hash: None,
                    },
                    Durability::Sync,
                )
                .unwrap();
            }
        }
        let seg2 = dir2.join("seg-00000001.jnl");
        let mut data = fs::read(&seg2).unwrap();
        data[20] ^= 0xFF;
        fs::write(&seg2, data).unwrap();

        assert!(matches!(
            scan_records(&dir2).unwrap_err(),
            ExecError::Integrity(_)
        ));
        let rep = Journal::verify_and_recover(&dir2).unwrap();
        assert!(!matches!(rep.status, RecoveryStatus::Clean));
        let _ = fs::remove_dir_all(&dir2);
    }
}
