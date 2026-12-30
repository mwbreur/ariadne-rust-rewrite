//! Engineering task classification, structured recall queries, and evidence tracking.
//!
//! Ported conceptually from `ITERFORM/Ariadne` Wave W1/W2 engineering preflight.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::tokenize;

const MAX_SYMBOLS: usize = 8;
const MAX_PATHS: usize = 6;
const MAX_ERROR_TOKENS: usize = 8;

/// Snapshot of a single tool invocation for preflight triggers and queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallRecord {
    pub tool: String,
    pub args_snippet: String,
    pub ok: bool,
    pub output_snippet: String,
}

/// Turn-start metadata passed into engineering query synthesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStarted {
    pub prompt: String,
    pub cwd: String,
}

/// Structured, bounded query derived from a task prompt or tool failure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineeringQuery {
    pub goal: String,
    pub symbols: Vec<String>,
    pub paths: Vec<String>,
    pub error_tokens: Vec<String>,
    pub tools_failed: Vec<String>,
}

impl EngineeringQuery {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.goal.trim().is_empty()
            && self.symbols.is_empty()
            && self.paths.is_empty()
            && self.error_tokens.is_empty()
            && self.tools_failed.is_empty()
    }

    pub fn has_failure(&self) -> bool {
        !self.error_tokens.is_empty() || !self.tools_failed.is_empty()
    }

    /// Synthesize a structured query from a user turn prompt and working directory.
    pub fn from_turn(prompt: &str, cwd: &str) -> Self {
        let trimmed = prompt.trim();
        let goal: String = trimmed.chars().take(180).collect();
        let paths = extract_paths(trimmed, MAX_PATHS);
        let symbols = extract_symbols(trimmed, MAX_SYMBOLS);
        let error_tokens = if looks_like_error_text(trimmed) {
            extract_error_tokens(trimmed, MAX_ERROR_TOKENS)
        } else {
            Vec::new()
        };
        let mut q = Self {
            goal,
            symbols,
            paths,
            error_tokens,
            tools_failed: Vec::new(),
        };
        if q.paths.is_empty() && !cwd.trim().is_empty() {
            let leaf = cwd
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("")
                .trim();
            if !leaf.is_empty() && leaf != "." {
                q.paths.push(leaf.to_owned());
            }
        }
        q
    }

    /// Synthesize a failure-focused query from the active prompt and failed tool call.
    pub fn from_failure(prompt: &str, call: &CallRecord) -> Self {
        let mut q = Self::from_turn(prompt, "");
        if !call.tool.trim().is_empty() {
            q.tools_failed.push(call.tool.trim().to_owned());
        }
        for p in extract_paths(&call.args_snippet, MAX_PATHS) {
            if !q.paths.contains(&p) && q.paths.len() < MAX_PATHS {
                q.paths.push(p);
            }
        }
        for p in extract_paths(&call.output_snippet, MAX_PATHS) {
            if !q.paths.contains(&p) && q.paths.len() < MAX_PATHS {
                q.paths.push(p);
            }
        }
        for s in extract_symbols(&call.output_snippet, MAX_SYMBOLS) {
            if !q.symbols.contains(&s) && q.symbols.len() < MAX_SYMBOLS {
                q.symbols.push(s);
            }
        }
        let mut err_seen: BTreeSet<String> = q.error_tokens.iter().cloned().collect();
        for tok in extract_error_tokens(&call.output_snippet, MAX_ERROR_TOKENS) {
            if err_seen.insert(tok.clone()) && q.error_tokens.len() < MAX_ERROR_TOKENS {
                q.error_tokens.push(tok);
            }
        }
        q
    }

    /// Render the query into a compact, UTF-8-safe string capped at `max_chars`.
    pub fn render(&self, max_chars: usize) -> String {
        if max_chars == 0 || self.is_empty() {
            return String::new();
        }
        let mut parts = Vec::new();
        if !self.goal.trim().is_empty() {
            parts.push(self.goal.trim().to_owned());
        }
        if !self.tools_failed.is_empty() {
            parts.push(format!("failed: {}", self.tools_failed.join(", ")));
        }
        if !self.error_tokens.is_empty() {
            parts.push(format!("errors: {}", self.error_tokens.join(" ")));
        }
        if !self.paths.is_empty() {
            parts.push(format!("paths: {}", self.paths.join(", ")));
        }
        if !self.symbols.is_empty() {
            parts.push(format!("symbols: {}", self.symbols.join(", ")));
        }
        let joined = parts.join(" | ");
        truncate_chars(&joined, max_chars)
    }
}

