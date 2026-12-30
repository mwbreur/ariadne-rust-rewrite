//! Deferred tool search engine (BM25 + name-affinity ranking, token estimation,
//! activation gating, and bridge tool names).

use std::collections::HashMap;

use serde_json::Value;

use crate::ToolEntry;

pub const TOOL_SEARCH_NAME: &str = "tool_search";
pub const TOOL_DESCRIBE_NAME: &str = "tool_describe";
pub const TOOL_CALL_NAME: &str = "tool_call";

pub fn is_bridge_tool(name: &str) -> bool {
    matches!(
        name,
        TOOL_SEARCH_NAME | TOOL_DESCRIBE_NAME | TOOL_CALL_NAME
    )
}

#[derive(Debug, Clone)]
pub struct DeferredConfig {
    pub enabled: bool,
    pub threshold_pct: f64,
    pub search_default_limit: usize,
    pub max_search_limit: usize,
    pub always_load: Vec<String>,
}

impl Default for DeferredConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_pct: 5.0,
            search_default_limit: 5,
            max_search_limit: 20,
            always_load: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub name: String,
    pub description: String,
    pub toolset: String,
    pub parameters: Value,
    pub tokens: Vec<String>,
}

/// Split text on non-alphanumeric delimiters and camelCase boundaries, lowercased.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in text.chars() {
        if !ch.is_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_uppercase() && prev_lower && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        for lc in ch.to_lowercase() {
            cur.push(lc);
        }
        prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Compute name affinity bonus for a tool name against a query.
pub fn name_affinity(query: &str, query_tokens: &[String], name: &str) -> f64 {
    let q = query.trim().to_ascii_lowercase();
    let n = name.to_ascii_lowercase();
    if q.is_empty() || n.is_empty() {
        return 0.0;
    }
    let mut score = 0.0;
    if n == q {
        score += 10.0;
    } else if n.starts_with(&q) || n.contains(&q) {
        score += 4.0;
    }
    let name_tokens = tokenize(name);
    if !name_tokens.is_empty() && !query_tokens.is_empty() {
        let matched = name_tokens
            .iter()
            .filter(|nt| query_tokens.iter().any(|qt| qt == *nt))
            .count();
        score += 3.0 * (matched as f64 / name_tokens.len() as f64);
    }
    score
}

/// Rank catalog entries using BM25 (`k1 = 1.5, b = 0.75`) plus name affinity.
pub fn search_catalog(catalog: &[CatalogEntry], query: &str, limit: usize) -> Vec<CatalogEntry> {
    if catalog.is_empty() {
        return Vec::new();
    }
    let q_tokens = tokenize(query);
    let n_docs = catalog.len() as f64;
    let avg_len = catalog.iter().map(|e| e.tokens.len()).sum::<usize>() as f64 / n_docs;
    let mut df: HashMap<&str, usize> = HashMap::new();
    for entry in catalog {
        let mut seen = std::collections::HashSet::new();
        for tok in &entry.tokens {
            if seen.insert(tok.as_str()) {
                *df.entry(tok.as_str()).or_insert(0) += 1;
            }
        }
    }

    let k1 = 1.5;
    let b = 0.75;
    let mut scored: Vec<(f64, usize)> = catalog
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let mut bm25 = 0.0;
            let dl = entry.tokens.len() as f64;
            let denom_norm = k1 * (1.0 - b + b * if avg_len > 0.0 { dl / avg_len } else { 1.0 });
            for qt in &q_tokens {
                let tf = entry.tokens.iter().filter(|t| *t == qt).count() as f64;
                if tf == 0.0 {
                    continue;
                }
                let doc_freq = *df.get(qt.as_str()).unwrap_or(&0) as f64;
                let idf = ((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
                bm25 += idf * ((tf * (k1 + 1.0)) / (tf + denom_norm));
            }
            let total = bm25 + name_affinity(query, &q_tokens, &entry.name);
            (total, idx)
        })
        .collect();

    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let take = limit.max(1).min(catalog.len());
    scored
        .into_iter()
        .take(take)
        .filter(|(s, _)| q_tokens.is_empty() || *s > 0.0)
        .map(|(_, idx)| catalog[idx].clone())
        .collect()
}

/// Rough token estimate over serialized OpenAI tool definitions (~4 chars/token).
pub fn estimate_tokens_from_schemas(tool_defs: &[Value]) -> usize {
    tool_defs
        .iter()
        .map(|v| v.to_string().len().div_ceil(4))
        .sum()
}

/// Decide whether deferred tool search should activate for the current catalog.
pub fn should_activate(
    cfg: &DeferredConfig,
    deferrable_tokens: usize,
    context_length: Option<u64>,
) -> bool {
    if !cfg.enabled || deferrable_tokens == 0 {
        return false;
    }
    match context_length {
        Some(ctx) if ctx > 0 => {
            (deferrable_tokens as f64) >= (ctx as f64) * (cfg.threshold_pct.max(0.0) / 100.0)
        }
        _ => deferrable_tokens >= 1500 || cfg.threshold_pct <= 0.0,
    }
}

/// Returns true for executable entries eligible for deferral (MCP, cron, maze, etc.).
pub fn is_deferrable_entry(entry: &ToolEntry, always_load: &[String]) -> bool {
    if entry.handler.is_none()
        || is_bridge_tool(&entry.name)
        || always_load.iter().any(|n| n == &entry.name)
    {
        return false;
    }
    !matches!(
        entry.toolset.as_str(),
        "fs" | "shell" | "vision" | "web" | "skills" | "plan" | "agent" | "desktop"
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn mk_entry(name: &str, toolset: &str, desc: &str) -> CatalogEntry {
        let mut tokens = tokenize(name);
        tokens.extend(tokenize(toolset));
        tokens.extend(tokenize(desc));
        CatalogEntry {
            name: name.to_owned(),
            description: desc.to_owned(),
            toolset: toolset.to_owned(),
            parameters: json!({"type": "object"}),
            tokens,
        }
    }

    #[test]
    fn tokenizes_delimiters_and_camel_case() {
        assert_eq!(tokenize("getUserProfile_v2"), vec!["get", "user", "profile", "v2"]);
        assert_eq!(tokenize("mcp:github/list-PRs"), vec!["mcp", "github", "list", "prs"]);
    }

    #[test]
    fn search_catalog_ranks_name_match_first() {
        let cat = vec![
            mk_entry("pulse_weather", "mcp:pulse", "Fetch weather forecast"),
            mk_entry("github_create_issue", "mcp:github", "Create a new GitHub issue"),
            mk_entry("cron_list", "cron", "List scheduled jobs"),
        ];
        let hits = search_catalog(&cat, "github issue", 5);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].name, "github_create_issue");

        let exact = search_catalog(&cat, "cron_list", 2);
        assert_eq!(exact[0].name, "cron_list");
    }

    #[test]
    fn activation_gate_respects_threshold_and_enabled_flag() {
        let mut cfg = DeferredConfig::default();
        assert!(!should_activate(&cfg, 0, Some(10_000)));
        assert!(!should_activate(&cfg, 400, Some(10_000))); // 4% < 5%
        assert!(should_activate(&cfg, 500, Some(10_000))); // 5% == 5%
        assert!(!should_activate(&cfg, 1000, None)); // < 1500
        assert!(should_activate(&cfg, 1500, None));

        cfg.enabled = false;
        assert!(!should_activate(&cfg, 50_000, Some(10_000)));
    }
}
