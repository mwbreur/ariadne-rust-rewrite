//! OpenAI-compatible `/v1/chat/completions` streaming client.
//!
//! Retry rule (from upstream Ariadne): re-send only while nothing has been
//! handed to the caller yet — refused/failed connects, 408/429/5xx, or a stream
//! that died before its first token. `Retry-After` is honoured up to a cap, and
//! the whole ladder is bounded by a wall-clock budget.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ariadne_core::{Message, RetryConfig, ToolCall};
use reqwest::header::{ACCEPT, CONTENT_TYPE, RETRY_AFTER};
use serde_json::{Value, json};
use thiserror::Error;

use crate::sse::{CallMetrics, StreamAccumulator, StreamDelta, error_text};

#[derive(Debug, Clone, PartialEq)]
pub enum LlmEvent {
    Content(String),
    Reasoning(String),
    ToolCallStarted { index: usize, name: String },
    Retry { attempt: usize, wait_ms: u64, reason: String },
    Metrics(CallMetrics),
}

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("transport error: {0}")]
    Transport(String),
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("stream error: {0}")]
    Stream(String),
    #[error("interrupted")]
    Interrupted { partial: Box<Message> },
    #[error("invalid configuration: {0}")]
    Config(String),
}

/// One chat-completions backend. `Send` so the agent can live on a worker thread.
pub trait LlmClient: Send {
    fn chat(
        &self,
        messages: &[Message],
        tools: &[Value],
        interrupt: &AtomicBool,
        on_event: &mut dyn FnMut(LlmEvent),
    ) -> Result<Message, LlmError>;

    fn model(&self) -> &str;

    fn set_model(&mut self, _model: String) {}

    fn set_reasoning_effort(&mut self, _effort: String) {}
}

/// Normalize a model name or GGUF path for display.
///
/// Strips directory prefixes and a trailing `.gguf` suffix only when `raw`
/// looks like a local filesystem path, leaving slugs like
/// `qwen/qwen3-coder:free` intact.
pub fn clean_model_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let looks_like_path = trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.to_ascii_lowercase().ends_with(".gguf");
    if !looks_like_path {
        return trimmed.to_owned();
    }
    let file = trimmed
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(trimmed);
    if file.len() > 5 && file[file.len() - 5..].eq_ignore_ascii_case(".gguf") {
        file[..file.len() - 5].to_owned()
    } else {
        file.to_owned()
    }
}

/// Capabilities probed from llama.cpp / compatible `<root>/props`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerProps {
    pub n_ctx: Option<u64>,
    pub vision: Option<bool>,
    pub total_slots: Option<u64>,
    pub model_name: Option<String>,
}

pub fn parse_server_props(text: &str) -> Option<ServerProps> {
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let is_router = v.get("role").and_then(Value::as_str) == Some("router");
    let n_ctx = v
        .pointer("/default_generation_settings/n_ctx")
        .or_else(|| v.get("n_ctx"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let vision = v
        .pointer("/modalities/vision")
        .or_else(|| v.get("vision"))
        .and_then(Value::as_bool);
    let total_slots = v.get("total_slots").and_then(Value::as_u64);
    let model_name = if is_router {
        None
    } else {
        v.get("model_alias")
            .or_else(|| v.get("model_path"))
            .and_then(Value::as_str)
            .map(clean_model_display_name)
            .filter(|s| !s.is_empty())
    };
    if n_ctx.is_none() && vision.is_none() && total_slots.is_none() && model_name.is_none() {
        return None;
    }
    Some(ServerProps {
        n_ctx,
        vision,
        total_slots,
        model_name,
    })
}

/// Probe `<root>/props` (stripping a trailing `/v1`). Returns `None` if unsupported.
pub fn probe_server_props(
    base_url: &str,
    api_key: &str,
    timeout: Duration,
) -> Option<ServerProps> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
        .ok()?;
    let trimmed = base_url.trim().trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed).trim_end_matches('/');
    let url = format!("{root}/props");
    let mut req = client.get(&url);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = req.send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    parse_server_props(&resp.text().ok()?)
}

