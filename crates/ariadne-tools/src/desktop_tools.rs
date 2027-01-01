//! `desktop_*` toolset backed by the existing `desktopd` pod (PROTOCOL.md v1 §5).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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
    click.insert("x".to_owned(), coord.clone());
    click.insert("y".to_owned(), coord.clone());
    click.insert("dx".to_owned(), coord.clone());
    click.insert("dy".to_owned(), coord.clone());
    grounding_props(&mut click);
    click.insert("right".to_owned(), json!({"type": "boolean"}));
    click.insert("double_click".to_owned(), json!({"type": "boolean"}));

    let mut drag = target_props();
    for key in ["x1", "y1", "x2", "y2", "dx1", "dy1", "dx2", "dy2"] {
        drag.insert(key.to_owned(), coord.clone());
    }
    drag.insert(
        "steps".to_owned(),
        json!({"type": "integer", "minimum": 2, "maximum": 60, "default": 12,
               "description": "Interpolated move points along the drag path"}),
    );
    drag.insert(
        "duration_ms".to_owned(),
        json!({"type": "integer", "minimum": 40, "maximum": 3000, "default": 220}),
    );
    drag.insert(
        "right".to_owned(),
        json!({"type": "boolean", "description": "Hold the right button while dragging"}),
    );
    grounding_props(&mut drag);

    let mut scroll = target_props();
    scroll.insert(
        "clicks".to_owned(),
        json!({"type": "integer", "minimum": -100, "maximum": 100, "description": ">0 scrolls down"}),
    );
    scroll.insert("x".to_owned(), coord.clone());
    scroll.insert("y".to_owned(), coord.clone());
    scroll.insert("dx".to_owned(), coord.clone());
    scroll.insert("dy".to_owned(), coord);
    grounding_props(&mut scroll);

    let mut screenshot = Map::new();
    for key in ["x", "y", "width", "height"] {
        screenshot.insert(key.to_owned(), json!({"type": "integer", "minimum": 0, "maximum": 100000}));
    }
    screenshot.insert(
        "window_id".to_owned(),
        json!({"type": "integer", "minimum": 1, "description": "Capture one window instead of the full screen"}),
    );
    screenshot.insert("title".to_owned(), json!({"type": "string"}));
    screenshot.insert(
        "grid".to_owned(),
        json!({"type": "boolean", "description": "Overlay a coordinate grid; use once to calibrate"}),
    );
    screenshot.insert(
        "grid_step".to_owned(),
        json!({"type": "integer", "minimum": 20, "maximum": 500, "default": 100}),
    );

    let mut detect_change = Map::new();
    detect_change.insert(
        "threshold".to_owned(),
        json!({"type": "number", "minimum": 0, "maximum": 1, "default": 0.002,
               "description": "Fraction of differing pixels that counts as a change"}),
    );
    detect_change.insert(
        "timeout_ms".to_owned(),
        json!({"type": "integer", "minimum": 1, "maximum": 30000,
               "description": "How long to wait for a change before reporting none"}),
    );
    detect_change.insert(
        "poll_ms".to_owned(),
        json!({"type": "integer", "minimum": 10, "maximum": 1000, "default": 80}),
    );
    detect_change.insert("include_png".to_owned(), json!({"type": "boolean"}));

    let mut extract = Map::new();
    extract.insert(
        "mode".to_owned(),
        json!({"type": "string", "enum": ["clipboard", "ocr"],
               "description": "Read clipboard text or OCR an on-screen region"}),
    );
    for key in ["x", "y", "width", "height"] {
        extract.insert(key.to_owned(), json!({"type": "integer", "minimum": 0, "maximum": 100000}));
    }
    extract.insert("window_id".to_owned(), json!({"type": "integer", "minimum": 1}));
    extract.insert("title".to_owned(), json!({"type": "string"}));

    let mut find = Map::new();
    find.insert(
        "query".to_owned(),
        json!({"type": "string", "description": "Text to locate via OCR (use this OR color)"}),
    );
    find.insert(
        "color".to_owned(),
        json!({"type": "string", "pattern": "^#[0-9a-fA-F]{6}$",
               "description": "Locate the largest blob of an exact #RRGGBB color"}),
    );
    for key in ["x", "y", "width", "height"] {
        find.insert(key.to_owned(), json!({"type": "integer", "minimum": 0, "maximum": 100000}));
    }
    find.insert("window_id".to_owned(), json!({"type": "integer", "minimum": 1}));
    find.insert("title".to_owned(), json!({"type": "string"}));

    let mut wait_for_element = Map::new();
    wait_for_element.insert(
        "query".to_owned(),
        json!({"type": "string", "description": "OCR text whose appearance (or disappearance) is awaited"}),
    );
    wait_for_element.insert(
        "color".to_owned(),
        json!({"type": "string", "pattern": "^#[0-9a-fA-F]{6}$",
               "description": "Exact #RRGGBB color whose presence (or absence) is awaited"}),
    );
    wait_for_element.insert("gone".to_owned(), json!({"type": "boolean"}));
    wait_for_element.insert(
        "timeout_ms".to_owned(),
        json!({"type": "integer", "minimum": 1, "maximum": 30000, "default": 5000}),
    );
    wait_for_element.insert("include_png".to_owned(), json!({"type": "boolean"}));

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
        ("desktop_screenshot", "Capture a PNG of the screen or a rect/window; grid=true overlays coordinate lines for one-time calibration", object(screenshot, &[])),
        ("desktop_launch", "Launch an application from the desktopd catalog by app_id", object(launch, &["app_id"])),
        ("desktop_focus", "Focus a window by window_id or unique title substring", object(target_props(), &[])),
        ("desktop_click", "Grounded mouse click at screen-absolute x/y OR window-relative dx/dy; capture_id and revision must match the latest snapshot", object(click, &[])),
        ("desktop_drag", "Grounded drag from (x1,y1)->(x2,y2) screen-absolute OR (dx1,dy1)->(dx2,dy2) window-relative; interpolated over steps", object(drag, &[])),
        ("desktop_type", "Type arbitrary Unicode text into the focused window", object(type_text, &["text"])),
        ("desktop_key", "Send a sequence of key chords to the focused window", object(key, &["keys"])),
        ("desktop_scroll", "Grounded scroll at screen-absolute x/y OR window-relative dx/dy; capture_id and revision must match the latest snapshot", object(scroll, &["clicks"])),
        ("desktop_wait", "Wait for a window title to appear (or disappear with gone=true)", object(wait, &["title"])),
        ("desktop_wait_for_element", "Wait until OCR query or #RRGGBB color appears (or disappears with gone=true)", object(wait_for_element, &[])),
        ("desktop_close", "Close a window by window_id or unique title substring", object(target_props(), &[])),
        ("desktop_clipboard_set", "Replace the desktop clipboard text", object(clip, &["text"])),
        ("desktop_detect_change", "Compare live frames against the previous capture; reports changed, change_ratio, changed_pixels, bbox", object(detect_change, &[])),
        ("desktop_extract", "Extract text from the desktop: mode 'clipboard' reads the clipboard, mode 'ocr' reads a region or window", object(extract, &["mode"])),
        ("desktop_find", "Find an on-screen element: OCR 'query' text or exact '#RRGGBB' 'color'; returns its bounding box", object(find, &[])),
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

