//! Live server slots & metrics monitoring (issue #61).
//!
//! Pure parsers for the two llama.cpp-style endpoints the TUI watches
//! (`/slots` as a JSON array, `/metrics` as Prometheus text), explicit
//! capability detection that maps 404 / non-JSON / timeout / disconnect to a
//! visible-but-non-fatal state, and a background poller thread that feeds the
//! UI exclusively through channel messages (the render loop stays
//! dirty-driven per AGENTS.md — nothing here touches the frame).
//!
//! Sanitization contract: only safe display fields ever leave this module.
//! Slot rows expose id / n_ctx / is_processing; metric samples expose name +
//! numeric value. The API key lives inside the poller closure and is never
//! carried in any message, snapshot, or rendered string.

use std::time::{Duration, Instant};

use serde_json::Value;

/// One sanitized row of the llama.cpp-style `/slots` JSON array.
#[derive(Debug, Clone, PartialEq)]
pub struct SlotRow {
    pub id: i64,
    pub n_ctx: Option<u64>,
    pub is_processing: bool,
}

/// Parse the `/slots` response body. Top-level must be a JSON array of slot
/// objects; anything else is an error the caller maps to Unsupported.
/// Missing optional fields are tolerated (id falls back to position).
pub fn parse_slots_json(body: &str) -> Result<Vec<SlotRow>, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|e| format!("non-JSON payload: {e}"))?;
    let arr = value
        .as_array()
        .ok_or_else(|| "expected a JSON array of slots".to_owned())?;
    let mut rows = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("slot #{idx} is not a JSON object"))?;
        let id = obj.get("id").and_then(Value::as_i64).unwrap_or(idx as i64);
        let n_ctx = obj.get("n_ctx").and_then(Value::as_u64);
        let is_processing = obj
            .get("is_processing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        rows.push(SlotRow {
            id,
            n_ctx,
            is_processing,
        });
    }
    Ok(rows)
}

/// One parsed Prometheus sample: metric name, label pairs, and the raw
/// numeric value token (validated, kept as written for display fidelity).
#[derive(Debug, Clone, PartialEq)]
pub struct MetricSample {
    pub name: String,
    pub labels: Vec<(String, String)>,
    pub value: String,
}

/// Parse Prometheus text exposition format into named samples. Comment lines
/// (`# HELP` / `# TYPE`), blanks, and malformed lines are skipped silently;
/// an empty or comment-only body yields an empty list (that is valid output,
/// not an error).
pub fn parse_metrics_text(body: &str) -> Vec<MetricSample> {
    let mut out = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Split trailing whitespace-separated value off the front matter.
        let Some(split) = line.rfind(char::is_whitespace) else {
            continue; // no value token at all
        };
        let (front, value_tok) = line.split_at(split);
        let value_tok = value_tok.trim();
        if !numeric_token(value_tok) {
            continue;
        }
        let front = front.trim();
        let (name, labels) = match front.find('{') {
            Some(open) => {
                let name = front[..open].trim().to_owned();
                let rest = &front[open..];
                let close = rest.rfind('}').unwrap_or(rest.len());
                let inner = &rest[1..close];
                let labels = inner
                    .split(',')
                    .filter(|p| !p.trim().is_empty())
                    .filter_map(|pair| {
                        let (k, v) = pair.split_once('=')?;
                        Some((
                            k.trim().to_owned(),
                            v.trim().trim_matches('"').to_owned(),
                        ))
                    })
                    .collect();
                (name, labels)
            }
            None => (front.to_owned(), Vec::new()),
        };
        if name.is_empty() {
            continue;
        }
        out.push(MetricSample {
            name,
            labels,
            value: value_tok.to_owned(),
        });
    }
    out
}

fn numeric_token(tok: &str) -> bool {
    tok.parse::<f64>().is_ok()
        || matches!(tok, "+Inf" | "-Inf" | "Inf" | "NaN")
}

