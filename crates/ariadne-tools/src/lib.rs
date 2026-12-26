//! Shared tool registry and core/desktop tool factories.

pub mod fs_tools;
pub mod shell;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

pub use fs_tools::{DEFAULT_READ_CAP_BYTES, fs_tool_entries, read_file_bounded, validate_path_text, write_file_atomic};
pub use shell::{is_secret_env_name, run_shell, shell_tool_entries};

pub type ToolHandler = Arc<dyn Fn(&Value) -> Result<String, String> + Send + Sync>;

#[derive(Clone)]
pub struct ToolEntry {
    pub name: String,
    pub toolset: String,
    pub description: String,
    pub handler: Option<ToolHandler>,
}

#[derive(Default)]
pub struct ToolRegistry {
    entries: BTreeMap<String, ToolEntry>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, entry: ToolEntry) {
        self.entries.insert(entry.name.clone(), entry);
    }

    pub fn get(&self, name: &str) -> Option<&ToolEntry> {
        self.entries.get(name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.entries.keys().map(String::as_str).collect()
    }

    pub fn all(&self) -> impl Iterator<Item = &ToolEntry> {
        self.entries.values()
    }
}

/// Shared `desktop` toolset entries matching `ariadne-desktop` `PROTOCOL.md §5`.
pub fn desktop_tool_entries() -> Vec<ToolEntry> {
    const SPECS: &[(&str, &str)] = &[
        ("desktop_status", "Read desktop revision, window count, and backend status"),
        ("desktop_snapshot", "Capture full window tree and PNG screenshot (binary channel)"),
        ("desktop_launch", "Launch an application from the desktopd catalog by app_id"),
        ("desktop_focus", "Focus a window by window_id or unique title substring"),
        ("desktop_click", "Grounded mouse click (requires capture_id and revision)"),
        ("desktop_type", "Type arbitrary Unicode text into the focused window"),
        ("desktop_key", "Send a sequence of key chords"),
        ("desktop_scroll", "Grounded scroll event (requires capture_id and revision)"),
        ("desktop_wait", "Wait for a window title to appear or disappear"),
        ("desktop_close", "Close a window by window_id or unique title substring"),
        ("desktop_clipboard_set", "Replace the desktop clipboard text"),
    ];
    SPECS
        .iter()
        .map(|(name, desc)| ToolEntry {
            name: (*name).to_owned(),
            toolset: "desktop".to_owned(),
            description: (*desc).to_owned(),
            handler: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_all_eleven_desktop_tools() {
        let mut reg = ToolRegistry::new();
        for e in desktop_tool_entries() {
            reg.register(e);
        }
        assert_eq!(reg.names().len(), 11);
        assert!(reg.get("desktop_snapshot").is_some());
        assert!(reg.get("desktop_clipboard_set").is_some());
    }
}
