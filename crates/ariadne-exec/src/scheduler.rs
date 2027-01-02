//! Conflict-aware parallel wave scheduler with durable pre-effect barriers and cancellation.

use std::path::Path;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ariadne_tools::ToolRegistry;
use ariadne_tools::contract::scopes_conflict;

use serde_json::Value;

use crate::ExecError;
use crate::artifact::{ArtifactStore, DEFAULT_ARTIFACT_THRESHOLD_BYTES};
use crate::graph::{
    ExecutionGraph, ExecutionNode, OperationOutcome, OperationStatus, ResourceGate,
};
use crate::journal::{Durability, Journal, JournalEntryKind};
use crate::proposal::ProposalSpec;
use crate::telemetry::BatchTelemetry;
use crate::trace::{ExecutionTrace, TraceSpan};

#[derive(Debug, Clone)]
pub struct SchedulerOptions {
    pub max_parallel: usize,
    pub gate: ResourceGate,
    pub artifact_threshold_bytes: usize,
    pub external_cancels: Vec<Arc<AtomicBool>>,
    /// Wave 7 commit gate (issue #31): independent adapters that must verify
    /// every successful mutating node before its results are committed.
    /// Empty disables the gate entirely (current behaviour).
    pub verify_adapters: Vec<crate::verifier::VerifyAdapter>,
    /// W17 (#94) proposal-mode sidecar inputs; `None` runs the validated batch
    /// path unchanged. The coordinator fills this from `parse_proposal` plus
    /// the node/graph digests and the resume reconstruction.
    pub proposal: Option<ProposalRun>,
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        Self {
            max_parallel: 1,
            gate: ResourceGate::default(),
            artifact_threshold_bytes: DEFAULT_ARTIFACT_THRESHOLD_BYTES,
            external_cancels: Vec::new(),
            verify_adapters: Vec::new(),
            proposal: None,
        }
    }
}

impl SchedulerOptions {
    fn is_cancelled(&self) -> bool {
        self.external_cancels
            .iter()
            .any(|f| f.load(Ordering::SeqCst))
    }
}
#[derive(Debug, Clone)]
pub struct ScheduleResult {
    pub outcomes: Vec<OperationOutcome>,
    pub telemetry: BatchTelemetry,
    pub trace: ExecutionTrace,
    /// Proposal mode only: final task state ("succeeded"/"partial"/"failed"/
    /// "cancelled"/"needs_recovery"); `None` on the batch path.
    pub task_state: Option<String>,
    /// Proposal mode only: per-criterion evaluation entries (upstream
    /// `task_verification`); empty on the batch path.
    pub task_verification: Vec<Value>,
    /// Proposal mode only: whole-graph definition digest; empty otherwise.
    pub graph_digest: String,
}

/// Proposal-mode inputs the scheduler does not derive itself (upstream carries
/// these on `ExecutionGraph`; this port keeps them sidecar so the validated
/// batch path and its riding tests stay byte-identical).
#[derive(Debug, Clone)]
pub struct ProposalRun {
    pub spec: ProposalSpec,
    pub meta: crate::proposal::TaskMeta,
    /// Whole-graph canonical digest; anchors `GraphRevisionAccepted` and keys
    /// the task verification id.
    pub graph_digest: String,
    /// Node ids already committed for this task id from a previous round
    /// (resume): replayed from the journal, never re-executed.
    pub pre_committed: Vec<String>,
}

/// Group nodes into ordered waves where no two nodes inside a wave conflict.
pub fn partition_waves(nodes: &[ExecutionNode], max_parallel: usize) -> Vec<Vec<usize>> {
    let all: Vec<usize> = (0..nodes.len()).collect();
    split_by_conflicts(nodes, &all, max_parallel)
}

