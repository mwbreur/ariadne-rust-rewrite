//! Structured session & step-by-step history index parsed from
//! `<home>/logs/harness.jsonl` (and its rotated `.1` predecessor).
//!
//! Pure read-only parser, bounded memory, resilient to partial or malformed
//! trailing lines while a live harness is still appending.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryField {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryStep {
    pub seq: usize,
    pub turn: usize,
    pub t: f64,
    pub delta_ms: f64,
    pub clock: String,
    pub lvl: String,
    pub cat: String,
    pub ev: String,
    pub headline: String,
    pub ok: bool,
    pub is_error: bool,
    pub is_warn: bool,
    pub ms: f64,
    pub in_tokens: i64,
    pub out_tokens: i64,
    pub cached_tokens: i64,
    pub fields: Vec<HistoryField>,
    pub raw_json: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionHistory {
    pub id: String,
    pub model: String,
    pub start_t: f64,
    pub end_t: f64,
    pub started_at: String,
    pub turns: usize,
    pub llm_calls: usize,
    pub tool_calls: usize,
    pub errors: usize,
    pub delegates: usize,
    pub fabric_events: usize,
    pub in_tokens: i64,
    pub out_tokens: i64,
    pub cached_tokens: i64,
    pub preview: String,
    pub steps: Vec<HistoryStep>,
}

impl SessionHistory {
    pub fn cache_pct(&self) -> Option<u32> {
        if self.in_tokens <= 0 {
            return None;
        }
        let pct = (100.0 * self.cached_tokens as f64) / self.in_tokens as f64;
        Some((pct + 0.5).clamp(0.0, 100.0) as u32)
    }

    pub fn duration_s(&self) -> f64 {
        (self.end_t - self.start_t).max(0.0)
    }
}

#[derive(Debug, Clone)]
pub struct HistoryLoadOptions {
    pub max_sessions: usize,
    pub max_steps_per_session: usize,
    pub include_rotated: bool,
}

impl Default for HistoryLoadOptions {
    fn default() -> Self {
        Self {
            max_sessions: 256,
            max_steps_per_session: 4_000,
            include_rotated: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HistoryIndex {
    pub sessions: Vec<SessionHistory>,
    pub total_lines: usize,
    pub malformed_lines: usize,
    pub source_path: String,
    pub error: Option<String>,
}

/// Convert Unix epoch seconds to `(year, month, day, hour, min, sec)` in UTC.
fn unix_to_utc(ts: i64) -> (i64, u32, u32, u32, u32, u32) {
    let secs_in_day: i64 = 86_400;
    let days = ts.div_euclid(secs_in_day);
    let sod = ts.rem_euclid(secs_in_day);
    let hour = (sod / 3_600) as u32;
    let min = ((sod % 3_600) / 60) as u32;
    let sec = (sod % 60) as u32;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32, hour, min, sec)
}

fn fmt_clock(t: f64) -> String {
    if t <= 0.0 {
        return "--:--:--".to_owned();
    }
    let (_, _, _, h, m, s) = unix_to_utc(t as i64);
    format!("{h:02}:{m:02}:{s:02}")
}

fn fmt_datetime(t: f64) -> String {
    if t <= 0.0 {
        return "unknown".to_owned();
    }
    let (y, mo, d, h, m, s) = unix_to_utc(t as i64);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

fn clip_single_line(s: &str, max_chars: usize) -> String {
    let squashed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (i, ch) in squashed.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn val_to_compact(v: &Value) -> String {
    match v {
        Value::String(s) => clip_single_line(s, 200),
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => clip_single_line(&other.to_string(), 200),
    }
}

fn is_envelope_key(k: &str) -> bool {
    matches!(
        k,
        "t" | "ts" | "pid" | "lvl" | "level" | "cat" | "ev" | "session" | "model" | "ms" | "ok"
            | "in_tokens" | "prompt_tokens" | "out_tokens" | "completion_tokens" | "cached_tokens"
    )
}

fn build_headline(
    cat: &str,
    ev: &str,
    obj: &serde_json::Map<String, Value>,
    in_tok: i64,
    out_tok: i64,
    ms: f64,
) -> String {
    if let Some(p) = obj.get("prompt").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return clip_single_line(p, 96);
    }
    if let Some(g) = obj.get("goal").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return clip_single_line(g, 96);
    }
    if let Some(e) = obj.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return format!("ERR {}", clip_single_line(e, 88));
    }
    if let Some(tool) = obj.get("tool").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        if let Some(args) = obj.get("args").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return format!("{tool} {}", clip_single_line(args, 72));
        }
        if ms > 0.0 {
            return format!("{tool} ({ms:.0}ms)");
        }
        return tool.to_owned();
    }
    if let Some(r) = obj.get("reply").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return clip_single_line(r, 96);
    }
    if cat == "wire" && (in_tok > 0 || out_tok > 0) {
        return format!("in={in_tok} out={out_tok} ({ms:.0}ms)");
    }
    if let Some(msg) = obj.get("msg").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return clip_single_line(msg, 96);
    }
    if ms > 0.0 {
        format!("{cat}/{ev} ({ms:.0}ms)")
    } else {
        format!("{cat}/{ev}")
    }
}

