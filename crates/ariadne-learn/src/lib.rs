//! Multi-instance safe shared learning ledger (`ariadne-learn`).
//!
//! Uses cross-platform OS file locks (`fs2::FileExt::lock_exclusive`) on
//! `<dir>/LOCK`, append-only CRC32C-framed journal segments, and explicit error
//! propagation (fixing the two bugs found in `ITERFORM/Ariadne@23b7bf6`:
//! ignored `record()` failures in `merge_into_main()` and stale published stats
//! after `catch_up()`).

pub mod author;
pub mod credit;
pub mod episode;
pub mod guidance;
pub mod inspect;
pub mod task_outcome;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg(test)]
const SEGMENT_FILE: &str = "seg-00000001.jnl";
const DEFAULT_MAX_SEGMENT_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB
const SNAPSHOT_FILE: &str = "snapshot.json";
const LOCK_FILE: &str = "LOCK";
const PENDING_MERGE_FILE: &str = "PENDING_MERGE";
const MAX_FRAME_BYTES: usize = 1 << 20; // 1 MiB
const HEADER_BYTES: usize = 8; // len: u32 LE + crc32c: u32 LE

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    last_seq: u64,
    stats: Stats,
}

fn load_snapshot(dir: &Path) -> Option<Snapshot> {
    let path = dir.join(SNAPSHOT_FILE);
    let text = fs::read_to_string(&path).ok()?;
    serde_json::from_str::<Snapshot>(&text).ok()
}

