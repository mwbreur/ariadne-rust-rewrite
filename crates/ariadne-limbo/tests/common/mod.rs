//! Shared fixtures for the ariadne-limbo lifecycle suite (Wave 8 #32): in-process fake
//! llama-server, ephemeral-port helper, self-cleaning temp home, child reaper. Included as
//! `mod common;` from each lifecycle test binary (all `#![cfg(unix)]`). Every helper tears itself
//! down — no test may leak ports, files or child processes.
#![allow(dead_code)] // each lifecycle binary includes this module; not every fixture is used by all.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use ariadne_limbo::stack::Stack;

/// Fake llama-server on 127.0.0.1:<ephemeral>: GET /health -> settable status, GET /metrics ->
/// settable Prometheus body. Sequential probes only. Never binds a default port (real boxes have
/// listeners there). Shutdown flips the flag; the thread notices within ~5 ms and is joined.
pub struct FakeServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    health_status: Arc<AtomicU8>,
    metrics_body: Arc<Mutex<String>>,
    handle: Option<JoinHandle<()>>,
}

impl FakeServer {
    pub fn start(health_status: u16, metrics_body: &str) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("fake server bind :0");
        let port = listener.local_addr().expect("local addr").port();
        listener.set_nonblocking(true).expect("nonblocking accept");
        let shutdown = Arc::new(AtomicBool::new(false));
        let health_status = Arc::new(AtomicU8::new(health_status as u8));
        let metrics_body = Arc::new(Mutex::new(metrics_body.to_string()));
        let (sd, hs, mb) = (shutdown.clone(), health_status.clone(), metrics_body.clone());
        let handle = std::thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        serve(&mut stream, &hs, &mb);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        FakeServer { port, shutdown, health_status, metrics_body, handle: Some(handle) }
    }

    pub fn port(&self) -> i32 {
        self.port as i32
    }

    pub fn set_health(&self, status: u16) {
        self.health_status.store(status as u8, Ordering::Relaxed);
    }

    pub fn set_metrics(&self, body: &str) {
        *self.metrics_body.lock().unwrap() = body.to_string();
    }

    /// Flip the shutdown flag and join the server thread (bounded ~5 ms).
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve(stream: &mut TcpStream, health: &AtomicU8, metrics: &Mutex<String>) {
    // Read the request head until the blank line; a GET body is never needed. 16 KiB cap.
    let mut buf = [0u8; 1024];
    let mut head: Vec<u8> = Vec::new();
    let mut end_of_head = false;
    while !end_of_head && head.len() < 16 * 1024 {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                head.extend_from_slice(&buf[..n]);
                end_of_head = head.windows(4).any(|w| w == b"\r\n\r\n");
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let request = text.lines().next().unwrap_or("");
    let path = request.split(' ').nth(1).unwrap_or("");
    if path.starts_with("/health") {
        respond(stream, health.load(Ordering::Relaxed) as u16, b"ok");
    } else if path.starts_with("/metrics") {
        let body = metrics.lock().unwrap().clone();
        respond(stream, 200, body.as_bytes());
    } else {
        respond(stream, 404, b"not found");
    }
}

fn respond(stream: &mut TcpStream, status: u16, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
}

/// Ephemeral port nobody listens on: bind :0, read the number, drop. The suite never probes
/// default ports — something real may listen there on this machine.
pub fn free_port() -> i32 {
    let l = TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
    l.local_addr().expect("ephemeral addr").port() as i32
}

static TMP_SEQ: AtomicU8 = AtomicU8::new(0);

/// Temp ariadne home (run/logs/models/slots pre-created), removed on drop. Tests never touch
/// ~/ariadne or ~/.daedalus; fixtures write their own stack.conf before any load_conf, so the
/// legacy import and DEFAULT_CONF paths stay out of reach.
pub struct TmpHome {
    pub home: PathBuf,
    pub paths: ariadne_limbo::stack_conf::Paths,
}

impl TmpHome {
    pub fn new(tag: &str) -> TmpHome {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let home = std::env::temp_dir().join(format!("limbo-life-{}-{}-{}", std::process::id(), n, tag));
        let paths = ariadne_limbo::stack_conf::Paths::new(&home);
        for dir in [paths.run(), paths.logs(), paths.models(), paths.slots()] {
            std::fs::create_dir_all(&dir).expect("tmp home dirs");
        }
        TmpHome { home, paths }
    }

    /// Write stack.conf from KEY=VALUE lines and parse it back through the real load_conf —
    /// fixtures go through the shipped parser, never a hand-built Values map.
    pub fn write_conf(&self, lines: &[&str]) -> ariadne_limbo::stack_conf::StackConf {
        std::fs::write(self.paths.conf(), format!("{}\n", lines.join("\n"))).expect("write stack.conf");
        ariadne_limbo::stack_conf::load_conf(&self.paths, false).0
    }
}

impl Drop for TmpHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Kills and reaps one spawned child on drop even when a test panics mid-assert: zero process
/// leaks is a suite invariant. stop_one owns the CONT/TERM/KILL ladder; settle_exit guarantees the
/// pid ends Exited (reaped) or Gone — never a zombie. pid 0 = nothing to guard.
pub struct ChildGuard {
    stack: Stack,
    name: String,
    pid: i32,
}

impl ChildGuard {
    pub fn new(stack: Stack, name: &str, pid: i32) -> ChildGuard {
        ChildGuard { stack, name: name.to_string(), pid }
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.pid > 0 {
            self.stack.stop_one(&self.name, 0.2);
            let _ = ariadne_limbo::spawn::settle_exit(self.pid, 1000);
        }
    }
}