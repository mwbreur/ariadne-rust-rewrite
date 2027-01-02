//! W17 (Phase 1): the model-proposed execution graph — parsing, the canonical
//! accepted-key set, and the internal proposal tool schema.
//!
//! Mirrors upstream `RC-0.3.0` `validate.cpp` (`parse_proposal`,
//! `proposal_accepted_keys`) and `coordinator.cpp` (`proposal_tool_entry`) so
//! the parser, the key set, and the tool schema cannot drift; the parity test
//! below asserts all three agree. Parse bounds are sanity limits on what a
//! model may hand over — acceptance policy lives in the coordinator and
//! [`crate::verifier`].

use serde_json::{Value, json};

use ariadne_tools::ToolEntry;
use crate::graph::{CapabilityGrant, ExecutionGraph, ExecutionNode};

/// The internal proposal tool name (upstream `kProposalToolName`). The agent
/// loop intercepts calls with this name before registry dispatch; the handler
/// below is a defensive stub that must never run in production.
pub const PROPOSAL_TOOL_NAME: &str = "ariadne_submit_execution_graph";

// Parse limits (upstream kParseMaxText / kParseMaxArray).
const PARSE_MAX_TEXT: usize = 65_536;
const PARSE_MAX_ARRAY: usize = 4096;
/// Upstream kMaxIdLen — resume_task_id bound.
const MAX_ID_LEN: usize = 128;

/// Per-task / per-node resource budget (upstream `TaskBudget` / node budget).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProposalBudget {
    pub wall_ms: Option<u64>,
    pub max_output_bytes: Option<u64>,
    pub max_parallel: Option<u32>,
    pub max_retries: Option<u32>,
}

/// The `task` object of a proposal (upstream parse: id/workspace are trusted
/// fields overwritten runtime-side; grants are rejected outright).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProposalTask {
    pub id: String,
    pub workspace: String,
    pub requested_outcome: String,
    pub source_revision: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub inputs: Vec<String>,
    pub budget: ProposalBudget,
}

/// One graph node (upstream `NodeSpec`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProposalNode {
    pub id: String,
    pub depends_on: Vec<String>,
    pub tool: String,
    pub arguments: Option<Value>,
    pub inputs: Vec<String>,
    pub acceptance_checks: Vec<String>,
    pub budget: ProposalBudget,
    pub verification: bool,
    pub replaces: String,
}

/// A parsed proposal draft (upstream `ExecutionGraph` model fields only).
#[derive(Debug, Clone, PartialEq)]
pub struct ProposalDraft {
    pub task: ProposalTask,
    pub nodes: Vec<ProposalNode>,
    pub revision: String,
    pub resume_task_id: String,
}

// ---- W17 sidecar: proposal-only fields kept OFF the batch-path types ----

/// Per-node proposal fields, parallel to `ExecutionGraph.nodes` by index.
/// Upstream carries these on the node itself; the Rust port keeps them in a
/// sidecar so the validated batch path (`validate.rs`, adversarial tests) and
/// its ~85 riding tests stay byte-identical. The digest covers both halves,
/// so the anchored information is the same.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeSpec {
    pub depends_on: Vec<String>,
    pub acceptance_checks: Vec<String>,
    pub budget: ProposalBudget,
    pub verification: bool,
    pub replaces: String,
}

/// The proposal sidecar for a whole graph (parallel to `graph.nodes`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProposalSpec {
    pub nodes: Vec<NodeSpec>,
}

/// Task-level proposal fields the scheduler's verification phase needs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskMeta {
    pub requested_outcome: String,
    pub acceptance_criteria: Vec<String>,
    pub constraints: Vec<String>,
    pub budget: ProposalBudget,
}

pub fn spec_from_draft(draft: &ProposalDraft) -> ProposalSpec {
    ProposalSpec {
        nodes: draft
            .nodes
            .iter()
            .map(|n| NodeSpec {
                depends_on: n.depends_on.clone(),
                acceptance_checks: n.acceptance_checks.clone(),
                budget: n.budget,
                verification: n.verification,
                replaces: n.replaces.clone(),
            })
            .collect(),
    }
}

pub fn task_meta_from_draft(draft: &ProposalDraft) -> TaskMeta {
    TaskMeta {
        requested_outcome: draft.task.requested_outcome.clone(),
        acceptance_criteria: draft.task.acceptance_criteria.clone(),
        constraints: draft.task.constraints.clone(),
        budget: draft.task.budget,
    }
}

