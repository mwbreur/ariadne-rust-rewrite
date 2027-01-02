//! Single dispatch seam adapting tool-call batches into validated, journaled execution graphs.

use std::path::PathBuf;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use ariadne_core::ToolCall;
use ariadne_tools::contract::{
    builtin_contract, format_arg_errors, resolve_scope, validate_arguments,
};
use ariadne_tools::{ToolOutcome, ToolRegistry};
use serde_json::{Value, json};

use crate::artifact::{ArtifactStore, DEFAULT_ARTIFACT_THRESHOLD_BYTES};
use crate::graph::{
    CapabilityGrant, ExecutionGraph, ExecutionNode, ExecutionProfile, OperationStatus,
    ResourceGate, resolve_git_revision,
};
use crate::journal::{Durability, Journal, JournalEntryKind, new_task_id};
use crate::scheduler::{Scheduler, SchedulerOptions};
use crate::telemetry::BatchTelemetry;
use crate::trace::ExecutionTrace;
use crate::validate::validate_graph;

#[derive(Debug, Clone)]
pub struct CoordinatorOptions {
    pub enabled: bool,
    pub workspace: PathBuf,
    pub max_parallel: usize,
    pub journal_dir: Option<PathBuf>,
    pub artifact_dir: Option<PathBuf>,
    pub artifact_threshold_bytes: usize,
    pub process_profile: ExecutionProfile,
    pub grants: Vec<CapabilityGrant>,
    pub external_cancels: Vec<Arc<AtomicBool>>,
    /// Wave 7 commit gate adapters (issue #31), passed through to the scheduler.
    pub verify_adapters: Vec<crate::verifier::VerifyAdapter>,
}

impl Default for CoordinatorOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            max_parallel: 1,
            journal_dir: None,
            artifact_dir: None,
            artifact_threshold_bytes: DEFAULT_ARTIFACT_THRESHOLD_BYTES,
            process_profile: ExecutionProfile::Full,
            grants: Vec::new(),
            external_cancels: Vec::new(),
            verify_adapters: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CoordinationResult {
    pub handled: bool,
    pub refused: bool,
    pub decline_reason: String,
    pub results: Vec<ToolOutcome>,
    pub telemetry: Option<BatchTelemetry>,
    pub trace: Option<ExecutionTrace>,
}

impl CoordinationResult {
    fn declined(reason: impl Into<String>) -> Self {
        Self {
            handled: false,
            refused: false,
            decline_reason: reason.into(),
            results: Vec::new(),
            telemetry: None,
            trace: None,
        }
    }

    fn refused(count: usize, reason: impl Into<String>) -> Self {
        let msg = reason.into();
        let err_json =
            json!({ "error": format!("execution fabric refused batch: {msg}") }).to_string();
        Self {
            handled: true,
            refused: true,
            decline_reason: msg,
            results: (0..count)
                .map(|_| ToolOutcome {
                    ok: false,
                    output: err_json.clone(),
                })
                .collect(),
            telemetry: None,
            trace: None,
        }
    }
}

/// Structured round result of a proposal run (upstream round-result payload).
#[derive(Debug, Clone)]
pub struct ProposalResult {
    pub handled: bool,
    pub refused: bool,
    pub decline_reason: String,
    pub task_id: String,
    /// Final task state ("succeeded"/"partial"/"failed"/"cancelled"/
    /// "needs_recovery"); empty when refused before execution.
    pub task_state: String,
    pub revision_number: u64,
    pub graph_digest: String,
    /// Per-criterion evaluation entries (upstream `task_verification`).
    pub verification: Vec<Value>,
    /// Full agent-facing payload; the tool result text is its JSON string.
    pub payload: Value,
}

impl ProposalResult {
    fn rejected(reason: impl Into<String>, errors: Vec<String>) -> Self {
        let msg = reason.into();
        Self {
            handled: true,
            refused: true,
            decline_reason: msg.clone(),
            task_id: String::new(),
            task_state: String::new(),
            revision_number: 0,
            graph_digest: String::new(),
            verification: Vec::new(),
            payload: json!({ "error": msg, "errors": errors }),
        }
    }
}

/// Kahn topological check over the `depends_on` sidecar: leftover nodes mean a
/// cycle (a self-dependency never reaches indegree 0 and is caught here too).
fn has_dependency_cycle(nodes: &[ExecutionNode], spec: &crate::proposal::ProposalSpec) -> bool {
    let n = nodes.len();
    let mut index_of: HashMap<&str, usize> = HashMap::new();
    for (i, node) in nodes.iter().enumerate() {
        index_of.insert(node.id.as_str(), i);
    }
    let mut indeg = vec![0usize; n];
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, s) in spec.nodes.iter().enumerate().take(n) {
        for d in &s.depends_on {
            if let Some(&j) = index_of.get(d.as_str()) {
                succ[j].push(i);
                indeg[i] += 1;
            }
        }
    }
    let mut queue: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut seen = 0usize;
    while let Some(i) = queue.pop() {
        seen += 1;
        for &k in &succ[i] {
            indeg[k] -= 1;
            if indeg[k] == 0 {
                queue.push(k);
            }
        }
    }
    seen != n
}

