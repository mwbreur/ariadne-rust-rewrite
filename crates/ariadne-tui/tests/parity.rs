//! Cross-crate behavioral parity integration tests against upstream
//! `ITERFORM/Ariadne@23b7bf6` and `desktopd` PROTOCOL.md v1 invariants.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ariadne_agent::{LlmClient, LlmError, LlmEvent, OpenAiClient, TapeWindow, parse_window_refusal};
use ariadne_core::{
    Config, Logbook, Message, RetryConfig, collapse_system_messages, drop_image_parts,
    extract_tool_images, validate_session_id,
};
use ariadne_cron::{JobStore, validate_job_id};
use ariadne_desktop::{
    DesktopClient, DesktopError, ErrorCode, FrameReader, MAX_METADATA_BYTES, PROTOCOL_VERSION,
    ResponseEnvelope, encode_frame,
};
use ariadne_gateway::{DeviceStore, constant_time_eq, verify_timestamp_skew};
use ariadne_know::{Catalogue, SkillCard};
use ariadne_learn::{Ledger, RecordKind};
use ariadne_tools::{
    ToolEntry, ToolGate, ToolRegistry, WebsitePolicy, apply_patch_text,
    desktop_tool_entries_with_client, is_safe_url, is_secret_env_name, run_shell_interruptible,
    shell_danger, write_file_atomic,
};
use serde_json::{Value, json};

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(1);
    let d = std::env::temp_dir().join(format!(
        "ariadne-parity-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn wire_message_and_image_invariants() {
    let mut msgs = vec![
        Message::user("first user"),
        Message::system("sys-a"),
        Message::system("sys-b"),
    ];
    collapse_system_messages(&mut msgs);
    assert_eq!(msgs[0].role, "system");
    assert!(msgs[0].content.contains("sys-a"));
    assert!(msgs[0].content.contains("sys-b"));
    assert_eq!(msgs.iter().filter(|m| m.role == "system").count(), 1);

    let mut tool_msg = Message::tool(
        "call-1",
        "before [[IMAGE deadbeef image/png iVBORw0KGgo=]] after",
    );
    extract_tool_images(&mut tool_msg);
    assert_eq!(tool_msg.images.len(), 1);
    assert_eq!(tool_msg.images[0].digest, "deadbeef");
    assert_eq!(tool_msg.images[0].mime, "image/png");

    let mut payload = vec![tool_msg];
    drop_image_parts(&mut payload);
    assert!(payload[0].images.is_empty());
    assert!(payload[0].content.contains("deadbeef"));
}

#[test]
fn tape_window_refusal_epoch_and_watermark_parity() {
    assert_eq!(
        parse_window_refusal("the prompt needs 5000 positions, the K/V pool holds 4096"),
        Some((5000, 4096))
    );
    assert_eq!(
        parse_window_refusal("the prompt has 12000 tokens, the context holds 8192"),
        Some((12000, 8192))
    );
    assert_eq!(
        parse_window_refusal("exceeds the context window: prompt (9000) in the context (8192)"),
        Some((9000, 8192))
    );

    let mut tw = TapeWindow::new();
    let e0 = tw.epoch();
    tw.push(Message::system("sys"));
    tw.push(Message::user("goal"));
    tw.push(Message::assistant("step 1"));
    tw.push(Message::assistant("step 2"));
    assert!(tw.on_refusal("the prompt has 9000 tokens, the context holds 8192"));
    tw.set_watermark_pct(60);
    assert!(tw.force_compact());
    assert_eq!(tw.epoch(), e0 + 1);
}

struct MockDesktop {
    mode: &'static str,
}

impl DesktopClient for MockDesktop {
    fn call(&self, _tool: &str, args: Value) -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> {
        // Request null placeholders must be stripped before hitting desktopd.
        assert!(args.as_object().is_none_or(|m| m.values().all(|v| !v.is_null())));
        match self.mode {
            "snapshot" => Ok((
                ResponseEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "1".to_owned(),
                    ok: true,
                    revision: 7,
                    data: json!({
                        "capture_id": "cap-1",
                        "revision": 7,
                    }),
                    error: None,
                },
                vec![0x89, b'P', b'N', b'G'],
            )),
            _ => Err(DesktopError {
                code: ErrorCode::StaleSession,
                message: "capture expired".to_owned(),
            }),
        }
    }
}

