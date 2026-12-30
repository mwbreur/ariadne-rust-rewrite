//! Generic Streamable HTTP MCP client (`initialize`, `tools/list`, `tools/call`).
//!
//! Used for any external MCP server declared under `mcp.servers` in `config.yaml`.
//! Validates headers against CTL bytes, expands `${VAR}` from the environment,
//! and sanitizes `Mcp-Session-Id` before storing or re-sending.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ToolEntry;
use crate::fs_tools::write_file_atomic;
use crate::hygiene::sanitize_tool_schema;
use crate::maze::{parse_mcp_response, sanitize_session_id};

const MCP_SESSION_HEADER: &str = "Mcp-Session-Id";
const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Serialize, Deserialize)]
struct CachedMcpPayload {
    url: String,
    specs: Vec<McpToolSpec>,
}

fn cache_file_path(cache_dir: &Path, server_name: &str) -> PathBuf {
    let safe: String = server_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    cache_dir.join(format!("{safe}.json"))
}

pub fn load_cached_mcp_specs(
    cache_dir: &Path,
    server_name: &str,
    url: &str,
) -> Option<Vec<McpToolSpec>> {
    let path = cache_file_path(cache_dir, server_name);
    let raw = std::fs::read_to_string(path).ok()?;
    let payload: CachedMcpPayload = serde_json::from_str(&raw).ok()?;
    if payload.url != url {
        return None;
    }
    Some(payload.specs)
}

pub fn save_cached_mcp_specs(
    cache_dir: &Path,
    server_name: &str,
    url: &str,
    specs: &[McpToolSpec],
) -> Result<(), String> {
    std::fs::create_dir_all(cache_dir)
        .map_err(|e| format!("mcp cache mkdir '{}': {e}", cache_dir.display()))?;
    let path = cache_file_path(cache_dir, server_name);
    let body = serde_json::to_string_pretty(&CachedMcpPayload {
        url: url.to_owned(),
        specs: specs.to_vec(),
    })
    .map_err(|e| format!("mcp cache serialize error: {e}"))?;
    write_file_atomic(&path, &body)
}

/// Expand `${VAR}` occurrences from the process environment (unset vars expand to empty).
pub fn expand_env_vars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = &after[..end];
        if let Ok(val) = std::env::var(key) {
            out.push_str(&val);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Validate an HTTP header name/value pair against header-injection/CTL bytes.
pub fn validate_header(name: &str, val: &str) -> Result<(), String> {
    if name.is_empty()
        || name
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b':')
    {
        return Err(format!("mcp: invalid header name '{name}'"));
    }
    if val.bytes().any(|b| b <= 0x1f || b == 0x7f) {
        return Err(format!("mcp: header '{name}' contains control characters"));
    }
    Ok(())
}

fn extract_rpc_result(rpc: &Value) -> Result<&Value, String> {
    if let Some(err) = rpc.get("error")
        && !err.is_null()
    {
        return Err(format!("mcp error: {err}"));
    }
    Ok(rpc.get("result").unwrap_or(rpc))
}

fn extract_tool_text(result: &Value) -> String {
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        let texts: Vec<&str> = items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !texts.is_empty() {
            return texts.join("\n");
        }
    }
    result.to_string()
}

fn strip_null_args(args: Value) -> Value {
    match args {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(_, v)| !v.is_null())
                .collect(),
        ),
        other => other,
    }
}

pub struct McpClient {
    url: String,
    http: reqwest::blocking::Client,
    default_headers: HeaderMap,
    session_id: Mutex<Option<String>>,
    next_id: Mutex<u64>,
}

