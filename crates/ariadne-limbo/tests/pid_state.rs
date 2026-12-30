#![cfg(unix)]
//! Wave 8 #32 Group B — pid-file + state lifecycle on real children: state_of walks
//! running → paused (SIGSTOP) → running (SIGCONT), and stop_one's CONT/TERM/KILL ladder is
//! proven against a child that ignores TERM. Every child is guarded: teardown kills and waits,
//! so zero processes leak even when an assertion panics mid-test.

mod common;

use std::time::{Duration, Instant};

use ariadne_limbo::proc::{pid_alive, proc_state, which};
use ariadne_limbo::spawn::spawn_process;
use ariadne_limbo::stack::Stack;
use common::{ChildGuard, TmpHome};
use libc::{kill, SIGCONT, SIGSTOP};

/// argv[0] is the program name (spawn convention); args follow. Log goes to the stack's log file.
fn spawn(stack: &Stack, name: &str, exe: &str, args: &[&str]) -> i32 {
    let mut argv = vec![exe.to_string()];
    argv.extend(args.iter().map(|a| a.to_string()));
    spawn_process(exe, &argv, "", &[], Some(&stack.log_file(name))).expect("spawn child")
}

fn python() -> String {
    let py = which("python3");
    assert!(!py.is_empty(), "suite needs python3 as the stand-in server child");
    py
}

/// Poll `cond` every 20 ms until true or `timeout` elapses; signal effects are asynchronous, so
/// state assertions poll instead of sleeping a fixed guess.
fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    cond()
}

#[test]
fn state_of_walks_running_paused_running() {
    let home = TmpHome::new("state");
    let s = Stack::new(&home.home);
    assert_eq!(s.state_of("main"), "stopped", "no pid file: nothing to observe");

    let py = python();
    let pid = spawn(&s, "main", &py, &["-c", "import time; time.sleep(30)"]);
    std::fs::write(s.pid_file("main"), pid.to_string()).expect("pid file");
    assert_eq!(
        std::fs::read_to_string(s.pid_file("main")).unwrap().trim(),
        pid.to_string(),
        "the pid file names the child we spawned"
    );
    let guard = ChildGuard::new(Stack::new(&home.home), "main", pid);

    assert!(s.log_file("main").exists(), "spawn appends the child's stderr to its log");
    assert_eq!(s.state_of("main"), "running");
    assert!(!proc_state(pid).starts_with('T'), "a fresh child is not parked");

    assert_eq!(unsafe { kill(pid, SIGSTOP) }, 0, "SIGSTOP delivers");
    assert!(wait_until(Duration::from_millis(1500), || proc_state(pid).starts_with('T')), "'T' state arrives");
    assert_eq!(s.state_of("main"), "paused", "/proc 'T' reads as paused");

    assert_eq!(unsafe { kill(pid, SIGCONT) }, 0, "SIGCONT delivers");
    assert!(wait_until(Duration::from_millis(1500), || !proc_state(pid).starts_with('T')), "unparked again");
    assert_eq!(s.state_of("main"), "running");

    drop(guard); // teardown: CONT/TERM ladder + settle reaps it
    assert!(!pid_alive(pid), "the guard settled the child for good");
    assert!(!s.pid_file("main").exists(), "stop_one removed the pid file on the way out");
    assert_eq!(s.state_of("main"), "stopped", "a reaped child reads stopped");
}

#[test]
fn stop_one_ladder_reaches_kill_for_a_term_ignoring_child() {
    let home = TmpHome::new("kill-ladder");
    let s = Stack::new(&home.home);
    let py = python();
    // One process, no sh fork — no orphaned grandchild to leak. It ignores SIGTERM forever:
    // only the KILL rung of the ladder can end it.
    let script = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)";
    let pid = spawn(&s, "main", &py, &["-c", script]);
    std::fs::write(s.pid_file("main"), pid.to_string()).expect("pid file");
    // The guard is the backstop: if an assertion panics, Drop still tears the child down.
    let guard = ChildGuard::new(Stack::new(&home.home), "main", pid);

    let t0 = Instant::now();
    s.stop_one("main", 0.5);
    assert!(t0.elapsed() < Duration::from_secs(3), "TERM ignored → KILL lands inside the budget");
    assert!(!pid_alive(pid), "gone for good: the ladder ended in SIGKILL");
    assert!(!s.pid_file("main").exists(), "stop_one removes the pid file on the way out");
    drop(guard); // idempotent second pass: nothing left to settle, no double-kill surprise
}

#[test]
fn stop_one_stops_a_paused_child() {
    let home = TmpHome::new("paused-stop");
    let s = Stack::new(&home.home);
    let py = python();
    let pid = spawn(&s, "main", &py, &["-c", "import time; time.sleep(30)"]);
    std::fs::write(s.pid_file("main"), pid.to_string()).expect("pid file");
    let guard = ChildGuard::new(Stack::new(&home.home), "main", pid);

    assert_eq!(unsafe { kill(pid, SIGSTOP) }, 0);
    assert!(wait_until(Duration::from_millis(1500), || proc_state(pid).starts_with('T')));
    assert_eq!(s.state_of("main"), "paused");

    // CONT goes first inside stop_one: a parked child never sees the TERM that follows. The
    // ladder must still finish bounded from the paused state and clean up after itself.
    let t0 = Instant::now();
    s.stop_one("main", 0.5);
    assert!(t0.elapsed() < Duration::from_secs(3), "bounded stop from a paused state");
    assert!(!pid_alive(pid), "the paused child is gone");
    assert!(!s.pid_file("main").exists(), "pid file removed even from the paused path");
    drop(guard); // idempotent: pid file already gone
}