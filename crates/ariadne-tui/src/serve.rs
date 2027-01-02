//! Built-in OpenAI-compatible HTTP server (`ariadne --serve <ADDR>`).
//!
//! Uses only `std::net::TcpListener` (zero extra deps), caps concurrent
//! connections, enforces request body limits and socket timeouts, and supports
//! constant-time Bearer token verification when `--serve-key` is supplied.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ariadne_agent::{AgentEvent, RunOutcome, fetch_models_list, probe_models_endpoint};
use ariadne_core::{
    AriadneHome, Config, ImageRef, Logbook, Message, ProviderProfile, ProviderStore, Session,
    builtin_provider_presets, derive_title, list_sessions, load_session, new_session_id, now_unix,
    save_session, validate_session_id,
};
use ariadne_cron::JobStore;
use ariadne_gateway::{
    DEFAULT_MAX_SKEW_SECS, Device, DeviceStore, NonceCache, sha256_hex, verify_timestamp_skew,
};
use base64::Engine as _;
use ariadne_know::Catalogue;
use ariadne_learn::{Ledger, RecordKind};
use ariadne_tools::MazeClient;
use serde_json::{Value, json};

use crate::app::{build_agent, build_registry};

const DASHBOARD_HTML: &str = include_str!("dashboard.html");

const MAX_CONCURRENT_CONNS: usize = 64;
const MAX_REQUEST_BYTES: usize = 12 * 1024 * 1024;
const MAX_DATA_URI_B64_BYTES: usize = 11 * 1024 * 1024; // ~8 MiB decoded
const IO_TIMEOUT: Duration = Duration::from_secs(120);
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Constant-time byte slice equality (avoids leaking bearer token length/prefix via timing).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct ParsedRequest {
    method: String,
    path: String,
    auth: Option<String>,
    nonce: Option<String>,
    timestamp: Option<String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Result<ParsedRequest, &'static str> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if buf.len() > MAX_REQUEST_BYTES {
            return Err("request too large");
        }
        let n = stream.read(&mut tmp).map_err(|_| "read error")?;
        if n == 0 {
            return Err("empty request");
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.lines();
    let req_line = lines.next().ok_or("missing request line")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_owned();
    let raw_target = parts.next().ok_or("missing path")?;
    let path = raw_target
        .split_once('?')
        .map_or(raw_target, |(p, _)| p)
        .to_owned();

    let mut content_len = 0usize;
    let mut auth = None;
    let mut nonce = None;
    let mut timestamp = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_len = val.parse::<usize>().map_err(|_| "invalid content-length")?;
                if content_len > MAX_REQUEST_BYTES {
                    return Err("body too large");
                }
            } else if key == "authorization" {
                auth = Some(val.to_owned());
            } else if key == "x-ariadne-nonce" {
                nonce = Some(val.to_owned());
            } else if key == "x-ariadne-timestamp" {
                timestamp = Some(val.to_owned());
            }
        }
    }

    let body_start = header_end + 4;
    let total_need = body_start + content_len;
    while buf.len() < total_need {
        let n = stream.read(&mut tmp).map_err(|_| "read body error")?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_REQUEST_BYTES + 65_536 {
            return Err("body overflow");
        }
    }
    let body_end = total_need.min(buf.len());
    Ok(ParsedRequest {
        method,
        path,
        auth,
        nonce,
        timestamp,
        body: buf[body_start..body_end].to_vec(),
    })
}

fn format_sse_chunk(id: &str, model: &str, content: Option<&str>, finish_reason: Option<&str>) -> String {
    let delta = match content {
        Some(c) => json!({ "content": c }),
        None => json!({}),
    };
    let chunk = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }]
    });
    format!("data: {chunk}\n\n")
}

fn format_sse_event(id: &str, model: &str, event: Value) -> String {
    let chunk = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{
            "index": 0,
            "delta": { "ariadne_event": event },
            "finish_reason": Value::Null,
        }]
    });
    format!("data: {chunk}\n\n")
}

fn write_json(stream: &mut TcpStream, status: &str, body: &Value) {
    let payload = body.to_string();
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

enum AuthPrincipal {
    Admin,
    Scoped(Device),
}

impl AuthPrincipal {
    fn allows(&self, scope: &str) -> bool {
        match self {
            Self::Admin => true,
            Self::Scoped(dev) => dev.has_scope(scope),
        }
    }
}

fn required_scope(method: &str, path: &str) -> &'static str {
    if path == "/health/detailed"
        || path == "/v1/models"
        || path == "/v1/chat/completions"
        || path == "/api/models"
        || path.starts_with("/api/sessions/")
    {
        return "chat";
    }
    if path.starts_with("/api/maze/") {
        return "memory";
    }
    if path.starts_with("/api/skills/")
        || path == "/api/git"
        || path.starts_with("/api/desktop/")
    {
        return "tools";
    }
    let _ = method;
    "admin"
}

fn authorize_request(
    req: &ParsedRequest,
    api_key: &str,
    store: &DeviceStore,
) -> Option<AuthPrincipal> {
    let token = req
        .auth
        .as_deref()
        .and_then(|h| h.strip_prefix("Bearer "));
    if !api_key.is_empty()
        && let Some(tok) = token
        && constant_time_eq(tok.as_bytes(), api_key.as_bytes())
    {
        return Some(AuthPrincipal::Admin);
    }
    if let Some(tok) = token
        && let Ok(Some(dev)) = store.verify_token(tok)
    {
        return Some(AuthPrincipal::Scoped(dev));
    }
    if api_key.is_empty()
        && store
            .list()
            .map(|v| v.iter().all(|d| d.revoked))
            .unwrap_or(true)
    {
        return Some(AuthPrincipal::Admin);
    }
    None
}

#[cfg(test)]
fn is_authorized(req: &ParsedRequest, api_key: &str, store: &DeviceStore) -> bool {
    authorize_request(req, api_key, store).is_some()
}

fn is_loopback_bind(bind_addr: &str) -> bool {
    let host = if let Some(rest) = bind_addr.strip_prefix('[') {
        rest.split_once(']').map(|(h, _)| h).unwrap_or(rest)
    } else if let Some((h, _)) = bind_addr.rsplit_once(':') {
        h
    } else {
        bind_addr
    };
    let h = host.trim().to_ascii_lowercase();
    h == "127.0.0.1" || h == "localhost" || h == "::1"
}

struct BusyGuard(Arc<AtomicBool>);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn message_text(m: &Value) -> Option<String> {
    match m.get("content") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(Value::Array(parts)) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            if texts.is_empty() {
                None
            } else {
                Some(texts.join("\n"))
            }
        }
        _ => None,
    }
}

fn parse_image_data_uri(raw: &str) -> Option<ImageRef> {
    let rest = raw.strip_prefix("data:")?;
    let (mime_raw, b64) = rest.split_once(";base64,")?;
    let mime = mime_raw.trim().to_ascii_lowercase();
    if !matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        return None;
    }
    let clean_b64 = b64.trim();
    if clean_b64.is_empty() || clean_b64.len() > MAX_DATA_URI_B64_BYTES {
        return None;
    }
    let digest = sha256_hex(clean_b64.as_bytes());
    Some(ImageRef {
        digest,
        mime,
        b64: clean_b64.to_owned(),
    })
}

fn message_images(m: &Value) -> Vec<ImageRef> {
    let Some(parts) = m.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    parts
        .iter()
        .filter_map(|p| {
            let ty = p.get("type").and_then(Value::as_str)?;
            if ty != "image_url" {
                return None;
            }
            let url = p
                .pointer("/image_url/url")
                .or_else(|| p.get("image_url"))
                .and_then(Value::as_str)?;
            parse_image_data_uri(url)
        })
        .collect()
}

/// Split OpenAI `messages` into `(prior_history, latest_user_prompt, latest_user_images)`.
fn extract_conversation(body: &Value) -> Option<(Vec<Message>, String, Vec<ImageRef>)> {
    let msgs = body.get("messages")?.as_array()?;
    let last_user_idx = msgs.iter().rposition(|m| {
        m.get("role").and_then(Value::as_str) == Some("user")
            && (message_text(m).is_some() || !message_images(m).is_empty())
    })?;
    let images = message_images(&msgs[last_user_idx]);
    let prompt = message_text(&msgs[last_user_idx])
        .unwrap_or_else(|| "Describe or analyze this image.".to_owned());
    let mut history = Vec::new();
    for m in &msgs[..last_user_idx] {
        let Some(role) = m.get("role").and_then(Value::as_str) else {
            continue;
        };
        let Some(text) = message_text(m) else {
            continue;
        };
        match role {
            "user" => history.push(Message::user(text)),
            "assistant" => history.push(Message::assistant(text)),
            _ => {}
        }
    }
    Some((history, prompt, images))
}

