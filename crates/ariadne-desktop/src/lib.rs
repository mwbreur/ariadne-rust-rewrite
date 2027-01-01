//! Wire protocol v1 for the existing C++20 `desktopd` pod (`ariadne-desktop`).
//!
//! Reference: `itsXactlY/ariadne-desktop` (`private/desktop`, `docs/desktop/PROTOCOL.md`).
//!
//! Framing (both directions):
//! - `metadata_length: u32` (little-endian)
//! - `binary_length: u32` (little-endian)
//! - `metadata` bytes (UTF-8 JSON envelope)
//! - `binary` bytes (optional; used only for PNG screenshots on `desktop_snapshot`)

pub mod transport;
pub mod frame_watcher;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

pub use transport::{TcpProxyClient, exchange_stream};
#[cfg(unix)]
pub use transport::UnixSocketClient;
pub use frame_watcher::{DEFAULT_POLL_INTERVAL, DesktopFrameWatcher, WarmFrame};

pub const PROTOCOL_VERSION: u32 = 1;
pub const HEADER_BYTES: usize = 8;
pub const MAX_METADATA_BYTES: usize = 1 << 20; // 1 MiB
pub const MAX_BINARY_BYTES: usize = 8 << 20; // 8 MiB
pub const MAX_FRAME_BYTES: usize = HEADER_BYTES + MAX_METADATA_BYTES + MAX_BINARY_BYTES;

/// Default `desktopd` Unix socket path on Linux hosts.
pub fn default_socket_path() -> PathBuf {
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".local/share/ariadne-desktop/run/desktop.sock");
    }
    PathBuf::from("/run/ariadne/desktop.sock")
}

/// Complete snake_case error code enumeration from `errors.hpp` / `PROTOCOL.md §7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unavailable,
    NotReady,
    ProtocolError,
    InvalidRequest,
    NotFound,
    StaleSession,
    Disconnected,
    Rejected,
    Timeout,
    VerificationFailed,
    Requested,
    Restarted,
    Shutdown,
    Busy,
    CommandFailed,
}

/// Action verification states from `PROTOCOL.md §6`.
///
/// Note: `Dispatched` means injected without verified postcondition; it is
/// never equivalent to `Verified`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ActionState {
    Rejected,
    Dispatched,
    Executed,
    Verified,
    Failed,
    Unknown,
}

impl ActionState {
    pub fn is_ok(self) -> bool {
        matches!(self, Self::Verified | Self::Executed | Self::Dispatched)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    pub protocol_version: u32,
    pub request_id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl RequestEnvelope {
    pub fn new(request_id: impl Into<String>, method: impl Into<String>, params: Value) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            method: method.into(),
            params: if params.is_object() {
                params
            } else {
                json!({})
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    pub protocol_version: u32,
    pub request_id: String,
    pub ok: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub data: Value,
    pub error: Option<DesktopError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub metadata: Vec<u8>,
    pub binary: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("metadata length {0} exceeds limit {MAX_METADATA_BYTES}")]
    MetadataTooLarge(usize),
    #[error("binary length {0} exceeds limit {MAX_BINARY_BYTES}")]
    BinaryTooLarge(usize),
    #[error("unsupported protocol_version {0} (expected {PROTOCOL_VERSION})")]
    UnsupportedVersion(u32),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame reader exceeded maximum buffer size")]
    BufferOverflow,
}

/// Encode a `RequestEnvelope` with optional binary payload into a wire frame.
pub fn encode_request(req: &RequestEnvelope, binary: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    if req.protocol_version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(req.protocol_version));
    }
    let metadata = serde_json::to_vec(req)?;
    encode_frame(&metadata, binary)
}

/// Encode raw metadata and binary slices using the 8-byte LE framing header.
pub fn encode_frame(metadata: &[u8], binary: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    if metadata.len() > MAX_METADATA_BYTES {
        return Err(ProtocolError::MetadataTooLarge(metadata.len()));
    }
    if binary.len() > MAX_BINARY_BYTES {
        return Err(ProtocolError::BinaryTooLarge(binary.len()));
    }
    let meta_len = metadata.len() as u32;
    let bin_len = binary.len() as u32;
    let mut out = Vec::with_capacity(HEADER_BYTES + metadata.len() + binary.len());
    out.extend_from_slice(&meta_len.to_le_bytes());
    out.extend_from_slice(&bin_len.to_le_bytes());
    out.extend_from_slice(metadata);
    out.extend_from_slice(binary);
    Ok(out)
}

/// Decode a `ResponseEnvelope` from a received `Frame`.
pub fn decode_response(frame: &Frame) -> Result<ResponseEnvelope, ProtocolError> {
    let resp: ResponseEnvelope = serde_json::from_slice(&frame.metadata)?;
    if resp.protocol_version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(resp.protocol_version));
    }
    Ok(resp)
}

