//! `desktop_*` toolset backed by the existing `desktopd` pod (PROTOCOL.md v1 §5).

use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ariadne_core::ImageRef;
use ariadne_desktop::{
    DesktopClient, DesktopError, DesktopFrameWatcher, ErrorCode, ResponseEnvelope, WarmFrame,
};
use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{ToolHandler, ToolEntry};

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

    let mut act_props = Map::new();
    act_props.insert(
        "steps".to_owned(),
        json!({
            "type": "array", "minItems": 1, "maxItems": 16,
            "items": {"type": "object", "required": ["action"],
                      "properties": {
                          "action": {"type": "string",
                                     "enum": ["click", "drag", "type", "key", "scroll", "focus", "launch", "wait"]},
                          "ms": {"type": "integer", "description": "Wait duration for action 'wait' (1-5000 ms)"}
                      },
                      "description": "Each step's remaining fields follow that verb's own schema (x/y, dx/dy, text, keys, clicks, title, app_id, ...)"}
        }),
    );
    act_props.insert(
        "observe_ms".to_owned(),
        json!({"type": "integer", "minimum": 0, "maximum": 15000, "default": 1500}),
    );
    act_props.insert(
        "settle_ms".to_owned(),
        json!({"type": "integer", "minimum": 0, "maximum": 2000, "default": 250}),
    );
    act_props.insert("grid".to_owned(), json!({"type": "boolean"}));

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
        ("desktop_act", "Execute multiple desktop verbs as ONE atomic multi-step sequence (click/drag/type/key/scroll/focus/launch/wait) and observe the net effect once — fewer round-trips than single actions", object(act_props, &["steps"])),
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
    desktop_tool_entries_full(client, budget, max_capture_bytes, None)
}

