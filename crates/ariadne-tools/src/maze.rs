//! Lightweight HTTP/MCP client for the external MazeMaker memory pod.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};

use crate::ToolEntry;

const MCP_SESSION_HEADER: &str = "Mcp-Session-Id";
const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Reject HTTP header values containing CTL bytes (`<= 0x1F` or `0x7F`).
pub fn sanitize_session_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Parse an MCP response body delivered as either plain JSON or SSE (`data: {...}`).
pub fn parse_mcp_response(body: &str) -> Result<Value, String> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).map_err(|e| format!("mazemaker: invalid JSON: {e}"));
    }
    let mut last_json: Option<Value> = None;
    for line in trimmed.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(data) = line.strip_prefix("data:") {
            let payload = data.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(payload) {
                last_json = Some(v);
            }
        }
    }
    last_json.ok_or_else(|| {
        let preview: String = trimmed.chars().take(200).collect();
        format!("mazemaker: unparseable MCP response: {preview}")
    })
}

fn extract_mcp_text(rpc: &Value) -> Result<String, String> {
    if let Some(err) = rpc.get("error")
        && !err.is_null()
    {
        return Err(format!("mazemaker error: {err}"));
    }
    let Some(result) = rpc.get("result") else {
        return Ok(rpc.to_string());
    };
    let text = if let Some(items) = result.get("content").and_then(Value::as_array) {
        let texts: Vec<&str> = items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !texts.is_empty() {
            texts.join("\n")
        } else {
            result.to_string()
        }
    } else {
        result.to_string()
    };
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(text);
    }
    Ok(text)
}

pub struct MazeClient {
    base_url: String,
    probe_http: reqwest::blocking::Client,
    rpc_http: reqwest::blocking::Client,
    session_id: Mutex<Option<String>>,
    next_id: Mutex<u64>,
}