/// Summary counters tracking how recalled knowledge was used during a turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceUse {
    pub recalled: usize,
    pub opened: usize,
    pub cited: usize,
    pub rules_fired: usize,
}

impl EvidenceUse {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn summary(&self) -> String {
        format!(
            "recalled={} opened={} cited={} rules={}",
            self.recalled, self.opened, self.cited, self.rules_fired
        )
    }
}

/// Return `true` when `prompt` reads like an engineering, debugging, or repo task.
pub fn engineering_task(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    if lower.trim().is_empty() {
        return false;
    }
    const KEYWORDS: &[&str] = &[
        "bug",
        "fix",
        "error",
        "fail",
        "panic",
        "crash",
        "compile",
        "build",
        "test",
        "clippy",
        "cargo",
        "rustc",
        "refactor",
        "implement",
        "patch",
        "diff",
        "commit",
        "branch",
        "merge",
        "pr ",
        "issue",
        "debug",
        "trace",
        "stack",
        "timeout",
        "segfault",
        "regression",
        "config",
        "yaml",
        "toml",
        "json",
        "crate",
        "module",
        "function",
        "struct",
        "trait",
        "schema",
        "endpoint",
        "socket",
        "port",
        "docker",
        "podman",
        "systemd",
        "deploy",
        "release",
        "workflow",
        "ci ",
        "git ",
        "grep",
        "edit_file",
        "apply_patch",
        "run_terminal",
    ];
    if KEYWORDS.iter().any(|k| lower.contains(k)) {
        return true;
    }
    if lower.contains("::") || lower.contains(".rs") || lower.contains(".toml") || lower.contains(".py") || lower.contains(".ts") {
        return true;
    }
    !extract_paths(prompt, 1).is_empty()
}

/// Return `true` when a tool call represents an engineering failure worth recalling on.
pub fn engineering_failure(call: &CallRecord) -> bool {
    if !call.ok {
        return true;
    }
    looks_like_error_text(&call.output_snippet)
}

fn looks_like_error_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    const MARKERS: &[&str] = &[
        "error[e",
        "error:",
        "panicked at",
        "traceback",
        "exception",
        "failed",
        "assertion failed",
        "permission denied",
        "not found",
        "connection refused",
        "timed out",
        "exit_code\":",
        "syntax error",
        "type mismatch",
        "cannot find",
    ];
    for m in MARKERS {
        if *m == "exit_code\":" {
            if let Some(pos) = lower.find(m) {
                let rest = lower[pos + m.len()..].trim_start();
                if let Some(first) = rest.chars().next()
                    && first.is_ascii_digit()
                    && first != '0'
                {
                    return true;
                }
            }
        } else if lower.contains(m) {
            return true;
        }
    }
    false
}