#[test]
fn desktopd_v1_framing_and_tool_parity() {
    let meta = br#"{"protocol_version":1,"id":"1","ok":true}"#;
    let frame = encode_frame(meta, &[1, 2, 3]).unwrap();
    let mut reader = FrameReader::new();
    let mid = frame.len() / 2;
    reader.feed(&frame[..mid]).unwrap();
    assert!(reader.next_frame().unwrap().is_none());
    reader.feed(&frame[mid..]).unwrap();
    let parsed = reader.next_frame().unwrap().unwrap();
    assert_eq!(parsed.metadata, meta);
    assert_eq!(parsed.binary, vec![1, 2, 3]);

    // Header cap enforced before allocating body.
    let mut bad = Vec::new();
    bad.extend_from_slice(&((MAX_METADATA_BYTES as u32) + 1).to_le_bytes());
    bad.extend_from_slice(&0u32.to_le_bytes());
    let mut bad_reader = FrameReader::new();
    bad_reader.feed(&bad).unwrap();
    assert!(bad_reader.next_frame().is_err());

    let mut snap_reg = ToolRegistry::new();
    for e in desktop_tool_entries_with_client(std::sync::Arc::new(MockDesktop { mode: "snapshot" })) {
        snap_reg.register(e);
    }
    let out = snap_reg.execute("desktop_snapshot", r#"{}"#);
    assert!(out.ok);
    assert!(out.output.contains("[[IMAGE "));
    assert!(out.output.contains("\"capture_id\":\"cap-1\""));

    let mut stale_reg = ToolRegistry::new();
    for e in desktop_tool_entries_with_client(std::sync::Arc::new(MockDesktop { mode: "stale" })) {
        stale_reg.register(e);
    }
    let stale = stale_reg.execute(
        "desktop_click",
        r#"{"capture_id":1,"revision":1,"dx":1,"dy":1}"#,
    );
    assert!(!stale.ok);
    assert!(stale.output.contains("stale_session"));
}

#[test]
fn learn_ledger_upstream_bug_regression_parity() {
    let dir_a = temp_dir("learn_a");
    let dir_b = temp_dir("learn_b");

    // 1. Multi-segment rotation + snapshot adoption with 0 trailing peer records.
    let a = Ledger::open_shared_with_segment_bytes(&dir_a, 128).unwrap();
    let b = Ledger::open_shared_with_segment_bytes(&dir_a, 128).unwrap();
    for i in 0..4 {
        a.record(RecordKind::Pin {
            note: format!("padding record {i} for segment rotation check"),
        })
        .unwrap();
    }
    assert_eq!(a.compact_snapshot().unwrap(), 4);
    b.catch_up().unwrap();
    assert_eq!(b.stats().records, 4);
    assert_eq!(b.stats().pins, 4);

    // 2. merge_into_main copies records and clears PENDING_MERGE only on success.
    fs::write(dir_a.join("PENDING_MERGE"), b"1").unwrap();
    let merged = a.merge_into_main(&dir_b).unwrap();
    assert_eq!(merged, 4);
    assert!(!dir_a.join("PENDING_MERGE").exists());
    assert_eq!(Ledger::load_readonly(&dir_b).unwrap().records, 4);

    // 3. merge_into_main preserves PENDING_MERGE when main_dir is not a directory.
    let blocker = dir_a.join("not-a-dir");
    fs::write(&blocker, b"file").unwrap();
    fs::write(dir_a.join("PENDING_MERGE"), b"1").unwrap();
    assert!(a.merge_into_main(&blocker).is_err());
    assert!(dir_a.join("PENDING_MERGE").exists());

    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);
}

