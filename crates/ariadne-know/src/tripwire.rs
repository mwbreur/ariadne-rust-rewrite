//! Tripwire rules loaded from local markdown files or MazeMaker rule rows.
//!
//! Each rule fires at most once per `(id, tool)` pair to avoid nagging loops.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::parse_frontmatter;

const MAX_RULE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    Warn,
    Veto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TripwireRule {
    pub id: String,
    pub action: RuleAction,
    pub tools: Vec<String>,
    pub match_terms: Vec<String>,
    pub message: String,
    pub source: String,
}

impl TripwireRule {
    fn matches(&self, tool: &str, args_lower: &str) -> bool {
        if !self.tools.is_empty() && !self.tools.iter().any(|t| t == "*" || t == tool) {
            return false;
        }
        if !self.match_terms.is_empty()
            && !self.match_terms.iter().any(|term| {
                let needle = term.to_lowercase();
                !needle.is_empty() && args_lower.contains(&needle)
            })
        {
            return false;
        }
        true
    }
}

fn parse_list(raw: Option<&String>) -> Vec<String> {
    raw.map(|s| {
        s.trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(',')
            .map(|t| t.trim().trim_matches(|c| c == '"' || c == '\''))
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

fn parse_rule_markdown(fallback_id: &str, text: &str, source: String) -> Option<TripwireRule> {
    let (fm, body) = parse_frontmatter(text);
    let id = fm
        .get("id")
        .or_else(|| fm.get("name"))
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| fallback_id.to_owned());
    let action = match fm
        .get("action")
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("veto") | Some("block") | Some("deny") => RuleAction::Veto,
        _ => RuleAction::Warn,
    };
    let tools = parse_list(fm.get("tools").or_else(|| fm.get("tool")));
    let match_terms = parse_list(fm.get("match").or_else(|| fm.get("patterns")));
    let message = fm
        .get("message")
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .or_else(|| {
            body.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("tripwire rule '{id}' matched"));
    if tools.is_empty() && match_terms.is_empty() {
        return None;
    }
    Some(TripwireRule {
        id,
        action,
        tools,
        match_terms,
        message,
        source,
    })
}

/// Load `*.md` tripwire rules from `dir` (non-symlink files up to 64 KiB).
pub fn load_rules_dir(dir: &Path) -> Vec<TripwireRule> {
    let mut rules = Vec::new();
    if !dir.is_dir() {
        return rules;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return rules;
    };
    let mut paths = Vec::new();
    for item in rd.flatten() {
        let path = item.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_RULE_BYTES {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) == Some("md") {
            paths.push(path);
        }
    }
    paths.sort();
    for path in paths {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let fallback = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("rule");
        if let Some(rule) = parse_rule_markdown(fallback, &text, path.display().to_string()) {
            rules.push(rule);
        }
    }
    rules
}

/// Parse a MazeMaker rule record JSON object into a `TripwireRule`.
pub fn parse_maze_rule_row(row: &Value) -> Option<TripwireRule> {
    let obj = row.as_object()?;
    let id_str = obj
        .get("id")
        .and_then(|v| v.as_str().map(str::to_owned).or_else(|| v.as_i64().map(|n| format!("maze-{n}"))))
        .or_else(|| obj.get("label").and_then(|v| v.as_str()).map(str::to_owned))
        .unwrap_or_else(|| "maze-rule".to_owned());

    if let Some(content) = obj.get("content").and_then(|v| v.as_str())
        && content.trim_start_matches('\u{feff}').starts_with("---")
        && let Some(parsed) = parse_rule_markdown(&id_str, content, format!("maze:{id_str}"))
    {
        return Some(parsed);
    }

    let action = match obj
        .get("action")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("veto") | Some("block") | Some("deny") => RuleAction::Veto,
        _ => RuleAction::Warn,
    };
    let json_list = |key: &str| -> Vec<String> {
        match obj.get(key) {
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            Some(Value::String(s)) => parse_list(Some(&s.clone())),
            _ => Vec::new(),
        }
    };
    let tools = {
        let t = json_list("tools");
        if t.is_empty() { json_list("tool") } else { t }
    };
    let match_terms = {
        let m = json_list("match");
        if m.is_empty() { json_list("patterns") } else { m }
    };
    let message = obj
        .get("message")
        .or_else(|| obj.get("content"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("tripwire rule '{id_str}' matched"));
    if tools.is_empty() && match_terms.is_empty() {
        return None;
    }
    Some(TripwireRule {
        id: id_str.clone(),
        action,
        tools,
        match_terms,
        message,
        source: format!("maze:{id_str}"),
    })
}

/// Evaluates loaded tripwire rules against tool calls, firing each `(id, tool)` once.
#[derive(Debug, Clone, Default)]
pub struct TripwireEngine {
    rules: Vec<TripwireRule>,
    fired: BTreeSet<String>,
}

impl TripwireEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_dirs(dirs: &[PathBuf]) -> Self {
        let mut eng = Self::new();
        let mut seen_ids = BTreeSet::new();
        for dir in dirs {
            for rule in load_rules_dir(dir) {
                if seen_ids.insert(rule.id.clone()) {
                    eng.add_rule(rule);
                }
            }
        }
        eng
    }

    pub fn add_rule(&mut self, rule: TripwireRule) {
        self.rules.push(rule);
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Return rules matching `(tool, args_json)` that have not fired yet for `"{id}:{tool}"`.
    pub fn check_once(&mut self, tool: &str, args_json: &str) -> Vec<&TripwireRule> {
        let args_lower = args_json.to_lowercase();
        let mut matched_idx = Vec::new();
        for (i, rule) in self.rules.iter().enumerate() {
            if !rule.matches(tool, &args_lower) {
                continue;
            }
            let fire_key = format!("{}:{tool}", rule.id);
            if self.fired.insert(fire_key) {
                matched_idx.push(i);
            }
        }
        matched_idx.into_iter().map(|i| &self.rules[i]).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-tripwire-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn loads_markdown_rules_and_fires_once_per_id_and_tool() {
        let dir = temp_dir("load");
        fs::write(
            dir.join("no-rm-rf.md"),
            "---\nid: no-rm-rf\naction: veto\ntools: [run_terminal]\nmatch: [rm -rf /]\n---\nRefusing destructive rm -rf /.\n",
        )
        .unwrap();
        fs::write(dir.join("ignore.txt"), "not markdown").unwrap();

        let mut eng = TripwireEngine::from_dirs(std::slice::from_ref(&dir));
        assert_eq!(eng.len(), 1);

        let first = eng.check_once("run_terminal", r#"{"cmd":"rm -rf /tmp/x"}"#);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].action, RuleAction::Veto);
        assert!(first[0].message.contains("Refusing"));

        // Same (id, tool) does not fire a second time.
        let second = eng.check_once("run_terminal", r#"{"cmd":"rm -rf /var"}"#);
        assert!(second.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_maze_rule_rows_in_json_and_frontmatter_forms() {
        let r1 = parse_maze_rule_row(&json!({
            "id": 42,
            "action": "warn",
            "tools": ["edit_file"],
            "match": ["Cargo.lock"],
            "message": "Avoid hand-editing Cargo.lock"
        }))
        .unwrap();
        assert_eq!(r1.id, "maze-42");
        assert_eq!(r1.action, RuleAction::Warn);
        assert_eq!(r1.tools, vec!["edit_file"]);

        let r2 = parse_maze_rule_row(&json!({
            "label": "rule:deploy",
            "content": "---\nid: prod-veto\naction: veto\ntools: [run_terminal]\nmatch: [kubectl delete ns prod]\n---\nBlocked prod deletion.\n"
        }))
        .unwrap();
        assert_eq!(r2.id, "prod-veto");
        assert_eq!(r2.action, RuleAction::Veto);
    }
}
