//! Cross-platform shell execution: secret env filtering, timeouts, output caps,
//! and a minimal destructive-command guard (a guard, not a sandbox).

use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::ToolEntry;
use crate::hygiene::{strip_ansi, terminal_failure_hint};

pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TIMEOUT_MS: u64 = 600_000;
pub const OUTPUT_CAP_BYTES: usize = 64 * 1024;

/// Matches the expanded secret filter list from `ITERFORM/Ariadne@23b7bf6`.
pub fn is_secret_env_name(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    matches!(
        u.as_str(),
        "DD_API_KEY"
            | "API_KEY"
            | "TOKEN"
            | "AWS_ACCESS_KEY_ID"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "GITHUB_PAT"
            | "GIT_ASKPASS"
            | "SSH_AUTH_SOCK"
            | "DATABASE_URL"
            | "PGPASS"
            | "PGPASSWORD"
            | "KUBECONFIG"
            | "DOCKER_AUTH_CONFIG"
            | "GOOGLE_APPLICATION_CREDENTIALS"
    ) || u.ends_with("_API_KEY")
        || u.ends_with("_TOKEN")
        || u.ends_with("_PRIVATE_KEY")
        || u.ends_with("_PAT")
        || u.contains("SECRET")
        || u.contains("PASSWORD")
        || u.contains("PASSWD")
        || u.contains("CREDENTIAL")
}

/// Refuse a small set of obviously destructive commands. Returns the reason.
pub fn shell_danger(cmd: &str) -> Option<&'static str> {
    let lower = cmd.to_ascii_lowercase();
    let squashed = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    let tokens: Vec<&str> = squashed
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'))
        .filter(|t| !t.is_empty())
        .collect();

    for pat in ["rm -rf /", "rm -fr /", "rm -r -f /", "rm -f -r /"] {
        let mut from = 0;
        while let Some(pos) = squashed[from..].find(pat) {
            let end = from + pos + pat.len();
            match squashed[end..].chars().next() {
                None | Some(' ') | Some('*') | Some(';') | Some('&') | Some('|') => {
                    return Some("recursive delete of the filesystem root");
                }
                _ => from = end,
            }
        }
    }
    if squashed.contains("--no-preserve-root") {
        return Some("rm --no-preserve-root");
    }
    if tokens.iter().any(|t| t.starts_with("mkfs")) {
        return Some("filesystem format (mkfs)");
    }
    if tokens.contains(&"dd") && squashed.contains("of=/dev/") {
        return Some("raw write to a block device (dd of=/dev/...)");
    }
    if [">/dev/sd", "> /dev/sd", ">/dev/nvme", "> /dev/nvme"]
        .iter()
        .any(|p| squashed.contains(p))
    {
        return Some("redirect onto a block device");
    }
    if squashed.contains(":(){") {
        return Some("fork bomb");
    }
    if tokens
        .iter()
        .any(|t| matches!(*t, "shutdown" | "reboot" | "poweroff" | "halt" | "diskpart"))
    {
        return Some("power state / disk partitioning command");
    }
    if tokens.contains(&"format") && tokens.iter().any(|t| t.len() == 2 && t.ends_with(':')) {
        return Some("drive format");
    }
    if tokens.iter().any(|t| matches!(*t, "del" | "rd" | "rmdir"))
        && tokens.contains(&"/s")
        && tokens.iter().any(|t| matches!(*t, "c:\\" | "c:/" | "c:"))
    {
        return Some("recursive delete of the system drive");
    }
    None
}

struct TempScript(Option<std::path::PathBuf>);

impl Drop for TempScript {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn build_command(cmd: &str) -> (Command, TempScript) {
    use std::os::windows::process::CommandExt;
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let mut c = Command::new("cmd");
    // Ensure Python & child tools emit UTF-8 and cmd.exe uses code page 65001.
    // Isolate from Ariadne's live console so `chcp`/child tools cannot mutate it.
    c.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
    c.creation_flags(CREATE_NO_WINDOW);

