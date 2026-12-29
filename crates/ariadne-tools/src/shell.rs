//! Cross-platform shell execution: secret env filtering, timeouts, output caps,
//! and a minimal destructive-command guard (a guard, not a sandbox).

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::ToolEntry;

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

    let (stdout, stdout_truncated) = snapshot(&out_buf);
    let (stderr, stderr_truncated) = snapshot(&err_buf);
    Ok(json!({
        "exit_code": status.and_then(|s| s.code()).unwrap_or(-1),
        "timed_out": timed_out,
        "duration_ms": started.elapsed().as_millis() as u64,
        "stdout": stdout,
        "stderr": stderr,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
    }))
}

pub fn shell_tool_entries() -> Vec<ToolEntry> {
    shell_tool_entries_opt(None)
}

pub fn shell_tool_entries_with_interrupt(interrupt: Arc<AtomicBool>) -> Vec<ToolEntry> {
    shell_tool_entries_opt(Some(interrupt))
}

fn shell_tool_entries_opt(interrupt: Option<Arc<AtomicBool>>) -> Vec<ToolEntry> {
    let shell_name = if cfg!(windows) { "cmd.exe" } else { "sh" };
    vec![ToolEntry {
        name: "run_terminal".to_owned(),
        toolset: "shell".to_owned(),
        description: format!(
            "Run a command through {shell_name} and return exit code, stdout, and stderr. Secret environment variables are stripped; output is capped at {} KiB.",
            OUTPUT_CAP_BYTES / 1024
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "cmd": {"type": "string", "description": "The command line to run"},
                "timeout_ms": {"type": "integer", "minimum": 100, "maximum": MAX_TIMEOUT_MS,
                               "description": "Wall-clock limit (default 120000)"}
            },
            "required": ["cmd"]
        }),
        handler: Some(Arc::new(move |args: &Value| {
            let cmd = args
                .get("cmd")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string 'cmd'".to_owned())?;
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(100, MAX_TIMEOUT_MS);
            let res = run_shell_interruptible(
                cmd,
                Duration::from_millis(timeout_ms),
                interrupt.as_deref(),
            )?;
            Ok(res.to_string())
        })),
    }]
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
}
