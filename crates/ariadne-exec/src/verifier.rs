//! Independent post-execution commit gate (Wave 7, issue #31; hardened Wave 8.1,
//! issues #41 and #43).
//!
//! A node that mutates state is *not* trusted merely because its tool handler
//! returned `ok`. [`commit_gate`] drives every successful mutating node through
//! the durable state chain `Verifying -> Verified -> Committed` (or terminates
//! it at `NodeFailed` when an independent check reports `CheckFailed`), using
//! pluggable build / test / invariant adapters that re-examine the workspace
//! instead of believing the node's own output.
//!
//! ## Journal durability semantics (issue #41)
//!
//! Every journal transition is append-only WAL, but not every transition carries
//! the same weight:
//!
//! - **Advisory** — `node_verifying`, `node_check_failed` (`Durability::Buffered`).
//!   These narrate the gate's progress; losing one does not change the verdict.
//!   An append failure is recorded in [`CommitGateResult::journal_errors`] and
//!   never silently dropped, but it does not alter the gate outcome.
//! - **Required** — `node_verified`, `node_committed` (`Durability::Sync`).
//!   These are the durability boundary: a node may only be reported as verified
//!   or committed if those records *survive*. If a required append fails, the
//!   gate returns [`GateState::JournalFailed`] and never claims success; the
//!   scheduler downgrades the outcome like any other failure. A crash between
//!   `node_verified` and `node_committed` recovers as an intact prefix with no
//!   committed record — the node is uncommitted by construction.
//!
//! ## Shell-check bounds (issue #43)
//!
//! Build/test adapters run through a bounded runner, never unbounded
//! [`std::process::Command::output`]:
//!
//! - **Real-time timeout** with a conservative default
//!   ([`CHECK_TIMEOUT_DEFAULT_SECS`]) and a hard cap
//!   ([`CHECK_TIMEOUT_HARD_CAP_SECS`]); exceeding either is clamped. On deadline
//!   the whole child *process group* is SIGKILLed (children spawned with
//!   `process_group(0)` / `CREATE_NEW_PROCESS_GROUP`), so no grandchild survives.
//! - **Bounded output** per stream: default [`CHECK_OUTPUT_DEFAULT_BYTES`], hard
//!   cap [`CHECK_OUTPUT_HARD_CAP_BYTES`]. Past the cap bytes are drained and
//!   discarded (so the child can never block on a full pipe) but flagged as
//!   truncated in the failure reason.
//! - **Cancellation**: any `Arc<AtomicBool>` in [`GateContext::cancels`] is polled
//!   during the wait; a set flag kills the process group and reports
//!   `cancelled:` — distinct from `timed out:` and real check failures.
//! - **Secret filtering**: the child environment is rebuilt through
//!   `ariadne_tools::hygiene::filtered_child_env`, the same secret-name filter
//!   the ordinary shell tool uses, so gate commands never see `*KEY*`/`*TOKEN*`/
//!   `*SECRET*` variables.
//!
//! Failure reasons carry canonical prefixes — `timed out:`, `cancelled:`,
//! `exit <code>:`, `empty check command`, `check command failed to run:` — so
//! callers and tests can distinguish timeouts, cancellations and real failures.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::graph::{ExecutionNode, OperationOutcome};
use crate::journal::{Durability, Journal, JournalEntryKind};

/// Default real-time budget for one build/test adapter command.
pub const CHECK_TIMEOUT_DEFAULT_SECS: u64 = 120;
/// Hard cap on the per-command timeout, whatever the configuration asks for.
pub const CHECK_TIMEOUT_HARD_CAP_SECS: u64 = 3600;
/// Default per-stream output budget before bytes are drained-and-discarded.
pub const CHECK_OUTPUT_DEFAULT_BYTES: u64 = 1 << 20;
/// Hard cap on the per-stream output budget.
pub const CHECK_OUTPUT_HARD_CAP_BYTES: u64 = 64 << 20;

/// One independent verification adapter run by the commit gate.
///
/// All adapters are plain data (no closures) so gates can be cloned, compared
/// and serialized. Adapters run in order; the first failing one names the
/// `CheckFailed` reason while every adapter still runs so the report is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum VerifyAdapter {
    /// Run a build command in the workspace; non-zero exit fails the gate.
    Build {
        command: String,
        /// Real-time budget in seconds; `None` uses [`CHECK_TIMEOUT_DEFAULT_SECS`].
        /// Values are clamped to [`CHECK_TIMEOUT_HARD_CAP_SECS`].
        #[serde(default)]
        timeout_secs: Option<u64>,
        /// Per-stream output cap in bytes; `None` uses
        /// [`CHECK_OUTPUT_DEFAULT_BYTES`], clamped to [`CHECK_OUTPUT_HARD_CAP_BYTES`].
        #[serde(default)]
        max_output_bytes: Option<u64>,
    },
    /// Run a test command in the workspace; non-zero exit fails the gate.
    Test {
        command: String,
        #[serde(default)]
        timeout_secs: Option<u64>,
        #[serde(default)]
        max_output_bytes: Option<u64>,
    },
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

    /// Effective (clamped) timeout and output cap for shell adapters.
    fn shell_limits(&self) -> Option<(u64, u64)> {
        match self {
            Self::Build {
                timeout_secs,
                max_output_bytes,
                ..
            }
            | Self::Test {
                timeout_secs,
                max_output_bytes,
                ..
            } => Some((
                timeout_secs
                    .unwrap_or(CHECK_TIMEOUT_DEFAULT_SECS)
                    .clamp(1, CHECK_TIMEOUT_HARD_CAP_SECS),
                max_output_bytes
                    .unwrap_or(CHECK_OUTPUT_DEFAULT_BYTES)
                    .clamp(1024, CHECK_OUTPUT_HARD_CAP_BYTES),
            )),
            Self::Invariant { .. } => None,
        }
    }
}

