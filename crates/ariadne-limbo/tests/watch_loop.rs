#![cfg(unix)]
//! Wave 8 #32 Group D — watch_loop decisions, driven through the injectable scrape seam
//! (issue #32) and asserted via return codes + scrape-call accounting, never captured output.
//! Return-code contract: 1 = first-scrape-empty refusal OR a failed restart; 0 = clean
//! max_cycles exhaustion. The successful-restart recipes point the `limbo` profile's LIMBO_BIN
//! at a fixture python3 listener on an ephemeral port, so stop → relaunch → wait_ready run for
//! real; every spawned child goes through ChildGuard.

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

use ariadne_limbo::proc::{pid_alive, which};
use ariadne_limbo::stack::{watch_loop, Stack};
use common::{free_port, ChildGuard, TmpHome};

/// A canned /metrics source for the watchdog seam. Every call advances the llamacpp rate-map
/// counters by one delta from `pattern` (cyclically, applied from the second call on), so the
/// rate between consecutive scrapes is exactly dt/ds. An empty pattern freezes the counters:
/// sample_decode_rate then answers -1.0 (idle, never slow) on every pair.
struct RateScrape {
    calls: usize,
    pattern: Vec<(f64, f64)>,
    tok: f64,
    sec: f64,
}

impl RateScrape {
    fn advancing(pattern: &[(f64, f64)]) -> RateScrape {
        RateScrape {
            calls: 0,
            pattern: pattern.to_vec(),
            tok: 0.0,
            sec: 0.0,
        }
    }

    fn frozen() -> RateScrape {
        RateScrape {
            calls: 0,
            pattern: Vec::new(),
            tok: 100.0,
            sec: 20.0,
        }
    }

    fn next(&mut self) -> BTreeMap<String, f64> {
        if self.calls > 0 && !self.pattern.is_empty() {
            let (dt, ds) = self.pattern[(self.calls - 1) % self.pattern.len()];
            self.tok += dt;
            self.sec += ds;
        }
        self.calls += 1;
        BTreeMap::from([
            ("tokens_predicted_total".to_string(), self.tok),
            ("tokens_predicted_seconds_total".to_string(), self.sec),
        ])
    }
}

/// A quiet Stack over the temp home — quiet keeps decision chatter out of the test log; the
/// assertions read return codes and counters, never printed text.
fn quiet_stack(tmp: &TmpHome) -> Stack {
    let mut s = Stack::new(&tmp.home);
    s.out.quiet = true;
    s
}

/// Conf naming a model that exists nowhere (pid-unique repo name): any restart attempt must die
/// at "model missing → return 1" before spawning anything.
fn missing_model_conf(tmp: &TmpHome) -> ariadne_limbo::stack_conf::StackConf {
    let repo = format!("w8d-ghost-{}/nosuch", std::process::id());
    tmp.write_conf(&[&format!("MAIN_REPO={repo}"), "MAIN_FILE=ghost.gguf"])
}

/// Pid-unique repo name whose model file exists in the temp home's local models layout
/// (models--org--name/file under <home>/models) — no real HF cache can shadow it.
fn live_model_file(tmp: &TmpHome) -> String {
    let repo = format!("w8d-live-{}/repo", std::process::id());
    let dir = tmp.paths.models().join(repo.replace('/', "--"));
    std::fs::create_dir_all(&dir).expect("model dir");
    std::fs::write(dir.join("model.gguf"), b"weights").expect("model file");
    repo
}