fn extract_paths(text: &str, max_items: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in text.split_whitespace() {
        let cleaned = raw
            .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | ':' | '<' | '>'));
        if cleaned.len() < 3 || cleaned.starts_with("http://") || cleaned.starts_with("https://") {
            continue;
        }
        let has_sep = cleaned.contains('/') || cleaned.contains('\\');
        let has_ext = cleaned.contains('.')
            && cleaned
                .rsplit('.')
                .next()
                .is_some_and(|ext| (1..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()));
        if (has_sep || has_ext) && !cleaned.ends_with('.') && seen.insert(cleaned.to_owned()) {
            out.push(cleaned.to_owned());
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

fn extract_symbols(text: &str, max_items: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':')) {
        let tok = raw.trim_matches(':');
        if tok.len() < 4 || tok.len() > 64 {
            continue;
        }
        let is_snake = tok.contains('_') && tok.chars().any(|c| c.is_alphabetic());
        let is_path = tok.contains("::") && tok.chars().any(|c| c.is_alphabetic());
        let is_camel = tok.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && tok.chars().any(|c| c.is_ascii_lowercase())
            && tok.chars().skip(1).any(|c| c.is_ascii_uppercase());
        if (is_snake || is_path || is_camel) && seen.insert(tok.to_owned()) {
            out.push(tok.to_owned());
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

fn extract_error_tokens(text: &str, max_items: usize) -> Vec<String> {
    const KEEP: &[&str] = &[
        "error",
        "panic",
        "panicked",
        "timeout",
        "refused",
        "denied",
        "missing",
        "invalid",
        "mismatch",
        "borrow",
        "lifetime",
        "overflow",
        "underflow",
        "segfault",
        "deadlock",
        "corrupt",
        "truncate",
        "not_found",
        "traceback",
        "exception",
        "syntax",
        "undefined",
        "unresolved",
        "ambiguous",
    ];
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for tok in tokenize(text) {
        let is_code = (tok.starts_with('e') && tok.len() == 5 && tok[1..].chars().all(|c| c.is_ascii_digit()))
            || KEEP.contains(&tok.as_str());
        if is_code && seen.insert(tok.clone()) {
            out.push(tok);
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_engineering_tasks_and_ignores_chitchat() {
        assert!(engineering_task("Fix the clippy warning in crates/ariadne-know/src/lib.rs"));
        assert!(engineering_task("Why does cargo test panic with E0382?"));
        assert!(engineering_task("Refactor ToolRegistry::configure_deferred"));
        assert!(!engineering_task("Good morning! How are you today?"));
        assert!(!engineering_task("Tell me a short story about cats"));
    }

    #[test]
    fn detects_engineering_failures() {
        assert!(engineering_failure(&CallRecord {
            tool: "run_terminal".to_owned(),
            args_snippet: "cargo test".to_owned(),
            ok: false,
            output_snippet: "exit 101".to_owned(),
        }));
        assert!(engineering_failure(&CallRecord {
            tool: "run_terminal".to_owned(),
            args_snippet: "cargo check".to_owned(),
            ok: true,
            output_snippet: "error[E0308]: mismatched types".to_owned(),
        }));
        assert!(engineering_failure(&CallRecord {
            tool: "run_terminal".to_owned(),
            args_snippet: "ls".to_owned(),
            ok: true,
            output_snippet: r#"{"exit_code": 127, "stderr": "foo"}"#.to_owned(),
        }));
        assert!(!engineering_failure(&CallRecord {
            tool: "read_file".to_owned(),
            args_snippet: "Cargo.toml".to_owned(),
            ok: true,
            output_snippet: "[workspace]".to_owned(),
        }));
    }

    #[test]
    fn synthesizes_and_bounds_engineering_queries() {
        let q = EngineeringQuery::from_turn(
            "Fix TripwireEngine::check_once in crates/ariadne-know/src/tripwire.rs",
            "/repo/ariadne",
        );
        assert!(!q.is_empty());
        assert!(!q.has_failure());
        assert!(q.paths.iter().any(|p| p.contains("tripwire.rs")));
        assert!(q.symbols.iter().any(|s| s.contains("TripwireEngine")));

        let fq = EngineeringQuery::from_failure(
            "run cargo test",
            &CallRecord {
                tool: "run_terminal".to_owned(),
                args_snippet: "cargo test -p ariadne-know".to_owned(),
                ok: false,
                output_snippet: "error[E0425]: cannot find value foo_bar in src/lib.rs".to_owned(),
            },
        );
        assert!(fq.has_failure());
        assert_eq!(fq.tools_failed, vec!["run_terminal"]);
        assert!(fq.error_tokens.contains(&"e0425".to_owned()));
        let rendered = fq.render(80);
        assert!(rendered.chars().count() <= 80);
        assert!(rendered.contains("failed:"));
    }

    #[test]
    fn evidence_use_formats_summary() {
        let mut ev = EvidenceUse::empty();
        assert_eq!(ev.summary(), "recalled=0 opened=0 cited=0 rules=0");
        ev.recalled = 3;
        ev.opened = 1;
        ev.cited = 2;
        ev.rules_fired = 1;
        assert_eq!(ev.summary(), "recalled=3 opened=1 cited=2 rules=1");
    }
}