/// Issue #40: map validated configuration entries (loaded and rejected at parse time
/// by `FabricGateAdapterConfig::validate`) to exec adapters. The mapping is total: a
/// kind outside the known set — only reachable from hand-built configs — becomes an
/// invariant with no path rules, which fails closed as a gate check instead of being
/// silently skipped. Zero-valued limits become `None` (adapter defaults).
pub fn gate_adapters_from_config(
    list: &[ariadne_core::FabricGateAdapterConfig],
) -> Vec<VerifyAdapter> {
    list.iter()
        .map(|a| {
            let timeout_secs = (a.timeout_secs > 0).then_some(a.timeout_secs);
            let max_output_bytes = (a.max_output_bytes > 0).then_some(a.max_output_bytes);
            match a.kind.trim() {
                "build" => VerifyAdapter::Build {
                    command: a.command.clone(),
                    timeout_secs,
                    max_output_bytes,
                },
                "test" => VerifyAdapter::Test {
                    command: a.command.clone(),
                    timeout_secs,
                    max_output_bytes,
                },
                _ => VerifyAdapter::Invariant {
                    must_exist: a.must_exist.iter().map(PathBuf::from).collect(),
                    must_not_exist: a.must_not_exist.iter().map(PathBuf::from).collect(),
                },
            }
        })
        .collect()
}

/// Everything an adapter may inspect about the node being committed.
pub struct GateContext<'a> {
    pub workspace: &'a Path,
    pub node: &'a ExecutionNode,
    pub outcome: &'a OperationOutcome,
    /// External cancellation flags (the scheduler's `external_cancels`). A set
    /// flag kills the running check command's process group and is reported as
    /// `cancelled:` rather than a timeout or a real failure.
    pub cancels: Vec<Arc<AtomicBool>>,
}

/// Result of running one adapter. `reason` carries a canonical prefix
/// (`timed out:`, `cancelled:`, `exit <code>:` …) distinguishing the verdict.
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
    /// Adapters are running; journaled as `node_verifying` (advisory).
    Verifying,
    /// All adapters passed; journaled as `node_verified` (required).
    Verified,
    /// The verified result was committed to the graph; journaled as
    /// `node_committed` (required).
    Committed,
    /// An adapter reported `CheckFailed`; journaled as `node_check_failed`.
    NodeFailed,
    /// All adapters passed but a *required* journal transition could not be
    /// written. The gate refuses to claim success: the node is neither verified
    /// nor committed (issue #41). Details live in [`CommitGateResult::journal_errors`].
    JournalFailed,
}

/// Outcome of [`commit_gate`] for one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitGateResult {
    pub state: GateState,
    pub checks: Vec<GateCheckReport>,
    pub duration_ms: u64,
    /// Every journal append that failed during this gate — advisory *and*
    /// required transitions. Never empty when a transition could not be
    /// journaled; [`GateState::JournalFailed`] means at least one entry here is
    /// a required transition.
    pub journal_errors: Vec<String>,
}

impl CommitGateResult {
    /// First failing check reason, if any.
    pub fn failure_reason(&self) -> Option<&str> {
        self.checks
            .iter()
            .find(|c| !c.passed)
            .and_then(|c| c.reason.as_deref())
    }

    /// Why the gate did not succeed: first failing check, else first journal
    /// error. What the scheduler surfaces when demoting the outcome.
    pub fn report_reason(&self) -> Option<&str> {
        self.failure_reason()
            .or_else(|| self.journal_errors.first().map(String::as_str))
    }
}

