//! Safe pre-run script execution for cron jobs (issue #59).
//!
//! Port of the upstream `scheduler.py::_run_job_script` contract:
//! - scripts are confined to a configured scripts directory: traversal, absolute
//!   paths, `~` escapes, symlink escapes and non-regular files are rejected;
//! - execution is argv-exact (`std::process::Command`, never shell-concatenated);
//! - wall-clock time and captured output are bounded (1 MiB per stream; excess is
//!   read and dropped so the child never deadlocks on a full pipe);
//! - on timeout or cancellation the whole process group is killed
//!   (`process_group(0)` + `kill(-pid, SIGKILL)` on Unix; direct-child kill on
//!   Windows, where std offers no group semantics here);
//! - stdout and stderr stay distinct.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::CronError;

/// Per-stream capture cap, mirroring upstream's 1 MiB bound.
pub const MAX_SCRIPT_OUTPUT_BYTES: usize = 1 << 20;

/// Resolve a job-declared script name against the configured scripts directory.
///
/// Rejects empty names, absolute paths, `..` traversal, `~`-prefixed names that do
/// not land inside the directory, symlink escapes, and anything that is not a
/// regular file. Returns the fully-resolved canonical path.
pub fn resolve_script_path(scripts_dir: &Path, script: &str) -> Result<PathBuf, CronError> {
    let raw = script.trim();
    if raw.is_empty() {
        return Err(CronError::InvalidInput("script name must not be empty".to_owned()));
    }
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        return Err(CronError::InvalidInput(format!(
            "script '{raw}' must be relative to the scripts directory"
        )));
    }
    if raw.starts_with('~') {
        // Upstream expands `~` but still requires containment; only allow it when the
        // expanded path truly lands inside the scripts dir.
        let home = std::env::var_os("HOME").unwrap_or_default();
        if home.is_empty() {
            return Err(CronError::InvalidInput(
                "script '~' expansion unavailable (HOME unset)".to_owned(),
            ));
        }
        let expanded =
            PathBuf::from(&home).join(raw.trim_start_matches('~').trim_start_matches('/'));
        return confine(scripts_dir, &expanded, raw);
    }
    // Cheap structural rejection before touching the filesystem.
    for comp in candidate.components() {
        if matches!(comp, Component::ParentDir | Component::Prefix(_) | Component::RootDir) {
            return Err(CronError::InvalidInput(format!(
                "script '{raw}' escapes the scripts directory"
            )));
        }
    }
    confine(scripts_dir, &scripts_dir.join(candidate), raw)
}

fn confine(scripts_dir: &Path, joined: &Path, raw: &str) -> Result<PathBuf, CronError> {
    let dir_canon = fs::canonicalize(scripts_dir).map_err(|source| CronError::Io {
        path: scripts_dir.display().to_string(),
        source,
    })?;
    // Canonicalize the deepest existing ancestor so a symlinked component anywhere
    // in the chain is caught by the containment check below.
    let mut probe = joined.to_path_buf();
    loop {
        match fs::canonicalize(&probe) {
            Ok(canon) => {
                if !canon.starts_with(&dir_canon) {
                    return Err(CronError::InvalidInput(format!(
                        "script '{raw}' resolves outside the scripts directory"
                    )));
                }
                break;
            }
            Err(_) => {
                if !probe.pop() {
                    return Err(CronError::InvalidInput(format!(
                        "script '{raw}' not found in the scripts directory"
                    )));
                }
            }
        }
    }
    let canon = fs::canonicalize(joined).map_err(|_| {
        CronError::InvalidInput(format!("script '{raw}' not found in the scripts directory"))
    })?;
    if !canon.starts_with(&dir_canon) {
        return Err(CronError::InvalidInput(format!(
            "script '{raw}' resolves outside the scripts directory"
        )));
    }
    let meta = fs::metadata(&canon).map_err(|source| CronError::Io {
        path: canon.display().to_string(),
        source,
    })?;
    if !meta.is_file() {
        return Err(CronError::InvalidInput(format!(
            "script '{raw}' is not a regular file"
        )));
    }
    Ok(canon)
}

/// Outcome of one pre-run script invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptOutcome {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// Bytes dropped past the per-stream cap (captured output stays bounded).
    pub dropped_bytes: usize,
    pub exit_code: Option<i32>,
}

impl ScriptOutcome {
    /// Combined text handed to the prompt composer (stdout first, then stderr).
    pub fn combined_for_prompt(&self) -> String {
        let mut out = String::new();
        if !self.stdout.trim().is_empty() {
            out.push_str(&self.stdout);
        }
        if !self.stderr.trim().is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&self.stderr);
        }
        out
    }
}

/// Kill the child's whole process tree. Unix children are spawned with
/// `process_group(0)` (the child is the group leader), so `kill(-pid, SIGKILL)`
/// reaches every member; other platforms fall back to killing the direct child.
#[cfg(unix)]
fn kill_tree(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.wait();
}

#[cfg(not(unix))]
fn kill_tree(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Read a stream into `buf` up to the cap; beyond the cap keep draining and count
/// drops in `dropped` so the child never blocks on a full pipe.
fn drain_capped(mut reader: impl Read, buf: &Mutex<Vec<u8>>, dropped: &AtomicUsize) {
    let mut chunk = [0u8; 8192];
    let mut held = buf.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = MAX_SCRIPT_OUTPUT_BYTES.saturating_sub(held.len());
                if room == 0 {
                    dropped.fetch_add(n, Ordering::Relaxed);
                    continue;
                }
                let take = n.min(room);
                held.extend_from_slice(&chunk[..take]);
                if take < n {
                    dropped.fetch_add(n - take, Ordering::Relaxed);
                }
            }
            Err(_) => break,
        }
    }
}

