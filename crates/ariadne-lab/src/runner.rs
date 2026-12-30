//! Scoped candidate execution: the command runs with an explicit environment allowlist, a
//! wall-clock cap, and captured output. Nothing inherits the lab's full environment.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Environment variables a candidate may see from the parent process. Everything else is
/// cleared; `Candidate.env` overlays are applied on top of this allowlist deliberately.
pub const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "USERNAME",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "PATHEXT",
    "TEMP",
    "TMP",
    "TMPDIR",
];

#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// Exit code; `None` when killed by a signal or never spawned.
    pub status: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    /// Spawn failure (missing program, bad cwd) — the candidate never ran.
    pub spawn_error: Option<String>,
}

impl RunOutcome {
    pub fn succeeded(&self) -> bool {
        self.spawn_error.is_none() && !self.timed_out && self.status == Some(0)
    }

    /// One-line human summary of why a candidate did not succeed.
    pub fn describe(&self) -> String {
        if let Some(e) = &self.spawn_error {
            return format!("spawn failed: {e}");
        }
        if self.timed_out {
            return "timed out".to_string();
        }
        match self.status {
            Some(code) => format!("exit {code}"),
            None => "terminated by signal".to_string(),
        }
    }
}

/// Run `program args…` in `cwd` with the allowlisted environment plus `env_overlay`, capped at
/// `timeout`. Reader threads drain both pipes; on expiry the child is killed and reaped.
pub fn run_scoped(
    program: &str,
    args: &[String],
    cwd: &Path,
    env_overlay: &BTreeMap<String, String>,
    timeout: Duration,
) -> RunOutcome {
    let started = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for name in ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    for (key, value) in env_overlay {
        cmd.env(key, value);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(source) => {
            return RunOutcome {
                status: None,
                timed_out: false,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                spawn_error: Some(source.to_string()),
            };
        }
    };

    let mut stdout_pipe = child.stdout.take().expect("stdout piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    let out_acc = Arc::new(Mutex::new(Vec::new()));
    let err_acc = Arc::new(Mutex::new(Vec::new()));
    let t_out = {
        let acc = Arc::clone(&out_acc);
        thread::spawn(move || {
            let _ = stdout_pipe.read_to_end(&mut acc.lock().unwrap());
        })
    };
    let t_err = {
        let acc = Arc::clone(&err_acc);
        thread::spawn(move || {
            let _ = stderr_pipe.read_to_end(&mut acc.lock().unwrap());
        })
    };

    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    timed_out = true;
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            // try_wait failed; fall through to the final wait, which surfaces the state.
            Err(_) => break,
        }
    }
    let status = child.wait().ok().and_then(|s| s.code());
    t_out.join().ok();
    t_err.join().ok();

    RunOutcome {
        status,
        timed_out,
        stdout: String::from_utf8_lossy(&out_acc.lock().unwrap()).into_owned(),
        stderr: String::from_utf8_lossy(&err_acc.lock().unwrap()).into_owned(),
        duration_ms: started.elapsed().as_millis() as u64,
        spawn_error: None,
    }
}
