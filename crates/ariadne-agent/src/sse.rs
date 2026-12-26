//! Server-Sent Events accumulator for OpenAI-compatible `chat/completions` streams.
//!
//! Folds `data:` chunks into one assistant [`Message`]: content, reasoning
//! (`reasoning_content` or `reasoning`), and index-addressed tool-call fragments.
//! A turn ends at the `[DONE]` terminator (or a `finish_reason`), not at EOF.

use ariadne_core::{Message, ToolCall};
use serde_json::Value;

/// Maximum tool-call index accepted from a stream (guards against absurd allocations).
const MAX_TOOL_CALL_INDEX: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDelta {
    Content(String),
    Reasoning(String),
    ToolCallStarted { index: usize, name: String },
}

#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
pub struct StreamAccumulator {
    content: String,
    reasoning: String,
    calls: Vec<PartialCall>,
    finish_reason: Option<String>,
    done: bool,
    error: Option<String>,
    emitted: bool,
}

pub(crate) fn error_text(err: &Value) -> String {
    match err.get("message").and_then(Value::as_str) {
        Some(m) => m.to_owned(),
        None => match err {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
    }
}

impl StreamAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one raw SSE line (trailing `\r\n` tolerated). Non-`data:` lines are ignored.
    pub fn feed_line(&mut self, line: &str) -> Vec<StreamDelta> {
        let line = line.trim_end_matches(['\r', '\n']);
        let Some(data) = line.strip_prefix("data:") else {
            return Vec::new();
        };
        let data = data.trim_start();
        if data == "[DONE]" {
            self.done = true;
            return Vec::new();
        }
        if data.is_empty() {
            return Vec::new();
        }
        match serde_json::from_str::<Value>(data) {
            Ok(v) => self.feed_chunk(&v),
            Err(_) => Vec::new(),
        }
    }

    /// Fold one parsed chunk object.
    pub fn feed_chunk(&mut self, v: &Value) -> Vec<StreamDelta> {
        let mut out = Vec::new();
        if let Some(err) = v.get("error")
            && !err.is_null()
        {
            self.error = Some(error_text(err));
            return out;
        }
        let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
            return out;
        };
        if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(fr.to_owned());
        }
        let Some(delta) = choice.get("delta") else {
            return out;
        };

        if let Some(r) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
            && !r.is_empty()
        {
            self.reasoning.push_str(r);
            self.emitted = true;
            out.push(StreamDelta::Reasoning(r.to_owned()));
        }
        if let Some(c) = delta.get("content").and_then(Value::as_str)
            && !c.is_empty()
        {
            self.content.push_str(c);
            self.emitted = true;
            out.push(StreamDelta::Content(c.to_owned()));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, tc) in calls.iter().enumerate() {
                let index = tc
                    .get("index")
                    .and_then(Value::as_u64)
                    .map_or(pos, |i| i as usize);
                if index > MAX_TOOL_CALL_INDEX {
                    continue;
                }
                while self.calls.len() <= index {
                    self.calls.push(PartialCall::default());
                }
                let slot = &mut self.calls[index];
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    slot.id = id.to_owned();
                }
                if let Some(f) = tc.get("function") {
                    if let Some(n) = f.get("name").and_then(Value::as_str)
                        && !n.is_empty()
                        && slot.name.is_empty()
                    {
                        slot.name = n.to_owned();
                        out.push(StreamDelta::ToolCallStarted { index, name: n.to_owned() });
                    }
                    match f.get("arguments") {
                        Some(Value::String(s)) => slot.arguments.push_str(s),
                        Some(Value::Null) | None => {}
                        Some(other) => slot.arguments.push_str(&other.to_string()),
                    }
                }
                self.emitted = true;
            }
        }
        out
    }

    /// `[DONE]` arrived.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// The turn ended by protocol (terminator or finish_reason), not by a cut socket.
    pub fn is_complete(&self) -> bool {
        self.done || self.finish_reason.is_some()
    }

    /// Something was handed to the caller; a re-send would duplicate it.
    pub fn emitted(&self) -> bool {
        self.emitted
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn into_message(self) -> Message {
        let mut m = Message::assistant(self.content);
        if !self.reasoning.is_empty() {
            m.reasoning = Some(self.reasoning);
        }
        m.finish_reason = self.finish_reason;
        for (i, c) in self.calls.into_iter().enumerate() {
            if c.name.is_empty() {
                continue;
            }
            m.tool_calls.push(ToolCall {
                id: if c.id.is_empty() { format!("call_{i}") } else { c.id },
                name: c.name,
                arguments: if c.arguments.trim().is_empty() {
                    "{}".to_owned()
                } else {
                    c.arguments
                },
            });
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_content_reasoning_and_fragmented_tool_calls() {
        let mut acc = StreamAccumulator::new();
        let lines = [
            r#"data: {"choices":[{"delta":{"reasoning_content":"think "}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"Hel"}}]}"#,
            ": keep-alive comment",
            r#"data: {"choices":[{"delta":{"content":"lo"}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read_file","arguments":"{\"pa"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"x\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]\r\n",
        ];
        let mut deltas = Vec::new();
        for l in lines {
            deltas.extend(acc.feed_line(l));
        }
        assert!(acc.is_done() && acc.is_complete() && acc.emitted());
        assert_eq!(deltas[0], StreamDelta::Reasoning("think ".to_owned()));
        assert!(deltas.contains(&StreamDelta::ToolCallStarted { index: 0, name: "read_file".to_owned() }));

        let m = acc.into_message();
        assert_eq!(m.content, "Hello");
        assert_eq!(m.reasoning.as_deref(), Some("think "));
        assert_eq!(m.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(m.tool_calls.len(), 1);
        assert_eq!(m.tool_calls[0].id, "call_a");
        assert_eq!(m.tool_calls[0].arguments, r#"{"path":"x"}"#);
    }

    #[test]
    fn records_error_chunks_and_fills_missing_ids() {
        let mut acc = StreamAccumulator::new();
        acc.feed_line(r#"data: {"error":{"message":"upstream died"}}"#);
        assert_eq!(acc.error(), Some("upstream died"));
        assert!(!acc.emitted());

        let mut acc = StreamAccumulator::new();
        acc.feed_line(r#"data: {"choices":[{"delta":{"tool_calls":[{"function":{"name":"run_terminal"}}]}}]}"#);
        let m = acc.into_message();
        assert_eq!(m.tool_calls[0].id, "call_0");
        assert_eq!(m.tool_calls[0].arguments, "{}");
    }
}
