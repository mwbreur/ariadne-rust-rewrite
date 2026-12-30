//! Causal execution trace spans recorded per batch.

use ariadne_tools::contract::Effect;
use serde::{Deserialize, Serialize};

use crate::graph::OperationStatus;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceSpan {
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub node_id: String,
    pub tool: String,
    pub effect: Effect,
    pub status: OperationStatus,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub artifact_hash: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTrace {
    pub task_id: String,
    pub source_revision: String,
    pub spans: Vec<TraceSpan>,
}
