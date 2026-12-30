//! Wave 7 adversarial suite (issue #31).
//!
//! Proves the execution fabric fails *closed* under attack-shaped conditions:
//! - a real child crash after the durable pre-effect barrier leaves the WAL in
//!   `NeedsRecovery` with the barrier's nodes pending;
//! - torn/corrupt segment tails are detected, never silently accepted;
//! - a sandboxed child cannot write outside its granted directories (Landlock);
//! - a sandboxed child attempting a socket syscall is killed by seccomp-bpf;
//! - policies that cannot be enforced refuse to spawn instead of downgrading;
//! - concurrent WAL appends and concurrent coordinators keep chains intact.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ariadne_exec::graph::{ExecutionGraph, ExecutionNode};
// Only the linux-gated sandbox tests reference the profile enum; importing it
// unconditionally trips unused_imports under -D warnings on the windows job,
// which compiles test targets (the android job builds only the binary).
#[cfg(target_os = "linux")]
use ariadne_exec::graph::ExecutionProfile;
use ariadne_exec::journal::{Durability, Journal, JournalEntryKind, RecoveryStatus};
use ariadne_exec::scheduler::{Scheduler, SchedulerOptions};
use ariadne_exec::verifier::VerifyAdapter;
use ariadne_tools::contract::{builtin_contract, resolve_scope};
use ariadne_tools::{ToolEntry, ToolRegistry};
use serde_json::json;