/// Run every adapter against the context, independently of the node's own claim.
fn run_adapter(adapter: &VerifyAdapter, ctx: &GateContext<'_>) -> GateCheckReport {
    let start = Instant::now();
    let verdict = match adapter {
        VerifyAdapter::Build { command, .. } => {
            let (timeout, cap) = adapter.shell_limits().expect("build has limits");
            run_shell_check(command, ctx, timeout, cap)
        }
        VerifyAdapter::Test { command, .. } => {
            let (timeout, cap) = adapter.shell_limits().expect("test has limits");
            run_shell_check(command, ctx, timeout, cap)
        }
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

/// SIGKILL the child's whole process group. Unix children are spawned with
/// `process_group(0)` (group leader = child), so the negative pid addresses
/// every member; on Windows `CREATE_NEW_PROCESS_GROUP` + `taskkill /T /F` does
/// the same for the tree.
#[cfg(all(unix, target_os = "linux"))]
fn kill_tree(pid: u32) {
    // libc is a linux-gated dependency of this crate; pid_t is c_int.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
}

/// Best-effort group kill for non-Linux unix (macOS/BSD): no libc dep there, so
/// go through `/bin/kill` with a negative pgid. Rare path; documented honestly.
#[cfg(all(unix, not(target_os = "linux")))]
fn kill_tree(pid: u32) {
    let _ = Command::new("/bin/kill")
        .args(["-9", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Accumulates child output up to a byte cap. Past the cap, bytes are still
/// consumed (so the child never blocks on a full pipe) but dropped and flagged.
struct CappedOutput {
    bytes: Vec<u8>,
    cap: usize,
    truncated: bool,
}

impl CappedOutput {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cap,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let room = self.cap.saturating_sub(self.bytes.len());
        if room == 0 {
            self.truncated = true;
            return;
        }
        let take = room.min(chunk.len());
        self.bytes.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            self.truncated = true;
        }
    }
}

fn spawn_reader<R>(mut reader: R, sink: Arc<Mutex<CappedOutput>>) -> std::thread::JoinHandle<()>
where
    R: std::io::Read + Send + 'static,
{
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        // Each reader owns a distinct sink, so the lock is only ever held by one
        // thread; locking per chunk keeps hold times bounded.
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => sink.lock().expect("capped output mutex poisoned").push(&buf[..n]),
            }
        }
    })
}

/// Run a build/test command through the platform shell with timeout, output cap,
/// process-group kill, cancellation and secret-filtered environment. Returns
/// `Err` with a canonically prefixed reason; `Ok(())` only on a real clean exit.
fn run_shell_check(
    command: &str,
    ctx: &GateContext<'_>,
    timeout_secs: u64,
    max_output_bytes: u64,
) -> Result<(), String> {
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
    // Same secret filter the ordinary shell tool applies: secrets never reach
    // the check command's environment (issue #43).
    cmd.env_clear();
    for (k, v) in ariadne_tools::hygiene::filtered_child_env(&[]) {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Group leader = child, so kill_tree can address the whole tree.
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200; // wincon.h
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("check command failed to run: {e}"))?;
    let pid = child.id();

    let cap = max_output_bytes as usize;
    let out_sink = Arc::new(Mutex::new(CappedOutput::new(cap)));
    let err_sink = Arc::new(Mutex::new(CappedOutput::new(cap)));
    let out_reader = child.stdout.take().expect("stdout was piped");
    let err_reader = child.stderr.take().expect("stderr was piped");
    let out_handle = spawn_reader(out_reader, out_sink.clone());
    let err_handle = spawn_reader(err_reader, err_sink.clone());

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut timed_out = false;
    let mut cancelled = false;
    let mut exit_status = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                exit_status = Some(st);
                break;
            }
            Ok(None) => {}
            Err(e) => {
                kill_tree(pid);
                let _ = child.wait();
                return Err(format!("check command wait failed: {e}"));
            }
        }
        if ctx.cancels.iter().any(|c| c.load(Ordering::Relaxed)) {
            kill_tree(pid);
            let _ = child.wait();
            cancelled = true;
            break;
        }
        if Instant::now() >= deadline {
            kill_tree(pid);
            let _ = child.wait();
            timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Readers end at pipe EOF once the (group-)killed children are gone.
    let _ = out_handle.join();
    let _ = err_handle.join();

    if cancelled {
        return Err(format!(
            "cancelled: check command process group {pid} killed by operator"
        ));
    }
    if timed_out {
        return Err(format!(
            "timed out: no exit within {}s; process group {pid} killed",
            timeout_secs
        ));
    }

    let out = out_sink.lock().expect("capped output mutex poisoned");
    let err = err_sink.lock().expect("capped output mutex poisoned");
    // Reaching here means try_wait reported exit; cancelled/timed-out paths
    // returned above after killing the group.
    let status = exit_status.expect("loop exited via cancellation, timeout or real exit");
    if status.success() {
        return Ok(());
    }
    let code = status
        .code()
        .map_or_else(|| "signal".to_owned(), |c| c.to_string());
    let mut tail = String::from_utf8_lossy(&err.bytes).trim().to_owned();
    if tail.is_empty() {
        tail = String::from_utf8_lossy(&out.bytes).trim().to_owned();
    }
    if tail.chars().count() > 400 {
        let cut: String = tail.chars().take(400).collect();
        tail = format!("{cut}…");
    }
    let mut reason = format!("exit {code}: {tail}");
    if out.truncated || err.truncated {
        reason.push_str(&format!(
            " (output truncated at {} B/stream)",
            max_output_bytes
        ));
    }
    Err(reason)
}