fn budget_canonical(b: &ProposalBudget) -> Option<Value> {
    let mut obj = serde_json::Map::new();
    if let Some(v) = b.max_output_bytes {
        obj.insert("max_output_bytes".into(), json!(v));
    }
    if let Some(v) = b.max_parallel {
        obj.insert("max_parallel".into(), json!(v));
    }
    if let Some(v) = b.max_retries {
        obj.insert("max_retries".into(), json!(v));
    }
    if let Some(v) = b.wall_ms {
        obj.insert("wall_ms".into(), json!(v));
    }
    if obj.is_empty() {
        None
    } else {
        Some(Value::Object(obj))
    }
}

const MAX_PROPOSAL_NODES: usize = 64;
const MAX_TASK_CRITERIA: usize = 32;
const MAX_NODE_DEPS: usize = 64;
const MAX_NODE_CHECKS: usize = 32;
const MAX_BUDGET_WALL_MS: u64 = 3_600_000;
const MAX_BUDGET_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BUDGET_PARALLEL: u32 = 64;
const MAX_BUDGET_RETRIES: u32 = 10;

fn validate_budget(prefix: &str, b: &ProposalBudget, errors: &mut Vec<String>) {
    if let Some(v) = b.wall_ms
        && (v == 0 || v > MAX_BUDGET_WALL_MS)
    {
        errors.push(format!("{prefix}.wall_ms must be in 1..={MAX_BUDGET_WALL_MS}"));
    }
    if let Some(v) = b.max_output_bytes
        && (v == 0 || v > MAX_BUDGET_OUTPUT_BYTES)
    {
        errors.push(format!(
            "{prefix}.max_output_bytes must be in 1..={MAX_BUDGET_OUTPUT_BYTES}"
        ));
    }
    if let Some(v) = b.max_parallel
        && (v == 0 || v > MAX_BUDGET_PARALLEL)
    {
        errors.push(format!(
            "{prefix}.max_parallel must be in 1..={MAX_BUDGET_PARALLEL}"
        ));
    }
    if let Some(v) = b.max_retries
        && v > MAX_BUDGET_RETRIES
    {
        errors.push(format!("{prefix}.max_retries must be in 0..={MAX_BUDGET_RETRIES}"));
    }
}

/// Validate proposal structural caps and task/node resource budgets.
pub fn validate_proposal_budgets_and_caps(draft: &ProposalDraft) -> Vec<String> {
    let mut errors = Vec::new();
    if draft.nodes.len() > MAX_PROPOSAL_NODES {
        errors.push(format!(
            "proposal exceeds max {MAX_PROPOSAL_NODES} nodes (got {})",
            draft.nodes.len()
        ));
    }
    if draft.task.acceptance_criteria.len() > MAX_TASK_CRITERIA {
        errors.push(format!(
            "task.acceptance_criteria exceeds max {MAX_TASK_CRITERIA} entries (got {})",
            draft.task.acceptance_criteria.len()
        ));
    }
    validate_budget("task.budget", &draft.task.budget, &mut errors);
    for n in &draft.nodes {
        if n.depends_on.len() > MAX_NODE_DEPS {
            errors.push(format!(
                "nodes[{}].depends_on exceeds max {MAX_NODE_DEPS} entries",
                n.id
            ));
        }
        if n.acceptance_checks.len() > MAX_NODE_CHECKS {
            errors.push(format!(
                "nodes[{}].acceptance_checks exceeds max {MAX_NODE_CHECKS} entries",
                n.id
            ));
        }
        validate_budget(&format!("nodes[{}].budget", n.id), &n.budget, &mut errors);
    }
    errors
}

fn sorted_copy(values: &[String]) -> Vec<String> {
    let mut v = values.to_vec();
    v.sort();
    v
}

