//! Shared tool registry and core/desktop tool factories.
//!
//! Both the interactive TUI and headless mode build their toolsets from these
//! factories, so tool schemas and handlers are never duplicated.

pub mod desktop_tools;
pub mod fs_tools;
pub mod maze;
pub mod mcp;
pub mod patch_apply;
pub mod shell;
pub mod vision;
pub mod web;

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use serde_json::{Value, json};

pub use desktop_tools::{call_desktop, desktop_tool_entries, desktop_tool_entries_with_client};
pub use fs_tools::{
    DEFAULT_READ_CAP_BYTES, edit_file_exact, fs_tool_entries, grep_files_bounded, list_dir_entries,
    read_file_bounded, validate_path_text, write_file_atomic,
};
pub use maze::{MazeClient, maze_tool_entries, parse_mcp_response, sanitize_session_id};
pub use mcp::{McpClient, McpToolSpec, expand_env_vars, mcp_tool_entries, validate_header};
pub use patch_apply::{apply_patch_text, patch_tool_entries};
pub use shell::{is_secret_env_name, run_shell, shell_danger, shell_tool_entries};
pub use vision::{VISION_MAX_BYTES, load_image_marker, sniff_mime, vision_tool_entries};
pub use web::{DEFAULT_WEB_MAX_BYTES, fetch_url, html_to_text, is_safe_url, web_tool_entries};

pub type ToolHandler = Arc<dyn Fn(&Value) -> Result<String, String> + Send + Sync>;

#[derive(Clone)]
pub struct ToolEntry {
    pub name: String,
    pub toolset: String,
    pub description: String,
    /// JSON Schema for the tool's arguments object (OpenAI `function.parameters`).
    pub parameters: Value,
    /// `None` means the tool is known but not executable in this session.
    pub handler: Option<ToolHandler>,
}

/// Result of executing one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub ok: bool,
    pub output: String,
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

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// OpenAI `tools` array for every executable entry.
    pub fn openai_tools(&self) -> Vec<Value> {
        self.entries
            .values()
            .filter(|e| e.handler.is_some())
            .map(|e| {
                json!({
                    "type": "function",
                    "function": {
                        "name": e.name,
                        "description": e.description,
                        "parameters": e.parameters,
                    }
                })
            })
            .collect()
    }

    /// Validate and run one tool call. Never panics: errors and handler panics
    /// come back as `{"error": ...}` outcomes so the agent loop keeps going.
    pub fn execute(&self, name: &str, raw_args: &str) -> ToolOutcome {
        let Some(entry) = self.entries.get(name) else {
            return failure(format!("unknown tool '{name}'"));
        };
        let Some(handler) = &entry.handler else {
            return failure(format!("tool '{name}' is not available in this session"));
        };
        let args: Value = if raw_args.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(raw_args) {
                Ok(v) => v,
                Err(e) => return failure(format!("invalid JSON arguments for '{name}': {e}")),
            }
        };
        if !args.is_object() {
            return failure(format!("arguments for '{name}' must be a JSON object"));
        }
        match std::panic::catch_unwind(AssertUnwindSafe(|| handler(&args))) {
            Ok(Ok(output)) => ToolOutcome { ok: true, output },
            Ok(Err(msg)) => failure(msg),
            Err(_) => failure(format!("tool '{name}' panicked")),
        }
    }
}

fn failure(msg: String) -> ToolOutcome {
    ToolOutcome {
        ok: false,
        output: json!({ "error": msg }).to_string(),
    }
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
        // Handler-less entries are listed but never offered to the model.
        assert!(reg.openai_tools().is_empty());
    }

    #[test]
    fn execute_reports_unknown_tools_and_bad_arguments() {
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "echo".to_owned(),
            toolset: "test".to_owned(),
            description: "echo".to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(Arc::new(|args: &Value| Ok(args.to_string()))),
        });

        let ok = reg.execute("echo", r#"{"x":1}"#);
        assert!(ok.ok);
        assert_eq!(ok.output, r#"{"x":1}"#);

        assert!(!reg.execute("nope", "{}").ok);
        assert!(!reg.execute("echo", "{not json").ok);
        assert!(!reg.execute("echo", "[1,2]").ok);
        assert!(reg.execute("echo", "").ok);

        let tools = reg.openai_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "echo");
    }

    #[test]
    fn execute_contains_handler_panics() {
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "boom".to_owned(),
            toolset: "test".to_owned(),
            description: "panics".to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(Arc::new(|_: &Value| panic!("kaboom"))),
        });
        let out = reg.execute("boom", "{}");
        assert!(!out.ok);
        assert!(out.output.contains("panicked"));
    }
}