/// Why a probe could not produce data. Never fatal: the poll loop keeps
/// running and the UI renders an explicit state instead of crashing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollFailure {
    /// Endpoint missing or unrecognized (HTTP 404/405/501, non-JSON body,
    /// unexpected shape). Persistent until the server changes.
    Unsupported(String),
    /// Transient transport trouble (timeout, refused/disconnected, 5xx).
    /// Retried on the next poll round.
    Transient(String),
}

impl std::fmt::Display for PollFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PollFailure::Unsupported(r) => write!(f, "unsupported: {r}"),
            PollFailure::Transient(m) => write!(f, "unavailable: {m}"),
        }
    }
}

fn endpoint_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    format!("{base}{path}")
}

/// Blocking GET with the configured deadline. The API key (if any) is attached
/// here and nowhere else — callers must not store it in UI state.
fn http_get(base_url: &str, api_key: &str, path: &str, timeout: Duration) -> Result<String, PollFailure> {
    if base_url.trim().is_empty() {
        return Err(PollFailure::Transient(
            "no server URL configured".to_owned(),
        ));
    }
    let url = endpoint_url(base_url, path);
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| PollFailure::Transient(format!("http client: {e}")))?;
    let mut req = client.get(&url);
    let key = api_key.trim();
    if !key.is_empty() {
        req = req.bearer_auth(key);
    }
    let resp = match req.send() {
        Ok(r) => r,
        Err(e) if e.is_timeout() => {
            return Err(PollFailure::Transient("request timed out".to_owned()));
        }
        Err(e) => {
            return Err(PollFailure::Transient(format!("connection failed: {e}")));
        }
    };
    let status = resp.status();
    if status.as_u16() == 404 || status.as_u16() == 405 || status.as_u16() == 501 {
        return Err(PollFailure::Unsupported(format!(
            "{path} not offered by this server (HTTP {})",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        return Err(PollFailure::Transient(format!("HTTP {}", status.as_u16())));
    }
    resp.text()
        .map_err(|e| PollFailure::Transient(format!("failed to read body: {e}")))
}

pub fn fetch_slots(
    base_url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<Vec<SlotRow>, PollFailure> {
    let body = http_get(base_url, api_key, "/slots", timeout)?;
    parse_slots_json(&body).map_err(PollFailure::Unsupported)
}

pub fn fetch_metrics(
    base_url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<Vec<MetricSample>, PollFailure> {
    let body = http_get(base_url, api_key, "/metrics", timeout)?;
    Ok(parse_metrics_text(&body))
}

/// A successfully fetched panel payload plus when it landed.
#[derive(Debug, Clone)]
pub struct Snapshot<T> {
    pub data: T,
    pub fetched_at: Instant,
}

/// What one poll round produced, per endpoint. Sent as a single WorkerMsg so
/// each panel can update independently.
#[derive(Debug, Clone)]
pub enum ServerUpdate {
    Slots(Result<Vec<SlotRow>, PollFailure>),
    Metrics(Result<Vec<MetricSample>, PollFailure>),
}

/// Fold one update into panel state: success replaces the snapshot and clears
/// any recorded issue; failure records the issue but keeps older data visible
/// (marked stale by the renderer once past 2x the interval).
pub fn apply_update<T>(
    snapshot: &mut Option<Snapshot<T>>,
    issue: &mut Option<PollFailure>,
    update: Result<T, PollFailure>,
) {
    match update {
        Ok(data) => {
            *snapshot = Some(Snapshot {
                data,
                fetched_at: Instant::now(),
            });
            *issue = None;
        }
        Err(f) => {
            *issue = Some(f);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelPhase {
    /// No data yet and no failure recorded.
    Loading,
    /// Fresh data (younger than 2x the poll interval).
    Fresh,
    /// Data older than 2x the poll interval.
    Stale,
    /// Endpoint absent / unrecognized response.
    Unsupported,
    /// Transient transport failure with nothing to show yet.
    Error,
}

/// Pure phase classification used by both the renderer and tests.
pub fn classify_phase(
    has_data: bool,
    issue: Option<&PollFailure>,
    age: Option<Duration>,
    stale_after: Duration,
) -> PanelPhase {
    if !has_data {
        return match issue {
            None => PanelPhase::Loading,
            Some(PollFailure::Unsupported(_)) => PanelPhase::Unsupported,
            Some(PollFailure::Transient(_)) => PanelPhase::Error,
        };
    }
    match age {
        Some(a) if a > stale_after => PanelPhase::Stale,
        _ => PanelPhase::Fresh,
    }
}

/// Everything the background poller needs. Cloned into the poller thread and
/// the one-shot refresh worker; the api_key rides along privately and is
/// never emitted.
#[derive(Debug, Clone)]
pub struct PollerConfig {
    pub base_url: String,
    pub api_key: String,
    pub interval: Duration,
    pub timeout: Duration,
}

/// One poll round against both endpoints, emitting via `emit`.
pub fn poll_round(cfg: &PollerConfig, emit: &mut dyn FnMut(ServerUpdate)) {
    emit(ServerUpdate::Slots(fetch_slots(
        &cfg.base_url,
        &cfg.api_key,
        cfg.timeout,
    )));
    emit(ServerUpdate::Metrics(fetch_metrics(
        &cfg.base_url,
        &cfg.api_key,
        cfg.timeout,
    )));
}

/// Background poll loop: one round per `interval`, then sleep. Exits quietly
/// when the receiver drops (send returns false), so the thread dies with the
/// UI without any join bookkeeping. Sends messages only — the render loop is
/// untouched and stays dirty-driven.
pub fn run_poll_loop(cfg: PollerConfig, emit: impl Fn(ServerUpdate) -> bool) {
    loop {
        let mut alive = true;
        poll_round(&cfg, &mut |u| {
            if !emit(u) {
                alive = false;
            }
        });
        if !alive {
            break;
        }
        std::thread::sleep(cfg.interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    const SLOTS_FIXTURE: &str = concat!(
        r#"[{"id":0,"n_ctx":4096,"is_processing":true,"next":"N","n_promoted":0},"#,
        r#"{"id":1,"n_ctx":4096,"is_processing":false,"next":"N","n_promoted":3}]"#
    );

    const METRICS_FIXTURE: &str = "\
# HELP llamacpp:n_tokens_seconds Total time spent generating tokens.
# TYPE llamacpp:n_tokens_seconds counter
llamacpp:n_tokens_seconds 123.5
# HELP llamacpp:n_prompt_tokens_total Prompt tokens seen.
# TYPE llamacpp:n_prompt_tokens_total counter
llamacpp:n_prompt_tokens_total{model_name=\"qwen\",slot_id=\"0\"} 42
garbage-without-value
llamacpp:bad_value abc
";

    #[test]
    fn parses_slots_fixture() {
        let rows = parse_slots_json(SLOTS_FIXTURE).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], SlotRow { id: 0, n_ctx: Some(4096), is_processing: true });
        assert_eq!(rows[1], SlotRow { id: 1, n_ctx: Some(4096), is_processing: false });
    }

    #[test]
    fn slots_tolerates_missing_optional_fields() {
        let rows = parse_slots_json(r#"[{"id":7},{"is_processing":true}]"#).unwrap();
        assert_eq!(rows[0].n_ctx, None);
        assert!(!rows[0].is_processing);
        assert_eq!(rows[1].id, 1); // falls back to position
        assert!(rows[1].is_processing);
    }

    #[test]
    fn slots_rejects_malformed_input() {
        assert!(parse_slots_json("not json at all").is_err());
        assert!(parse_slots_json(r#"{"id":0}"#).is_err()); // object, not array
        assert!(parse_slots_json(r#"[42]"#).is_err()); // element not an object
        assert!(parse_slots_json("").is_err());
    }

    #[test]
    fn parses_metrics_fixture() {
        let samples = parse_metrics_text(METRICS_FIXTURE);
        assert_eq!(samples.len(), 2); // garbage + bad_value skipped
        assert_eq!(samples[0].name, "llamacpp:n_tokens_seconds");
        assert_eq!(samples[0].value, "123.5");
        assert!(samples[0].labels.is_empty());
        assert_eq!(samples[1].name, "llamacpp:n_prompt_tokens_total");
        assert_eq!(
            samples[1].labels,
            vec![
                ("model_name".to_owned(), "qwen".to_owned()),
                ("slot_id".to_owned(), "0".to_owned()),
            ]
        );
        assert_eq!(samples[1].value, "42");
    }

    #[test]
    fn metrics_handles_infinities_and_degenerate_input() {
        let samples = parse_metrics_text(
            "histogram_bucket{le=\"+Inf\"} +Inf\n\n# just a comment\nnope\n",
        );
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].value, "+Inf");
        assert!(parse_metrics_text("").is_empty());
        assert!(parse_metrics_text("# only comments\n").is_empty());
    }

    /// Spawn a one-shot mock HTTP server on an ephemeral port. The handler
    /// receives the request head and writes the canned response bytes.
    fn mock_server(handle: impl FnOnce(std::net::TcpStream) + Send + 'static) -> (String, thread::JoinHandle<()> ) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let h = thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                handle(stream);
            }
        });
        (format!("http://{addr}"), h)
    }

    fn read_request_head(stream: &std::net::TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                return;
            }
        }
    }

    #[test]
    fn fetch_slots_over_mock_serves_fixture() {
        let (url, h) = mock_server(|mut s| {
            read_request_head(&s);
            let body = SLOTS_FIXTURE;
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        let rows = fetch_slots(&url, "", Duration::from_secs(2)).unwrap();
        assert_eq!(rows.len(), 2);
        h.join().unwrap();
    }

    #[test]
    fn fetch_maps_404_to_unsupported() {
        let (url, h) = mock_server(|mut s| {
            read_request_head(&s);
            let _ = write!(s, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        let err = fetch_slots(&url, "", Duration::from_secs(2)).unwrap_err();
        assert!(matches!(err, PollFailure::Unsupported(_)), "got {err}");
        h.join().unwrap();
    }

    #[test]
    fn fetch_maps_non_json_body_to_unsupported() {
        let (url, h) = mock_server(|mut s| {
            read_request_head(&s);
            let body = "<html>oops</html>";
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        let err = fetch_slots(&url, "", Duration::from_secs(2)).unwrap_err();
        assert!(matches!(err, PollFailure::Unsupported(_)), "got {err}");
        h.join().unwrap();
    }

    #[test]
    fn fetch_maps_timeout_to_transient() {
        let (url, h) = mock_server(|mut s| {
            read_request_head(&s);
            thread::sleep(Duration::from_millis(800)); // exceeds the 150ms deadline
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]");
        });
        let err = fetch_slots(&url, "", Duration::from_millis(150)).unwrap_err();
        assert!(matches!(err, PollFailure::Transient(_)), "got {err}");
        assert!(format!("{err}").contains("timed out"), "got {err}");
        h.join().unwrap();
    }

    #[test]
    fn fetch_maps_disconnect_to_transient() {
        let (url, h) = mock_server(|s| {
            read_request_head(&s);
            drop(s); // hard close before any response
        });
        let err = fetch_slots(&url, "", Duration::from_secs(2)).unwrap_err();
        assert!(matches!(err, PollFailure::Transient(_)), "got {err}");
        h.join().unwrap();
    }

    #[test]
    fn empty_base_url_is_transient_not_fatal() {
        let err = fetch_slots("", "", Duration::from_secs(1)).unwrap_err();
        assert!(matches!(err, PollFailure::Transient(_)));
    }

    #[test]
    fn apply_update_and_classify_cover_loading_error_stale() {
        let interval = Duration::from_secs(5);
        let stale_after = 2 * interval;

        // loading: no data, no issue
        let mut snap: Option<Snapshot<Vec<SlotRow>>> = None;
        let mut issue: Option<PollFailure> = None;
        assert_eq!(classify_phase(snap.is_some(), issue.as_ref(), None, stale_after), PanelPhase::Loading);

        // error: transient failure with nothing to show
        apply_update(&mut snap, &mut issue, Err(PollFailure::Transient("request timed out".into())));
        assert_eq!(classify_phase(snap.is_some(), issue.as_ref(), None, stale_after), PanelPhase::Error);

        // unsupported: 404-class failure
        let mut snap2: Option<Snapshot<Vec<SlotRow>>> = None;
        let mut issue2: Option<PollFailure> = None;
        apply_update(&mut snap2, &mut issue2, Err(PollFailure::Unsupported("/slots not offered".into())));
        assert_eq!(classify_phase(snap2.is_some(), issue2.as_ref(), None, stale_after), PanelPhase::Unsupported);

        // fresh then stale: age vs 2x interval
        let mut snap3: Option<Snapshot<Vec<SlotRow>>> = None;
        let mut issue3: Option<PollFailure> = None;
        apply_update(&mut snap3, &mut issue3, Ok(vec![SlotRow { id: 0, n_ctx: Some(1024), is_processing: false }]));
        assert!(snap3.is_some() && issue3.is_none());
        let age_fresh = Duration::from_secs(3);
        assert_eq!(classify_phase(true, None, Some(age_fresh), stale_after), PanelPhase::Fresh);
        let age_stale = Duration::from_secs(stale_after.as_secs() + 1);
        assert_eq!(classify_phase(true, None, Some(age_stale), stale_after), PanelPhase::Stale);

        // recovery clears the issue
        apply_update(&mut snap, &mut issue, Ok(Vec::new()));
        assert!(issue.is_none() && snap.is_some());
    }

    #[test]
    fn poll_round_emits_both_endpoints_in_order() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            // Connection 1: /slots JSON fixture. Connection 2: one metric line.
            if let Ok((mut s, _)) = listener.accept() {
                read_request_head(&s);
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SLOTS_FIXTURE}",
                    SLOTS_FIXTURE.len()
                );
            }
            if let Ok((mut s, _)) = listener.accept() {
                read_request_head(&s);
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 19\r\nConnection: close\r\n\r\nllamacpp:x_total 1\n"
                );
            }
        });
        let cfg = PollerConfig {
            base_url: format!("http://{addr}"),
            api_key: String::new(),
            interval: Duration::from_millis(10),
            timeout: Duration::from_secs(2),
        };
        let mut seen = Vec::new();
        poll_round(&cfg, &mut |u| match u {
            ServerUpdate::Slots(r) => seen.push(match r {
                Ok(rows) => format!("Ok({})", rows.len()),
                Err(e) => format!("Err({e})"),
            }),
            ServerUpdate::Metrics(r) => seen.push(match r {
                Ok(ms) => format!("Ok({})", ms.len()),
                Err(e) => format!("Err({e})"),
            }),
        });
        srv.join().unwrap();
        assert_eq!(seen, vec!["Ok(2)".to_owned(), "Ok(1)".to_owned()]);
    }

    #[test]
    fn run_poll_loop_exits_when_receiver_drops() {
        let (tx, rx) = std::sync::mpsc::channel::<ServerUpdate>();
        let cfg = PollerConfig {
            base_url: "http://127.0.0.1:1".to_owned(), // nothing listening → quick transient failure
            api_key: String::new(),
            interval: Duration::from_millis(5),
            timeout: Duration::from_millis(100),
        };
        let done = thread::spawn(move || run_poll_loop(cfg, move |u| tx.send(u).is_ok()));
        drop(rx);
        done.join().unwrap(); // loop must exit promptly, not spin forever
    }
}