/// Canonical per-node JSON object (upstream `canonical_json` node shape, minus
/// the per-node budget this port does not carry on nodes). serde_json object
/// keys are a BTreeMap, so `to_string()` emits sorted keys like upstream's
/// `sort_json_keys`; arrays are sorted explicitly.
fn node_canonical(node: &ExecutionNode, spec: &NodeSpec) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("acceptance_checks".into(), json!(sorted_copy(&spec.acceptance_checks)));
    if let Some(b) = budget_canonical(&spec.budget) {
        obj.insert("budget".into(), b);
    }
    obj.insert("depends_on".into(), json!(sorted_copy(&spec.depends_on)));
    obj.insert("id".into(), json!(node.id));
    let mut op = serde_json::Map::new();
    op.insert("arguments".into(), node.args.clone());
    op.insert("tool".into(), json!(node.tool));
    obj.insert("operation".into(), Value::Object(op));
    if !spec.replaces.is_empty() {
        obj.insert("replaces".into(), json!(spec.replaces));
    }
    if spec.verification {
        obj.insert("verification".into(), json!(true));
    }
    Value::Object(obj)
}

/// Canonical graph JSON (upstream `canonical_json`): task fields, sorted
/// grants, nodes in order. Grants use upstream key names so an equivalent
/// graph digests identically across implementations.
fn graph_canonical(
    graph: &ExecutionGraph,
    spec: &ProposalSpec,
    meta: &TaskMeta,
    revision: &str,
) -> Value {
    let mut grants: Vec<&CapabilityGrant> = graph.grants.iter().collect();
    grants.sort_by(|a, b| {
        (&a.capability, &a.scope, &a.issuer, a.expires_unix, a.budget).cmp(&(
            &b.capability,
            &b.scope,
            &b.issuer,
            b.expires_unix,
            b.budget,
        ))
    });
    let grants_json: Vec<Value> = grants
        .iter()
        .map(|g| {
            json!({
                "budget": g.budget,
                "capability": g.capability,
                "expires_at_ns": g.expires_unix,
                "issuer": g.issuer,
                "resource_scope": g.scope,
            })
        })
        .collect();
    let nodes_json: Vec<Value> = graph
        .nodes
        .iter()
        .zip(spec.nodes.iter())
        .map(|(n, s)| node_canonical(n, s))
        .collect();

    let mut obj = serde_json::Map::new();
    obj.insert("acceptance_criteria".into(), json!(sorted_copy(&meta.acceptance_criteria)));
    if let Some(b) = budget_canonical(&meta.budget) {
        obj.insert("budget".into(), b);
    }
    obj.insert("constraints".into(), json!(sorted_copy(&meta.constraints)));
    obj.insert("grants".into(), json!(grants_json));
    obj.insert("id".into(), json!(graph.task_id));
    obj.insert("requested_outcome".into(), json!(meta.requested_outcome));
    obj.insert("revision".into(), json!(revision));
    obj.insert("source_revision".into(), json!(graph.source_revision));
    obj.insert("workspace".into(), json!(graph.workspace));
    obj.insert("nodes".into(), json!(nodes_json));
    Value::Object(obj)
}

/// Per-node definition digest (upstream `definition_digest`): stable across
/// processes for identical (node, spec); resume immutability compares these.
pub fn node_digest(node: &ExecutionNode, spec: &NodeSpec) -> String {
    crate::artifact::sha256_hex(node_canonical(node, spec).to_string().as_bytes())
}

/// Whole-graph digest (upstream `graph_.digest`): anchors the accepted
/// revision in `GraphRevisionAccepted` and keys the task verification id.
pub fn graph_digest(
    graph: &ExecutionGraph,
    spec: &ProposalSpec,
    meta: &TaskMeta,
    revision: &str,
) -> String {
    crate::artifact::sha256_hex(graph_canonical(graph, spec, meta, revision).to_string().as_bytes())
}

/// The canonical key set `parse_proposal` accepts, kept in sync with the tool
/// schema by [`schema_matches_accepted_keys`] (upstream `ProposalKeys`).
/// `task.grants` is absent on purpose: the parser rejects it — trusted grants
/// are attached runtime-side, never by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedKeys {
    pub top_level: &'static [&'static str],
    pub task: &'static [&'static str],
    pub node: &'static [&'static str],
}

pub fn proposal_accepted_keys() -> AcceptedKeys {
    AcceptedKeys {
        top_level: &["task", "nodes", "revision", "resume_task_id"],
        task: &[
            "id",
            "workspace",
            "requested_outcome",
            "source_revision",
            "constraints",
            "acceptance_criteria",
            "inputs",
            "budget",
        ],
        node: &[
            "id",
            "depends_on",
            "tool",
            "arguments",
            "inputs",
            "acceptance_checks",
            "budget",
            "verification",
            "replaces",
        ],
    }
}

