//! Tool contract metadata, resource scope resolution, and JSON-Schema argument validation.
//!
//! Ported conceptually from `ITERFORM/Ariadne` (`include/dd/tools/contract.hpp`).

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a tool call changes outside this process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    #[default]
    Unknown,
    Read,
    WriteFs,
    Process,
    Network,
    ExternalWrite,
}

impl Effect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Read => "read",
            Self::WriteFs => "write_fs",
            Self::Process => "process",
            Self::Network => "network",
            Self::ExternalWrite => "external_write",
        }
    }
}

/// What a retry of a failed call costs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    #[default]
    Unknown,
    Safe,
    Idempotent,
    Once,
    Never,
}

impl Retry {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Safe => "safe",
            Self::Idempotent => "idempotent",
            Self::Once => "once",
            Self::Never => "never",
        }
    }
}

/// Whether a tool call may execute concurrently beside other calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Parallel {
    #[default]
    Unknown,
    Safe,
    PathScoped,
    Exclusive,
}

impl Parallel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Safe => "safe",
            Self::PathScoped => "path_scoped",
            Self::Exclusive => "exclusive",
        }
    }
}

/// Declared contract for one tool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolContract {
    pub effect: Effect,
    pub retry: Retry,
    pub parallel: Parallel,
}

impl ToolContract {
    pub const fn new(effect: Effect, retry: Retry, parallel: Parallel) -> Self {
        Self {
            effect,
            retry,
            parallel,
        }
    }

    pub fn classified(self) -> bool {
        self.effect != Effect::Unknown
    }

    /// True when all three contract axes are declared and may enter supervised execution.
    pub fn supervised_ok(self) -> bool {
        self.classified() && self.retry != Retry::Unknown && self.parallel != Parallel::Unknown
    }

    pub fn mutates(self) -> bool {
        matches!(
            self.effect,
            Effect::WriteFs | Effect::Process | Effect::ExternalWrite
        )
    }
}

/// External resources touched by a single tool call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceScope {
    pub resolved: bool,
    pub paths: Vec<String>,
    pub program: String,
    pub endpoint: String,
    pub exclusive: bool,
}

impl ResourceScope {
    pub fn is_empty(&self) -> bool {
        self.resolved
            && self.paths.is_empty()
            && self.program.is_empty()
            && self.endpoint.is_empty()
            && !self.exclusive
    }
}

