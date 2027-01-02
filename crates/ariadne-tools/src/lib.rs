//! Shared tool registry and core/desktop tool factories.
//!
//! Both the interactive TUI and headless mode build their toolsets from these
//! factories, so tool schemas and handlers are never duplicated.

pub mod contract;
pub mod desktop_tools;
pub mod desktop_prompt;
pub mod fs_tools;
pub mod hygiene;
pub mod maze;
pub mod mcp;
pub mod patch_apply;
pub mod shell;
pub mod tool_search;
pub mod vision;
pub mod web;

use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use serde_json::{Value, json};

pub use contract::{
    ArgError, Effect, Parallel, ResourceScope, Retry, ToolContract, builtin_contract,
    format_arg_errors, is_builtin_tool, normalise_path, resolve_scope, scopes_conflict,
    validate_arguments,
};
pub use desktop_tools::{
    DesktopActionBudget, DesktopPerceiver, call_desktop, call_desktop_with_cap,
    desktop_tool_entries, desktop_tool_entries_full, desktop_tool_entries_with_budget,
    desktop_tool_entries_with_client, is_desktop_action_method, redact_desktop_args,
};
pub use desktop_prompt::desktop_contract;
pub use fs_tools::{
    DEFAULT_READ_CAP_BYTES, ReadUriResolver, edit_file_exact, edit_file_with_fuzzy,
    find_files_bounded, fs_tool_entries, fs_tool_entries_with_uri_resolver, grep_files_bounded,
    list_dir_entries, read_file_bounded, validate_path_text, write_file_atomic,
};
pub use hygiene::{
    camofox_identity, filtered_child_env, sanitize_tool_schema, scan_threat_patterns, strip_ansi,
    terminal_failure_hint,
};
pub use maze::{MazeClient, maze_tool_entries, parse_mcp_response, sanitize_session_id};
pub use mcp::{
    McpClient, McpToolSpec, expand_env_vars, load_cached_mcp_specs, mcp_tool_entries,
    mcp_tool_entries_with_cache, save_cached_mcp_specs, validate_header,
};
pub use patch_apply::{apply_patch_text, apply_patch_text_with_options, patch_tool_entries};
pub use shell::{
    EnforcementCollector, JobManager, SandboxLauncher, is_secret_env_name, run_shell,
    run_shell_interruptible, run_shell_isolated, shell_danger, shell_tool_entries,
    shell_tool_entries_sandboxed, shell_tool_entries_with_interrupt,
};
pub use tool_search::{
    CatalogEntry, DeferredConfig, TOOL_CALL_NAME, TOOL_DESCRIBE_NAME, TOOL_SEARCH_NAME,
    is_bridge_tool,
};
pub use vision::{VISION_MAX_BYTES, load_image_marker, sniff_mime, vision_tool_entries};
pub use web::{
    DEFAULT_WEB_MAX_BYTES, WebsitePolicy, fetch_url, fetch_url_with_policy, html_to_text,
    is_safe_url, web_tool_entries, web_tool_entries_with_policy,
};

/// Declarative filter applied to `ToolRegistry` (e.g. `tools.disabled` and `--read-only`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolGate {
    pub disabled: BTreeSet<String>,
    pub read_only: bool,
}

impl ToolGate {
    pub fn is_mutating_tool(name: &str) -> bool {
        matches!(
            name,
            "write_file"
                | "edit_file"
                | "apply_patch"
                | "run_terminal"
                | "job"
                | "cron_create"
                | "cron_pause"
                | "cron_resume"
                | "cron_remove"
                | "mazemaker_remember"
                | "desktop_click"
                | "desktop_type"
                | "desktop_key"
                | "desktop_hotkey"
                | "desktop_scroll"
                | "desktop_close"
                | "desktop_clipboard_set"
                | "desktop_focus"
                | "desktop_focus_window"
                | "desktop_launch"
        )
    }