fn ingest_file(
    path: &Path,
    opt: &HistoryLoadOptions,
    sessions: &mut BTreeMap<String, SessionHistory>,
    total_lines: &mut usize,
    malformed_lines: &mut usize,
) -> Result<(), String> {
    let file = File::open(path).map_err(|e| format!("open '{}': {e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut raw_buf = Vec::new();

    loop {
        raw_buf.clear();
        let n = reader
            .read_until(b'\n', &mut raw_buf)
            .map_err(|e| format!("read '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        let line = match std::str::from_utf8(&raw_buf) {
            Ok(s) => s.trim(),
            Err(_) => {
                *total_lines += 1;
                *malformed_lines += 1;
                continue;
            }
        };
        if line.is_empty() {
            continue;
        }
        *total_lines += 1;
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
            *malformed_lines += 1;
            continue;
        };

        let t = obj
            .get("t")
            .or_else(|| obj.get("ts"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let lvl = obj
            .get("lvl")
            .or_else(|| obj.get("level"))
            .and_then(Value::as_str)
            .unwrap_or("info")
            .to_ascii_lowercase();
        let cat = obj
            .get("cat")
            .and_then(Value::as_str)
            .unwrap_or("log")
            .to_owned();
        let ev = obj
            .get("ev")
            .and_then(Value::as_str)
            .unwrap_or("event")
            .to_owned();
        let sid = obj
            .get("session")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| obj.get("pid").and_then(Value::as_i64).map(|p| format!("pid-{p}")))
            .unwrap_or_else(|| "unknown".to_owned());
        let model = obj
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let ms = obj.get("ms").and_then(Value::as_f64).unwrap_or(0.0);
        let ok = obj.get("ok").and_then(Value::as_bool).unwrap_or(true);
        let in_tokens = obj
            .get("in_tokens")
            .or_else(|| obj.get("prompt_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let out_tokens = obj
            .get("out_tokens")
            .or_else(|| obj.get("completion_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let cached_tokens = obj
            .get("cached_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);

        let is_error = lvl == "error"
            || !ok
            || ev.contains("fail")
            || ev.contains("error")
            || obj.contains_key("error");
        let is_warn = lvl == "warn" || lvl == "warning";

        let headline = build_headline(&cat, &ev, &obj, in_tokens, out_tokens, ms);
        let mut fields = Vec::new();
        for (k, v) in &obj {
            if !is_envelope_key(k) {
                fields.push(HistoryField {
                    key: k.clone(),
                    value: val_to_compact(v),
                });
            }
        }
        fields.sort_by(|a, b| a.key.cmp(&b.key));

        let sess = sessions.entry(sid.clone()).or_insert_with(|| SessionHistory {
            id: sid,
            model: String::new(),
            start_t: t,
            end_t: t,
            started_at: fmt_datetime(t),
            turns: 0,
            llm_calls: 0,
            tool_calls: 0,
            errors: 0,
            delegates: 0,
            fabric_events: 0,
            in_tokens: 0,
            out_tokens: 0,
            cached_tokens: 0,
            preview: String::new(),
            steps: Vec::new(),
        });

        let prev_t = sess.steps.last().map(|s| s.t).unwrap_or(0.0);
        let delta_ms = if prev_t > 0.0 && t >= prev_t {
            (t - prev_t) * 1000.0
        } else {
            0.0
        };
        if sess.start_t <= 0.0 || (t > 0.0 && t < sess.start_t) {
            sess.start_t = t;
            sess.started_at = fmt_datetime(t);
        }
        if t > sess.end_t {
            sess.end_t = t;
        }
        if sess.model.is_empty() && !model.is_empty() {
            sess.model = model;
        }
        if cat == "agent" && ev == "turn.start" {
            sess.turns += 1;
        }
        if cat == "wire" {
            sess.llm_calls += 1;
        }
        if cat == "tool" && (ev == "call" || ev == "done") {
            sess.tool_calls += 1;
        }
        if cat == "delegate" {
            sess.delegates += 1;
        }
        if cat == "execution" {
            sess.fabric_events += 1;
        }
        if is_error {
            sess.errors += 1;
        }
        sess.in_tokens += in_tokens;
        sess.out_tokens += out_tokens;
        sess.cached_tokens += cached_tokens;

        if sess.preview.is_empty() {
            if let Some(p) = obj.get("prompt").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                sess.preview = clip_single_line(p, 80);
            } else if let Some(g) = obj.get("goal").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                sess.preview = clip_single_line(g, 80);
            } else if !headline.is_empty() {
                sess.preview = clip_single_line(&headline, 80);
            }
        }

        let seq = sess.steps.last().map(|s| s.seq + 1).unwrap_or(1);
        let turn = sess.turns;
        let step = HistoryStep {
            seq,
            turn,
            t,
            delta_ms,
            clock: fmt_clock(t),
            lvl,
            cat,
            ev,
            headline,
            ok,
            is_error,
            is_warn,
            ms,
            in_tokens,
            out_tokens,
            cached_tokens,
            fields,
            raw_json: line.to_owned(),
        };
        let cap = opt.max_steps_per_session.max(1);
        if sess.steps.len() >= cap {
            sess.steps.remove(0);
        }
        sess.steps.push(step);
    }
    Ok(())
}

/// Parse `<log_path>` (and optional `<log_path>.1` predecessor) into a
/// newest-first index of recorded sessions and chronological steps.
pub fn load_session_history(log_path: &Path, opt: &HistoryLoadOptions) -> HistoryIndex {
    let mut index = HistoryIndex {
        source_path: log_path.display().to_string(),
        ..Default::default()
    };
    let mut sessions: BTreeMap<String, SessionHistory> = BTreeMap::new();
    let rotated = log_path
        .with_file_name(format!(
            "{}.1",
            log_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("harness.jsonl")
        ));

    let mut files = Vec::new();
    if opt.include_rotated && rotated.is_file() {
        files.push(rotated);
    }
    if log_path.is_file() {
        files.push(log_path.to_path_buf());
    }
    if files.is_empty() {
        return index;
    }

    for f in &files {
        if let Err(e) = ingest_file(
            f,
            opt,
            &mut sessions,
            &mut index.total_lines,
            &mut index.malformed_lines,
        ) {
            index.error = Some(e);
        }
    }

    let mut list: Vec<SessionHistory> = sessions.into_values().collect();
    list.sort_by(|a, b| b.end_t.total_cmp(&a.end_t).then_with(|| b.id.cmp(&a.id)));
    list.truncate(opt.max_sessions.max(1));
    index.sessions = list;
    index
}

/// Load `harness.jsonl` (and optional `.1`) and merge in any saved
/// `state/sessions/*.json` transcripts whose session ID is not already present.
pub fn load_session_history_with_sessions(
    log_path: &Path,
    sessions_dir: &Path,
    opt: &HistoryLoadOptions,
) -> HistoryIndex {
    let mut index = load_session_history(log_path, opt);
    let mut seen: BTreeSet<String> = index.sessions.iter().map(|s| s.id.clone()).collect();
    let max_steps = opt.max_steps_per_session.max(1);

    for summary in crate::session::list_sessions(sessions_dir) {
        if !seen.insert(summary.id.clone()) {
            continue;
        }
        let Ok(sess) = crate::session::load_session(sessions_dir, &summary.id) else {
            continue;
        };
        let start_t = sess.created_unix as f64;
        let end_t = sess.updated_unix.max(sess.created_unix) as f64;
        let mut turn = 0usize;
        let mut tool_calls = 0usize;
        let mut errors = 0usize;
        let mut steps: Vec<HistoryStep> = Vec::new();
        let clock = fmt_clock(start_t);

        for msg in &sess.messages {
            if msg.role == "system" {
                continue;
            }
            match msg.role.as_str() {
                "user" => {
                    turn += 1;
                    let content = msg.content.trim();
                    let raw_json = serde_json::json!({
                        "session": sess.id,
                        "role": "user",
                        "prompt": content,
                    })
                    .to_string();
                    steps.push(HistoryStep {
                        seq: steps.len() + 1,
                        turn,
                        t: start_t,
                        delta_ms: 0.0,
                        clock: clock.clone(),
                        lvl: "info".to_owned(),
                        cat: "agent".to_owned(),
                        ev: "turn.start".to_owned(),
                        headline: clip_single_line(content, 72),
                        ok: true,
                        is_error: false,
                        is_warn: false,
                        ms: 0.0,
                        in_tokens: 0,
                        out_tokens: 0,
                        cached_tokens: 0,
                        fields: vec![HistoryField {
                            key: "prompt".to_owned(),
                            value: clip_single_line(content, 400),
                        }],
                        raw_json,
                    });
                }
                "assistant" => {
                    for tc in &msg.tool_calls {
                        tool_calls += 1;
                        let args_clip = clip_single_line(&tc.arguments, 200);
                        let raw_json = serde_json::json!({
                            "session": sess.id,
                            "role": "assistant",
                            "tool": tc.name,
                            "args": args_clip,
                        })
                        .to_string();
                        steps.push(HistoryStep {
                            seq: steps.len() + 1,
                            turn: turn.max(1),
                            t: start_t,
                            delta_ms: 0.0,
                            clock: clock.clone(),
                            lvl: "info".to_owned(),
                            cat: "tool".to_owned(),
                            ev: "call".to_owned(),
                            headline: format!("{} {}", tc.name, clip_single_line(&tc.arguments, 48)),
                            ok: true,
                            is_error: false,
                            is_warn: false,
                            ms: 0.0,
                            in_tokens: 0,
                            out_tokens: 0,
                            cached_tokens: 0,
                            fields: vec![
                                HistoryField {
                                    key: "tool".to_owned(),
                                    value: tc.name.clone(),
                                },
                                HistoryField {
                                    key: "args".to_owned(),
                                    value: args_clip,
                                },
                            ],
                            raw_json,
                        });
                    }
                    let content = msg.content.trim();
                    if !content.is_empty() {
                        let raw_json = serde_json::json!({
                            "session": sess.id,
                            "role": "assistant",
                            "reply": content,
                        })
                        .to_string();
                        steps.push(HistoryStep {
                            seq: steps.len() + 1,
                            turn: turn.max(1),
                            t: end_t,
                            delta_ms: 0.0,
                            clock: fmt_clock(end_t),
                            lvl: "info".to_owned(),
                            cat: "agent".to_owned(),
                            ev: "turn.end".to_owned(),
                            headline: clip_single_line(content, 72),
                            ok: true,
                            is_error: false,
                            is_warn: false,
                            ms: 0.0,
                            in_tokens: 0,
                            out_tokens: 0,
                            cached_tokens: 0,
                            fields: vec![HistoryField {
                                key: "reply".to_owned(),
                                value: clip_single_line(content, 400),
                            }],
                            raw_json,
                        });
                    }
                }
                "tool" => {
                    let ok = !msg.content.contains("\"error\"");
                    if !ok {
                        errors += 1;
                    }
                    let out_clip = clip_single_line(&msg.content, 400);
                    let raw_json = serde_json::json!({
                        "session": sess.id,
                        "role": "tool",
                        "ok": ok,
                        "output": out_clip,
                    })
                    .to_string();
                    steps.push(HistoryStep {
                        seq: steps.len() + 1,
                        turn: turn.max(1),
                        t: start_t,
                        delta_ms: 0.0,
                        clock: clock.clone(),
                        lvl: if ok { "info" } else { "error" }.to_owned(),
                        cat: "tool".to_owned(),
                        ev: "done".to_owned(),
                        headline: clip_single_line(&msg.content, 72),
                        ok,
                        is_error: !ok,
                        is_warn: false,
                        ms: 0.0,
                        in_tokens: 0,
                        out_tokens: 0,
                        cached_tokens: 0,
                        fields: vec![HistoryField {
                            key: "output".to_owned(),
                            value: out_clip,
                        }],
                        raw_json,
                    });
                }
                _ => {}
            }
        }

        if steps.len() > max_steps {
            let drop_n = steps.len() - max_steps;
            steps.drain(0..drop_n);
        }

        index.sessions.push(SessionHistory {
            id: sess.id,
            model: sess.model,
            start_t,
            end_t,
            started_at: fmt_datetime(start_t),
            turns: turn,
            llm_calls: 0,
            tool_calls,
            errors,
            delegates: 0,
            fabric_events: 0,
            in_tokens: 0,
            out_tokens: 0,
            cached_tokens: 0,
            preview: summary.title,
            steps,
        });
    }

    index
        .sessions
        .sort_by(|a, b| b.end_t.total_cmp(&a.end_t).then_with(|| b.id.cmp(&a.id)));
    index.sessions.truncate(opt.max_sessions.max(1));
    index
}

/// Reconstruct a compact resume briefing from an indexed harness.jsonl session —
/// port of upstream `build_history_resume_summary` (ae07a23): the header counts,
/// the initial prompt preview, up to the last 8 turn prompts and the last 15
/// recorded event headlines. This is what a session interrupted before any
/// snapshot file was written gets resumed with.
pub fn build_resume_summary(h: &SessionHistory) -> String {
    let mut s = format!("[Resumed session {} from local harness.jsonl", h.id);
    if !h.started_at.is_empty() {
        s.push_str(&format!(" (started {})", h.started_at));
    }
    s.push_str(&format!(
        ": {} turn(s), {} LLM call(s), {} tool call(s), {} error(s).]\n",
        h.turns, h.llm_calls, h.tool_calls, h.errors
    ));
    if !h.preview.is_empty() {
        s.push_str(&format!("Initial prompt: {}\n", h.preview));
    }
    let prompts: Vec<&str> = h
        .steps
        .iter()
        .filter(|st| st.cat == "agent" && st.ev == "turn.start")
        .filter_map(|st| {
            st.fields
                .iter()
                .find(|kv| kv.key == "prompt" && !kv.value.is_empty())
                .map(|kv| kv.value.as_str())
        })
        .collect();
    if prompts.len() > 1 {
        s.push_str("Prompts in session:\n");
        let start = prompts.len().saturating_sub(8);
        for p in &prompts[start..] {
            s.push_str(&format!("- {}\n", p));
        }
    }
    let tail: Vec<String> = h
        .steps
        .iter()
        .filter(|st| !st.headline.is_empty())
        .map(|st| format!("{} {}.{}: {}", st.clock, st.cat, st.ev, st.headline))
        .collect();
    if !tail.is_empty() {
        s.push_str("Last recorded events:\n");
        let start = tail.len().saturating_sub(15);
        for t in &tail[start..] {
            s.push_str(&format!("- {}\n", t));
        }
    }
    s
}

/// What a resume landed on: the full local transcript, or a harness.jsonl
/// reconstruction when no session file ever existed (interrupted first turn).
#[derive(Debug, Clone, PartialEq)]
pub enum ResumeOutcome {
    /// Session file found (by dd-... key, legacy id, or unique prefix); carries the canonical key.
    Saved {
        session: crate::session::Session,
        session_key: String,
    },
    /// Rebuilt from harness.jsonl as a user summary + assistant acknowledgement.
    HistorySummary {
        session: crate::session::Session,
    },
}

/// Session-key-first resume (port of upstream `TapeEngine::resume` @ ae07a23, local half):
/// 1. the keyed index + local session files (`find_session_by_key`), then
/// 2. harness.jsonl by exact id or unique prefix — never requires MazeMaker, so an
///    interrupted session resumes offline. The upstream maze fallback is a documented
///    deviation (the MCP memory client has no label-prefix lookup; see UPSTREAM_SYNC.md).
pub fn resume_session(
    sessions_dir: &Path,
    harness_jsonl: &Path,
    input: &str,
) -> Result<ResumeOutcome, String> {
    if input.trim().is_empty() {
        return Err("empty session key".to_owned());
    }
    if let Ok((key, session)) = crate::session::find_session_by_key(sessions_dir, input) {
        return Ok(ResumeOutcome::Saved { session, session_key: key });
    }
    let opt = HistoryLoadOptions {
        max_sessions: 128,
        max_steps_per_session: 64,
        ..Default::default()
    };
    let idx = load_session_history(harness_jsonl, &opt);
    let mut hit = idx.sessions.iter().find(|s| s.id == input).cloned();
    if hit.is_none() {
        let pref: Vec<SessionHistory> = idx
            .sessions
            .iter()
            .filter(|s| s.id.starts_with(input))
            .cloned()
            .collect();
        match pref.len() {
            0 => {}
            1 => hit = Some(pref.into_iter().next().unwrap()),
            n => {
                return Err(format!(
                    "ambiguous session prefix '{input}' — matches {n} sessions in harness.jsonl"
                ));
            }
        }
    }
    if let Some(sh) = hit {
        let summary = build_resume_summary(&sh);
        let messages = vec![
            crate::Message::user(summary),
            crate::Message::assistant(format!(
                "Resumed session {} from local harness history. Ready to continue.",
                sh.id
            )),
        ];
        let start_t = (sh.start_t.max(0.0)) as u64;
        let end_t = ((sh.end_t.max(sh.start_t)).max(0.0)) as u64;
        let session = crate::session::Session {
            id: sh.id.clone(),
            session_key: String::new(),
            created_unix: start_t,
            updated_unix: end_t.max(start_t),
            model: String::new(),
            title: crate::session::derive_title(&messages),
            messages,
        };
        return Ok(ResumeOutcome::HistorySummary { session });
    }
    Err(format!(
        "session '{input}' not found (checked the keyed index, local session files and harness.jsonl)"
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-hist-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn merges_rotated_logs_and_tolerates_malformed_lines() {
        let dir = temp_dir("merge");
        let log = dir.join("harness.jsonl");
        let rot = dir.join("harness.jsonl.1");

        fs::write(
            &rot,
            concat!(
                r#"{"t":1700000000.0,"lvl":"info","cat":"agent","ev":"turn.start","session":"s-1","model":"qwen","prompt":"hello world"}"#,
                "\n",
                r#"{"t":1700000001.5,"lvl":"info","cat":"wire","ev":"done","session":"s-1","in_tokens":100,"out_tokens":20,"cached_tokens":80,"ms":1500}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            &log,
            concat!(
                r#"{"t":1700000002.0,"lvl":"info","cat":"tool","ev":"call","session":"s-1","tool":"read_file","args":"README.md"}"#,
                "\n",
                r#"{"t":1700000003.0,"lvl":"error","cat":"execution","ev":"fail","session":"s-1","ok":false,"error":"boom"}"#,
                "\n",
                r#"{"t":1700000010.0,"lvl":"info","cat":"agent","ev":"turn.start","session":"s-2","model":"llama","prompt":"second"}"#,
                "\n",
                "{truncated-trailing-json\n"
            ),
        )
        .unwrap();

        let idx = load_session_history(&log, &HistoryLoadOptions::default());
        assert_eq!(idx.total_lines, 6);
        assert_eq!(idx.malformed_lines, 1);
        assert_eq!(idx.sessions.len(), 2);
        // Newest-first ordering.
        assert_eq!(idx.sessions[0].id, "s-2");
        assert_eq!(idx.sessions[1].id, "s-1");

        let s1 = &idx.sessions[1];
        assert_eq!(s1.turns, 1);
        assert_eq!(s1.llm_calls, 1);
        assert_eq!(s1.tool_calls, 1);
        assert_eq!(s1.fabric_events, 1);
        assert_eq!(s1.errors, 1);
        assert_eq!(s1.cache_pct(), Some(80));
        assert_eq!(s1.preview, "hello world");
        assert_eq!(s1.steps.len(), 4);
        assert!((s1.steps[1].delta_ms - 1500.0).abs() < 1.0);
        assert!(s1.steps[3].is_error);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_max_sessions_and_sliding_step_bounds() {
        let dir = temp_dir("bounds");
        let log = dir.join("harness.jsonl");
        let mut lines = String::new();
        for i in 1..=5 {
            lines.push_str(&format!(
                r#"{{"t":{}.0,"lvl":"info","cat":"agent","ev":"turn.start","session":"s-a","prompt":"p{i}"}}"#,
                1700000000 + i
            ));
            lines.push('\n');
        }
        lines.push_str(
            r#"{"t":1700000010.0,"lvl":"info","cat":"agent","ev":"turn.start","session":"s-b","prompt":"newer"}"#,
        );
        lines.push('\n');
        fs::write(&log, lines).unwrap();

        let idx = load_session_history(
            &log,
            &HistoryLoadOptions {
                max_sessions: 1,
                max_steps_per_session: 2,
                include_rotated: false,
            },
        );
        assert_eq!(idx.sessions.len(), 1);
        assert_eq!(idx.sessions[0].id, "s-b");

        let idx2 = load_session_history(
            &log,
            &HistoryLoadOptions {
                max_sessions: 5,
                max_steps_per_session: 2,
                include_rotated: false,
            },
        );
        let sa = idx2.sessions.iter().find(|s| s.id == "s-a").unwrap();
        assert_eq!(sa.steps.len(), 2);
        assert_eq!(sa.steps[0].headline, "p4");
        assert_eq!(sa.steps[1].headline, "p5");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merges_saved_sessions_without_duplicates_and_sorts_newest_first() {
        let dir = temp_dir("sessions-merge");
        let log = dir.join("harness.jsonl");
        let sessions_dir = dir.join("sessions");
        fs::write(
            &log,
            r#"{"t":1700000010.0,"lvl":"info","cat":"agent","ev":"turn.start","session":"s-dup","prompt":"from jsonl"}"#,
        )
        .unwrap();

        let s_dup = crate::session::Session {
            id: "s-dup".to_owned(),
            session_key: String::new(),
            title: "duplicate saved".to_owned(),
            model: "m1".to_owned(),
            created_unix: 1_700_000_010,
            updated_unix: 1_700_000_010,
            messages: vec![crate::message::Message::user("from saved")],
        };
        crate::session::save_session(&sessions_dir, &s_dup).unwrap();

        let s_old = crate::session::Session {
            id: "s-old".to_owned(),
            session_key: String::new(),
            title: "older saved session".to_owned(),
            model: "m2".to_owned(),
            created_unix: 1_700_000_001,
            updated_unix: 1_700_000_002,
            messages: vec![
                crate::message::Message::user("hello saved"),
                crate::message::Message::assistant("hi back"),
            ],
        };
        crate::session::save_session(&sessions_dir, &s_old).unwrap();

        let s_new = crate::session::Session {
            id: "s-new".to_owned(),
            session_key: String::new(),
            title: "newest saved".to_owned(),
            model: "m3".to_owned(),
            created_unix: 1_700_000_020,
            updated_unix: 1_700_000_025,
            messages: vec![crate::message::Message::user("latest prompt")],
        };
        crate::session::save_session(&sessions_dir, &s_new).unwrap();

        let idx = load_session_history_with_sessions(&log, &sessions_dir, &HistoryLoadOptions::default());
        assert_eq!(idx.sessions.len(), 3);
        assert_eq!(idx.sessions[0].id, "s-new");
        assert_eq!(idx.sessions[1].id, "s-dup");
        assert_eq!(idx.sessions[1].preview, "from jsonl");
        assert_eq!(idx.sessions[2].id, "s-old");
        assert_eq!(idx.sessions[2].steps.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    // ---- #63: session-key-first resume from harness.jsonl without any session file ----

    #[test]
    fn resume_falls_back_to_harness_jsonl_when_no_session_file_exists() {
        let dir = temp_dir("resume-hist");
        let log = dir.join("harness.jsonl");
        fs::write(
            &log,
            concat!(
                r#"{"t":1798662397.8,"lvl":"info","cat":"start","ev":"ariadne","session":"dd-6b3568fd-e39d"}"#,
                "\n",
                r#"{"t":1798662410.0,"lvl":"info","cat":"agent","ev":"turn.start","session":"dd-6b3568fd-e39d","prompt":"play chess"}"#,
                "\n",
                r#"{"t":1798664191.6,"lvl":"error","cat":"agent","ev":"turn.throw","session":"dd-6b3568fd-e39d","iterations":31}"#,
                "\n",
            ),
        )
        .unwrap();
        let empty_sessions = dir.join("sessions");

        // Exact id resumes from harness.jsonl alone — no maze, no session file.
        match resume_session(&empty_sessions, &log, "dd-6b3568fd-e39d").unwrap() {
            ResumeOutcome::HistorySummary { session } => {
                assert_eq!(session.id, "dd-6b3568fd-e39d");
                assert_eq!(session.messages.len(), 2);
                assert!(
                    session.messages[0].content.contains("play chess"),
                    "summary carries the prompt: {}",
                    session.messages[0].content
                );
                assert!(session.messages[0].content.contains("Resumed session dd-6b3568fd-e39d"));
                assert!(session.messages[1].content.contains("Ready to continue"));
            }
            ResumeOutcome::Saved { .. } => panic!("no session file exists; must be a history summary"),
        }

        // Unique prefix works too.
        assert!(matches!(
            resume_session(&empty_sessions, &log, "dd-6b35").unwrap(),
            ResumeOutcome::HistorySummary { .. }
        ));

        // Unknown key reports every source checked.
        let err = resume_session(&empty_sessions, &log, "dd-nope").unwrap_err();
        assert!(err.contains("keyed index") && err.contains("harness.jsonl"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_session_wins_over_history_summary() {
        let dir = temp_dir("resume-saved");
        let log = dir.join("harness.jsonl");
        fs::write(
            &log,
            r#"{"t":1798662397.8,"lvl":"info","cat":"start","ev":"ariadne","session":"s-both"}"#,
        )
        .unwrap();
        let sessions = dir.join("sessions");
        let key = crate::session::new_session_key();
        let session = crate::session::Session {
            id: "s-both".to_owned(),
            session_key: key.clone(),
            created_unix: 1,
            updated_unix: 2,
            model: "m".to_owned(),
            title: "t".to_owned(),
            messages: vec![crate::Message::user("real transcript")],
        };
        crate::session::save_session(&sessions, &session).unwrap();
        match resume_session(&sessions, &log, &key).unwrap() {
            ResumeOutcome::Saved { session: s, session_key: k } => {
                assert_eq!(k, key);
                assert_eq!(s.messages[0].content, "real transcript");
            }
            ResumeOutcome::HistorySummary { .. } => panic!("local file must win"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_backfills_key_and_registers_it() {
        let dir = temp_dir("backfill");
        let session = crate::session::Session {
            id: "s-legacy2".to_owned(),
            session_key: String::new(),
            created_unix: 1,
            updated_unix: 2,
            model: "m".to_owned(),
            title: "t".to_owned(),
            messages: vec![crate::Message::user("hi")],
        };
        crate::session::save_session(&dir, &session).unwrap();
        let loaded = crate::session::load_session(&dir, "s-legacy2").unwrap();
        assert!(
            loaded.session_key.starts_with("dd-"),
            "key backfilled: {}",
            loaded.session_key
        );
        let idx = crate::session::load_key_index(&dir);
        assert_eq!(
            idx.entries.get(&loaded.session_key).map(|e| e.id.as_str()),
            Some("s-legacy2")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
