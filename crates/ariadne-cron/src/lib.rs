//! Cross-platform file-locked cron job store and schedule parser (`ariadne-cron`).
//!
//! Uses `fs2::FileExt::lock_exclusive` on `<dir>/LOCK` and atomic PID-unique
//! temp+`sync_all`+`rename` writes for `<dir>/jobs.json` and outputs.
//!
//! Issue #59 adds the execution-pipeline contracts: per-job provider/script/skills/
//! timeout fields (all backward compatible via `serde(default)`), a non-blocking
//! cross-process tick lock (`TICK_LOCK`), two-phase run bookkeeping so a crash
//! mid-run never marks a job successful nor loses its schedule advancement, safe
//! pre-run scripts (`script` module), and the cron prompt composer with `[SILENT]`
//! handling (`prompt` module).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod prompt;
pub mod script;

const LOCK_FILE: &str = "LOCK";
const TICK_LOCK_FILE: &str = "TICK_LOCK";
const JOBS_FILE: &str = "jobs.json";
const OUTPUTS_DIR: &str = "outputs";
const MIN_INTERVAL_SECS: u64 = 10;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum CronError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid job_id '{0}'")]
    InvalidJobId(String),
    #[error("invalid schedule '{0}': {1}")]
    InvalidSchedule(String, String),
    #[error("{0}")]
    InvalidInput(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub schedule: String,
    pub prompt: String,
    pub enabled: bool,
    pub paused_reason: Option<String>,
    pub created_unix: u64,
    pub next_run_unix: Option<u64>,
    pub last_run_unix: Option<u64>,
    pub run_count: u64,
    pub last_error: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    /// Saved provider profile name (issue #59). Resolved through the same
    /// `ProviderStore` routing policy interactive turns use. Precedence:
    /// global defaults < active/default config < `job.provider` < `job.model`/`job.base_url`.
    #[serde(default)]
    pub provider: Option<String>,
    /// Pre-run script name, confined to the configured scripts directory.
    #[serde(default)]
    pub script: Option<String>,
    /// Explicitly configured skill names injected into the cron prompt.
    #[serde(default)]
    pub skills: Vec<String>,
    /// Per-job wall-clock watchdog in seconds; `None` uses the configured default.
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// In-process arbitration between interactive turns and cron runs on single-sequence
/// endpoints (issue #59). Interactive turns mark themselves busy; the cron runner
/// parks (leaves jobs due) while the gate is claimed, so a scheduled run can never
/// interleave an interactive turn. Cross-process serialization of scheduler ticks is
/// handled separately by [`TickLock`].
#[derive(Debug, Default)]
pub struct TurnGate {
    claimed: AtomicBool,
}

impl TurnGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while an interactive turn holds the gate.
    pub fn is_busy(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
    }

    /// Mark an interactive turn as active. Idempotent (concurrent interactive turns
    /// simply share the claim); clears on [`TurnGate::release`] from any holder.
    pub fn interactive_begin(&self) {
        self.claimed.store(true, Ordering::Release);
    }

    /// Mark an interactive turn as finished.
    pub fn release(&self) {
        self.claimed.store(false, Ordering::Release);
    }

    /// A cron run may start only when no interactive turn holds the gate.
    pub fn cron_may_run(&self) -> bool {
        !self.is_busy()
    }
}

/// Marker a cron run can reply with to suppress user-facing delivery.
///
/// Upstream `[SILENT]` semantics (issue #59): when the agent's entire reply
/// is exactly this marker, the run is still recorded (output file, job
/// state, learning ledger) so it stays auditable, but no session/history
/// record is surfaced to the user.
pub const SILENT_MARKER: &str = "[SILENT]";

/// True only when `output` is exactly [`SILENT_MARKER`] apart from
/// surrounding whitespace. A report that merely mentions the marker, or
/// adds any other text, is delivered normally.
pub fn is_silent_output(output: &str) -> bool {
    output.trim() == SILENT_MARKER
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Reject empty IDs, `.`, `..`, separators, NUL, and non-alphanumeric chars (except `-`/`_`).
pub fn validate_job_id(id: &str) -> Result<(), CronError> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('\0')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(CronError::InvalidJobId(id.to_owned()));
    }
    Ok(())
}

