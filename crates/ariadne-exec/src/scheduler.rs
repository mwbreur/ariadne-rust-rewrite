//! Conflict-aware parallel wave scheduler with durable pre-effect barriers and cancellation.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use ariadne_tools::ToolRegistry;
use ariadne_tools::contract::scopes_conflict;

use crate::ExecError;
use crate::artifact::{ArtifactStore, DEFAULT_ARTIFACT_THRESHOLD_BYTES};
use crate::graph::{
    ExecutionGraph, ExecutionNode, OperationOutcome, OperationStatus, ResourceGate,
};
use crate::journal::{Durability, Journal, JournalEntryKind};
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
}

impl Default for SchedulerOptions {
    fn default() -> Self {
        Self {
            max_parallel: 1,
            gate: ResourceGate::default(),
            artifact_threshold_bytes: DEFAULT_ARTIFACT_THRESHOLD_BYTES,
            external_cancels: Vec::new(),
            verify_adapters: Vec::new(),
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
}

/// Group nodes into ordered waves where no two nodes inside a wave conflict.
pub fn partition_waves(nodes: &[ExecutionNode], max_parallel: usize) -> Vec<Vec<usize>> {
    let cap = max_parallel.max(1);
    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();

    for (idx, node) in nodes.iter().enumerate() {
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
        let waves = partition_waves(&graph.nodes, max_par);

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

            if opts.is_cancelled() {
                for &idx in wave {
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

            let has_mut = wave.iter().any(|&idx| graph.nodes[idx].contract.mutates());
            if has_mut && let Some(j) = journal.as_deref_mut() {
                let ids: Vec<String> = wave
                    .iter()
                    .map(|&idx| graph.nodes[idx].id.clone())
                    .collect();
                j.append(
                    &graph.task_id,
                    JournalEntryKind::PreEffectBarrier { node_ids: ids },
                    Durability::Sync,
                )?;
            }

            let wave_results: Vec<(usize, OperationOutcome)> = if wave.len() == 1 {
                let idx = wave[0];
                let node = &graph.nodes[idx];
                vec![(
                    idx,
                    run_one_node(registry, node, artifacts, opts.artifact_threshold_bytes),
                )]
            } else {
                std::thread::scope(|s| {
                    let handles: Vec<_> = wave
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

        if let Some(j) = journal {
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