/// Drive one node through `Verifying -> Verified -> Committed` (or `NodeFailed` /
/// `JournalFailed`).
///
/// Journaled entry sequence on success: `node_verifying` (advisory, Buffered),
/// `node_verified` + `node_committed` (required, Sync). On the first failing
/// adapter: `node_verifying`, `node_check_failed` (advisory). If a required
/// transition cannot be written, the state is [`GateState::JournalFailed`] and
/// the error is reported in [`CommitGateResult::journal_errors`] — the gate never
/// claims Verified/Committed on a journal it could not make durable (issue #41).
/// Callers decide what a non-`Committed` state means for the batch (the
/// scheduler downgrades the outcome to `Failed`).
pub fn commit_gate(
    adapters: &[VerifyAdapter],
    ctx: &GateContext<'_>,
    mut journal: Option<&mut Journal>,
    task_id: &str,
) -> CommitGateResult {
    let start = Instant::now();
    let mut journal_errors: Vec<String> = Vec::new();

    // Advisory transition: narrates progress; failure is recorded, not fatal.
    if let Some(j) = &mut journal
        && let Err(e) = j.append(
            task_id,
            JournalEntryKind::NodeVerifying {
                node_id: ctx.node.id.clone(),
            },
            Durability::Buffered,
        )
    {
        journal_errors.push(format!("node_verifying not journaled: {e}"));
    }

    let mut checks = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        checks.push(run_adapter(adapter, ctx));
    }

    let duration_ms = start.elapsed().as_millis() as u64;
    let failed = checks.iter().find(|c| !c.passed);
    if let Some(fail) = failed {
        // Advisory: the check verdict stands on its own; journal failure is
        // recorded but does not mask the CheckFailed outcome.
        if let Some(j) = &mut journal
            && let Err(e) = j.append(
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
            )
        {
            journal_errors.push(format!("node_check_failed not journaled: {e}"));
        }
        return CommitGateResult {
            state: GateState::NodeFailed,
            checks,
            duration_ms,
            journal_errors,
        };
    }

    // Required transitions: Sync durability. If either cannot be written the
    // gate must not claim success — no Committed, and no Verified without the
    // committed record following it.
    let mut required_failed = false;
    if let Some(j) = &mut journal {
        match j.append(
            task_id,
            JournalEntryKind::NodeVerified {
                node_id: ctx.node.id.clone(),
                adapters_passed: checks.len(),
                duration_ms,
            },
            Durability::Sync,
        ) {
            Ok(_) => {
                if let Err(e) = j.append(
                    task_id,
                    JournalEntryKind::NodeCommitted {
                        node_id: ctx.node.id.clone(),
                    },
                    Durability::Sync,
                ) {
                    required_failed = true;
                    journal_errors.push(format!("node_committed not journaled: {e}"));
                }
            }
            Err(e) => {
                required_failed = true;
                journal_errors.push(format!("node_verified not journaled: {e}"));
            }
        }
    }

    if required_failed {
        return CommitGateResult {
            state: GateState::JournalFailed,
            checks,
            duration_ms,
            journal_errors,
        };
    }

    CommitGateResult {
        state: if checks.is_empty() {
            GateState::Verified
        } else {
            GateState::Committed
        },
        checks,
        duration_ms,
        journal_errors,
    }
}

// ---- W17 (Phase 2): task-level acceptance criteria ----

/// A parsed task acceptance criterion (upstream `verifier.cpp`
/// `parse_task_criterion`). Task criteria are machine-checkable and shell-free:
/// a free-prose criterion, a build/test/runtime command, or an
/// `invariant:command_succeeds:` expression is OUTSIDE the grammar — that is a
/// validation error, so "no arbitrary shell as a task verifier" is structural.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TaskCriterionKind {
    #[default]
    AllCommitted,
    NodeResult,
    Invariant,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskCriterion {
    pub kind: TaskCriterionKind,
    /// Set for [`TaskCriterionKind::NodeResult`] (`result:<node_id>:ok`).
    pub node_id: String,
    /// Set for [`TaskCriterionKind::Invariant`] (the expression after `invariant:`).
    pub invariant: String,
}

