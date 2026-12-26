//! One-request-per-connection transports for the `desktopd` v1 wire protocol.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::{
    DesktopClient, DesktopError, ErrorCode, FrameReader, ProtocolError, RequestEnvelope,
    ResponseEnvelope, decode_response, encode_request,
};

static NEXT_REQ_ID: AtomicU64 = AtomicU64::new(1);

fn next_request_id() -> String {
    let n = NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed);
    format!("rs-{n}")
}

fn map_io_err(err: std::io::Error) -> DesktopError {
    let code = match err.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => ErrorCode::Timeout,
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            ErrorCode::Unavailable
        }
        std::io::ErrorKind::UnexpectedEof
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::BrokenPipe => ErrorCode::Disconnected,
        _ => ErrorCode::Disconnected,
    };
    DesktopError {
        code,
        message: err.to_string(),
    }
}

fn map_proto_err(err: ProtocolError) -> DesktopError {
    DesktopError {
        code: ErrorCode::ProtocolError,
        message: err.to_string(),
    }
}

/// Exchange exactly one request/response frame over any bidirectional stream.
pub fn exchange_stream<S: Read + Write>(
    stream: &mut S,
    method: &str,
    params: Value,
) -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> {
    let req = RequestEnvelope::new(next_request_id(), method, params);
    let wire = encode_request(&req, &[]).map_err(map_proto_err)?;
    stream.write_all(&wire).map_err(map_io_err)?;
    stream.flush().map_err(map_io_err)?;

    let mut reader = FrameReader::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if let Some(frame) = reader.next_frame().map_err(map_proto_err)? {
            let resp = decode_response(&frame).map_err(map_proto_err)?;
            return Ok((resp, frame.binary));
        }
        let n = stream.read(&mut chunk).map_err(map_io_err)?;
        if n == 0 {
            return Err(DesktopError {
                code: ErrorCode::Disconnected,
                message: "unexpected EOF waiting for desktopd response".to_owned(),
            });
        }
        reader.feed(&chunk[..n]).map_err(map_proto_err)?;
    }
}

/// Linux Unix-domain-socket transport (`PROTOCOL.md §1`: one request per connection).
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct UnixSocketClient {
    path: std::path::PathBuf,
    timeout: Duration,
}

#[cfg(unix)]
impl UnixSocketClient {
    pub fn new(path: impl Into<std::path::PathBuf>, timeout: Duration) -> Self {
        Self {
            path: path.into(),
            timeout,
        }
    }
}

#[cfg(unix)]
impl DesktopClient for UnixSocketClient {
    fn call(&self, method: &str, params: Value) -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> {
        let mut stream = std::os::unix::net::UnixStream::connect(&self.path).map_err(map_io_err)?;
        stream.set_read_timeout(Some(self.timeout)).map_err(map_io_err)?;
        stream.set_write_timeout(Some(self.timeout)).map_err(map_io_err)?;
        exchange_stream(&mut stream, method, params)
    }
}

/// Cross-platform TCP transport for connecting to an SSH-forwarded or proxied `desktopd`.
#[derive(Debug, Clone)]
pub struct TcpProxyClient {
    addr: String,
    timeout: Duration,
}

impl TcpProxyClient {
    pub fn new(addr: impl Into<String>, timeout: Duration) -> Self {
        Self {
            addr: addr.into(),
            timeout,
        }
    }

    fn connect(&self) -> Result<TcpStream, DesktopError> {
        let addrs: Vec<SocketAddr> = self
            .addr
            .to_socket_addrs()
            .map_err(|e| DesktopError {
                code: ErrorCode::InvalidRequest,
                message: format!("invalid desktop tcp_addr '{}': {e}", self.addr),
            })?
            .collect();
        let Some(first) = addrs.first() else {
            return Err(DesktopError {
                code: ErrorCode::Unavailable,
                message: format!("no socket address resolved for '{}'", self.addr),
            });
        };
        let stream = TcpStream::connect_timeout(first, self.timeout).map_err(map_io_err)?;
        stream.set_read_timeout(Some(self.timeout)).map_err(map_io_err)?;
        stream.set_write_timeout(Some(self.timeout)).map_err(map_io_err)?;
        Ok(stream)
    }
}

impl DesktopClient for TcpProxyClient {
    fn call(&self, method: &str, params: Value) -> Result<(ResponseEnvelope, Vec<u8>), DesktopError> {
        let mut stream = self.connect()?;
        exchange_stream(&mut stream, method, params)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::json;

    use super::*;
    use crate::{PROTOCOL_VERSION, encode_frame};

    struct MockDuplex {
        incoming: Cursor<Vec<u8>>,
        outgoing: Vec<u8>,
    }

    impl Read for MockDuplex {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.incoming.read(buf)
        }
    }

    impl Write for MockDuplex {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.outgoing.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn exchanges_single_health_roundtrip() {
        let resp = ResponseEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "rs-1".to_owned(),
            ok: true,
            revision: 0,
            data: json!({ "health": "READY", "display": 0, "restarts": 0 }),
            error: None,
        };
        let meta = serde_json::to_vec(&resp).unwrap();
        let frame = encode_frame(&meta, &[]).unwrap();

        let mut duplex = MockDuplex {
            incoming: Cursor::new(frame),
            outgoing: Vec::new(),
        };
        let (got, bin) = exchange_stream(&mut duplex, "health", json!({})).unwrap();
        assert!(got.ok);
        assert_eq!(got.data["health"], "READY");
        assert!(bin.is_empty());

        let mut reader = FrameReader::new();
        reader.feed(&duplex.outgoing).unwrap();
        let sent = reader.next_frame().unwrap().expect("sent frame");
        let req: RequestEnvelope = serde_json::from_slice(&sent.metadata).unwrap();
        assert_eq!(req.method, "health");
        assert_eq!(req.protocol_version, PROTOCOL_VERSION);
    }

    #[test]
    fn tcp_client_roundtrip_over_loopback() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = FrameReader::new();
            let mut buf = [0u8; 4096];
            let frame = loop {
                if let Some(f) = reader.next_frame().unwrap() {
                    break f;
                }
                let n = conn.read(&mut buf).unwrap();
                reader.feed(&buf[..n]).unwrap();
            };
            let req: RequestEnvelope = serde_json::from_slice(&frame.metadata).unwrap();
            let resp = ResponseEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: req.request_id,
                ok: true,
                revision: 42,
                data: json!({ "window_count": 2 }),
                error: None,
            };
            let out = encode_frame(&serde_json::to_vec(&resp).unwrap(), &[]).unwrap();
            conn.write_all(&out).unwrap();
        });

        let client = TcpProxyClient::new(addr.to_string(), Duration::from_secs(2));
        let (resp, _) = client.call("desktop_status", json!({})).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.revision, 42);
        assert_eq!(resp.data["window_count"], 2);
        server.join().unwrap();
    }
}