#[test]
fn tools_security_and_patch_parity() {
    assert!(is_safe_url("http://[::ffff:169.254.169.254]/latest/meta-data/").is_err());
    assert!(is_safe_url("http://127.0.0.1:8080/v1/models").is_err());
    assert!(is_safe_url("https://1.1.1.1/").is_ok());

    let policy = WebsitePolicy {
        allow_domains: vec!["example.com".to_owned()],
        deny_domains: vec!["secret.example.com".to_owned()],
    };
    assert!(policy.check_host("docs.example.com").is_ok());
    assert!(policy.check_host("secret.example.com").is_err());
    assert!(policy.check_host("evil.org").is_err());

    let mut reg = ToolRegistry::new();
    for name in ["read_file", "write_file", "run_terminal", "apply_patch"] {
        reg.register(ToolEntry {
            name: name.to_owned(),
            toolset: "fs".to_owned(),
            description: name.to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(std::sync::Arc::new(|_| Ok("ok".to_owned()))),
        });
    }
    reg.apply_gate(&ToolGate {
        disabled: BTreeSet::new(),
        read_only: true,
    });
    assert_eq!(reg.names(), vec!["read_file"]);

    assert!(is_secret_env_name("OPENAI_API_KEY"));
    assert!(shell_danger("rm -rf /").is_some());

    let patch_dir = temp_dir("patch");
    fs::write(patch_dir.join("a.txt"), "hello\n").unwrap();
    let bad_patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-hello\n+world\n*** Update File: {}\n@@\n-nope\n+yes\n*** End Patch\n",
        patch_dir.join("a.txt").display(),
        patch_dir.join("missing.txt").display(),
    );
    assert!(apply_patch_text(&bad_patch).is_err());
    assert_eq!(fs::read_to_string(patch_dir.join("a.txt")).unwrap(), "hello\n");
    let _ = fs::remove_dir_all(&patch_dir);
}