// ---- parser helpers (mirror upstream as_str_field / as_u64_field / as_str_array) ----

fn obj_get<'a>(o: &'a Value, key: &str) -> Option<&'a Value> {
    o.get(key).filter(|_| o.is_object())
}

fn as_str_field(v: Option<&Value>, what: &str, errors: &mut Vec<String>) -> Option<String> {
    match v {
        None => {
            errors.push(format!("{what}: missing"));
            None
        }
        Some(val) if !val.is_string() => {
            errors.push(format!("{what}: not a string"));
            None
        }
        Some(val) => {
            let s = val.as_str().unwrap_or_default();
            if s.len() > PARSE_MAX_TEXT {
                errors.push(format!("{what}: absurd length"));
                None
            } else {
                Some(s.to_owned())
            }
        }
    }
}

fn as_u64_field(v: Option<&Value>, what: &str, errors: &mut Vec<String>) -> Option<u64> {
    match v {
        None => {
            errors.push(format!("{what}: missing"));
            None
        }
        Some(val) => {
            let n = val.as_u64();
            // Upstream accepts any non-negative number up to 2^53-1.
            match n {
                Some(n) if n <= 9_007_199_254_740_991 => Some(n),
                _ => {
                    errors.push(format!("{what}: out of range"));
                    None
                }
            }
        }
    }
}

fn as_str_array(v: Option<&Value>, what: &str, errors: &mut Vec<String>) -> Vec<String> {
    let Some(val) = v else { return Vec::new() };
    if !val.is_array() {
        errors.push(format!("{what}: not an array"));
        return Vec::new();
    }
    let arr = val.as_array().unwrap_or(&Vec::new()).clone();
    if arr.len() > PARSE_MAX_ARRAY {
        errors.push(format!("{what}: too many elements"));
        return Vec::new();
    }
    let mut out = Vec::with_capacity(arr.len());
    for e in &arr {
        match e.as_str() {
            Some(s) if s.len() <= PARSE_MAX_TEXT => out.push(s.to_owned()),
            _ => {
                errors.push(format!("{what}: element is not a bounded string"));
                return Vec::new();
            }
        }
    }
    out
}

fn parse_budget(v: Option<&Value>, prefix: &str, errors: &mut Vec<String>) -> Option<ProposalBudget> {
    let Some(val) = v else { return Some(ProposalBudget::default()) };
    if !val.is_object() {
        errors.push(format!("{prefix}: not an object"));
        return None;
    }
    let mut b = ProposalBudget::default();
    if let Some(x) = obj_get(val, "wall_ms") {
        b.wall_ms = as_u64_field(Some(x), &format!("{prefix}.wall_ms"), errors);
    }
    if let Some(x) = obj_get(val, "max_output_bytes") {
        b.max_output_bytes = as_u64_field(Some(x), &format!("{prefix}.max_output_bytes"), errors);
    }
    if let Some(x) = obj_get(val, "max_parallel") {
        let n = as_u64_field(Some(x), &format!("{prefix}.max_parallel"), errors)?;
        if n > u32::MAX as u64 {
            errors.push(format!("{prefix}.max_parallel: out of range"));
            return None;
        }
        b.max_parallel = Some(n as u32);
    }
    if let Some(x) = obj_get(val, "max_retries") {
        let n = as_u64_field(Some(x), &format!("{prefix}.max_retries"), errors)?;
        if n > u32::MAX as u64 {
            errors.push(format!("{prefix}.max_retries: out of range"));
            return None;
        }
        b.max_retries = Some(n as u32);
    }
    if !errors.is_empty() {
        return None;
    }
    Some(b)
}