/// Run `argv` argv-exact (no shell), bounding wall time and captured output.
/// `timeout_secs == 0` means no limit. On timeout the process group is SIGKILLed
/// and `timed_out` is set; `success` means exit status 0 within the deadline.
pub fn run_job_script(argv: &[String], timeout_secs: u64) -> Result<ScriptOutcome, CronError> {
    if argv.is_empty() {
        return Err(CronError::InvalidInput("script argv must not be empty".to_owned()));
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Group leader = child, so kill_tree can address the whole tree.
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200; // wincon.h
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    let mut child = cmd.spawn().map_err(|source| CronError::Io {
        path: argv[0].clone(),
        source,
    })?;

    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let dropped = Arc::new(AtomicUsize::new(0));

    let t_out = thread::spawn({
        let reader = child.stdout.take().expect("piped stdout");
        let buf = Arc::clone(&stdout_buf);
        let dropped = Arc::clone(&dropped);
        move || drain_capped(reader, &buf, &dropped)
    });
    let t_err = thread::spawn({
        let reader = child.stderr.take().expect("piped stderr");
        let buf = Arc::clone(&stderr_buf);
        let dropped = Arc::clone(&dropped);
        move || drain_capped(reader, &buf, &dropped)
    });

    let deadline = if timeout_secs > 0 {
        Some(Instant::now() + Duration::from_secs(timeout_secs))
    } else {
        None
    };
    let mut timed_out = false;
    let mut status_code: Option<i32> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                status_code = status.code();
                break;
            }
            Ok(None) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    timed_out = true;
                    kill_tree(&mut child);
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                kill_tree(&mut child);
                break;
            }
        }
    }

    // The child is dead and its pipes closed, so the readers finish promptly; give
    // them a bounded grace period anyway.
    let grace = Duration::from_secs(5);
    let started = Instant::now();
    while (!t_out.is_finished() || !t_err.is_finished()) && started.elapsed() < grace {
        thread::sleep(Duration::from_millis(10));
    }
    drop(t_out);
    drop(t_err);

    let stdout = stdout_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let stderr = stderr_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();

    Ok(ScriptOutcome {
        success: !timed_out && status_code == Some(0),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        timed_out,
        dropped_bytes: dropped.load(Ordering::Relaxed),
        exit_code: status_code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-cron-script-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn confinement_rejects_escapes_and_non_regular_files() {
        let dir = temp_dir("confine");
        let scripts = dir.join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(scripts.join("ok.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::write(dir.join("secret.sh"), "echo nope").unwrap();

        assert!(resolve_script_path(&scripts, "ok.sh").is_ok());
        assert!(resolve_script_path(&scripts, "../secret.sh").is_err());
        assert!(resolve_script_path(&scripts, "/etc/passwd").is_err());
        assert!(resolve_script_path(&scripts, "").is_err());
        assert!(resolve_script_path(&scripts, "missing.sh").is_err());
        fs::create_dir(scripts.join("adir")).unwrap();
        assert!(resolve_script_path(&scripts, "adir").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret.sh"), scripts.join("link.sh")).unwrap();
            assert!(resolve_script_path(&scripts, "link.sh").is_err());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn runs_argv_exact_without_shell_interpretation() {
        let dir = temp_dir("argv");
        let scripts = dir.join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        let script = scripts.join("probe.sh");
        // Echo each argument on its own line; shell metacharacters must stay literal.
        fs::write(&script, "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done\n").unwrap();
        let outcome = run_job_script(
            &[
                "/bin/sh".to_owned(),
                script.display().to_string(),
                "hello; rm -rf /".to_owned(),
                "$(whoami)".to_owned(),
            ],
            30,
        )
        .unwrap();
        assert!(outcome.success);
        assert!(outcome.stdout.contains("hello; rm -rf /"));
        assert!(outcome.stdout.contains("$(whoami)"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_process_group_and_reports_distinctly() {
        let outcome = run_job_script(
            &["/bin/sh".to_owned(), "-c".to_owned(), "sleep 30 & wait".to_owned()],
            1,
        )
        .unwrap();
        assert!(outcome.timed_out);
        assert!(!outcome.success);
        assert_eq!(outcome.exit_code, None);
    }

    #[cfg(unix)] // spawns via /bin/sh; on Windows the confinement tests still cover resolve_script_path
    #[test]
    fn keeps_stdout_and_stderr_distinct() {
        let outcome = run_job_script(
            &[
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "echo out; echo err 1>&2".to_owned(),
            ],
            30,
        )
        .unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.stdout.trim(), "out");
        assert_eq!(outcome.stderr.trim(), "err");
    }

    #[cfg(unix)] // shell pipeline (`yes | head`) is POSIX-only
    #[test]
    fn bounds_output_per_stream() {
        // ~3 MiB of stdout: capped at MAX_SCRIPT_OUTPUT_BYTES with drops counted.
        let outcome = run_job_script(
            &[
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "yes abcdefghijklmnopqrstuvwxyz0123456789 | head -c 3000000".to_owned(),
            ],
            60,
        )
        .unwrap();
        assert!(outcome.success);
        assert!(outcome.stdout.len() <= MAX_SCRIPT_OUTPUT_BYTES);
        assert!(outcome.dropped_bytes > 0);
    }

    #[cfg(unix)] // exit codes via /bin/sh -c
    #[test]
    fn non_zero_exit_is_reported_as_failure() {
        let outcome = run_job_script(
            &["/bin/sh".to_owned(), "-c".to_owned(), "exit 3".to_owned()],
            30,
        )
        .unwrap();
        assert!(!outcome.success);
        assert_eq!(outcome.exit_code, Some(3));
        assert!(!outcome.timed_out);
    }
}