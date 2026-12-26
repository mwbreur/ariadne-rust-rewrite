use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One image riding a message on the wire.
///
/// `digest` is the SHA-256 hex digest of the raw bytes so transcripts can refer
/// back to the image even after the base64 payload is pruned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    pub digest: String,
    pub mime: String,
    pub b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON-encoded arguments string.
    pub arguments: String,
}

/// OpenAI Chat-Completions compatible message model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// True when the context intentionally dropped reasoning so servers that
    /// remember prior thinking (e.g. limbo) receive `reasoning_content: ""`.
    #[serde(default)]
    pub reasoning_cut: bool,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_owned(),
            content: content.into(),
            ..Default::default()
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_owned(),
            content: content.into(),
            ..Default::default()
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_owned(),
            content: content.into(),
            ..Default::default()
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_owned(),
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            ..Default::default()
        }
    }

    pub fn has_tool_calls(&self) -> bool {
        !self.tool_calls.is_empty()
    }

    /// Serialize to OpenAI Chat-Completions wire JSON.
    pub fn to_wire_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("role".to_owned(), Value::String(self.role.clone()));

        if self.images.is_empty() {
            obj.insert("content".to_owned(), Value::String(self.content.clone()));
        } else {
            let mut parts = Vec::with_capacity(self.images.len() + 1);
            if !self.content.is_empty() {
                parts.push(json!({ "type": "text", "text": self.content }));
            }
            for img in &self.images {
                let url = format!("data:{};base64,{}", img.mime, img.b64);
                parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": url }
                }));
            }
            obj.insert("content".to_owned(), Value::Array(parts));
        }

        if !self.tool_calls.is_empty() {
            let calls: Vec<Value> = self
                .tool_calls
                .iter()
                .map(|tc| {
                    json!({
                        "id": tc.id,
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": tc.arguments
                        }
                    })
                })
                .collect();
            obj.insert("tool_calls".to_owned(), Value::Array(calls));
        }
        if let Some(id) = &self.tool_call_id {
            obj.insert("tool_call_id".to_owned(), Value::String(id.clone()));
        }
        if let Some(name) = &self.name {
            obj.insert("name".to_owned(), Value::String(name.clone()));
        }
        if self.reasoning_cut {
            obj.insert("reasoning_content".to_owned(), Value::String(String::new()));
        } else if let Some(r) = &self.reasoning
            && !r.is_empty()
        {
            obj.insert("reasoning_content".to_owned(), Value::String(r.clone()));
        }
        Value::Object(obj)
    }
}

/// Wire invariant: enforce at most one `system` message, placed at index 0.
///
/// Merges all `system` messages in order into index 0. Returns the number of
/// messages merged away (0 when the list was already valid).
pub fn collapse_system_messages(msgs: &mut Vec<Message>) -> usize {
    let mut sys_parts: Vec<String> = Vec::new();
    let mut rest: Vec<Message> = Vec::with_capacity(msgs.len());
    let mut sys_count = 0usize;

    for m in msgs.drain(..) {
        if m.role == "system" {
            sys_count += 1;
            if !m.content.is_empty() {
                sys_parts.push(m.content);
            }
        } else {
            rest.push(m);
        }
    }

    if sys_count == 0 {
        *msgs = rest;
        return 0;
    }

    let merged = sys_parts.join("\n\n");
    let mut out = Vec::with_capacity(rest.len() + 1);
    out.push(Message::system(merged));
    out.extend(rest);
    *msgs = out;
    sys_count - 1
}

/// Lift `[[IMAGE <sha256> <mime> <base64>]]` markers out of `m.content` into
/// `m.images`, keeping the surrounding text clean for token accounting and logs.
pub fn extract_tool_images(m: &mut Message) {
    const PREFIX: &str = "[[IMAGE ";
    const SUFFIX: &str = "]]";

    let mut clean = String::with_capacity(m.content.len());
    let mut rest = m.content.as_str();

    while let Some(start) = rest.find(PREFIX) {
        clean.push_str(&rest[..start]);
        let after_prefix = &rest[start + PREFIX.len()..];
        let Some(end) = after_prefix.find(SUFFIX) else {
            clean.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let body = &after_prefix[..end];
        let mut parts = body.split_whitespace();
        if let (Some(digest), Some(mime), Some(b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            m.images.push(ImageRef {
                digest: digest.to_owned(),
                mime: mime.to_owned(),
                b64: b64.to_owned(),
            });
        } else {
            clean.push_str(&rest[start..start + PREFIX.len() + end + SUFFIX.len()]);
        }
        rest = &after_prefix[end + SUFFIX.len()..];
    }
    clean.push_str(rest);
    m.content = clean.trim_end().to_owned();
}

/// Strip image payloads for endpoints that do not support vision, leaving an
/// omission marker with the SHA-256 digests in the message text.
pub fn drop_image_parts(msgs: &mut [Message]) -> usize {
    let mut dropped = 0usize;
    for m in msgs.iter_mut() {
        if m.images.is_empty() {
            continue;
        }
        let digests: Vec<String> = m.images.drain(..).map(|i| i.digest).collect();
        dropped += digests.len();
        if !m.content.is_empty() {
            m.content.push('\n');
        }
        m.content.push_str(&format!(
            "[{} image part(s) omitted: endpoint has no vision support; sha256={}]",
            digests.len(),
            digests.join(",")
        ));
    }
    dropped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_multiple_system_messages_to_head() {
        let mut msgs = vec![
            Message::user("hi"),
            Message::system("rule 1"),
            Message::assistant("ok"),
            Message::system("rule 2"),
        ];
        let merged = collapse_system_messages(&mut msgs);
        assert_eq!(merged, 1);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[0].content, "rule 1\n\nrule 2");
        assert_eq!(msgs[1].role, "user");
        assert_eq!(msgs[2].role, "assistant");
    }

    #[test]
    fn extracts_and_drops_image_markers() {
        let mut m = Message::tool(
            "call_1",
            "Image at 'shot.png'\n[[IMAGE deadbeef image/png AQID]]",
        );
        extract_tool_images(&mut m);
        assert_eq!(m.content, "Image at 'shot.png'");
        assert_eq!(m.images.len(), 1);
        assert_eq!(m.images[0].digest, "deadbeef");
        assert_eq!(m.images[0].mime, "image/png");

        let mut list = vec![m];
        assert_eq!(drop_image_parts(&mut list), 1);
        assert!(list[0].images.is_empty());
        assert!(list[0].content.contains("sha256=deadbeef"));
    }

    #[test]
    fn reasoning_cut_emits_empty_reasoning_content() {
        let mut m = Message::assistant("answer");
        m.reasoning_cut = true;
        let wire = m.to_wire_json();
        assert_eq!(wire["reasoning_content"], Value::String(String::new()));
    }
}
