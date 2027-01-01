//! The warm-frame poller (upstream RC-0.3.0 `686bac7`): a background thread that keeps the
//! freshest `desktop_snapshot` of the desktopd runtime so `perceive_turn()` never pays a
//! capture round-trip on the turn boundary.
//!
//! Why: observation without the poller is stop-and-shoot — one `desktop_snapshot` per turn,
//! and the PNG is attached only when the screen changed. Between turns the agent is blind.
//! This watcher holds a small ring of recent captures and publishes the newest into a cell;
//! `perceive_turn()` reads the cell instead of calling the daemon. The capture latency moves
//! off the turn boundary and onto the poller thread.
//!
//! Concurrency: `DesktopClient::call` opens its own connection per call (the trait is
//! `Send + Sync` with no shared mutable state), so the poller can share the runtime client —
//! unlike the C++ reference, whose client was documented not-thread-safe and therefore owned
//! its own. One publisher (the poller thread) writes the cell; readers (the agent thread)
//! take an `Arc<WarmFrame>` out of it. The ring is guarded by a mutex because it is a
//! control-plane structure kept for diagnostics, not a hot path — a mutex here is simpler
//! and cheaper than a lock-free ring at ~2 fps.
//!
//! Lifetime: `start()` spawns the thread; `stop()` sets the stop flag, joins the thread, and
//! is safe to call twice or when never started. `Drop` stops the watcher, so the poller
//! thread never outlives the watcher. Readers hold the published frame for as long as the
//! returned `Arc` lives.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{DesktopClient, ResponseEnvelope};

/// The poll interval: ~2 fps — fresh enough for turn-boundary perception, cheap enough to
/// run forever (upstream `interval_` default).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// One captured frame, as published by the poller and consumed by `perceive_turn()`.
#[derive(Debug, Clone)]
pub struct WarmFrame {
    /// Daemon revision at capture time.
    pub revision: u64,
    /// Daemon capture id (the auto-grounding anchor for coordinate verbs).
    pub capture_id: i64,
    pub screen_width: i64,
    pub screen_height: i64,
    /// `focused_window_title`, falling back to `focus`.
    pub focused_window_title: String,
    /// Pre-rendered `- id=… "title" (x y WxH)` lines, i3bar and invisible windows excluded.
    pub window_lines: String,
    /// Visible application windows (i3bar excluded).
    pub app_count: i64,
    /// Raw PNG bytes (empty when the daemon sent none or no PNG magic).
    pub png: Vec<u8>,
    /// Hex sha256 of `png`, empty when `png` is empty.
    pub sha256_hex: String,
    pub captured_at: Instant,
}

struct WatcherInner {
    client: Arc<dyn DesktopClient>,
    interval: Duration,
    stop_flag: AtomicBool,
    /// The published newest frame. One publisher (the poller thread), many readers (agent).
    cell: Mutex<Option<Arc<WarmFrame>>>,
    /// Recent frames kept for diagnostics; depth-capped like the upstream ring.
    ring: Mutex<VecDeque<Arc<WarmFrame>>>,
    captured_count: std::sync::atomic::AtomicU64,
}

const RING_DEPTH: usize = 4;
const BACKOFF_MIN: Duration = Duration::from_millis(200);
const BACKOFF_MAX: Duration = Duration::from_secs(5);
/// Sleep granularity inside one poll interval, so `stop()` joins within ~50 ms.
const WAKE_STEP: Duration = Duration::from_millis(50);

