#![cfg(unix)]
//! Wave 8 #32 Group A — fake HTTP server helper + readiness: the FakeServer answers what the real
//! llama-server would (GET /health, GET /metrics), and every probe verdict is checked live:
//! wait_ready success/timeout, health_ok vs port_up, scrape -> parse_metrics -> sample_decode_rate.

mod common;

use std::time::{Duration, Instant};

use ariadne_limbo::proc::{health_ok, parse_metrics, pid_alive, port_up, sample_decode_rate, scrape, which};
use ariadne_limbo::spawn::spawn_process;
use ariadne_limbo::stack::Stack;
use common::{free_port, ChildGuard, FakeServer, TmpHome};

/// A llamacpp exposition with the shapes parse_metrics must sort out: a comment, one plain
/// counter, a labelled series and a foreign namespace. Only the plain llamacpp line survives.
const HEALTHY_METRICS: &str = concat!(
    "# a fake server\n",
    "llamacpp:tokens_predicted_total 123\n",
    "llamacpp:kv_cache_usage_ratio{slot=\"0\"} 0.5\n",
    "process_cpu_seconds_total 9\n",
);

fn sleep_child(stack: &Stack, name: &str) -> i32 {
    let exe = which("sleep");
    assert!(!exe.is_empty(), "suite needs /usr/bin/sleep to stand in for a server");
    spawn_process(
        &exe,
        &[exe.clone(), "30".to_string()], // argv[0] is the program name; args follow
        "",
        &[],
        Some(&stack.log_file(name)),
    )
    .expect("spawn sleep child")
}

#[test]
fn fake_server_answers_health_and_metrics() {
    let srv = FakeServer::start(200, HEALTHY_METRICS);
    let port = srv.port();
    assert!(health_ok("127.0.0.1", port), "200 /health means ready");
    assert!(port_up("127.0.0.1", port));
    let m = scrape("127.0.0.1", port);
    assert_eq!(m.len(), 1, "comments, labelled series and foreign names stay out: {m:?}");
    assert_eq!(m.get("tokens_predicted_total"), Some(&123.0));
    srv.shutdown();
    // The same port now refuses everything — the shutdown flag really stops the listener.
    assert!(!health_ok("127.0.0.1", port));
    assert!(!port_up("127.0.0.1", port));
    assert!(scrape("127.0.0.1", port).is_empty());
}

#[test]
fn port_up_accepts_what_health_ok_rejects() {
    let srv = FakeServer::start(503, HEALTHY_METRICS);
    let port = srv.port();
    assert!(port_up("127.0.0.1", port), "a listening server is up even while it answers 503");
    assert!(!health_ok("127.0.0.1", port), "only a 200 /health counts as ready");
    srv.set_health(200);
    assert!(health_ok("127.0.0.1", port), "the health verdict follows the status, live");
    srv.shutdown();
}

#[test]
fn wait_ready_succeeds_when_our_child_is_alive_and_health_answers() {
    let home = TmpHome::new("ready-ok");
    let s = Stack::new(&home.home);
    let srv = FakeServer::start(200, HEALTHY_METRICS);
    // wait_ready insists OUR pid is alive: a sleep stands in for the server process.
    let pid = sleep_child(&s, "main");
    std::fs::write(s.pid_file("main"), pid.to_string()).expect("pid file");
    let guard = ChildGuard::new(Stack::new(&home.home), "main", pid);
    let t0 = Instant::now();
    assert!(
        s.wait_ready("main", "127.0.0.1", srv.port(), 4),
        "health-OK fake server + live pid = ready"
    );
    assert!(t0.elapsed() < Duration::from_secs(3), "ready on the first poll, no nap ladder");
    drop(guard); // stop_one + settle: child reaped, pid file gone
    assert!(!s.pid_file("main").exists(), "stop_one removes the pid file");
}

#[test]
fn wait_ready_times_out_when_nothing_listens() {
    let home = TmpHome::new("ready-timeout");
    let s = Stack::new(&home.home);
    let pid = sleep_child(&s, "main");
    std::fs::write(s.pid_file("main"), pid.to_string()).expect("pid file");
    let guard = ChildGuard::new(Stack::new(&home.home), "main", pid);
    // An ephemeral port with nothing behind it — never a default port (real listeners live there).
    let port = free_port();
    let t0 = Instant::now();
    assert!(!s.wait_ready("main", "127.0.0.1", port, 1), "a silent port never becomes ready");
    let elapsed = t0.elapsed();
    assert!(elapsed >= Duration::from_millis(1500) && elapsed < Duration::from_secs(10));
    // Only readiness failed — the child itself survived the wait.
    assert!(pid_alive(pid), "the sleep child outlived the failed wait");
    drop(guard); // teardown: CONT/TERM ladder + settle reaps it even here
    assert!(!pid_alive(pid), "the guard's stop_one settled the child for good");
}

#[test]
fn wait_ready_refuses_fast_without_our_pid() {
    let home = TmpHome::new("ready-nopid");
    let s = Stack::new(&home.home);
    // Even a perfectly healthy port does not count: another process answering is not our server.
    let srv = FakeServer::start(200, HEALTHY_METRICS);
    let t0 = Instant::now();
    assert!(!s.wait_ready("ghost", "127.0.0.1", srv.port(), 4));
    assert!(t0.elapsed() < Duration::from_secs(2), "no pid file = dead on arrival, no nap ladder");
    srv.shutdown();
}

#[test]
fn scrape_to_rate_verdicts_over_the_wire() {
    let srv = FakeServer::start(200, "");
    let port = srv.port();
    // Advancing counters over the wire: 20 tokens across 2 seconds = 10 tok/s.
    srv.set_metrics("llamacpp:tokens_predicted_total 10\nllamacpp:tokens_predicted_seconds_total 2\n");
    let prev = scrape("127.0.0.1", port);
    srv.set_metrics("llamacpp:tokens_predicted_total 30\nllamacpp:tokens_predicted_seconds_total 4\n");
    let cur = scrape("127.0.0.1", port);
    assert!((sample_decode_rate(&prev, &cur) - 10.0).abs() < 1e-9, "20 tok / 2 s = 10 tok/s");
    // Frozen counters: idle must never read as slow — the watchdog skips rate < 0.
    let frozen = scrape("127.0.0.1", port);
    assert_eq!(sample_decode_rate(&cur, &frozen), -1.0, "no advance = no verdict");
    // A dead server scrapes to an empty map: also "no verdict".
    srv.shutdown();
    let dead = scrape("127.0.0.1", port);
    assert!(dead.is_empty());
    assert_eq!(sample_decode_rate(&cur, &dead), -1.0);
    // parse_metrics itself strips the namespace and skips junk without a server in the loop.
    let m = parse_metrics(
        "# c\nllamacpp:tokens_predicted_total 7\nllamacpp:x{a=\"1\"} 2\nnginx_requests 5\ngarbage\n",
    );
    assert_eq!(m.len(), 1);
    assert_eq!(m.get("tokens_predicted_total"), Some(&7.0));
}