/// Parse a model-submitted proposal. Mirrors upstream `parse_proposal`: on any
/// error the draft is rejected and NOTHING executes (the caller never falls
/// back to legacy execution). Error messages match upstream so compatibility
/// surfaces are identical.
pub fn parse_proposal(proposal: &Value) -> Result<ProposalDraft, Vec<String>> {
    let mut errors: Vec<String> = Vec::new();
    if !proposal.is_object() {
        errors.push("proposal: root is not an object".to_owned());
        return Err(errors);
    }
    let task_v = obj_get(proposal, "task");
    let Some(task_v) = task_v.filter(|v| v.is_object()) else {
        errors.push("task: missing or not an object".to_owned());
        return Err(errors);
    };

    let mut task = ProposalTask::default();
    if let Some(v) = obj_get(task_v, "id") {
        match as_str_field(Some(v), "task.id", &mut errors) {
            Some(s) => task.id = s,
            None => return Err(errors),
        }
    }
    for (field, slot) in [
        ("workspace", &mut task.workspace),
        ("requested_outcome", &mut task.requested_outcome),
        ("source_revision", &mut task.source_revision),
    ] {
        if let Some(v) = obj_get(task_v, field) {
            match as_str_field(Some(v), &format!("task.{field}"), &mut errors) {
                Some(s) => *slot = s,
                None => return Err(errors),
            }
        }
    }
    if let Some(v) = obj_get(task_v, "constraints") {
        task.constraints = as_str_array(Some(v), "task.constraints", &mut errors);
        if !errors.is_empty() {
            return Err(errors);
        }
    }
    if let Some(v) = obj_get(task_v, "acceptance_criteria") {
        task.acceptance_criteria = as_str_array(Some(v), "task.acceptance_criteria", &mut errors);
        if !errors.is_empty() {
            return Err(errors);
        }
    }
    if let Some(v) = obj_get(task_v, "inputs") {
        task.inputs = as_str_array(Some(v), "task.inputs", &mut errors);
        if !errors.is_empty() {
            return Err(errors);
        }
    }
    if let Some(v) = obj_get(task_v, "budget") {
        match parse_budget(Some(v), "task.budget", &mut errors) {
            Some(b) => task.budget = b,
            None => return Err(errors),
        }
    }

    // W12/W17: a model proposal can NEVER author capability grants. A proposal
    // carrying `task.grants` is a validation error — trusted grants are
    // attached by the policy authority after parsing, never by the model.
    if obj_get(task_v, "grants").is_some() {
        errors.push(
            "task.grants: proposals may not carry grants; trusted grants are attached runtime-side"
                .to_owned(),
        );
        return Err(errors);
    }

    let nodes_v = obj_get(proposal, "nodes");
    let Some(nodes_v) = nodes_v.filter(|v| v.is_array()) else {
        errors.push("nodes: missing or not an array".to_owned());
        return Err(errors);
    };
    let arr = nodes_v.as_array().unwrap_or(&Vec::new()).clone();
    if arr.len() > PARSE_MAX_ARRAY {
        errors.push("nodes: too many elements".to_owned());
        return Err(errors);
    }

    let mut nodes = Vec::with_capacity(arr.len());
    for nv in &arr {
        if !nv.is_object() {
            errors.push("nodes[]: not an object".to_owned());
            return Err(errors);
        }
        let mut node = ProposalNode {
            arguments: None,
            ..Default::default()
        };
        match as_str_field(obj_get(nv, "id"), "nodes[].id", &mut errors) {
            Some(s) => node.id = s,
            None => return Err(errors),
        }
        if let Some(v) = obj_get(nv, "depends_on") {
            node.depends_on = as_str_array(Some(v), "nodes[].depends_on", &mut errors);
            if !errors.is_empty() {
                return Err(errors);
            }
        }
        match as_str_field(obj_get(nv, "tool"), "nodes[].tool", &mut errors) {
            Some(s) => node.tool = s,
            None => return Err(errors),
        }
        if let Some(v) = obj_get(nv, "arguments") {
            node.arguments = Some(v.clone());
        }
        if let Some(v) = obj_get(nv, "inputs") {
            node.inputs = as_str_array(Some(v), "nodes[].inputs", &mut errors);
            if !errors.is_empty() {
                return Err(errors);
            }
        }
        if let Some(v) = obj_get(nv, "acceptance_checks") {
            node.acceptance_checks = as_str_array(Some(v), "nodes[].acceptance_checks", &mut errors);
            if !errors.is_empty() {
                return Err(errors);
            }
        }
        if let Some(v) = obj_get(nv, "budget") {
            match parse_budget(Some(v), "nodes[].budget", &mut errors) {
                Some(b) => node.budget = b,
                None => return Err(errors),
            }
        }
        if let Some(v) = obj_get(nv, "verification") {
            if !v.is_boolean() {
                errors.push("nodes[].verification: not a boolean".to_owned());
                return Err(errors);
            }
            node.verification = v.as_bool().unwrap_or(false);
        }
        if let Some(v) = obj_get(nv, "replaces") {
            match as_str_field(Some(v), "nodes[].replaces", &mut errors) {
                Some(s) => node.replaces = s,
                None => return Err(errors),
            }
        }
        nodes.push(node);
    }

    let mut revision = String::new();
    if let Some(v) = obj_get(proposal, "revision") {
        match as_str_field(Some(v), "revision", &mut errors) {
            Some(s) => revision = s,
            None => return Err(errors),
        }
    }
    let mut resume_task_id = String::new();
    if let Some(v) = obj_get(proposal, "resume_task_id") {
        match as_str_field(Some(v), "resume_task_id", &mut errors) {
            Some(s) => {
                if s.len() > MAX_ID_LEN {
                    errors.push(format!("resume_task_id exceeds {MAX_ID_LEN} bytes"));
                    return Err(errors);
                }
                resume_task_id = s;
            }
            None => return Err(errors),
        }
    }

    Ok(ProposalDraft { task, nodes, revision, resume_task_id })
}