/// The warm-frame poller. Construct with a client, then `start()`; `stop()` (or drop) joins.
/// Not copyable — it owns a thread and the published cell.
pub struct DesktopFrameWatcher {
    inner: Arc<WatcherInner>,
    running: AtomicBool,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl DesktopFrameWatcher {
    pub fn new(client: Arc<dyn DesktopClient>) -> Self {
        Self::with_interval(client, DEFAULT_POLL_INTERVAL)
    }

    pub fn with_interval(client: Arc<dyn DesktopClient>, interval: Duration) -> Self {
        Self {
            inner: Arc::new(WatcherInner {
                client,
                interval,
                stop_flag: AtomicBool::new(false),
                cell: Mutex::new(None),
                ring: Mutex::new(VecDeque::new()),
                captured_count: std::sync::atomic::AtomicU64::new(0),
            }),
            running: AtomicBool::new(false),
            handle: Mutex::new(None),
        }
    }

    /// Spawn the poller thread. The loop retries with backoff while the daemon is unreachable,
    /// so this always succeeds; idempotent — a second `start()` is a no-op.
    pub fn start(&self) -> bool {
        if self.running.swap(true, Ordering::SeqCst) {
            return true; // already started
        }
        self.inner.stop_flag.store(false, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        *self.handle.lock().unwrap() = Some(thread::spawn(move || run_loop(inner)));
        true
    }

    /// Signal the poller to stop and join it. Safe to call twice; safe when never started.
    pub fn stop(&self) {
        self.inner.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
        self.running.store(false, Ordering::SeqCst);
    }

    /// True once the poller has published at least one frame.
    pub fn has_frame(&self) -> bool {
        self.inner.cell.lock().unwrap().is_some()
    }

    /// The newest published frame, or `None` when none yet. The returned `Arc` pins the frame
    /// for as long as it lives, so the caller may hold it across the `perceive_turn()` call.
    pub fn latest(&self) -> Option<Arc<WarmFrame>> {
        self.inner.cell.lock().unwrap().clone()
    }

    /// How many frames the poller has captured since `start()` (diagnostics / tests).
    pub fn captured_count(&self) -> u64 {
        self.inner.captured_count.load(Ordering::Relaxed)
    }

    /// The poll interval the watcher is configured for (diagnostics / tests).
    pub fn interval(&self) -> Duration {
        self.inner.interval
    }

    /// One capture + publish, as the poller thread runs it. Exposed for tests: a test can
    /// drive the watcher without a live thread by calling this after injecting a client.
    /// Returns true when a frame was published.
    pub fn poll_once(&self) -> bool {
        let (resp, binary) = match self.inner.client.call("desktop_snapshot", json!({})) {
            Ok(pair) => pair,
            Err(_) => return false,
        };
        if !resp.ok {
            return false;
        }
        publish(&self.inner, Self::parse_snapshot(&resp, &binary));
        true
    }

    /// Parse a `desktop_snapshot` reply into a `WarmFrame`. Pure; testable without a daemon.
    /// This is the single field-extraction path shared by the poller and the perceiver's live
    /// fallback, so the warm frame and the cold snapshot can never drift apart.
    pub fn parse_snapshot(resp: &ResponseEnvelope, binary: &[u8]) -> WarmFrame {
        let data = &resp.data;
        let mut focused_window_title = str_field(data, "focused_window_title");
        if focused_window_title.is_empty() {
            focused_window_title = str_field(data, "focus");
        }

        // Mirror the perceiver's window enumeration exactly: skip i3bar, skip invisible,
        // count the rest, render the same "- id=… \"title\" (x y WxH)" lines.
        let mut window_lines = String::new();
        let mut app_count: i64 = 0;
        if let Some(windows) = data.get("windows").and_then(Value::as_array) {
            for wp in windows {
                let title = str_field(wp, "title");
                if title.contains("i3bar") {
                    continue;
                }
                if wp.get("visible").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                app_count += 1;
                let focused_flag = wp.get("focused").and_then(Value::as_bool).unwrap_or(false);
                window_lines.push_str(&format!(
                    "- id={}{} \"{}\" ({} {} {}x{})\n",
                    json_i64(wp, "id"),
                    if focused_flag { " [FOCUSED]" } else { "" },
                    title,
                    json_i64(wp, "x"),
                    json_i64(wp, "y"),
                    json_i64(wp, "w"),
                    json_i64(wp, "h"),
                ));
            }
        }
        if app_count == 0 && !focused_window_title.is_empty() && !focused_window_title.contains("i3bar") {
            app_count = 1;
            window_lines.push_str(&format!("- [FOCUSED] \"{focused_window_title}\"\n"));
        }

        let mut png = Vec::new();
        let mut sha256_hex = String::new();
        if has_png_magic(binary) {
            png = binary.to_vec();
            sha256_hex = Sha256::digest(binary).iter().map(|b| format!("{b:02x}")).collect();
        }

        WarmFrame {
            revision: resp.revision,
            capture_id: json_i64(data, "capture_id"),
            screen_width: json_i64(data, "screen_width"),
            screen_height: json_i64(data, "screen_height"),
            focused_window_title,
            window_lines,
            app_count,
            png,
            sha256_hex,
            captured_at: Instant::now(),
        }
    }
}

impl Drop for DesktopFrameWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Publish one frame into the cell and keep the ring depth-capped. Shared by `poll_once`
/// and the background loop so both paths publish identically.
fn publish(inner: &WatcherInner, frame: WarmFrame) {
    let shared = Arc::new(frame);
    *inner.cell.lock().unwrap() = Some(Arc::clone(&shared));
    inner.captured_count.fetch_add(1, Ordering::Relaxed);
    let mut ring = inner.ring.lock().unwrap();
    ring.push_back(shared);
    while ring.len() > RING_DEPTH {
        ring.pop_front();
    }
}

/// The poller loop body: capture, publish, sleep; retry with backoff while the daemon is
/// unreachable (booting, or socket gone). Sleeps in `WAKE_STEP` increments so `stop()` joins
/// promptly.
fn run_loop(inner: Arc<WatcherInner>) {
    let mut backoff = BACKOFF_MIN;
    while !inner.stop_flag.load(Ordering::SeqCst) {
        let result = inner.client.call("desktop_snapshot", json!({}));
        let (resp, binary) = match result {
            Ok(pair) if pair.0.ok => pair,
            _ => {
                // Daemon not up yet (or socket gone): back off and retry.
                sleep_until_stopped(&inner.stop_flag, backoff);
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
        };
        backoff = BACKOFF_MIN; // connected: reset

        publish(&inner, DesktopFrameWatcher::parse_snapshot(&resp, &binary));

        // Sleep until the next poll, but wake early if stop() is called.
        let deadline = Instant::now() + inner.interval;
        while !inner.stop_flag.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(WAKE_STEP);
        }
    }
}

fn sleep_until_stopped(stop_flag: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !stop_flag.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(WAKE_STEP.min(deadline - now));
    }
}

// The snapshot reply fields, kept beside the parser so the watcher and the perceiver cannot
// drift apart on field names (the same helpers as the tools-side live path).
fn has_png_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G'])
}

fn json_i64(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_owned()
}