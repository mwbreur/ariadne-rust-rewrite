//! Issue #39 (Wave 8.1): sandbox-aware ordinary shell execution.
//!
//! These tests drive the real `shell_tool_entries_sandboxed` handlers — the same
//! entries the TUI registers for `run_terminal` — end to end, including background
//! jobs through the shared `JobManager` launcher. Kernel-dependent isolation itself
//! is covered by the enforcement suite in `adversarial.rs`; here the focus is the
//! wiring contract: fail-closed refusals on every path, honest reporting of what was
//! enforced, and an untouched default when no launcher is configured.

use std::sync::Arc;

use ariadne_exec::{ExecutionProfile, ShellSandboxLauncher, platform_refusal_reason, sandbox_policy_from_grants};
use ariadne_tools::{EnforcementCollector, SandboxLauncher, ToolEntry, shell_tool_entries, shell_tool_entries_sandboxed};
use serde_json::{Value, json};

/// A launcher that refuses every spawn — the fail-closed contract made observable.
struct RefusingLauncher;

impl SandboxLauncher for RefusingLauncher {
    fn prepare(
        &self,
        _cmd: &mut std::process::Command,
    ) -> Result<Box<dyn EnforcementCollector>, String> {
        Err("test refusal".to_owned())
    }
}

fn call(entries: &[ToolEntry], name: &str, args: Value) -> Result<String, String> {
    let entry = entries
        .iter()
        .find(|e| e.name == name)
        .unwrap_or_else(|| panic!("tool entry '{name}' must be registered"));
    let handler = entry.handler.clone().expect("handler present");
    handler(&args)
}

fn policy_for(profile: ExecutionProfile) -> ariadne_exec::SandboxPolicy {
    sandbox_policy_from_grants(&[], std::path::Path::new("."), profile)
}

#[test]
fn failing_launcher_refuses_foreground_and_background_fail_closed() {
    let entries = shell_tool_entries_sandboxed(None, Some(Arc::new(RefusingLauncher)));

    let fg = call(&entries, "run_terminal", json!({"cmd": "echo should-not-run"}));
    match fg {
        Ok(out) => panic!("foreground spawn must be refused fail-closed, got: {out}"),
        Err(e) => assert!(
            e.contains("refused") && e.contains("test refusal"),
            "unexpected refusal: {e}"
        ),
    }

    let bg = call(
        &entries,
        "run_terminal",
        json!({"cmd": "echo should-not-run", "background": true}),
    );
    match bg {
        Ok(out) => panic!("background spawn must be refused fail-closed, got: {out}"),
        Err(e) => assert!(
            e.contains("refused") && e.contains("test refusal"),
            "unexpected refusal: {e}"
        ),
    }

    // No job was created: the job tool reports an honestly empty ledger.
    let listed = call(&entries, "job", json!({"action": "list"})).expect("list works");
    let v: Value = serde_json::from_str(&listed).expect("json");
    assert_eq!(
        v["jobs"].as_array().map(Vec::len),
        Some(0),
        "no background job may exist after refusals: {listed}"
    );
}

#[test]
fn full_profile_launcher_runs_and_reports_passthrough() {
    let launcher = ShellSandboxLauncher::new(policy_for(ExecutionProfile::Full))
        .expect("Full profile is never refused — it is the explicit passthrough");
    let entries = shell_tool_entries_sandboxed(None, Some(Arc::new(launcher)));

    let out = call(&entries, "run_terminal", json!({"cmd": "echo launcher-probe"})).expect("runs");
    let v: Value = serde_json::from_str(&out).expect("json result");
    assert_eq!(v["exit_code"], json!(0));
    assert!(
        v["stdout"].as_str().unwrap_or("").contains("launcher-probe"),
        "stdout: {}",
        v["stdout"]
    );
    // The enforcement summary states the truth: nothing was isolated, by configuration.
    assert_eq!(
        v["sandbox"].as_str(),
        Some("full profile — isolation not applied (by configuration)")
    );
}

#[test]
fn background_job_under_launcher_completes_and_reports_enforcement() {
    let launcher = ShellSandboxLauncher::new(policy_for(ExecutionProfile::Full)).expect("Full ok");
    let entries = shell_tool_entries_sandboxed(None, Some(Arc::new(launcher)));

    let started = call(
        &entries,
        "run_terminal",
        json!({"cmd": "echo bg-probe", "background": true}),
    )
    .expect("background start");
    let v: Value = serde_json::from_str(&started).expect("json");
    let job_id = v["job_id"].as_str().expect("job_id present").to_owned();

    // Poll until the job finishes (bounded — never hang the suite).
    let mut last = Value::Null;
    for _ in 0..200 {
        let out = call(
            &entries,
            "job",
            json!({"action": "output", "job_id": job_id}),
        )
        .expect("job output");
        last = serde_json::from_str(&out).expect("json");
        if last["running"].as_bool() == Some(false) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    assert_eq!(last["running"], json!(false), "job must finish: {last}");
    assert_eq!(last["exit_code"], json!(0), "job exit code: {last}");
    assert!(
        last["stdout"].as_str().unwrap_or("").contains("bg-probe"),
        "job stdout: {}",
        last["stdout"]
    );
    // The sandbox key rides along on every job result — enforcement is reported,
    // never silently omitted.
    assert!(last.get("sandbox").is_some(), "job result must report sandbox: {last}");
}

#[test]
fn refusal_reason_matrix_is_pure_and_total() {
    // Full is the explicit passthrough on every platform and architecture.
    assert!(platform_refusal_reason(ExecutionProfile::Full).is_none());

    #[cfg(not(target_os = "linux"))]
    {
        for profile in [ExecutionProfile::Restricted, ExecutionProfile::Sandboxed] {
            let reason = platform_refusal_reason(profile)
                .unwrap_or_else(|| panic!("{profile:?} must be refused off-linux"));
            assert!(
                reason.contains("sandbox unavailable"),
                "unexpected reason for {profile:?}: {reason}"
            );
        }
        // Construction refuses closed before any command runs (#42 pattern).
        // (match, not expect_err: that would demand ShellSandboxLauncher: Debug —
        // exactly the kind of error that only surfaces on the Windows CI job.)
        let err = match ShellSandboxLauncher::new(policy_for(ExecutionProfile::Restricted)) {
            Ok(_) => panic!("restricted profile must refuse at construction off-linux"),
            Err(e) => e,
        };
        assert!(err.contains("sandbox unavailable"), "unexpected: {err}");
    }
}

#[test]
fn entries_without_launcher_keep_documented_behavior() {
    // Regression guard: the default path (no launcher configured) is byte-for-byte
    // the historical behavior — no sandbox key, commands run as before.
    let entries = shell_tool_entries();
    let out = call(&entries, "run_terminal", json!({"cmd": "echo plain-probe"})).expect("runs");
    let v: Value = serde_json::from_str(&out).expect("json result");
    assert_eq!(v["exit_code"], json!(0));
    assert!(
        v["stdout"].as_str().unwrap_or("").contains("plain-probe"),
        "stdout: {}",
        v["stdout"]
    );
    assert!(v.get("sandbox").is_none(), "no launcher => no sandbox key");
}