fn verify_replay_headers(
    req: &ParsedRequest,
    nonces: &NonceCache,
    now: u64,
) -> Result<(), &'static str> {
    if let Some(ref raw_ts) = req.timestamp {
        let ts = raw_ts.parse::<i64>().map_err(|_| "invalid timestamp")?;
        if !verify_timestamp_skew(ts, now as i64, DEFAULT_MAX_SKEW_SECS) {
            return Err("timestamp skew exceeded");
        }
    }
    if let Some(ref n) = req.nonce {
        nonces
            .check_and_record(n, now, DEFAULT_MAX_SKEW_SECS as u64)
            .map_err(|_| "replayed or invalid nonce")?;
    }
    Ok(())
}

fn effective_cfg(home: &AriadneHome, base: &Config) -> Config {
    let mut eff = base.clone();
    if let Ok(store) = ProviderStore::load_or_default(&home.providers_file())
        && let Some(p) = store.active_profile()
    {
        p.apply_to_model_config(&mut eff.model);
    }
    eff
}

fn providers_payload(base: &Config, store: &ProviderStore) -> Value {
    let providers: Vec<Value> = store
        .providers
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "base_url": p.base_url,
                "model": p.model,
                "api_key_masked": p.masked_api_key(),
            })
        })
        .collect();
    let presets: Vec<Value> = builtin_provider_presets()
        .into_iter()
        .map(|p| {
            json!({
                "name": p.name,
                "base_url": p.base_url,
                "default_model": p.model,
            })
        })
        .collect();
    json!({
        "active": store.active,
        "default_base_url": base.model.base_url,
        "default_model": base.model.name,
        "providers": providers,
        "presets": presets,
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_conn(
    mut stream: TcpStream,
    home: Arc<AriadneHome>,
    cfg: Arc<Config>,
    api_key: Arc<String>,
    devices: Arc<DeviceStore>,
    nonces: Arc<NonceCache>,
    logbook: Arc<Logbook>,
    busy: Arc<AtomicBool>,
) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let req = match read_http_request(&mut stream) {
        Ok(r) => r,
        Err(msg) => {
            write_json(&mut stream, "400 Bad Request", &json!({ "error": msg }));
            return;
        }
    };

    if req.path == "/" && req.method == "GET" {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{DASHBOARD_HTML}",
            DASHBOARD_HTML.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        return;
    }

    let eff = effective_cfg(&home, &cfg);

    if req.path == "/health" && req.method == "GET" {
        let (reg, info) = build_registry(&home, &eff);
        write_json(
            &mut stream,
            "200 OK",
            &json!({
                "status": "ok",
                "version": VERSION,
                "model": eff.model.name,
                "tools": reg.len(),
                "skills": info.catalogue.len(),
                "maze_ready": info.maze_ready,
                "desktop_ready": info.desktop_ready,
                "read_only": info.read_only,
            }),
        );
        return;
    }

    let is_off_loopback_cleartext = stream
        .peer_addr()
        .map(|a| !a.ip().is_loopback())
        .unwrap_or(false);
    if is_off_loopback_cleartext {
        logbook.warn(
            "serve",
            &format!("403 off-loopback cleartext {} {}", req.method, req.path),
        );
        write_json(
            &mut stream,
            "403 Forbidden",
            &json!({
                "error": {
                    "message": "this request arrived over plain HTTP from off-loopback, where a bearer token would cross the wire unread. Terminate TLS in a proxy forwarding to 127.0.0.1.",
                    "type": "transport_error"
                }
            }),
        );
        return;
    }

    let Some(principal) = authorize_request(&req, &api_key, &devices) else {
        logbook.warn("serve", &format!("401 unauthorized {} {}", req.method, req.path));
        write_json(
            &mut stream,
            "401 Unauthorized",
            &json!({ "error": { "message": "unauthorized", "type": "auth_error" } }),
        );
        return;
    };

    let need_scope = required_scope(&req.method, &req.path);
    if !principal.allows(need_scope) {
        logbook.warn(
            "serve",
            &format!("403 missing scope '{need_scope}' {} {}", req.method, req.path),
        );
        write_json(
            &mut stream,
            "403 Forbidden",
            &json!({
                "error": {
                    "message": format!("token lacks required scope '{need_scope}'"),
                    "type": "insufficient_scope"
                }
            }),
        );
        return;
    }

    if let Err(reason) = verify_replay_headers(&req, &nonces, now_unix()) {
        logbook.warn("serve", &format!("401 {reason} {} {}", req.method, req.path));
        write_json(
            &mut stream,
            "401 Unauthorized",
            &json!({ "error": { "message": reason, "type": "auth_error" } }),
        );
        return;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health/detailed") => {
            let (reg, _info) = build_registry(&home, &eff);
            write_json(
                &mut stream,
                "200 OK",
                &json!({
                    "status": "ok",
                    "agent": "ariadne",
                    "version": VERSION,
                    "model": eff.model.name,
                    "home": home.root().display().to_string(),
                    "tools": reg.len(),
                    "busy": busy.load(Ordering::Acquire),
                }),
            );
        }
        ("GET", "/api/overview") => {
            let (reg, info) = build_registry(&home, &eff);
            let devs: Vec<Value> = devices
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|d| {
                    json!({
                        "id": d.id,
                        "name": d.name,
                        "paired_unix": d.paired_unix,
                        "revoked": d.revoked,
                        "scopes": d.scopes,
                    })
                })
                .collect();
            let learn = Ledger::load_readonly(&home.learn()).ok().map(|st| {
                let by_tool: Vec<Value> = st
                    .by_tool
                    .iter()
                    .map(|(name, ts)| {
                        json!({
                            "name": name,
                            "calls": ts.calls,
                            "ok": ts.ok,
                            "avg_ms": ts.total_ms.checked_div(ts.calls).unwrap_or(0),
                        })
                    })
                    .collect();
                json!({
                    "records": st.records,
                    "turns": st.turns,
                    "turns_ok": st.turns_ok,
                    "tool_calls": st.tool_calls,
                    "tool_ok": st.tool_ok,
                    "pins": st.pins,
                    "torn_bytes": st.torn_bytes,
                    "by_tool": by_tool,
                })
            });
            let sessions: Vec<Value> = list_sessions(&home.sessions())
                .into_iter()
                .take(10)
                .map(|s| {
                    json!({
                        "id": s.id,
                        "title": s.title,
                        "model": s.model,
                        "message_count": s.message_count,
                    })
                })
                .collect();
            let cron_list = JobStore::new(home.cron()).list(true).unwrap_or_default();
            let skills_list: Vec<Value> = info
                .catalogue
                .cards()
                .iter()
                .map(|c| {
                    json!({
                        "name": c.name,
                        "description": c.description,
                        "tags": c.tags,
                        "triggers": c.triggers,
                    })
                })
                .collect();
            let mut tool_names: Vec<&str> = reg.names();
            tool_names.push("delegate_task");
            tool_names.sort_unstable();
            write_json(
                &mut stream,
                "200 OK",
                &json!({
                    "version": VERSION,
                    "model": eff.model.name,
                    "base_url": eff.model.base_url,
                    "read_only": info.read_only,
                    "maze_ready": info.maze_ready,
                    "desktop_ready": info.desktop_ready,
                    "tools": tool_names.len(),
                    "tool_names": tool_names,
                    "skills": info.catalogue.len(),
                    "skills_list": skills_list,
                    "cron_jobs": info.cron_jobs,
                    "cron_list": cron_list,
                    "devices": devs,
                    "learn": learn,
                    "sessions": sessions,
                    "logs": logbook.tail(15),
                }),
            );
        }
        ("GET", "/api/doctor") => {
            let t0 = Instant::now();
            let llm = match probe_models_endpoint(
                &eff.model.base_url,
                &eff.model.api_key,
                Duration::from_secs(3),
            ) {
                Ok(status) => json!({
                    "ok": (200..400).contains(&status),
                    "status": status,
                    "ms": t0.elapsed().as_millis() as u64,
                    "error": Value::Null,
                }),
                Err(e) => json!({
                    "ok": false,
                    "status": Value::Null,
                    "ms": t0.elapsed().as_millis() as u64,
                    "error": e,
                }),
            };
            let maze = if cfg.memory.mazemaker_url.trim().is_empty() {
                json!({ "ok": false, "ms": 0, "disabled": true })
            } else {
                let tm = Instant::now();
                let ok = MazeClient::new(&cfg.memory.mazemaker_url)
                    .map(|c| c.probe())
                    .unwrap_or(false);
                json!({ "ok": ok, "ms": tm.elapsed().as_millis() as u64, "disabled": false })
            };
            let desktop_ready = cfg.desktop.enabled
                && crate::app::make_desktop_client(&cfg)
                    .and_then(|c| c.call("health", json!({})).ok())
                    .is_some_and(|(r, _)| {
                        r.ok && r.data.get("health").and_then(|v| v.as_str()) == Some("READY")
                    });
            write_json(
                &mut stream,
                "200 OK",
                &json!({ "llm": llm, "maze": maze, "desktop_ready": desktop_ready }),
            );
        }
        ("GET", p) if p.starts_with("/api/sessions/") => {
            let id = p.trim_start_matches("/api/sessions/");
            match load_session(&home.sessions(), id) {
                Ok(s) => write_json(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "id": s.id,
                        "title": s.title,
                        "model": s.model,
                        "messages": s.messages,
                    }),
                ),
                Err(e) => write_json(&mut stream, "404 Not Found", &json!({ "error": e })),
            }
        }
        ("POST", "/api/gateway/pair") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let name = body.get("name").and_then(Value::as_str).unwrap_or("").trim();
            let pair_res = match body.get("scopes").and_then(Value::as_array) {
                Some(arr) => {
                    let scopes: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    devices.pair_with_scopes(name, scopes)
                }
                None => devices.pair(name),
            };
            match pair_res {
                Ok((dev, token)) => {
                    logbook.info("gateway", &format!("paired {} ({})", dev.id, dev.name));
                    write_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "device": {
                                "id": dev.id,
                                "name": dev.name,
                                "paired_unix": dev.paired_unix,
                                "revoked": dev.revoked,
                                "scopes": dev.scopes,
                            },
                            "token": token,
                        }),
                    );
                }
                Err(e) => write_json(&mut stream, "400 Bad Request", &json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/api/gateway/revoke") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
            match devices.revoke(id) {
                Ok(Some(dev)) => {
                    logbook.info("gateway", &format!("revoked {} ({})", dev.id, dev.name));
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "id": dev.id }));
                }
                Ok(None) => write_json(&mut stream, "404 Not Found", &json!({ "error": "device not found" })),
                Err(e) => write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/api/cron/create") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let name = body.get("name").and_then(Value::as_str).unwrap_or("").trim();
            let schedule = body.get("schedule").and_then(Value::as_str).unwrap_or("").trim();
            let prompt = body.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
            // Issue #59: the endpoint mirrors the cron_create tool surface —
            // provider, pre-run script, skills and watchdog timeout optional.
            let opt_str = |key: &str| {
                body.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            let skills: Vec<String> = body
                .get("skills")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let timeout_seconds = body.get("timeout_seconds").and_then(Value::as_u64);
            match JobStore::new(home.cron()).create_with_options(
                name,
                schedule,
                prompt,
                opt_str("model"),
                opt_str("base_url"),
                opt_str("provider"),
                opt_str("script"),
                skills,
                timeout_seconds,
            ) {
                Ok(job) => {
                    logbook.info("cron", &format!("created {} ({})", job.id, job.schedule));
                    write_json(&mut stream, "200 OK", &serde_json::to_value(job).unwrap_or_default());
                }
                Err(e) => write_json(&mut stream, "400 Bad Request", &json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/api/cron/action") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let action = body.get("action").and_then(Value::as_str).unwrap_or("");
            let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
            let store = JobStore::new(home.cron());
            match action {
                "pause" => match store.pause(id, None) {
                    Ok(Some(j)) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "job": j })),
                    Ok(None) => write_json(&mut stream, "404 Not Found", &json!({ "error": "job not found" })),
                    Err(e) => write_json(&mut stream, "400 Bad Request", &json!({ "error": e.to_string() })),
                },
                "resume" => match store.resume(id) {
                    Ok(Some(j)) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "job": j })),
                    Ok(None) => write_json(&mut stream, "404 Not Found", &json!({ "error": "job not found" })),
                    Err(e) => write_json(&mut stream, "400 Bad Request", &json!({ "error": e.to_string() })),
                },
                "remove" => match store.remove(id) {
                    Ok(true) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "id": id })),
                    Ok(false) => write_json(&mut stream, "404 Not Found", &json!({ "error": "job not found" })),
                    Err(e) => write_json(&mut stream, "400 Bad Request", &json!({ "error": e.to_string() })),
                },
                _ => write_json(&mut stream, "400 Bad Request", &json!({ "error": "unknown action" })),
            }
        }
        ("POST", "/api/maze/recall") => {
            if cfg.memory.mazemaker_url.trim().is_empty() {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "MazeMaker is disabled" }));
                return;
            }
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let query = body.get("query").and_then(Value::as_str).unwrap_or("").trim();
            if query.is_empty() {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "missing query" }));
                return;
            }
            let limit = body.get("limit").and_then(Value::as_u64).unwrap_or(5).clamp(1, 20);
            match MazeClient::new(&cfg.memory.mazemaker_url)
                .and_then(|c| c.call_tool("mazemaker_recall", json!({ "query": query, "limit": limit })))
            {
                Ok(text) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "result": text })),
                Err(e) => write_json(&mut stream, "502 Bad Gateway", &json!({ "error": e })),
            }
        }
        ("POST", "/api/maze/remember") => {
            if cfg.tools.read_only {
                write_json(&mut stream, "403 Forbidden", &json!({ "error": "read-only mode is enabled" }));
                return;
            }
            if cfg.memory.mazemaker_url.trim().is_empty() {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "MazeMaker is disabled" }));
                return;
            }
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let label = body
                .get("label")
                .or_else(|| body.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let content = body.get("content").and_then(Value::as_str).unwrap_or("").trim();
            if content.is_empty() {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "content is required" }));
                return;
            }
            let mut params = json!({ "content": content });
            if !label.is_empty() {
                params["label"] = json!(label);
            }
            match MazeClient::new(&cfg.memory.mazemaker_url).and_then(|c| {
                c.call_tool("mazemaker_remember", params)
            }) {
                Ok(text) => {
                    logbook.info("maze", &format!("remembered '{label}'"));
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "result": text }));
                }
                Err(e) => write_json(&mut stream, "502 Bad Gateway", &json!({ "error": e })),
            }
        }
        ("GET", "/api/learn/status") => {
            let paths = ariadne_learn::inspect::InspectPaths {
                learn_dir: home.learn(),
                skills_root: home.skills(),
            };
            let res = ariadne_learn::inspect::status(&paths);
            let stats = Ledger::load_readonly(&home.learn()).ok();
            let code = if res.ok { "200 OK" } else { "500 Internal Server Error" };
            write_json(&mut stream, code, &json!({ "ok": res.ok, "text": res.text, "stats": stats }));
        }
        ("GET", p) if p.starts_with("/api/learn/why/") => {
            let skill = p.trim_start_matches("/api/learn/why/");
            let paths = ariadne_learn::inspect::InspectPaths {
                learn_dir: home.learn(),
                skills_root: home.skills(),
            };
            let res = ariadne_learn::inspect::why(&paths, skill);
            let code = if res.ok { "200 OK" } else { "400 Bad Request" };
            write_json(&mut stream, code, &json!({ "ok": res.ok, "skill": skill, "text": res.text }));
        }
        ("GET", "/api/learn/report") => {
            let paths = ariadne_learn::inspect::InspectPaths {
                learn_dir: home.learn(),
                skills_root: home.skills(),
            };
            let res = ariadne_learn::inspect::report(&paths);
            let code = if res.ok { "200 OK" } else { "500 Internal Server Error" };
            write_json(&mut stream, code, &json!({ "ok": res.ok, "report": res.text }));
        }
        ("GET", "/api/learn/export") => {
            let paths = ariadne_learn::inspect::InspectPaths {
                learn_dir: home.learn(),
                skills_root: home.skills(),
            };
            let res = ariadne_learn::inspect::export_jsonl(&paths);
            let code = if res.ok { "200 OK" } else { "500 Internal Server Error" };
            write_json(&mut stream, code, &json!({ "ok": res.ok, "jsonl": res.text }));
        }
        ("POST", "/api/learn/forget") => {
            if cfg.tools.read_only {
                write_json(&mut stream, "403 Forbidden", &json!({ "error": "read-only mode is enabled" }));
                return;
            }
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let skill = body.get("skill").and_then(Value::as_str).unwrap_or("").trim();
            if skill.is_empty() {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "skill is required" }));
                return;
            }
            let paths = ariadne_learn::inspect::InspectPaths {
                learn_dir: home.learn(),
                skills_root: home.skills(),
            };
            let res = ariadne_learn::inspect::forget(&paths, skill, ariadne_core::now_unix());
            let code = if res.ok { "200 OK" } else { "400 Bad Request" };
            write_json(&mut stream, code, &json!({ "ok": res.ok, "text": res.text }));
        }
        ("POST", "/api/learn/pin") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let note = body.get("note").and_then(Value::as_str).unwrap_or("").trim();
            if note.is_empty() {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "note is required" }));
                return;
            }
            match Ledger::open_shared(home.learn())
                .and_then(|l| l.record(RecordKind::Pin { note: note.to_owned() }))
            {
                Ok(seq) => write_json(&mut stream, "200 OK", &json!({ "ok": true, "seq": seq })),
                Err(e) => write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/api/learn/compact") => {
            match Ledger::open_shared(home.learn()).and_then(|l| l.compact_snapshot()) {
                Ok(seq) => {
                    logbook.info("learn", &format!("compacted snapshot at seq={seq}"));
                    write_json(&mut stream, "200 OK", &json!({ "ok": true, "seq": seq }));
                }
                Err(e) => write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e.to_string() })),
            }
        }
        ("POST", "/api/skills/route") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let prompt = body.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
            let limit = body.get("limit").and_then(Value::as_u64).unwrap_or(5).clamp(1, 20) as usize;
            let priors = Ledger::load_readonly(&home.learn())
                .map(|s| s.priors())
                .unwrap_or_default();
            let hits = Catalogue::load_dir(&home.skills()).route(prompt, limit, &priors);
            write_json(&mut stream, "200 OK", &json!({ "hits": hits }));
        }
        ("GET", p) if p.starts_with("/api/skills/view/") => {
            let name = p.trim_start_matches("/api/skills/view/");
            match Catalogue::load_dir(&home.skills()).view(name, None) {
                Ok(content) => write_json(&mut stream, "200 OK", &json!({ "name": name, "content": content })),
                Err(e) => write_json(&mut stream, "404 Not Found", &json!({ "error": e })),
            }
        }
        ("GET", "/api/models") => {
            let mut models: Vec<String> = fetch_models_list(
                &eff.model.base_url,
                &eff.model.api_key,
                Duration::from_secs(3),
            )
            .unwrap_or_default()
            .into_iter()
            .filter(|m| !m.trim().is_empty())
            .collect();
            if models.is_empty() && !eff.model.name.trim().is_empty() {
                models.push(eff.model.name.clone());
            } else if !eff.model.name.trim().is_empty()
                && !models.iter().any(|m| m == &eff.model.name)
            {
                models.insert(0, eff.model.name.clone());
            }
            write_json(
                &mut stream,
                "200 OK",
                &json!({
                    "active": eff.model.name,
                    "base_url": eff.model.base_url,
                    "models": models,
                }),
            );
        }
        ("GET", "/api/providers") => {
            match ProviderStore::load_or_default(&home.providers_file()) {
                Ok(store) => {
                    write_json(&mut stream, "200 OK", &providers_payload(&cfg, &store));
                }
                Err(e) => write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e })),
            }
        }
        ("POST", "/api/providers") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let name = body.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
            let base_url = body.get("base_url").and_then(Value::as_str).unwrap_or("").to_owned();
            let model = body.get("model").and_then(Value::as_str).unwrap_or("").to_owned();
            let api_key = body.get("api_key").and_then(Value::as_str).unwrap_or("").to_owned();
            let activate = body.get("activate").and_then(Value::as_bool).unwrap_or(true);
            let mut store = match ProviderStore::load_or_default(&home.providers_file()) {
                Ok(s) => s,
                Err(e) => {
                    write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e }));
                    return;
                }
            };
            let profile = ProviderProfile {
                name: name.clone(),
                base_url,
                model,
                api_key,
                vision: true,
                reasoning_effort: String::new(),
                referer: String::new(),
                app_title: String::new(),
            };
            if let Err(e) = store.upsert(profile) {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": e }));
                return;
            }
            if activate {
                let _ = store.set_active(Some(&name));
            }
            if let Err(e) = store.save(&home.providers_file()) {
                write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e }));
                return;
            }
            let mut payload = providers_payload(&cfg, &store);
            payload["ok"] = json!(true);
            write_json(&mut stream, "200 OK", &payload);
        }
        ("POST", "/api/providers/use") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let target = body.get("name").and_then(Value::as_str).map(str::trim);
            let mut store = match ProviderStore::load_or_default(&home.providers_file()) {
                Ok(s) => s,
                Err(e) => {
                    write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e }));
                    return;
                }
            };
            let sel = match target {
                None | Some("") | Some("default") => None,
                Some(n) => Some(n),
            };
            if let Err(e) = store.set_active(sel) {
                write_json(&mut stream, "404 Not Found", &json!({ "error": e }));
                return;
            }
            if let Err(e) = store.save(&home.providers_file()) {
                write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e }));
                return;
            }
            write_json(&mut stream, "200 OK", &json!({ "ok": true, "active": store.active }));
        }
        ("POST", "/api/providers/remove") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            let mut store = match ProviderStore::load_or_default(&home.providers_file()) {
                Ok(s) => s,
                Err(e) => {
                    write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e }));
                    return;
                }
            };
            if !store.remove(name) {
                write_json(
                    &mut stream,
                    "404 Not Found",
                    &json!({ "error": format!("unknown provider '{name}'") }),
                );
                return;
            }
            if let Err(e) = store.save(&home.providers_file()) {
                write_json(&mut stream, "500 Internal Server Error", &json!({ "error": e }));
                return;
            }
            write_json(&mut stream, "200 OK", &json!({ "ok": true }));
        }
        ("POST", "/api/providers/test") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(&mut stream, "400 Bad Request", &json!({ "error": "invalid JSON" }));
                return;
            };
            let base_url = body
                .get("base_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let api_key = body
                .get("api_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if base_url.is_empty() {
                write_json(&mut stream, "400 Bad Request", &json!({ "ok": false, "error": "base_url is required" }));
                return;
            }
            match fetch_models_list(base_url, api_key, Duration::from_secs(4)) {
                Ok(models) => write_json(
                    &mut stream,
                    "200 OK",
                    &json!({ "ok": true, "count": models.len(), "models": models }),
                ),
                Err(e) => write_json(
                    &mut stream,
                    "200 OK",
                    &json!({ "ok": false, "error": e }),
                ),
            }
        }
        ("GET", "/api/desktop/snapshot") => {
            if !cfg.desktop.enabled {
                write_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "error": "desktop is disabled" }),
                );
                return;
            }
            let Some(client) = crate::app::make_desktop_client(&cfg) else {
                write_json(
                    &mut stream,
                    "502 Bad Gateway",
                    &json!({ "error": "no desktop transport configured" }),
                );
                return;
            };
            match client.call("desktop_snapshot", json!({})) {
                Ok((resp, binary)) if resp.ok => {
                    let windows = resp
                        .data
                        .get("windows")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    let revision = resp.data.get("revision").cloned().unwrap_or(Value::Null);
                    let capture_id = resp.data.get("capture_id").cloned().unwrap_or(Value::Null);
                    let image = if binary.is_empty() {
                        Value::Null
                    } else {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&binary);
                        json!(format!("data:image/png;base64,{b64}"))
                    };
                    write_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "ok": true,
                            "capture_id": capture_id,
                            "revision": revision,
                            "windows": windows,
                            "image": image,
                        }),
                    );
                }
                Ok((resp, _)) => {
                    let msg = resp
                        .error
                        .map_or_else(|| "desktop_snapshot failed".to_owned(), |e| e.message);
                    write_json(&mut stream, "502 Bad Gateway", &json!({ "error": msg }));
                }
                Err(e) => write_json(&mut stream, "502 Bad Gateway", &json!({ "error": e.message })),
            }
        }
        ("GET", "/api/git") => {
            use std::process::Command;
            let branch_out = Command::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .output();
            let Ok(b_out) = branch_out else {
                write_json(&mut stream, "200 OK", &json!({ "ok": false, "error": "git not available" }));
                return;
            };
            if !b_out.status.success() {
                write_json(&mut stream, "200 OK", &json!({ "ok": false, "error": "not a git repository" }));
                return;
            }
            let branch = String::from_utf8_lossy(&b_out.stdout).trim().to_owned();
            let status_lines: Vec<String> = Command::new("git")
                .args(["-c", "core.quotepath=false", "status", "--short"])
                .output()
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut diff = Command::new("git")
                .args(["-c", "core.quotepath=false", "diff", "--no-color"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let truncated = if diff.len() > 32 * 1024 {
                let mut cut = 32 * 1024;
                while !diff.is_char_boundary(cut) {
                    cut -= 1;
                }
                diff.truncate(cut);
                true
            } else {
                false
            };
            write_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "branch": branch,
                    "status": status_lines,
                    "diff": diff,
                    "truncated": truncated,
                }),
            );
        }
        ("GET", "/v1/models") => {
            write_json(
                &mut stream,
                "200 OK",
                &json!({
                    "object": "list",
                    "data": [{
                        "id": eff.model.name,
                        "object": "model",
                        "owned_by": "ariadne",
                    }]
                }),
            );
        }
        ("POST", "/v1/chat/completions") => {
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
                write_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "error": { "message": "invalid JSON body" } }),
                );
                return;
            };
            let Some((history, prompt, images)) = extract_conversation(&body) else {
                write_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "error": { "message": "messages must include a user message" } }),
                );
                return;
            };
            if busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                write_json(
                    &mut stream,
                    "409 Conflict",
                    &json!({
                        "error": {
                            "message": "ariadne is in a turn; one turn at a time",
                            "type": "busy"
                        }
                    }),
                );
                return;
            }
            let _busy_guard = BusyGuard(Arc::clone(&busy));
            let (mut agent, _) = match build_agent(&home, &eff) {
                Ok(v) => v,
                Err(e) => {
                    write_json(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "error": { "message": e } }),
                    );
                    return;
                }
            };
            let req_model = body
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|m| !m.is_empty() && *m != "ariadne");
            let active_model = if let Some(m) = req_model {
                agent.set_model(m.to_owned());
                m.to_owned()
            } else if !eff.model.name.trim().is_empty() {
                eff.model.name.clone()
            } else if let Ok(ms) = fetch_models_list(
                &eff.model.base_url,
                &eff.model.api_key,
                Duration::from_secs(2),
            ) && ms.len() == 1
            {
                let first = ms[0].clone();
                agent.set_model(first.clone());
                first
            } else {
                eff.model.name.clone()
            };
            if !history.is_empty() {
                agent.restore_transcript(history);
            }
            let stream_mode = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let save_flag = body.get("save_session").and_then(Value::as_bool).unwrap_or(false);
            logbook.info(
                "serve",
                &format!(
                    "POST /v1/chat/completions model={active_model} stream={stream_mode} images={} prompt_bytes={}",
                    images.len(),
                    prompt.len()
                ),
            );
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let req_id = format!("chatcmpl-ariadne-{now}");

            if stream_mode {
                let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                if stream.write_all(hdr.as_bytes()).is_err() {
                    return;
                }
                let _ = stream.flush();
                // Issue #59: hold the cron turn gate for the duration of this
                // interactive turn so a due scheduled job parks instead of
                // interleaving on the single-sequence endpoint.
                let gate = crate::app::cron_turn_gate();
                gate.interactive_begin();
                let outcome = agent.run_with_images(&prompt, images, &mut |ev| match ev {
                    AgentEvent::Content(chunk) => {
                        let line = format_sse_chunk(&req_id, &active_model, Some(&chunk), None);
                        let _ = stream.write_all(line.as_bytes());
                        let _ = stream.flush();
                    }
                    AgentEvent::Reasoning(chunk) => {
                        let line = format_sse_event(
                            &req_id,
                            &active_model,
                            json!({ "type": "reasoning", "text": chunk }),
                        );
                        let _ = stream.write_all(line.as_bytes());
                        let _ = stream.flush();
                    }
                    AgentEvent::ToolCall { name, arguments, .. } => {
                        let preview: String = arguments.chars().take(160).collect();
                        let line = format_sse_event(
                            &req_id,
                            &active_model,
                            json!({ "type": "tool_call", "name": name, "args": preview }),
                        );
                        let _ = stream.write_all(line.as_bytes());
                        let _ = stream.flush();
                    }
                    AgentEvent::ToolResult { name, ok, .. } => {
                        let line = format_sse_event(
                            &req_id,
                            &active_model,
                            json!({ "type": "tool_result", "name": name, "ok": ok }),
                        );
                        let _ = stream.write_all(line.as_bytes());
                        let _ = stream.flush();
                    }
                    AgentEvent::Retry { attempt, wait_ms, reason } => {
                        let line = format_sse_event(
                            &req_id,
                            &active_model,
                            json!({
                                "type": "retry",
                                "attempt": attempt,
                                "wait_ms": wait_ms,
                                "reason": reason,
                            }),
                        );
                        let _ = stream.write_all(line.as_bytes());
                        let _ = stream.flush();
                    }
                    AgentEvent::Metrics(m) => {
                        let line = format_sse_event(
                            &req_id,
                            &active_model,
                            json!({
                                "type": "metrics",
                                "prompt_tokens": m.prompt_tokens,
                                "completion_tokens": m.completion_tokens,
                                "cached_tokens": m.cached_tokens,
                                "gen_tps": m.gen_tps,
                                "latency_ms": m.latency_ms,
                            }),
                        );
                        let _ = stream.write_all(line.as_bytes());
                        let _ = stream.flush();
                    }
                    AgentEvent::WindowAdjusted { window } => {
                        let line = format_sse_event(
                            &req_id,
                            &active_model,
                            json!({
                                "type": "window_adjusted",
                                "window": window,
                            }),
                        );
                        let _ = stream.write_all(line.as_bytes());
                        let _ = stream.flush();
                    }
                    AgentEvent::Error(e) => {
                        logbook.error("serve", &e);
                        let line = format_sse_event(
                            &req_id,
                            &active_model,
                            json!({ "type": "error", "message": e }),
                        );
                        let _ = stream.write_all(line.as_bytes());
                        let _ = stream.flush();
                    }
                    _ => {}
                });
                gate.release();
                if save_flag {
                    maybe_save_session(&home, &eff, &body, agent.transcript());
                }
                let fr = if outcome == RunOutcome::Finished { "stop" } else { "length" };
                let end_chunk = format_sse_chunk(&req_id, &active_model, None, Some(fr));
                let _ = stream.write_all(end_chunk.as_bytes());
                let _ = stream.write_all(b"data: [DONE]\n\n");
                let _ = stream.flush();
                return;
            }

            let mut reply = String::new();
            let mut last_err = None;
            // Issue #59: same gate arbitration as the streaming path above.
            let gate = crate::app::cron_turn_gate();
            gate.interactive_begin();
            let outcome = agent.run_with_images(&prompt, images, &mut |ev| match ev {
                AgentEvent::Content(chunk) => reply.push_str(&chunk),
                AgentEvent::Error(e) => last_err = Some(e),
                _ => {}
            });
            gate.release();
            if save_flag {
                maybe_save_session(&home, &eff, &body, agent.transcript());
            }
            if matches!(outcome, RunOutcome::Failed) {
                write_json(
                    &mut stream,
                    "502 Bad Gateway",
                    &json!({ "error": { "message": last_err.unwrap_or_else(|| "agent failed".to_owned()) } }),
                );
                return;
            }
            write_json(
                &mut stream,
                "200 OK",
                &json!({
                    "id": req_id,
                    "object": "chat.completion",
                    "created": now,
                    "model": active_model,
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": reply },
                        "finish_reason": if outcome == RunOutcome::Finished { "stop" } else { "length" },
                    }]
                }),
            );
        }
        _ => {
            write_json(
                &mut stream,
                "404 Not Found",
                &json!({ "error": { "message": "not found" } }),
            );
        }
    }
}

