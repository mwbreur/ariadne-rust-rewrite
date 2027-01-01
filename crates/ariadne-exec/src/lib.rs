//! Execution Fabric core: capability grants, symlink-aware validation,
//! conflict-aware parallel wave scheduler, content-addressed artifacts, and
//! crash-recoverable hash-chained WAL.

pub mod artifact;
pub mod coordinator;
pub mod graph;
pub mod journal;
pub mod proposal;
pub mod sandbox;
pub mod scheduler;
pub mod telemetry;
pub mod trace;
pub mod validate;
pub mod verifier;

pub use ariadne_tools::contract;
pub use artifact::{ArtifactRef, ArtifactStore, DEFAULT_ARTIFACT_THRESHOLD_BYTES};
pub use coordinator::{
    CoordinationResult, CoordinatorOptions, ExecutionCoordinator, ProposalResult,
};
pub use graph::{
    CapabilityGrant, ExecutionGraph, ExecutionNode, ExecutionProfile, OperationOutcome,
    OperationStatus, ResourceGate, grants_from_config, narrow_child_grants,
    parse_execution_profile, resolve_git_revision,
};
pub use journal::{
    Durability, GENESIS_HASH, Journal, JournalEntryKind, JournalRecord, JournalReport,
    ReconstructedNodeState, ReconstructedTask, Reconstruction, RecoveryStatus, new_task_id,
    reconstruct, scan_records,
};
pub use proposal::{
    PROPOSAL_TOOL_NAME, NodeSpec, ProposalDraft, ProposalNode, ProposalSpec, ProposalTask,
    TaskMeta, graph_digest, node_digest, parse_proposal, proposal_tool_entry, spec_from_draft,
    task_meta_from_draft,
};
pub use sandbox::{
    SandboxEnforcement, SandboxError, SandboxPolicy, SandboxedProcess, ShellSandboxLauncher,
    platform_refusal_reason, sandbox_capability_summary, sandbox_policy_from_grants,
    spawn_sandboxed,
};
pub use scheduler::{
    ProposalRun, ScheduleResult, Scheduler, SchedulerOptions, partition_proposal_waves,
    partition_waves,
};
pub use telemetry::BatchTelemetry;
pub use trace::{ExecutionTrace, TraceSpan};
pub use validate::{
    TRUSTED_ISSUERS, ValidationError, required_capability, scope_contains_path, validate_grant,
    validate_graph,
};
pub use verifier::{
    CommitGateResult, GateCheckReport, GateContext, GateState, VerifyAdapter, commit_gate,
    gate_adapters_from_config, parse_task_criterion, evaluate_task_criteria, TaskCriterion,
    TaskCriterionKind, TaskCriterionResult,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("integrity error: {0}")]
    Integrity(String),
}