// ---- the internal proposal tool (upstream proposal_tool_entry) ----

fn str_param(desc: &str) -> Value {
    json!({"type": "string", "description": desc})
}

fn str_array_param(desc: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "string"},
        "description": desc,
    })
}

fn budget_obj() -> Value {
    json!({
        "type": "object",
        "properties": {
            "wall_ms": {"type": "integer", "description": "budget: wall_ms"},
            "max_output_bytes": {"type": "integer", "description": "budget: max_output_bytes"},
            "max_parallel": {"type": "integer", "description": "budget: max_parallel"},
            "max_retries": {"type": "integer", "description": "budget: max_retries"},
        }
    })
}

/// Build the registry entry for the proposal tool. The key set below is
/// exactly [`proposal_accepted_keys`]; [`schema_matches_accepted_keys`] and its
/// test assert the two agree so the tool schema and `parse_proposal` cannot
/// drift (upstream coordinator.cpp invariant).
pub fn proposal_tool_entry() -> ToolEntry {
    // task object (grants deliberately absent: rejected, I2)
    let task = json!({
        "type": "object",
        "properties": {
            "id": str_param("task id; overwritten runtime-side (I2), any value ignored"),
            "workspace": str_param("workspace; overwritten runtime-side (I2)"),
            "requested_outcome": str_param("what success looks like"),
            "source_revision": str_param("source revision; overwritten runtime-side (I2)"),
            "constraints": str_array_param("constraints on the run"),
            "acceptance_criteria": str_array_param(
                "Use task:all_committed, result:<node_id>:ok, invariant:file_exists:<path>, \
                 or invariant:file_contains:<path>||<text>."
            ),
            "inputs": str_array_param("task inputs"),
            "budget": budget_obj(),
        },
        "required": ["acceptance_criteria"],
    });

    let node = json!({
        "type": "object",
        "properties": {
            "id": str_param("node id"),
            "depends_on": str_array_param("node ids this depends on"),
            "tool": str_param("registered tool name"),
            "arguments": {"description": "tool arguments (JSON object)"},
            "inputs": str_array_param("node inputs"),
            "acceptance_checks": str_array_param(
                "Required on terminal nodes. Use result:ok or a shell-free file invariant."
            ),
            "budget": budget_obj(),
            "verification": {
                "type": "boolean",
                "description": "Marks an authorized operation collecting task evidence.",
            },
            "replaces": str_param("Failed node id replaced by this node on resume."),
        },
        "required": ["id", "tool"],
    });

    let nodes = json!({
        "type": "array",
        "items": node,
        "description": "the execution graph nodes",
    });

    ToolEntry {
        name: PROPOSAL_TOOL_NAME.to_owned(),
        toolset: "execution".to_owned(),
        description: "Submit an execution graph to the execution fabric (internal).".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "task": task,
                "nodes": nodes,
                "revision": str_param("graph revision (optional)"),
                "resume_task_id": str_param(
                    "id of a prior task run to resume (optional); committed nodes are \
                     reconstructed from the journal and not re-run"
                ),
            },
            "required": ["task", "nodes"],
        }),
        // Defensive stub: the agent intercepts the call by name before registry
        // dispatch, so this handler never runs in production. It fails closed.
        handler: Some(std::sync::Arc::new(|_args: &Value| {
            Err(
                "internal: the proposal tool is intercepted before registry dispatch".to_owned(),
            )
        })),
    }
}

