//! Independent post-execution commit gate (Wave 7, issue #31).
//!
//! A node that mutates state is *not* trusted merely because its tool handler
//! returned `ok`. [`commit_gate`] drives every successful mutating node through
//! the durable state chain `Verifying -> Verified -> Committed` (or terminates
//! it at `NodeFailed` when an independent check reports `CheckFailed`), using
//! pluggable build / test / invariant adapters that re-examine the workspace
//! instead of believing the node's own output.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::graph::{ExecutionNode, OperationOutcome};
use crate::journal::{Durability, Journal, JournalEntryKind};

/// One independent verification adapter run by the commit gate.
///
/// All adapters are plain data (no closures) so gates can be cloned, compared
/// and serialized. Adapters run in order; the first failing one names the
/// `CheckFailed` reason while every adapter still runs so the report is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum VerifyAdapter {
    /// Run a build command in the workspace; non-zero exit fails the gate.
    Build { command: String },
    /// Run a test command in the workspace; non-zero exit fails the gate.
    Test { command: String },
    /// Pure filesystem invariants resolved against the workspace.
    Invariant {
        #[serde(default)]
        must_exist: Vec<PathBuf>,
        #[serde(default)]
        must_not_exist: Vec<PathBuf>,
    },
}

impl VerifyAdapter {
    pub fn name(&self) -> String {
        match self {
            Self::Build { .. } => "build".to_owned(),
            Self::Test { .. } => "test".to_owned(),
            Self::Invariant { .. } => "invariant".to_owned(),
        }
    }
}

/// Everything an adapter may inspect about the node being committed.
pub struct GateContext<'a> {
    pub workspace: &'a Path,
    pub node: &'a ExecutionNode,
    pub outcome: &'a OperationOutcome,
}

/// Result of running one adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCheckReport {
    pub adapter: String,
    pub passed: bool,
    pub reason: Option<String>,
    pub duration_ms: u64,
}

/// Lifecycle state of the commit gate for a single node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    /// Adapters are running; journaled as `node_verifying`.
    Verifying,
    /// All adapters passed; journaled as `node_verified`.
    Verified,
    /// The verified result was committed to the graph; journaled as `node_committed`.
    Committed,
    /// An adapter reported `CheckFailed`; journaled as `node_check_failed`.
    NodeFailed,
}

/// Outcome of [`commit_gate`] for one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitGateResult {
    pub state: GateState,
    pub checks: Vec<GateCheckReport>,
    pub duration_ms: u64,
}

impl CommitGateResult {
    /// First failing check reason, if any.
    pub fn failure_reason(&self) -> Option<&str> {
        self.checks
            .iter()
            .find(|c| !c.passed)
            .and_then(|c| c.reason.as_deref())
    }
}

/// Run every adapter against the context, independently of the node's own claim.
fn run_adapter(adapter: &VerifyAdapter, ctx: &GateContext<'_>) -> GateCheckReport {
    let start = Instant::now();
    let verdict = match adapter {
        VerifyAdapter::Build { command } => run_shell_check(command, ctx),
        VerifyAdapter::Test { command } => run_shell_check(command, ctx),
        VerifyAdapter::Invariant {
            must_exist,
            must_not_exist,
        } => check_invariants(must_exist, must_not_exist, ctx.workspace),
    };
    GateCheckReport {
        adapter: adapter.name(),
        passed: verdict.is_ok(),
        reason: verdict.err(),
        duration_ms: start.elapsed().as_millis() as u64,
    }
}

fn resolve(path: &Path, workspace: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}

fn check_invariants(
    must_exist: &[PathBuf],
    must_not_exist: &[PathBuf],
    workspace: &Path,
) -> Result<(), String> {
    for p in must_exist {
        if !resolve(p, workspace).exists() {
            return Err(format!("required path missing: {}", p.display()));
        }
    }
    for p in must_not_exist {
        if resolve(p, workspace).exists() {
            return Err(format!("forbidden path present: {}", p.display()));
        }
    }
    Ok(())
}