fn maybe_save_session(home: &AriadneHome, cfg: &Config, body: &Value, messages: &[Message]) {
    let id = body
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| validate_session_id(s).is_ok())
        .map_or_else(new_session_id, str::to_owned);
    let now = now_unix();
    let prior = load_session(&home.sessions(), &id).ok();
    let created = prior.as_ref().map(|s| s.created_unix).unwrap_or(now);
    let session = Session {
        id,
        // Keep the key of an existing session file; save_session backfills a new one otherwise.
        session_key: prior
            .map(|s| s.session_key)
            .filter(|k| !k.is_empty())
            .unwrap_or_default(),
        created_unix: created,
        updated_unix: now,
        model: cfg.model.name.clone(),
        title: derive_title(messages),
        messages: messages.to_vec(),
    };
    let _ = save_session(&home.sessions(), &session);
}

/// Open `url` in the system default web browser (Windows & Linux).
pub fn open_browser(url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};
    #[cfg(windows)]
    let res = Command::new("cmd")
        .args(["/C", "start", "", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(not(windows))]
    let res = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    res.map(|_| ()).map_err(|e| format!("failed to open browser: {e}"))
}

fn browser_url_for(actual: &str) -> String {
    let host = if let Some(port) = actual.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{port}")
    } else if let Some(port) = actual.strip_prefix("[::]:") {
        format!("127.0.0.1:{port}")
    } else {
        actual.to_owned()
    };
    format!("http://{host}/")
}

