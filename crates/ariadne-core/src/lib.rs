//! Core wire types, config loader, and runtime home helpers for Ariadne.

pub mod config;
pub mod home;
pub mod message;

pub use config::{
    AgentConfig, Config, ConfigError, DesktopConfig, LearnConfig, MemoryConfig, ModelConfig,
    RetryConfig, expand_tilde,
};
pub use home::AriadneHome;
pub use message::{
    ImageRef, Message, ToolCall, collapse_system_messages, drop_image_parts, extract_tool_images,
};
