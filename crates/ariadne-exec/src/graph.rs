//! Execution graph, capability grant model, outcome types, and grant attenuation.

use std::fs;
use std::path::Path;

use ariadne_core::FabricGrantConfig;
use ariadne_tools::contract::{ResourceScope, ToolContract, normalise_path};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Minimum OS isolation profile for `run_terminal` process execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionProfile {
    #[default]
    Full,
    Restricted,
    Sandboxed,
}

impl ExecutionProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Restricted => "restricted",
            Self::Sandboxed => "sandboxed",
        }
    }
}

pub fn parse_execution_profile(raw: &str) -> ExecutionProfile {
    match raw.trim().to_ascii_lowercase().as_str() {
        "restricted" => ExecutionProfile::Restricted,
        "sandboxed" => ExecutionProfile::Sandboxed,
        _ => ExecutionProfile::Full,
    }
}

/// Scoped, budgeted, time-bounded capability grant authorizing tool execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGrant {
    pub capability: String,
    pub scope: String,
    pub issuer: String,
    pub budget: u64,
    /// Expiry timestamp in Unix seconds (`expires_at_ns` alias accepted and normalized).
    #[serde(default, alias = "expires_at_ns")]
    pub expires_unix: u64,
}

/// One tool call node inside an `ExecutionGraph`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionNode {
    pub id: String,
    pub call_index: usize,
    pub tool: String,
    pub toolset: String,
    pub raw_args: String,
    pub args: Value,
    pub contract: ToolContract,
    pub scope: ResourceScope,
}

/// Validatable batch of tool calls sharing a task ID, workspace, and grant set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionGraph {
    pub task_id: String,
    pub workspace: String,
    pub source_revision: String,
    pub nodes: Vec<ExecutionNode>,
    pub grants: Vec<CapabilityGrant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Succeeded,
    Failed,
    Refused,
    Cancelled,
}

/// Structured result of executing a single node through the fabric.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationOutcome {
    pub node_id: String,
    pub tool: String,
    pub status: OperationStatus,
    pub output: String,
    pub duration_ms: u64,
    pub artifact_hash: Option<String>,
    pub contract: ToolContract,
}

/// Resource-aware concurrency bound passed into `Scheduler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceGate {
    pub max_parallel: usize,
}

impl Default for ResourceGate {
    fn default() -> Self {
        Self { max_parallel: 4 }
    }
}

impl ResourceGate {
    pub fn clamp(&self, requested: usize) -> usize {
        requested.min(self.max_parallel).max(1)
    }
}

/// Pure filesystem lookup of the current git HEAD commit hash (zero subprocesses).
/// Handles normal repos, worktree `.git` files, loose refs, and `packed-refs`.
pub fn resolve_git_revision(workspace: &Path) -> String {
    let mut dir = Some(workspace);
    let git_dir = loop {
        let Some(cur) = dir else {
            return String::new();
        };
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            break dot_git;
        }
        if dot_git.is_file()
            && let Ok(text) = fs::read_to_string(&dot_git)
            && let Some(raw) = text.trim().strip_prefix("gitdir:")
        {
            let target = Path::new(raw.trim());
            break if target.is_absolute() {
                target.to_path_buf()
            } else {
                cur.join(target)
            };
        }
        dir = cur.parent();
    };

    let Ok(head) = fs::read_to_string(git_dir.join("HEAD")) else {
        return String::new();
    };
    let head = head.trim();
    if let Some(ref_name) = head.strip_prefix("ref:") {
        let ref_name = ref_name.trim();
        let ref_path = git_dir.join(ref_name);
        if let Ok(hash) = fs::read_to_string(ref_path) {
            return hash.trim().to_owned();
        }
        if let Ok(packed) = fs::read_to_string(git_dir.join("packed-refs")) {
            for line in packed.lines() {
                let l = line.trim();
                if l.is_empty() || l.starts_with('#') || l.starts_with('^') {
                    continue;
                }
                if let Some((hash, name)) = l.split_once(' ')
                    && name.trim() == ref_name
                {
                    return hash.trim().to_owned();
                }
            }
        }
        String::new()
    } else if head.len() >= 7 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        head.to_owned()
    } else {
        String::new()
    }
}

/// Convert operator-configured `FabricGrantConfig` entries into trusted `CapabilityGrant`s.
pub fn grants_from_config(
    cfg_grants: &[FabricGrantConfig],
    workspace: &Path,
) -> Vec<CapabilityGrant> {
    let ws = normalise_path(&workspace.display().to_string());
    let mut out = Vec::new();
    for g in cfg_grants {
        let cap = g.capability.trim();
        let raw_scope = g.scope.trim();
        if cap.is_empty() || raw_scope.is_empty() {
            continue;
        }
        let scope = if raw_scope == "." || raw_scope == "$workspace" {
            ws.clone()
        } else if let Some(rest) = raw_scope.strip_prefix("$workspace/") {
            format!("{}/{}", ws.trim_end_matches('/'), rest)
        } else {
            raw_scope.to_owned()
        };
        out.push(CapabilityGrant {
            capability: cap.to_owned(),
            scope,
            issuer: "operator".to_owned(),
            budget: g.budget.max(1),
            expires_unix: g.expires_unix,
        });
    }
    out
}

