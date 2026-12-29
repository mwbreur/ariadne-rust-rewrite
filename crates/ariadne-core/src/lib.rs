//! Core wire types, config loader, and runtime home helpers for Ariadne.

pub mod config;
pub mod home;
pub mod logbook;
pub mod message;
pub mod providers;
pub mod session;

pub use config::{
    AgentConfig, Config, ConfigError, DesktopConfig, LearnConfig, McpConfig, McpServerConfig,
    MemoryConfig, ModelConfig, RetryConfig, ToolsConfig, WebPolicyConfig, expand_tilde,
};
pub use home::AriadneHome;
pub use logbook::Logbook;
pub use message::{
    ImageRef, Message, ToolCall, collapse_system_messages, drop_image_parts, extract_tool_images,
};
pub use providers::{ProviderProfile, ProviderStore, builtin_provider_presets};
pub use session::{
    Session, SessionSummary, derive_title, list_sessions, load_session, new_session_id, now_unix,
    save_session, validate_session_id,
};
