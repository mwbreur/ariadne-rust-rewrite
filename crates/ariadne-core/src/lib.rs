//! Core wire types, config loader, and runtime home helpers for Ariadne.

pub mod config;
pub mod history;
pub mod home;
pub mod logbook;
pub mod message;
pub mod providers;
pub mod session;

pub use config::{
    AgentConfig, ApprovalsConfig, Config, ConfigError, DesktopCaptureConfig, DesktopConfig,
    DesktopLimitsConfig, DesktopSecurityConfig, DesktopTransportConfig, DesktopViewerConfig,
    ExecutionConfig, ExecutionFabricConfig, FabricGateAdapterConfig, FabricGrantConfig,
    HighlightConfig, KnowledgeBudgetConfig,
    KnowledgeConfidenceConfig, KnowledgeConfig, KnowledgeMidTurnConfig, KnowledgeRankConfig,
    KnowledgeRefusalConfig, LearnConfig, McpConfig, McpServerConfig, McpToolOverride,
    MemoryConfig, MemorySoakConfig, ModelConfig, RetryConfig, SkillsConfig, ToolSearchConfig,
    ToolsConfig, WebPolicyConfig, expand_tilde, is_loopback_host,
};
pub use history::{
    HistoryField, HistoryIndex, HistoryLoadOptions, HistoryStep, ResumeOutcome, SessionHistory,
    build_resume_summary, load_session_history, load_session_history_with_sessions, resume_session,
};
pub use home::AriadneHome;
pub use logbook::{LogLevel, Logbook};
pub use message::{
    ImageRef, Message, ToolCall, collapse_system_messages, drop_image_parts, extract_tool_images,
};
pub use providers::{ProviderProfile, ProviderStore, builtin_provider_presets};
pub use session::{
    Session, SessionKeyEntry, SessionKeyIndex, SessionSummary, derive_title, find_session_by_key,
    list_sessions, load_key_index, load_session, new_session_id, new_session_key, now_unix,
    save_session, validate_session_id,
};