/// Parse one criterion against the shell-free grammar. Mirrors upstream
/// `parse_task_criterion` exactly:
/// - `task:all_committed` — every node committed;
/// - `result:<node_id>:ok` — the referenced node committed (predicate must be
///   exactly `ok`, node id non-empty and colon-free);
/// - `invariant:file_exists:<path>` (path non-empty) or
///   `invariant:file_contains:<path>||<needle>` (both sides non-empty);
/// - anything else → `None` (validation error upstream).
pub fn parse_task_criterion(criterion: &str) -> Option<TaskCriterion> {
    if criterion == "task:all_committed" {
        return Some(TaskCriterion::default());
    }
    if let Some(rest) = criterion.strip_prefix("result:") {
        let colon = rest.find(':')?;
        if colon == 0 {
            return None;
        }
        let (node_id, predicate) = (&rest[..colon], &rest[colon + 1..]);
        if predicate != "ok" {
            return None;
        }
        return Some(TaskCriterion {
            kind: TaskCriterionKind::NodeResult,
            node_id: node_id.to_owned(),
            invariant: String::new(),
        });
    }
    if let Some(expr) = criterion.strip_prefix("invariant:") {
        // "file_exists:" is 12 bytes — the path must be non-empty.
        let exists = expr.starts_with("file_exists:") && expr.len() > 12;
        // "file_contains:" is 14 bytes — sep > 14 keeps the path non-empty and
        // sep + 2 < len keeps the needle non-empty.
        let contains = expr.starts_with("file_contains:")
            && expr
                .find("||")
                .is_some_and(|sep| sep > 14 && sep + 2 < expr.len());
        if exists || contains {
            return Some(TaskCriterion {
                kind: TaskCriterionKind::Invariant,
                node_id: String::new(),
                invariant: expr.to_owned(),
            });
        }
        return None;
    }
    None
}

/// One evaluated criterion. `criterion` + `ok` + `evidence` are the fields the
/// round-result payload carries back to the agent (upstream `task_verification`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCriterionResult {
    pub criterion: String,
    pub ok: bool,
    pub evidence: String,
}

/// Independent evaluation of task acceptance criteria after execution (upstream
/// `verify_task_criteria`). `commitment` is `(node_id, committed)` pairs in
/// graph order. Evaluation never trusts the executor's own verdict: invariants
/// re-examine the workspace, commitments come from the journal chain. A
/// criterion outside the grammar that reaches here (hand-built graph) fails
/// closed rather than being trusted.
pub fn evaluate_task_criteria(
    criteria: &[String],
    commitment: &[(String, bool)],
    workspace: &Path,
) -> Vec<TaskCriterionResult> {
    let mut results = Vec::with_capacity(criteria.len());
    let any_uncommitted = !commitment.iter().all(|(_, ok)| *ok);
    for criterion in criteria {
        let Some(parsed) = parse_task_criterion(criterion) else {
            results.push(TaskCriterionResult {
                criterion: criterion.clone(),
                ok: false,
                evidence: format!("criterion outside grammar: {criterion}"),
            });
            continue;
        };
        match parsed.kind {
            TaskCriterionKind::AllCommitted => {
                let ok = !any_uncommitted;
                results.push(TaskCriterionResult {
                    criterion: criterion.clone(),
                    ok,
                    evidence: if ok {
                        "all nodes committed".to_owned()
                    } else {
                        "not every node committed".to_owned()
                    },
                });
            }
            TaskCriterionKind::NodeResult => {
                match commitment.iter().find(|(id, _)| id == &parsed.node_id) {
                    Some((_, ok)) => results.push(TaskCriterionResult {
                        criterion: criterion.clone(),
                        ok: *ok,
                        evidence: if *ok {
                            format!("node '{}' committed", parsed.node_id)
                        } else {
                            format!("node '{}' did not commit", parsed.node_id)
                        },
                    }),
                    None => results.push(TaskCriterionResult {
                        criterion: criterion.clone(),
                        ok: false,
                        evidence: format!("node '{}' has no commitment record", parsed.node_id),
                    }),
                }
            }
            TaskCriterionKind::Invariant => {
                let (ok, evidence) = workspace_file_invariant(&parsed.invariant, workspace);
                results.push(TaskCriterionResult {
                    criterion: criterion.clone(),
                    ok,
                    evidence,
                });
            }
        }
    }
    results
}

/// Parse one node-level acceptance check against the shell-free invariant
/// grammar. Accepts `invariant:file_exists:<path>`,
/// `invariant:file_contains:<path>||<needle>`, and the bare forms
/// `file_exists:<path>` / `file_contains:<path>||<needle>`.
pub fn parse_node_acceptance_check(check: &str) -> Option<TaskCriterion> {
    let trimmed = check.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with("invariant:") {
        trimmed.to_owned()
    } else if trimmed.starts_with("file_exists:") || trimmed.starts_with("file_contains:") {
        format!("invariant:{trimmed}")
    } else {
        return None;
    };
    let parsed = parse_task_criterion(&normalized)?;
    (parsed.kind == TaskCriterionKind::Invariant).then_some(parsed)
}

/// Evaluate node-level shell-free acceptance checks against `workspace`.
pub fn evaluate_node_acceptance_checks(
    checks: &[String],
    workspace: &Path,
) -> Vec<TaskCriterionResult> {
    let mut results = Vec::with_capacity(checks.len());
    for check in checks {
        let Some(parsed) = parse_node_acceptance_check(check) else {
            results.push(TaskCriterionResult {
                criterion: check.clone(),
                ok: false,
                evidence: format!("node acceptance check outside grammar: {check}"),
            });
            continue;
        };
        let (ok, evidence) = workspace_file_invariant(&parsed.invariant, workspace);
        results.push(TaskCriterionResult {
            criterion: check.clone(),
            ok,
            evidence,
        });
    }
    results
}