fn has_ctl(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn apply_request_options(
    body: &mut Value,
    reasoning_effort: &str,
    extra: &serde_json::Map<String, Value>,
) {
    if let Some(obj) = body.as_object_mut() {
        for (k, v) in extra {
            if matches!(k.as_str(), "model" | "messages" | "stream") {
                continue;
            }
            obj.insert(k.clone(), v.clone());
        }
        let eff = reasoning_effort.trim();
        if !eff.is_empty() {
            obj.insert("reasoning_effort".to_owned(), json!(eff));
        }
    }
}

pub fn build_request_body(model: &str, messages: &[Message], tools: &[Value]) -> Value {
    let msgs: Vec<Value> = messages.iter().map(Message::to_wire_json).collect();
    let mut body = json!({
        "model": model,
        "messages": msgs,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }
    body
}

/// Probe `<base_url>/models` with a bounded timeout and return the HTTP status code.
pub fn probe_models_endpoint(
    base_url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<u16, String> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
        .map_err(|e| format!("client error: {e}"))?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = client.get(&url);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = req.send().map_err(|e| e.to_string())?;
    Ok(resp.status().as_u16())
}

/// Fetch model IDs from `<base_url>/models` (`data[].id`).
pub fn fetch_models_list(
    base_url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
        .map_err(|e| format!("client error: {e}"))?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = client.get(&url);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = req.send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let v: Value = serde_json::from_str(&resp.text().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let ids = v
        .get("data")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(ids)
}

/// Parse a model's context length from a `<base_url>/models` JSON response.
///
/// Checks standard OpenAI/vLLM/OpenRouter/llama.cpp metadata fields, and falls
/// back to `status.args` (`--ctx-size N` / `-c N`) for `llama-server` router
/// mode entries.
pub fn parse_model_context_length(text: &str, model: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let arr = v.get("data")?.as_array()?;
    let entry = arr
        .iter()
        .find(|m| !model.is_empty() && m.get("id").and_then(Value::as_str) == Some(model))
        .or_else(|| arr.first())?;
    if let Some(n) = entry
        .get("max_model_len")
        .or_else(|| entry.get("context_length"))
        .or_else(|| entry.get("max_context_length"))
        .or_else(|| entry.pointer("/meta/n_ctx"))
        .or_else(|| entry.pointer("/limit/context"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
    {
        return Some(n);
    }
    let args = entry.pointer("/status/args")?.as_array()?;
    let mut i = 0usize;
    while i < args.len() {
        let Some(a) = args[i].as_str() else {
            i += 1;
            continue;
        };
        if (a == "--ctx-size" || a == "-c")
            && let Some(val) = args.get(i + 1).and_then(Value::as_str)
            && let Ok(n) = val.parse::<u64>()
            && n > 0
        {
            return Some(n);
        }
        if let Some(rest) = a
            .strip_prefix("--ctx-size=")
            .or_else(|| a.strip_prefix("-c="))
            && let Ok(n) = rest.parse::<u64>()
            && n > 0
        {
            return Some(n);
        }
        i += 1;
    }
    None
}

/// Read the active model's context length (`max_model_len`, `context_length`,
/// `meta.n_ctx`, or router `status.args --ctx-size`) from `<base_url>/models`.
pub fn fetch_model_context_length(
    base_url: &str,
    api_key: &str,
    model: &str,
    timeout: Duration,
) -> Option<u64> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
        .ok()?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = client.get(&url);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = req.send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    parse_model_context_length(&resp.text().ok()?, model)
}

/// 408, 429 and 5xx (except 501 Not Implemented) are worth one more send.
pub fn is_retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || ((500..600).contains(&status) && status != 501)
}

/// `Retry-After` in seconds (integer or decimal) → milliseconds.
pub fn parse_retry_after(raw: Option<&str>) -> Option<u64> {
    let v = raw?.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(secs.saturating_mul(1000));
    }
    v.parse::<f64>()
        .ok()
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(|f| (f * 1000.0) as u64)
}

/// Parse a non-streaming completion (servers that ignore `stream: true`).
pub fn parse_completion(text: &str) -> Result<Message, LlmError> {
    let v: Value = serde_json::from_str(text)
        .map_err(|e| LlmError::Stream(format!("invalid JSON completion: {e}")))?;
    if let Some(err) = v.get("error")
        && !err.is_null()
    {
        return Err(LlmError::Stream(error_text(err)));
    }
    let msg = v
        .pointer("/choices/0/message")
        .ok_or_else(|| LlmError::Stream("completion has no choices[0].message".to_owned()))?;
    let mut m = Message::assistant(msg.get("content").and_then(Value::as_str).unwrap_or(""));
    if let Some(r) = msg
        .get("reasoning_content")
        .or_else(|| msg.get("reasoning"))
        .and_then(Value::as_str)
        && !r.is_empty()
    {
        m.reasoning = Some(r.to_owned());
    }
    m.finish_reason = v
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for (i, tc) in calls.iter().enumerate() {
            let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let arguments = match tc.pointer("/function/arguments") {
                Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                Some(Value::String(_)) | Some(Value::Null) | None => "{}".to_owned(),
                Some(other) => other.to_string(),
            };
            let id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map_or_else(|| format!("call_{i}"), str::to_owned);
            m.tool_calls.push(ToolCall { id, name: name.to_owned(), arguments });
        }
    }
    Ok(m)
}

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &s[..cut])
}