/// Normalize a user-supplied web bind spec (`None` → `127.0.0.1:8090`, `"8095"` → `127.0.0.1:8095`).
pub fn resolve_web_bind(arg: Option<&str>) -> String {
    match arg.map(str::trim).filter(|s| !s.is_empty()) {
        None => "127.0.0.1:8090".to_owned(),
        Some(s) if s.bytes().all(|b| b.is_ascii_digit()) => format!("127.0.0.1:{s}"),
        Some(s) => s.to_owned(),
    }
}

fn bind_listener(bind_addr: &str, fallback_port: bool) -> std::io::Result<TcpListener> {
    match TcpListener::bind(bind_addr) {
        Ok(l) => Ok(l),
        Err(e) if fallback_port && e.kind() == std::io::ErrorKind::AddrInUse => {
            TcpListener::bind("127.0.0.1:0")
        }
        Err(e) => Err(e),
    }
}

fn serve_loop(
    listener: TcpListener,
    home: Arc<AriadneHome>,
    cfg: Arc<Config>,
    key: Arc<String>,
    quiet: bool,
) {
    let actual = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let devices = Arc::new(DeviceStore::new(home.gateway()));
    let nonces = Arc::new(NonceCache::new());
    let busy = Arc::new(AtomicBool::new(false));
    let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));
    let live = Arc::new(AtomicUsize::new(0));
    logbook.info("serve", &format!("started on http://{actual} model={}", cfg.model.name));

    // Background cron ticker at the configured cadence (`cron.tick_seconds`,
    // default 30s; issue #59).
    let cron_home = Arc::clone(&home);
    let cron_cfg = Arc::clone(&cfg);
    let cron_log = Arc::clone(&logbook);
    let tick_secs = cron_cfg.cron.tick_seconds.max(1);
    let _cron_thread = thread::Builder::new().spawn(move || loop {
        thread::sleep(Duration::from_secs(tick_secs));
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::app::run_due_cron_jobs(&cron_home, &cron_cfg)
        }));
        match res {
            Ok(Ok(n)) if n > 0 => {
                cron_log.info("cron", &format!("executed {n} due cron job(s)"));
                if !quiet {
                    eprintln!("ariadne --serve: executed {n} due cron job(s)");
                }
            }
            Ok(Err(e)) => {
                cron_log.error("cron", &format!("cron error: {e}"));
                if !quiet {
                    eprintln!("ariadne --serve: cron error: {e}");
                }
            }
            Err(_) => {
                cron_log.error("cron", "cron ticker caught panic");
                if !quiet {
                    eprintln!("ariadne --serve: cron ticker caught panic");
                }
            }
            _ => {}
        }
    });

    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        if live.load(Ordering::Acquire) >= MAX_CONCURRENT_CONNS {
            drop(stream);
            continue;
        }
        live.fetch_add(1, Ordering::AcqRel);
        let home_c = Arc::clone(&home);
        let cfg_c = Arc::clone(&cfg);
        let key_c = Arc::clone(&key);
        let dev_c = Arc::clone(&devices);
        let nonces_c = Arc::clone(&nonces);
        let log_c = Arc::clone(&logbook);
        let busy_c = Arc::clone(&busy);
        let live_c = Arc::clone(&live);
        let spawned = thread::Builder::new().spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_conn(stream, home_c, cfg_c, key_c, dev_c, nonces_c, log_c, busy_c);
            }));
            live_c.fetch_sub(1, Ordering::AcqRel);
        });
        if spawned.is_err() {
            live.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Spawn the Mission Control HTTP server in a background thread (for TUI `/web`).
/// Automatically falls back to an ephemeral port if `bind_addr` is already in use.
pub fn spawn_serve_background(
    home: AriadneHome,
    cfg: Config,
    bind_addr: &str,
    api_key: String,
) -> Result<String, String> {
    let listener = bind_listener(bind_addr, true)
        .map_err(|e| format!("cannot bind '{bind_addr}': {e}"))?;
    let actual = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| bind_addr.to_owned());
    let url = browser_url_for(&actual);
    let home = Arc::new(home);
    let cfg = Arc::new(cfg);
    let key = Arc::new(api_key);
    thread::Builder::new()
        .name("ariadne-web".to_owned())
        .spawn(move || serve_loop(listener, home, cfg, key, true))
        .map_err(|e| format!("failed to spawn web server: {e}"))?;
    Ok(url)
}