/// Validates, journals, schedules, and executes batches of tool calls.
pub struct ExecutionCoordinator {
    registry: Arc<ToolRegistry>,
    opts: CoordinatorOptions,
}

impl ExecutionCoordinator {
    pub fn new(registry: Arc<ToolRegistry>, opts: CoordinatorOptions) -> Self {
        Self { registry, opts }
    }

    pub fn run(&self, calls: &[ToolCall]) -> CoordinationResult {
        if !self.opts.enabled {
            return CoordinationResult::declined("execution fabric disabled");
        }
        if calls.is_empty() {
            return CoordinationResult::declined("empty batch");
        }

        // Check contract classification across the whole batch to prevent smuggling.
        let mut classified_n = 0usize;
        let mut unclassified_n = 0usize;
        for tc in calls {
            if builtin_contract(&tc.name).supervised_ok() {
                classified_n += 1;
            } else {
                unclassified_n += 1;
            }
        }
        if classified_n == 0 {
            return CoordinationResult::declined("unclassified tools");
        }
        if unclassified_n > 0 {
            return CoordinationResult::refused(
                calls.len(),
                "batch mixes classified and unclassified tools (fail-closed)",
            );
        }

        // Parse & schema-validate every call before executing any node.
        let task_id = new_task_id();
        let mut nodes = Vec::with_capacity(calls.len());
        for (idx, tc) in calls.iter().enumerate() {
            let args: Value = if tc.arguments.trim().is_empty() {
                json!({})
            } else {
                match serde_json::from_str(&tc.arguments) {
                    Ok(v) => v,
                    Err(e) => {
                        return CoordinationResult::refused(
                            calls.len(),
                            format!("invalid JSON arguments for '{}': {e}", tc.name),
                        );
                    }
                }
            };
            if let Some(entry) = self.registry.get(&tc.name) {
                let errs = validate_arguments(&entry.parameters, &args);
                if !errs.is_empty() {
                    return CoordinationResult::refused(
                        calls.len(),
                        format_arg_errors(&tc.name, &errs),
                    );
                }
            }
            let toolset = self
                .registry
                .get(&tc.name)
                .map(|e| e.toolset.clone())
                .unwrap_or_default();
            let contract = builtin_contract(&tc.name);
            let scope = resolve_scope(&contract, &tc.name, &toolset, &args);
            nodes.push(ExecutionNode {
                id: format!("n{idx}"),
                call_index: idx,
                tool: tc.name.clone(),
                toolset,
                raw_args: tc.arguments.clone(),
                args,
                contract,
                scope,
            });
        }

        let graph = ExecutionGraph {
            task_id: task_id.clone(),
            workspace: self.opts.workspace.display().to_string(),
            source_revision: resolve_git_revision(&self.opts.workspace),
            nodes,
            grants: self.opts.grants.clone(),
        };

        let mut journal = if let Some(ref jdir) = self.opts.journal_dir {
            match Journal::open(jdir) {
                Ok(j) => Some(j),
                Err(e) => {
                    return CoordinationResult::refused(
                        calls.len(),
                        format!("journal unavailable (fail-closed): {e}"),
                    );
                }
            }
        } else {
            None
        };

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Err(err) = validate_graph(&graph, now_unix) {
            if let Some(j) = journal.as_mut() {
                let _ = j.append(
                    &task_id,
                    JournalEntryKind::BatchRefused {
                        reason: err.to_string(),
                    },
                    Durability::Sync,
                );
            }
            return CoordinationResult::refused(calls.len(), err.to_string());
        }

        let artifacts = self.opts.artifact_dir.as_ref().map(ArtifactStore::new);
        let sched_opts = SchedulerOptions {
            max_parallel: self.opts.max_parallel.max(1),
            gate: ResourceGate {
                max_parallel: self.opts.max_parallel.max(1),
            },
            artifact_threshold_bytes: self.opts.artifact_threshold_bytes,
            external_cancels: self.opts.external_cancels.clone(),
            verify_adapters: self.opts.verify_adapters.clone(),
            // Batch path keeps the validated legacy digest behaviour; only
            // proposal mode (run_proposal) supplies a ProposalRun.
            proposal: None,
        };

        match Scheduler::run_graph(
            &self.registry,
            &graph,
            &sched_opts,
            journal.as_mut(),
            artifacts.as_ref(),
        ) {
            Ok(sr) => {
                let results = sr
                    .outcomes
                    .into_iter()
                    .map(|o| ToolOutcome {
                        ok: o.status == OperationStatus::Succeeded,
                        output: o.output,
                    })
                    .collect();
                CoordinationResult {
                    handled: true,
                    refused: false,
                    decline_reason: String::new(),
                    results,
                    telemetry: Some(sr.telemetry),
                    trace: Some(sr.trace),
                }
            }
            Err(e) => CoordinationResult::refused(calls.len(), format!("scheduler error: {e}")),
        }
    }