fn interrupted_empty() -> LlmError {
    LlmError::Interrupted { partial: Box::new(Message::assistant("")) }
}

fn map_delta(d: StreamDelta) -> LlmEvent {
    match d {
        StreamDelta::Content(s) => LlmEvent::Content(s),
        StreamDelta::Reasoning(s) => LlmEvent::Reasoning(s),
        StreamDelta::ToolCallStarted { index, name } => LlmEvent::ToolCallStarted { index, name },
    }
}

pub struct OpenAiClient {
    http: reqwest::blocking::Client,
    base_url: String,
    model: String,
    api_key: String,
    retry: RetryConfig,
    reasoning_effort: String,
    referer: String,
    app_title: String,
    extra: serde_json::Map<String, Value>,
}

impl OpenAiClient {
    pub fn new(base_url: &str, model: &str, api_key: &str, retry: RetryConfig) -> Result<Self, LlmError> {
        let base_url = base_url.trim();
        if base_url.is_empty() {
            return Err(LlmError::Config(
                "model.base_url is empty — set it in config.yaml or pass --base-url \
                 http://127.0.0.1:8080/v1 (copy-paste configs: docs/SETUP.md); \
                 'ariadne doctor' checks the connection"
                    .to_owned(),
            ));
        }
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Err(LlmError::Config(format!(
                "model.base_url '{base_url}' is not an http(s) URL — expected e.g. \
                 http://127.0.0.1:8080/v1 (check config.yaml or --base-url; \
                 'ariadne doctor' checks the connection)"
            )));
        }
        if api_key.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(LlmError::Config("api_key contains control characters".to_owned()));
        }
        let http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(None::<Duration>) // streams may legitimately run for minutes
            .user_agent(concat!("ariadne-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| LlmError::Config(format!("HTTP client: {e}")))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(), // already trimmed above
            model: model.to_owned(),
            api_key: api_key.to_owned(),
            retry,
            reasoning_effort: String::new(),
            referer: String::new(),
            app_title: String::new(),
            extra: serde_json::Map::new(),
        })
    }

    pub fn with_request_options(
        mut self,
        reasoning_effort: String,
        referer: String,
        app_title: String,
        extra: serde_json::Map<String, Value>,
    ) -> Self {
        self.reasoning_effort = reasoning_effort;
        self.referer = referer;
        self.app_title = app_title;
        self.extra = extra;
        self
    }

    pub fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    fn backoff(&self, attempt: usize) -> Duration {
        let exp = (attempt.saturating_sub(1)).min(6) as u32;
        let ms = 500u64.saturating_mul(1u64 << exp);
        Duration::from_millis(ms.min(self.retry.retry_after_cap_ms.max(1)))
    }

    fn may_retry(&self, attempt: usize, attempts: usize, started: Instant, wait: Duration) -> bool {
        attempt < attempts && started.elapsed() + wait <= Duration::from_millis(self.retry.budget_ms)
    }

    fn pause(
        &self,
        attempt: usize,
        wait: Duration,
        reason: String,
        interrupt: &AtomicBool,
        on_event: &mut dyn FnMut(LlmEvent),
    ) -> Result<(), LlmError> {
        on_event(LlmEvent::Retry { attempt, wait_ms: wait.as_millis() as u64, reason });
        let deadline = Instant::now() + wait;
        loop {
            if interrupt.load(Ordering::Relaxed) {
                return Err(interrupted_empty());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            thread::sleep(left.min(Duration::from_millis(50)));
        }
    }
}