fn canonical_cap(cap: &str) -> &str {
    match cap.trim() {
        "files.read" => "fs.read",
        "files.write" => "fs.write",
        "network.read" => "net.read",
        other => other,
    }
}

fn capability_allowed_for_toolsets(cap: &str, allowed_toolsets: &[String]) -> bool {
    if allowed_toolsets.is_empty() {
        return true;
    }
    let cap = canonical_cap(cap);
    let has = |ts: &str| allowed_toolsets.iter().any(|t| t == ts || t == "*");
    if cap == "fs.read" {
        has("fs") || has("vision") || has("skills")
    } else if cap == "fs.write" {
        has("fs") || has("patch")
    } else if cap == "process.spawn" || cap.starts_with("process.spawn:") {
        has("shell")
    } else if cap == "net.read" {
        has("web")
    } else {
        false
    }
}

/// Strictly attenuate parent grants for a delegated child agent.
///
/// - Re-stamps issuer to `"parent_task"`.
/// - Always drops `ext.write`.
/// - Drops capabilities not backed by `allowed_toolsets`.
/// - Narrows wildcard `"*"` write/process scopes to `workspace` when non-empty.
/// - Carries only remaining unspent budget (dropping exhausted grants).
pub fn narrow_child_grants(
    parent_grants: &[CapabilityGrant],
    parent_usage: &[u64],
    allowed_toolsets: &[String],
    workspace: &Path,
) -> Vec<CapabilityGrant> {
    let ws = normalise_path(&workspace.display().to_string());
    let mut out = Vec::new();
    for (idx, g) in parent_grants.iter().enumerate() {
        let cap = g.capability.trim();
        if cap == "ext.write" || cap.starts_with("ext.write:") {
            continue;
        }
        if !capability_allowed_for_toolsets(cap, allowed_toolsets) {
            continue;
        }
        let used = parent_usage.get(idx).copied().unwrap_or(0);
        let remaining = if g.budget == 0 {
            0 // 0 means unbounded within the task (upstream graph.hpp:34).
        } else {
            let rem = g.budget.saturating_sub(used);
            if rem == 0 {
                continue;
            }
            rem
        };
        let canon = canonical_cap(cap);
        let is_mut =
            canon == "fs.write" || canon == "process.spawn" || canon.starts_with("process.spawn:");
        let scope = if is_mut && g.scope.trim() == "*" && !ws.is_empty() {
            ws.clone()
        } else {
            g.scope.clone()
        };
        out.push(CapabilityGrant {
            capability: g.capability.clone(),
            scope,
            issuer: "parent_task".to_owned(),
            budget: remaining,
            expires_unix: g.expires_unix,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-exec-graph-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn resolves_git_revision_from_loose_and_packed_refs() {
        let dir = temp_dir("gitrev");
        let git = dir.join(".git");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(git.join("refs/heads/main"), "deadbeefcafebabe\n").unwrap();
        assert_eq!(resolve_git_revision(&dir), "deadbeefcafebabe");

        fs::remove_file(git.join("refs/heads/main")).unwrap();
        fs::write(
            git.join("packed-refs"),
            "# pack-refs\n1122334455667788 refs/heads/main\n",
        )
        .unwrap();
        assert_eq!(resolve_git_revision(&dir), "1122334455667788");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn narrow_child_grants_attenuates_scope_effect_and_budget() {
        let ws = Path::new("/tmp/ws");
        let parent = vec![
            CapabilityGrant {
                capability: "fs.read".to_owned(),
                scope: "*".to_owned(),
                issuer: "operator".to_owned(),
                budget: 5,
                expires_unix: 0,
            },
            CapabilityGrant {
                capability: "fs.write".to_owned(),
                scope: "*".to_owned(),
                issuer: "operator".to_owned(),
                budget: 3,
                expires_unix: 0,
            },
            CapabilityGrant {
                capability: "ext.write".to_owned(),
                scope: "*".to_owned(),
                issuer: "operator".to_owned(),
                budget: 10,
                expires_unix: 0,
            },
            CapabilityGrant {
                capability: "process.spawn".to_owned(),
                scope: "*".to_owned(),
                issuer: "operator".to_owned(),
                budget: 2,
                expires_unix: 0,
            },
        ];
        let usage = [2, 1, 0, 2]; // process.spawn is exhausted
        let child = narrow_child_grants(&parent, &usage, &["fs".to_owned()], ws);

        assert_eq!(child.len(), 2);
        assert_eq!(child[0].capability, "fs.read");
        assert_eq!(child[0].issuer, "parent_task");
        assert_eq!(child[0].budget, 3);
        assert_eq!(child[1].capability, "fs.write");
        assert_eq!(child[1].budget, 2);
        assert_ne!(child[1].scope, "*");
    }
}