/// Assert the tool schema's property sets equal [`proposal_accepted_keys`].
/// Returns the mismatching key lists (empty = parity holds). Used by the
/// parity test and available to callers that build alternative schemas.
pub fn schema_key_mismatches(entry: &ToolEntry) -> Vec<(&'static str, Vec<String>)> {
    let keys = proposal_accepted_keys();
    let mut out = Vec::new();
    let props = entry
        .parameters
        .get("properties")
        .and_then(|v| v.as_object());
    let Some(props) = props else {
        out.push(("top_level", vec!["<no properties>".to_owned()]));
        return out;
    };
    let mut seen: Vec<String> = props.keys().cloned().collect();
    seen.sort();
    let mut want: Vec<&str> = keys.top_level.to_vec();
    want.sort_unstable();
    if seen != want {
        out.push(("top_level", diff(&seen, &want)));
    }
    let task_props = props
        .get("task")
        .and_then(|t| t.get("properties"))
        .and_then(|v| v.as_object());
    match task_props {
        None => out.push(("task", vec!["<no properties>".to_owned()])),
        Some(tp) => {
            let mut seen: Vec<String> = tp.keys().cloned().collect();
            seen.sort();
            let mut want: Vec<String> = keys.task.iter().map(|s| s.to_string()).collect();
            want.sort();
            if seen != want {
                out.push(("task", diff(&seen, &want)));
            }
        }
    }
    let node_props = props
        .get("nodes")
        .and_then(|n| n.get("items"))
        .and_then(|i| i.get("properties"))
        .and_then(Value::as_object);
    match node_props {
        None => out.push(("node", vec!["<no properties>".to_owned()])),
        Some(np) => {
            let mut seen: Vec<String> = np.keys().cloned().collect();
            seen.sort();
            let mut want: Vec<String> = keys.node.iter().map(|s| s.to_string()).collect();
            want.sort();
            if seen != want {
                out.push(("node", diff(&seen, &want)));
            }
        }
    }
    out
}