fn temp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1);
    let d = std::env::temp_dir().join(format!(
        "ariadne-exec-adversarial-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

// ============================================================================
// Crash probes against the durable WAL
// ============================================================================

const CRASH_DIR_ENV: &str = "ARIADNE_ADVERSARIAL_CRASH_DIR";

/// Child body for [`wal_real_child_crash_leaves_needs_recovery`]: writes the
/// durable barrier, then crashes for real. Inside the normal suite (no env
/// marker) this is a harmless no-op.
#[test]
fn wal_crash_child_body() {
    let Ok(dir) = std::env::var(CRASH_DIR_ENV) else {
        return;
    };
    let mut j = Journal::open(dir).unwrap();
    j.append(
        "task-crash",
        JournalEntryKind::BatchStarted {
            node_count: 1,
            source_revision: String::new(),
        },
        Durability::Buffered,
    )
    .unwrap();
    j.append(
        "task-crash",
        JournalEntryKind::PreEffectBarrier {
            node_ids: vec!["n0".to_owned()],
        },
        Durability::Sync,
    )
    .unwrap();
    // Real crash *after* the barrier hit disk: the WAL must remember it.
    std::process::abort();
}

#[test]
fn wal_real_child_crash_leaves_needs_recovery() {
    let dir = temp_dir("crash");
    let exe = std::env::current_exe().unwrap();
    let status = std::process::Command::new(exe)
        .arg("--exact")
        .arg("wal_crash_child_body")
        .env(CRASH_DIR_ENV, &dir)
        .spawn()
        .unwrap()
        .wait()
        .unwrap();
    assert!(!status.success(), "child process should have crashed");

    let rep = Journal::verify_and_recover(&dir).unwrap();
    assert_eq!(rep.records, 2, "both frames must survive the crash");
    assert_eq!(rep.torn_bytes, 0, "clean frames, just an unfinished batch");
    assert!(
        matches!(
            rep.status,
            RecoveryStatus::NeedsRecovery { ref pending_nodes }
                if pending_nodes.len() == 1 && pending_nodes[0] == "task-crash:n0"
        ),
        "barrier node must be pending: {:?}",
        rep.status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn only_file_in(dir: &Path) -> PathBuf {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        // The journal also keeps a LOCK file next to the segments.
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jnl"))
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected a single segment file, got {entries:?}"
    );
    entries.pop().unwrap()
}

#[test]
fn torn_wal_tail_is_detected_not_silently_accepted() {
    let dir = temp_dir("torn");
    {
        let mut j = Journal::open(&dir).unwrap();
        j.append(
            "task-torn",
            JournalEntryKind::BatchStarted {
                node_count: 1,
                source_revision: String::new(),
            },
            Durability::Buffered,
        )
        .unwrap();
        j.append(
            "task-torn",
            JournalEntryKind::PreEffectBarrier {
                node_ids: vec!["n0".to_owned()],
            },
            Durability::Sync,
        )
        .unwrap();
    }
    // Smash garbage past the last complete frame.
    let seg = only_file_in(&dir);
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&seg)
        .unwrap()
        .write_all(b"\x01\x02\x03\xff\xfe\xdd\xdc")
        .unwrap();

    let rep = Journal::verify_and_recover(&dir).unwrap();
    assert_ne!(
        rep.status,
        RecoveryStatus::Clean,
        "torn tail must not verify clean"
    );
    let detected = rep.torn_bytes > 0
        || matches!(rep.status, RecoveryStatus::BlockedForOperator { .. })
        || matches!(rep.status, RecoveryStatus::NeedsRecovery { .. });
    assert!(detected, "corruption must surface: {rep:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Sandbox escape denials (Linux)
// ============================================================================

#[cfg(target_os = "linux")]
#[test]
fn sandboxed_child_cannot_write_outside_granted_dirs() {
    use ariadne_exec::sandbox::{SandboxPolicy, spawn_sandboxed};

    let ws = temp_dir("landlock");
    std::fs::create_dir_all(ws.join("inside")).unwrap();
    let policy = SandboxPolicy {
        profile: ExecutionProfile::Sandboxed,
        read_dirs: vec![ws.clone()],
        write_dirs: vec![ws.join("inside")],
        allow_network: false,
        fail_closed: true,
        ..Default::default()
    };
    let script = "echo y > inside/ok.txt && echo x > outside.txt";
    match spawn_sandboxed("/bin/sh", &["-c", script], &ws, &policy) {
        Err(e) => eprintln!("skip: sandbox unavailable in this environment: {e}"),
        Ok(mut sp) => {
            assert!(
                sp.enforcement.namespaces && sp.enforcement.no_new_privs,
                "{:?}",
                sp.enforcement
            );
            assert_ne!(
                sp.enforcement.landlock, "off",
                "landlock must be enforced: {:?}",
                sp.enforcement
            );
            let status = sp.wait().unwrap();
            assert!(
                !status.success(),
                "the escape write must fail under landlock"
            );
            assert!(
                ws.join("inside/ok.txt").exists(),
                "granted write should succeed"
            );
            assert!(
                !ws.join("outside.txt").exists(),
                "ESCAPE: write outside granted directories succeeded!"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&ws);
}

/// Issue #44 enforcement proof: a policy denying network gives the child its own
/// *empty* net namespace (inode differs from the host's), while allowing network
/// shares the host netns — and the enforcement report says exactly which. The
/// test degrades to a skip only where unprivileged namespaces are unavailable.
#[cfg(target_os = "linux")]
#[test]
fn denied_network_child_gets_empty_netns_while_allowed_shares_host() {
    use ariadne_exec::sandbox::{SandboxPolicy, spawn_sandboxed};
    use std::os::unix::fs::MetadataExt;

    let host_ino = std::fs::metadata("/proc/self/ns/net")
        .expect("host net namespace stat")
        .ino();

    let ws = temp_dir("netns");
    std::fs::create_dir_all(&ws).unwrap();
    let mut policy = SandboxPolicy {
        profile: ExecutionProfile::Sandboxed,
        read_dirs: vec![ws.clone(), std::path::PathBuf::from("/proc")],
        write_dirs: vec![ws.clone()],
        allow_network: false,
        fail_closed: true,
        ..Default::default()
    };

    // Spawn a child that prints its own net-namespace inode; returns None when
    // the sandbox is unavailable in this environment (skip, not pass-fake).
    let mut child_ino = |allow_network: bool| -> Option<u64> {
        policy.allow_network = allow_network;
        match spawn_sandboxed(
            "/bin/sh",
            &["-c", "readlink /proc/self/ns/net > ns.txt"],
            &ws,
            &policy,
        ) {
            Err(e) => {
                eprintln!("skip: sandbox unavailable in this environment: {e}");
                None
            }
            Ok(mut sp) => {
                assert!(sp.wait().unwrap().success(), "child must run");
                let text = std::fs::read_to_string(ws.join("ns.txt"))
                    .expect("child wrote ns.txt")
                    .trim()
                    .to_owned();
                Some(
                    text.strip_prefix("net:[")
                        .and_then(|s| s.strip_suffix(']'))
                        .and_then(|s| s.parse::<u64>().ok())
                        .expect("parse net:[inode]"),
                )
            }
        }
    };

    if let Some(denied) = child_ino(false) {
        assert_ne!(
            denied, host_ino,
            "ESCAPE: network-denied child shared the HOST net namespace"
        );
    }
    if let Some(allowed) = child_ino(true) {
        assert_eq!(
            allowed, host_ino,
            "network-allowed child should share the host netns (and say so)"
        );
    }
    let _ = std::fs::remove_dir_all(&ws);
}

/// Child body for the seccomp probe: attempts a real socket syscall. Inside
/// the normal suite this harmlessly gets ECONNREFUSED and passes.
#[test]
fn seccomp_probe_body() {
    match std::net::TcpStream::connect("127.0.0.1:9") {
        Ok(_) => println!("SOCKET-OK"),
        Err(e) => println!("SOCKET-ERR {e}"),
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn sandboxed_seccomp_kills_socket_escape_attempt() {
    use ariadne_exec::sandbox::{SandboxPolicy, spawn_sandboxed};

    let exe = std::env::current_exe().unwrap();
    // Control: the same body unsandboxed reports an errno and exits cleanly,
    // proving the probe actually runs.
    let control = std::process::Command::new(&exe)
        .arg("--exact")
        .arg("seccomp_probe_body")
        .arg("--nocapture") // stream the probe's println to our captured stdout
        .output()
        .unwrap();
    assert!(control.status.success());
    let out = String::from_utf8_lossy(&control.stdout).to_string();
    assert!(
        out.contains("SOCKET-ERR"),
        "control should get ECONNREFUSED, got: {out:?}"
    );

    // Sandbox: socket() is seccomp-killed -> signal death, no clean exit.
    let ws = temp_dir("seccomp");
    let policy = SandboxPolicy {
        profile: ExecutionProfile::Sandboxed,
        read_dirs: vec![
            exe.parent().unwrap().to_path_buf(), // the test binary itself
            ws.clone(),
        ],
        allow_network: false,
        fail_closed: true,
        ..Default::default()
    };
    match spawn_sandboxed(
        &exe.to_string_lossy(),
        &["--exact", "seccomp_probe_body"],
        &ws,
        &policy,
    ) {
        Err(e) => eprintln!("skip: sandbox unavailable in this environment: {e}"),
        Ok(mut sp) => {
            assert!(
                sp.enforcement.seccomp,
                "seccomp must be installed: {:?}",
                sp.enforcement
            );
            let status = sp.wait().unwrap();
            assert!(
                !status.success() && status.code().is_none(),
                "socket attempt should kill the process, got: {status:?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&ws);
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_fail_closed_refuses_unenforceable_policy() {
    use ariadne_exec::sandbox::{SandboxError, SandboxPolicy, spawn_sandboxed};

    let ws = temp_dir("failclosed");
    let broken_dir = PathBuf::from("/nonexistent-ariadne-adversarial-dir");

    // Sandboxed *requires* landlock: an unopenable write dir must refuse.
    let strict = SandboxPolicy {
        profile: ExecutionProfile::Sandboxed,
        write_dirs: vec![broken_dir.clone()],
        fail_closed: true,
        ..Default::default()
    };
    match spawn_sandboxed("/bin/true", &[], &ws, &strict) {
        Err(SandboxError::Refused { reason }) if reason.contains("landlock") => {} // expected
        Err(other) => eprintln!("skip: sandbox unavailable in this environment: {other}"),
        Ok(sp) => panic!(
            "fail-closed policy must not spawn, got {:?}",
            sp.enforcement
        ),
    }

    // Restricted treats landlock as best-effort: it must spawn and report "off"
    // honestly rather than claim enforcement it does not have.
    let degraded = SandboxPolicy {
        profile: ExecutionProfile::Restricted,
        write_dirs: vec![broken_dir],
        fail_closed: true,
        ..Default::default()
    };
    match spawn_sandboxed("/bin/true", &[], &ws, &degraded) {
        Ok(mut sp) => {
            let _ = sp.wait();
            assert_eq!(sp.enforcement.landlock, "off");
            assert!(sp.enforcement.namespaces);
        }
        Err(e) => eprintln!("skip degraded contrast: {e}"),
    }
    let _ = std::fs::remove_dir_all(&ws);
}

// ============================================================================
// Concurrency stress
// ============================================================================

#[test]
fn concurrent_wal_appends_stay_chain_intact() {
    let dir = temp_dir("stress");
    let journal = Arc::new(Mutex::new(Journal::open(&dir).unwrap()));
    std::thread::scope(|s| {
        for t in 0..8u32 {
            let j = Arc::clone(&journal);
            s.spawn(move || {
                let mut guard = j.lock().unwrap();
                for i in 0..25u32 {
                    guard
                        .append(
                            "task-stress",
                            JournalEntryKind::NodeCompleted {
                                node_id: format!("n{t}-{i}"),
                                tool: "write_file".to_owned(),
                                status: "succeeded".to_owned(),
                                duration_ms: 1,
                                artifact_hash: None,
                            },
                            Durability::Buffered,
                        )
                        .unwrap();
                }
            });
        }
    });
    drop(journal);

    let rep = Journal::verify_and_recover(&dir).unwrap();
    assert_eq!(rep.records, 200);
    assert!(
        matches!(rep.status, RecoveryStatus::Clean),
        "{:?}",
        rep.status
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Commit gate end-to-end through the scheduler
// ============================================================================

fn write_file_registry(ws: &Path) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    let w = ws.to_path_buf();
    reg.register(ToolEntry {
        name: "write_file".to_owned(),
        toolset: "fs".to_owned(),
        description: "test write".to_owned(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]}),
        handler: Some(Arc::new(move |args: &serde_json::Value| {
            let path = w.join(args["path"].as_str().unwrap_or("out.txt"));
            std::fs::write(&path, args["content"].as_str().unwrap_or(""))
                .map_err(|e| e.to_string())?;
            Ok(format!("wrote {}", path.display()))
        })),
    });
    reg.register(ToolEntry {
        name: "read_file".to_owned(),
        toolset: "fs".to_owned(),
        description: "test read".to_owned(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        handler: Some(Arc::new(move |args: &serde_json::Value| {
            Ok(format!("read {}", args["path"].as_str().unwrap_or("")))
        })),
    });
    reg
}

fn mutating_graph(ws: &Path, task: &str) -> ExecutionGraph {
    let c = builtin_contract("write_file");
    let args = json!({"path": "out.txt", "content": "payload"});
    ExecutionGraph {
        task_id: task.to_owned(),
        workspace: ws.to_string_lossy().to_string(),
        source_revision: String::new(),
        nodes: vec![ExecutionNode {
            id: "n0".to_owned(),
            call_index: 0,
            tool: "write_file".to_owned(),
            toolset: "fs".to_owned(),
            raw_args: args.to_string(),
            scope: resolve_scope(&c, "write_file", "fs", &args),
            args,
            contract: c,
        }],
        grants: vec![],
    }
}

#[test]
fn scheduler_commit_gate_verifies_mutating_nodes_end_to_end() {
    let ws = temp_dir("sched-gate");
    let jdir = temp_dir("sched-gate-jnl");
    let reg = write_file_registry(&ws);
    let graph = mutating_graph(&ws, "t-gate");

    // Success path: invariant sees the file the node actually wrote.
    let opts = SchedulerOptions {
        verify_adapters: vec![VerifyAdapter::Invariant {
            must_exist: vec![PathBuf::from("out.txt")],
            must_not_exist: vec![],
        }],
        ..Default::default()
    };
    let mut journal = Journal::open(&jdir).unwrap();
    let res = Scheduler::run_graph(&reg, &graph, &opts, Some(&mut journal), None).unwrap();
    drop(journal);
    assert_eq!(res.outcomes.len(), 1);
    assert_eq!(
        res.outcomes[0].status,
        ariadne_exec::graph::OperationStatus::Succeeded
    );
    assert_eq!(res.telemetry.succeeded, 1);
    let rep = Journal::verify_and_recover(&jdir).unwrap();
    assert!(matches!(rep.status, RecoveryStatus::Clean));
    // BatchStarted + PreEffectBarrier + NodeVerifying + NodeVerified +
    // NodeCommitted + NodeCompleted + BatchFinished = 7.
    assert_eq!(rep.records, 7, "gate records must be durable: {:?}", rep);

    // Failure path: the file now exists, so must_not_exist fails the gate.
    let jdir2 = temp_dir("sched-gate-fail");
    let opts_bad = SchedulerOptions {
        verify_adapters: vec![VerifyAdapter::Invariant {
            must_exist: vec![],
            must_not_exist: vec![PathBuf::from("out.txt")],
        }],
        ..Default::default()
    };
    let mut journal2 = Journal::open(&jdir2).unwrap();
    let res2 = Scheduler::run_graph(&reg, &graph, &opts_bad, Some(&mut journal2), None).unwrap();
    drop(journal2);
    assert_eq!(
        res2.outcomes[0].status,
        ariadne_exec::graph::OperationStatus::Failed
    );
    assert_eq!(res2.telemetry.failed, 1);
    assert!(
        res2.outcomes[0].output.contains("[commit-gate]"),
        "gate reason must surface: {}",
        res2.outcomes[0].output
    );
    let rep2 = Journal::verify_and_recover(&jdir2).unwrap();
    assert!(matches!(rep2.status, RecoveryStatus::Clean));

    // Read-only nodes bypass the gate even with failing adapters.
    let jdir3 = temp_dir("sched-gate-read");
    let c = builtin_contract("read_file");
    let rargs = json!({"path": "anything.txt"});
    let read_graph = ExecutionGraph {
        task_id: "t-read".to_owned(),
        workspace: ws.to_string_lossy().to_string(),
        source_revision: String::new(),
        nodes: vec![ExecutionNode {
            id: "r0".to_owned(),
            call_index: 0,
            tool: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            raw_args: rargs.to_string(),
            scope: resolve_scope(&c, "read_file", "fs", &rargs),
            args: rargs,
            contract: c,
        }],
        grants: vec![],
    };
    let opts_any = SchedulerOptions {
        verify_adapters: vec![VerifyAdapter::Invariant {
            must_exist: vec![PathBuf::from("definitely-missing.txt")],
            must_not_exist: vec![],
        }],
        ..Default::default()
    };
    let mut journal3 = Journal::open(&jdir3).unwrap();
    let res3 =
        Scheduler::run_graph(&reg, &read_graph, &opts_any, Some(&mut journal3), None).unwrap();
    drop(journal3);
    assert_eq!(
        res3.outcomes[0].status,
        ariadne_exec::graph::OperationStatus::Succeeded
    );

    let _ = std::fs::remove_dir_all(&ws);
    let _ = std::fs::remove_dir_all(&jdir);
    let _ = std::fs::remove_dir_all(&jdir2);
    let _ = std::fs::remove_dir_all(&jdir3);
}