impl McpClient {
    pub fn new(
        url: &str,
        raw_headers: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<Self, String> {
        let trimmed = url.trim();
        if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
            return Err(format!("mcp: URL must start with http:// or https:// ('{trimmed}')"));
        }
        let mut default_headers = HeaderMap::new();
        for (name, raw_val) in raw_headers {
            let expanded = expand_env_vars(raw_val);
            if expanded.is_empty() {
                // Drop empty expanded headers (e.g. unset optional token env var).
                continue;
            }
            validate_header(name, &expanded)?;
            let hn = HeaderName::from_bytes(name.as_bytes())
                .map_err(|e| format!("mcp: bad header name '{name}': {e}"))?;
            let hv = HeaderValue::from_str(&expanded)
                .map_err(|e| format!("mcp: bad header value for '{name}': {e}"))?;
            default_headers.insert(hn, hv);
        }

        let http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(timeout.max(Duration::from_secs(1)))
            .user_agent(concat!("ariadne-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("mcp HTTP client error: {e}"))?;

        Ok(Self {
            url: trimmed.to_owned(),
            http,
            default_headers,
            session_id: Mutex::new(None),
            next_id: Mutex::new(1),
        })
    }

    fn alloc_id(&self) -> u64 {
        let mut g = self.next_id.lock().unwrap_or_else(|p| p.into_inner());
        let id = *g;
        *g = g.wrapping_add(1);
        id
    }

    fn send_rpc(&self, method: &str, params: Value, sid: Option<&str>) -> Result<Value, String> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": self.alloc_id(),
            "method": method,
            "params": params,
        });
        let payload =
            serde_json::to_vec(&body).map_err(|e| format!("mcp serialize error: {e}"))?;
        let mut req = self
            .http
            .post(&self.url)
            .headers(self.default_headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(payload);
        if let Some(s) = sid {
            req = req.header(MCP_SESSION_HEADER, s);
        }
        let resp = req
            .send()
            .map_err(|e| format!("mcp '{method}' request failed: {e}"))?;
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
            if method != "initialize" {
                let mut g = self.session_id.lock().unwrap_or_else(|p| p.into_inner());
                *g = None;
            }
            return Err(format!("mcp HTTP {status}: {text}"));
        }
        parse_mcp_response(&text)
    }

    fn ensure_session(&self) -> Result<Option<String>, String> {
        {
            let g = self.session_id.lock().unwrap_or_else(|p| p.into_inner());
            if g.is_some() {
                return Ok(g.clone());
            }
        }
        let params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "ariadne-rs",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let _ = self.send_rpc("initialize", params, None)?;
        Ok(self
            .session_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone())
    }

    pub fn list_tools(&self) -> Result<Vec<McpToolSpec>, String> {
        let sid = self.ensure_session()?;
        let rpc = self.send_rpc("tools/list", json!({}), sid.as_deref())?;
        let result = extract_rpc_result(&rpc)?;
        let Some(arr) = result.get("tools").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        let mut specs = Vec::with_capacity(arr.len());
        for t in arr {
            let Some(name) = t.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let description = t
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let raw_schema = t
                .get("inputSchema")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object" }));
            let input_schema = sanitize_tool_schema(&raw_schema);
            specs.push(McpToolSpec {
                name: name.to_owned(),
                description,
                input_schema,
            });
        }
        Ok(specs)
    }

    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<String, String> {
        let sid = self.ensure_session()?;
        let params = json!({
            "name": name,
            "arguments": strip_null_args(arguments),
        });
        let rpc = self.send_rpc("tools/call", params, sid.as_deref())?;
        let result = extract_rpc_result(&rpc)?;
        let text = extract_tool_text(result);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(text);
        }
        Ok(text)
    }
}

fn wrap_mcp_specs(server_name: &str, client: Arc<McpClient>, specs: Vec<McpToolSpec>) -> Vec<ToolEntry> {
    let prefix = format!("{server_name}_");
    let toolset = format!("mcp:{server_name}");
    specs
        .into_iter()
        .map(|spec| {
            let exposed_name = if spec.name.starts_with(&prefix) {
                spec.name.clone()
            } else {
                format!("{prefix}{}", spec.name)
            };
            let remote_name = spec.name;
            let c = Arc::clone(&client);
            ToolEntry {
                name: exposed_name,
                toolset: toolset.clone(),
                description: spec.description,
                parameters: sanitize_tool_schema(&spec.input_schema),
                handler: Some(Arc::new(move |args: &Value| {
                    c.call_tool(&remote_name, args.clone())
                })),
            }
        })
        .collect()
}

/// Discover all tools from an MCP server and wrap them as executable `ToolEntry` values.
pub fn mcp_tool_entries(server_name: &str, client: Arc<McpClient>) -> Result<Vec<ToolEntry>, String> {
    let specs = client.list_tools()?;
    Ok(wrap_mcp_specs(server_name, client, specs))
}

