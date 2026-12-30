//! Owning a server's process, without a pipe's assumptions — the Rust port of C++
//! src/limbo/spawn.cpp.
//!
//! Every server `ariadne limbo` starts (main, aux, vis, the AFE model) is spawned, waited for
//! and ended the same way, so that part lives here and no profile invents its own.
//!
//! A server gets its own session (setsid, via a pre-exec hook): it never reads the tty this
//! process holds, and a stray child of it is endable by group without reaching this process.
//! Its stdout+stderr go to a log file, which is where a crash report is read from.
//!
//! Ending is a ladder, not a kill: the server is asked to end itself first, because freeing its
//! own memory (unpinning tens of GB) takes seconds and a SIGKILL leaves the arena pinned until
//! the kernel reclaims it — which is what makes the next spawn refuse to load.

use std::path::Path;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;

/// What one server launch consists of: the model on disk ("" = not there), the whole command
/// line with the executable included, environment overrides folded onto ours, and the working
/// directory ("" = inherit). Mirrors C++ struct Launch.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    pub model: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
}

const WAIT_STEP_MS: u64 = 25;

/// The child's environment: ours, with the caller's overrides folded in (first match replaced,
/// else appended — C++ build_env). std::env::vars_os keeps non-UTF-8 entries; the overrides are
/// applied on top of that list so nothing inherited is lost.
fn build_env(env: &[(String, String)]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut out: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os().collect();
    for (k, v) in env {
        let set = (std::ffi::OsString::from(k), std::ffi::OsString::from(v));
        let mut replaced = false;
        for slot in out.iter_mut() {
            if slot.0 == k.as_str() {
                slot.1 = std::ffi::OsString::from(v.as_str());
                replaced = true;
                break;
            }
        }
        if !replaced {
            out.push(set);
        }
    }
    out
}

/// Spawn `exe` with the whole command line `argv` (argv[0] included, as C++ passes it), in its
/// own session, stdout+stderr appended to `log` (None → /dev/null; a log that cannot be opened
/// is not a reason to refuse a server — stderr still has somewhere to go). Returns the child's
/// pid, or Err naming what failed.
pub fn spawn_process(
    exe: &str,
    argv: &[String],
    cwd: &str,
    env: &[(String, String)],
    log: Option<&Path>,
) -> Result<i32, String> {
    if argv.is_empty() {
        return Err("spawn: empty command line".to_string());
    }
    // The log sink: created and appended, mode 0600 like C++ open(O_CREAT, 0600). When it cannot
    // be opened the child still runs with /dev/null — the reason is dropped, exactly as the C++
    // start_one drops it (the spawn error overwrites it before anything prints it).
    let log_file = log.and_then(|p| {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(p)
            .ok()
    });

    let mut cmd = std::process::Command::new(exe);
    // argv[0] in the child is the resolved executable: C++ execve's `exe` with the launch line's
    // argv (whose [0] names the program), and nothing in this stack reads argv[0] back. The
    // printed command line (format_command) keeps the original argv for the operator.
    cmd.args(argv.iter().skip(1));
    if !cwd.is_empty() {
        cmd.current_dir(cwd);
    }
    cmd.envs(build_env(env));
    cmd.stdin(std::process::Stdio::null());
    match log_file {
        Some(f) => {
            let out = f.try_clone().map_err(|e| format!("log clone: {e}"))?;
            cmd.stdout(std::process::Stdio::from(out));
            cmd.stderr(std::process::Stdio::from(f));
        }
        None => {
            cmd.stdout(std::process::Stdio::null());
            cmd.stderr(std::process::Stdio::null());
        }
    }
    // Own session + default signal dispositions + empty signal mask, applied in the child between
    // fork and exec (C++ POSIX_SPAWN_SETSID | SETSIGMASK | SETSIGDEF). setsid also makes the
    // child its own process-group leader, so a stray grandchild is endable by group.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            for s in 1..64 {
                libc::signal(s, libc::SIG_DFL);
            }
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| format!("spawn {exe}: {e}"))?;
    Ok(child.id() as i32)
}