    let path = std::env::temp_dir().join(format!(
        "ariadne-sh-{}-{}.cmd",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let normalized = cmd.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
    let script = format!("@echo off\r\nchcp 65001>nul\r\n{normalized}\r\n");
    if std::fs::write(&path, script.as_bytes()).is_ok() {
        c.arg("/D").arg("/C").arg(&path);
        (c, TempScript(Some(path)))
    } else {
        // Fallback if temp dir is unwritable: `/S /C "..."` strips outer quotes verbatim.
        c.arg("/D")
            .arg("/S")
            .arg("/C")
            .raw_arg(format!("\"chcp 65001>nul & {cmd}\""));
        (c, TempScript(None))
    }
}

#[cfg(not(windows))]
fn resolve_unix_shell() -> std::ffi::OsString {
    if let Ok(prefix) = std::env::var("PREFIX") {
        let termux_sh = std::path::PathBuf::from(prefix).join("bin/sh");
        if termux_sh.exists() {
            return termux_sh.into_os_string();
        }
    }
    for candidate in ["/bin/sh", "/system/bin/sh"] {
        let p = std::path::Path::new(candidate);
        if p.exists() {
            return p.as_os_str().to_owned();
        }
    }
    std::ffi::OsString::from("sh")
}

#[cfg(not(windows))]
fn build_command(cmd: &str) -> (Command, TempScript) {
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(resolve_unix_shell());
    c.arg("-c").arg(cmd);
    // Put the shell in its own process group so timeouts can kill the whole tree.
    c.process_group(0);
    (c, TempScript(None))
}

fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

type Captured = Arc<Mutex<(Vec<u8>, bool)>>;

fn drain_into<R: Read + Send + 'static>(mut r: R, sink: Captured) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut guard = sink.lock().unwrap_or_else(|p| p.into_inner());
                    let room = OUTPUT_CAP_BYTES.saturating_sub(guard.0.len());
                    if n > room {
                        guard.1 = true;
                    }
                    guard.0.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
    })
}

fn snapshot(c: &Captured) -> (String, bool) {
    let guard = c.lock().unwrap_or_else(|p| p.into_inner());
    (String::from_utf8_lossy(&guard.0).into_owned(), guard.1)
}

/// Run `cmd` through `cmd.exe` (Windows) or `sh` (Linux) with secrets stripped
/// from the environment, bounded output, and a wall-clock timeout.
pub fn run_shell(cmd: &str, timeout: Duration) -> Result<Value, String> {
    run_shell_interruptible(cmd, timeout, None)
}

/// Same as [`run_shell`], killing the process tree promptly if `interrupt` is set.
pub fn run_shell_interruptible(
    cmd: &str,
    timeout: Duration,
    interrupt: Option<&AtomicBool>,
) -> Result<Value, String> {
    run_shell_isolated(cmd, timeout, interrupt, None)
}

/// Issue #39: sandbox-aware launch hook for ordinary shell execution. Defined here
/// (ariadne-tools owns the terminal path) and implemented by `ariadne_exec`, so the
/// kernel isolation can be injected without a dependency cycle. A launcher decorates
/// the child `Command` *before* spawn; every existing guarantee — timeout,
/// cancellation, process-tree kill, output caps, secret-env filtering — still applies
/// because spawning happens here either way.
pub trait SandboxLauncher: Send + Sync {
    /// Prepare `cmd` for a sandboxed spawn. `Err(reason)` refuses the spawn; callers
    /// must surface the refusal and never fall back to an unsandboxed child.
    fn prepare(&self, cmd: &mut Command) -> Result<Box<dyn EnforcementCollector>, String>;
}

/// Collects what the sandbox actually enforced for one spawned child — kernel
/// reality, not intent. Non-blocking: `None` until the child has exec'd (or when no
/// report is available), so background jobs can poll honestly.
pub trait EnforcementCollector: Send + Sync {
    fn summary(&self) -> Option<String>;
}