/// The fixture `limbo` server: a python3 listener answering 200 on every GET (wait_ready needs
/// /health), parsing --port out of its argv so it binds exactly the port the conf names.
const FIXTURE_LISTENER: &str = concat!(
    "#!/usr/bin/env python3\n",
    "import sys\n",
    "from http.server import BaseHTTPRequestHandler, HTTPServer\n",
    "port = 0\n",
    "a = sys.argv\n",
    "for i in range(len(a) - 1):\n",
    "    if a[i] == \"--port\":\n",
    "        port = int(a[i + 1])\n",
    "        break\n",
    "class Handler(BaseHTTPRequestHandler):\n",
    "    def do_GET(self):\n",
    "        body = b\"ok\"\n",
    "        self.send_response(200)\n",
    "        self.send_header(\"Content-Type\", \"text/plain\")\n",
    "        self.send_header(\"Content-Length\", str(len(body)))\n",
    "        self.end_headers()\n",
    "        self.wfile.write(body)\n",
    "    def log_message(self, fmt, *args):\n",
    "        pass\n",
    "HTTPServer((\"127.0.0.1\", port), Handler).serve_forever()\n",
);

/// Write an executable fixture under the temp home and return its path.
fn write_fixture(tmp: &TmpHome, name: &str, body: &str) -> std::path::PathBuf {
    let p = tmp.home.join(name);
    std::fs::write(&p, body).expect("write fixture");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod fixture");
    p
}

/// First scrape empty → refusal before any cycle: rc 1 on exactly one scrape call.
#[test]
fn empty_first_scrape_refuses_to_watch() {
    let tmp = TmpHome::new("watch-empty");
    let s = quiet_stack(&tmp);
    let c = tmp.write_conf(&[]);
    let mut calls = 0usize;
    let rc = watch_loop(
        &s,
        &c,
        "127.0.0.1",
        free_port(),
        10.0,
        0.0,
        1,
        0.0,
        || {
            calls += 1;
            BTreeMap::new()
        },
        5,
    );
    assert_eq!(rc, 1, "an empty first scrape must refuse to watch");
    assert_eq!(calls, 1, "the refusal happens on the first scrape, before any cycle runs");
}

/// Trips accumulate to the threshold and the restart is refused because the model is missing:
/// rc 1 after exactly two slow cycles (baseline + 2 scrapes) — proving trips reached
/// trips_needed, not that the loop merely ran out of budget.
#[test]
fn trips_reach_threshold_and_missing_model_refuses_restart() {
    let tmp = TmpHome::new("watch-trips");
    let s = quiet_stack(&tmp);
    let c = missing_model_conf(&tmp);
    // 5 tok/s against a threshold of 10: every window is slow; trips_needed = 2.
    let mut rs = RateScrape::advancing(&[(5.0, 1.0)]);
    let rc = watch_loop(
        &s,
        &c,
        "127.0.0.1",
        free_port(),
        10.0,
        0.0,
        2,
        0.0,
        || rs.next(),
        6,
    );
    assert_eq!(
        rc,
        1,
        "two consecutive slow windows must attempt the restart; the missing model refuses it"
    );
    assert_eq!(
        rs.calls,
        3,
        "the loop must stop at the threshold (baseline + 2 cycles), not run all six"
    );
}

/// A fast sample resets the trip count: alternating slow/fast never reaches trips_needed = 2,
/// so no restart is ever attempted and the budget exhausts cleanly (rc 0). A missed reset would
/// fire at cycle 3 and — with the missing model — return 1 instead.
#[test]
fn fast_sample_resets_trip_count() {
    let tmp = TmpHome::new("watch-recover");
    let s = quiet_stack(&tmp);
    let c = missing_model_conf(&tmp);
    let mut rs = RateScrape::advancing(&[(5.0, 1.0), (60.0, 1.0)]);
    let rc = watch_loop(
        &s,
        &c,
        "127.0.0.1",
        free_port(),
        10.0,
        0.0,
        2,
        0.0,
        || rs.next(),
        4,
    );
    assert_eq!(rc, 0, "recovery resets trips; the budget exhausts cleanly");
    assert_eq!(rs.calls, 5, "baseline + all four cycles — no restart was attempted");
}