fn split_by_conflicts(
    nodes: &[ExecutionNode],
    idxs: &[usize],
    max_parallel: usize,
) -> Vec<Vec<usize>> {
    let cap = max_parallel.max(1);
    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();

    for &idx in idxs {
        let node = &nodes[idx];
        let conflicts = cur.is_empty()
            || node.scope.exclusive
            || cur.len() >= cap
            || cur
                .iter()
                .any(|&prev| scopes_conflict(&nodes[prev].scope, &node.scope));
        if !cur.is_empty() && conflicts {
            waves.push(std::mem::take(&mut cur));
        }
        cur.push(idx);
        if node.scope.exclusive || cap == 1 {
            waves.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        waves.push(cur);
    }
    waves
}

/// Proposal-mode wave split (upstream `partition_waves`): dependency levels
/// from the `depends_on` sidecar first, then conflict splitting within each
/// level. Pre-committed nodes are scheduled too — the run loop replays them
/// without executing, keeping positions stable across resumes. Unknown deps
/// cannot reach here (the coordinator rejects them); defensively, unresolved
/// nodes (cycles) go to the last wave.
pub fn partition_proposal_waves(
    nodes: &[ExecutionNode],
    spec: &ProposalSpec,
    max_parallel: usize,
) -> Vec<Vec<usize>> {
    let n = nodes.len();
    let mut index_of: HashMap<&str, usize> = HashMap::new();
    for (i, node) in nodes.iter().enumerate() {
        index_of.insert(node.id.as_str(), i);
    }
    let mut level: Vec<i64> = vec![-1; n];
    loop {
        let mut progress = false;
        for i in 0..n {
            if level[i] >= 0 {
                continue;
            }
            let deps: Vec<String> = spec
                .nodes
                .get(i)
                .map(|s| s.depends_on.clone())
                .unwrap_or_default();
            let ready = deps
                .iter()
                .all(|d| index_of.get(d.as_str()).is_none_or(|&j| level[j] >= 0));
            if !ready {
                continue;
            }
            level[i] = deps
                .iter()
                .filter_map(|d| index_of.get(d.as_str()))
                .map(|&j| level[j])
                .max()
                .map_or(0, |m| m + 1);
            progress = true;
        }
        if !progress {
            break;
        }
    }
    let tail = level.iter().copied().max().unwrap_or(0).max(0) + 1;
    for l in level.iter_mut() {
        if *l < 0 {
            *l = tail;
        }
    }
    let mut by_level: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (i, &l) in level.iter().enumerate().take(n) {
        by_level.entry(l).or_default().push(i);
    }
    let mut waves = Vec::new();
    for (_, idxs) in by_level {
        waves.extend(split_by_conflicts(nodes, &idxs, max_parallel));
    }
    waves
}

pub struct Scheduler;

impl Scheduler {
    pub fn run_graph(
        registry: &ToolRegistry,
        graph: &ExecutionGraph,
        opts: &SchedulerOptions,
        mut journal: Option<&mut Journal>,
        artifacts: Option<&ArtifactStore>,
    ) -> Result<ScheduleResult, ExecError> {
        let batch_start = Instant::now();
        let max_par = opts.gate.clamp(opts.max_parallel);
        // W17 (#94) proposal mode: dependency-ordered waves plus replay of
        // nodes committed in an earlier round; the batch path is untouched.
        let pre_committed: Option<std::collections::HashSet<String>> = opts
            .proposal
            .as_ref()
            .map(|p| p.pre_committed.iter().cloned().collect());
        let mut committed_now = vec![false; graph.nodes.len()];
        let waves = match &opts.proposal {
            Some(pr) => partition_proposal_waves(&graph.nodes, &pr.spec, max_par),
            None => partition_waves(&graph.nodes, max_par),
        };

        if let Some(j) = journal.as_deref_mut() {
            j.append(
                &graph.task_id,
                JournalEntryKind::BatchStarted {
                    node_count: graph.nodes.len(),
                    source_revision: graph.source_revision.clone(),
                },
                Durability::Buffered,
            )?;
        }

        let mut indexed_outcomes: Vec<(usize, OperationOutcome)> =
            Vec::with_capacity(graph.nodes.len());
        let mut spans: Vec<TraceSpan> = Vec::with_capacity(graph.nodes.len());
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        let mut cancelled = 0usize;
        let mut waves_run = 0usize;

        for wave in &waves {
            waves_run += 1;
            let wave_start_ms = batch_start.elapsed().as_millis() as u64;

            // Proposal mode: pre-committed nodes are never re-executed (no side
            // effects); the durable record from the earlier round stands.
            let (to_run, replayed): (Vec<usize>, Vec<usize>) = match &pre_committed {
                Some(set) => wave
                    .iter()
                    .copied()
                    .partition(|&idx| !set.contains(&graph.nodes[idx].id)),
                None => (wave.clone(), Vec::new()),
            };
            for &idx in &replayed {
                committed_now[idx] = true;
                let node = &graph.nodes[idx];
                succeeded += 1;
                if let Some(j) = journal.as_deref_mut() {
                    j.append(
                        &graph.task_id,
                        JournalEntryKind::NodeCompleted {
                            node_id: node.id.clone(),
                            tool: node.tool.clone(),
                            status: "succeeded".to_owned(),
                            duration_ms: 0,
                            artifact_hash: None,
                        },
                        Durability::Buffered,
                    )?;
                }
                spans.push(TraceSpan {
                    span_id: format!("{}-{}", graph.task_id, node.id),
                    parent_span_id: None,
                    node_id: node.id.clone(),
                    tool: node.tool.clone(),
                    effect: node.contract.effect,
                    status: OperationStatus::Succeeded,
                    started_ms: wave_start_ms,
                    duration_ms: 0,
                    artifact_hash: None,
                });
                indexed_outcomes.push((
                    node.call_index,
                    OperationOutcome {
                        node_id: node.id.clone(),
                        tool: node.tool.clone(),
                        status: OperationStatus::Succeeded,
                        output: serde_json::json!({ "pre_committed": true }).to_string(),
                        duration_ms: 0,
                        artifact_hash: None,
                        contract: node.contract,
                    },
                ));
            }

            if opts.is_cancelled() {
                for &idx in &to_run {
                    let node = &graph.nodes[idx];
                    cancelled += 1;
                    let outcome = OperationOutcome {
                        node_id: node.id.clone(),
                        tool: node.tool.clone(),
                        status: OperationStatus::Cancelled,
                        output: serde_json::json!({ "error": "cancelled before execution" })
                            .to_string(),
                        duration_ms: 0,
                        artifact_hash: None,
                        contract: node.contract,
                    };
                    if let Some(j) = journal.as_deref_mut() {
                        j.append(
                            &graph.task_id,
                            JournalEntryKind::NodeCompleted {
                                node_id: node.id.clone(),
                                tool: node.tool.clone(),
                                status: "cancelled".to_owned(),
                                duration_ms: 0,
                                artifact_hash: None,
                            },
                            Durability::Buffered,
                        )?;
                    }
                    spans.push(TraceSpan {
                        span_id: format!("{}-{}", graph.task_id, node.id),
                        parent_span_id: None,
                        node_id: node.id.clone(),
                        tool: node.tool.clone(),
                        effect: node.contract.effect,
                        status: OperationStatus::Cancelled,
                        started_ms: wave_start_ms,
                        duration_ms: 0,
                        artifact_hash: None,
                    });
                    indexed_outcomes.push((node.call_index, outcome));
                }
                continue;
            }

            // Proposal mode: anchor each to-be-run node's definition digest
            // before any effect (upstream per-node `definition_digest`).
            if let Some(pr) = &opts.proposal {
                for &idx in &to_run {
                    let node = &graph.nodes[idx];
                    let node_spec = pr.spec.nodes.get(idx).cloned().unwrap_or_default();
                    if let Some(j) = journal.as_deref_mut() {
                        j.append(
                            &graph.task_id,
                            JournalEntryKind::NodeDigestRecorded {
                                node_id: node.id.clone(),
                                digest: crate::proposal::node_digest(node, &node_spec),
                            },
                            Durability::Buffered,
                        )?;
                    }
                }
            }
            let has_mut = to_run.iter().any(|&idx| graph.nodes[idx].contract.mutates());
            if has_mut && let Some(j) = journal.as_deref_mut() {
                // Only nodes about to run belong in the barrier; replayed
                // pre-committed nodes have no effects in flight.
                let ids: Vec<String> = to_run
                    .iter()
                    .map(|&idx| graph.nodes[idx].id.clone())
                    .collect();
                j.append(
                    &graph.task_id,
                    JournalEntryKind::PreEffectBarrier { node_ids: ids },
                    Durability::Sync,
                )?;
            }

            let wave_results: Vec<(usize, OperationOutcome)> = if to_run.len() == 1 {
                let idx = to_run[0];
                let node = &graph.nodes[idx];
                vec![(
                    idx,
                    run_one_node(registry, node, artifacts, opts.artifact_threshold_bytes),
                )]
            } else {
                std::thread::scope(|s| {
                    let handles: Vec<_> = to_run
                        .iter()
                        .map(|&idx| {
                            let node = &graph.nodes[idx];
                            let thresh = opts.artifact_threshold_bytes;
                            s.spawn(move || (idx, run_one_node(registry, node, artifacts, thresh)))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("scheduler worker thread panicked"))
                        .collect()
                })
            };

            for (idx, mut outcome) in wave_results {
                let node = &graph.nodes[idx];
                // Wave 7 commit gate: the tool's own success is never trusted.
                // Independent adapters must verify the effects before commit;
                // a rejected node becomes Failed with the reason surfaced. A
                // JournalFailed gate (issue #41: required transitions could not
                // be made durable) is demoted too — never claimed committed.
                if !opts.verify_adapters.is_empty()
                    && node.contract.mutates()
                    && outcome.status == OperationStatus::Succeeded
                {
                    let gate = {
                        let ctx = crate::verifier::GateContext {
                            workspace: Path::new(&graph.workspace),
                            node,
                            outcome: &outcome,
                            cancels: opts.external_cancels.clone(),
                        };
                        crate::verifier::commit_gate(
                            &opts.verify_adapters,
                            &ctx,
                            journal.as_deref_mut(),
                            &graph.task_id,
                        )
                    };
                    if gate.state == crate::verifier::GateState::NodeFailed
                        || gate.state == crate::verifier::GateState::JournalFailed
                    {
                        let reason = gate.report_reason().unwrap_or("check failed").to_owned();
                        outcome.output = format!(
                            "[commit-gate] {reason}\n--- tool output ---\n{}",
                            outcome.output
                        );
                        outcome.status = OperationStatus::Failed;
                    }
                }
                // Proposal mode: enforce per-node output budget and shell-free
                // node acceptance checks before committing the node.
                if let Some(pr) = &opts.proposal
                    && let Some(node_spec) = pr.spec.nodes.get(idx)
                {
                    if let Some(max_bytes) = node_spec.budget.max_output_bytes
                        && (outcome.output.len() as u64) > max_bytes
                    {
                        let mut cut = (max_bytes as usize).min(outcome.output.len());
                        while cut > 0 && !outcome.output.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        outcome.output.truncate(cut);
                        outcome.output.push_str("\n[output truncated to node budget]");
                    }
                    if outcome.status == OperationStatus::Succeeded
                        && !node_spec.acceptance_checks.is_empty()
                    {
                        let checks = crate::verifier::evaluate_node_acceptance_checks(
                            &node_spec.acceptance_checks,
                            Path::new(&graph.workspace),
                        );
                        if let Some(fail) = checks.iter().find(|r| !r.ok) {
                            if let Some(j) = journal.as_deref_mut() {
                                let _ = j.append(
                                    &graph.task_id,
                                    JournalEntryKind::NodeCheckFailed {
                                        node_id: node.id.clone(),
                                        adapter: "acceptance_check".to_owned(),
                                        reason: fail.evidence.clone(),
                                    },
                                    Durability::Buffered,
                                );
                            }
                            outcome.output = format!(
                                "[acceptance-check] {}\n--- tool output ---\n{}",
                                fail.evidence, outcome.output
                            );
                            outcome.status = OperationStatus::Failed;
                        }
                    }
                }
                // Proposal mode: a succeeded node that bypassed the commit gate
                // (no adapters, or non-mutating) is committed here; when the
                // gate ran it already recorded NodeVerified + NodeCommitted.
                if opts.proposal.is_some() && outcome.status == OperationStatus::Succeeded {
                    committed_now[idx] = true;
                    let via_gate = !opts.verify_adapters.is_empty() && node.contract.mutates();
                    if !via_gate && let Some(j) = journal.as_deref_mut() {
                        j.append(
                            &graph.task_id,
                            JournalEntryKind::NodeCommitted {
                                node_id: node.id.clone(),
                            },
                            Durability::Buffered,
                        )?;
                    }
                }
                let status_str = match outcome.status {
                    OperationStatus::Succeeded => {
                        succeeded += 1;
                        "succeeded"
                    }
                    OperationStatus::Failed => {
                        failed += 1;
                        "failed"
                    }
                    OperationStatus::Refused => {
                        failed += 1;
                        "refused"
                    }
                    OperationStatus::Cancelled => {
                        cancelled += 1;
                        "cancelled"
                    }
                };
                if let Some(j) = journal.as_deref_mut() {
                    j.append(
                        &graph.task_id,
                        JournalEntryKind::NodeCompleted {
                            node_id: node.id.clone(),
                            tool: node.tool.clone(),
                            status: status_str.to_owned(),
                            duration_ms: outcome.duration_ms,
                            artifact_hash: outcome.artifact_hash.clone(),
                        },
                        Durability::Buffered,
                    )?;
                }
                spans.push(TraceSpan {
                    span_id: format!("{}-{}", graph.task_id, node.id),
                    parent_span_id: None,
                    node_id: node.id.clone(),
                    tool: node.tool.clone(),
                    effect: node.contract.effect,
                    status: outcome.status,
                    started_ms: wave_start_ms,
                    duration_ms: outcome.duration_ms,
                    artifact_hash: outcome.artifact_hash.clone(),
                });
                indexed_outcomes.push((node.call_index, outcome));
            }
        }

        indexed_outcomes.sort_by_key(|(call_idx, _)| *call_idx);
        let outcomes: Vec<OperationOutcome> =
            indexed_outcomes.into_iter().map(|(_, o)| o).collect();
        let total_ms = batch_start.elapsed().as_millis() as u64;

        if let Some(j) = journal.as_deref_mut() {
            j.append(
                &graph.task_id,
                JournalEntryKind::BatchFinished {
                    succeeded,
                    failed,
                    cancelled,
                    total_ms,
                },
                Durability::Buffered,
            )?;
        }

        // ---- W17 (#94): task-level acceptance evaluation (upstream 1369-1480) ----
        let mut task_state: Option<String> = None;
        let mut task_verification: Vec<Value> = Vec::new();
        let graph_digest_out = opts
            .proposal
            .as_ref()
            .map(|p| p.graph_digest.clone())
            .unwrap_or_default();
        if let Some(pr) = &opts.proposal {
            let cancelled_run = opts.is_cancelled();
            let mut all_passed = true;
            let mut unclean = false;
            if !cancelled_run {
                // Cross-check in-memory commitments against the durable journal
                // (upstream `reconstruct`): divergence fails closed — a task
                // whose records do not match what ran may not claim Succeeded.
                if let Some(j) = journal.as_deref() {
                    match crate::journal::reconstruct(j.dir()) {
                        Ok(rec) => {
                            unclean = !rec.clean;
                            match rec.tasks.get(&graph.task_id) {
                                Some(t) => {
                                    for (idx, node) in graph.nodes.iter().enumerate() {
                                        let recorded = matches!(
                                            t.nodes.get(&node.id),
                                            Some(crate::journal::ReconstructedNodeState::Committed { .. })
                                        );
                                        if recorded != committed_now[idx] {
                                            all_passed = false;
                                        }
                                    }
                                }
                                None => all_passed = false,
                            }
                        }
                        Err(_) => all_passed = false,
                    }
                } else {
                    // Proposal mode without a journal cannot anchor verification.
                    all_passed = false;
                }

                let verification_id = format!("{}:task-v", pr.graph_digest);
                if let Some(j) = journal.as_deref_mut() {
                    j.append(
                        &graph.task_id,
                        JournalEntryKind::TaskVerifying {
                            verification_id: verification_id.clone(),
                            checks: pr.meta.acceptance_criteria.clone(),
                            verifier: "task_criteria".to_owned(),
                        },
                        Durability::Buffered,
                    )?;
                } else {
                    all_passed = false;
                }

                let commitment: Vec<(String, bool)> = graph
                    .nodes
                    .iter()
                    .enumerate()
                    .map(|(idx, node)| (node.id.clone(), committed_now[idx]))
                    .collect();
                for result in crate::verifier::evaluate_task_criteria(
                    &pr.meta.acceptance_criteria,
                    &commitment,
                    Path::new(&graph.workspace),
                ) {
                    let kind = if result.ok {
                        JournalEntryKind::TaskCheckPassed {
                            verification_id: verification_id.clone(),
                            criterion: result.criterion.clone(),
                            evidence: result.evidence.clone(),
                            verifier: "task_criteria".to_owned(),
                        }
                    } else {
                        all_passed = false;
                        JournalEntryKind::TaskCheckFailed {
                            verification_id: verification_id.clone(),
                            criterion: result.criterion.clone(),
                            evidence: result.evidence.clone(),
                            verifier: "task_criteria".to_owned(),
                        }
                    };
                    if let Some(j) = journal.as_deref_mut() {
                        j.append(&graph.task_id, kind, Durability::Buffered)?;
                    } else {
                        all_passed = false;
                    }
                    task_verification.push(serde_json::json!({
                        "criterion": result.criterion,
                        "ok": result.ok,
                        "evidence": result.evidence,
                        "verifier": "task_criteria",
                    }));
                }
            }

            let committed_count = committed_now.iter().filter(|&&c| c).count();
            let total = graph.nodes.len();
            let state = if cancelled_run {
                "cancelled".to_owned()
            } else if unclean {
                "needs_recovery".to_owned()
            } else if committed_count == total && all_passed {
                "succeeded".to_owned()
            } else if committed_count == 0 {
                "failed".to_owned()
            } else {
                "partial".to_owned()
            };
            task_state = Some(state.clone());
            if let Some(j) = journal {
                j.append(
                    &graph.task_id,
                    JournalEntryKind::TaskTerminal {
                        committed: committed_count,
                        total,
                        state,
                        graph_digest: pr.graph_digest.clone(),
                    },
                    Durability::Sync,
                )?;
            } else {
                task_state = Some("needs_recovery".to_owned());
            }
        }

        let telemetry = BatchTelemetry {
            task_id: graph.task_id.clone(),
            total_nodes: outcomes.len(),
            succeeded,
            failed,
            refused: 0,
            cancelled,
            parallel_waves: waves_run,
            total_ms,
        };
        let trace = ExecutionTrace {
            task_id: graph.task_id.clone(),
            source_revision: graph.source_revision.clone(),
            spans,
        };

        Ok(ScheduleResult {
            outcomes,
            telemetry,
            trace,
            task_state,
            task_verification,
            graph_digest: graph_digest_out,
        })
    }
}

fn run_one_node(
    registry: &ToolRegistry,
    node: &ExecutionNode,
    artifacts: Option<&ArtifactStore>,
    threshold_bytes: usize,
) -> OperationOutcome {
    let start = Instant::now();
    let res = registry.execute(&node.tool, &node.raw_args);
    let duration_ms = start.elapsed().as_millis() as u64;
    let artifact_hash = if res.output.len() > threshold_bytes
        && let Some(store) = artifacts
    {
        store.store(res.output.as_bytes()).ok().map(|r| r.sha256)
    } else {
        None
    };
    OperationOutcome {
        node_id: node.id.clone(),
        tool: node.tool.clone(),
        status: if res.ok {
            OperationStatus::Succeeded
        } else {
            OperationStatus::Failed
        },
        output: res.output,
        duration_ms,
        artifact_hash,
        contract: node.contract,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use ariadne_tools::ToolEntry;
    use ariadne_tools::contract::{builtin_contract, resolve_scope};
    use serde_json::json;

    use super::*;

    #[test]
    fn non_conflicting_reads_run_in_parallel_and_conflicting_writes_serialize() {
        let barrier = Arc::new(Barrier::new(2));
        let mut reg = ToolRegistry::new();
        let b1 = Arc::clone(&barrier);
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "parallel read".to_owned(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            handler: Some(Arc::new(move |args| {
                // Only unblocks if both reads actually execute concurrently.
                b1.wait();
                Ok(format!("read {}", args["path"].as_str().unwrap_or("")))
            })),
        });

        let c = builtin_contract("read_file");
        let n0_args = json!({"path": "/tmp/a.rs"});
        let n1_args = json!({"path": "/tmp/b.rs"});
        let graph = ExecutionGraph {
            task_id: "t-par".to_owned(),
            workspace: "/tmp".to_owned(),
            source_revision: String::new(),
            nodes: vec![
                ExecutionNode {
                    id: "n0".to_owned(),
                    call_index: 0,
                    tool: "read_file".to_owned(),
                    toolset: "fs".to_owned(),
                    raw_args: n0_args.to_string(),
                    scope: resolve_scope(&c, "read_file", "fs", &n0_args),
                    args: n0_args,
                    contract: c,
                },
                ExecutionNode {
                    id: "n1".to_owned(),
                    call_index: 1,
                    tool: "read_file".to_owned(),
                    toolset: "fs".to_owned(),
                    raw_args: n1_args.to_string(),
                    scope: resolve_scope(&c, "read_file", "fs", &n1_args),
                    args: n1_args,
                    contract: c,
                },
            ],
            grants: vec![],
        };

        let opts = SchedulerOptions {
            max_parallel: 2,
            gate: ResourceGate { max_parallel: 4 },
            ..Default::default()
        };
        let res = Scheduler::run_graph(&reg, &graph, &opts, None, None).unwrap();
        assert_eq!(res.telemetry.parallel_waves, 1);
        assert_eq!(res.telemetry.succeeded, 2);
        assert_eq!(res.outcomes[0].output, "read /tmp/a.rs");
        assert_eq!(res.outcomes[1].output, "read /tmp/b.rs");

        // Conflicting writes must split into 2 waves.
        let wc = builtin_contract("write_file");
        let w_args = json!({"path": "/tmp/same.rs", "content": "x"});
        let w_nodes = vec![
            ExecutionNode {
                id: "w0".to_owned(),
                call_index: 0,
                tool: "write_file".to_owned(),
                toolset: "fs".to_owned(),
                raw_args: w_args.to_string(),
                scope: resolve_scope(&wc, "write_file", "fs", &w_args),
                args: w_args.clone(),
                contract: wc,
            },
            ExecutionNode {
                id: "w1".to_owned(),
                call_index: 1,
                tool: "write_file".to_owned(),
                toolset: "fs".to_owned(),
                raw_args: w_args.to_string(),
                scope: resolve_scope(&wc, "write_file", "fs", &w_args),
                args: w_args,
                contract: wc,
            },
        ];
        assert_eq!(partition_waves(&w_nodes, 4).len(), 2);
    }

    #[test]
    fn external_cancel_prevents_execution() {
        let cancel = Arc::new(AtomicBool::new(true));
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "should not run".to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(Arc::new(|_| panic!("must not execute when cancelled"))),
        });
        let c = builtin_contract("read_file");
        let args = json!({"path": "/tmp/a.rs"});
        let graph = ExecutionGraph {
            task_id: "t-cancel".to_owned(),
            workspace: "/tmp".to_owned(),
            source_revision: String::new(),
            nodes: vec![ExecutionNode {
                id: "n0".to_owned(),
                call_index: 0,
                tool: "read_file".to_owned(),
                toolset: "fs".to_owned(),
                raw_args: args.to_string(),
                scope: resolve_scope(&c, "read_file", "fs", &args),
                args,
                contract: c,
            }],
            grants: vec![],
        };
        let opts = SchedulerOptions {
            external_cancels: vec![cancel],
            ..Default::default()
        };
        let res = Scheduler::run_graph(&reg, &graph, &opts, None, None).unwrap();
        assert_eq!(res.telemetry.cancelled, 1);
        assert_eq!(res.outcomes[0].status, OperationStatus::Cancelled);
    }
}