/// Discover MCP tools live (persisting to `cache_dir`), falling back to cached specs if offline.
pub fn mcp_tool_entries_with_cache(
    server_name: &str,
    url: &str,
    client: Arc<McpClient>,
    cache_dir: &Path,
) -> Result<Vec<ToolEntry>, String> {
    match client.list_tools() {
        Ok(specs) => {
            let _ = save_cached_mcp_specs(cache_dir, server_name, url, &specs);
            Ok(wrap_mcp_specs(server_name, client, specs))
        }
        Err(err) => {
            if let Some(cached) = load_cached_mcp_specs(cache_dir, server_name, url) {
                Ok(wrap_mcp_specs(server_name, client, cached))
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    use super::*;

    fn read_http_body(s: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = s.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                return String::new();
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while buf.len() < pos + 4 + len {
                    let n = s.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                return String::from_utf8_lossy(&buf[pos + 4..]).into_owned();
            }
        }
    }

    #[test]
    fn expands_env_and_rejects_ctl_headers() {
        assert!(validate_header("X-Test", "ok").is_ok());
        assert!(validate_header("Bad Header", "ok").is_err());
        assert!(validate_header("Bad:Name", "ok").is_err());
        assert!(validate_header("X-Test", "evil\r\nInjected: 1").is_err());
        assert_eq!(expand_env_vars("prefix-${__ARIADNE_UNSET_VAR__}-suffix"), "prefix--suffix");
    }

    #[test]
    fn discovers_and_calls_tools_over_mock_http_mcp_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for i in 0..3 {
                let (mut s, _) = listener.accept().unwrap();
                let body = read_http_body(&mut s);
                let req: Value = serde_json::from_str(&body).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let payload = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "protocolVersion": "2024-11-05", "capabilities": {} }
                    }),
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "ping",
                                "description": "Ping the mock server",
                                "inputSchema": { "type": "object", "properties": { "msg": { "type": "string" } } }
                            }]
                        }
                    }),
                    "tools/call" => {
                        let msg = req["params"]["arguments"]["msg"].as_str().unwrap_or("");
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "content": [{ "type": "text", "text": format!("pong:{msg}") }] }
                        })
                    }
                    _ => panic!("unexpected method {method} at step {i}"),
                };
                let sse = format!("event: message\ndata: {payload}\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
        });

        let client = Arc::new(
            McpClient::new(
                &format!("http://{addr}/mcp"),
                &BTreeMap::new(),
                Duration::from_secs(5),
            )
            .unwrap(),
        );
        let entries = mcp_tool_entries("demo", client).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "demo_ping");
        assert_eq!(entries[0].toolset, "mcp:demo");
        let out = (entries[0].handler.as_ref().unwrap())(&json!({ "msg": "hi" })).unwrap();
        assert_eq!(out, "pong:hi");

        server.join().unwrap();
    }

    #[test]
    fn strip_null_args_drops_only_null_object_fields() {
        let cleaned = strip_null_args(json!({ "a": 1, "b": null, "c": "ok" }));
        assert_eq!(cleaned, json!({ "a": 1, "c": "ok" }));
        assert_eq!(strip_null_args(json!("scalar")), json!("scalar"));
    }

    #[test]
    fn call_tool_returns_err_when_is_error_is_true() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for i in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let body = read_http_body(&mut s);
                let req: Value = serde_json::from_str(&body).unwrap();
                let id = req["id"].clone();
                let payload = match req["method"].as_str().unwrap() {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {} }
                    }),
                    "tools/call" => {
                        assert!(req["params"]["arguments"].get("opt").is_none());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": true,
                                "content": [{ "type": "text", "text": "bad arg" }]
                            }
                        })
                    }
                    other => panic!("unexpected method {other} at step {i}"),
                };
                let body_out = payload.to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_out}",
                    body_out.len()
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
        });

        let client = McpClient::new(
            &format!("http://{addr}/mcp"),
            &BTreeMap::new(),
            Duration::from_secs(5),
        )
        .unwrap();
        let err = client
            .call_tool("demo", json!({ "msg": "hi", "opt": null }))
            .unwrap_err();
        assert_eq!(err, "bad arg");

        server.join().unwrap();
    }

    #[test]
    fn mcp_schema_cache_roundtrips_and_invalidates_on_url_change() {
        let dir = std::env::temp_dir().join(format!("ariadne-mcp-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let specs = vec![McpToolSpec {
            name: "ping".to_owned(),
            description: "Ping".to_owned(),
            input_schema: json!({"type": "object", "properties": {}}),
        }];
        save_cached_mcp_specs(&dir, "demo", "http://127.0.0.1:1/mcp", &specs).unwrap();
        assert_eq!(
            load_cached_mcp_specs(&dir, "demo", "http://127.0.0.1:1/mcp").unwrap(),
            specs
        );
        assert!(load_cached_mcp_specs(&dir, "demo", "http://127.0.0.1:2/mcp").is_none());

        // Offline server falls back to cached schema seamlessly.
        let offline = Arc::new(
            McpClient::new(
                "http://127.0.0.1:1/mcp",
                &BTreeMap::new(),
                Duration::from_millis(100),
            )
            .unwrap(),
        );
        let entries =
            mcp_tool_entries_with_cache("demo", "http://127.0.0.1:1/mcp", offline, &dir).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "demo_ping");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