/// [`run_shell_interruptible`] plus an optional [`SandboxLauncher`] applied to the
/// child command before spawn (issue #39). When a launcher is set and preparation
/// fails, the call is refused fail-closed; on success the returned object carries a
/// `"sandbox"` key with the enforcement summary.
pub fn run_shell_isolated(
    cmd: &str,
    timeout: Duration,
    interrupt: Option<&AtomicBool>,
    launcher: Option<&dyn SandboxLauncher>,
) -> Result<Value, String> {
    if cmd.trim().is_empty() {
        return Err("command is required".to_owned());
    }
    if let Some(why) = shell_danger(cmd) {
        return Err(format!("refused: {why}"));
    }

    let (mut proc, _script_guard) = build_command(cmd);
    proc.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, _) in std::env::vars_os() {
        if let Some(name) = k.to_str()
            && is_secret_env_name(name)
        {
            proc.env_remove(&k);
        }
    }

    // Issue #39: the launcher decorates the command before spawn; the caps,
    // timeout, tree-kill and secret-filtering machinery below are untouched.
    let collector = match launcher {
        Some(l) => Some(l.prepare(&mut proc).map_err(|e| format!("refused: {e}"))?),
        None => None,
    };
    let started = Instant::now();
    let mut child = proc
        .spawn()
        .map_err(|e| format!("failed to spawn shell command: {e}"))?;
    let out_buf: Captured = Arc::new(Mutex::new((Vec::new(), false)));
    let err_buf: Captured = Arc::new(Mutex::new((Vec::new(), false)));
    let readers: Vec<thread::JoinHandle<()>> = [
        child.stdout.take().map(|s| drain_into(s, Arc::clone(&out_buf))),
        child.stderr.take().map(|s| drain_into(s, Arc::clone(&err_buf))),
    ]
    .into_iter()
    .flatten()
    .collect();

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if interrupt.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    kill_process_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("interrupted".to_owned());
                }
                if started.elapsed() >= timeout {
                    timed_out = true;
                    kill_process_tree(child.id());
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("failed waiting for command: {e}")),
        }
    };

    // Grandchildren may keep the pipes open after a kill; never block on them forever.
    let drain_deadline = Instant::now() + Duration::from_millis(500);
    for h in readers {
        while !h.is_finished() && Instant::now() < drain_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if h.is_finished() {
            let _ = h.join();
        }
    }

    let (raw_stdout, stdout_truncated) = snapshot(&out_buf);
    let (raw_stderr, stderr_truncated) = snapshot(&err_buf);
    let stdout = strip_ansi(&raw_stdout);
    let stderr = strip_ansi(&raw_stderr);
    let exit_code = status.and_then(|s| s.code()).unwrap_or(-1);
    let mut obj = json!({
        "exit_code": exit_code,
        "timed_out": timed_out,
        "duration_ms": started.elapsed().as_millis() as u64,
        "stdout": stdout,
        "stderr": stderr,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
    });
    if let Some(hint) = terminal_failure_hint(cmd, exit_code, &stderr)
        && let Some(m) = obj.as_object_mut()
    {
        m.insert("hint".to_owned(), json!(hint));
    }
    if let Some(c) = collector.as_ref()
        && let Some(m) = obj.as_object_mut()
    {
        m.insert(
            "sandbox".to_owned(),
            json!(c.summary().unwrap_or_else(|| "enforcement report unavailable".to_owned())),
        );
    }
    Ok(obj)
}

struct BackgroundJob {
    cmd: String,
    child: Child,
    _script_guard: TempScript,
    out_buf: Captured,
    err_buf: Captured,
    started: Instant,
    exit_code: Option<i32>,
    collector: Option<Box<dyn EnforcementCollector>>,
    /// Drain threads for stdout/stderr. The child can be reaped *before* these
    /// finish copying — completion must join them (bounded) before snapshotting,
    /// or consumers observe `running:false` with missing/partial output.
    readers: Vec<thread::JoinHandle<()>>,
    drained: bool,
}

/// Manages background shell processes started via `run_terminal` (`background: true`).
#[derive(Clone, Default)]
pub struct JobManager {
    jobs: Arc<Mutex<BTreeMap<String, BackgroundJob>>>,
    next_id: Arc<AtomicU64>,
    launcher: Option<Arc<dyn SandboxLauncher>>,
}