    /// W17 (#94): run a model-proposed execution graph (upstream
    /// `run_proposal`). Trusted fields (task identity, workspace, grants) come
    /// from configuration and overwrite whatever the proposal claims; the draft
    /// is validated fail-closed, anchored durably as an accepted revision, then
    /// executed through the scheduler with proposal-mode verification. A resume
    /// (`resume_task_id`) reconstructs from the journal: committed nodes are
    /// immutable and never re-executed; failed nodes may be replaced.
    pub fn run_proposal(&self, arguments: &str) -> ProposalResult {
        if !self.opts.enabled {
            return ProposalResult::rejected("execution fabric disabled", Vec::new());
        }
        let proposal: Value = match serde_json::from_str(arguments.trim()) {
            Ok(v) => v,
            Err(e) => {
                return ProposalResult::rejected(
                    format!("invalid proposal JSON: {e}"),
                    Vec::new(),
                );
            }
        };
        let draft = match crate::proposal::parse_proposal(&proposal) {
            Ok(d) => d,
            Err(errors) => {
                return ProposalResult::rejected("proposal rejected by schema validation", errors);
            }
        };
        if draft.nodes.is_empty() {
            return ProposalResult::rejected("proposal has no nodes", Vec::new());
        }

        // Task acceptance criteria must be non-empty and inside the shell-free
        // grammar; a free-prose or command criterion is a validation error.
        let mut errors: Vec<String> = Vec::new();
        errors.extend(crate::proposal::validate_proposal_budgets_and_caps(&draft));
        if draft.task.acceptance_criteria.is_empty() {
            errors.push("task.acceptance_criteria must not be empty".to_owned());
        }
        for c in &draft.task.acceptance_criteria {
            if crate::verifier::parse_task_criterion(c).is_none() {
                errors.push(format!("criterion outside grammar: {c}"));
            }
        }
        for node in &draft.nodes {
            for chk in &node.acceptance_checks {
                if crate::verifier::parse_node_acceptance_check(chk).is_none() {
                    errors.push(format!(
                        "node '{}' acceptance_check outside grammar: {}",
                        node.id, chk
                    ));
                }
            }
        }

        // Node ids unique; deps and replaces must reference known nodes.
        let mut seen_ids: HashSet<String> = HashSet::new();
        for node in &draft.nodes {
            if !seen_ids.insert(node.id.clone()) {
                errors.push(format!("duplicate node id '{}'", node.id));
            }
        }
        for node in &draft.nodes {
            for d in &node.depends_on {
                if !seen_ids.contains(d) {
                    errors.push(format!("node '{}' depends on unknown node '{}'", node.id, d));
                }
            }
            // A replacement may target a journal node from an earlier round on
            // resume (failed nodes are replaceable); the resume branch checks
            // that the target is known and not committed there. Fresh tasks
            // must replace within the proposal itself.
            if draft.resume_task_id.is_empty()
                && !node.replaces.is_empty()
                && !seen_ids.contains(&node.replaces)
            {
                errors.push(format!("node '{}' replaces unknown node '{}'", node.id, node.replaces));
            }
        }
        if !errors.is_empty() {
            return ProposalResult::rejected("proposal rejected: invalid criteria or graph shape", errors);
        }

        // Build validated nodes exactly like the batch path.
        let mut nodes = Vec::with_capacity(draft.nodes.len());
        for (idx, pn) in draft.nodes.iter().enumerate() {
            let Some(entry) = self.registry.get(&pn.tool) else {
                return ProposalResult::rejected(format!("unknown tool '{}'", pn.tool), Vec::new());
            };
            let args = pn.arguments.clone().unwrap_or_else(|| json!({}));
            let errs = validate_arguments(&entry.parameters, &args);
            if !errs.is_empty() {
                return ProposalResult::rejected(
                    format_arg_errors(&pn.tool, &errs),
                    Vec::new(),
                );
            }
            let contract = builtin_contract(&pn.tool);
            let scope = resolve_scope(&contract, &pn.tool, &entry.toolset, &args);
            nodes.push(ExecutionNode {
                id: pn.id.clone(),
                call_index: idx,
                tool: pn.tool.clone(),
                toolset: entry.toolset.clone(),
                raw_args: args.to_string(),
                args,
                contract,
                scope,
            });
        }

        let spec = crate::proposal::spec_from_draft(&draft);
        if has_dependency_cycle(&nodes, &spec) {
            return ProposalResult::rejected("dependency cycle in proposed graph", Vec::new());
        }
        let meta = crate::proposal::task_meta_from_draft(&draft);

        // Trusted-field overwrite: identity, workspace and grants come from
        // configuration; whatever the proposal claims is discarded.
        let task_id = if draft.resume_task_id.is_empty() {
            new_task_id()
        } else {
            draft.resume_task_id.clone()
        };
        let workspace = self.opts.workspace.display().to_string();
        let source_revision = resolve_git_revision(&self.opts.workspace);
        let graph = ExecutionGraph {
            task_id: task_id.clone(),
            workspace: workspace.clone(),
            source_revision: source_revision.clone(),
            nodes,
            grants: self.opts.grants.clone(),
        };

        // Proposal mode requires a durable journal: revision anchor, resume
        // reconstruction and task verification all ride on it.
        let Some(jdir) = self.opts.journal_dir.clone() else {
            return ProposalResult::rejected(
                "proposal mode requires a journal directory",
                Vec::new(),
            );
        };
        let mut journal = match Journal::open(&jdir) {
            Ok(j) => j,
            Err(e) => {
                return ProposalResult::rejected(
                    format!("journal unavailable (fail-closed): {e}"),
                    Vec::new(),
                );
            }
        };

        // Resume: committed nodes are immutable and never re-executed.
        let mut pre_committed: Vec<String> = Vec::new();
        let mut revision_number = 0_u64;
        if !draft.resume_task_id.is_empty() {
            let rec = match crate::journal::reconstruct(&jdir) {
                Ok(r) => r,
                Err(e) => {
                    return ProposalResult::rejected(
                        format!("journal reconstruction failed: {e}"),
                        Vec::new(),
                    );
                }
            };
            if !rec.clean {
                return ProposalResult::rejected(
                    "journal recovery needed before resume (fail-closed)",
                    Vec::new(),
                );
            }
            let Some(task) = rec.tasks.get(&task_id) else {
                return ProposalResult::rejected(
                    format!("resume task '{}' not found in journal", task_id),
                    Vec::new(),
                );
            };
            revision_number = task.next_revision.max(1);
            let committed_ids: HashSet<String> = task
                .nodes
                .iter()
                .filter_map(|(id, st)| {
                    matches!(st, crate::journal::ReconstructedNodeState::Committed { .. })
                        .then_some(id.clone())
                })
                .collect();
            // Reject resuming under a changed workspace, outcome, or criteria.
            if !task.workspace.is_empty() && task.workspace != workspace {
                errors.push(format!(
                    "resume workspace '{}' differs from anchored '{}'",
                    workspace, task.workspace
                ));
            }
            if !task.requested_outcome.is_empty()
                && task.requested_outcome != draft.task.requested_outcome
            {
                errors.push("resume requested_outcome differs from anchored revision".to_owned());
            }
            if !task.acceptance_criteria.is_empty()
                && task.acceptance_criteria != draft.task.acceptance_criteria
            {
                errors.push("resume acceptance_criteria differ from anchored revision".to_owned());
            }
            // Committed nodes may not be silently omitted on resume.
            for cid in &committed_ids {
                if !seen_ids.contains(cid) {
                    errors.push(format!(
                        "committed node '{}' must be preserved on resume",
                        cid
                    ));
                }
            }
            for (idx, node) in graph.nodes.iter().enumerate() {
                if committed_ids.contains(&node.id) {
                    pre_committed.push(node.id.clone());
                }
                // A proposal may not replace a node that already committed.
                let node_replaces = spec
                    .nodes
                    .get(idx)
                    .map(|s| s.replaces.clone())
                    .unwrap_or_default();
                let replaces_committed =
                    !node_replaces.is_empty() && committed_ids.contains(&node_replaces);
                if replaces_committed {
                    errors.push(format!(
                        "committed node '{}' is immutable (cannot be replaced)",
                        node_replaces
                    ));
                }
                // On resume a replacement may target a journal node from an
                // earlier round that is not re-declared in this proposal.
                if !node_replaces.is_empty()
                    && !seen_ids.contains(&node_replaces)
                    && !task.nodes.contains_key(&node_replaces)
                {
                    errors.push(format!(
                        "node '{}' replaces unknown node '{}'",
                        node.id, node_replaces
                    ));
                }
                // Re-proposing a committed node under a changed definition is
                // refused: the anchored digest must match.
                if let Some(crate::journal::ReconstructedNodeState::Committed { digest }) =
                    task.nodes.get(&node.id)
                {
                    let node_spec = spec.nodes.get(idx).cloned().unwrap_or_default();
                    let fresh = crate::proposal::node_digest(node, &node_spec);
                    if !digest.is_empty() && fresh != *digest {
                        errors.push(format!(
                            "committed node '{}' definition changed since acceptance",
                            node.id
                        ));
                    }
                }
            }
            if !errors.is_empty() {
                return ProposalResult::rejected("committed nodes are immutable", errors);
            }
        }

        // Validation against the trusted grant set, exactly like the batch path.
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Err(err) = validate_graph(&graph, now_unix) {
            let _ = journal.append(
                &task_id,
                JournalEntryKind::BatchRefused {
                    reason: err.to_string(),
                },
                Durability::Sync,
            );
            return ProposalResult::rejected(err.to_string(), Vec::new());
        }

        // Anchor the accepted revision durably BEFORE any effect.
        let graph_digest = crate::proposal::graph_digest(&graph, &spec, &meta, &draft.revision);
        if let Err(e) = journal.append(
            &task_id,
            JournalEntryKind::GraphRevisionAccepted {
                revision_number,
                graph_digest: graph_digest.clone(),
                workspace: workspace.clone(),
                source_revision: source_revision.clone(),
                requested_outcome: draft.task.requested_outcome.clone(),
                acceptance_criteria: draft.task.acceptance_criteria.clone(),
            },
            Durability::Sync,
        ) {
            return ProposalResult::rejected(format!("revision anchor failed: {e}"), Vec::new());
        }

        let eff_parallel = draft
            .task
            .budget
            .max_parallel
            .map_or(self.opts.max_parallel, |bp| self.opts.max_parallel.min(bp as usize))
            .max(1);
        let artifacts = self.opts.artifact_dir.as_ref().map(ArtifactStore::new);
        let sched_opts = SchedulerOptions {
            max_parallel: eff_parallel,
            gate: ResourceGate {
                max_parallel: eff_parallel,
            },
            artifact_threshold_bytes: self.opts.artifact_threshold_bytes,
            external_cancels: self.opts.external_cancels.clone(),
            verify_adapters: self.opts.verify_adapters.clone(),
            proposal: Some(crate::scheduler::ProposalRun {
                spec,
                meta,
                graph_digest: graph_digest.clone(),
                pre_committed,
            }),
        };

        match Scheduler::run_graph(
            &self.registry,
            &graph,
            &sched_opts,
            Some(&mut journal),
            artifacts.as_ref(),
        ) {
            Ok(sr) => {
                let node_results: Vec<Value> = sr
                    .outcomes
                    .iter()
                    .map(|o| {
                        json!({
                            "node_id": o.node_id,
                            "tool": o.tool,
                            "status": serde_json::to_value(o.status).unwrap_or(Value::Null),
                            "output": o.output,
                        })
                    })
                    .collect();
                let payload = json!({
                    "task_id": task_id.clone(),
                    "task_state": sr.task_state.clone().unwrap_or_else(|| "needs_recovery".to_owned()),
                    "revision_number": revision_number,
                    "graph_digest": sr.graph_digest.clone(),
                    "task_verification": sr.task_verification,
                    "nodes": node_results,
                    "telemetry": {
                        "succeeded": sr.telemetry.succeeded,
                        "failed": sr.telemetry.failed,
                        "cancelled": sr.telemetry.cancelled,
                        "total_ms": sr.telemetry.total_ms,
                    },
                });
                ProposalResult {
                    handled: true,
                    refused: false,
                    decline_reason: String::new(),
                    task_id,
                    task_state: sr.task_state.unwrap_or_else(|| "needs_recovery".to_owned()),
                    revision_number,
                    graph_digest: sr.graph_digest,
                    verification: sr.task_verification,
                    payload,
                }
            }
            Err(e) => ProposalResult::rejected(format!("scheduler error: {e}"), Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ariadne_tools::ToolEntry;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-exec-coord-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: args.to_owned(),
        }
    }

    #[test]
    fn disabled_declines_and_mixed_unclassified_batch_fails_closed() {
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read".to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(Arc::new(|_| panic!("must not run"))),
        });
        reg.register(ToolEntry {
            name: "mcp_custom".to_owned(),
            toolset: "mcp:custom".to_owned(),
            description: "unclassified".to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(Arc::new(|_| panic!("must not run"))),
        });
        let reg = Arc::new(reg);