/// Executable entries with an optional [`DesktopPerceiver`]: grounded coordinate
/// verbs auto-stamp capture_id/revision from the freshest known frame, every
/// mutating action gets exactly one round-trip post-action observation (change
/// verdict merged into the output plus a single fresh PNG), and `desktop_act`
/// batches multi-step sequences atomically. Ports upstream d7a86a3 + 9d90693.
pub fn desktop_tool_entries_full(
    client: Arc<dyn DesktopClient>,
    budget: DesktopActionBudget,
    max_capture_bytes: usize,
    perceiver: Option<Arc<DesktopPerceiver>>,
) -> Vec<ToolEntry> {
    desktop_specs()
        .into_iter()
        .map(|(name, desc, params)| {
            let c = Arc::clone(&client);
            let b = budget.clone();
            let perc = perceiver.clone();
            let method = name.to_owned();
            let default_observe = default_observe_ms(name);
            let handler: ToolHandler = if name == "desktop_act" {
                Arc::new(move |args: &Value| -> Result<String, String> {
                    desktop_act_call(c.as_ref(), &b, max_capture_bytes, perc.clone(), args)
                })
            } else {
                Arc::new(move |args: &Value| -> Result<String, String> {
                    if is_desktop_action_method(&method) {
                        b.try_consume()?;
                    }
                    // Harness-side options the model may override; never forwarded to desktopd.
                    let mut observe_ms = default_observe;
                    let mut want_grid = false;
                    let mut wire = strip_nulls(args);
                    if default_observe > 0 && let Some(obj) = wire.as_object_mut() {
                        if let Some(om) = obj.get("observe_ms").and_then(Value::as_i64) {
                            observe_ms = om.clamp(0, 15000) as u64;
                        }
                        want_grid = obj.get("grid").and_then(Value::as_bool).unwrap_or(false);
                        obj.remove("observe_ms");
                        obj.remove("grid");
                    }
                    let (resp, binary) =
                        call_with_grounding(c.as_ref(), perc.as_deref(), &method, &wire)?;
                    if binary.len() > max_capture_bytes {
                        return Err(format!(
                            "{method} PNG ({} bytes) exceeds configured capture.max_bytes ({max_capture_bytes})",
                            binary.len()
                        ));
                    }
                    let mut out = resp.data;
                    let mut markers: Vec<String> = Vec::new();
                    if !binary.is_empty() {
                        markers.push(image_marker_line(&binary));
                    }
                    if default_observe > 0 && observe_ms > 0 {
                        let allow_auto_grid =
                            matches!(method.as_str(), "desktop_click" | "desktop_drag");
                        if let Some(png) = observe_after_action(
                            c.as_ref(),
                            perc.as_deref(),
                            &mut out,
                            resp.revision,
                            observe_ms,
                            0,
                            want_grid,
                            allow_auto_grid,
                            max_capture_bytes,
                        ) {
                            markers.push(image_marker_line(&png));
                        }
                    }
                    let mut text = serde_json::to_string(&out).unwrap_or_else(|_| "{}".to_owned());
                    for m in markers {
                        text.push('\n');
                        text.push_str(&m);
                    }
                    Ok(text)
                })
            };
            ToolEntry {
                name: name.to_owned(),
                toolset: "desktop".to_owned(),
                description: desc.to_owned(),
                parameters: params,
                handler: Some(handler),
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

// ---------- W20 perception, auto-grounding, and post-action observation ----------

fn default_observe_ms(method: &str) -> u64 {
    match method {
        "desktop_launch" => 1500,
        "desktop_focus" | "desktop_close" => 800,
        "desktop_click" | "desktop_drag" => 1200,
        "desktop_type" | "desktop_key" | "desktop_scroll" => 600,
        _ => 0,
    }
}

fn has_png_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G'])
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn json_i64(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// The trailing `[[IMAGE ...]]` marker line for one attached PNG frame.
fn image_marker_line(png: &[u8]) -> String {
    let hex = sha256_hex(png);
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    format!(
        "Screenshot attached ({} bytes PNG, sha256={hex}).\n[[IMAGE {hex} image/png {b64}]]",
        png.len()
    )
}

#[derive(Default)]
struct PerceiverState {
    observed_once: bool,
    last_state_sig: String,
    last_image_sha256: String,
    last_revision: u64,
    last_capture_id: i64,
}

/// Always-aware turn-start desktop perception (upstream d7a86a3; warm-frame poller 686bac7).
///
/// One `desktop_snapshot` per user turn builds a compact `<desktop-live>` block
/// (screen size, focused app, window list) and attaches the live PNG frame only
/// when it actually changed since the previous turn — an unchanged screen costs
/// no tokens. The same state doubles as the auto-grounding anchor for
/// coordinate verbs (capture_id/revision). With a warm-frame poller attached via
/// `set_watcher`, the turn reads the poller's fresh frame instead of paying a capture
/// round-trip on the turn boundary; the live snapshot stays the fallback.
pub struct DesktopPerceiver {
    state: Mutex<PerceiverState>,
    /// The warm-frame poller. When set, perceive_turn() reads the freshest frame from this
    /// watcher instead of calling the daemon (upstream 686bac7). Owned by the app wiring;
    /// the perceiver borrows it via Arc. None = live-snapshot path only.
    watcher: Mutex<Option<Arc<DesktopFrameWatcher>>>,
}

impl Default for DesktopPerceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopPerceiver {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(PerceiverState::default()),
            watcher: Mutex::new(None),
        }
    }

    /// Attach the warm-frame poller. The perceiver borrows it; the clone held here keeps the
    /// poller thread alive for the perceiver's lifetime, and Drop stops+joins it.
    pub fn set_watcher(&self, watcher: Arc<DesktopFrameWatcher>) {
        *self.watcher.lock().unwrap() = Some(watcher);
    }

    pub fn last_capture_id(&self) -> i64 {
        self.state.lock().unwrap().last_capture_id
    }

    pub fn last_revision(&self) -> u64 {
        self.state.lock().unwrap().last_revision
    }

    /// Record the freshest known frame/state. An empty `image_sha256` keeps the
    /// previous image anchor (state-only refreshes must not break dedup).
    pub fn record_frame(&self, image_sha256: &str, revision: u64, capture_id: i64) {
        let mut st = self.state.lock().unwrap();
        if !image_sha256.is_empty() {
            st.last_image_sha256 = image_sha256.to_owned();
        }
        if revision > 0 {
            st.last_revision = revision;
        }
        if capture_id > 0 {
            st.last_capture_id = capture_id;
        }
    }

    /// Perceive one turn start: returns the `<desktop-live>` block plus the PNG
    /// frame to attach (Some only when `has_vision`, apps are visible, and the
    /// frame changed). Prefers the warm frame the poller keeps fresh; falls back
    /// to a live snapshot when the watcher is absent or has not captured yet.
    /// `None` when desktopd is unreachable — turns still run.
    pub fn perceive_turn(
        &self,
        client: &dyn DesktopClient,
        has_vision: bool,
    ) -> Option<(String, Option<ImageRef>)> {
        // Prefer the warm frame the poller keeps fresh; fall back to a live snapshot when
        // the watcher is absent or has not captured yet (daemon still booting, or off).
        let warm = self.watcher.lock().unwrap().clone().and_then(|w| w.latest());
        let frame: Arc<WarmFrame> = match warm {
            Some(f) => f,
            None => {
                let (resp, binary) = client.call("desktop_snapshot", json!({})).ok()?;
                if !resp.ok {
                    return None;
                }
                Arc::new(DesktopFrameWatcher::parse_snapshot(&resp, &binary))
            }
        };
        let sw = frame.screen_width;
        let sh = frame.screen_height;
        let capture_id = frame.capture_id;
        let revision = frame.revision;
        let focused = frame.focused_window_title.as_str();
        let win_lines = frame.window_lines.as_str();
        let app_count = frame.app_count;
        // parse_snapshot sets the sha exactly when the PNG magic check passed.
        let sha = (!frame.sha256_hex.is_empty()).then(|| frame.sha256_hex.clone());
        let state_sig = format!("{sw}x{sh}|{focused}|{win_lines}");
        let mut st = self.state.lock().unwrap();
        let frame_changed = sha.is_some() && sha.as_deref() != Some(st.last_image_sha256.as_str());
        let unchanged = st.observed_once && st.last_state_sig == state_sig;
        let mut block = String::new();
        if unchanged {
            block.push_str(&format!(
                "\n\n<desktop-live unchanged=\"true\" screen=\"{sw}x{sh}\" revision=\"{revision}\" capture_id=\"{capture_id}\" apps=\"{app_count}\"/>"
            ));
        } else {
            let focused_attr = if focused.is_empty() {
                String::new()
            } else {
                format!(" focused=\"{focused}\"")
            };
            block.push_str(&format!(
                "\n\n<desktop-live screen=\"{sw}x{sh}\" revision=\"{revision}\" capture_id=\"{capture_id}\" apps=\"{app_count}\"{focused_attr}>"
            ));
            if app_count == 0 {
                block.push_str("(no application windows open; use desktop_launch to start one)\n");
            } else {
                block.push_str(win_lines);
            }
            block.push_str("</desktop-live>");
        }
        st.observed_once = true;
        st.last_state_sig = state_sig;
        if revision > 0 {
            st.last_revision = revision;
        }
        if capture_id > 0 {
            st.last_capture_id = capture_id;
        }
        if let Some(ref s) = sha {
            st.last_image_sha256 = s.clone();
        }
        drop(st);
        let attach = has_vision && app_count > 0 && frame_changed && sha.is_some();
        let image = attach.then(|| ImageRef {
            digest: sha.unwrap_or_default(),
            mime: "image/png".to_owned(),
            b64: base64::engine::general_purpose::STANDARD.encode(&frame.png),
        });
        Some((block, image))
    }
}

fn is_grounded_coord_method(method: &str) -> bool {
    matches!(method, "desktop_click" | "desktop_drag" | "desktop_scroll")
}

/// Pull fresh capture_id/revision from desktopd into the perceiver anchor.
fn refresh_grounding(client: &dyn DesktopClient, perceiver: &DesktopPerceiver) -> bool {
    match client.call("desktop_snapshot", json!({})) {
        Ok((resp, _)) if resp.ok => {
            let capture_id = json_i64(&resp.data, "capture_id");
            perceiver.record_frame("", resp.revision, capture_id);
            perceiver.last_capture_id() > 0
        }
        _ => false,
    }
}

/// Stamp the freshest capture_id/revision onto grounded coordinate verbs so a
/// bare {x,y} click works with zero model-side bookkeeping (upstream 9d90693).
fn stamp_grounding(
    client: &dyn DesktopClient,
    perceiver: &DesktopPerceiver,
    method: &str,
    wire: &mut Value,
) {
    if !is_grounded_coord_method(method) || !wire.is_object() {
        return;
    }
    if perceiver.last_capture_id() <= 0 && !refresh_grounding(client, perceiver) {
        return;
    }
    let last = perceiver.last_capture_id();
    if last <= 0 {
        return;
    }
    let given = json_i64(wire, "capture_id");
    if given > 0 && given >= last {
        return; // caller is already at (or ahead of) the anchor; keep explicit values
    }
    if let Some(obj) = wire.as_object_mut() {
        obj.insert("capture_id".to_owned(), json!(last));
        let revision = perceiver.last_revision();
        if revision > 0 {
            obj.insert("revision".to_owned(), json!(revision));
        }
    }
}

fn map_desktop_err(err: DesktopError) -> String {
    format!("desktopd {}: {}", wire_code(err.code), err.message)
}

/// Grounded call with one automatic refresh+retry when desktopd rejects the
/// capture anchor (stale_session / verification_failed).
fn call_with_grounding(
    client: &dyn DesktopClient,
    perceiver: Option<&DesktopPerceiver>,
    method: &str,
    wire: &Value,
) -> Result<(ResponseEnvelope, Vec<u8>), String> {
    let mut wire = wire.clone();
    if let Some(p) = perceiver {
        stamp_grounding(client, p, method, &mut wire);
    }
    match client.call(method, wire.clone()) {
        Ok((resp, binary)) => finish_desktop_call(perceiver, resp, binary),
        Err(err) => {
            let staleish = matches!(
                err.code,
                ErrorCode::StaleSession | ErrorCode::VerificationFailed
            ) || err.message.contains("capture_id");
            if let Some(p) = perceiver
                && staleish
                && is_grounded_coord_method(method)
                && refresh_grounding(client, p)
            {
                if let Some(obj) = wire.as_object_mut() {
                    obj.insert("capture_id".to_owned(), json!(p.last_capture_id()));
                    let revision = p.last_revision();
                    if revision > 0 {
                        obj.insert("revision".to_owned(), json!(revision));
                    }
                }
                return match client.call(method, wire) {
                    Ok((resp, binary)) => finish_desktop_call(perceiver, resp, binary),
                    Err(e2) => Err(map_desktop_err(e2)),
                };
            }
            Err(map_desktop_err(err))
        }
    }
}

fn finish_desktop_call(
    perceiver: Option<&DesktopPerceiver>,
    resp: ResponseEnvelope,
    binary: Vec<u8>,
) -> Result<(ResponseEnvelope, Vec<u8>), String> {
    if !resp.ok {
        return Err(match resp.error {
            Some(e) => format!("desktopd {}: {}", wire_code(e.code), e.message),
            None => "desktopd returned ok=false without an error".to_owned(),
        });
    }
    if let Some(p) = perceiver {
        p.record_frame("", resp.revision, json_i64(&resp.data, "capture_id"));
    }
    Ok((resp, binary))
}

/// One-round-trip post-action observation (upstream d7a86a3): merge the change
/// verdict into the tool output and attach exactly one fresh PNG — settled
/// snapshot when something moved, gridded frame when nothing did (or the model
/// asked for grid). Observation failures are silent: the action already happened.
#[allow(clippy::too_many_arguments)]
fn observe_after_action(
    client: &dyn DesktopClient,
    perceiver: Option<&DesktopPerceiver>,
    out: &mut Value,
    base_revision: u64,
    observe_ms: u64,
    settle_ms: u64,
    want_grid: bool,
    allow_auto_grid: bool,
    cap_bytes: usize,
) -> Option<Vec<u8>> {
    if observe_ms == 0 {
        return None;
    }
    let req = json!({"timeout_ms": observe_ms, "poll_ms": 80, "include_png": true});
    let (obs, obs_binary) = match client.call("desktop_detect_change", req) {
        Ok(pair) => pair,
        Err(_) => return None,
    };
    if !obs.ok {
        return None;
    }
    let changed = obs.data.get("changed").and_then(Value::as_bool).unwrap_or(false);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("changed".to_owned(), json!(changed));
        for key in ["change_ratio", "changed_pixels", "bbox"] {
            if let Some(v) = obs.data.get(key) {
                obj.insert(key.to_owned(), v.clone());
            }
        }
    }
    let mut frame: Vec<u8> = obs_binary;
    let mut fresh_revision = if obs.revision > 0 { obs.revision } else { base_revision };
    let mut fresh_capture = json_i64(&obs.data, "capture_id");
    if fresh_capture <= 0 {
        fresh_capture = json_i64(out, "capture_id");
    }
    if changed && settle_ms > 0 && !want_grid {
        std::thread::sleep(Duration::from_millis(settle_ms.clamp(50, 2000)));
        if let Ok((snap, snap_binary)) = client.call("desktop_snapshot", json!({}))
            && snap.ok
            && !snap_binary.is_empty()
        {
            frame = snap_binary;
            if snap.revision > 0 {
                fresh_revision = snap.revision;
            }
            let cid = json_i64(&snap.data, "capture_id");
            if cid > 0 {
                fresh_capture = cid;
            }
        }
    }
    if ((allow_auto_grid && !changed) || want_grid)
        && let Ok((grid, grid_binary)) =
            client.call("desktop_screenshot", json!({"grid": true, "grid_step": 100}))
        && grid.ok
        && !grid_binary.is_empty()
    {
        frame = grid_binary;
        if grid.revision > 0 {
            fresh_revision = grid.revision;
        }
        let cid = json_i64(&grid.data, "capture_id");
        if cid > 0 {
            fresh_capture = cid;
        }
        if let Some(obj) = out.as_object_mut() {
            obj.insert("grid".to_owned(), json!(true));
        }
    }
    if let Some(obj) = out.as_object_mut() {
        obj.insert("revision".to_owned(), json!(fresh_revision));
        if fresh_capture > 0 {
            obj.insert("capture_id".to_owned(), json!(fresh_capture));
        }
    }
    if let Some(p) = perceiver {
        p.record_frame("", fresh_revision, fresh_capture);
    }
    if has_png_magic(&frame) && frame.len() <= cap_bytes {
        if let Some(p) = perceiver {
            p.record_frame(&sha256_hex(&frame), fresh_revision, fresh_capture);
        }
        return Some(frame);
    }
    None
}

/// Atomic multi-step `desktop_act` (upstream 9d90693): every non-wait step is a
/// budgeted grounded verb; the net effect is observed exactly once at the end.
fn desktop_act_call(
    client: &dyn DesktopClient,
    budget: &DesktopActionBudget,
    cap_bytes: usize,
    perceiver: Option<Arc<DesktopPerceiver>>,
    args: &Value,
) -> Result<String, String> {
    let steps = args
        .get("steps")
        .and_then(Value::as_array)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "desktop_act requires a non-empty 'steps' array".to_owned())?;
    if steps.len() > 16 {
        return Err("desktop_act accepts at most 16 steps".to_owned());
    }
    let observe_ms = args
        .get("observe_ms")
        .and_then(Value::as_i64)
        .unwrap_or(1500)
        .clamp(0, 15000) as u64;
    let settle_ms = args
        .get("settle_ms")
        .and_then(Value::as_i64)
        .unwrap_or(250)
        .clamp(0, 2000) as u64;
    let want_grid = args.get("grid").and_then(Value::as_bool).unwrap_or(false);

    let local_perceiver;
    let perc: &DesktopPerceiver = match &perceiver {
        Some(p) => p.as_ref(),
        None => {
            local_perceiver = DesktopPerceiver::new();
            &local_perceiver
        }
    };

    let mut results: Vec<Value> = Vec::new();
    let mut executed = 0usize;
    let mut last_revision = perc.last_revision();
    for (i, step) in steps.iter().enumerate() {
        let obj = step
            .as_object()
            .ok_or_else(|| format!("desktop_act step {i} must be an object"))?;
        let action = obj.get("action").and_then(Value::as_str).unwrap_or("").to_owned();
        if action == "wait" {
            let ms = obj.get("ms").and_then(Value::as_i64).unwrap_or(150).clamp(1, 5000);
            std::thread::sleep(Duration::from_millis(ms as u64));
            results.push(json!({"step": i, "action": "wait", "ok": true}));
            executed += 1;
            continue;
        }
        let method = match action.as_str() {
            "click" => "desktop_click",
            "drag" => "desktop_drag",
            "type" => "desktop_type",
            "key" => "desktop_key",
            "scroll" => "desktop_scroll",
            "focus" => "desktop_focus",
            "launch" => "desktop_launch",
            _ => return Err(format!("desktop_act step {i} has unknown action '{action}'")),
        };
        budget.try_consume()?;
        let mut wire = strip_nulls(step);
        if let Some(w) = wire.as_object_mut() {
            w.remove("action");
        }
        match call_with_grounding(client, Some(perc), method, &wire) {
            Ok((resp, _)) => {
                last_revision = resp.revision;
                results.push(json!({"step": i, "action": action, "ok": true}));
                executed += 1;
            }
            Err(e) => {
                return Err(format!(
                    "desktop_act step {i} ({action}): {e} — {executed} step(s) already executed"
                ));
            }
        }
    }

    let mut out = json!({
        "ok": true,
        "steps_executed": executed,
        "results": results,
        "revision": last_revision,
    });
    let mut markers: Vec<String> = Vec::new();
    if observe_ms > 0
        && let Some(png) = observe_after_action(
            client,
            Some(perc),
            &mut out,
            last_revision,
            observe_ms,
            settle_ms,
            want_grid,
            true,
            cap_bytes,
        )
    {
        markers.push(image_marker_line(&png));
    }
    let mut text = serde_json::to_string(&out).map_err(|e| e.to_string())?;
    for m in markers {
        text.push('\n');
        text.push_str(&m);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ariadne_desktop::{DesktopError, ErrorCode, PROTOCOL_VERSION, ResponseEnvelope};
    use ariadne_desktop::DesktopFrameWatcher;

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

    // ---------- W20 test harness: per-method fake desktopd pod ----------

    fn ok_envelope(data: Value, revision: u64) -> ResponseEnvelope {
        ResponseEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "r".to_owned(),
            ok: true,
            revision,
            data,
            error: None,
        }
    }

    type PodHandler = Box<dyn Fn() -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> + Send + Sync>;

    #[derive(Default)]
    struct PodState {
        calls: Mutex<Vec<(String, Value)>>,
        responses: Mutex<std::collections::HashMap<String, PodHandler>>,
    }

    struct PodClient {
        state: Arc<PodState>,
    }

    impl DesktopClient for PodClient {
        fn call(
            &self,
            method: &str,
            params: Value,
        ) -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> {
            self.state.calls.lock().unwrap().push((method.to_owned(), params));
            let guard = self.state.responses.lock().unwrap();
            match guard.get(method) {
                Some(h) => h(),
                None => Err(DesktopError {
                    code: ErrorCode::NotFound,
                    message: format!("unhandled method {method}"),
                }),
            }
        }
    }

    struct FakePod {
        client: Arc<PodClient>,
        state: Arc<PodState>,
    }

    impl FakePod {
        fn new() -> Self {
            let state = Arc::new(PodState::default());
            Self {
                client: Arc::new(PodClient {
                    state: Arc::clone(&state),
                }),
                state,
            }
        }

        fn with<F>(self, method: &str, h: F) -> Self
        where
            F: Fn() -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> + Send + Sync + 'static,
        {
            self.state
                .responses
                .lock()
                .unwrap()
                .insert(method.to_owned(), Box::new(h));
            self
        }

        fn calls(&self) -> std::sync::MutexGuard<'_, Vec<(String, Value)>> {
            self.state.calls.lock().unwrap()
        }
    }

    // ---------- W20 fixtures ----------

    /// Header-prefixed deterministic payload: the perceiver only checks PNG magic
    /// and hashes bytes, so this is sufficient and stable across runs.
    fn png_fixture(w: u32, h: u32) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        out.extend_from_slice(&(w as u64).to_be_bytes());
        out.extend_from_slice(&(h as u64).to_be_bytes());
        out
    }

    fn digest_of_png(bytes: &[u8]) -> String {
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn snapshot_data() -> Value {
        json!({
            "screen_width": 1920, "screen_height": 1080,
            "focused_window_title": "Firefox",
            "capture_id": 42,
            "windows": [
                {"id": 3, "title": "i3bar", "x": 0, "y": 0, "w": 1920, "h": 24,
                 "visible": true, "focused": false},
                {"id": 7, "title": "Firefox", "x": 100, "y": 50, "w": 800, "h": 600,
                 "visible": true, "focused": true}
            ]
        })
    }

    #[test]
    fn perceiver_unchanged_turn_costs_no_image_and_dedups() {
        let pod = FakePod::new().with("desktop_snapshot", || {
            Ok((ok_envelope(snapshot_data(), 5), png_fixture(1, 1)))
        });
        let perc = DesktopPerceiver::new();
        let (block, image) = perc.perceive_turn(&*pod.client, false).expect("perception");
        assert!(block.contains("<desktop-live screen=\"1920x1080\""));
        assert!(block.contains("Firefox"));
        assert!(!block.contains("i3bar"), "bar windows must be filtered out");
        assert!(image.is_none(), "no image attached without vision");

        let (block2, image2) = perc.perceive_turn(&*pod.client, true).expect("perception");
        // Same bytes + same state: no fresh attachment even with vision.
        assert!(image2.is_none());
        assert!(
            block2.contains("unchanged=\"true\""),
            "identical turn collapses to a stub"
        );
        assert_eq!(perc.last_capture_id(), 42);
    }

    #[test]
    fn perceiver_attaches_image_when_frame_changes() {
        let mut pod = FakePod::new().with("desktop_snapshot", || {
            Ok((ok_envelope(snapshot_data(), 5), png_fixture(1, 1)))
        });
        let perc = DesktopPerceiver::new();
        let (_, image) = perc.perceive_turn(&*pod.client, true).expect("perception");
        assert!(image.is_some());
        assert!(!image.unwrap().digest.is_empty());

        // New frame bytes -> new attachment.
        pod = pod.with("desktop_snapshot", || {
            Ok((ok_envelope(snapshot_data(), 5), png_fixture(2, 2)))
        });
        let (_, image2) = perc.perceive_turn(&*pod.client, true).expect("perception");
        assert_eq!(image2.unwrap().digest, digest_of_png(&png_fixture(2, 2)));
    }

    struct SnapshotFake {
        binary: Vec<u8>,
    }

    impl DesktopClient for SnapshotFake {
        fn call(
            &self,
            _method: &str,
            _params: Value,
        ) -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> {
            Ok((ok_envelope(snapshot_data(), 5), self.binary.clone()))
        }
    }

    #[test]
    fn warm_frame_parse_snapshot_extracts_perceive_fields() {
        // A synthetic desktop_snapshot reply with a known window set and a tiny PNG — the
        // Rust mirror of upstream tests/desktop_tools_test.cpp section N.
        let resp = ok_envelope(
            json!({
                "screen_width": 1920, "screen_height": 1080, "capture_id": 99,
                "focused_window_title": "chess.com",
                "windows": [
                    {"id": 5, "title": "chess.com - Chromium", "visible": true, "focused": true,
                     "x": 0, "y": 0, "w": 1920, "h": 1080},
                    {"id": 1, "title": "i3bar", "visible": true, "focused": false,
                     "x": 0, "y": 0, "w": 1920, "h": 30}
                ]
            }),
            77,
        );
        let binary = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
        let f = DesktopFrameWatcher::parse_snapshot(&resp, &binary);
        assert_eq!(f.revision, 77, "watcher frame carries the daemon revision");
        assert_eq!(f.capture_id, 99, "watcher frame carries the capture id");
        assert_eq!(
            (f.screen_width, f.screen_height),
            (1920, 1080),
            "watcher frame carries screen size"
        );
        assert_eq!(
            f.focused_window_title, "chess.com",
            "watcher frame carries the focused title"
        );
        assert_eq!(f.app_count, 1, "watcher frame counts only visible non-i3bar windows");
        assert!(
            f.window_lines.contains("chess.com - Chromium"),
            "watcher frame renders the window line"
        );
        assert!(!f.window_lines.contains("i3bar"), "bar windows must be filtered out");
        assert_eq!(f.sha256_hex, digest_of_png(&binary), "frame sha covers the PNG bytes");

        // focus fallback + focused-only line, matching the live path exactly.
        let resp2 = ok_envelope(json!({"focus": "term", "windows": []}), 3);
        let f2 = DesktopFrameWatcher::parse_snapshot(&resp2, &[]);
        assert_eq!(f2.focused_window_title, "term", "focus falls back to the short key");
        assert_eq!(f2.app_count, 1, "a focused window with no visible apps still counts");
        assert!(
            f2.window_lines.contains("- [FOCUSED] \"term\""),
            "focused-only line matches the live path"
        );
        assert!(f2.sha256_hex.is_empty(), "no PNG magic means no sha");
    }

    #[test]
    fn watcher_poll_once_publishes_and_stop_is_idempotent() {
        let client: Arc<dyn DesktopClient> = Arc::new(SnapshotFake { binary: png_fixture(1, 1) });
        let watcher = Arc::new(DesktopFrameWatcher::new(client));
        assert!(!watcher.has_frame(), "no frame before the first poll");
        assert!(watcher.poll_once(), "poll_once publishes on a healthy daemon");
        assert!(watcher.has_frame());
        let f = watcher.latest().expect("published frame");
        assert_eq!(f.capture_id, 42);
        assert_eq!(f.app_count, 1);
        assert!(!f.png.is_empty(), "PNG bytes ride along in the warm frame");
        assert_eq!(watcher.captured_count(), 1);
        assert_eq!(watcher.interval(), ariadne_desktop::DEFAULT_POLL_INTERVAL);
        watcher.start();
        watcher.start(); // idempotent: a second start is a no-op
        watcher.stop();
        watcher.stop(); // safe to call twice, and when never started again
    }

    #[test]
    fn perceive_turn_reads_warm_frame_without_touching_the_client() {
        let client: Arc<dyn DesktopClient> = Arc::new(SnapshotFake { binary: png_fixture(1, 1) });
        let watcher = Arc::new(DesktopFrameWatcher::new(client));
        assert!(watcher.poll_once());
        let perc = DesktopPerceiver::new();
        perc.set_watcher(Arc::clone(&watcher));
        // The live client fails outright — the warm path must not need it at all.
        let dead: Arc<dyn DesktopClient> = Arc::new(FakeDesktop {
            seen: Mutex::new(Vec::new()),
            binary: Vec::new(),
            fail: true,
        });
        let (block, image) = perc.perceive_turn(&*dead, true).expect("warm perception");
        assert!(block.contains("<desktop-live screen=\"1920x1080\""));
        assert!(block.contains("Firefox"));
        let img = image.expect("fresh warm frame attaches with vision");
        assert_eq!(img.digest, digest_of_png(&png_fixture(1, 1)));
        assert_eq!(perc.last_capture_id(), 42);
    }

    #[test]
    fn grounding_stamps_capture_id_on_bare_click_and_keeps_explicit_values() {
        let perc = DesktopPerceiver::new();
        perc.record_frame("", 5, 42);
        let pod = FakePod::new();
        let mut wire = json!({"x": 100, "y": 50});
        stamp_grounding(&*pod.client, &perc, "desktop_click", &mut wire);
        assert_eq!(wire["capture_id"], json!(42));
        assert_eq!(wire["revision"], json!(5));

        // Explicit capture_id at/above the anchor wins untouched.
        let mut explicit = json!({"x": 1, "y": 1, "capture_id": 99});
        stamp_grounding(&*pod.client, &perc, "desktop_click", &mut explicit);
        assert_eq!(explicit["capture_id"], json!(99));
        assert!(explicit.get("revision").is_none());

        // Non-coordinate methods are never stamped.
        let mut other = json!({"text": "hi"});
        stamp_grounding(&*pod.client, &perc, "desktop_type", &mut other);
        assert!(other.get("capture_id").is_none());
    }

    #[test]
    fn grounding_retries_once_on_stale_session() {
        let perc = DesktopPerceiver::new(); // empty anchor -> refresh path
        let attempts = Arc::new(AtomicUsize::new(0));
        let a2 = Arc::clone(&attempts);
        let pod = FakePod::new()
            .with("desktop_click", move || {
                if a2.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(DesktopError {
                        code: ErrorCode::StaleSession,
                        message: "capture stale".to_owned(),
                    })
                } else {
                    Ok((ok_envelope(json!({"capture_id": 43}), 6), vec![]))
                }
            })
            .with("desktop_snapshot", || {
                Ok((ok_envelope(snapshot_data(), 5), vec![]))
            });
        let wire = json!({"x": 10, "y": 20});
        let (resp, _) = call_with_grounding(&*pod.client, Some(&perc), "desktop_click", &wire)
            .expect("retry succeeds after refresh");
        assert!(resp.ok);
        // The refreshed snapshot anchored the retry at capture 42 (checked below);
        // the successful action's own frame (capture 43) then advances the anchor.
        assert_eq!(perc.last_capture_id(), 43);
        let calls = pod.calls();
        let attempts: Vec<&(String, Value)> =
            calls.iter().filter(|(_, a)| a.to_string().contains("\"x\":10")).collect();
        assert_eq!(attempts.len(), 2, "one retry only");
        assert!(attempts[1].1.to_string().contains("\"capture_id\":42"));
    }

    #[test]
    fn post_action_observations_merge_verdict_and_attach_one_png() {
        let perc = DesktopPerceiver::new();
        let mut out = json!({"ok": true});
        let pod = FakePod::new()
            .with("desktop_detect_change", || {
                Ok((
                    ok_envelope(
                        json!({"changed": true, "change_ratio": 0.42, "capture_id": 43}),
                        6,
                    ),
                    vec![],
                ))
            })
            .with("desktop_snapshot", || {
                Ok((ok_envelope(snapshot_data(), 5), png_fixture(2, 2)))
            });
        let png = observe_after_action(
            &*pod.client,
            Some(&perc),
            &mut out,
            0,
            1500,
            100,
            false,
            true,
            1 << 20,
        );
        assert_eq!(out["changed"], json!(true));
        assert_eq!(out["change_ratio"], json!(0.42));
        // The settled snapshot wins the anchor: capture_id 42 / revision 5.
        assert_eq!(out["capture_id"], json!(42));
        assert!(png.is_some(), "settled snapshot attached after change");
        assert_eq!(perc.last_revision(), 5, "anchor advanced to the settled frame");
    }

    #[test]
    fn post_action_no_change_grids_the_frame() {
        let perc = DesktopPerceiver::new();
        let mut out = json!({"ok": true});
        let pod = FakePod::new()
            .with("desktop_detect_change", || {
                Ok((
                    ok_envelope(json!({"changed": false, "change_ratio": 0.0, "capture_id": 43}), 6),
                    vec![],
                ))
            })
            .with("desktop_screenshot", || {
                Ok((ok_envelope(snapshot_data(), 7), png_fixture(3, 3)))
            });
        let png = observe_after_action(
            &*pod.client,
            Some(&perc),
            &mut out,
            0,
            1200,
            0,
            false,
            true,
            1 << 20,
        );
        assert_eq!(out["changed"], json!(false));
        assert_eq!(out["grid"], json!(true));
        assert!(png.is_some(), "gridded frame attached for coordinate follow-ups");
    }

    #[test]
    fn desktop_act_batches_steps_with_one_observation() {
        let pod = FakePod::new()
            .with("desktop_snapshot", || {
                Ok((ok_envelope(snapshot_data(), 5), png_fixture(2, 2)))
            })
            .with("desktop_click", || Ok((ok_envelope(json!({"capture_id": 43}), 6), vec![])))
            .with("desktop_type", || Ok((ok_envelope(json!({"capture_id": 43}), 7), vec![])))
            .with("desktop_detect_change", || {
                Ok((
                    ok_envelope(json!({"changed": true, "change_ratio": 0.5, "capture_id": 9}), 8),
                    vec![],
                ))
            });
        let budget = DesktopActionBudget::new(4);
        let perc = Arc::new(DesktopPerceiver::new());
        let args = json!({
            "steps": [
                {"action": "click", "x": 100, "y": 50},
                {"action": "type", "text": "hello"},
                {"action": "wait", "ms": 1}
            ],
            "observe_ms": 1000,
            "settle_ms": 60
        });
        let text = desktop_act_call(&*pod.client, &budget, 1 << 20, Some(perc), &args)
            .expect("act succeeds");
        assert!(text.contains("\"steps_executed\":3"));
        assert!(text.contains("[[IMAGE"));
        // Wait is unbudgeted; the two mutating verbs consume exactly 2 of 4.
        assert_eq!(budget.used(), 2);
    }

    #[test]
    fn desktop_act_failure_reports_partial_progress() {
        let pod = FakePod::new()
            .with("desktop_click", || Ok((ok_envelope(json!({"capture_id": 43}), 6), vec![])))
            .with("desktop_type", || {
                Err(DesktopError {
                    code: ErrorCode::CommandFailed,
                    message: "bad key".to_owned(),
                })
            });
        let budget = DesktopActionBudget::new(4);
        let args = json!({
            "steps": [
                {"action": "click", "x": 100, "y": 50},
                {"action": "type", "text": "hi"},
                {"action": "wait", "ms": 1}
            ],
            "observe_ms": 0
        });
        let err = desktop_act_call(&*pod.client, &budget, 1 << 20, None, &args)
            .expect_err("act fails");
        assert!(err.contains("step 1"), "{err}");
        assert!(err.contains("1 step(s) already executed"), "{err}");
    }

    #[test]
    fn desktop_act_rejects_bad_input() {
        let pod = FakePod::new();
        let budget = DesktopActionBudget::new(4);
        assert!(desktop_act_call(&*pod.client, &budget, 1 << 20, None, &json!({"steps": []})).is_err());
        assert!(
            desktop_act_call(
                &*pod.client,
                &budget,
                1 << 20,
                None,
                &json!({"steps": [{"action": "teleport"}]}),
            )
            .is_err()
        );
    }

    #[test]
    fn observe_failure_is_silent_and_never_hides_the_action_result() {
        let mut out = json!({"ok": true});
        let pod = FakePod::new().with("desktop_detect_change", || {
            Err(DesktopError {
                code: ErrorCode::Unavailable,
                message: "pod busy".to_owned(),
            })
        });
        let png = observe_after_action(&*pod.client, None, &mut out, 0, 1500, 250, false, true, 1 << 20);
        assert!(png.is_none());
        assert_eq!(out["ok"], json!(true), "action result stands even if observation failed");
    }
}