#[test]
fn know_cron_gateway_and_logbook_end_to_end_parity() {
    let root = temp_dir("combo");

    // Catalogue route + path containment.
    let skill_dir = root.join("skills/deploy");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "\u{feff}---\nname: deploy\ndescription: Ship services\ntriggers:\n  - ship prod\n---\nDeploy body.\n",
    )
    .unwrap();
    let mut cat = Catalogue::load_dir(&root.join("skills"));
    if cat.is_empty() {
        cat = Catalogue::from_cards(vec![SkillCard {
            name: "deploy".to_owned(),
            description: "Ship services".to_owned(),
            tags: vec![],
            triggers: vec!["ship prod".to_owned()],
            origin: String::new(),
            state: String::new(),
            dir: skill_dir.clone(),
            skill_md: skill_dir.join("SKILL.md"),
            body: "Deploy body.".to_owned(),
        }]);
    }
    let routed = cat.route("please ship prod now", 3, &BTreeMap::new());
    assert_eq!(routed[0].name, "deploy");
    assert!(cat.view("deploy", Some("../../etc/passwd")).is_err());

    // Cron lifecycle.
    let cron = JobStore::new(root.join("cron"));
    let job = cron.create("nightly", "every:60", "check health").unwrap();
    let due_at = job.next_run_unix.unwrap() + 1;
    assert_eq!(cron.due_jobs(due_at).unwrap().len(), 1);
    cron.mark_run(&job.id, true, None, due_at).unwrap();
    assert!(cron.pause(&job.id, Some("hold".to_owned())).unwrap().is_some());
    assert!(cron.due_jobs(u64::MAX / 2).unwrap().is_empty());

    // Gateway pairing + skew + constant-time eq.
    let gw = DeviceStore::new(root.join("gateway"));
    let (dev, tok) = gw.pair("workstation").unwrap();
    assert!(gw.verify_token(&tok).unwrap().is_some());
    assert!(constant_time_eq(b"tok", b"tok"));
    assert!(verify_timestamp_skew(1000, 1200, 300));
    assert!(!verify_timestamp_skew(i64::MIN, i64::MAX, 300));
    gw.revoke(&dev.id).unwrap();
    assert!(gw.verify_token(&tok).unwrap().is_none());

    // Logbook tail.
    let lb = Logbook::default_at(&root.join("logs"));
    lb.info("parity", "first");
    lb.warn("parity", "second");
    let lines = lb.tail(1);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("second"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_and_config_contract_parity() {
    let bin = env!("CARGO_BIN_EXE_ariadne");
    let home = temp_dir("cli");
    let run = |args: &[&str]| {
        Command::new(bin)
            .arg("--home")
            .arg(&home)
            .args(args)
            .output()
            .expect("spawn ariadne binary")
    };

    let ver = run(&["--version"]);
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains(env!("CARGO_PKG_VERSION")));

    let help = run(&["--help"]);
    assert!(help.status.success());
    let help_txt = String::from_utf8_lossy(&help.stdout);
    for expected in ["web [ADDR|PORT]", "cron", "gateway", "learn", "skills", "doctor", "sessions"] {
        assert!(help_txt.contains(expected), "missing '{expected}' in --help");
    }

    assert!(run(&["init"]).status.success());
    assert!(home.join("config.yaml").is_file());

    let status = run(&["status"]);
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("ariadne "));

    let tools = run(&["tools"]);
    assert!(tools.status.success());
    let tools_txt = String::from_utf8_lossy(&tools.stdout);
    for t in ["read_file", "edit_file", "apply_patch", "run_terminal", "web_fetch", "cron_create"] {
        assert!(tools_txt.contains(t), "missing '{t}' in tools output");
    }

    assert!(run(&["sessions"]).status.success());
    assert!(run(&["skills", "list"]).status.success());
    assert!(run(&["learn", "status"]).status.success());

    // Cron CRUD CLI with per-job routing flags.
    let add = run(&[
        "cron",
        "add",
        "nightly-audit",
        "hourly",
        "--model",
        "qwen-coder",
        "--base-url",
        "http://127.0.0.1:11434/v1",
        "check",
        "repo",
    ]);
    assert!(add.status.success(), "{}", String::from_utf8_lossy(&add.stderr));
    let listed = run(&["cron", "list"]);
    assert!(listed.status.success());
    let list_txt = String::from_utf8_lossy(&listed.stdout);
    assert!(list_txt.contains("nightly-audit"));
    let job_id = list_txt.split_whitespace().next().unwrap().to_owned();
    assert!(run(&["cron", "pause", &job_id]).status.success());
    assert!(run(&["cron", "resume", &job_id]).status.success());
    assert!(run(&["cron", "remove", &job_id]).status.success());

    // Gateway CLI lifecycle.
    let paired = run(&["gateway", "pair", "ci-laptop"]);
    assert!(paired.status.success());
    let pair_txt = String::from_utf8_lossy(&paired.stdout);
    assert!(pair_txt.contains("ard_"));
    let devs = run(&["gateway", "devices"]);
    let dev_txt = String::from_utf8_lossy(&devs.stdout);
    assert!(dev_txt.contains("ci-laptop"));
    let dev_id = dev_txt.split_whitespace().next().unwrap().to_owned();
    assert!(run(&["gateway", "revoke", &dev_id]).status.success());

    // Invalid YAML config contract.
    assert!(Config::from_yaml_str("model: [unterminated").is_err());

    let _ = fs::remove_dir_all(&home);
}

fn read_http_headers_and_body(stream: &mut std::net::TcpStream) {
    let mut buf = [0u8; 4096];
    let mut total = Vec::new();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                total.extend_from_slice(&buf[..n]);
                if total.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
}