/// Run a build/test command through the platform shell and capture the outcome.
fn run_shell_check(command: &str, ctx: &GateContext<'_>) -> Result<(), String> {
    if command.trim().is_empty() {
        return Err("empty check command".to_owned());
    }
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(command);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    cmd.current_dir(ctx.workspace);
    let out = cmd
        .output()
        .map_err(|e| format!("check command failed to run: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let code = out
        .status
        .code()
        .map_or_else(|| "signal".to_owned(), |c| c.to_string());
    let mut tail = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if tail.is_empty() {
        tail = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    }
    if tail.chars().count() > 400 {
        let cut: String = tail.chars().take(400).collect();
        tail = format!("{cut}…");
    }
    Err(format!("exit {code}: {tail}"))
}

/// Drive one node through `Verifying -> Verified -> Committed` (or `NodeFailed`).
///
/// Journaled entry sequence on success: `node_verifying`, `node_verified`,
/// `node_committed`. On the first failing adapter: `node_verifying`,
/// `node_check_failed`. Callers decide what a `NodeFailed` state means for the
/// batch (the scheduler downgrades the outcome to `Failed`).
pub fn commit_gate(
    adapters: &[VerifyAdapter],
    ctx: &GateContext<'_>,
    mut journal: Option<&mut Journal>,
    task_id: &str,
) -> CommitGateResult {
    let start = Instant::now();
    if let Some(j) = journal.as_deref_mut() {
        let _ = j.append(
            task_id,
            JournalEntryKind::NodeVerifying {
                node_id: ctx.node.id.clone(),
            },
            Durability::Buffered,
        );
    }

    let mut checks = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        checks.push(run_adapter(adapter, ctx));
    }

    let duration_ms = start.elapsed().as_millis() as u64;
    let failed = checks.iter().find(|c| !c.passed);
    if let Some(fail) = failed {
        if let Some(j) = journal.as_deref_mut() {
            let _ = j.append(
                task_id,
                JournalEntryKind::NodeCheckFailed {
                    node_id: ctx.node.id.clone(),
                    adapter: fail.adapter.clone(),
                    reason: fail
                        .reason
                        .clone()
                        .unwrap_or_else(|| "check failed".to_owned()),
                },
                Durability::Buffered,
            );
        }
        return CommitGateResult {
            state: GateState::NodeFailed,
            checks,
            duration_ms,
        };
    }

    if let Some(j) = journal {
        let _ = j.append(
            task_id,
            JournalEntryKind::NodeVerified {
                node_id: ctx.node.id.clone(),
                adapters_passed: checks.len(),
                duration_ms,
            },
            Durability::Buffered,
        );
        let _ = j.append(
            task_id,
            JournalEntryKind::NodeCommitted {
                node_id: ctx.node.id.clone(),
            },
            Durability::Buffered,
        );
    }
    CommitGateResult {
        state: if checks.is_empty() {
            GateState::Verified
        } else {
            GateState::Committed
        },
        checks,
        duration_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::OperationStatus;
    use crate::journal::{Journal, RecoveryStatus};
    use ariadne_tools::contract::builtin_contract;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-exec-verifier-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    struct TestFixtures {
        node: ExecutionNode,
        outcome: OperationOutcome,
    }

    fn test_fixtures() -> TestFixtures {
        let contract = builtin_contract("write_file");
        let args = json!({"path": "out.txt", "content": "x"});
        let scope = ariadne_tools::contract::resolve_scope(&contract, "write_file", "fs", &args);
        TestFixtures {
            node: ExecutionNode {
                id: "n0".to_owned(),
                call_index: 0,
                tool: "write_file".to_owned(),
                toolset: "fs".to_owned(),
                raw_args: String::new(),
                args,
                contract,
                scope,
            },
            outcome: OperationOutcome {
                node_id: "n0".to_owned(),
                tool: "write_file".to_owned(),
                status: OperationStatus::Succeeded,
                output: "wrote out.txt".to_owned(),
                duration_ms: 1,
                artifact_hash: None,
                contract: builtin_contract("write_file"),
            },
        }
    }

    fn test_context<'a>(ws: &'a Path, f: &'a TestFixtures) -> GateContext<'a> {
        GateContext {
            workspace: ws,
            node: &f.node,
            outcome: &f.outcome,
        }
    }

    #[test]
    fn invariant_adapter_passes_and_fails_on_workspace_state() {
        let ws = temp_dir("inv");
        std::fs::write(ws.join("present.txt"), "x").unwrap();
        let fixtures = test_fixtures();
        let ctx = test_context(&ws, &fixtures);

        let ok = run_adapter(
            &VerifyAdapter::Invariant {
                must_exist: vec![PathBuf::from("present.txt")],
                must_not_exist: vec![PathBuf::from("absent.txt")],
            },
            &ctx,
        );
        assert!(ok.passed);

        let bad = run_adapter(
            &VerifyAdapter::Invariant {
                must_exist: vec![PathBuf::from("missing.txt")],
                must_not_exist: Vec::new(),
            },
            &ctx,
        );
        assert!(!bad.passed);
        assert!(bad.reason.unwrap().contains("missing.txt"));

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn commit_gate_drives_verifying_verified_committed_in_the_wal() {
        let ws = temp_dir("gate-ok");
        let jdir = temp_dir("gate-ok-jnl");
        std::fs::write(ws.join("artifact.txt"), "done").unwrap();
        let fixtures = test_fixtures();
        let ctx = test_context(&ws, &fixtures);
        let mut journal = Journal::open(&jdir).unwrap();

        let res = commit_gate(
            &[VerifyAdapter::Invariant {
                must_exist: vec![PathBuf::from("artifact.txt")],
                must_not_exist: Vec::new(),
            }],
            &ctx,
            Some(&mut journal),
            "task-gate",
        );
        assert_eq!(res.state, GateState::Committed);
        drop(journal);

        let rep = Journal::verify_and_recover(&jdir).unwrap();
        assert!(matches!(rep.status, RecoveryStatus::Clean));
        // Batch-free gate writes: verifying + verified + committed = 3 records.
        assert_eq!(rep.records, 3);

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&jdir);
    }

    #[test]
    fn commit_gate_fails_closed_on_check_failed() {
        let ws = temp_dir("gate-bad");
        let jdir = temp_dir("gate-bad-jnl");
        let fixtures = test_fixtures();
        let ctx = test_context(&ws, &fixtures);
        let mut journal = Journal::open(&jdir).unwrap();

        let res = commit_gate(
            &[VerifyAdapter::Invariant {
                must_exist: vec![PathBuf::from("never-written.txt")],
                must_not_exist: Vec::new(),
            }],
            &ctx,
            Some(&mut journal),
            "task-gate",
        );
        assert_eq!(res.state, GateState::NodeFailed);
        assert!(res.failure_reason().unwrap().contains("never-written.txt"));
        drop(journal);

        let rep = Journal::verify_and_recover(&jdir).unwrap();
        assert!(matches!(rep.status, RecoveryStatus::Clean));
        assert_eq!(rep.records, 2); // verifying + check_failed

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&jdir);
    }

    #[cfg(unix)]
    #[test]
    fn build_and_test_adapters_run_real_commands() {
        let ws = temp_dir("gate-cmd");
        let fixtures = test_fixtures();
        let ctx = test_context(&ws, &fixtures);
        let ok = run_adapter(
            &VerifyAdapter::Build {
                command: "true".to_owned(),
            },
            &ctx,
        );
        assert!(ok.passed, "{:?}", ok.reason);
        let bad = run_adapter(
            &VerifyAdapter::Test {
                command: "exit 3".to_owned(),
            },
            &ctx,
        );
        assert!(!bad.passed);
        assert!(bad.reason.unwrap().contains("exit 3"));
        let _ = std::fs::remove_dir_all(&ws);
    }
}
