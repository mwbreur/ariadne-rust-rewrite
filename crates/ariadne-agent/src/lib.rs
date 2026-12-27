//! Agent loop, OpenAI-compatible streaming wire client, and `TapeWindow`.

pub mod agent;
pub mod llm;
pub mod sse;
pub mod tape;

pub use agent::{
    Agent, AgentEvent, AgentOptions, ApprovalHook, RunOutcome, TOOL_OUTPUT_CAP_BYTES,
    default_system_prompt,
};
pub use llm::{
    LlmClient, LlmError, LlmEvent, OpenAiClient, build_request_body, fetch_model_context_length,
    fetch_models_list, is_retryable_status, parse_completion, parse_retry_after,
    probe_models_endpoint,
};
pub use sse::{CallMetrics, StreamAccumulator, StreamDelta};
pub use tape::{TapeWindow, parse_window_refusal};