/// Run the HTTP server until killed.
pub fn run_serve(
    home: &AriadneHome,
    cfg: &Config,
    bind_addr: &str,
    api_key: &str,
    open_in_browser: bool,
    fallback_port: bool,
) -> i32 {
    if !is_loopback_bind(bind_addr) && api_key.trim().is_empty() {
        let has_active_device = DeviceStore::new(home.gateway())
            .list()
            .map(|v| v.iter().any(|d| !d.revoked))
            .unwrap_or(false);
        if !has_active_device {
            eprintln!(
                "ariadne --serve: refusing to bind non-loopback address '{bind_addr}' without authentication. Set --serve-key, DD_SERVE_KEY, serve.api_key in config.yaml, or pair a device first."
            );
            return 1;
        }
    }
    let listener = match bind_listener(bind_addr, fallback_port) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ariadne --serve: cannot bind '{bind_addr}': {e}");
            return 1;
        }
    };
    let actual = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| bind_addr.to_owned());
    let url = browser_url_for(&actual);
    println!("ariadne v{VERSION} serving OpenAI-compatible API on http://{actual}");
    println!("  GET  {url} (Web Mission Control UI)");
    println!("  GET  http://{actual}/api/overview");
    println!("  GET  http://{actual}/health");
    println!("  GET  http://{actual}/v1/models");
    println!("  POST http://{actual}/v1/chat/completions");
    if !api_key.is_empty() {
        println!("  auth: Bearer token required");
    }
    if open_in_browser && let Err(e) = open_browser(&url) {
        eprintln!("ariadne: {e}");
    }

    serve_loop(
        listener,
        Arc::new(home.clone()),
        Arc::new(cfg.clone()),
        Arc::new(api_key.to_owned()),
        false,
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send_raw(addr: std::net::SocketAddr, req: &str) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn health_and_models_and_bearer_auth_work() {
        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home = Arc::new(AriadneHome::new(std::env::temp_dir().join(format!(
            "ariadne-serve-test-home-{}",
            std::process::id()
        ))));
        let cfg = Arc::new(cfg);
        let key = Arc::new("secret-token".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::new(AtomicBool::new(false)),
                );
            }
        });

        let health = send_raw(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(health.starts_with("HTTP/1.1 200 OK"));
        assert!(health.contains("\"status\":\"ok\""));

        let unauth = send_raw(addr, "GET /v1/models HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized"));

        let models = send_raw(
            addr,
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\n\r\n",
        );
        assert!(models.starts_with("HTTP/1.1 200 OK"));
        assert!(models.contains("\"object\":\"list\""));

        server.join().unwrap();
    }

    #[test]
    fn constant_time_eq_checks_exact_match() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn formats_sse_chunks_in_openai_shape() {
        let c = format_sse_chunk("id-1", "m", Some("hi"), None);
        assert!(c.starts_with("data: ") && c.ends_with("\n\n"));
        let v: Value = serde_json::from_str(c.trim_start_matches("data: ").trim()).unwrap();
        assert_eq!(v["object"], "chat.completion.chunk");
        assert_eq!(v["choices"][0]["delta"]["content"], "hi");
        assert!(v["choices"][0]["finish_reason"].is_null());

        let end = format_sse_chunk("id-1", "m", None, Some("stop"));
        let ve: Value = serde_json::from_str(end.trim_start_matches("data: ").trim()).unwrap();
        assert_eq!(ve["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn paired_device_token_authenticates_and_revoked_fails() {
        let dir = std::env::temp_dir().join(format!(
            "ariadne-serve-gw-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = DeviceStore::new(&dir);
        let (dev, token) = store.pair("demo-phone").unwrap();

        let mk_req = |auth: Option<String>| ParsedRequest {
            method: "GET".to_owned(),
            path: "/v1/models".to_owned(),
            auth,
            nonce: None,
            timestamp: None,
            body: Vec::new(),
        };

        // Active paired device disables open dev mode even when api_key is empty.
        assert!(!is_authorized(&mk_req(None), "", &store));
        assert!(!is_authorized(&mk_req(Some("Bearer wrong".to_owned())), "", &store));
        assert!(is_authorized(&mk_req(Some(format!("Bearer {token}"))), "", &store));

        store.revoke(&dev.id).unwrap();
        assert!(!is_authorized(&mk_req(Some(format!("Bearer {token}"))), "fallback-key", &store));
        assert!(is_authorized(&mk_req(Some("Bearer fallback-key".to_owned())), "fallback-key", &store));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serves_dashboard_html_and_protects_api_overview() {
        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-dash-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        let cfg = Arc::new(cfg);
        let key = Arc::new("dash-key".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let (_, _) = devices.pair("tablet").unwrap();
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::new(AtomicBool::new(false)),
                );
            }
        });

        let html = send_raw(addr, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(html.starts_with("HTTP/1.1 200 OK"));
        assert!(html.contains("ARIADNE MISSION CONTROL"));
        assert!(!html.contains("v1.3.12"), "stale hardcoded version found in dashboard.html");
        assert!(html.contains("data-theme=\"dark\""));
        assert!(html.contains("#0a0a0d"));
        assert!(html.contains("#8b5cf6"));
        assert!(html.contains("#f0873f"));

        let unauth = send_raw(addr, "GET /api/overview HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized"));

        let ov = send_raw(
            addr,
            "GET /api/overview HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer dash-key\r\n\r\n",
        );
        assert!(ov.starts_with("HTTP/1.1 200 OK"));
        assert!(ov.contains("\"tablet\""));
        assert!(!ov.contains("token_sha256"));

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn api_doctor_cron_and_gateway_endpoints_work() {
        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-api-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        let cfg = Arc::new(cfg);
        let key = Arc::new("api-key".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for _ in 0..4 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::new(AtomicBool::new(false)),
                );
            }
        });

        let pair_body = r#"{"name":"friend-laptop"}"#;
        let pair_req = format!(
            "POST /api/gateway/pair HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer api-key\r\nContent-Length: {}\r\n\r\n{pair_body}",
            pair_body.len()
        );
        let pair_resp = send_raw(addr, &pair_req);
        assert!(pair_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(pair_resp.contains("friend-laptop"));
        assert!(pair_resp.contains("\"token\":\"ard_"));
        assert!(!pair_resp.contains("token_sha256"));

        let cron_body = r#"{"name":"ping","schedule":"every:60","prompt":"hi"}"#;
        let cron_req = format!(
            "POST /api/cron/create HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer api-key\r\nContent-Length: {}\r\n\r\n{cron_body}",
            cron_body.len()
        );
        let cron_resp = send_raw(addr, &cron_req);
        assert!(cron_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(cron_resp.contains("\"name\":\"ping\""));

        let bad_sess = send_raw(
            addr,
            "GET /api/sessions/../config.yaml HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer api-key\r\n\r\n",
        );
        assert!(bad_sess.starts_with("HTTP/1.1 404 Not Found"));

        let unauth_doc = send_raw(addr, "GET /api/doctor HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(unauth_doc.starts_with("HTTP/1.1 401 Unauthorized"));

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn extract_conversation_preserves_prior_turns() {
        let body = json!({
            "messages": [
                { "role": "user", "content": "first question" },
                { "role": "assistant", "content": "first answer" },
                { "role": "user", "content": [{ "type": "text", "text": "follow up" }] }
            ]
        });
        let (history, prompt, images) = extract_conversation(&body).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, "user");
        assert_eq!(history[0].content, "first question");
        assert_eq!(history[1].role, "assistant");
        assert_eq!(history[1].content, "first answer");
        assert_eq!(prompt, "follow up");
        assert!(images.is_empty());
    }

    #[test]
    fn extract_conversation_parses_multimodal_image_url_parts() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBORw0KGgo=" } }
                ]
            }]
        });
        let (history, prompt, images) = extract_conversation(&body).unwrap();
        assert!(history.is_empty());
        assert!(prompt.contains("image"));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime, "image/png");
        assert_eq!(images[0].b64, "iVBORw0KGgo=");
    }

    #[test]
    fn api_git_and_models_require_auth() {
        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-gm-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        let cfg = Arc::new(cfg);
        let key = Arc::new("gm".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::new(AtomicBool::new(false)),
                );
            }
        });

        let g = send_raw(addr, "GET /api/git HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(g.starts_with("HTTP/1.1 401 Unauthorized"));
        let m = send_raw(addr, "GET /api/models HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(m.starts_with("HTTP/1.1 401 Unauthorized"));

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn api_learn_pin_and_compact_work() {
        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-learn-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        let cfg = Arc::new(cfg);
        let key = Arc::new("lk".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..7 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::new(AtomicBool::new(false)),
                );
            }
        });

        let pin_body = r#"{"note":"ship it"}"#;
        let pin_req = format!(
            "POST /api/learn/pin HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer lk\r\nContent-Length: {}\r\n\r\n{pin_body}",
            pin_body.len()
        );
        let pin_resp = send_raw(addr, &pin_req);
        assert!(pin_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(pin_resp.contains("\"seq\":1"));

        let cmp_resp = send_raw(
            addr,
            "POST /api/learn/compact HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer lk\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(cmp_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(cmp_resp.contains("\"seq\":1"));

        let status_resp = send_raw(
            addr,
            "GET /api/learn/status HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer lk\r\n\r\n",
        );
        assert!(status_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(status_resp.contains("\"ok\":true"));

        let why_resp = send_raw(
            addr,
            "GET /api/learn/why/demo-skill HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer lk\r\n\r\n",
        );
        assert!(why_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(why_resp.contains("demo-skill"));

        let report_resp = send_raw(
            addr,
            "GET /api/learn/report HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer lk\r\n\r\n",
        );
        assert!(report_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(report_resp.contains("Ariadne Learn Report"));

        let export_resp = send_raw(
            addr,
            "GET /api/learn/export HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer lk\r\n\r\n",
        );
        assert!(export_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(export_resp.contains("\"jsonl\""));

        let forget_body = r#"{"skill":"demo-skill"}"#;
        let forget_req = format!(
            "POST /api/learn/forget HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer lk\r\nContent-Length: {}\r\n\r\n{forget_body}",
            forget_body.len()
        );
        let forget_resp = send_raw(addr, &forget_req);
        assert!(forget_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(forget_resp.contains("forgot 'demo-skill'"));

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn api_skills_route_and_view_work() {
        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-skill-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        let sdir = home.skills().join("ops-demo");
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(
            sdir.join("SKILL.md"),
            "---\nname: ops-demo\ndescription: Demo ops\ntriggers: [check pods]\n---\nHello ops!\n",
        )
        .unwrap();

        let cfg = Arc::new(cfg);
        let key = Arc::new("sk".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::new(AtomicBool::new(false)),
                );
            }
        });

        let rbody = r#"{"prompt":"please check pods","limit":3}"#;
        let rreq = format!(
            "POST /api/skills/route HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer sk\r\nContent-Length: {}\r\n\r\n{rbody}",
            rbody.len()
        );
        let rresp = send_raw(addr, &rreq);
        assert!(rresp.starts_with("HTTP/1.1 200 OK"));
        assert!(rresp.contains("ops-demo"));

        let vresp = send_raw(
            addr,
            "GET /api/skills/view/ops-demo HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer sk\r\n\r\n",
        );
        assert!(vresp.starts_with("HTTP/1.1 200 OK"));
        assert!(vresp.contains("Hello ops!"));

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn replay_headers_and_desktop_snapshot_guard_work() {
        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-replay-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        let cfg = Arc::new(cfg);
        let key = Arc::new("rk".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..5 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::new(AtomicBool::new(false)),
                );
            }
        });

        let now = now_unix();
        let ok = send_raw(
            addr,
            &format!(
                "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer rk\r\nX-Ariadne-Timestamp: {now}\r\nX-Ariadne-Nonce: n-fresh-1\r\n\r\n"
            ),
        );
        assert!(ok.starts_with("HTTP/1.1 200 OK"));

        let replay = send_raw(
            addr,
            &format!(
                "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer rk\r\nX-Ariadne-Timestamp: {now}\r\nX-Ariadne-Nonce: n-fresh-1\r\n\r\n"
            ),
        );
        assert!(replay.starts_with("HTTP/1.1 401 Unauthorized"));

        let stale = send_raw(
            addr,
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer rk\r\nX-Ariadne-Timestamp: 1000\r\nX-Ariadne-Nonce: n-fresh-2\r\n\r\n",
        );
        assert!(stale.starts_with("HTTP/1.1 401 Unauthorized"));

        let desk_unauth = send_raw(
            addr,
            "GET /api/desktop/snapshot HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(desk_unauth.starts_with("HTTP/1.1 401 Unauthorized"));

        let desk_off = send_raw(
            addr,
            "GET /api/desktop/snapshot HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer rk\r\n\r\n",
        );
        assert!(desk_off.starts_with("HTTP/1.1 400 Bad Request"));

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn spawn_serve_background_binds_and_serves_health() {
        assert_eq!(resolve_web_bind(None), "127.0.0.1:8090");
        assert_eq!(resolve_web_bind(Some("8095")), "127.0.0.1:8095");
        assert_eq!(resolve_web_bind(Some("0.0.0.0:9001")), "0.0.0.0:9001");
        assert_eq!(browser_url_for("0.0.0.0:8090"), "http://127.0.0.1:8090/");

        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-bg-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = AriadneHome::new(&home_dir);

        let url = spawn_serve_background(home, cfg, "127.0.0.1:0", String::new()).unwrap();
        let addr_str = url.trim_start_matches("http://").trim_end_matches('/');
        let addr: std::net::SocketAddr = addr_str.parse().unwrap();
        let resp = send_raw(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("\"status\":\"ok\""));
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn api_providers_crud_masks_keys_and_switches_active() {
        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-providers-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        let cfg = Arc::new(cfg);
        let key = Arc::new("tok".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..5 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::new(AtomicBool::new(false)),
                );
            }
        });

        let add_body = r#"{"name":"openrouter","base_url":"https://openrouter.ai/api/v1","api_key":"sk-or-secret1234","model":"qwen/qwen3-coder:free"}"#;
        let added = send_raw(
            addr,
            &format!(
                "POST /api/providers HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{add_body}",
                add_body.len()
            ),
        );
        assert!(added.starts_with("HTTP/1.1 200 OK"), "{added}");
        assert!(!added.contains("sk-or-secret1234"), "key leaked: {added}");
        assert!(added.contains("\"active\":\"openrouter\""), "{added}");

        let list = send_raw(
            addr,
            "GET /api/providers HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok\r\n\r\n",
        );
        assert!(list.starts_with("HTTP/1.1 200 OK"), "{list}");
        assert!(list.contains("sk…1234"), "{list}");
        assert!(!list.contains("sk-or-secret1234"), "key leaked: {list}");

        let use_def = r#"{"name":"default"}"#;
        let switched = send_raw(
            addr,
            &format!(
                "POST /api/providers/use HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{use_def}",
                use_def.len()
            ),
        );
        assert!(switched.starts_with("HTTP/1.1 200 OK"), "{switched}");
        assert!(switched.contains("\"active\":null"), "{switched}");

        let use_or = r#"{"name":"openrouter"}"#;
        let switched2 = send_raw(
            addr,
            &format!(
                "POST /api/providers/use HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{use_or}",
                use_or.len()
            ),
        );
        assert!(switched2.starts_with("HTTP/1.1 200 OK"), "{switched2}");
        assert!(switched2.contains("\"active\":\"openrouter\""), "{switched2}");

        let rm = r#"{"name":"openrouter"}"#;
        let removed = send_raw(
            addr,
            &format!(
                "POST /api/providers/remove HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{rm}",
                rm.len()
            ),
        );
        assert!(removed.starts_with("HTTP/1.1 200 OK"), "{removed}");

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn streaming_chat_emits_sse_error_event_on_upstream_failure() {
        let mock_llm = TcpListener::bind("127.0.0.1:0").unwrap();
        let llm_addr = mock_llm.local_addr().unwrap();
        let llm_srv = thread::spawn(move || {
            let _ = mock_llm.set_nonblocking(false);
            for _ in 0..8 {
                let Ok((mut s, _)) = mock_llm.accept() else { break };
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut need_total: Option<usize> = None;
                while let Ok(n) = s.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if need_total.is_none()
                        && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let head = String::from_utf8_lossy(&req_buf[..pos]);
                        let cl = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim().eq_ignore_ascii_case("content-length").then_some(v.trim())
                            })
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(0);
                        need_total = Some(pos + 4 + cl);
                    }
                    if need_total.is_some_and(|t| req_buf.len() >= t) {
                        break;
                    }
                }
                let head_line = String::from_utf8_lossy(&req_buf)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                if head_line.contains("/chat/completions") {
                    let err_body = r#"{"error":{"message":"No local model is loaded in PocketPal","type":"server_error","code":"no_model"}}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                    break;
                } else {
                    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _ = s.flush();
                }
            }
        });

        let mut cfg = Config::default();
        cfg.model.base_url = format!("http://{llm_addr}/v1");
        cfg.model.name = "test-model".to_owned();
        cfg.agent.retry.attempts = 1;
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;

        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-sse-err-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        let cfg = Arc::new(cfg);
        let key = Arc::new("tok".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            handle_conn(
                s,
                home,
                cfg,
                key,
                devices,
                nonces,
                logbook,
                Arc::new(AtomicBool::new(false)),
            );
        });

        let req_body = r#"{"model":"test-model","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        let resp = send_raw(
            addr,
            &format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{req_body}",
                req_body.len()
            ),
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert!(resp.contains("\"type\":\"error\""), "missing SSE error event: {resp}");
        assert!(
            resp.contains("No local model is loaded in PocketPal"),
            "missing upstream error message: {resp}"
        );

        server.join().unwrap();
        llm_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn non_loopback_bind_requires_auth_and_scopes_and_busy_409_work() {
        assert!(is_loopback_bind("127.0.0.1:8090"));
        assert!(is_loopback_bind("localhost:8090"));
        assert!(is_loopback_bind("[::1]:8090"));
        assert!(!is_loopback_bind("0.0.0.0:8090"));
        assert!(!is_loopback_bind("192.168.1.8:8090"));

        let mut cfg = Config::default();
        cfg.memory.mazemaker_url.clear();
        cfg.desktop.enabled = false;
        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-serve-scopes-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home_dir);
        let home = Arc::new(AriadneHome::new(&home_dir));
        assert_eq!(run_serve(&home, &cfg, "0.0.0.0:8090", "", false, false), 1);

        let cfg = Arc::new(cfg);
        let key = Arc::new("admin-key".to_owned());
        let devices = Arc::new(DeviceStore::new(home.gateway()));
        let (_, chat_tok) = devices
            .pair_with_scopes("chat-only", vec!["chat".to_owned()])
            .unwrap();
        let nonces = Arc::new(NonceCache::new());
        let logbook = Arc::new(Logbook::for_config(&home.logs(), &cfg.logging));
        let busy = Arc::new(AtomicBool::new(true));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (s, _) = listener.accept().unwrap();
                handle_conn(
                    s,
                    Arc::clone(&home),
                    Arc::clone(&cfg),
                    Arc::clone(&key),
                    Arc::clone(&devices),
                    Arc::clone(&nonces),
                    Arc::clone(&logbook),
                    Arc::clone(&busy),
                );
            }
        });

        // Chat-scoped token can read /health/detailed (sees busy: true).
        let det = send_raw(
            addr,
            &format!(
                "GET /health/detailed HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {chat_tok}\r\n\r\n"
            ),
        );
        assert!(det.starts_with("HTTP/1.1 200 OK"), "{det}");
        assert!(det.contains("\"busy\":true"), "{det}");

        // Chat-scoped token cannot hit admin-scoped /api/overview.
        let denied = send_raw(
            addr,
            &format!(
                "GET /api/overview HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {chat_tok}\r\n\r\n"
            ),
        );
        assert!(denied.starts_with("HTTP/1.1 403 Forbidden"), "{denied}");
        assert!(denied.contains("insufficient_scope"), "{denied}");

        // Concurrent /v1/chat/completions while busy returns 409 Conflict.
        let body = r#"{"messages":[{"role":"user","content":"hi"}]}"#;
        let conflict = send_raw(
            addr,
            &format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {chat_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(conflict.starts_with("HTTP/1.1 409 Conflict"), "{conflict}");
        assert!(conflict.contains("\"type\":\"busy\""), "{conflict}");

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&home_dir);
    }
}