fn write_snapshot_atomic(dir: &Path, snap: &Snapshot) -> Result<(), LearnError> {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{SNAPSHOT_FILE}.tmp-{}-{seq}", std::process::id()));
    let target = dir.join(SNAPSHOT_FILE);
    let data = serde_json::to_vec_pretty(snap)?;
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
        return Err(LearnError::Io {
            path: tmp.display().to_string(),
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(LearnError::Io {
            path: target.display().to_string(),
            source,
        });
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum LearnError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("record payload too large ({0} bytes, max {MAX_FRAME_BYTES})")]
    RecordTooLarge(usize),
    #[error("failed to remove PENDING_MERGE marker: {0}")]
    RemovePending(std::io::Error),
    #[error("ingestion rejected: {0}")]
    IngestionRejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecordKind {
    TurnEnd {
        iterations: u32,
        ok: bool,
        duration_ms: u64,
    },
    ToolOutcome {
        name: String,
        ok: bool,
        duration_ms: u64,
    },
    Pin {
        note: String,
    },
    SkillCredit {
        skill: String,
        outcome: String,
        trigger: String,
        #[serde(default)]
        terms: Vec<String>,
        weight_milli: u32,
    },
    SkillState {
        skill: String,
        from: String,
        to: String,
        why: String,
    },
    SkillForget {
        skill: String,
        ts_unix: u64,
    },
    DraftAuthored {
        skill: String,
        category: String,
        kind: String,
        day_key: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub seq: u64,
    pub ts_unix: u64,
    pub kind: RecordKind,
}

impl Record {
    pub fn new(kind: RecordKind) -> Self {
        let ts_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self { seq: 0, ts_unix, kind }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStats {
    pub calls: u64,
    pub ok: u64,
    pub total_ms: u64,
    /// The last `guidance::DUR_RING` measured durations (ms) in arrival order. A ring, not a
    /// histogram: the fold stays bounded and deterministic, and call-rhythm guidance only ever
    /// asks for percentiles of the recent ring. Unmeasured calls (duration 0) do not feed it.
    #[serde(default)]
    pub dur_ring: Vec<u64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardStats {
    pub offers: u64,
    pub opens: u64,
    pub helped: u64,
    pub failed: u64,
    pub ignored: u64,
    pub last_used_unix: u64,
    pub last_fail_unix: u64,
    #[serde(default)]
    pub terms: BTreeMap<String, u64>,
    #[serde(default)]
    pub triggers: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub records: u64,
    pub turns: u64,
    pub turns_ok: u64,
    pub tool_calls: u64,
    pub tool_ok: u64,
    pub pins: u64,
    pub torn_bytes: u64,
    pub by_tool: BTreeMap<String, ToolStats>,
    #[serde(default)]
    pub by_skill: BTreeMap<String, CardStats>,
    #[serde(default)]
    pub forgotten: BTreeSet<String>,
    #[serde(default)]
    pub drafts_by_day: BTreeMap<u64, usize>,
}

impl Stats {
    pub fn apply(&mut self, r: &Record) {
        self.records += 1;
        match &r.kind {
            RecordKind::TurnEnd { ok, .. } => {
                self.turns += 1;
                if *ok {
                    self.turns_ok += 1;
                }
            }
            RecordKind::ToolOutcome {
                name,
                ok,
                duration_ms,
            } => {
                self.tool_calls += 1;
                if *ok {
                    self.tool_ok += 1;
                }
                let entry = self.by_tool.entry(name.clone()).or_default();
                entry.calls += 1;
                if *ok {
                    entry.ok += 1;
                }
                entry.total_ms = entry.total_ms.saturating_add(*duration_ms);
                if *duration_ms > 0 {
                    entry.dur_ring.push(*duration_ms);
                    if entry.dur_ring.len() > guidance::DUR_RING {
                        let excess = entry.dur_ring.len() - guidance::DUR_RING;
                        entry.dur_ring.drain(..excess);
                    }
                }
            }
            RecordKind::Pin { .. } => {
                self.pins += 1;
            }
            RecordKind::SkillCredit {
                skill,
                outcome,
                trigger,
                terms,
                weight_milli: _,
            } => {
                let cs = self.by_skill.entry(skill.clone()).or_default();
                cs.offers += 1;
                cs.last_used_unix = cs.last_used_unix.max(r.ts_unix);
                match outcome.as_str() {
                    "helped" => {
                        cs.opens += 1;
                        cs.helped += 1;
                    }
                    "failed" => {
                        cs.opens += 1;
                        cs.failed += 1;
                        cs.last_fail_unix = cs.last_fail_unix.max(r.ts_unix);
                    }
                    "ignored" => {
                        cs.ignored += 1;
                    }
                    _ => {}
                }
                for term in terms {
                    let t = term.trim().to_ascii_lowercase();
                    if !t.is_empty() {
                        *cs.terms.entry(t).or_insert(0) += 1;
                    }
                }
                let trig = trigger.trim();
                if !trig.is_empty()
                    && !cs.triggers.iter().any(|existing| existing == trig)
                    && cs.triggers.len() < 8
                {
                    cs.triggers.push(trig.to_owned());
                }
            }
            RecordKind::SkillState { .. } => {}
            RecordKind::SkillForget { skill, .. } => {
                self.forgotten.insert(skill.clone());
            }
            RecordKind::DraftAuthored { day_key, .. } => {
                *self.drafts_by_day.entry(*day_key).or_insert(0) += 1;
            }
        }
    }

    pub fn tool_success_pct(&self) -> Option<u32> {
        if self.tool_calls == 0 {
            return None;
        }
        Some(((self.tool_ok * 100) / self.tool_calls) as u32)
    }

    /// Beta-smoothed efficacy prior for a skill clamped to `[-0.5, 0.5]`.
    /// Returns `0.0` when the skill has no evidence or is forgotten.
    pub fn skill_prior(&self, skill: &str) -> f64 {
        if self.forgotten.contains(skill) {
            return 0.0;
        }
        let Some(cs) = self.by_skill.get(skill) else {
            return 0.0;
        };
        let evidence = cs.helped + cs.failed;
        if evidence == 0 {
            return 0.0;
        }
        let p = (cs.helped as f64 + 1.0) / (evidence as f64 + 2.0);
        ((p - 0.5) * 2.0).clamp(-0.5, 0.5)
    }

    /// Bayesian-shrunk priors mapped to `[-1.0, 1.0]` using Beta(1, 1) smoothing.
    ///
    /// Includes tool priors (`by_tool`) plus non-forgotten skill priors (`by_skill`,
    /// clamped to `[-0.5, 0.5]`) without overriding existing `by_tool` keys.
    pub fn priors(&self) -> BTreeMap<String, f64> {
        let mut out: BTreeMap<String, f64> = self
            .by_tool
            .iter()
            .map(|(name, ts)| {
                let p = (ts.ok as f64 + 1.0) / (ts.calls as f64 + 2.0);
                (name.clone(), (p - 0.5) * 2.0)
            })
            .collect();
        for skill in self.by_skill.keys() {
            if !self.forgotten.contains(skill) {
                out.entry(skill.clone())
                    .or_insert_with(|| self.skill_prior(skill));
            }
        }
        out
    }
}

/// Cross-platform RAII exclusive file lock backed by `fs2`.
struct FileLock {
    file: File,
}

impl FileLock {
    fn acquire(path: &Path) -> Result<Self, LearnError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|source| LearnError::Io {
                path: path.display().to_string(),
                source,
            })?;
        file.lock_exclusive().map_err(|source| LearnError::Io {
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

fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, LearnError> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(LearnError::RecordTooLarge(payload.len()));
    }
    let len = payload.len() as u32;
    let crc = crc32c::crc32c(payload);
    let mut out = Vec::with_capacity(HEADER_BYTES + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

#[derive(Default)]
struct ReplayResult {
    records: Vec<Record>,
    last_seq: u64,
    torn_bytes: u64,
}

fn segment_path(dir: &Path, idx: u64) -> PathBuf {
    dir.join(format!("seg-{idx:08}.jnl"))
}

fn parse_segment_index(file_name: &str) -> Option<u64> {
    let rest = file_name.strip_prefix("seg-")?.strip_suffix(".jnl")?;
    if rest.len() != 8 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok().filter(|&n| n >= 1)
}

fn list_segments(dir: &Path) -> Vec<(u64, PathBuf)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && let Some(idx) = parse_segment_index(s)
        {
            out.push((idx, entry.path()));
        }
    }
    out.sort_by_key(|(idx, _)| *idx);
    out
}

/// Replay all valid CRC32C-checked frames across `seg-NNNNNNNN.jnl` in ascending order.
/// Stops cleanly at any truncated or CRC-mismatched tail frame and records `torn_bytes`.
fn replay_dir(dir: &Path, after_seq: u64) -> Result<ReplayResult, LearnError> {
    let segments = list_segments(dir);
    if segments.is_empty() {
        return Ok(ReplayResult::default());
    }

    let mut out = ReplayResult::default();
    'segments: for (_idx, seg_path) in segments {
        let mut file = File::open(&seg_path).map_err(|source| LearnError::Io {
            path: seg_path.display().to_string(),
            source,
        })?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|source| LearnError::Io {
            path: seg_path.display().to_string(),
            source,
        })?;

        let mut pos = 0usize;
        while pos < bytes.len() {
            if bytes.len() - pos < HEADER_BYTES {
                out.torn_bytes += (bytes.len() - pos) as u64;
                break 'segments;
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
                out.torn_bytes += (bytes.len() - pos) as u64;
                break 'segments;
            }
            let payload = &bytes[pos + HEADER_BYTES..pos + HEADER_BYTES + len];
            if crc32c::crc32c(payload) != expected_crc {
                out.torn_bytes += (bytes.len() - pos) as u64;
                break 'segments;
            }
            if payload.first() != Some(&b'{') {
                // Intact non-JSON binary frame (e.g. upstream C++ Ariadne learn journal v1).
                if payload.len() >= 9 && payload[0] == 1 {
                    let seq = u64::from_le_bytes([
                        payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
                        payload[7], payload[8],
                    ]);
                    if seq > out.last_seq {
                        out.last_seq = seq;
                    }
                }
                pos += HEADER_BYTES + len;
                continue;
            }
            let Ok(rec) = serde_json::from_slice::<Record>(payload) else {
                out.torn_bytes += (bytes.len() - pos) as u64;
                break 'segments;
            };
            if rec.seq > out.last_seq {
                out.last_seq = rec.seq;
            }
            if rec.seq > after_seq {
                out.records.push(rec);
            }
            pos += HEADER_BYTES + len;
        }
    }
    Ok(out)
}

#[derive(Default)]
struct InnerState {
    last_seq: u64,
    stats: Stats,
}

/// Multi-instance safe shared learning ledger.
#[derive(Clone)]
pub struct Ledger {
    dir: PathBuf,
    max_segment_bytes: u64,
    state: Arc<RwLock<InnerState>>,
}

impl Ledger {
    pub fn open_shared(dir: impl Into<PathBuf>) -> Result<Self, LearnError> {
        Self::open_shared_with_segment_bytes(dir, DEFAULT_MAX_SEGMENT_BYTES)
    }

    pub fn open_shared_with_segment_bytes(
        dir: impl Into<PathBuf>,
        max_segment_bytes: u64,
    ) -> Result<Self, LearnError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|source| LearnError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let _lk = FileLock::acquire(&dir.join(LOCK_FILE))?;
        let mut st = InnerState::default();
        if let Some(snap) = load_snapshot(&dir) {
            st.last_seq = snap.last_seq;
            st.stats = snap.stats;
        }
        Self::catch_up_inner(&dir, &mut st)?;
        Ok(Self {
            dir,
            max_segment_bytes: max_segment_bytes.max(1),
            state: Arc::new(RwLock::new(st)),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Acquire the cross-process lock, catch up with peer writes, append one
    /// durable CRC32C-framed record, sync, and publish updated `Stats`.
    pub fn record(&self, kind: RecordKind) -> Result<u64, LearnError> {
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut st = self.state.write().unwrap_or_else(|p| p.into_inner());
        Self::catch_up_inner(&self.dir, &mut st)?;

        let next_seq = st.last_seq + 1;
        let mut rec = Record::new(kind);
        rec.seq = next_seq;
        let payload = serde_json::to_vec(&rec)?;
        let frame = encode_frame(&payload)?;

        let seg_path = match list_segments(&self.dir).last() {
            Some((idx, path)) => {
                let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                if len >= self.max_segment_bytes {
                    segment_path(&self.dir, idx + 1)
                } else {
                    path.clone()
                }
            }
            None => segment_path(&self.dir, 1),
        };
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&seg_path)
            .map_err(|source| LearnError::Io {
                path: seg_path.display().to_string(),
                source,
            })?;
        file.write_all(&frame).map_err(|source| LearnError::Io {
            path: seg_path.display().to_string(),
            source,
        })?;
        file.sync_data().map_err(|source| LearnError::Io {
            path: seg_path.display().to_string(),
            source,
        })?;

        st.last_seq = next_seq;
        st.stats.apply(&rec);
        Ok(next_seq)
    }

    /// Fold any records written by peer instances since our last observed `seq`.
    /// Always updates the published `Stats` snapshot (even if `torn_bytes` changed
    /// or 0 new peer records were found).
    pub fn catch_up(&self) -> Result<u64, LearnError> {
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut st = self.state.write().unwrap_or_else(|p| p.into_inner());
        Self::catch_up_inner(&self.dir, &mut st)
    }

    fn catch_up_inner(dir: &Path, st: &mut InnerState) -> Result<u64, LearnError> {
        // Adopt a newer peer snapshot first (always updates published Stats even with 0 peer records).
        if let Some(snap) = load_snapshot(dir)
            && snap.last_seq > st.last_seq
        {
            st.last_seq = snap.last_seq;
            st.stats = snap.stats;
        }
        let replay = replay_dir(dir, st.last_seq)?;
        let added = replay.records.len() as u64;
        for r in &replay.records {
            st.stats.apply(r);
        }
        st.last_seq = st.last_seq.max(replay.last_seq);
        st.stats.torn_bytes = replay.torn_bytes;
        Ok(added)
    }

    /// Atomically persist the current folded state to `snapshot.json` under `LOCK`.
    pub fn compact_snapshot(&self) -> Result<u64, LearnError> {
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut st = self.state.write().unwrap_or_else(|p| p.into_inner());
        Self::catch_up_inner(&self.dir, &mut st)?;
        let snap = Snapshot {
            last_seq: st.last_seq,
            stats: st.stats.clone(),
        };
        write_snapshot_atomic(&self.dir, &snap)?;
        Ok(st.last_seq)
    }

    /// Return a snapshot of the currently published `Stats`.
    pub fn stats(&self) -> Stats {
        self.state
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .stats
            .clone()
    }

    /// Read-only load of all valid records in `dir` without creating files or taking a write lock.
    pub fn load_readonly(dir: &Path) -> Result<Stats, LearnError> {
        let mut st = InnerState::default();
        if let Some(snap) = load_snapshot(dir) {
            st.last_seq = snap.last_seq;
            st.stats = snap.stats;
        }
        Self::catch_up_inner(dir, &mut st)?;
        Ok(st.stats)
    }

    /// Read-only replay of all valid journal records in `dir`.
    pub fn replay_all_readonly(dir: &Path) -> Result<Vec<Record>, LearnError> {
        Ok(replay_dir(dir, 0)?.records)
    }

    /// Replay all records from `self.dir` into `main_dir`.
    ///
    /// Unlike `ITERFORM/Ariadne@23b7bf6`, every `main.record(...)` error is
    /// propagated immediately and `PENDING_MERGE` is removed ONLY after every
    /// record succeeds durably.
    pub fn merge_into_main(&self, main_dir: &Path) -> Result<u64, LearnError> {
        let main = Ledger::open_shared(main_dir)?;
        let local = replay_dir(&self.dir, 0)?;
        let mut merged = 0u64;
        for rec in local.records {
            main.record(rec.kind)?;
            merged += 1;
        }
        let pending = self.dir.join(PENDING_MERGE_FILE);
        if pending.exists() {
            fs::remove_file(&pending).map_err(LearnError::RemovePending)?;
        }
        Ok(merged)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_ledger_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-learn-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn roundtrip_record_and_readonly_reload() {
        let dir = temp_ledger_dir("roundtrip");
        let ledger = Ledger::open_shared(&dir).unwrap();
        assert_eq!(
            ledger
                .record(RecordKind::ToolOutcome {
                    name: "read_file".to_owned(),
                    ok: true,
                    duration_ms: 12,
                })
                .unwrap(),
            1
        );
        assert_eq!(
            ledger
                .record(RecordKind::TurnEnd {
                    iterations: 2,
                    ok: true,
                    duration_ms: 450,
                })
                .unwrap(),
            2
        );
        assert_eq!(
            ledger
                .record(RecordKind::Pin {
                    note: "remember this".to_owned(),
                })
                .unwrap(),
            3
        );

        let ro = Ledger::load_readonly(&dir).unwrap();
        assert_eq!(ro.records, 3);
        assert_eq!(ro.turns, 1);
        assert_eq!(ro.tool_calls, 1);
        assert_eq!(ro.tool_ok, 1);
        assert_eq!(ro.pins, 1);
        assert_eq!(ro.torn_bytes, 0);
        assert_eq!(ro.by_tool["read_file"].calls, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_multi_instance_convergence() {
        let dir = temp_ledger_dir("multi");
        let a = Ledger::open_shared(&dir).unwrap();
        let b = Ledger::open_shared(&dir).unwrap();

        for i in 0..10 {
            a.record(RecordKind::ToolOutcome {
                name: format!("tool_a_{}", i % 2),
                ok: true,
                duration_ms: 5,
            })
            .unwrap();
            b.record(RecordKind::ToolOutcome {
                name: "tool_b".to_owned(),
                ok: i % 2 == 0,
                duration_ms: 7,
            })
            .unwrap();
        }

        a.catch_up().unwrap();
        b.catch_up().unwrap();
        assert_eq!(a.stats().records, 20);
        assert_eq!(b.stats().records, 20);
        assert_eq!(a.stats(), b.stats());

        let ro = Ledger::load_readonly(&dir).unwrap();
        assert_eq!(ro, a.stats());
        assert_eq!(ro.torn_bytes, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn torn_tail_is_ignored_cleanly() {
        let dir = temp_ledger_dir("torn");
        let ledger = Ledger::open_shared(&dir).unwrap();
        ledger
            .record(RecordKind::Pin {
                note: "good".to_owned(),
            })
            .unwrap();

        // Append garbage partial frame bytes.
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.join(SEGMENT_FILE))
            .unwrap();
        f.write_all(&[0x10, 0x00, 0x00, 0x00, 0xde, 0xad, 0xbe, 0xef, 0x01])
            .unwrap();
        drop(f);

        let ro = Ledger::load_readonly(&dir).unwrap();
        assert_eq!(ro.records, 1);
        assert_eq!(ro.pins, 1);
        assert_eq!(ro.torn_bytes, 9);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_into_main_copies_records_and_clears_pending_marker() {
        let local_dir = temp_ledger_dir("merge_local");
        let main_dir = temp_ledger_dir("merge_main");
        let local = Ledger::open_shared(&local_dir).unwrap();
        local
            .record(RecordKind::Pin {
                note: "from local".to_owned(),
            })
            .unwrap();
        fs::write(local_dir.join(PENDING_MERGE_FILE), b"1").unwrap();

        let merged = local.merge_into_main(&main_dir).unwrap();
        assert_eq!(merged, 1);
        assert!(!local_dir.join(PENDING_MERGE_FILE).exists());
        assert_eq!(Ledger::load_readonly(&main_dir).unwrap().pins, 1);

        let _ = fs::remove_dir_all(&local_dir);
        let _ = fs::remove_dir_all(&main_dir);
    }

    #[test]
    fn snapshot_compaction_and_peer_catch_up() {
        let dir = temp_ledger_dir("snap");
        let a = Ledger::open_shared(&dir).unwrap();
        let b = Ledger::open_shared(&dir).unwrap();

        a.record(RecordKind::ToolOutcome {
            name: "read_file".to_owned(),
            ok: true,
            duration_ms: 10,
        })
        .unwrap();
        a.record(RecordKind::Pin {
            note: "snap me".to_owned(),
        })
        .unwrap();

        let seq = a.compact_snapshot().unwrap();
        assert_eq!(seq, 2);
        assert!(dir.join(SNAPSHOT_FILE).exists());

        // Instance B catches up directly via the newer snapshot even with 0 new records after it.
        b.catch_up().unwrap();
        assert_eq!(b.stats(), a.stats());
        assert_eq!(Ledger::load_readonly(&dir).unwrap(), a.stats());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_segments_and_replays_in_order() {
        let dir = temp_ledger_dir("rotate");
        let ledger = Ledger::open_shared_with_segment_bytes(&dir, 128).unwrap();
        for i in 0..5 {
            ledger
                .record(RecordKind::Pin {
                    note: format!("entry number {i} with padding to force rotation"),
                })
                .unwrap();
        }
        let segs = list_segments(&dir);
        assert!(segs.len() >= 3, "expected >=3 segments, got {}", segs.len());

        let ro = Ledger::load_readonly(&dir).unwrap();
        assert_eq!(ro.records, 5);
        assert_eq!(ro.pins, 5);
        assert_eq!(ro.torn_bytes, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn computes_shrunk_priors() {
        let mut st = Stats::default();
        st.by_tool.insert(
            "good".to_owned(),
            ToolStats {
                calls: 8,
                ok: 8,
                total_ms: 80,
                dur_ring: Vec::new(),
            },
        );
        st.by_tool.insert(
            "bad".to_owned(),
            ToolStats {
                calls: 8,
                ok: 0,
                total_ms: 80,
                dur_ring: Vec::new(),
            },
        );
        st.by_tool.insert(
            "even".to_owned(),
            ToolStats {
                calls: 4,
                ok: 2,
                total_ms: 40,
                dur_ring: Vec::new(),
            },
        );
        let priors = st.priors();
        assert!((priors["good"] - 0.8).abs() < 1e-9);
        assert!((priors["bad"] - (-0.8)).abs() < 1e-9);
        assert!((priors["even"] - 0.0).abs() < 1e-9);
    }

    #[test]
    fn multi_thread_soak_converges_without_corruption() {
        let dir = temp_ledger_dir("soak");
        let ledger = Ledger::open_shared_with_segment_bytes(&dir, 512).unwrap();
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let l = ledger.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        l.record(RecordKind::ToolOutcome {
                            name: format!("tool_{t}"),
                            ok: i % 5 != 0,
                            duration_ms: i as u64,
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let seq = ledger.compact_snapshot().unwrap();
        assert_eq!(seq, 100);
        let ro = Ledger::load_readonly(&dir).unwrap();
        assert_eq!(ro.records, 100);
        assert_eq!(ro.torn_bytes, 0);
        assert!(list_segments(&dir).len() > 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_skips_valid_cpp_binary_frames_without_torn_bytes() {
        let dir = temp_ledger_dir("cpp-frames");
        fs::create_dir_all(&dir).unwrap();
        let cpp_seq: u64 = 42;
        let mut cpp_payload = vec![1u8];
        cpp_payload.extend_from_slice(&cpp_seq.to_le_bytes());
        cpp_payload.extend_from_slice(b"\x00\x09mazemaker_test");
        let cpp_frame = encode_frame(&cpp_payload).unwrap();

        let rust_rec = Record {
            seq: cpp_seq + 1,
            ts_unix: 1_700_000_000,
            kind: RecordKind::Pin {
                note: "rust record after cpp frame".to_owned(),
            },
        };
        let rust_frame = encode_frame(&serde_json::to_vec(&rust_rec).unwrap()).unwrap();

        let mut f = File::create(dir.join(SEGMENT_FILE)).unwrap();
        f.write_all(&cpp_frame).unwrap();
        f.write_all(&rust_frame).unwrap();
        f.sync_all().unwrap();
        drop(f);

        let ledger = Ledger::open_shared(&dir).unwrap();
        let st = ledger.stats();
        assert_eq!(st.torn_bytes, 0);
        assert_eq!(st.records, 1);
        assert_eq!(st.pins, 1);

        let next_seq = ledger
            .record(RecordKind::Pin {
                note: "follow-up".to_owned(),
            })
            .unwrap();
        assert!(next_seq > cpp_seq + 1, "expected seq > {}, got {next_seq}", cpp_seq + 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