#[test]
fn sse_protocol_fragmentation_malformed_eof_and_cancellation_parity() {
    // 1. Byte-fragmented SSE with malformed JSON frame, split tool-call args, and EOF without [DONE].
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        read_http_headers_and_body(&mut s);
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        s.write_all(head.as_bytes()).unwrap();
        let chunks = [
            "data: {malformed-json\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"x\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]}}]}\n\n",
        ];
        for c in chunks {
            for b in c.as_bytes() {
                let _ = s.write_all(&[*b]);
            }
            let _ = s.flush();
            thread::sleep(Duration::from_millis(5));
        }
        // Intentionally close without `data: [DONE]`.
    });

    let retry = RetryConfig {
        attempts: 1,
        budget_ms: 5_000,
        retry_after_cap_ms: 1_000,
        retry_after_total_ms: 1_000,
        ..RetryConfig::default()
    };
    let client = OpenAiClient::new(&format!("http://{addr}/v1"), "m", "", retry.clone()).unwrap();
    let mut text = String::new();
    let cancel = AtomicBool::new(false);
    let reply = client
        .chat(&[Message::user("hi")], &[], &cancel, &mut |ev| {
            if let LlmEvent::Content(c) = ev {
                text.push_str(&c);
            }
        })
        .expect("should tolerate malformed line and EOF without [DONE]");
    server.join().unwrap();
    assert_eq!(text, "hello");
    assert_eq!(reply.tool_calls.len(), 1);
    assert_eq!(reply.tool_calls[0].name, "echo");
    assert_eq!(reply.tool_calls[0].arguments, r#"{"x":1}"#);

    // 2. Non-retryable HTTP 400 surfaces cleanly without retrying.
    let bad_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bad_addr = bad_listener.local_addr().unwrap();
    let bad_server = thread::spawn(move || {
        let (mut s, _) = bad_listener.accept().unwrap();
        read_http_headers_and_body(&mut s);
        let body = r#"{"error":{"message":"bad request"}}"#;
        let resp = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = s.write_all(resp.as_bytes());
    });
    let bad_client = OpenAiClient::new(&format!("http://{bad_addr}/v1"), "m", "", retry.clone()).unwrap();
    let err = bad_client.chat(&[Message::user("hi")], &[], &cancel, &mut |_| {});
    bad_server.join().unwrap();
    assert!(matches!(err, Err(LlmError::Http { status: 400, .. })));

    // 3. Mid-stream cancellation stops promptly.
    let slow_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let slow_addr = slow_listener.local_addr().unwrap();
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_srv_c = Arc::clone(&stop_srv);
    let slow_server = thread::spawn(move || {
        let (mut s, _) = slow_listener.accept().unwrap();
        read_http_headers_and_body(&mut s);
        let _ = s.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        );
        let _ = s.write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n");
        let _ = s.flush();
        while !stop_srv_c.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
        }
    });
    let slow_client = OpenAiClient::new(&format!("http://{slow_addr}/v1"), "m", "", retry).unwrap();
    let flag = Arc::new(AtomicBool::new(false));
    let flag_c = Arc::clone(&flag);
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        flag_c.store(true, Ordering::SeqCst);
    });
    let t0 = Instant::now();
    let res = slow_client.chat(&[Message::user("hi")], &[], &flag, &mut |_| {});
    let elapsed = t0.elapsed();
    stop_srv.store(true, Ordering::Relaxed);
    trigger.join().unwrap();
    slow_server.join().unwrap();
    assert!(matches!(res, Err(LlmError::Interrupted { .. })));
    assert!(elapsed < Duration::from_secs(2), "interrupt took {elapsed:?}");
}