/// Resumable, bounds-checked frame reader.
///
/// Validates both header length fields **before allocating** any frame payload.
#[derive(Debug, Default)]
pub struct FrameReader {
    buf: Vec<u8>,
    violated: bool,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed newly read socket bytes into the reader.
    pub fn feed(&mut self, chunk: &[u8]) -> Result<(), ProtocolError> {
        if self.violated {
            return Err(ProtocolError::BufferOverflow);
        }
        if chunk.len() > MAX_FRAME_BYTES.saturating_sub(self.buf.len()) {
            self.violated = true;
            self.buf.clear();
            return Err(ProtocolError::BufferOverflow);
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    /// Extract the next complete frame if available.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, ProtocolError> {
        if self.violated {
            return Err(ProtocolError::BufferOverflow);
        }
        if self.buf.len() < HEADER_BYTES {
            return Ok(None);
        }
        let meta_len = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]])
            as usize;
        let bin_len = u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]])
            as usize;
        if meta_len > MAX_METADATA_BYTES {
            self.violated = true;
            return Err(ProtocolError::MetadataTooLarge(meta_len));
        }
        if bin_len > MAX_BINARY_BYTES {
            self.violated = true;
            return Err(ProtocolError::BinaryTooLarge(bin_len));
        }
        let total = HEADER_BYTES + meta_len + bin_len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let metadata = self.buf[HEADER_BYTES..HEADER_BYTES + meta_len].to_vec();
        let binary = self.buf[HEADER_BYTES + meta_len..total].to_vec();
        self.buf.drain(..total);
        Ok(Some(Frame { metadata, binary }))
    }
}

/// Transport-agnostic client seam for the `desktopd` pod.
///
/// Linux will implement this over `std::os::unix::net::UnixStream` (one request
/// per connection). Windows / remote hosts can implement it over an SSH-forwarded
/// TCP proxy.
pub trait DesktopClient: Send + Sync {
    fn call(&self, method: &str, params: Value) -> Result<(ResponseEnvelope, Vec<u8>), DesktopError>;
}

/// Returns true only for loopback addresses (`127.0.0.1`, `localhost`, `::1`, `[::1]`).
pub fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

/// Spawn a detached VNC viewer targeting a loopback endpoint (defaulting to `-ViewOnly`).
pub fn launch_readonly_viewer(cmd: &str, host: &str, port: u16, readonly: bool) -> Result<u32, String> {
    let bin = cmd.trim();
    if bin.is_empty() {
        return Err("desktop viewer command is empty".to_owned());
    }
    let host_trimmed = host.trim();
    if !is_loopback_host(host_trimmed) {
        return Err(format!(
            "refusing to launch VNC viewer for non-loopback host '{host_trimmed}'"
        ));
    }
    let mut proc = std::process::Command::new(bin);
    if readonly {
        proc.arg("-ViewOnly");
    }
    proc.arg(format!("{host_trimmed}:{port}"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let child = proc
        .spawn()
        .map_err(|e| format!("failed to launch viewer '{bin}': {e}"))?;
    Ok(child.id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_request_frame_across_partial_chunks() {
        let req = RequestEnvelope::new("req-1", "desktop_status", json!({}));
        let bytes = encode_request(&req, b"png").unwrap();

        let mut reader = FrameReader::new();
        reader.feed(&bytes[..3]).unwrap();
        assert!(reader.next_frame().unwrap().is_none());

        reader.feed(&bytes[3..10]).unwrap();
        assert!(reader.next_frame().unwrap().is_none());

        reader.feed(&bytes[10..]).unwrap();
        let frame = reader.next_frame().unwrap().expect("complete frame");
        let decoded: RequestEnvelope = serde_json::from_slice(&frame.metadata).unwrap();
        assert_eq!(decoded, req);
        assert_eq!(frame.binary, b"png");
    }

    #[test]
    fn rejects_oversized_header_before_allocating() {
        let mut bad = Vec::new();
        bad.extend_from_slice(&((MAX_METADATA_BYTES + 1) as u32).to_le_bytes());
        bad.extend_from_slice(&0u32.to_le_bytes());

        let mut reader = FrameReader::new();
        reader.feed(&bad).unwrap();
        assert!(matches!(
            reader.next_frame(),
            Err(ProtocolError::MetadataTooLarge(_))
        ));
    }

    #[test]
    fn error_code_and_action_state_serde_match_wire_names() {
        let err = DesktopError {
            code: ErrorCode::StaleSession,
            message: "re-observe".to_owned(),
        };
        let v = serde_json::to_value(&err).unwrap();
        assert_eq!(v["code"], "stale_session");

        let state: ActionState = serde_json::from_str("\"DISPATCHED\"").unwrap();
        assert_eq!(state, ActionState::Dispatched);
        assert!(state.is_ok());
        assert!(!ActionState::Failed.is_ok());
    }

    #[test]
    fn viewer_launcher_enforces_loopback_and_non_empty_cmd() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("192.168.1.10"));

        let err_cmd = launch_readonly_viewer("   ", "127.0.0.1", 5900, true).unwrap_err();
        assert!(err_cmd.contains("empty"));

        let err_host = launch_readonly_viewer("vncviewer", "192.168.1.10", 5900, true).unwrap_err();
        assert!(err_host.contains("non-loopback"));
    }
}