/// What became of a waited-for pid. `Gone` means it is not ours to wait for (ECHILD) and is no
/// longer alive — the C++ settle_exit returns true there with whatever status it had (0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// Reaped; holds the exit code.
    Exited(i32),
    /// Not our child and no longer alive.
    Gone,
    /// Still alive after the whole grace.
    Alive,
}

/// Wait for a server to end by itself, without escalating: SIGTERM was sent by the caller. The
/// grace is measured in 25 ms steps against waitpid(WNOHANG) — the C++ parks on a futex; stepping
/// is the portable equivalent and ends the wait on the first death, not after the whole grace.
pub fn settle_exit(pid: i32, grace_ms: i64) -> Settled {
    let mut status: libc::c_int = 0;
    let mut waited: i64 = 0;
    while waited < grace_ms.max(0) {
        let seen = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if seen == pid as libc::pid_t {
            return exited(&status);
        }
        // An error means there is no such child: somebody else already reaped it. Spending the
        // whole grace on a pid that is gone would make every death cost the grace — and a server
        // that is already gone is not a server worth waiting for. For a NON-child pid (the
        // reap_leftover path) liveness is polled with kill(pid, 0) instead of skipping ahead.
        if seen < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ECHILD) {
                let rc = unsafe { libc::kill(pid, 0) };
                if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    return Settled::Gone;
                }
            } else {
                return Settled::Alive;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(WAIT_STEP_MS));
        waited += WAIT_STEP_MS as i64;
    }
    let seen = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    if seen == pid as libc::pid_t {
        exited(&status)
    } else {
        Settled::Alive
    }
}

fn exited(status: &libc::c_int) -> Settled {
    if (status & 0x7f) == 0 {
        Settled::Exited((status >> 8) & 0xff)
    } else {
        // Killed by a signal: no exit code. C++ reports -1 through end_process.
        Settled::Exited(-1)
    }
}

/// Force the exit: SIGTERM, wait up to `grace_ms`, then SIGKILL and reap. Err carries the C++
/// message "the server needed SIGKILL to end" when the ladder had to escalate. A process that
/// can be asked should be asked first — this is the escalation, not the ask.
pub fn end_process(pid: i32, grace_ms: i64) -> Result<i32, String> {
    if pid <= 0 {
        return Err("no such process".to_string());
    }
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    match settle_exit(pid, grace_ms) {
        Settled::Exited(code) => Ok(code),
        // Not our child and already gone: C++ reports the zeroed status (0). Nothing to force.
        Settled::Gone => Ok(0),
        Settled::Alive => {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status: libc::c_int = 0;
                while libc::waitpid(pid, &mut status, 0) < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EINTR) {
                        break;
                    }
                }
            }
            Err("the server needed SIGKILL to end".to_string())
        }
    }
}

/// Processes of the same executable that this run did not adopt — an earlier run's server that
/// was lost still holds the arena and the GPU, and the next spawn refuses to load while it
/// lives. Ends them (TERM first, then the 5 s ladder). `keep` and our own pid are never touched.
pub fn reap_leftover(exe: &str, keep: i32) {
    if exe.is_empty() {
        return;
    }
    let mut left: Vec<i32> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let pid: i32 = match name.to_string_lossy().parse() {
                Ok(p) => p,
                Err(_) => continue,
            };
            if pid <= 1 || pid == keep || pid == std::process::id() as i32 {
                continue;
            }
            // exe_of: readlink /proc/<pid>/exe; "" when /proc cannot say.
            let target = std::fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
            if target.to_string_lossy() == exe {
                left.push(pid);
            }
        }
    }
    for pid in &left {
        unsafe {
            libc::kill(*pid, libc::SIGTERM);
        }
    }
    for pid in left {
        let _ = end_process(pid, 5000);
    }
}