        let disabled = ExecutionCoordinator::new(Arc::clone(&reg), CoordinatorOptions::default());
        assert!(
            !disabled
                .run(&[call("1", "read_file", r#"{"path":"a"}"#)])
                .handled
        );

        let enabled = ExecutionCoordinator::new(
            reg,
            CoordinatorOptions {
                enabled: true,
                ..Default::default()
            },
        );
        let mixed = enabled.run(&[
            call("1", "read_file", r#"{"path":"a"}"#),
            call("2", "mcp_custom", "{}"),
        ]);
        assert!(mixed.handled);
        assert!(mixed.refused);
        assert!(mixed.results.iter().all(|r| !r.ok));
    }

    #[test]
    fn coordinator_executes_granted_batch_and_journals_it() {
        let ws = temp_dir("ws");
        let jdir = temp_dir("jnl");
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read".to_owned(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            handler: Some(Arc::new(|a| Ok(format!("ok:{}", a["path"].as_str().unwrap_or(""))))),
        });
        let coord = ExecutionCoordinator::new(
            Arc::new(reg),
            CoordinatorOptions {
                enabled: true,
                workspace: ws.clone(),
                max_parallel: 2,
                journal_dir: Some(jdir.clone()),
                grants: vec![CapabilityGrant {
                    capability: "fs.read".to_owned(),
                    scope: ws.display().to_string(),
                    issuer: "operator".to_owned(),
                    budget: 5,
                    expires_unix: 0,
                }],
                ..Default::default()
            },
        );

        let p = ws.join("hello.rs");
        let res = coord.run(&[call("1", "read_file", &json!({"path": p}).to_string())]);
        assert!(res.handled);
        assert!(!res.refused);
        assert!(res.results[0].ok);
        assert_eq!(res.telemetry.unwrap().succeeded, 1);

        let rep = Journal::verify_and_recover(&jdir).unwrap();
        assert!(rep.records >= 3);

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    // ---- W17 (#94) run_proposal tests ------------------------------------

    fn proposal_registry() -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            }),
            handler: Some(Arc::new(|a| {
                Ok(format!("content:{}", a["path"].as_str().unwrap_or("")))
            })),
        });
        Arc::new(reg)
    }

    fn proposal_coord(
        ws: &std::path::Path,
        jdir: Option<PathBuf>,
        reg: Arc<ToolRegistry>,
    ) -> ExecutionCoordinator {
        ExecutionCoordinator::new(
            reg,
            CoordinatorOptions {
                enabled: true,
                workspace: ws.to_path_buf(),
                max_parallel: 2,
                journal_dir: jdir,
                grants: vec![CapabilityGrant {
                    capability: "fs.read".to_owned(),
                    scope: ws.display().to_string(),
                    issuer: "operator".to_owned(),
                    budget: 8,
                    expires_unix: 0,
                }],
                ..Default::default()
            },
        )
    }

    #[test]
    fn run_proposal_executes_valid_graph_anchors_revision_and_succeeds() {
        let ws = temp_dir("wsp");
        let jdir = temp_dir("jnlp");
        let coord = proposal_coord(&ws, Some(jdir.clone()), proposal_registry());

        // The proposal claims an identity and workspace it may not have: both
        // must be overwritten from configuration (trusted-field overwrite).
        let p = json!({
            "task": {
                "id": "t-claimed",
                "workspace": "/etc",
                "requested_outcome": "read a.txt",
                "acceptance_criteria": ["task:all_committed"],
            },
            "nodes": [
                {"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("a.txt")}},
            ],
        });
        let res = coord.run_proposal(&p.to_string());
        assert!(!res.refused, "valid proposal must run: {}", res.decline_reason);
        assert_ne!(res.task_id, "t-claimed", "claimed task id must be discarded");
        assert_eq!(res.task_state, "succeeded");
        assert!(!res.graph_digest.is_empty());

        let rec = crate::journal::reconstruct(&jdir).expect("reconstruct");
        let task = rec
            .tasks
            .get(&res.task_id)
            .expect("accepted revision anchored in journal");
        assert_eq!(task.workspace, ws.display().to_string());
        assert!(matches!(
            task.nodes.get("n1"),
            Some(crate::journal::ReconstructedNodeState::Committed { .. })
        ));

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    #[test]
    fn run_proposal_fail_closed_leaves_no_side_effects() {
        let ws = temp_dir("wsf");
        let jdir = temp_dir("jnlf");
        let coord = proposal_coord(&ws, Some(jdir.clone()), proposal_registry());

        // Invalid JSON.
        let r1 = coord.run_proposal("{not json");
        assert!(r1.refused);
        assert!(r1.decline_reason.contains("invalid proposal JSON"));

        // Unknown tool.
        let p_unknown = json!({
            "task": {"requested_outcome": "x", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{"id": "n1", "tool": "no_such_tool", "arguments": {}}],
        });
        let r2 = coord.run_proposal(&p_unknown.to_string());
        assert!(r2.refused);
        assert!(r2.decline_reason.contains("unknown tool"));

        // Criterion outside the shell-free grammar.
        let p_crit = json!({
            "task": {"requested_outcome": "x", "acceptance_criteria": ["rm -rf /"]},
            "nodes": [{"id": "n1", "tool": "read_file", "arguments": {"path": "a"}}],
        });
        let r3 = coord.run_proposal(&p_crit.to_string());
        assert!(r3.refused);
        assert!(r3
            .decline_reason
            .contains("invalid criteria or graph shape"));
        let crit_errs = r3.payload["errors"].as_array().cloned().unwrap_or_default();
        assert!(
            crit_errs
                .iter()
                .any(|e| e.as_str().unwrap_or("").contains("criterion outside grammar")),
            "grammar violation must be reported: {crit_errs:?}"
        );

        // Dependency cycle.
        let p_cycle = json!({
            "task": {"requested_outcome": "x", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [
                {"id": "n1", "tool": "read_file", "arguments": {"path": "a"}, "depends_on": ["n2"]},
                {"id": "n2", "tool": "read_file", "arguments": {"path": "b"}, "depends_on": ["n1"]},
            ],
        });
        let r4 = coord.run_proposal(&p_cycle.to_string());
        assert!(r4.refused);
        assert!(r4.decline_reason.contains("dependency cycle"));

        // Dependency on an unknown node.
        let p_ghost = json!({
            "task": {"requested_outcome": "x", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{"id": "n1", "tool": "read_file", "arguments": {"path": "a"}, "depends_on": ["ghost"]}],
        });
        let r5 = coord.run_proposal(&p_ghost.to_string());
        assert!(r5.refused);
        let ghost_errs = r5.payload["errors"].as_array().cloned().unwrap_or_default();
        assert!(
            ghost_errs
                .iter()
                .any(|e| e.as_str().unwrap_or("").contains("unknown node")),
            "unknown dependency must be reported: {ghost_errs:?}"
        );

        // Nothing was anchored and nothing executed: refused proposals never
        // reach the journal's revision anchor.
        let rec = crate::journal::reconstruct(&jdir).expect("reconstruct");
        assert!(rec.tasks.is_empty(), "no revision may be anchored for refusals");

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    #[test]
    fn run_proposal_cannot_escape_the_trusted_grant_set() {
        let ws = temp_dir("wsg");
        let jdir = temp_dir("jnlg");
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            }),
            handler: Some(Arc::new(|a| {
                Ok(format!("content:{}", a["path"].as_str().unwrap_or("")))
            })),
        });
        reg.register(ToolEntry {
            name: "write_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "write".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"],
            }),
            handler: Some(Arc::new(|_| panic!("ungranted write_file must not run"))),
        });
        let coord = proposal_coord(&ws, Some(jdir.clone()), Arc::new(reg));

        // Only fs.read is granted; the proposal's write node must be refused.
        let p = json!({
            "task": {"requested_outcome": "write", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [
                {"id": "n1", "tool": "write_file", "arguments": {"path": ws.join("out.txt"), "content": "x"}},
            ],
        });
        let res = coord.run_proposal(&p.to_string());
        assert!(res.refused, "ungranted write must be refused");

        let rec = crate::journal::reconstruct(&jdir).expect("reconstruct");
        assert!(rec.tasks.is_empty(), "refusal anchors no revision");

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    #[test]
    fn run_proposal_respects_depends_on_waves() {
        let ws = temp_dir("wsw");
        let jdir = temp_dir("jnkw");
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut reg = ToolRegistry::new();
        let o1 = Arc::clone(&order);
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            }),
            handler: Some(Arc::new(move |a| {
                o1.lock()
                    .unwrap()
                    .push(a["path"].as_str().unwrap_or("").to_owned());
                Ok("content:x".to_owned())
            })),
        });
        let coord = proposal_coord(&ws, Some(jdir.clone()), Arc::new(reg));

        // n2 depends on n1: even with max_parallel=2 the waves must order them.
        let p = json!({
            "task": {"requested_outcome": "read both", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [
                {"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("a.txt")}},
                {"id": "n2", "tool": "read_file", "arguments": {"path": ws.join("b.txt")}, "depends_on": ["n1"]},
            ],
        });
        let res = coord.run_proposal(&p.to_string());
        assert!(!res.refused, "{}", res.decline_reason);
        assert_eq!(res.task_state, "succeeded");

        let seen = order.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].ends_with("a.txt"), "dependency must run first: {seen:?}");
        assert!(seen[1].ends_with("b.txt"));

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    #[test]
    fn run_proposal_task_state_requires_every_criterion_to_pass() {
        let ws = temp_dir("wsc");
        let jdir = temp_dir("jnlc");
        let coord = proposal_coord(&ws, Some(jdir.clone()), proposal_registry());

        // The node commits but the invariant fails: "succeeded" must not be
        // reported even though every node committed (upstream: Succeeded only
        // when all acceptance criteria pass).
        let p_fail = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["invariant:file_exists:definitely-missing.txt"]},
            "nodes": [{"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("a.txt")}}],
        });
        let res = coord.run_proposal(&p_fail.to_string());
        assert!(!res.refused, "{}", res.decline_reason);
        assert_ne!(res.task_state, "succeeded", "criteria failure must not succeed");
        assert!(
            res.verification
                .iter()
                .any(|v| v["ok"] == false
                    && v["criterion"].as_str().unwrap_or("").contains("file_exists")),
            "failed criterion must be reported: {:?}", res.verification
        );

        // Same shape with a node-result criterion that passes: succeeded.
        let p_ok = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["result:n2:ok"]},
            "nodes": [{"id": "n2", "tool": "read_file", "arguments": {"path": ws.join("b.txt")}}],
        });
        let res2 = coord.run_proposal(&p_ok.to_string());
        assert!(!res2.refused, "{}", res2.decline_reason);
        assert_eq!(res2.task_state, "succeeded");

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    #[test]
    fn run_proposal_resume_replays_committed_without_side_effects() {
        let ws = temp_dir("wsrr");
        let jdir = temp_dir("jnrr");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read".to_owned(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            handler: Some(Arc::new(move |a| {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(format!("content:{}", a["path"].as_str().unwrap_or("")))
            })),
        });
        let coord = proposal_coord(&ws, Some(jdir.clone()), Arc::new(reg));

        let p = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("a.txt")}}],
        });
        let res = coord.run_proposal(&p.to_string());
        assert!(!res.refused, "{}", res.decline_reason);
        assert_eq!(res.task_state, "succeeded");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let mut resume = p.clone();
        resume["resume_task_id"] = json!(res.task_id);
        let res2 = coord.run_proposal(&resume.to_string());
        assert!(!res2.refused, "{}", res2.decline_reason);
        assert_eq!(res2.task_id, res.task_id);
        assert_eq!(res2.task_state, "succeeded");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "committed node must not re-execute");
        assert!(res2.revision_number >= res.revision_number);

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    #[test]
    fn run_proposal_cannot_replace_committed_node() {
        let ws = temp_dir("wsic");
        let jdir = temp_dir("jnic");
        let coord = proposal_coord(&ws, Some(jdir.clone()), proposal_registry());

        let p = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("a.txt")}}],
        });
        let res = coord.run_proposal(&p.to_string());
        assert!(!res.refused, "{}", res.decline_reason);

        let mut resume = p.clone();
        resume["resume_task_id"] = json!(res.task_id);
        resume["nodes"] = json!([
            {"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("a.txt")}},
            {"id": "n2", "tool": "read_file", "arguments": {"path": ws.join("b.txt")}, "replaces": "n1"},
        ]);
        let r = coord.run_proposal(&resume.to_string());
        assert!(r.refused, "committed node must be immutable");
        let errs = r.payload["errors"].as_array().cloned().unwrap_or_default();
        assert!(
            errs.iter().any(|e| e.as_str().unwrap_or("").contains("immutable")),
            "{errs:?}"
        );

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    #[test]
    fn run_proposal_failed_node_is_replaceable() {
        let ws = temp_dir("wsfr");
        let jdir = temp_dir("jnfr");
        let bad = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let good = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let b = Arc::clone(&bad);
        let g = Arc::clone(&good);
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read".to_owned(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            handler: Some(Arc::new(move |a| {
                let path = a["path"].as_str().unwrap_or("");
                if path.ends_with("bad.txt") {
                    b.fetch_add(1, Ordering::SeqCst);
                    Err("boom".to_owned())
                } else {
                    g.fetch_add(1, Ordering::SeqCst);
                    Ok(format!("content:{path}"))
                }
            })),
        });
        let coord = proposal_coord(&ws, Some(jdir.clone()), Arc::new(reg));

        let p = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("bad.txt")}}],
        });
        let res = coord.run_proposal(&p.to_string());
        assert!(!res.refused, "{}", res.decline_reason);
        assert_ne!(res.task_state, "succeeded");
        assert_eq!(bad.load(Ordering::SeqCst), 1);

        // Round 2: the failed node is replaced by a working one. The target
        // lives only in the journal, which the resume path must accept.
        let mut resume = p.clone();
        resume["resume_task_id"] = json!(res.task_id);
        resume["nodes"] = json!([
            {"id": "n2", "tool": "read_file", "arguments": {"path": ws.join("good.txt")}, "replaces": "n1"},
        ]);
        let res2 = coord.run_proposal(&resume.to_string());
        assert!(!res2.refused, "{}", res2.decline_reason);
        assert_eq!(res2.task_state, "succeeded");
        assert_eq!(res2.task_id, res.task_id);
        assert_eq!(good.load(Ordering::SeqCst), 1);

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }

    #[test]
    fn run_proposal_requires_a_durable_journal() {
        let ws = temp_dir("wsj");
        let coord = proposal_coord(&ws, None, proposal_registry());
        let p = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("a.txt")}}],
        });
        let res = coord.run_proposal(&p.to_string());
        assert!(res.refused);
        assert!(res.decline_reason.contains("journal directory"));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn run_proposal_enforces_node_acceptance_checks() {
        let ws = temp_dir("ws_nchk");
        let jdir = temp_dir("j_nchk");
        fs::write(ws.join("a.txt"), "ok-content").unwrap();
        let coord = proposal_coord(&ws, Some(jdir.clone()), proposal_registry());

        // Passing node check commits.
        let p_ok = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{
                "id": "n1",
                "tool": "read_file",
                "arguments": {"path": ws.join("a.txt")},
                "acceptance_checks": ["file_contains:a.txt||ok-content"]
            }],
        });
        let r_ok = coord.run_proposal(&p_ok.to_string());
        assert!(!r_ok.refused, "{}", r_ok.decline_reason);
        assert_eq!(r_ok.task_state, "succeeded");

        // Failing node check marks node failed and blocks task success.
        let p_fail = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{
                "id": "n1",
                "tool": "read_file",
                "arguments": {"path": ws.join("a.txt")},
                "acceptance_checks": ["file_contains:a.txt||missing-needle"]
            }],
        });
        let r_fail = coord.run_proposal(&p_fail.to_string());
        assert!(!r_fail.refused, "{}", r_fail.decline_reason);
        assert_ne!(r_fail.task_state, "succeeded");

        // Invalid shell check is refused before execution.
        let p_bad = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{
                "id": "n1",
                "tool": "read_file",
                "arguments": {"path": ws.join("a.txt")},
                "acceptance_checks": ["shell:true"]
            }],
        });
        let r_bad = coord.run_proposal(&p_bad.to_string());
        assert!(r_bad.refused);

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&jdir);
    }
}