/// Shell-free file invariant resolved against the workspace (upstream
/// `workspace_file_invariant`). `file_exists:<path>` and
/// `file_contains:<path>||<needle>`; paths must be relative and stay inside
/// the workspace — anything else fails closed.
fn workspace_file_invariant(invariant: &str, workspace: &Path) -> (bool, String) {
    if let Some(rel) = invariant.strip_prefix("file_exists:") {
        return match resolve_under_workspace(workspace, rel) {
            None => (false, format!("invariant path is not inside the workspace: '{rel}'")),
            Some(path) => {
                let ok = path.is_file();
                (
                    ok,
                    format!(
                        "file_exists:{} — {}",
                        rel,
                        if ok { "present" } else { "missing" }
                    ),
                )
            }
        };
    }
    if let Some(rest) = invariant.strip_prefix("file_contains:") {
        let Some(sep) = rest.find("||") else {
            return (
                false,
                format!("file_contains requires '<path>||<needle>': {invariant}"),
            );
        };
        let (rel, needle) = (&rest[..sep], &rest[sep + 2..]);
        let Some(path) = resolve_under_workspace(workspace, rel) else {
            return (
                false,
                format!("invariant path is not inside the workspace: '{rel}'"),
            );
        };
        return match std::fs::read_to_string(&path) {
            Ok(text) => {
                let ok = text.contains(needle);
                (
                    ok,
                    format!(
                        "file_contains:{} — {}",
                        rel,
                        if ok { "needle found" } else { "needle missing" }
                    ),
                )
            }
            Err(e) => (false, format!("file_contains:{} unreadable: {e}", rel)),
        };
    }
    (false, format!("unknown invariant: {invariant}"))
}

/// Relative, traversal-free resolution of `rel` under `workspace`.
fn resolve_under_workspace(workspace: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return None;
    }
    let p = Path::new(rel);
    if !p.is_relative() {
        return None;
    }
    if p
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(workspace.join(p))
}

#[cfg(test)]
mod task_criteria_tests {
    use super::*;

    #[test]
    fn grammar_accepts_only_the_shell_free_forms() {
        assert!(parse_task_criterion("task:all_committed").is_some());
        let nr = parse_task_criterion("result:n1:ok").expect("node result");
        assert_eq!(nr.kind, TaskCriterionKind::NodeResult);
        assert_eq!(nr.node_id, "n1");
        let inv = parse_task_criterion("invariant:file_exists:out.txt").expect("exists");
        assert_eq!(inv.kind, TaskCriterionKind::Invariant);
        assert!(parse_task_criterion("invariant:file_contains:out.txt||done").is_some());
    }

    #[test]
    fn grammar_rejects_everything_else() {
        // free prose and commands are outside the grammar (W17 Phase 2)
        assert!(parse_task_criterion("the task is complete").is_none());
        assert!(parse_task_criterion("invariant:command_succeeds:true").is_none());
        assert!(parse_task_criterion("result::ok").is_none()); // empty node id
        assert!(parse_task_criterion("result:n1:done").is_none()); // predicate must be ok
        assert!(parse_task_criterion("invariant:file_exists:").is_none()); // empty path
        assert!(parse_task_criterion("invariant:file_contains:a||").is_none()); // empty needle
        assert!(parse_task_criterion("invariant:file_contains:nosep").is_none());
    }

    #[test]
    fn all_committed_and_node_results_evaluate_from_commitment() {
        let ws = std::env::temp_dir();
        let all = |_ok: bool| vec!["task:all_committed".to_owned()];
        let r = evaluate_task_criteria(&all(true), &[("n1".into(), true)], &ws);
        assert!(r[0].ok && r[0].evidence == "all nodes committed");
        let r = evaluate_task_criteria(
            &all(false),
            &[("n1".to_string(), true), ("n2".to_string(), false)],
            &ws,
        );
        assert!(!r[0].ok);
        let r = evaluate_task_criteria(
            &[ "result:n1:ok".to_owned(), "result:ghost:ok".to_owned()],
            &[("n1".into(), true)],
            &ws,
        );
        assert!(r[0].ok && !r[1].ok); // unknown node fails closed
    }