impl JobManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issue #39: background jobs run under the same sandbox policy as foreground
    /// commands; one shared launcher keeps both paths honest.
    pub fn with_launcher(mut self, launcher: Option<Arc<dyn SandboxLauncher>>) -> Self {
        self.launcher = launcher;
        self
    }

    pub fn start(&self, cmd: &str) -> Result<Value, String> {
        if cmd.trim().is_empty() {
            return Err("command is required".to_owned());
        }
        if let Some(why) = shell_danger(cmd) {
            return Err(format!("refused: {why}"));
        }
        let (mut proc, script_guard) = build_command(cmd);
        proc.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, _) in std::env::vars_os() {
            if let Some(name) = k.to_str()
                && is_secret_env_name(name)
            {
                proc.env_remove(&k);
            }
        }
        // Issue #39: same launcher, same fail-closed refusal — a background job can
        // never silently fall back to an unsandboxed spawn.
        let collector = match &self.launcher {
            Some(l) => Some(l.prepare(&mut proc).map_err(|e| format!("refused: {e}"))?),
            None => None,
        };
        let mut child = proc
            .spawn()
            .map_err(|e| format!("failed to spawn background command: {e}"))?;
        let pid = child.id();
        let out_buf: Captured = Arc::new(Mutex::new((Vec::new(), false)));
        let err_buf: Captured = Arc::new(Mutex::new((Vec::new(), false)));
        let mut readers: Vec<thread::JoinHandle<()>> = Vec::new();
        if let Some(s) = child.stdout.take() {
            readers.push(drain_into(s, Arc::clone(&out_buf)));
        }
        if let Some(s) = child.stderr.take() {
            readers.push(drain_into(s, Arc::clone(&err_buf)));
        }
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("job-{seq}");
        let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        g.insert(
            id.clone(),
            BackgroundJob {
                cmd: cmd.to_owned(),
                child,
                _script_guard: script_guard,
                out_buf,
                err_buf,
                started: Instant::now(),
                exit_code: None,
                collector,
                readers,
                drained: false,
            },
        );
        Ok(json!({ "job_id": id, "pid": pid, "status": "running" }))
    }

    pub fn list(&self) -> Value {
        let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let mut items = Vec::with_capacity(g.len());
        for (id, job) in g.iter_mut() {
            if job.exit_code.is_none()
                && let Ok(Some(st)) = job.child.try_wait()
            {
                job.exit_code = Some(st.code().unwrap_or(-1));
            }
            items.push(json!({
                "job_id": id,
                "cmd": job.cmd,
                "running": job.exit_code.is_none(),
                "exit_code": job.exit_code,
                "elapsed_ms": job.started.elapsed().as_millis() as u64,
            }));
        }
        json!({ "jobs": items })
    }

    pub fn output(&self, job_id: &str) -> Result<Value, String> {
        let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let job = g
            .get_mut(job_id)
            .ok_or_else(|| format!("unknown job '{job_id}'"))?;
        if job.exit_code.is_none()
            && let Ok(Some(st)) = job.child.try_wait()
        {
            job.exit_code = Some(st.code().unwrap_or(-1));
        }
        // Reaped != fully captured: join the drain threads (bounded, same pattern as
        // the foreground path) before snapshotting, so a finished job never reports
        // `running:false` with output still in flight. Grandchildren holding the pipes
        // past the deadline degrade to a partial snapshot exactly like foreground.
        if job.exit_code.is_some() && !job.drained {
            job.drained = true;
            let drain_deadline = Instant::now() + Duration::from_millis(500);
            for h in std::mem::take(&mut job.readers) {
                while !h.is_finished() && Instant::now() < drain_deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if h.is_finished() {
                    let _ = h.join();
                }
            }
        }
        let (raw_out, out_trunc) = snapshot(&job.out_buf);
        let (raw_err, err_trunc) = snapshot(&job.err_buf);
        let mut obj = json!({
            "job_id": job_id,
            "running": job.exit_code.is_none(),
            "exit_code": job.exit_code,
            "elapsed_ms": job.started.elapsed().as_millis() as u64,
            "stdout": strip_ansi(&raw_out),
            "stderr": strip_ansi(&raw_err),
            "stdout_truncated": out_trunc,
            "stderr_truncated": err_trunc,
        });
        if let Some(c) = job.collector.as_ref()
            && let Some(m) = obj.as_object_mut()
        {
            m.insert("sandbox".to_owned(), json!(c.summary()));
        }
        Ok(obj)
    }

    pub fn stop(&self, job_id: &str) -> Result<Value, String> {
        let mut g = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let job = g
            .get_mut(job_id)
            .ok_or_else(|| format!("unknown job '{job_id}'"))?;
        if job.exit_code.is_none() {
            kill_process_tree(job.child.id());
            let _ = job.child.kill();
            let code = job.child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            job.exit_code = Some(code);
        }
        Ok(json!({
            "job_id": job_id,
            "stopped": true,
            "exit_code": job.exit_code,
        }))
    }
}