/// Compute the next UTC unix timestamp for a schedule string.
///
/// Supported formats:
/// - `every:<secs>` (minimum 10 seconds)
/// - `hourly` (every 3600 seconds)
/// - `daily:HH:MM` (next occurrence at UTC HH:MM)
/// - `once:<unix_ts>` (fires once if `unix_ts > now_unix`)
pub fn compute_next_run(schedule: &str, now: u64) -> Result<Option<u64>, CronError> {
    let s = schedule.trim();
    if s == "hourly" {
        return Ok(Some(now.saturating_add(3600)));
    }
    if let Some(secs_str) = s.strip_prefix("every:") {
        let secs = secs_str
            .trim()
            .parse::<u64>()
            .map_err(|_| CronError::InvalidSchedule(s.to_owned(), "expected integer seconds".to_owned()))?;
        if secs < MIN_INTERVAL_SECS {
            return Err(CronError::InvalidSchedule(
                s.to_owned(),
                format!("interval must be >= {MIN_INTERVAL_SECS}s"),
            ));
        }
        return Ok(Some(now.saturating_add(secs)));
    }
    if let Some(ts_str) = s.strip_prefix("once:") {
        let ts = ts_str
            .trim()
            .parse::<u64>()
            .map_err(|_| CronError::InvalidSchedule(s.to_owned(), "expected unix timestamp".to_owned()))?;
        return Ok(if ts > now { Some(ts) } else { None });
    }
    if let Some(hhmm) = s.strip_prefix("daily:") {
        let (h_str, m_str) = hhmm.trim().split_once(':').ok_or_else(|| {
            CronError::InvalidSchedule(s.to_owned(), "expected daily:HH:MM".to_owned())
        })?;
        let hour = h_str
            .parse::<u64>()
            .map_err(|_| CronError::InvalidSchedule(s.to_owned(), "invalid hour".to_owned()))?;
        let min = m_str
            .parse::<u64>()
            .map_err(|_| CronError::InvalidSchedule(s.to_owned(), "invalid minute".to_owned()))?;
        if hour >= 24 || min >= 60 {
            return Err(CronError::InvalidSchedule(
                s.to_owned(),
                "hour must be 0..23 and minute 0..59".to_owned(),
            ));
        }
        let day_secs = 86_400u64;
        let target_offset = hour * 3600 + min * 60;
        let day_start = (now / day_secs) * day_secs;
        let candidate = day_start + target_offset;
        return Ok(Some(if candidate > now {
            candidate
        } else {
            candidate.saturating_add(day_secs)
        }));
    }
    if s.split_whitespace().count() == 5 {
        return compute_next_cron_5(s, now).map(Some);
    }
    Err(CronError::InvalidSchedule(
        s.to_owned(),
        "use hourly, every:<secs>, daily:HH:MM, once:<unix>, or 5-field cron (min hour dom mon dow)".to_owned(),
    ))
}

fn parse_cron_field(field: &str, min: u32, max: u32, schedule: &str) -> Result<Vec<bool>, CronError> {
    let mut allowed = vec![false; (max + 1) as usize];
    for part in field.split(',') {
        let p = part.trim();
        if p.is_empty() {
            return Err(CronError::InvalidSchedule(schedule.to_owned(), format!("empty cron item in '{field}'")));
        }
        let (range_str, step) = if let Some((r, st)) = p.split_once('/') {
            let s = st.parse::<u32>().map_err(|_| CronError::InvalidSchedule(schedule.to_owned(), format!("invalid step '{st}'")))?;
            if s == 0 {
                return Err(CronError::InvalidSchedule(schedule.to_owned(), "cron step must be >= 1".to_owned()));
            }
            (r, s)
        } else {
            (p, 1)
        };
        let (start, end) = if range_str == "*" {
            (min, max)
        } else if let Some((a, b)) = range_str.split_once('-') {
            let lo = a.parse::<u32>().map_err(|_| CronError::InvalidSchedule(schedule.to_owned(), format!("invalid range '{range_str}'")))?;
            let hi = b.parse::<u32>().map_err(|_| CronError::InvalidSchedule(schedule.to_owned(), format!("invalid range '{range_str}'")))?;
            if lo < min || hi > max || lo > hi {
                return Err(CronError::InvalidSchedule(schedule.to_owned(), format!("range '{range_str}' out of bounds {min}..={max}")));
            }
            (lo, hi)
        } else {
            let v = range_str.parse::<u32>().map_err(|_| CronError::InvalidSchedule(schedule.to_owned(), format!("invalid value '{range_str}'")))?;
            if v < min || v > max {
                return Err(CronError::InvalidSchedule(schedule.to_owned(), format!("value {v} out of bounds {min}..={max}")));
            }
            (v, if step > 1 { max } else { v })
        };
        let mut cur = start;
        while cur <= end {
            allowed[cur as usize] = true;
            cur = cur.saturating_add(step);
        }
    }
    Ok(allowed)
}

