//! Core wire types and runtime home helpers for Ariadne.

pub mod home;
pub mod message;

pub use home::AriadneHome;
pub use message::{
    ImageRef, Message, ToolCall, collapse_system_messages, drop_image_parts, extract_tool_images,
};