impl MazeClient {
    pub fn new(base_url: &str) -> Result<Self, String> {
        let base = base_url.trim().trim_end_matches('/').to_owned();
        let base = base.strip_suffix("/mcp").unwrap_or(&base).trim_end_matches('/').to_owned();
        if base.is_empty() {
            return Err("mazemaker_url is empty".to_owned());
        }
        let probe_http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_millis(1500))
            .timeout(Duration::from_millis(2000))
            .user_agent(concat!("ariadne-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("mazemaker HTTP client: {e}"))?;
        let rpc_http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("ariadne-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("mazemaker HTTP client: {e}"))?;
        Ok(Self {
            base_url: base,
            probe_http,
            rpc_http,
            session_id: Mutex::new(None),
            next_id: Mutex::new(1),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Fast GET `<base>/health` check; never blocks startup for long.
    pub fn probe(&self) -> bool {
        let url = format!("{}/health", self.base_url);
        let Ok(resp) = self.probe_http.get(&url).send() else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        let Ok(text) = resp.text() else {
            return false;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            return false;
        };
        v.get("status").and_then(Value::as_str) == Some("ok")
            || v.get("mazemaker_reachable").and_then(Value::as_bool) == Some(true)
    }

    fn alloc_id(&self) -> u64 {
        let mut g = self.next_id.lock().unwrap_or_else(|p| p.into_inner());
        let id = *g;
        *g = g.wrapping_add(1);
        id
    }

    fn ensure_session(&self) -> Result<Option<String>, String> {
        {
            let g = self.session_id.lock().unwrap_or_else(|p| p.into_inner());
            if g.is_some() {
                return Ok(g.clone());
            }
        }
        let url = format!("{}/mcp", self.base_url);
        let body = json!({
            "jsonrpc": "2.0",
            "id": self.alloc_id(),
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "ariadne-rs",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }
        });
        let payload = serde_json::to_vec(&body)
            .map_err(|e| format!("mazemaker serialize failed: {e}"))?;
        let resp = self
            .rpc_http
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(payload)
            .send()
            .map_err(|e| format!("mazemaker initialize failed: {e}"))?;
        let status = resp.status();
        let sid = resp
            .headers()
            .get(MCP_SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(sanitize_session_id);
        let text = resp.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("mazemaker initialize HTTP {status}: {text}"));
        }
        let _ = parse_mcp_response(&text)?;
        if let Some(ref s) = sid {
            let mut g = self.session_id.lock().unwrap_or_else(|p| p.into_inner());
            *g = Some(s.clone());
        }
        Ok(sid)
    }

    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<String, String> {
        let sid = self.ensure_session()?;
        let url = format!("{}/mcp", self.base_url);
        let body = json!({
            "jsonrpc": "2.0",
            "id": self.alloc_id(),
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments,
            }
        });
        let payload = serde_json::to_vec(&body)
            .map_err(|e| format!("mazemaker serialize failed: {e}"))?;
        let mut req = self
            .rpc_http
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(payload);
        if let Some(ref s) = sid {
            req = req.header(MCP_SESSION_HEADER, s);
        }
        let resp = req
            .send()
            .map_err(|e| format!("mazemaker call '{name}' failed: {e}"))?;
        let status = resp.status();
        if let Some(new_sid) = resp
            .headers()
            .get(MCP_SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(sanitize_session_id)
        {
            let mut g = self.session_id.lock().unwrap_or_else(|p| p.into_inner());
            *g = Some(new_sid);
        }
        let text = resp.text().unwrap_or_default();
        if !status.is_success() {
            // Clear stale session so the next call re-initializes cleanly.
            let mut g = self.session_id.lock().unwrap_or_else(|p| p.into_inner());
            *g = None;
            return Err(format!("mazemaker HTTP {status}: {text}"));
        }
        let rpc = parse_mcp_response(&text)?;
        extract_mcp_text(&rpc)
    }

    /// Query `mazemaker_health` and extract `(memories/nodes, connections/edges)`.
    pub fn corpus_counts(&self) -> Option<(u64, u64)> {
        let text = self.call_tool("mazemaker_health", json!({})).ok()?;
        parse_health_counts(&text)
    }
}

/// Extract `(nodes, edges)` from a `mazemaker_health` JSON payload.
pub fn parse_health_counts(text: &str) -> Option<(u64, u64)> {
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let corpus = v.get("corpus").unwrap_or(&v);
    let memories = corpus.get("memories").and_then(Value::as_u64)?;
    let connections = corpus.get("connections").and_then(Value::as_u64)?;
    Some((memories, connections))
}

pub fn build_recall_params(args: &Value) -> Result<Value, String> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing string 'query'".to_owned())?;
    let mut params = json!({ "query": query });
    if let Some(lim) = args.get("limit").and_then(Value::as_i64) {
        params["limit"] = json!(lim.clamp(1, 50));
    }
    if let Some(max_chars) = args.get("max_chars").and_then(Value::as_i64) {
        params["max_chars"] = json!(max_chars.clamp(0, 20_000));
    }
    if let Some(scope) = args.get("scope").and_then(Value::as_str)
        && !scope.is_empty()
    {
        params["scope"] = json!(scope);
    }
    if let Some(rerank) = args.get("rerank").and_then(Value::as_bool) {
        params["rerank"] = json!(rerank);
    }
    Ok(params)
}

pub fn build_remember_params(args: &Value) -> Result<Value, String> {
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing string 'content'".to_owned())?;
    let mut params = json!({ "content": content });
    if let Some(label) = args
        .get("label")
        .or_else(|| args.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params["label"] = json!(label);
    }
    Ok(params)
}

pub fn build_get_params(args: &Value) -> Result<Value, String> {
    let mut params = serde_json::Map::new();
    if let Some(id) = args.get("memory_id").and_then(Value::as_i64)
        && id >= 1
    {
        params.insert("memory_id".to_owned(), json!(id));
    }
    if let Some(arr) = args.get("memory_ids").and_then(Value::as_array) {
        let ids: Vec<i64> = arr
            .iter()
            .filter_map(Value::as_i64)
            .filter(|&id| id >= 1)
            .take(25)
            .collect();
        if !ids.is_empty() {
            params.insert("memory_ids".to_owned(), json!(ids));
        }
    }
    if !params.contains_key("memory_id") && !params.contains_key("memory_ids") {
        return Err("provide 'memory_id' or non-empty 'memory_ids'".to_owned());
    }
    if let Some(n) = args.get("neighbours").and_then(Value::as_i64) {
        params.insert("neighbours".to_owned(), json!(n.clamp(0, 5)));
    }
    Ok(Value::Object(params))
}

pub fn build_think_params(args: &Value) -> Result<Value, String> {
    let memory_id = args
        .get("memory_id")
        .and_then(Value::as_i64)
        .filter(|&id| id >= 1)
        .ok_or_else(|| "missing positive integer 'memory_id'".to_owned())?;
    let mut params = json!({ "memory_id": memory_id });
    if let Some(depth) = args.get("depth").and_then(Value::as_i64) {
        params["depth"] = json!(depth.clamp(1, 5));
    }
    Ok(params)
}

pub fn build_browse_params(args: &Value) -> Value {
    let mut params = serde_json::Map::new();
    if let Some(lim) = args.get("limit").and_then(Value::as_i64) {
        params.insert("limit".to_owned(), json!(lim.clamp(1, 200)));
    }
    if let Some(prefix) = args
        .get("label_prefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params.insert("label_prefix".to_owned(), json!(prefix));
    }
    if let Some(inc) = args.get("include_synthesis").and_then(Value::as_bool) {
        params.insert("include_synthesis".to_owned(), json!(inc));
    }
    Value::Object(params)
}

pub fn maze_tool_entries(client: Arc<MazeClient>) -> Vec<ToolEntry> {
    let recall_client = Arc::clone(&client);
    let remember_client = Arc::clone(&client);
    let get_client = Arc::clone(&client);
    let think_client = Arc::clone(&client);
    let browse_client = client;
    vec![
        ToolEntry {
            name: "mazemaker_recall".to_owned(),
            toolset: "maze".to_owned(),
            description: "Recall relevant facts and decisions from the MazeMaker semantic memory graph".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Semantic search query"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum memories to return"},
                    "max_chars": {"type": "integer", "minimum": 0, "maximum": 20000, "description": "Per-result content character budget (0 = untruncated)"},
                    "scope": {"type": "string", "description": "Optional label namespace scope (e.g. 'curated', 'auto', 'decision:*')"},
                    "rerank": {"type": "boolean", "description": "Force cross-encoder rerank on or off"}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let params = build_recall_params(args)?;
                recall_client.call_tool("mazemaker_recall", params)
            })),
        },
        ToolEntry {
            name: "mazemaker_get".to_owned(),
            toolset: "maze".to_owned(),
            description: "Fetch full memory bodies by memory_id or batch memory_ids (second stage after mazemaker_recall)".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "memory_id": {"type": "integer", "minimum": 1, "description": "Single memory id"},
                    "memory_ids": {"type": "array", "items": {"type": "integer", "minimum": 1}, "maxItems": 25, "description": "Batch of memory ids (up to 25)"},
                    "neighbours": {"type": "integer", "minimum": 0, "maximum": 5, "description": "Nearest existing ids on each side if not found"}
                },
                "additionalProperties": false
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let params = build_get_params(args)?;
                get_client.call_tool("mazemaker_get", params)
            })),
        },
        ToolEntry {
            name: "mazemaker_think".to_owned(),
            toolset: "maze".to_owned(),
            description: "Spreading-activation graph traversal from a memory_id to find related concepts".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "memory_id": {"type": "integer", "minimum": 1, "description": "Starting memory ID"},
                    "depth": {"type": "integer", "minimum": 1, "maximum": 5, "description": "Traversal depth 1-5"}
                },
                "required": ["memory_id"],
                "additionalProperties": false
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let params = build_think_params(args)?;
                think_client.call_tool("mazemaker_think", params)
            })),
        },
        ToolEntry {
            name: "mazemaker_browse".to_owned(),
            toolset: "maze".to_owned(),
            description: "Browse recent MazeMaker memories, optionally filtered by label_prefix".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Max memories to return"},
                    "label_prefix": {"type": "string", "description": "Optional label prefix (e.g. 'fact:', 'status:')"},
                    "include_synthesis": {"type": "boolean", "description": "Include derived:cluster synthesis rows"}
                },
                "additionalProperties": false
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let params = build_browse_params(args);
                browse_client.call_tool("mazemaker_browse", params)
            })),
        },
        ToolEntry {
            name: "mazemaker_remember".to_owned(),
            toolset: "maze".to_owned(),
            description: "Store a discrete fact, decision, bug fix, or status snapshot in MazeMaker".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "content": {"type": "string", "description": "Memory content describing what is true, why it matters, and how it was resolved"},
                    "label": {"type": "string", "description": "Optional curated label (e.g. 'fact:ports', 'status:topic', 'decision:arch')"}
                },
                "required": ["content"],
                "additionalProperties": false
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let params = build_remember_params(args)?;
                remember_client.call_tool("mazemaker_remember", params)
            })),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_session_id_against_ctl_bytes() {
        assert_eq!(sanitize_session_id(" abc-123 \r\n"), Some("abc-123".to_owned()));
        assert_eq!(sanitize_session_id("bad\r\ninjected"), None);
        assert_eq!(sanitize_session_id("bad\x00id"), None);
        assert_eq!(sanitize_session_id("   "), None);
    }

    #[test]
    fn parses_plain_json_and_sse_mcp_responses() {
        let plain = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"hello"}]}}"#;
        let v = parse_mcp_response(plain).unwrap();
        assert_eq!(extract_mcp_text(&v).unwrap(), "hello");

        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"from sse\"}]}}\n\n";
        let v2 = parse_mcp_response(sse).unwrap();
        assert_eq!(extract_mcp_text(&v2).unwrap(), "from sse");
    }

    #[test]
    fn surfaces_rpc_errors_and_rejects_garbage() {
        let err_rpc = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"bad params"}}"#;
        let v = parse_mcp_response(err_rpc).unwrap();
        assert!(extract_mcp_text(&v).unwrap_err().contains("bad params"));
        assert!(parse_mcp_response("not json at all").is_err());
    }

    #[test]
    fn builds_remember_params_matching_live_mcp_schema() {
        let with_label = build_remember_params(&json!({
            "label": "status:ok",
            "content": "body"
        }))
        .unwrap();
        assert_eq!(with_label, json!({ "label": "status:ok", "content": "body" }));

        let legacy = build_remember_params(&json!({
            "title": "legacy",
            "tags": ["a"],
            "content": "body"
        }))
        .unwrap();
        assert_eq!(legacy, json!({ "label": "legacy", "content": "body" }));
        assert!(legacy.get("title").is_none());
        assert!(legacy.get("tags").is_none());

        let only_body = build_remember_params(&json!({ "content": "only body" })).unwrap();
        assert_eq!(only_body, json!({ "content": "only body" }));
        assert!(only_body.get("label").is_none());
    }

    #[test]
    fn treats_mcp_is_error_result_as_err() {
        let rpc = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "result": {
                "isError": true,
                "content": [{ "type": "text", "text": "Invalid arguments" }]
            }
        });
        assert_eq!(extract_mcp_text(&rpc).unwrap_err(), "Invalid arguments");
    }

    #[test]
    fn parses_live_mazemaker_health_counts() {
        let payload = r#"{"ok": true, "corpus": {"memories": 29907, "connections": 480657}}"#;
        assert_eq!(parse_health_counts(payload), Some((29907, 480657)));
        assert_eq!(parse_health_counts(r#"{"ok": true}"#), None);
    }

    #[test]
    fn builds_get_think_and_browse_params_matching_live_mcp_schema() {
        assert!(build_get_params(&json!({})).is_err());
        assert_eq!(
            build_get_params(&json!({ "memory_ids": [69900, 69446, 0], "neighbours": 9 })).unwrap(),
            json!({ "memory_ids": [69900, 69446], "neighbours": 5 })
        );
        assert_eq!(
            build_get_params(&json!({ "memory_id": 42 })).unwrap(),
            json!({ "memory_id": 42 })
        );
        assert!(build_think_params(&json!({})).is_err());
        assert_eq!(
            build_think_params(&json!({ "memory_id": 42, "depth": 9 })).unwrap(),
            json!({ "memory_id": 42, "depth": 5 })
        );
        assert_eq!(
            build_browse_params(&json!({ "limit": 500, "label_prefix": "status:", "include_synthesis": false })),
            json!({ "limit": 200, "label_prefix": "status:", "include_synthesis": false })
        );
    }
}