    #[test]
    fn invariants_re_examine_the_workspace() {
        let dir = std::env::temp_dir().join(format!("ariadne-w17-inv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("out.txt"), "all done here").unwrap();

        let ok = evaluate_task_criteria(
            &[
                "invariant:file_exists:out.txt".to_owned(),
                "invariant:file_contains:out.txt||done".to_owned(),
                "invariant:file_exists:missing.txt".to_owned(),
                "invariant:file_contains:out.txt||absent".to_owned(),
            ],
            &[],
            &dir,
        );
        assert!(ok[0].ok && ok[1].ok);
        assert!(!ok[2].ok && !ok[3].ok);

        // traversal and absolute paths fail closed
        let esc = evaluate_task_criteria(
            &["invariant:file_exists:../escape.txt".to_owned()],
            &[],
            &dir,
        );
        assert!(!esc[0].ok && esc[0].evidence.contains("not inside the workspace"));
        let _ = std::fs::remove_dir_all(&dir);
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
            cancels: Vec::new(),
        }
    }

    fn shell(command: &str, timeout_secs: Option<u64>, max_output_bytes: Option<u64>) -> VerifyAdapter {
        VerifyAdapter::Build {
            command: command.to_owned(),
            timeout_secs,
            max_output_bytes,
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
        assert!(res.journal_errors.is_empty());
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

    /// Issue #41: when the required transitions cannot be journaled the gate must
    /// not claim Verified/Committed. Injection: make the journal directory
    /// read-only after open, so every segment append fails (EACCES for non-root).
    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn commit_gate_reports_journal_failed_when_required_transitions_cannot_be_written() {
        if unsafe { libc::geteuid() } == 0 {
            return; // permission-based injection is meaningless for root; skip.
        }
        use std::os::unix::fs::PermissionsExt as _;
        let ws = temp_dir("gate-jf");
        let jdir = temp_dir("gate-jf-jnl");
        std::fs::write(ws.join("artifact.txt"), "done").unwrap();
        let fixtures = test_fixtures();
        let ctx = test_context(&ws, &fixtures);
        let mut journal = Journal::open(&jdir).unwrap();

        std::fs::set_permissions(&jdir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let res = commit_gate(
            &[VerifyAdapter::Invariant {
                must_exist: vec![PathBuf::from("artifact.txt")],
                must_not_exist: Vec::new(),
            }],
            &ctx,
            Some(&mut journal),
            "task-jf",
        );

        // Restore so cleanup (and recovery reads) can proceed.
        std::fs::set_permissions(&jdir, std::fs::Permissions::from_mode(0o755)).unwrap();
        drop(journal);

        assert_eq!(res.state, GateState::JournalFailed);
        assert!(!res.journal_errors.is_empty());
        // The advisory error is recorded too, but the verdict driver is the
        // required-transition failure surfaced via report_reason().
        assert!(res.report_reason().unwrap().contains("not journaled"));

        // Nothing was claimed committed: the WAL holds no records at all.
        let rep = Journal::verify_and_recover(&jdir).unwrap();
        assert_eq!(rep.records, 0);

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&jdir);
    }

    /// Issue #41: a crash between `node_verified` and `node_committed` (simulated
    /// by cutting the segment exactly after the second frame boundary) recovers
    /// as an intact prefix with no committed record — the node is uncommitted.
    #[test]
    fn wal_crash_between_verified_and_committed_recovers_as_uncommitted() {
        let ws = temp_dir("gate-crash");
        let jdir = temp_dir("gate-crash-jnl");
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
            "task-crash",
        );
        assert_eq!(res.state, GateState::Committed);
        drop(journal);

        // Frame layout: u32 len LE + u32 crc LE + payload. Walk to the end of
        // frame 2 (node_verified) and truncate — simulating power loss before
        // the committed frame hit disk.
        let seg = jdir.join("seg-00000001.jnl");
        let bytes = std::fs::read(&seg).unwrap();
        let mut off = 0usize;
        let mut frames = 0usize;
        while off + 8 <= bytes.len() {
            let n = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
            off += 8 + n;
            frames += 1;
            if frames == 2 {
                break;
            }
        }
        assert_eq!(frames, 2);
        std::fs::write(&seg, &bytes[..off]).unwrap();

        let rep = Journal::verify_and_recover(&jdir).unwrap();
        // Intact prefix: verifying + verified survive, committed is gone; the
        // recovery sees a clean chain of 2 records — no committed transition.
        assert!(matches!(rep.status, RecoveryStatus::Clean));
        assert_eq!(rep.records, 2);

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&jdir);
    }

    #[cfg(unix)]
    #[test]
    fn build_and_test_adapters_run_real_commands() {
        let ws = temp_dir("gate-cmd");
        let fixtures = test_fixtures();
        let ctx = test_context(&ws, &fixtures);
        let ok = run_adapter(&shell("true", None, None), &ctx);
        assert!(ok.passed, "{:?}", ok.reason);
        let bad = run_adapter(
            &VerifyAdapter::Test {
                command: "exit 3".to_owned(),
                timeout_secs: None,
                max_output_bytes: None,
            },
            &ctx,
        );
        assert!(!bad.passed);
        let reason = bad.reason.unwrap();
        assert!(reason.starts_with("exit 3"), "{reason}");
        assert_eq!(bad.adapter, "test");
        let empty = run_adapter(&shell("   ", None, None), &ctx);
        assert!(!empty.passed);
        assert_eq!(empty.reason.as_deref(), Some("empty check command"));
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Issue #43: a hung command is killed at its deadline — and the *whole*
    /// process group dies, so a same-group grandchild cannot survive.
    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn shell_check_timeout_kills_the_whole_process_tree() {
        let ws = temp_dir("gate-timeout");
        let pidfile = ws.join("sleeper.pid");
        let fixtures = test_fixtures();
        let ctx = test_context(&ws, &fixtures);

        // The sleeper stays in the shell's process group (non-interactive sh has
        // no job control), writes its pid, then sleeps far past the deadline.
        let cmd = format!(
            "sleep 300 & echo $! > {}; sleep 300",
            pidfile.display()
        );
        let start = Instant::now();
        let report = run_adapter(&shell(&cmd, Some(1), None), &ctx);
        let elapsed = start.elapsed();

        assert!(!report.passed);
        let reason = report.reason.unwrap();
        assert!(reason.starts_with("timed out:"), "{reason}");
        assert!(elapsed < Duration::from_secs(10), "deadline not enforced: {elapsed:?}");

        // Give the kernel a moment to reap, then prove the grandchild is dead.
        std::thread::sleep(Duration::from_millis(300));
        let pid_raw = std::fs::read_to_string(&pidfile).unwrap_or_default();
        let pid: i32 = pid_raw.trim().parse().expect("sleeper pid written");
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "grandchild pid {pid} survived the group kill");

        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Issue #43: cancellation is distinct from timeout and from real failures —
    /// the flag kills the group immediately (no waiting for the deadline).
    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn shell_check_cancel_is_distinguishable_from_timeout_and_failure() {
        let ws = temp_dir("gate-cancel");
        let fixtures = test_fixtures();
        let flag = Arc::new(AtomicBool::new(false));
        let ctx = GateContext {
            workspace: &ws,
            node: &fixtures.node,
            outcome: &fixtures.outcome,
            cancels: vec![flag.clone()],
        };
        let trigger = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            trigger.store(true, Ordering::Relaxed);
        });

        let start = Instant::now();
        let report = run_adapter(&shell("sleep 300", Some(60), None), &ctx);
        let elapsed = start.elapsed();

        assert!(!report.passed);
        let reason = report.reason.unwrap();
        assert!(reason.starts_with("cancelled:"), "{reason}");
        assert!(elapsed < Duration::from_secs(5), "cancel waited for deadline: {elapsed:?}");

        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Issue #43: output past the cap is drained (the child cannot block) and
    /// flagged as truncated in the failure reason.
    #[cfg(unix)]
    #[test]
    fn shell_check_output_cap_bounds_and_marks_truncation() {
        let ws = temp_dir("gate-cap");
        let fixtures = test_fixtures();
        let ctx = test_context(&ws, &fixtures);
        // 5 MB on stdout against a 64 KiB cap (drained, never buffered whole);
        // nonzero exit with a stderr tail so the truncation marker is reported.
        let cmd = "yes a | head -c 5000000; echo boom >&2; exit 7";
        let start = Instant::now();
        let report = run_adapter(&shell(cmd, Some(30), Some(64 * 1024)), &ctx);
        assert!(start.elapsed() < Duration::from_secs(20));

        assert!(!report.passed);
        let reason = report.reason.unwrap();
        assert!(reason.starts_with("exit 7:"), "{reason}");
        assert!(reason.contains("boom"), "{reason}");
        assert!(reason.contains("truncated"), "{reason}");

        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Issue #43: adapter limits are clamped to the hard caps whatever config asks.
    #[test]
    fn shell_limits_are_clamped_to_defaults_and_hard_caps() {
        let wild = VerifyAdapter::Build {
            command: "true".to_owned(),
            timeout_secs: Some(u64::MAX),
            max_output_bytes: Some(0),
        };
        let (t, cap) = wild.shell_limits().unwrap();
        assert_eq!(t, CHECK_TIMEOUT_HARD_CAP_SECS);
        assert_eq!(cap, 1024);

        let plain = shell("true", None, None);
        let (t, cap) = plain.shell_limits().unwrap();
        assert_eq!(t, CHECK_TIMEOUT_DEFAULT_SECS);
        assert_eq!(cap, CHECK_OUTPUT_DEFAULT_BYTES);
    }

    #[test]
    fn node_acceptance_checks_parse_and_evaluate() {
        assert!(parse_node_acceptance_check("invariant:file_exists:a.txt").is_some());
        assert!(parse_node_acceptance_check("file_exists:a.txt").is_some());
        assert!(parse_node_acceptance_check("file_contains:a.txt||hello").is_some());
        assert!(parse_node_acceptance_check("task:all_committed").is_none());
        assert!(parse_node_acceptance_check("shell:true").is_none());
        assert!(parse_node_acceptance_check("").is_none());

        let ws = std::env::temp_dir().join(format!("ariadne-nchk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "hello world").unwrap();

        let res = evaluate_node_acceptance_checks(
            &[
                "file_exists:a.txt".to_owned(),
                "invariant:file_contains:a.txt||hello".to_owned(),
                "file_contains:a.txt||nope".to_owned(),
                "shell:rm -rf /".to_owned(),
            ],
            &ws,
        );
        assert_eq!(res.len(), 4);
        assert!(res[0].ok);
        assert!(res[1].ok);
        assert!(!res[2].ok);
        assert!(!res[3].ok);
        let _ = std::fs::remove_dir_all(&ws);
    }
}