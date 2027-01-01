//! Cross-platform file-locked cron job store and schedule parser (`ariadne-cron`).
//!
//! Uses `fs2::FileExt::lock_exclusive` on `<dir>/LOCK` and atomic PID-unique
//! temp+`sync_all`+`rename` writes for `<dir>/jobs.json` and outputs.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

const LOCK_FILE: &str = "LOCK";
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
    Err(CronError::InvalidSchedule(
        s.to_owned(),
        "use hourly, every:<secs>, daily:HH:MM, or once:<unix>".to_owned(),
    ))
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
                j.next_run_unix = compute_next_run(&j.schedule, now).ok().flatten();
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
}
