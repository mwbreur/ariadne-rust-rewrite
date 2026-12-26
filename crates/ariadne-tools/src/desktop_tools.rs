//! `desktop_*` toolset backed by the existing `desktopd` pod (PROTOCOL.md v1 §5).

use std::sync::Arc;

use ariadne_desktop::DesktopClient;
use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::ToolEntry;

fn target_props() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(
        "window_id".to_owned(),
        json!({"type": "integer", "minimum": 1, "maximum": 2147483647,
               "description": "X11 window id from desktop_snapshot (use this OR title)"}),
    );
    m.insert(
        "title".to_owned(),
        json!({"type": "string", "description": "Unique window title substring (use this OR window_id)"}),
    );
    m
}

fn grounding_props(m: &mut Map<String, Value>) {
    m.insert(
        "capture_id".to_owned(),
        json!({"type": "integer", "minimum": 1, "description": "capture_id from the latest desktop_snapshot"}),
    );
    m.insert(
        "revision".to_owned(),
        json!({"type": "integer", "minimum": 0, "description": "revision from the latest desktop_snapshot"}),
    );
}

fn object(props: Map<String, Value>, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

/// `(name, description, parameters)` for every method `desktopd` serves.
pub fn desktop_specs() -> Vec<(&'static str, &'static str, Value)> {
    let coord = json!({"type": "integer", "minimum": -100000, "maximum": 100000});

    let mut click = target_props();
    click.insert("dx".to_owned(), coord.clone());
    click.insert("dy".to_owned(), coord.clone());
    grounding_props(&mut click);
    click.insert("right".to_owned(), json!({"type": "boolean"}));
    click.insert("double_click".to_owned(), json!({"type": "boolean"}));

    let mut scroll = target_props();
    scroll.insert(
        "clicks".to_owned(),
        json!({"type": "integer", "minimum": -100, "maximum": 100, "description": ">0 scrolls down"}),
    );
    scroll.insert("dx".to_owned(), coord.clone());
    scroll.insert("dy".to_owned(), coord);
    grounding_props(&mut scroll);

    let mut launch = Map::new();
    launch.insert("app_id".to_owned(), json!({"type": "string"}));

    let mut type_text = Map::new();
    type_text.insert("text".to_owned(), json!({"type": "string"}));
    type_text.insert(
        "secret".to_owned(),
        json!({"type": "boolean", "description": "Redact the text from desktopd logs"}),
    );

    let mut key = Map::new();
    key.insert(
        "keys".to_owned(),
        json!({"type": "array", "items": {"type": "string"}, "minItems": 1,
               "description": "Key chords, e.g. [\"ctrl+l\", \"Return\"]"}),
    );

    let mut wait = Map::new();
    wait.insert("title".to_owned(), json!({"type": "string"}));
    wait.insert("gone".to_owned(), json!({"type": "boolean"}));
    wait.insert(
        "timeout_ms".to_owned(),
        json!({"type": "integer", "minimum": 1, "maximum": 30000}),
    );

    let mut clip = Map::new();
    clip.insert("text".to_owned(), json!({"type": "string"}));

    vec![
        ("desktop_status", "Read desktop revision, window count, focus, and capture backend", object(Map::new(), &[])),
        ("desktop_snapshot", "Capture the full window tree plus a PNG screenshot; returns capture_id and revision for grounded actions", object(Map::new(), &[])),
        ("desktop_launch", "Launch an application from the desktopd catalog by app_id", object(launch, &["app_id"])),
        ("desktop_focus", "Focus a window by window_id or unique title substring", object(target_props(), &[])),
        ("desktop_click", "Grounded mouse click at window-relative dx/dy; capture_id and revision must match the latest snapshot", object(click, &["dx", "dy", "capture_id", "revision"])),
        ("desktop_type", "Type arbitrary Unicode text into the focused window", object(type_text, &["text"])),
        ("desktop_key", "Send a sequence of key chords to the focused window", object(key, &["keys"])),
        ("desktop_scroll", "Grounded scroll; capture_id and revision must match the latest snapshot", object(scroll, &["clicks", "capture_id", "revision"])),
        ("desktop_wait", "Wait for a window title to appear (or disappear with gone=true)", object(wait, &["title"])),
        ("desktop_close", "Close a window by window_id or unique title substring", object(target_props(), &[])),
        ("desktop_clipboard_set", "Replace the desktop clipboard text", object(clip, &["text"])),
    ]
}

/// Listing-only entries (no handler): used when the desktop pod is disabled or unreachable.
pub fn desktop_tool_entries() -> Vec<ToolEntry> {
    desktop_specs()
        .into_iter()
        .map(|(name, desc, params)| ToolEntry {
            name: name.to_owned(),
            toolset: "desktop".to_owned(),
            description: desc.to_owned(),
            parameters: params,
            handler: None,
        })
        .collect()
}

/// Executable entries that forward each call to `desktopd` through `client`.
pub fn desktop_tool_entries_with_client(client: Arc<dyn DesktopClient>) -> Vec<ToolEntry> {
    desktop_specs()
        .into_iter()
        .map(|(name, desc, params)| {
            let c = Arc::clone(&client);
            let method = name.to_owned();
            ToolEntry {
                name: name.to_owned(),
                toolset: "desktop".to_owned(),
                description: desc.to_owned(),
                parameters: params,
                handler: Some(Arc::new(move |args: &Value| call_desktop(c.as_ref(), &method, args))),
            }
        })
        .collect()
}

/// `desktopd` rejects unknown keys, so `null` placeholders the model emits are dropped.
fn strip_nulls(args: &Value) -> Value {
    match args {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn wire_code<T: serde::Serialize>(code: T) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Call one `desktopd` method. A PNG on the binary channel becomes an
/// `[[IMAGE <sha256> image/png <base64>]]` marker the agent lifts onto the wire.
pub fn call_desktop(client: &dyn DesktopClient, method: &str, args: &Value) -> Result<String, String> {
    let (resp, binary) = client
        .call(method, strip_nulls(args))
        .map_err(|e| format!("desktopd {}: {}", wire_code(e.code), e.message))?;
    if !resp.ok {
        return Err(match resp.error {
            Some(e) => format!("desktopd {}: {}", wire_code(e.code), e.message),
            None => "desktopd returned ok=false without an error".to_owned(),
        });
    }
    let mut out = serde_json::to_string(&resp.data).unwrap_or_else(|_| "{}".to_owned());
    if !binary.is_empty() {
        let digest = Sha256::digest(&binary);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&binary);
        out.push_str(&format!(
            "\nScreenshot attached ({} bytes PNG, sha256={hex}).\n[[IMAGE {hex} image/png {b64}]]",
            binary.len()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ariadne_desktop::{DesktopError, ErrorCode, PROTOCOL_VERSION, ResponseEnvelope};

    use super::*;

    struct FakeDesktop {
        seen: Mutex<Vec<(String, Value)>>,
        binary: Vec<u8>,
        fail: bool,
    }

    impl DesktopClient for FakeDesktop {
        fn call(&self, method: &str, params: Value) -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> {
            self.seen.lock().unwrap().push((method.to_owned(), params));
            if self.fail {
                return Err(DesktopError {
                    code: ErrorCode::StaleSession,
                    message: "re-observe required".to_owned(),
                });
            }
            Ok((
                ResponseEnvelope {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r".to_owned(),
                    ok: true,
                    revision: 7,
                    data: json!({"revision": 7, "capture_id": 3}),
                    error: None,
                },
                self.binary.clone(),
            ))
        }
    }

    #[test]
    fn snapshot_png_becomes_image_marker_and_nulls_are_stripped() {
        let fake = Arc::new(FakeDesktop {
            seen: Mutex::new(Vec::new()),
            binary: vec![0x89, b'P', b'N', b'G'],
            fail: false,
        });
        let entries = desktop_tool_entries_with_client(fake.clone());
        let snap = entries.iter().find(|e| e.name == "desktop_snapshot").unwrap();
        let out = (snap.handler.as_ref().unwrap())(&json!({"title": null})).unwrap();
        assert!(out.contains("\"capture_id\":3"));
        assert!(out.contains("[[IMAGE "));
        assert!(out.contains(" image/png iVBORw==]]"));

        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen[0].0, "desktop_snapshot");
        assert_eq!(seen[0].1, json!({}));
    }

    #[test]
    fn transport_errors_surface_wire_codes() {
        let fake = FakeDesktop {
            seen: Mutex::new(Vec::new()),
            binary: Vec::new(),
            fail: true,
        };
        let err = call_desktop(&fake, "desktop_click", &json!({})).unwrap_err();
        assert!(err.contains("stale_session"));
    }

    #[test]
    fn grounded_tools_require_capture_and_revision() {
        let specs = desktop_specs();
        let (_, _, click) = specs.iter().find(|(n, _, _)| *n == "desktop_click").unwrap();
        let req = click["required"].as_array().unwrap();
        assert!(req.contains(&json!("capture_id")));
        assert!(req.contains(&json!("revision")));
    }
}
