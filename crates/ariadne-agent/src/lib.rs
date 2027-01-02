//! Agent loop, OpenAI-compatible streaming wire client, and `TapeWindow`.

pub mod agent;
pub mod anchoring;
pub mod llm;
pub mod sse;
pub mod tape;

pub use agent::{
   Agent, AgentEvent, AgentOptions, ApprovalHook, RunOutcome, TOOL_OUTPUT_CAP_BYTES,
    VerifiedOutcomeHook,
   default_system_prompt, redact_secrets,
};
pub use anchoring::{anchor_query, continuation, normalized_reply, squash, trivial_prompt};
pub use llm::{
    LlmClient, LlmError, LlmEvent, OpenAiClient, ServerProps, build_request_body,
    clean_model_display_name, fetch_model_context_length, fetch_models_list, is_retryable_status,
    parse_completion, parse_model_context_length, parse_retry_after, parse_server_props,
    probe_models_endpoint, probe_server_props,
};
pub use sse::{CallMetrics, StreamAccumulator, StreamDelta};
pub use tape::{TapeSnapshot, TapeWindow, parse_window_refusal};