pub fn shell_tool_entries() -> Vec<ToolEntry> {
    shell_tool_entries_full(None, None)
}

pub fn shell_tool_entries_with_interrupt(interrupt: Arc<AtomicBool>) -> Vec<ToolEntry> {
    shell_tool_entries_full(Some(interrupt), None)
}

/// Issue #39: `run_terminal` (foreground and background) entries whose spawns go
/// through `launcher` when set. `None` keeps the documented Full-profile behavior:
/// commands run exactly as before, with no kernel isolation by configuration.
pub fn shell_tool_entries_sandboxed(
    interrupt: Option<Arc<AtomicBool>>,
    launcher: Option<Arc<dyn SandboxLauncher>>,
) -> Vec<ToolEntry> {
    shell_tool_entries_full(interrupt, launcher)
}

fn shell_tool_entries_full(
    interrupt: Option<Arc<AtomicBool>>,
    launcher: Option<Arc<dyn SandboxLauncher>>,
) -> Vec<ToolEntry> {
    let shell_name = if cfg!(windows) { "cmd.exe" } else { "sh" };
    let jobs = JobManager::new().with_launcher(launcher.clone());
    let jobs_start = jobs.clone();
    let launcher_fg = launcher;
    vec![
        ToolEntry {
            name: "run_terminal".to_owned(),
            toolset: "shell".to_owned(),
            description: {
                let mut d = format!(
                "Run a command through {shell_name} and return exit code, stdout, and stderr (ANSI-stripped, secrets stripped, capped at {} KiB). Set background=true to run asynchronously and manage with the 'job' tool.",
                OUTPUT_CAP_BYTES / 1024
                );
                if launcher_fg.is_some() {
                    d.push_str(
                        " Commands run under the configured OS sandbox; each result reports what was actually enforced.",
                    );
                }
                d
            },
            parameters: json!({
                "type": "object",
                "properties": {
                    "cmd": {"type": "string", "description": "The command line to run"},
                    "timeout_ms": {"type": "integer", "minimum": 100, "maximum": MAX_TIMEOUT_MS,
                                   "description": "Wall-clock limit (default 120000)"},
                    "background": {"type": "boolean", "description": "Start asynchronously and return a job_id"}
                },
                "required": ["cmd"]
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let cmd = args
                    .get("cmd")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'cmd'".to_owned())?;
                if args.get("background").and_then(Value::as_bool) == Some(true) {
                    return Ok(jobs_start.start(cmd)?.to_string());
                }
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_TIMEOUT_MS)
                    .clamp(100, MAX_TIMEOUT_MS);
                let res = run_shell_isolated(
                    cmd,
                    Duration::from_millis(timeout_ms),
                    interrupt.as_deref(),
                    launcher_fg.as_deref(),
                )?;
                Ok(res.to_string())
            })),
        },
        ToolEntry {
            name: "job".to_owned(),
            toolset: "shell".to_owned(),
            description: "Inspect or stop background shell jobs started by run_terminal(background=true).".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "output", "stop"]},
                    "job_id": {"type": "string", "description": "Job id returned by run_terminal (required for output/stop)"}
                },
                "required": ["action"]
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'action'".to_owned())?;
                match action {
                    "list" => Ok(jobs.list().to_string()),
                    "output" => {
                        let id = args
                            .get("job_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "missing string 'job_id'".to_owned())?;
                        Ok(jobs.output(id)?.to_string())
                    }
                    "stop" => {
                        let id = args
                            .get("job_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "missing string 'job_id'".to_owned())?;
                        Ok(jobs.stop(id)?.to_string())
                    }
                    other => Err(format!("unknown job action '{other}' (use list, output, stop)")),
                }
            })),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_secret_env_names() {
        assert!(is_secret_env_name("OPENAI_API_KEY"));
        assert!(is_secret_env_name("aws_secret_access_key"));
        assert!(is_secret_env_name("MY_SERVICE_TOKEN"));
        assert!(is_secret_env_name("GOOGLE_APPLICATION_CREDENTIALS"));
        assert!(!is_secret_env_name("PATH"));
        assert!(!is_secret_env_name("HOME"));
    }

    #[test]
    fn danger_guard_blocks_destructive_but_allows_normal_commands() {
        assert!(shell_danger("rm -rf /").is_some());
        assert!(shell_danger("sudo rm -rf / --no-preserve-root").is_some());
        assert!(shell_danger("rm -rf /*").is_some());
        assert!(shell_danger("sudo shutdown -h now").is_some());
        assert!(shell_danger("mkfs.ext4 /dev/sdb1").is_some());
        assert!(shell_danger("dd if=/dev/zero of=/dev/sda").is_some());
        assert!(shell_danger("format c: /q").is_some());
        assert!(shell_danger("rd /s /q c:\\").is_some());

        assert!(shell_danger("rm -rf /tmp/build").is_none());
        assert!(shell_danger("echo hi").is_none());
        assert!(shell_danger("cargo build --release").is_none());
        assert!(shell_danger("git log --format=oneline").is_none());
    }

    #[test]
    fn runs_simple_echo() {
        let res = run_shell("echo ariadne-ok", Duration::from_secs(10)).unwrap();
        assert_eq!(res["exit_code"], 0);
        assert_eq!(res["timed_out"], false);
        assert!(res["stdout"].as_str().unwrap().contains("ariadne-ok"));
    }

    #[test]
    fn times_out_long_commands() {
        let cmd = if cfg!(windows) {
            "ping -n 6 127.0.0.1 >nul"
        } else {
            "sleep 5"
        };
        let res = run_shell(cmd, Duration::from_millis(300)).unwrap();
        assert_eq!(res["timed_out"], true);
        assert!(res["duration_ms"].as_u64().unwrap() < 4000);
    }

    #[test]
    fn refuses_dangerous_command() {
        let err = run_shell("rm -rf /", Duration::from_secs(1)).unwrap_err();
        assert!(err.starts_with("refused"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_shell_outputs_utf8_without_mojibake() {
        let res = run_shell("echo ✅ → —", Duration::from_secs(10)).unwrap();
        assert_eq!(res["exit_code"], 0);
        let out = res["stdout"].as_str().unwrap();
        assert!(out.contains('✅') && out.contains('→') && out.contains('—'), "got: {out:?}");
    }

    #[test]
    fn interrupts_long_command_promptly() {
        let cmd = if cfg!(windows) {
            "ping -n 6 127.0.0.1 >nul"
        } else {
            "sleep 5"
        };
        let flag = Arc::new(AtomicBool::new(false));
        let flag_bg = Arc::clone(&flag);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            flag_bg.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        let err = run_shell_interruptible(cmd, Duration::from_secs(10), Some(&flag)).unwrap_err();
        assert_eq!(err, "interrupted");
        assert!(t0.elapsed() < Duration::from_millis(1500));
    }

    #[test]
    fn background_job_lifecycle_list_output_stop() {
        let mgr = JobManager::new();
        let cmd = if cfg!(windows) {
            "echo bg-ready & ping -n 6 127.0.0.1 >nul"
        } else {
            "echo bg-ready; sleep 5"
        };
        let started = mgr.start(cmd).unwrap();
        let id = started["job_id"].as_str().unwrap().to_owned();
        assert_eq!(started["status"], "running");

        let listed = mgr.list();
        assert_eq!(listed["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(listed["jobs"][0]["job_id"], id);

        thread::sleep(Duration::from_millis(150));
        let out = mgr.output(&id).unwrap();
        assert_eq!(out["job_id"], id);

        let stopped = mgr.stop(&id).unwrap();
        assert_eq!(stopped["stopped"], true);

        let out2 = mgr.output(&id).unwrap();
        assert_eq!(out2["running"], false);
    }

    #[test]
    fn run_shell_attaches_hint_on_missing_command() {
        let res = run_shell("definitely_no_such_ariadne_cmd_xyz", Duration::from_secs(5)).unwrap();
        assert_ne!(res["exit_code"], 0);
        assert!(
            res.get("hint")
                .and_then(Value::as_str)
                .is_some_and(|h| h.contains("PATH")),
            "got: {res}"
        );
    }
}