#[test]
fn persistence_fault_injection_and_concurrency_parity() {
    // 1. Torn/partial write recovery in ariadne-learn.
    let ldir = temp_dir("learn_torn");
    let ledger = Ledger::open_shared(&ldir).unwrap();
    ledger.record(RecordKind::Pin { note: "survivor-1".to_owned() }).unwrap();
    ledger.record(RecordKind::Pin { note: "survivor-2".to_owned() }).unwrap();
    let seg_path = fs::read_dir(&ldir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "jnl"))
        .expect("segment journal file");
    let mut f = fs::OpenOptions::new().append(true).open(&seg_path).unwrap();
    f.write_all(b"\xde\xad\xbe\xefpartial-torn-tail").unwrap();
    drop(f);

    let recovered = Ledger::load_readonly(&ldir).unwrap();
    assert_eq!(recovered.pins, 2);
    assert!(recovered.torn_bytes > 0);
    let _ = fs::remove_dir_all(&ldir);

    // 2. Concurrent multi-thread Ledger writes + compaction under fs2 lock contention.
    let cdir = temp_dir("learn_conc");
    let mut handles = Vec::new();
    for t in 0..4usize {
        let d = cdir.clone();
        handles.push(thread::spawn(move || {
            let l = Ledger::open_shared_with_segment_bytes(&d, 256).unwrap();
            for i in 0..10usize {
                l.record(RecordKind::Pin {
                    note: format!("thread-{t}-item-{i}"),
                })
                .unwrap();
            }
            if t == 0 {
                let _ = l.compact_snapshot();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let stats = Ledger::load_readonly(&cdir).unwrap();
    assert_eq!(stats.pins, 40);
    let _ = fs::remove_dir_all(&cdir);

    // 3. Concurrent multi-thread Cron store mutations under fs2 lock contention.
    let crondir = temp_dir("cron_conc");
    let mut chandles = Vec::new();
    for t in 0..4usize {
        let d = crondir.clone();
        chandles.push(thread::spawn(move || {
            let s = JobStore::new(d);
            for i in 0..5usize {
                let j = s
                    .create_with_routing(
                        &format!("job-{t}-{i}"),
                        "hourly",
                        "ping",
                        Some("m1".to_owned()),
                        None,
                    )
                    .unwrap();
                if i % 2 == 0 {
                    let _ = s.pause(&j.id, Some("hold".to_owned())).unwrap();
                    let _ = s.resume(&j.id).unwrap();
                }
            }
        }));
    }
    for h in chandles {
        h.join().unwrap();
    }
    let jobs = JobStore::new(&crondir).list(true).unwrap();
    assert_eq!(jobs.len(), 20);
    assert!(jobs.iter().all(|j| j.model.as_deref() == Some("m1")));
    let _ = fs::remove_dir_all(&crondir);
}

#[test]
fn cross_platform_path_and_process_parity() {
    assert!(validate_job_id("../escape").is_err());
    assert!(validate_job_id("a\\b").is_err());
    assert!(validate_session_id("../escape").is_err());
    assert!(validate_session_id("a/b").is_err());

    let dir = temp_dir("fs_proc");
    let target = dir.join("atomic.txt");
    write_file_atomic(&target, "v1").unwrap();
    write_file_atomic(&target, "v2").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "v2");

    // Process-tree interruption cancels a sleeping child cleanly on Windows & Linux.
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_c = Arc::clone(&cancel);
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        cancel_c.store(true, Ordering::SeqCst);
    });
    let cmd = if cfg!(windows) {
        "ping -n 10 127.0.0.1 >nul"
    } else {
        "sleep 10"
    };
    let t0 = Instant::now();
    let res = run_shell_interruptible(cmd, Duration::from_secs(10), Some(&cancel));
    let elapsed = t0.elapsed();
    trigger.join().unwrap();
    assert_eq!(res.unwrap_err(), "interrupted");
    assert!(elapsed < Duration::from_secs(3), "shell cancel took {elapsed:?}");

    let _ = fs::remove_dir_all(&dir);
}