/// Convert Unix seconds to `(year, month 1..=12, day 1..=31, hour 0..=23, min 0..=59, dow 0..=6 Sun=0)` in UTC.
fn unix_to_utc_parts(ts: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (ts / 86_400) as i64;
    let secs_of_day = (ts % 86_400) as u32;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let dow = ((days + 4).rem_euclid(7)) as u32; // 1970-01-01 was Thursday (4)
    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y, m as u32, d as u32, hour, min, dow)
}

fn compute_next_cron_5(schedule: &str, now: u64) -> Result<u64, CronError> {
    let parts: Vec<&str> = schedule.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(CronError::InvalidSchedule(schedule.to_owned(), "expected 5 cron fields".to_owned()));
    }
    let mins = parse_cron_field(parts[0], 0, 59, schedule)?;
    let hours = parse_cron_field(parts[1], 0, 23, schedule)?;
    let doms = parse_cron_field(parts[2], 1, 31, schedule)?;
    let mons = parse_cron_field(parts[3], 1, 12, schedule)?;
    let mut dows = parse_cron_field(parts[4], 0, 7, schedule)?;
    if dows[7] {
        dows[0] = true; // 7 is Sunday alias
    }
    let start = ((now / 60) + 1) * 60;
    let max_scan = 366 * 24 * 60u64;
    for i in 0..max_scan {
        let cand = start + i * 60;
        let (_y, mon, dom, hour, min, dow) = unix_to_utc_parts(cand);
        if mins[min as usize]
            && hours[hour as usize]
            && doms[dom as usize]
            && mons[mon as usize]
            && dows[dow as usize]
        {
            return Ok(cand);
        }
    }
    Err(CronError::InvalidSchedule(schedule.to_owned(), "no matching run time within 366 days".to_owned()))
}

struct FileLock {
    file: File,
}

impl FileLock {
    fn acquire(path: &Path) -> Result<Self, CronError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|source| CronError::Io {
                path: path.display().to_string(),
                source,
            })?;
        file.lock_exclusive().map_err(|source| CronError::Io {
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

/// Non-blocking, cross-process scheduler tick lock (issue #59). A tick that finds
/// the lock busy skips instead of queueing, so two schedulers can never claim the
/// same due jobs at once. Held for the whole tick pass on `<dir>/TICK_LOCK`.
pub struct TickLock {
    file: File,
}

impl TickLock {
    /// Try to claim the tick lock. Returns `Ok(None)` when another process holds it.
    pub fn try_acquire(dir: &Path) -> Result<Option<Self>, CronError> {
        fs::create_dir_all(dir).map_err(|source| CronError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(TICK_LOCK_FILE))
            .map_err(|source| CronError::Io {
                path: dir.join(TICK_LOCK_FILE).display().to_string(),
                source,
            })?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file })),
            Err(_) => Ok(None),
        }
    }
}