fn diff(seen: &[String], want: &[impl AsRef<str>]) -> Vec<String> {
    let mut out = Vec::new();
    for s in seen {
        if !want.iter().any(|w| w.as_ref() == s) {
            out.push(format!("unexpected '{s}'"));
        }
    }
    for w in want {
        if !seen.iter().any(|s| s == w.as_ref()) {
            out.push(format!("missing '{}'", w.as_ref()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_proposal() -> Value {
        json!({
            "task": {
                "id": "t-1",
                "workspace": "/ws",
                "requested_outcome": "produce out.txt",
                "acceptance_criteria": ["task:all_committed"],
            },
            "nodes": [
                {"id": "n1", "tool": "write_file", "arguments": {"path": "out.txt"}},
            ],
        })
    }

    #[test]
    fn parses_a_valid_proposal() {
        let d = parse_proposal(&valid_proposal()).expect("valid");
        assert_eq!(d.task.id, "t-1");
        assert_eq!(d.task.acceptance_criteria, vec!["task:all_committed".to_owned()]);
        assert_eq!(d.nodes.len(), 1);
        assert_eq!(d.nodes[0].id, "n1");
        assert_eq!(d.nodes[0].tool, "write_file");
        assert!(d.nodes[0].arguments.is_some());
        assert_eq!(d.revision, "");
        assert_eq!(d.resume_task_id, "");
    }

    #[test]
    fn rejects_grants_in_task() {
        let mut p = valid_proposal();
        p["task"]["grants"] = json!([{"capability": "*"}]);
        let errs = parse_proposal(&p).expect_err("grants must be rejected");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("proposals may not carry grants"));
    }

    #[test]
    fn rejects_schema_mismatches() {
        // missing task
        let mut p = valid_proposal();
        p.as_object_mut().unwrap().remove("task");
        assert!(parse_proposal(&p).is_err());
        // nodes not an array
        let mut p = valid_proposal();
        p["nodes"] = json!({"id": "n1"});
        assert!(parse_proposal(&p).is_err());
        // node without tool
        let mut p = valid_proposal();
        p["nodes"][0].as_object_mut().unwrap().remove("tool");
        let errs = parse_proposal(&p).expect_err("node needs a tool");
        assert!(errs.iter().any(|e| e.contains("nodes[].tool")));
    }

    #[test]
    fn rejects_oversized_and_wrong_typed_fields() {
        let mut p = valid_proposal();
        p["task"]["constraints"] = json!("not an array");
        assert!(parse_proposal(&p).is_err());

        let mut p = valid_proposal();
        p["revision"] = json!(42);
        let errs = parse_proposal(&p).expect_err("revision must be a string");
        assert!(errs.iter().any(|e| e.contains("revision: not a string")));

        let long = "x".repeat(PARSE_MAX_TEXT + 1);
        let mut p = valid_proposal();
        p["task"]["requested_outcome"] = json!(long);
        assert!(parse_proposal(&p).is_err());
    }

    #[test]
    fn parses_budgets_and_resume_fields() {
        let mut p = valid_proposal();
        p["task"]["budget"] = json!({"wall_ms": 60000, "max_parallel": 2});
        p["resume_task_id"] = json!("abc123");
        p["revision"] = json!("rev-2");
        let d = parse_proposal(&p).expect("valid");
        assert_eq!(d.task.budget.wall_ms, Some(60_000));
        assert_eq!(d.task.budget.max_parallel, Some(2));
        assert_eq!(d.resume_task_id, "abc123");
        assert_eq!(d.revision, "rev-2");

        // max_parallel beyond u32 range is out of range
        let mut p = valid_proposal();
        p["task"]["budget"] = json!({"max_parallel": 5_000_000_000u64});
        assert!(parse_proposal(&p).is_err());
    }

    #[test]
    fn tool_schema_matches_accepted_keys() {
        let entry = proposal_tool_entry();
        assert_eq!(entry.name, PROPOSAL_TOOL_NAME);
        let mismatches = schema_key_mismatches(&entry);
        assert!(mismatches.is_empty(), "schema/key drift: {mismatches:?}");
    }

    #[test]
    fn stub_handler_fails_closed() {
        let entry = proposal_tool_entry();
        let handler = entry.handler.expect("stub handler present");
        let r = handler(&json!({}));
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("intercepted before registry dispatch"));
    }

    #[test]
    fn budgets_validate_bounds_and_change_digests() {
        let mut p = valid_proposal();
        p["task"]["budget"] = json!({"wall_ms": 0, "max_parallel": 999});
        p["nodes"][0]["budget"] = json!({"max_output_bytes": 0, "max_retries": 11});
        let draft = parse_proposal(&p).expect("parsed");
        let errs = validate_proposal_budgets_and_caps(&draft);
        assert!(errs.iter().any(|e| e.contains("task.budget.wall_ms")));
        assert!(errs.iter().any(|e| e.contains("task.budget.max_parallel")));
        assert!(errs.iter().any(|e| e.contains("max_output_bytes")));
        assert!(errs.iter().any(|e| e.contains("max_retries")));

        let mut too_many = valid_proposal();
        let nodes: Vec<Value> = (0..65)
            .map(|i| json!({"id": format!("n{i}"), "tool": "read_file"}))
            .collect();
        too_many["nodes"] = Value::Array(nodes);
        let draft_many = parse_proposal(&too_many).expect("parsed");
        assert!(
            validate_proposal_budgets_and_caps(&draft_many)
                .iter()
                .any(|e| e.contains("exceeds max 64 nodes"))
        );

        let contract = ariadne_tools::contract::builtin_contract("read_file");
        let base_node = ExecutionNode {
            id: "n1".into(),
            call_index: 0,
            tool: "read_file".into(),
            toolset: "fs".into(),
            raw_args: "{}".into(),
            args: json!({}),
            contract,
            scope: ariadne_tools::contract::resolve_scope(&contract, "read_file", "fs", &json!({})),
        };
        let mut s_plain = NodeSpec::default();
        let d_plain = node_digest(&base_node, &s_plain);
        s_plain.budget.max_output_bytes = Some(1024);
        assert_ne!(d_plain, node_digest(&base_node, &s_plain));

        let g = ExecutionGraph {
            task_id: "t1".into(),
            workspace: "/w".into(),
            source_revision: "rev".into(),
            nodes: vec![base_node],
            grants: Vec::new(),
        };
        let spec_plain = ProposalSpec {
            nodes: vec![NodeSpec::default()],
        };
        let mut meta = TaskMeta::default();
        let gd_plain = graph_digest(&g, &spec_plain, &meta, "r1");
        meta.budget.wall_ms = Some(30_000);
        assert_ne!(gd_plain, graph_digest(&g, &spec_plain, &meta, "r1"));
    }
}