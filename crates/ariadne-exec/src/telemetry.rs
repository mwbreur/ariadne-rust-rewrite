//! Execution batch telemetry summary metrics.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTelemetry {
    pub task_id: String,
    pub total_nodes: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub refused: usize,
    pub cancelled: usize,
    pub parallel_waves: usize,
    pub total_ms: u64,
}