impl LlmClient for OpenAiClient {
    fn model(&self) -> &str {
        &self.model
    }

    fn set_model(&mut self, model: String) {
        self.model = model;
    }

    fn set_reasoning_effort(&mut self, effort: String) {
        self.reasoning_effort = effort;
    }

    fn chat(
        &self,
        messages: &[Message],
        tools: &[Value],
        interrupt: &AtomicBool,
        on_event: &mut dyn FnMut(LlmEvent),
    ) -> Result<Message, LlmError> {
        let mut body_val = build_request_body(&self.model, messages, tools);
        apply_request_options(&mut body_val, &self.reasoning_effort, &self.extra);
        let body = serde_json::to_vec(&body_val)
            .map_err(|e| LlmError::Config(e.to_string()))?;
        let attempts = self.retry.attempts.max(1);
        let started = Instant::now();
        let mut attempt = 0usize;
        let mut retry_after_spent_ms = 0u64;

        'attempts: loop {
            attempt += 1;
            if interrupt.load(Ordering::Relaxed) {
                return Err(interrupted_empty());
            }

            let mut req = self
                .http
                .post(self.endpoint())
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "text/event-stream, application/json")
                .body(body.clone());
            if !self.api_key.is_empty() {
                req = req.bearer_auth(&self.api_key);
            }
            if !self.referer.is_empty() && !has_ctl(&self.referer) {
                req = req.header("HTTP-Referer", &self.referer);
            }
            if !self.app_title.is_empty() && !has_ctl(&self.app_title) {
                req = req.header("X-Title", &self.app_title);
            }
            let call_t0 = Instant::now();