/// Shared per-task action budget guarding mutating `desktop_*` calls.
#[derive(Clone)]
pub struct DesktopActionBudget {
    used: Arc<AtomicUsize>,
    limit: usize,
}

impl DesktopActionBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            used: Arc::new(AtomicUsize::new(0)),
            limit: limit.max(1),
        }
    }

    pub fn try_consume(&self) -> Result<(usize, usize), String> {
        loop {
            let cur = self.used.load(Ordering::Relaxed);
            if cur >= self.limit {
                return Err(format!(
                    "desktop action budget exhausted ({}/{})",
                    self.limit, self.limit
                ));
            }
            if self
                .used
                .compare_exchange_weak(cur, cur + 1, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return Ok((cur + 1, self.limit));
            }
        }
    }

    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn reset(&self) {
        self.used.store(0, Ordering::Relaxed);
    }
}

/// Returns true for mutating desktop actions that count against `limits.max_actions_per_task`.
pub fn is_desktop_action_method(method: &str) -> bool {
    matches!(
        method,
        "desktop_launch"
            | "desktop_focus"
            | "desktop_click"
            | "desktop_drag"
            | "desktop_type"
            | "desktop_key"
            | "desktop_scroll"
            | "desktop_close"
            | "desktop_clipboard_set"
    )
}

/// Redacts `text` in `desktop_type` JSON payloads when `secret: true`.
pub fn redact_desktop_args(method: &str, raw_args: &str) -> String {
    if method != "desktop_type" {
        return raw_args.to_owned();
    }
    let Ok(mut v) = serde_json::from_str::<Value>(raw_args) else {
        return raw_args.to_owned();
    };
    let is_secret = v
        .get("secret")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_secret
        && let Some(obj) = v.as_object_mut()
        && obj.contains_key("text")
    {
        obj.insert("text".to_owned(), json!("[REDACTED]"));
        return v.to_string();
    }
    raw_args.to_owned()
}

/// Executable entries that forward each call to `desktopd` through `client`.
pub fn desktop_tool_entries_with_client(client: Arc<dyn DesktopClient>) -> Vec<ToolEntry> {
    desktop_tool_entries_with_budget(
        client,
        DesktopActionBudget::new(120),
        ariadne_desktop::MAX_BINARY_BYTES,
    )
}