/// Expand `~` and lexically normalize `p` into a slash-separated absolute path
/// without touching the filesystem.
pub fn normalise_path(p: &str) -> String {
    let trimmed = p.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join(rest)
    } else if trimmed == "~" {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        PathBuf::from(trimmed)
    };

    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };

    let mut prefix = String::new();
    let mut parts: Vec<String> = Vec::new();
    let mut has_root = false;
    for comp in abs.components() {
        match comp {
            Component::Prefix(pr) => {
                prefix = pr.as_os_str().to_string_lossy().replace('\\', "/");
            }
            Component::RootDir => {
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(s) => {
                parts.push(s.to_string_lossy().into_owned());
            }
        }
    }

    let mut out = String::new();
    out.push_str(&prefix);
    if has_root {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if out.is_empty() {
        "/".to_owned()
    } else {
        out
    }
}

fn extract_patch_paths(patch_text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in patch_text.lines() {
        let t = line.trim();
        for pfx in [
            "*** Add File:",
            "*** Update File:",
            "*** Delete File:",
            "*** Move to:",
        ] {
            if let Some(rest) = t.strip_prefix(pfx) {
                let norm = normalise_path(rest);
                if !norm.is_empty() && !out.contains(&norm) {
                    out.push(norm);
                }
            }
        }
    }
    out
}

fn extract_url_host(url: &str) -> String {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or(url.trim());
    rest.split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Resolve the resources touched by one tool call.
pub fn resolve_scope(c: &ToolContract, name: &str, toolset: &str, args: &Value) -> ResourceScope {
    let mut scope = ResourceScope {
        resolved: true,
        exclusive: c.parallel == Parallel::Exclusive,
        ..Default::default()
    };

    match c.effect {
        Effect::Read | Effect::WriteFs => {
            if name == "apply_patch"
                && let Some(patch) = args.get("patch").and_then(Value::as_str)
            {
                scope.paths = extract_patch_paths(patch);
            } else {
                for key in ["path", "dir", "file"] {
                    if let Some(raw) = args.get(key).and_then(Value::as_str) {
                        let norm = normalise_path(raw);
                        if !norm.is_empty() && !scope.paths.contains(&norm) {
                            scope.paths.push(norm);
                        }
                    }
                }
            }
            if !toolset.is_empty() && (toolset.starts_with("mcp:") || toolset == "maze" || toolset == "desktop") {
                scope.endpoint = toolset.to_owned();
            }
        }
        Effect::Process => {
            scope.program = match name {
                "run_terminal" => "shell".to_owned(),
                "job" => "job".to_owned(),
                "delegate_task" => "child_agent".to_owned(),
                _ => name.to_owned(),
            };
        }
        Effect::Network => {
            if let Some(url) = args.get("url").and_then(Value::as_str) {
                scope.endpoint = extract_url_host(url);
            } else if !toolset.is_empty() {
                scope.endpoint = toolset.to_owned();
            }
        }
        Effect::ExternalWrite => {
            if !toolset.is_empty() {
                scope.endpoint = toolset.to_owned();
            } else if name.starts_with("cron_") {
                scope.endpoint = "cron".to_owned();
            } else if name.starts_with("mazemaker_") {
                scope.endpoint = "maze".to_owned();
            } else if name.starts_with("desktop_") {
                scope.endpoint = "desktop".to_owned();
            } else {
                scope.endpoint = name.to_owned();
            }
        }
        Effect::Unknown => {
            scope.exclusive = true;
            if !toolset.is_empty() {
                scope.endpoint = toolset.to_owned();
            }
        }
    }

    scope
}

fn paths_overlap(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches('/');
    let b = b.trim_end_matches('/');
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (a_cmp, b_cmp) = if cfg!(windows) {
        (a.to_ascii_lowercase(), b.to_ascii_lowercase())
    } else {
        (a.to_owned(), b.to_owned())
    };
    if a_cmp == b_cmp {
        return true;
    }
    let p_a = Path::new(&a_cmp);
    let p_b = Path::new(&b_cmp);
    p_a.starts_with(p_b) || p_b.starts_with(p_a)
}

/// Return `true` when two tool call scopes cannot safely run concurrently.
pub fn scopes_conflict(a: &ResourceScope, b: &ResourceScope) -> bool {
    if a.exclusive || b.exclusive {
        return true;
    }
    if !a.endpoint.is_empty() && a.endpoint == b.endpoint {
        return true;
    }
    for pa in &a.paths {
        for pb in &b.paths {
            if paths_overlap(pa, pb) {
                return true;
            }
        }
    }
    false
}

/// Return `true` for statically classified built-in Ariadne tools.
pub fn is_builtin_tool(name: &str) -> bool {
    builtin_contract(name).classified()
}

/// Built-in tool contract table. Unknown and MCP tools return `ToolContract::default()`
/// (`Unknown`/`Unknown`/`Unknown`).
pub fn builtin_contract(name: &str) -> ToolContract {
    match name {
        // Pure reads
        "read_file" | "list_dir" | "grep_files" | "find" | "read_image" => {
            ToolContract::new(Effect::Read, Retry::Safe, Parallel::PathScoped)
        }
        "skills_search" | "skills_view" | "skills_list" | "skill_load" | "cron_list"
        | "tool_search" | "tool_describe"
        | "mazemaker_recall" | "desktop_snapshot" | "desktop_health" | "desktop_windows"
        | "desktop_screenshot" | "desktop_status" | "desktop_detect_change"
        | "desktop_extract" | "desktop_find" | "desktop_wait"
        | "desktop_wait_for_element" => {
            ToolContract::new(Effect::Read, Retry::Safe, Parallel::Safe)
        }
        // Filesystem mutations
        "write_file" => ToolContract::new(Effect::WriteFs, Retry::Idempotent, Parallel::PathScoped),
        "edit_file" | "apply_patch" => {
            ToolContract::new(Effect::WriteFs, Retry::Never, Parallel::PathScoped)
        }
        // Process execution
        "run_terminal" | "job" | "delegate_task" => {
            ToolContract::new(Effect::Process, Retry::Once, Parallel::Exclusive)
        }
        // Network reads
        "fetch_url" => ToolContract::new(Effect::Network, Retry::Safe, Parallel::Safe),
        // External state writes
        "cron_create" | "mazemaker_remember" | "desktop_click" | "desktop_type"
        | "desktop_key" | "desktop_hotkey" | "desktop_scroll" | "desktop_close"
        | "desktop_launch" | "desktop_act" | "desktop_drag" => {
            ToolContract::new(Effect::ExternalWrite, Retry::Once, Parallel::Exclusive)
        }
        "cron_pause" | "cron_resume" | "cron_remove" | "todo" | "desktop_clipboard_set"
        | "desktop_focus" | "desktop_focus_window" => {
            ToolContract::new(Effect::ExternalWrite, Retry::Idempotent, Parallel::Exclusive)
        }
        // Unknown / MCP / bridge tools default to Unknown.
        _ => ToolContract::default(),
    }
}

/// One schema validation failure reported in model-actionable form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArgError {
    pub at: String,
    pub message: String,
}

fn json_type_matches(expected: &str, v: &Value) -> bool {
    match expected {
        "string" => v.is_string(),
        "integer" => v.as_i64().is_some() || v.as_u64().is_some(),
        "number" => v.is_number(),
        "boolean" => v.is_boolean(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        "null" => v.is_null(),
        _ => true,
    }
}

fn actual_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Validate `args` against a JSON-Schema `parameters` object (`required`,
/// property `type`, `enum`, and `additionalProperties: false`).
pub fn validate_arguments(parameters: &Value, args: &Value) -> Vec<ArgError> {
    let mut errs = Vec::new();
    let Some(schema_obj) = parameters.as_object() else {
        return errs;
    };
    let Some(args_obj) = args.as_object() else {
        errs.push(ArgError {
            at: "$".to_owned(),
            message: format!("expected object, got {}", actual_type_name(args)),
        });
        return errs;
    };

    if let Some(req) = schema_obj.get("required").and_then(Value::as_array) {
        for key in req.iter().filter_map(Value::as_str) {
            if !args_obj.contains_key(key) {
                errs.push(ArgError {
                    at: format!("$.{key}"),
                    message: format!("missing required field '{key}'"),
                });
            }
        }
    }

    let props = schema_obj.get("properties").and_then(Value::as_object);
    if let Some(props) = props {
        for (key, val) in args_obj {
            let Some(prop_schema) = props.get(key).and_then(Value::as_object) else {
                if schema_obj.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
                    errs.push(ArgError {
                        at: format!("$.{key}"),
                        message: format!("unknown field '{key}'"),
                    });
                }
                continue;
            };
            if let Some(expected_type) = prop_schema.get("type").and_then(Value::as_str)
                && !json_type_matches(expected_type, val)
            {
                errs.push(ArgError {
                    at: format!("$.{key}"),
                    message: format!(
                        "expected {expected_type}, got {}",
                        actual_type_name(val)
                    ),
                });
                continue;
            }
            if let Some(allowed) = prop_schema.get("enum").and_then(Value::as_array)
                && !allowed.contains(val)
            {
                errs.push(ArgError {
                    at: format!("$.{key}"),
                    message: format!("value {val} is not in allowed enum"),
                });
            }
        }
    }

    errs
}

pub fn format_arg_errors(name: &str, errs: &[ArgError]) -> String {
    let parts: Vec<String> = errs
        .iter()
        .map(|e| format!("{}: {}", e.at, e.message))
        .collect();
    format!("invalid arguments for '{name}': {}", parts.join("; "))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn builtin_contract_classifies_known_and_defaults_unknown() {
        let rf = builtin_contract("read_file");
        assert!(rf.supervised_ok());
        assert_eq!(rf.effect, Effect::Read);
        assert!(!rf.mutates());

        let wf = builtin_contract("write_file");
        assert!(wf.supervised_ok());
        assert_eq!(wf.effect, Effect::WriteFs);
        assert!(wf.mutates());

        let rt = builtin_contract("run_terminal");
        assert_eq!(rt.effect, Effect::Process);
        assert_eq!(rt.parallel, Parallel::Exclusive);

        let mcp = builtin_contract("mcp_demo_echo");
        assert!(!mcp.classified());
        assert!(!mcp.supervised_ok());
        assert_eq!(mcp.effect, Effect::Unknown);
    }

    #[test]
    fn scope_conflict_detects_paths_endpoints_and_exclusives() {
        let rf = builtin_contract("read_file");
        let wf = builtin_contract("write_file");
        let s1 = resolve_scope(&rf, "read_file", "fs", &json!({"path": "src/lib.rs"}));
        let s2 = resolve_scope(&wf, "write_file", "fs", &json!({"path": "src/other.rs"}));
        let s3 = resolve_scope(&wf, "write_file", "fs", &json!({"path": "src/lib.rs"}));
        let s4 = resolve_scope(&rf, "read_file", "fs", &json!({"path": "src"}));

        assert!(!scopes_conflict(&s1, &s2));
        assert!(scopes_conflict(&s1, &s3));
        assert!(scopes_conflict(&s1, &s4));

        let ex = resolve_scope(
            &builtin_contract("run_terminal"),
            "run_terminal",
            "shell",
            &json!({"cmd": "ls"}),
        );
        assert!(scopes_conflict(&s1, &ex));

        let net1 = resolve_scope(
            &builtin_contract("fetch_url"),
            "fetch_url",
            "web",
            &json!({"url": "https://example.com/a"}),
        );
        let net2 = resolve_scope(
            &builtin_contract("fetch_url"),
            "fetch_url",
            "web",
            &json!({"url": "https://example.com/b"}),
        );
        let net3 = resolve_scope(
            &builtin_contract("fetch_url"),
            "fetch_url",
            "web",
            &json!({"url": "https://other.org/a"}),
        );
        assert!(scopes_conflict(&net1, &net2));
        assert!(!scopes_conflict(&net1, &net3));
    }

    #[test]
    fn validates_required_types_enums_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "limit": {"type": "integer"},
                "mode": {"type": "string", "enum": ["fast", "safe"]}
            },
            "required": ["path"],
            "additionalProperties": false
        });

        assert!(validate_arguments(&schema, &json!({"path": "a.rs", "limit": 5, "mode": "safe"})).is_empty());
        assert!(!validate_arguments(&schema, &json!({"limit": 5})).is_empty());
        assert!(!validate_arguments(&schema, &json!({"path": 123})).is_empty());
        assert!(!validate_arguments(&schema, &json!({"path": "a.rs", "mode": "yolo"})).is_empty());
        assert!(!validate_arguments(&schema, &json!({"path": "a.rs", "extra": true})).is_empty());
    }

    #[test]
    fn all_builtin_desktop_tools_are_classified() {
        for tool in [
            "desktop_screenshot",
            "desktop_status",
            "desktop_detect_change",
            "desktop_extract",
            "desktop_find",
            "desktop_wait",
            "desktop_wait_for_element",
        ] {
            assert_eq!(builtin_contract(tool).effect, Effect::Read, "{tool}");
        }
        for tool in ["desktop_act", "desktop_drag"] {
            assert_eq!(builtin_contract(tool).effect, Effect::ExternalWrite, "{tool}");
        }
    }

    #[test]
    fn find_and_skill_alias_tools_are_classified_as_reads() {
        for tool in ["find", "skills_list", "skill_load"] {
            assert_eq!(builtin_contract(tool).effect, Effect::Read, "{tool}");
        }
    }
}