            let (send_tx, send_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = send_tx.send(req.send());
            });
            let resp = loop {
                if interrupt.load(Ordering::Relaxed) {
                    return Err(interrupted_empty());
                }
                match send_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(Ok(r)) => break r,
                    Ok(Err(e)) => {
                        let wait = self.backoff(attempt);
                        let reason = if e.is_connect() {
                            "connection failed"
                        } else if e.is_timeout() {
                            "timed out"
                        } else {
                            "transport error"
                        };
                        if (e.is_connect() || e.is_timeout()) && self.may_retry(attempt, attempts, started, wait) {
                            self.pause(attempt, wait, format!("{reason}: {e}"), interrupt, on_event)?;
                            continue 'attempts;
                        }
                        return Err(LlmError::Transport(format!("{reason} ({}): {e}", self.endpoint())));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(LlmError::Transport(format!(
                            "transport error ({}): request thread exited",
                            self.endpoint()
                        )));
                    }
                }
            };

            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                let retry_after = parse_retry_after(resp.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()));
                let text = resp.text().unwrap_or_default();
                let wait_ms = retry_after
                    .map(|ms| ms.min(self.retry.retry_after_cap_ms))
                    .unwrap_or_else(|| self.backoff(attempt).as_millis() as u64);
                let wait = Duration::from_millis(wait_ms);
                let allowed = if retry_after.is_some() && self.retry.retry_after_total_ms > 0 {
                    attempt < attempts
                        && retry_after_spent_ms.saturating_add(wait_ms)
                            <= self.retry.retry_after_total_ms
                } else {
                    self.may_retry(attempt, attempts, started, wait)
                };
                if is_retryable_status(status) && allowed {
                    if retry_after.is_some() {
                        retry_after_spent_ms = retry_after_spent_ms.saturating_add(wait_ms);
                    }
                    self.pause(attempt, wait, format!("HTTP {status}"), interrupt, on_event)?;
                    continue;
                }
                return Err(LlmError::Http { status, body: clip(&text, 4000) });
            }

            let is_json = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("application/json"));
            if is_json {
                let text = resp.text().map_err(|e| LlmError::Transport(e.to_string()))?;
                let mut metrics = CallMetrics::default();
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    metrics.fold_json(&v);
                }
                metrics.latency_ms = call_t0.elapsed().as_millis() as u64;
                let m = parse_completion(&text)?;
                if let Some(r) = &m.reasoning {
                    on_event(LlmEvent::Reasoning(r.clone()));
                }
                if !m.content.is_empty() {
                    on_event(LlmEvent::Content(m.content.clone()));
                }
                if metrics.completion_tokens == 0 && (!m.content.is_empty() || m.reasoning.is_some()) {
                    let est = m.content.len() + m.reasoning.as_ref().map_or(0, String::len);
                    metrics.completion_tokens = (est / 4).max(1) as u64;
                }
                if metrics.gen_tps == 0.0 && metrics.latency_ms > 0 && metrics.completion_tokens > 0 {
                    metrics.gen_tps = (metrics.completion_tokens as f64) * 1000.0 / (metrics.latency_ms as f64);
                }
                on_event(LlmEvent::Metrics(metrics));
                return Ok(m);
            }

            let mut acc = StreamAccumulator::new();
            let mut cut: Option<String> = None;
            let mut first_tok_at: Option<Instant> = None;
            let (line_tx, line_rx) = std::sync::mpsc::channel::<Result<String, String>>();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(resp);
                loop {
                    let mut buf = String::new();
                    match reader.read_line(&mut buf) {
                        Ok(0) => break,
                        Ok(_) => {
                            if line_tx.send(Ok(buf)).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = line_tx.send(Err(e.to_string()));
                            break;
                        }
                    }
                }
            });
            let mut last_activity = Instant::now();
            loop {
                if interrupt.load(Ordering::Relaxed) {
                    return Err(LlmError::Interrupted { partial: Box::new(acc.into_message()) });
                }
                match line_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(Ok(line)) => {
                        last_activity = Instant::now();
                        for d in acc.feed_line(&line) {
                            if first_tok_at.is_none() {
                                first_tok_at = Some(Instant::now());
                            }
                            on_event(map_delta(d));
                        }
                        if acc.is_done() {
                            break;
                        }
                    }
                    Ok(Err(e)) => {
                        cut = Some(e);
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if self.retry.stall_timeout_ms > 0
                            && last_activity.elapsed()
                                >= Duration::from_millis(self.retry.stall_timeout_ms)
                        {
                            cut = Some(format!(
                                "stream stalled after {}ms without data",
                                self.retry.stall_timeout_ms
                            ));
                            break;
                        }
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }

            if let Some(err) = acc.error().map(str::to_owned) {
                let wait = self.backoff(attempt);
                if !acc.emitted() && self.may_retry(attempt, attempts, started, wait) {
                    self.pause(attempt, wait, format!("provider error before first token: {err}"), interrupt, on_event)?;
                    continue;
                }
                return Err(LlmError::Stream(err));
            }
            if !acc.is_complete() && !acc.emitted() {
                let why = cut.unwrap_or_else(|| "stream ended before any token".to_owned());
                let wait = self.backoff(attempt);
                if self.may_retry(attempt, attempts, started, wait) {
                    self.pause(attempt, wait, why, interrupt, on_event)?;
                    continue;
                }
                return Err(LlmError::Stream(why));
            }
            // A stream cut after words were handed out keeps those words.
            let mut metrics = acc.metrics();
            let elapsed_ms = call_t0.elapsed().as_millis() as u64;
            metrics.latency_ms = elapsed_ms;
            let incomplete = !acc.is_complete();
            let mut msg = acc.into_message();
            if incomplete && msg.finish_reason.is_none() {
                msg.finish_reason = Some("wire_cut".to_owned());
            }
            if metrics.completion_tokens == 0 && (!msg.content.is_empty() || msg.reasoning.is_some()) {
                let est = msg.content.len() + msg.reasoning.as_ref().map_or(0, String::len);
                metrics.completion_tokens = (est / 4).max(1) as u64;
            }
            if metrics.gen_tps == 0.0 && metrics.completion_tokens > 0 {
                let gen_ms = first_tok_at
                    .map(|t| t.elapsed().as_secs_f64() * 1000.0)
                    .unwrap_or(elapsed_ms as f64);
                if gen_ms > 1.0 {
                    metrics.gen_tps = (metrics.completion_tokens as f64) * 1000.0 / gen_ms;
                }
            }
            if metrics.pp_tps == 0.0
                && metrics.prompt_tokens > 0
                && let Some(t1) = first_tok_at
            {
                let ttft_ms = t1.duration_since(call_t0).as_secs_f64() * 1000.0;
                if ttft_ms > 1.0 {
                    let uncached = metrics.prompt_tokens.saturating_sub(metrics.cached_tokens).max(1);
                    metrics.pp_tps = (uncached as f64) * 1000.0 / ttft_ms;
                }
            }
            on_event(LlmEvent::Metrics(metrics));
            return Ok(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread::JoinHandle;

    use super::*;

    fn read_http_request(s: &mut TcpStream) -> String {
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

    /// Serves one canned HTTP response per connection; returns the request bodies.
    fn fake_server(responses: Vec<String>) -> (String, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let mut bodies = Vec::new();
            for resp in responses {
                let (mut s, _) = listener.accept().unwrap();
                bodies.push(read_http_request(&mut s));
                s.write_all(resp.as_bytes()).unwrap();
                let _ = s.flush();
            }
            bodies
        });
        (format!("http://{addr}/v1"), handle)
    }

    fn sse(chunks: &[&str]) -> String {
        let mut body = String::new();
        for c in chunks {
            body.push_str("data: ");
            body.push_str(c);
            body.push_str("\n\n");
        }
        body.push_str("data: [DONE]\n\n");
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}")
    }

    fn retry_fast() -> RetryConfig {
        RetryConfig {
            attempts: 3,
            budget_ms: 10_000,
            retry_after_cap_ms: 1_000,
            retry_after_total_ms: 5_000,
            ..RetryConfig::default()
        }
    }

    #[test]
    fn helpers_classify_statuses_and_retry_after() {
        assert!(is_retryable_status(429) && is_retryable_status(503) && is_retryable_status(408));
        assert!(!is_retryable_status(400) && !is_retryable_status(501) && !is_retryable_status(401));
        assert_eq!(parse_retry_after(Some("2")), Some(2000));
        assert_eq!(parse_retry_after(Some("0.5")), Some(500));
        assert_eq!(parse_retry_after(Some("Wed, 21 Oct 2026")), None);

        let body = build_request_body("m", &[Message::user("hi")], &[json!({"type":"function"})]);
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "user");
        assert!(body["tools"].is_array());
    }

    #[test]
    fn parses_non_streaming_completion_with_tool_calls() {
        let m = parse_completion(
            r#"{"choices":[{"message":{"content":"","tool_calls":[{"id":"c1","function":{"name":"read_file","arguments":{"path":"a"}}}]},"finish_reason":"tool_calls"}]}"#,
        )
        .unwrap();
        assert_eq!(m.tool_calls[0].name, "read_file");
        assert_eq!(m.tool_calls[0].arguments, r#"{"path":"a"}"#);
        assert!(parse_completion(r#"{"error":{"message":"nope"}}"#).is_err());
    }

    #[test]
    fn retries_429_then_streams_over_real_http() {
        let busy = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy".to_owned();
        let ok = sse(&[
            r#"{"choices":[{"delta":{"content":"Hello "}}]}"#,
            r#"{"choices":[{"delta":{"content":"world"},"finish_reason":"stop"}]}"#,
        ]);
        let (base, server) = fake_server(vec![busy, ok]);

        let client = OpenAiClient::new(&base, "test-model", "sk-test", retry_fast()).unwrap();
        let interrupt = AtomicBool::new(false);
        let mut events = Vec::new();
        let m = client
            .chat(&[Message::user("hi")], &[], &interrupt, &mut |e| events.push(e))
            .unwrap();

        assert_eq!(m.content, "Hello world");
        assert!(matches!(events[0], LlmEvent::Retry { attempt: 1, wait_ms: 0, .. }));
        assert!(events.contains(&LlmEvent::Content("world".to_owned())));

        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 2);
        let sent: Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(sent["model"], "test-model");
        assert_eq!(sent["stream"], true);
    }

    #[test]
    fn window_refusal_is_returned_without_retry() {
        let body = r#"{"error":"the prompt has 9000 tokens, the context holds 8192"}"#;
        let refusal = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (base, server) = fake_server(vec![refusal]);
        let client = OpenAiClient::new(&base, "m", "", retry_fast()).unwrap();
        let err = client
            .chat(&[Message::user("hi")], &[], &AtomicBool::new(false), &mut |_| {})
            .unwrap_err();
        match err {
            LlmError::Http { status, body } => {
                assert_eq!(status, 400);
                assert!(body.contains("context holds 8192"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn rejects_empty_or_non_http_base_url_with_guidance() {
        let empty = OpenAiClient::new("  ", "m", "", retry_fast());
        assert!(matches!(empty, Err(LlmError::Config(m)) if m.contains("model.base_url is empty")));
        let bare = OpenAiClient::new("127.0.0.1:8080/v1", "m", "", retry_fast());
        assert!(matches!(bare, Err(LlmError::Config(m)) if m.contains("not an http(s) URL")));
        // Surrounding whitespace and a trailing slash are copy-paste artefacts.
        let ok = OpenAiClient::new(" http://127.0.0.1:8080/v1/ ", "m", "", retry_fast()).unwrap();
        assert_eq!(ok.endpoint(), "http://127.0.0.1:8080/v1/chat/completions");
    }

    #[test]
    fn rejects_control_characters_in_api_key() {
        assert!(OpenAiClient::new("http://x/v1", "m", "bad\nkey", retry_fast()).is_err());
    }

    #[test]
    fn interrupts_stalled_prefill_promptly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (_s, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_secs(3));
        });
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let flag_bg = std::sync::Arc::clone(&flag);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            flag_bg.store(true, Ordering::SeqCst);
        });
        let client = OpenAiClient::new(&format!("http://{addr}/v1"), "m", "", retry_fast()).unwrap();
        let t0 = Instant::now();
        let err = client
            .chat(&[Message::user("hi")], &[], &flag, &mut |_| {})
            .unwrap_err();
        assert!(matches!(err, LlmError::Interrupted { .. }), "got: {err:?}");
        assert!(t0.elapsed() < Duration::from_millis(1500));
        let _ = server;
    }

    #[test]
    fn parses_server_props_and_applies_request_options() {
        let props = parse_server_props(
            r#"{"default_generation_settings":{"n_ctx":65536},"modalities":{"vision":false},"total_slots":4,"model_alias":"/home/user/models/qwen2.5-0.5b-instruct-q4_k_m.gguf"}"#,
        )
        .unwrap();
        assert_eq!(props.n_ctx, Some(65536));
        assert_eq!(props.vision, Some(false));
        assert_eq!(props.total_slots, Some(4));
        assert_eq!(props.model_name.as_deref(), Some("qwen2.5-0.5b-instruct-q4_k_m"));

        let path_only = parse_server_props(
            r#"{"model_path":"C:\\models\\TinyLlama-1.1B.GGUF"}"#,
        )
        .unwrap();
        assert_eq!(path_only.model_name.as_deref(), Some("TinyLlama-1.1B"));

        assert_eq!(
            clean_model_display_name("/home/michiel/ariadne/models/qwen2.5-0.5b.gguf"),
            "qwen2.5-0.5b"
        );
        assert_eq!(
            clean_model_display_name(r"C:\models\my-model-Q4_K_M.gguf"),
            "my-model-Q4_K_M"
        );
        assert_eq!(
            clean_model_display_name("qwen/qwen3-coder:free"),
            "qwen/qwen3-coder:free"
        );
        assert_eq!(
            clean_model_display_name("cybertiel-coder-35b-a3b"),
            "cybertiel-coder-35b-a3b"
        );
        assert_eq!(clean_model_display_name("   "), "");

        // Router mode `/props` reports role=router, n_ctx=0, model_alias="llama-server".
        assert!(
            parse_server_props(
                r#"{"role":"router","model_alias":"llama-server","model_path":"none","default_generation_settings":{"n_ctx":0}}"#,
            )
            .is_none()
        );

        let router_models = r#"{"data":[
            {"id":"lfm2-350m","status":{"args":["llama-server","--ctx-size","16384"]}},
            {"id":"qwen2.5-0.5b-instruct","status":{"args":["llama-server","--ctx-size","32768"]}}
        ]}"#;
        assert_eq!(
            parse_model_context_length(router_models, "qwen2.5-0.5b-instruct"),
            Some(32768)
        );
        assert_eq!(
            parse_model_context_length(router_models, "lfm2-350m"),
            Some(16384)
        );

        let eq_models = r#"{"data":[{"id":"m","status":{"args":["llama-server","--ctx-size=8192"]}}]}"#;
        assert_eq!(parse_model_context_length(eq_models, "m"), Some(8192));

        let mut body = build_request_body("m", &[Message::user("hi")], &[]);
        let mut extra = serde_json::Map::new();
        extra.insert("model".to_owned(), json!("evil-override"));
        extra.insert("provider".to_owned(), json!({"allow_fallbacks": false}));
        apply_request_options(&mut body, "xhigh", &extra);
        assert_eq!(body["model"], "m");
        assert_eq!(body["reasoning_effort"], "xhigh");
        assert_eq!(body["provider"]["allow_fallbacks"], false);

        let mut off_body = build_request_body("m", &[Message::user("hi")], &[]);
        apply_request_options(&mut off_body, "off", &serde_json::Map::new());
        assert_eq!(off_body["reasoning_effort"], "off");
    }

    #[test]
    fn retries_connect_failure_without_request_thread_exited() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let retry = RetryConfig {
            attempts: 2,
            budget_ms: 5_000,
            retry_after_cap_ms: 1_000,
            retry_after_total_ms: 5_000,
            ..RetryConfig::default()
        };
        let client = OpenAiClient::new(&format!("http://{addr}/v1"), "m", "", retry).unwrap();
        let flag = AtomicBool::new(false);
        let mut retries = 0usize;
        let err = client
            .chat(&[Message::user("hi")], &[], &flag, &mut |ev| {
                if matches!(ev, LlmEvent::Retry { .. }) {
                    retries += 1;
                }
            })
            .unwrap_err();
        assert!(retries >= 1, "expected at least 1 retry event, got {retries}");
        match err {
            LlmError::Transport(msg) => {
                assert!(
                    !msg.contains("request thread exited"),
                    "inner recv loop reused disconnected channel: {msg}"
                );
            }
            other => panic!("expected Transport error, got {other:?}"),
        }
    }

    #[test]
    fn stream_stall_timeout_cuts_hung_stream_and_marks_wire_cut() {
        use std::io::Write;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut req_buf = [0u8; 4096];
                let _ = std::io::Read::read(&mut sock, &mut req_buf);
                let _ = sock.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
                );
                let _ = sock.flush();
                thread::sleep(Duration::from_millis(800));
            }
        });
        let retry = RetryConfig {
            attempts: 1,
            budget_ms: 2_000,
            stall_timeout_ms: 150,
            ..RetryConfig::default()
        };
        let client = OpenAiClient::new(&format!("http://{addr}/v1"), "m", "", retry).unwrap();
        let t0 = Instant::now();
        let msg = client
            .chat(&[Message::user("hi")], &[], &AtomicBool::new(false), &mut |_| {})
            .expect("partial reply should be returned on mid-stream stall");
        assert!(t0.elapsed() < Duration::from_millis(600), "stall took too long");
        assert_eq!(msg.content, "hi");
        assert_eq!(msg.finish_reason.as_deref(), Some("wire_cut"));
        let _ = server.join();
    }

    #[test]
    fn stream_stall_before_first_token_retries_and_errors() {
        use std::io::Write;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept() {
                    let mut req_buf = [0u8; 4096];
                    let _ = std::io::Read::read(&mut sock, &mut req_buf);
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                    );
                    let _ = sock.flush();
                    thread::sleep(Duration::from_millis(500));
                }
            }
        });
        let retry = RetryConfig {
            attempts: 2,
            budget_ms: 2_000,
            stall_timeout_ms: 120,
            ..RetryConfig::default()
        };
        let client = OpenAiClient::new(&format!("http://{addr}/v1"), "m", "", retry).unwrap();
        let mut retries = 0usize;
        let err = client
            .chat(&[Message::user("hi")], &[], &AtomicBool::new(false), &mut |ev| {
                if matches!(ev, LlmEvent::Retry { .. }) {
                    retries += 1;
                }
            })
            .unwrap_err();
        assert!(retries >= 1, "expected retry on stalled pre-token stream");
        assert!(err.to_string().contains("stalled"), "unexpected error: {err}");
        let _ = server.join();
    }
}