/// Executable entries enforcing a per-task mutating action budget and PNG capture cap.
pub fn desktop_tool_entries_with_budget(
    client: Arc<dyn DesktopClient>,
    budget: DesktopActionBudget,
    max_capture_bytes: usize,
) -> Vec<ToolEntry> {
    desktop_specs()
        .into_iter()
        .map(|(name, desc, params)| {
            let c = Arc::clone(&client);
            let b = budget.clone();
            let method = name.to_owned();
            ToolEntry {
                name: name.to_owned(),
                toolset: "desktop".to_owned(),
                description: desc.to_owned(),
                parameters: params,
                handler: Some(Arc::new(move |args: &Value| {
                    if is_desktop_action_method(&method) {
                        b.try_consume()?;
                    }
                    call_desktop_with_cap(c.as_ref(), &method, args, max_capture_bytes)
                })),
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
    call_desktop_with_cap(client, method, args, ariadne_desktop::MAX_BINARY_BYTES)
}

/// Call one `desktopd` method, enforcing an explicit maximum binary capture size.
pub fn call_desktop_with_cap(
    client: &dyn DesktopClient,
    method: &str,
    args: &Value,
    max_capture_bytes: usize,
) -> Result<String, String> {
    let (resp, binary) = client
        .call(method, strip_nulls(args))
        .map_err(|e| format!("desktopd {}: {}", wire_code(e.code), e.message))?;
    if !resp.ok {
        return Err(match resp.error {
            Some(e) => format!("desktopd {}: {}", wire_code(e.code), e.message),
            None => "desktopd returned ok=false without an error".to_owned(),
        });
    }
    if binary.len() > max_capture_bytes {
        return Err(format!(
            "{method} PNG ({} bytes) exceeds configured capture.max_bytes ({max_capture_bytes})",
            binary.len()
        ));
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
    fn grounded_verbs_declare_grounding_and_dual_coordinates() {
        let specs = desktop_specs();
        for name in ["desktop_click", "desktop_drag", "desktop_scroll"] {
            let (_, _, params) = specs.iter().find(|(n, _, _)| *n == name).unwrap();
            let props = params["properties"].as_object().unwrap();
            assert!(props.contains_key("capture_id"), "{name} missing capture_id");
            assert!(props.contains_key("revision"), "{name} missing revision");
        }
        let (_, _, click) = specs.iter().find(|(n, _, _)| *n == "desktop_click").unwrap();
        let cprops = click["properties"].as_object().unwrap();
        for key in ["dx", "dy", "x", "y"] {
            assert!(cprops.contains_key(key), "click missing {key}");
        }
        let (_, _, drag) = specs.iter().find(|(n, _, _)| *n == "desktop_drag").unwrap();
        let dprops = drag["properties"].as_object().unwrap();
        assert_eq!(dprops["steps"]["minimum"], 2);
        assert_eq!(dprops["steps"]["maximum"], 60);
        assert_eq!(dprops["steps"]["default"], 12);
        assert_eq!(dprops["duration_ms"]["minimum"], 40);
        assert_eq!(dprops["duration_ms"]["maximum"], 3000);
        assert_eq!(dprops["duration_ms"]["default"], 220);
        for key in ["x1", "y1", "x2", "y2", "dx1", "dy1", "dx2", "dy2"] {
            assert!(dprops.contains_key(key), "drag missing {key}");
        }
    }

    #[test]
    fn action_budget_counts_only_mutating_methods_and_enforces_limit() {
        let fake = Arc::new(FakeDesktop {
            seen: Mutex::new(Vec::new()),
            binary: Vec::new(),
            fail: false,
        });
        let budget = DesktopActionBudget::new(2);
        let entries = desktop_tool_entries_with_budget(fake.clone(), budget.clone(), 1024);
        let find = |n: &str| entries.iter().find(|e| e.name == n).unwrap().handler.as_ref().unwrap();

        find("desktop_status")(&json!({})).unwrap();
        find("desktop_snapshot")(&json!({})).unwrap();
        assert_eq!(budget.used(), 0);

        find("desktop_focus")(&json!({"title": "term"})).unwrap();
        find("desktop_type")(&json!({"text": "hi"})).unwrap();
        assert_eq!(budget.used(), 2);

        let err = find("desktop_launch")(&json!({"app_id": "term"})).unwrap_err();
        assert!(err.contains("budget exhausted (2/2)"), "got: {err}");
    }

    #[test]
    fn capture_cap_rejects_oversized_png_and_redacts_secret_type() {
        let fake = FakeDesktop {
            seen: Mutex::new(Vec::new()),
            binary: vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4],
            fail: false,
        };
        let err = call_desktop_with_cap(&fake, "desktop_snapshot", &json!({}), 4).unwrap_err();
        assert!(err.contains("capture.max_bytes"), "got: {err}");

        let redacted = redact_desktop_args("desktop_type", r#"{"text":"hunter2","secret":true}"#);
        let v: Value = serde_json::from_str(&redacted).unwrap();
        assert_eq!(v["text"], "[REDACTED]");
        assert_eq!(v["secret"], true);

        let plain = redact_desktop_args("desktop_type", r#"{"text":"hello","secret":false}"#);
        assert!(plain.contains("hello"));
    }
}