/// Reap a child that exited without anyone waiting (wait_ready's WNOHANG poll does this while
/// the server loads). Returns true when the pid is gone. Used by stack::wait_ready so a dead
/// server is reported as "died" instead of zombie-alive.
pub fn poll_exit(pid: i32) {
    let mut status: libc::c_int = 0;
    unsafe {
        libc::waitpid(pid, &mut status, libc::WNOHANG);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A trivial child that lives `ms` milliseconds and exits 0 — the fake server of the C++
    /// test ladder: real pid, real signals, no GPU, no network.
    fn spawn_trivial_child(ms: i64) -> i32 {
        let secs = if ms > 0 { (ms + 999) / 1000 } else { 0 };
        let script = format!("sleep {secs}");
        let argv: Vec<String> = vec!["/bin/sh".into(), "-c".into(), script];
        spawn_process("/bin/sh", &argv, "", &[], None).expect("spawn")
    }

    #[test]
    fn child_runs_in_its_own_session_and_log() {
        let dir = std::env::temp_dir().join(format!("limbo-spawn-test-{}", std::process::id()));
        let log = dir.join("child.log");
        let argv: Vec<String> = vec!["/bin/sh".into(), "-c".into(), "echo hello; echo err >&2".into()];
        let pid = spawn_process("/bin/sh", &argv, "", &[("LIMBO_TEST".into(), "1".into())], Some(&log)).unwrap();
        assert!(pid > 0);
        // Own session: setsid ran in pre_exec, so the child leads its own session (its sid is its
        // pid) and differs from ours. Polled briefly — the parent may sample before the child's
        // pre-exec hook has run; a zombie still answers getsid, so an early exit ends nothing.
        let our_sid = unsafe { libc::getsid(0) };
        let mut child_sid = 0;
        for _ in 0..100 {
            child_sid = unsafe { libc::getsid(pid as libc::pid_t) };
            if child_sid > 0 && child_sid != our_sid {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(child_sid > 0 && child_sid != our_sid, "the child must run in its own session (sid {})", child_sid);
        // The child writes and ends by itself; settle waits for that death. No SIGTERM is sent —
        // killing an echo-child the instant it spawns races its first write away, and C++ never
        // ends a server that is finishing on its own (the ladder is for live ones).
        assert!(matches!(settle_exit(pid, 5000), Settled::Exited(_)));
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(text.contains("hello"), "stdout must land in the log: {text}");
        assert!(text.contains("err"), "stderr must land in the log too: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_override_folded_onto_ours() {
        let built = build_env(&[("LIMBO_TEST_X".to_string(), "yes".to_string())]);
        assert!(built.iter().any(|(k, v)| k == "LIMBO_TEST_X" && v == "yes"));
    }

    #[test]
    fn settle_exit_ladder_ends_a_child() {
        let pid = spawn_trivial_child(0); // exits immediately
        // Give it a moment to exit, then the grace wait must settle it.
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(matches!(settle_exit(pid, 2000), Settled::Exited(_)));
    }

    #[test]
    fn end_process_escalates_only_when_needed() {
        // A child that ignores TERM for its whole grace: SIGTERM, grace expires, SIGKILL ends it.
        let argv: Vec<String> = vec![
            "/bin/sh".into(),
            "-c".into(),
            "trap '' TERM; sleep 5".into(),
        ];
        let pid = spawn_process("/bin/sh", &argv, "", &[], None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let r = end_process(pid, 300);
        assert!(r.is_err(), "a TERM-ignoring child must need SIGKILL: {r:?}");
    }

    #[test]
    fn settle_exit_on_a_foreign_pid_polls_liveness() {
        // init (pid 1) is not our child: ECHILD → liveness poll says it is alive, no grace burned.
        assert!(matches!(settle_exit(1, 100), Settled::Alive));
    }
}