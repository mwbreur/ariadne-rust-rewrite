//! Live end-to-end check of `DesktopFrameWatcher` against a running desktopd — the Rust
//! parity of upstream `tools/desktop_watcher_probe.cpp` (RC-0.3.0 `686bac7`). Not part of
//! the shipped binaries; a build/ smoke tool. Usage:
//!
//! ```text
//! cargo run -p ariadne-desktop --example desktop_watcher_probe -- [socket_path]
//! ```

#[cfg(unix)]
fn main() {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use ariadne_desktop::{
        DesktopClient, UnixSocketClient, default_socket_path, frame_watcher::DesktopFrameWatcher,
    };

    let socket: PathBuf = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);
    println!("socket: {}", socket.display());

    // 1. Direct client: does desktop_status answer?
    {
        let client = UnixSocketClient::new(&socket, Duration::from_millis(2500));
        match client.call("desktop_status", json!({})) {
            Ok((resp, _)) => {
                println!("desktop_status ok={} revision={}", resp.ok, resp.revision);
                if !resp.ok {
                    println!(
                        "  error: {}",
                        resp.error.map(|e| e.message).unwrap_or_else(|| "unknown".to_owned())
                    );
                    std::process::exit(1);
                }
            }
            Err(e) => {
                println!("  error: {}", e.message);
                std::process::exit(1);
            }
        }
    }

    // 2. Watcher: start it, wait for a frame, read it back.
    {
        let client = Arc::new(UnixSocketClient::new(&socket, Duration::from_millis(2500)));
        let watcher = DesktopFrameWatcher::new(client);
        watcher.start();
        // Give the poller a moment to capture (interval is 500 ms; allow up to 5 s).
        let mut got = false;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            if watcher.has_frame() {
                got = true;
                break;
            }
        }
        println!(
            "watcher.has_frame={} captured={}",
            got,
            watcher.captured_count()
        );
        if let Some(f) = watcher.latest() {
            println!(
                "  frame: {}x{} rev={} capture_id={} apps={} png={} sha={}",
                f.screen_width,
                f.screen_height,
                f.revision,
                f.capture_id,
                f.app_count,
                f.png.len(),
                if f.sha256_hex.is_empty() {
                    "(none)".to_owned()
                } else {
                    f.sha256_hex.chars().take(16).collect::<String>()
                }
            );
            if !f.window_lines.is_empty() {
                print!("  windows:\n{}", f.window_lines);
            }
        }
        watcher.stop();
        println!("watcher stopped cleanly");
    }

    println!("PROBE OK");
}

#[cfg(not(unix))]
fn main() {
    eprintln!("desktop_watcher_probe is a unix-socket smoke tool; run it on a Linux host");
}