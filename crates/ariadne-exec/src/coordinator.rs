//! Single dispatch seam adapting tool-call batches into validated, journaled execution graphs.

use std::path::PathBuf;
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
}
