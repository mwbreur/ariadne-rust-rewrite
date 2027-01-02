//! Fail-closed capability grant validation and symlink-aware path containment.

use std::fs;
use std::path::{Path, PathBuf};

use ariadne_tools::contract::{Effect, normalise_path};
use serde::{Deserialize, Serialize};

use crate::graph::{CapabilityGrant, ExecutionGraph};

pub const TRUSTED_ISSUERS: &[&str] = &["operator", "local_policy", "parent_task"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationError {
    pub code: String,
    pub message: String,
}

impl ValidationError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for ValidationError {}

pub fn required_capability(effect: Effect) -> Option<&'static str> {
    match effect {
        Effect::Read => Some("fs.read"),
        Effect::WriteFs => Some("fs.write"),
        Effect::Process => Some("process.spawn"),
        Effect::Network => Some("net.read"),
        Effect::ExternalWrite => Some("ext.write"),
        Effect::Unknown => None,
    }
}

fn canonicalize_deepest(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    let mut missing = Vec::new();
    let mut cur = Some(path);
    while let Some(p) = cur {
        if let Ok(canon) = fs::canonicalize(p) {
            let mut out = canon;
            for part in missing.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        if let Some(name) = p.file_name() {
            missing.push(name.to_os_string());
        } else {
            break;
        }
        cur = p.parent();
    }
    PathBuf::from(normalise_path(&path.display().to_string()))
}

/// Check whether `target_path` is contained inside `grant_scope`, resolving
/// symlinks on the deepest existing ancestor so symlink escapes are rejected.
pub fn scope_contains_path(grant_scope: &str, target_path: &str) -> Result<bool, String> {
    let gs = grant_scope.trim();
    if gs == "*" {
        return Ok(true);
    }
    if gs.is_empty() {
        return Err("empty grant scope".to_owned());
    }
    let norm_grant = normalise_path(gs);
    let norm_target = normalise_path(target_path);
    let canon_grant = canonicalize_deepest(Path::new(&norm_grant));
    let canon_target = canonicalize_deepest(Path::new(&norm_target));

    #[cfg(windows)]
    {
        let g = canon_grant.display().to_string().to_ascii_lowercase();
        let t = canon_target.display().to_string().to_ascii_lowercase();
        Ok(Path::new(&t).starts_with(Path::new(&g)))
    }
    #[cfg(not(windows))]
    {
        Ok(canon_target.starts_with(&canon_grant))
    }
}

fn canonical_capability(cap: &str) -> &str {
    match cap.trim() {
        "files.read" => "fs.read",
        "files.write" => "fs.write",
        "network.read" => "net.read",
        other => other,
    }
}

fn capability_matches(grant_cap: &str, required: &str) -> bool {
    let grant_cap = canonical_capability(grant_cap);
    let required = canonical_capability(required);
    grant_cap == required
        || grant_cap == "*"
        || (required == "process.spawn"
            && (grant_cap == "process.spawn:restricted" || grant_cap == "process.spawn:sandboxed"))
}

fn expires_unix_secs(raw: u64) -> u64 {
    // Normalize upstream `expires_at_ns` timestamps (> ~year 2286 in seconds).
    if raw > 10_000_000_000_000 {
        raw / 1_000_000_000
    } else {
        raw
    }
}

/// Validate one grant's issuer, capability, scope, budget, and expiry.
/// `budget == 0` is treated as unbounded within the task (upstream `graph.hpp:34`).
pub fn validate_grant(grant: &CapabilityGrant, now_unix: u64) -> Result<(), ValidationError> {
    if !TRUSTED_ISSUERS.contains(&grant.issuer.trim()) {
        return Err(ValidationError::new(
            "untrusted_issuer",
            format!("untrusted grant issuer '{}'", grant.issuer),
        ));
    }
    if grant.capability.trim().is_empty() {
        return Err(ValidationError::new(
            "empty_capability",
            "grant capability must not be empty",
        ));
    }
    if grant.scope.trim().is_empty() {
        return Err(ValidationError::new(
            "empty_scope",
            "grant scope must not be empty",
        ));
    }
    let exp = expires_unix_secs(grant.expires_unix);
    if exp > 0 && exp <= now_unix {
        return Err(ValidationError::new(
            "expired_grant",
            format!("grant '{}' expired at {}", grant.capability, grant.expires_unix),
        ));
    }
    Ok(())
}

/// Validate all nodes and grants in `graph`, returning cumulative budget usage per grant.
pub fn validate_graph(graph: &ExecutionGraph, now_unix: u64) -> Result<Vec<u64>, ValidationError> {
    for grant in &graph.grants {
        validate_grant(grant, now_unix)?;
    }

    let mut usage = vec![0u64; graph.grants.len()];
    for node in &graph.nodes {
        if !node.contract.supervised_ok() {
            return Err(ValidationError::new(
                "unclassified_tool",
                format!("tool '{}' is not fully classified for supervised execution", node.tool),
            ));
        }
        let Some(req_cap) = required_capability(node.contract.effect) else {
            return Err(ValidationError::new(
                "unknown_effect",
                format!("tool '{}' has unknown effect", node.tool),
            ));
        };

        let mut matched_idx: Option<usize> = None;
        for (idx, grant) in graph.grants.iter().enumerate() {
            if !capability_matches(grant.capability.trim(), req_cap) {
                continue;
            }
            if grant.budget > 0 && usage[idx] >= grant.budget {
                continue;
            }
            let scope_ok = match node.contract.effect {
                Effect::Read | Effect::WriteFs => {
                    if node.scope.paths.is_empty() {
                        true
                    } else {
                        let mut all_ok = true;
                        for p in &node.scope.paths {
                            match scope_contains_path(&grant.scope, p) {
                                Ok(true) => {}
                                _ => {
                                    all_ok = false;
                                    break;
                                }
                            }
                        }
                        all_ok
                    }
                }
                Effect::Process => {
                    grant.scope.trim() == "*"
                        || grant.scope.trim() == node.scope.program
                        || node.scope.program.is_empty()
                        || scope_contains_path(&grant.scope, &graph.workspace).unwrap_or(false)
                }
                Effect::Network | Effect::ExternalWrite => {
                    grant.scope.trim() == "*"
                        || (!node.scope.endpoint.is_empty() && grant.scope.trim() == node.scope.endpoint)
                }
                Effect::Unknown => false,
            };
            if scope_ok {
                matched_idx = Some(idx);
                break;
            }
        }

        let Some(idx) = matched_idx else {
            return Err(ValidationError::new(
                "grant_denied",
                format!(
                    "no valid grant with remaining budget covers '{}' (capability '{req_cap}')",
                    node.tool
                ),
            ));
        };
        usage[idx] += 1;
    }

    Ok(usage)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use ariadne_tools::contract::{builtin_contract, resolve_scope};
    use serde_json::json;

    use crate::graph::ExecutionNode;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-exec-val-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_node(idx: usize, tool: &str, args: serde_json::Value) -> ExecutionNode {
        let c = builtin_contract(tool);
        let scope = resolve_scope(&c, tool, "fs", &args);
        ExecutionNode {
            id: format!("n{idx}"),
            call_index: idx,
            tool: tool.to_owned(),
            toolset: "fs".to_owned(),
            raw_args: args.to_string(),
            args,
            contract: c,
            scope,
        }
    }

    #[test]
    fn rejects_untrusted_issuer_expired_and_over_budget_grants() {
        let g_bad = CapabilityGrant {
            capability: "fs.read".to_owned(),
            scope: "*".to_owned(),
            issuer: "model".to_owned(),
            budget: 5,
            expires_unix: 0,
        };
        assert_eq!(validate_grant(&g_bad, 100).unwrap_err().code, "untrusted_issuer");

        let g_exp = CapabilityGrant {
            capability: "fs.read".to_owned(),
            scope: "*".to_owned(),
            issuer: "operator".to_owned(),
            budget: 5,
            expires_unix: 50,
        };
        assert_eq!(validate_grant(&g_exp, 100).unwrap_err().code, "expired_grant");

        let ws = temp_dir("budget");
        let graph = ExecutionGraph {
            task_id: "t1".to_owned(),
            workspace: ws.display().to_string(),
            source_revision: String::new(),
            nodes: vec![
                make_node(0, "read_file", json!({"path": ws.join("a.rs")})),
                make_node(1, "read_file", json!({"path": ws.join("b.rs")})),
            ],
            grants: vec![CapabilityGrant {
                capability: "fs.read".to_owned(),
                scope: ws.display().to_string(),
                issuer: "operator".to_owned(),
                budget: 1,
                expires_unix: 0,
            }],
        };
        assert_eq!(validate_graph(&graph, 100).unwrap_err().code, "grant_denied");
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn rejects_lexical_traversal_outside_grant_scope() {
        let ws = temp_dir("scope");
        let outside = ws.parent().unwrap().join("outside-secret.txt");
        assert!(!scope_contains_path(&ws.display().to_string(), &outside.display().to_string()).unwrap());
        let traversal = ws.join("../outside-secret.txt");
        assert!(!scope_contains_path(&ws.display().to_string(), &traversal.display().to_string()).unwrap());
        assert!(scope_contains_path(&ws.display().to_string(), &ws.join("src/main.rs").display().to_string()).unwrap());
        let _ = fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_outside_workspace() {
        let ws = temp_dir("sym-ws");
        let ext = temp_dir("sym-ext");
        let secret = ext.join("secret.txt");
        fs::write(&secret, "top secret").unwrap();
        let link = ws.join("escape.txt");
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        assert!(!scope_contains_path(&ws.display().to_string(), &link.display().to_string()).unwrap());

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&ext);
    }
}