/// Frozen counters mean idle, never slow: sample_decode_rate answers -1.0 and the loop keeps
/// going without a single restart attempt — even with trips_needed = 1, where any
/// misclassification would fire at cycle 1 and return 1 via the missing model.
#[test]
fn frozen_counters_read_as_idle_not_slow() {
    let tmp = TmpHome::new("watch-frozen");
    let s = quiet_stack(&tmp);
    let c = missing_model_conf(&tmp);
    let mut rs = RateScrape::frozen();
    let rc = watch_loop(
        &s,
        &c,
        "127.0.0.1",
        free_port(),
        10.0,
        0.0,
        1,
        0.0,
        || rs.next(),
        5,
    );
    assert_eq!(rc, 0, "idle windows must never trigger a restart; the budget exhausts cleanly");
    assert_eq!(rs.calls, 6, "baseline + all five cycles — no restart, no extra baseline scrape");
}

/// One sustained-slow window restarts the fixture server (spawn + wait_ready for real), then
/// cooldown suppresses every later restart: rc 0 after the full budget, and the scrape ledger
/// reads exactly baseline + cycles + ONE post-restart refresh.
#[test]
fn sustained_slow_restarts_once_then_cooldown_suppresses() {
    let py = which("python3");
    assert!(!py.is_empty(), "suite needs python3 for the fixture listener");
    let tmp = TmpHome::new("watch-cooldown");
    let repo = live_model_file(&tmp);
    let script = write_fixture(&tmp, "fixture_listener", FIXTURE_LISTENER);
    let port = free_port();
    let c = tmp.write_conf(&[
        "MAIN_PROFILE=limbo",
        &format!("MAIN_REPO={repo}"),
        "MAIN_FILE=model.gguf",
        &format!("LIMBO_BIN={}", script.display()),
        &format!("MAIN_PORT={port}"),
    ]);
    let s = quiet_stack(&tmp);
    // 5 tok/s against threshold 10: every window is slow; trips_needed = 1 so the first fires.
    let mut rs = RateScrape::advancing(&[(5.0, 1.0)]);
    let rc = watch_loop(
        &s,
        &c,
        "127.0.0.1",
        port,
        10.0,
        0.0,
        1,
        3600.0,
        || rs.next(),
        4,
    );
    // Whatever the verdict, a spawned fixture child goes through ChildGuard before any assert.
    let pid = s.pid_of("main");
    let gs = quiet_stack(&tmp);
    let _guard = ChildGuard::new(gs, "main", pid);
    assert_eq!(rc, 0, "max_cycles must exhaust cleanly after the one allowed restart");
    assert!(
        pid > 0 && pid_alive(pid),
        "the restart must really have spawned and kept the fixture listener"
    );
    assert_eq!(s.running_profile(), "limbo", "the restart records the profile it relaunched");
    assert_eq!(
        rs.calls,
        6,
        "baseline + 4 cycles + exactly one post-restart refresh — cooldown allowed one restart"
    );
}

/// A restart whose child dies instantly ends the loop at once with rc 1 — wait_ready gives up on
/// a dead pid instead of burning its budget, and no post-restart refresh scrape happens.
#[test]
fn failed_restart_returns_one_at_once() {
    let tmp = TmpHome::new("watch-dead");
    let repo = live_model_file(&tmp);
    let script = write_fixture(&tmp, "fixture_dead", "#!/bin/sh\nexit 0\n");
    let port = free_port();
    let c = tmp.write_conf(&[
        "MAIN_PROFILE=limbo",
        &format!("MAIN_REPO={repo}"),
        "MAIN_FILE=model.gguf",
        &format!("LIMBO_BIN={}", script.display()),
        &format!("MAIN_PORT={port}"),
    ]);
    let s = quiet_stack(&tmp);
    let mut rs = RateScrape::advancing(&[(5.0, 1.0)]);
    let rc = watch_loop(
        &s,
        &c,
        "127.0.0.1",
        port,
        10.0,
        0.0,
        1,
        0.0,
        || rs.next(),
        3,
    );
    let pid = s.pid_of("main");
    let gs = quiet_stack(&tmp);
    let _guard = ChildGuard::new(gs, "main", pid);
    assert_eq!(rc, 1, "a restart whose server dies must return 1");
    assert_eq!(
        rs.calls,
        2,
        "baseline + the one cycle that attempted the restart — no further cycles"
    );
}