impl Drop for TickLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), CronError> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let fname = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("jobs.json");
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{fname}.tmp-{}-{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(CronError::Io {
            path: tmp.display().to_string(),
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(CronError::Io {
            path: target.display().to_string(),
            source,
        });
    }
    Ok(())
}

#[derive(Clone)]
pub struct JobStore {
    dir: PathBuf,
}

impl JobStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn ensure_dir(&self) -> Result<(), CronError> {
        fs::create_dir_all(&self.dir).map_err(|source| CronError::Io {
            path: self.dir.display().to_string(),
            source,
        })
    }

    fn load_locked(&self) -> Result<Vec<Job>, CronError> {
        let path = self.dir.join(JOBS_FILE);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(&path).map_err(|source| CronError::Io {
            path: path.display().to_string(),
            source,
        })?;
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_str(&text)?)
    }

    fn save_locked(&self, jobs: &[Job]) -> Result<(), CronError> {
        let data = serde_json::to_vec_pretty(jobs)?;
        write_atomic(&self.dir.join(JOBS_FILE), &data)
    }

    pub fn list(&self, include_disabled: bool) -> Result<Vec<Job>, CronError> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let jobs = self.load_locked()?;
        Ok(jobs
            .into_iter()
            .filter(|j| include_disabled || j.enabled)
            .collect())
    }

    pub fn create(&self, name: &str, schedule: &str, prompt: &str) -> Result<Job, CronError> {
        self.create_with_routing(name, schedule, prompt, None, None)
    }

    pub fn create_with_routing(
        &self,
        name: &str,
        schedule: &str,
        prompt: &str,
        model: Option<String>,
        base_url: Option<String>,
    ) -> Result<Job, CronError> {
        self.create_with_options(name, schedule, prompt, model, base_url, None, None, Vec::new(), None)
    }

    /// Full job creation surface (issue #59): provider selection, pre-run script,
    /// configured skills, and a per-job watchdog timeout. All optional fields are
    /// backward compatible with the routing-only constructor above.
    #[allow(clippy::too_many_arguments)]
    pub fn create_with_options(
        &self,
        name: &str,
        schedule: &str,
        prompt: &str,
        model: Option<String>,
        base_url: Option<String>,
        provider: Option<String>,
        script: Option<String>,
        skills: Vec<String>,
        timeout_seconds: Option<u64>,
    ) -> Result<Job, CronError> {
        if name.trim().is_empty() {
            return Err(CronError::InvalidInput("job name must not be empty".to_owned()));
        }
        if prompt.trim().is_empty() {
            return Err(CronError::InvalidInput("job prompt must not be empty".to_owned()));
        }
        let clean_opt = |v: Option<String>| {
            v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
        };
        let now = now_unix();
        let next = compute_next_run(schedule, now)?;
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let job = Job {
            id: format!("job-{now}-{}-{seq}", std::process::id()),
            name: name.trim().to_owned(),
            schedule: schedule.trim().to_owned(),
            prompt: prompt.trim().to_owned(),
            enabled: true,
            paused_reason: None,
            created_unix: now,
            next_run_unix: next,
            last_run_unix: None,
            run_count: 0,
            last_error: None,
            model: clean_opt(model),
            base_url: clean_opt(base_url),
            provider: clean_opt(provider),
            script: clean_opt(script),
            skills: skills
                .into_iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
            timeout_seconds,
        };
        self.ensure_dir()?;
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut jobs = self.load_locked()?;
        jobs.push(job.clone());
        self.save_locked(&jobs)?;
        Ok(job)
    }

    pub fn pause(&self, id: &str, reason: Option<String>) -> Result<Option<Job>, CronError> {
        validate_job_id(id)?;
        self.ensure_dir()?;
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut jobs = self.load_locked()?;
        let mut updated = None;
        for j in &mut jobs {
            if j.id == id {
                j.enabled = false;
                j.paused_reason = reason.clone();
                updated = Some(j.clone());
                break;
            }
        }
        if updated.is_some() {
            self.save_locked(&jobs)?;
        }
        Ok(updated)
    }

    pub fn resume(&self, id: &str) -> Result<Option<Job>, CronError> {
        validate_job_id(id)?;
        self.ensure_dir()?;
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut jobs = self.load_locked()?;
        let now = now_unix();
        let mut updated = None;
        for j in &mut jobs {
            if j.id == id {
                j.enabled = true;
                j.paused_reason = None;
                j.next_run_unix = compute_next_run(&j.schedule, now)?;
                updated = Some(j.clone());
                break;
            }
        }
        if updated.is_some() {
            self.save_locked(&jobs)?;
        }
        Ok(updated)
    }

    pub fn remove(&self, id: &str) -> Result<bool, CronError> {
        validate_job_id(id)?;
        if !self.dir.exists() {
            return Ok(false);
        }
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut jobs = self.load_locked()?;
        let before = jobs.len();
        jobs.retain(|j| j.id != id);
        if jobs.len() == before {
            return Ok(false);
        }
        self.save_locked(&jobs)?;
        Ok(true)
    }

    pub fn due_jobs(&self, now: u64) -> Result<Vec<Job>, CronError> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let jobs = self.load_locked()?;
        Ok(jobs
            .into_iter()
            .filter(|j| j.enabled && j.next_run_unix.is_some_and(|t| t <= now))
            .collect())
    }

    pub fn mark_run(
        &self,
        id: &str,
        ok: bool,
        error: Option<String>,
        now: u64,
    ) -> Result<Option<Job>, CronError> {
        // Legacy one-shot behaviour (advance + record together). The cron pipeline
        // uses the two-phase `begin_run` / `record_result` pair instead so a crash
        // mid-run leaves the schedule advanced but the job unmarked successful.
        self.begin_run(id, now)?;
        self.record_result(id, ok, error, now)
    }

    /// Phase 1 of a run (issue #59): advance `next_run_unix` BEFORE executing. A
    /// crash or shutdown mid-run therefore never re-fires the same occurrence and
    /// never loses the schedule advancement. Does not touch run bookkeeping.
    pub fn begin_run(&self, id: &str, now: u64) -> Result<Option<Job>, CronError> {
        validate_job_id(id)?;
        self.ensure_dir()?;
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut jobs = self.load_locked()?;
        let mut updated = None;
        for j in &mut jobs {
            if j.id == id {
                j.next_run_unix = compute_next_run(&j.schedule, now).ok().flatten();
                updated = Some(j.clone());
                break;
            }
        }
        if updated.is_some() {
            self.save_locked(&jobs)?;
        }
        Ok(updated)
    }

    /// Phase 2 of a run (issue #59): record the outcome after execution. The
    /// schedule was already advanced by [`JobStore::begin_run`], so this only
    /// writes bookkeeping and retires `once:` schedules.
    pub fn record_result(
        &self,
        id: &str,
        ok: bool,
        error: Option<String>,
        now: u64,
    ) -> Result<Option<Job>, CronError> {
        validate_job_id(id)?;
        self.ensure_dir()?;
        let _lk = FileLock::acquire(&self.dir.join(LOCK_FILE))?;
        let mut jobs = self.load_locked()?;
        let mut updated = None;
        for j in &mut jobs {
            if j.id == id {
                j.last_run_unix = Some(now);
                j.run_count += 1;
                j.last_error = if ok { None } else { error };
                if j.schedule.starts_with("once:") {
                    j.enabled = false;
                }
                updated = Some(j.clone());
                break;
            }
        }
        if updated.is_some() {
            self.save_locked(&jobs)?;
        }
        Ok(updated)
    }

    pub fn save_job_output(&self, id: &str, output: &str) -> Result<PathBuf, CronError> {
        validate_job_id(id)?;
        let out_dir = self.dir.join(OUTPUTS_DIR).join(id);
        fs::create_dir_all(&out_dir).map_err(|source| CronError::Io {
            path: out_dir.display().to_string(),
            source,
        })?;
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let file = out_dir.join(format!("run-{}-{seq}.txt", now_unix()));
        write_atomic(&file, output.as_bytes())?;
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-cron-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn computes_schedules_correctly() {
        let now = 86_400 * 10 + 3600 * 8; // 08:00 UTC
        assert_eq!(compute_next_run("hourly", now).unwrap(), Some(now + 3600));
        assert_eq!(compute_next_run("every:60", now).unwrap(), Some(now + 60));
        assert!(compute_next_run("every:2", now).is_err());
        assert_eq!(
            compute_next_run("daily:09:30", now).unwrap(),
            Some(now + 90 * 60)
        );
        assert_eq!(
            compute_next_run("daily:07:00", now).unwrap(),
            Some(now + 23 * 3600)
        );
        assert_eq!(compute_next_run("once:9999999999", now).unwrap(), Some(9999999999));
        assert_eq!(compute_next_run("once:100", now).unwrap(), None);
        assert!(compute_next_run("invalid", now).is_err());
    }

    #[test]
    fn crud_due_mark_run_and_output_roundtrip() {
        let dir = temp_dir("crud");
        let store = JobStore::new(&dir);
        let job = store.create("digest", "every:60", "check health").unwrap();
        assert_eq!(store.list(true).unwrap().len(), 1);

        let paused = store.pause(&job.id, Some("maint".to_owned())).unwrap().unwrap();
        assert!(!paused.enabled);
        assert_eq!(store.list(false).unwrap().len(), 0);

        let resumed = store.resume(&job.id).unwrap().unwrap();
        assert!(resumed.enabled);

        let due_at = resumed.next_run_unix.unwrap();
        assert_eq!(store.due_jobs(due_at).unwrap().len(), 1);

        let ran = store.mark_run(&job.id, true, None, due_at).unwrap().unwrap();
        assert_eq!(ran.run_count, 1);
        assert_eq!(ran.next_run_unix, Some(due_at + 60));

        let out_path = store.save_job_output(&job.id, "all green").unwrap();
        assert_eq!(fs::read_to_string(out_path).unwrap(), "all green");

        assert!(store.remove(&job.id).unwrap());
        assert!(store.list(true).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_job_id_traversal() {
        let dir = temp_dir("sec");
        let store = JobStore::new(&dir);
        assert!(validate_job_id("../escape").is_err());
        assert!(validate_job_id("a/b").is_err());
        assert!(validate_job_id("a\\b").is_err());
        assert!(validate_job_id("bad\0id").is_err());
        assert!(store.save_job_output("../escape", "x").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn routing_fields_roundtrip_and_default_cleanly() {
        let dir = temp_dir("routing");
        let store = JobStore::new(&dir);
        let job = store
            .create_with_routing(
                "routed",
                "hourly",
                "summarize",
                Some("qwen-coder".to_owned()),
                Some("http://127.0.0.1:11434/v1".to_owned()),
            )
            .unwrap();
        assert_eq!(job.model.as_deref(), Some("qwen-coder"));
        assert_eq!(job.base_url.as_deref(), Some("http://127.0.0.1:11434/v1"));

        let loaded = store.list(true).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].model.as_deref(), Some("qwen-coder"));
        assert_eq!(loaded[0].base_url.as_deref(), Some("http://127.0.0.1:11434/v1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn silent_output_marker_is_exact() {
        assert!(is_silent_output("[SILENT]"));
        assert!(is_silent_output("  [SILENT]\n"));
        assert!(!is_silent_output("[SILENT] all green"));
        assert!(!is_silent_output("all green [SILENT]"));
        assert!(!is_silent_output("[silent]"));
        assert!(!is_silent_output(""));
    }
    /// Issue #59 acceptance: all existing job files remain backward compatible.
    /// A jobs.json written before the provider/script/skills/timeout fields existed
    /// must deserialize with defaults, and a round-trip must preserve every field.
    #[test]
    fn legacy_jobs_json_migrates_and_round_trips() {
        let dir = temp_dir("migration");
        fs::create_dir_all(&dir).unwrap();
        // Pre-issue-#59 job file: no provider/script/skills/timeout keys at all.
        let legacy = r#"[{
            "id": "job-legacy-1",
            "name": "old digest",
            "schedule": "hourly",
            "prompt": "check health",
            "enabled": true,
            "paused_reason": null,
            "created_unix": 100,
            "next_run_unix": 3700,
            "last_run_unix": null,
            "run_count": 0,
            "last_error": null,
            "model": null,
            "base_url": null
        }]"#;
        fs::write(dir.join(JOBS_FILE), legacy).unwrap();

        let store = JobStore::new(&dir);
        let jobs = store.list(true).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].provider, None);
        assert_eq!(jobs[0].script, None);
        assert!(jobs[0].skills.is_empty());
        assert_eq!(jobs[0].timeout_seconds, None);

        // Unknown future fields are tolerated too (forward compatibility).
        let mut v: serde_json::Value = serde_json::from_str(legacy).unwrap();
        v[0]["future_field"] = serde_json::json!(42);
        fs::write(dir.join(JOBS_FILE), serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(store.list(true).unwrap().len(), 1);

        // Round-trip with every new field set: values survive a save/load cycle.
        let job = store
            .create_with_options(
                "full",
                "every:60",
                "do work",
                Some("m1".to_owned()),
                Some("http://h:1/v1".to_owned()),
                Some("pod-a".to_owned()),
                Some("collect.sh".to_owned()),
                vec!["healthcheck".to_owned(), " digest ".to_owned()],
                Some(45),
            )
            .unwrap();
        assert_eq!(job.skills, vec!["healthcheck".to_owned(), "digest".to_owned()]);
        let reloaded = store
            .list(true)
            .unwrap()
            .into_iter()
            .find(|j| j.id == job.id)
            .unwrap();
        assert_eq!(reloaded.provider.as_deref(), Some("pod-a"));
        assert_eq!(reloaded.script.as_deref(), Some("collect.sh"));
        assert_eq!(reloaded.skills, job.skills);
        assert_eq!(reloaded.timeout_seconds, Some(45));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two-phase bookkeeping: `begin_run` advances the schedule before execution, so
    /// a crash between phases leaves the schedule moved on and the run unrecorded
    /// (never marked successful).
    #[test]
    fn begin_run_advances_before_record_and_crash_is_not_success() {
        let dir = temp_dir("twophase");
        let store = JobStore::new(&dir);
        let job = store.create("health", "every:60", "ping").unwrap();
        let due = job.next_run_unix.unwrap();

        // Simulated crash: advance only, never record.
        store.begin_run(&job.id, due).unwrap();
        let mid = store.list(true).unwrap().remove(0);
        assert_eq!(mid.next_run_unix, Some(due + 60));
        assert_eq!(mid.run_count, 0);
        assert_eq!(mid.last_run_unix, None);

        // The advanced schedule means the same occurrence does not re-fire.
        assert!(store.due_jobs(due + 30).unwrap().is_empty());

        // Completing the run records the outcome without advancing again.
        let done = store.record_result(&job.id, false, Some("interrupted".to_owned()), due).unwrap().unwrap();
        assert_eq!(done.run_count, 1);
        assert_eq!(done.last_error.as_deref(), Some("interrupted"));
        assert_eq!(done.next_run_unix, Some(due + 60));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Issue #59 acceptance: only one scheduler tick can claim due jobs at a time
    /// across processes (non-blocking lock: a busy tick skips, it does not queue).
    #[test]
    fn tick_lock_is_non_blocking_and_mutually_exclusive() {
        let dir = temp_dir("ticklock");
        fs::create_dir_all(&dir).unwrap();
        let held = TickLock::try_acquire(&dir).unwrap().expect("first acquire");
        // Same process: second attempt must skip, not block.
        assert!(TickLock::try_acquire(&dir).unwrap().is_none());
        drop(held);
        assert!(TickLock::try_acquire(&dir).unwrap().is_some());

        // A second independent descriptor holding the lock behaves exactly like another
        // scheduler process holding it (flock is per open file description): the tick
        // skips instead of queueing.
        let lock_path = dir.join(TICK_LOCK_FILE);
        let f2 = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false) // same as TickLock::try_acquire: a lock file keeps its (empty) content
            .open(&lock_path)
            .unwrap();
        f2.lock_exclusive().unwrap();
        assert!(TickLock::try_acquire(&dir).unwrap().is_none());
        drop(f2);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Interactive-turn arbitration: while the gate is claimed, cron may not run;
    /// once released, it may.
    #[test]
    fn turn_gate_parks_cron_while_interactive_turn_holds_it() {
        let gate = TurnGate::new();
        assert!(gate.cron_may_run());
        gate.interactive_begin();
        assert!(gate.is_busy());
        assert!(!gate.cron_may_run());
        gate.release();
        assert!(!gate.is_busy());
        assert!(gate.cron_may_run());
    }

    #[test]
    fn parses_5_field_utc_cron_expressions() {
        // 2027-01-02T00:00:00Z (Saturday = dow 6)
        let now = 1_798_848_000u64;
        assert_eq!(compute_next_run("*/5 * * * *", now).unwrap(), Some(now + 300));
        // Next Monday 09:30 UTC (2027-01-04T09:30:00Z = now + 2*86400 + 9*3600 + 1800)
        assert_eq!(
            compute_next_run("30 9 * * 1-5", now).unwrap(),
            Some(now + 2 * 86_400 + 9 * 3_600 + 1_800)
        );
        // 0 0 1 * * -> 2027-02-01T00:00:00Z (30 days after Jan 2)
        assert_eq!(
            compute_next_run("0 0 1 * *", now).unwrap(),
            Some(now + 30 * 86_400)
        );
        assert!(compute_next_run("60 * * * *", now).is_err());
        assert!(compute_next_run("*/0 * * * *", now).is_err());
    }
}