    pub fn is_allowed(&self, name: &str) -> bool {
        !self.disabled.contains(name) && !(self.read_only && Self::is_mutating_tool(name))
    }
}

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
    deferred: BTreeSet<String>,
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

    /// Remove any registered tools disallowed by `gate`.
    pub fn apply_gate(&mut self, gate: &ToolGate) {
        self.entries.retain(|name, _| gate.is_allowed(name));
        self.deferred.retain(|name| self.entries.contains_key(name));
    }

    pub fn deferred_count(&self) -> usize {
        self.deferred.len()
    }

    pub fn active_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|(n, e)| e.handler.is_some() && !self.deferred.contains(*n))
            .count()
    }

    /// Defer eligible non-core tools behind `tool_search`, `tool_describe`, and `tool_call`
    /// when their serialized schema tokens cross the configured threshold.
    pub fn configure_deferred(&mut self, cfg: &DeferredConfig, context_length: Option<u64>) -> usize {
        let mut defer_entries = Vec::new();
        let mut defs = Vec::new();
        for entry in self.entries.values() {
            if tool_search::is_deferrable_entry(entry, &cfg.always_load) {
                defs.push(json!({
                    "type": "function",
                    "function": {
                        "name": entry.name,
                        "description": entry.description,
                        "parameters": sanitize_tool_schema(&entry.parameters),
                    }
                }));
                defer_entries.push(entry.clone());
            }
        }
        let tokens = tool_search::estimate_tokens_from_schemas(&defs);
        if defer_entries.is_empty() || !tool_search::should_activate(cfg, tokens, context_length) {
            self.deferred.clear();
            return 0;
        }

        self.deferred.clear();
        let mut catalog = Vec::with_capacity(defer_entries.len());
        let mut handlers: BTreeMap<String, ToolHandler> = BTreeMap::new();
        for entry in defer_entries {
            self.deferred.insert(entry.name.clone());
            let mut toks = tool_search::tokenize(&entry.name);
            toks.extend(tool_search::tokenize(&entry.toolset));
            toks.extend(tool_search::tokenize(&entry.description));
            catalog.push(CatalogEntry {
                name: entry.name.clone(),
                description: entry.description.clone(),
                toolset: entry.toolset.clone(),
                parameters: sanitize_tool_schema(&entry.parameters),
                tokens: toks,
            });
            if let Some(h) = entry.handler {
                handlers.insert(entry.name, h);
            }
        }

        let catalog_arc = Arc::new(catalog);
        let handlers_arc = Arc::new(handlers);
        let total_deferred = catalog_arc.len();
        let def_limit = cfg.search_default_limit.max(1);
        let max_limit = cfg.max_search_limit.max(def_limit);

        let cat_search = Arc::clone(&catalog_arc);
        self.register(ToolEntry {
            name: TOOL_SEARCH_NAME.to_owned(),
            toolset: "agent".to_owned(),
            description: format!(
                "Search {total_deferred} deferred tools (MCP/cron/maze/optional) by keyword or name."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Keyword or tool name to search"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": max_limit}
                },
                "required": ["query"]
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'query'".to_owned())?;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(def_limit)
                    .clamp(1, max_limit);
                let hits = tool_search::search_catalog(&cat_search, query, limit);
                let matches: Vec<Value> = hits
                    .into_iter()
                    .map(|h| {
                        json!({
                            "name": h.name,
                            "toolset": h.toolset,
                            "description": h.description,
                        })
                    })
                    .collect();
                Ok(json!({ "matches": matches, "total_deferred": total_deferred }).to_string())
            })),
        });

        let cat_desc = Arc::clone(&catalog_arc);
        self.register(ToolEntry {
            name: TOOL_DESCRIBE_NAME.to_owned(),
            toolset: "agent".to_owned(),
            description: "Inspect the full JSON parameter schema for a deferred tool.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Exact tool name returned by tool_search"}
                },
                "required": ["name"]
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'name'".to_owned())?;
                let found = cat_desc
                    .iter()
                    .find(|e| e.name == name)
                    .ok_or_else(|| format!("deferred tool '{name}' not found"))?;
                Ok(json!({
                    "name": found.name,
                    "toolset": found.toolset,
                    "description": found.description,
                    "parameters": found.parameters,
                })
                .to_string())
            })),
        });

        let handlers_call = Arc::clone(&handlers_arc);
        self.register(ToolEntry {
            name: TOOL_CALL_NAME.to_owned(),
            toolset: "agent".to_owned(),
            description: "Invoke a deferred tool by exact name with its JSON arguments object.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Exact tool name"},
                    "arguments": {"type": "object", "description": "Tool arguments object"}
                },
                "required": ["name"]
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'name'".to_owned())?;
                let inner = args
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if !inner.is_object() {
                    return Err("field 'arguments' must be a JSON object".to_owned());
                }
                let h = handlers_call
                    .get(name)
                    .ok_or_else(|| format!("deferred tool '{name}' not found"))?;
                h(&inner)
            })),
        });

        total_deferred
    }

    /// OpenAI `tools` array for every active (non-deferred) executable entry.
    pub fn openai_tools(&self) -> Vec<Value> {
        self.entries
            .values()
            .filter(|e| e.handler.is_some() && !self.deferred.contains(&e.name))
            .map(|e| {
                json!({
                    "type": "function",
                    "function": {
                        "name": e.name,
                        "description": e.description,
                        "parameters": sanitize_tool_schema(&e.parameters),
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
        let arg_errs = contract::validate_arguments(&entry.parameters, &args);
        if !arg_errs.is_empty() {
            return failure(contract::format_arg_errors(name, &arg_errs));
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
    fn registers_all_eighteen_desktop_tools() {
        let mut reg = ToolRegistry::new();
        for e in desktop_tool_entries() {
            reg.register(e);
        }
        assert_eq!(reg.names().len(), 18);
        assert!(reg.get("desktop_snapshot").is_some());
        assert!(reg.get("desktop_clipboard_set").is_some());
        assert!(reg.get("desktop_drag").is_some());
        assert!(reg.get("desktop_screenshot").is_some());
        assert!(reg.get("desktop_act").is_some());
        assert!(reg.get("desktop_detect_change").is_some());
        assert!(reg.get("desktop_extract").is_some());
        assert!(reg.get("desktop_find").is_some());
        assert!(reg.get("desktop_wait_for_element").is_some());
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

    #[test]
    fn tool_gate_filters_disabled_and_mutating_tools() {
        let mut reg = ToolRegistry::new();
        for name in ["read_file", "write_file", "run_terminal", "list_dir"] {
            reg.register(ToolEntry {
                name: name.to_owned(),
                toolset: "test".to_owned(),
                description: name.to_owned(),
                parameters: json!({"type": "object"}),
                handler: Some(Arc::new(|_: &Value| Ok("ok".to_owned()))),
            });
        }
        let mut disabled = BTreeSet::new();
        disabled.insert("list_dir".to_owned());
        let gate = ToolGate {
            disabled,
            read_only: true,
        };
        reg.apply_gate(&gate);
        assert_eq!(reg.names(), vec!["read_file"]);
    }

    #[test]
    fn configure_deferred_hides_mcp_tools_behind_bridge_tools() {
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read a file".to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(Arc::new(|_| Ok("file".to_owned()))),
        });
        reg.register(ToolEntry {
            name: "demo_echo".to_owned(),
            toolset: "mcp:demo".to_owned(),
            description: "echo message back".to_owned(),
            parameters: json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {"msg": {"type": "string"}},
                "required": ["msg"]
            }),
            handler: Some(Arc::new(|args: &Value| {
                Ok(args["msg"].as_str().unwrap_or("").to_owned())
            })),
        });
        let cfg = DeferredConfig {
            enabled: true,
            threshold_pct: 0.0,
            ..Default::default()
        };
        let n = reg.configure_deferred(&cfg, Some(100_000));
        assert_eq!(n, 1);
        assert_eq!(reg.deferred_count(), 1);

        let exported: Vec<String> = reg
            .openai_tools()
            .into_iter()
            .map(|v| v["function"]["name"].as_str().unwrap().to_owned())
            .collect();
        assert!(exported.contains(&"read_file".to_owned()));
        assert!(exported.contains(&TOOL_SEARCH_NAME.to_owned()));
        assert!(exported.contains(&TOOL_DESCRIBE_NAME.to_owned()));
        assert!(exported.contains(&TOOL_CALL_NAME.to_owned()));
        assert!(!exported.contains(&"demo_echo".to_owned()));

        let s_out = reg.execute(TOOL_SEARCH_NAME, r#"{"query":"echo"}"#);
        assert!(s_out.ok && s_out.output.contains("demo_echo"));

        let d_out = reg.execute(TOOL_DESCRIBE_NAME, r#"{"name":"demo_echo"}"#);
        assert!(d_out.ok && !d_out.output.contains("$schema"));

        let c_out = reg.execute(
            TOOL_CALL_NAME,
            r#"{"name":"demo_echo","arguments":{"msg":"pong"}}"#,
        );
        assert!(c_out.ok && c_out.output == "pong");
    }
}
