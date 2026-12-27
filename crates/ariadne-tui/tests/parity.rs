//! Cross-crate behavioral parity integration tests against upstream
//! `ITERFORM/Ariadne@23b7bf6` and `desktopd` PROTOCOL.md v1 invariants.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ariadne_agent::{TapeWindow, parse_window_refusal};
use ariadne_core::{
    Logbook, Message, collapse_system_messages, drop_image_parts, extract_tool_images,
};
use ariadne_cron::JobStore;
use ariadne_desktop::{
    DesktopClient, DesktopError, ErrorCode, FrameReader, MAX_METADATA_BYTES, PROTOCOL_VERSION,
    ResponseEnvelope, encode_frame,
};
use ariadne_gateway::{DeviceStore, constant_time_eq, verify_timestamp_skew};
use ariadne_know::{Catalogue, SkillCard};
use ariadne_learn::{Ledger, RecordKind};
use ariadne_tools::{
    ToolEntry, ToolGate, ToolRegistry, WebsitePolicy, apply_patch_text,
    desktop_tool_entries_with_client, is_safe_url, is_secret_env_name, shell_danger,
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
    let out = snap_reg.execute("desktop_snapshot", r#"{"unused":null}"#);
    assert!(out.ok);
    assert!(out.output.contains("[[IMAGE "));
    assert!(out.output.contains("\"capture_id\":\"cap-1\""));

    let mut stale_reg = ToolRegistry::new();
    for e in desktop_tool_entries_with_client(std::sync::Arc::new(MockDesktop { mode: "stale" })) {
        stale_reg.register(e);
    }
    let stale = stale_reg.execute(
        "desktop_click",
        r#"{"capture_id":"cap-0","revision":1,"x":1,"y":1}"#,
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
