//! SSRF-hardened `web_fetch` tool.
//!
//! Validates scheme (`http`/`https` only), blocks metadata hostnames, resolves
//! addresses and normalizes via `IpAddr::to_canonical()` (so IPv4-mapped IPv6
//! like `::ffff:169.254.169.254` is unwrapped and caught), and disables HTTP
//! redirects so a redirect target cannot bypass the check.

use std::io::Read;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use reqwest::redirect::Policy;
use serde_json::{Value, json};

use crate::ToolEntry;

pub const DEFAULT_WEB_MAX_BYTES: usize = 32 * 1024;
pub const HARD_WEB_MAX_BYTES: usize = 128 * 1024;

/// Optional domain allowlist/denylist enforced before fetching any URL.
/// `deny_domains` takes precedence over `allow_domains`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebsitePolicy {
    pub allow_domains: Vec<String>,
    pub deny_domains: Vec<String>,
}

fn normalize_domain(raw: &str) -> String {
    raw.trim().trim_matches('.').to_ascii_lowercase()
}

fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    let p = normalize_domain(pattern);
    if p.is_empty() {
        return false;
    }
    host == p || host.ends_with(&format!(".{p}"))
}

impl WebsitePolicy {
    pub fn check_host(&self, raw_host: &str) -> Result<(), String> {
        let host = normalize_domain(raw_host);
        if self.deny_domains.iter().any(|p| host_matches_pattern(&host, p)) {
            return Err(format!("domain '{host}' is denied by website policy"));
        }
        let has_allow = self.allow_domains.iter().any(|p| !normalize_domain(p).is_empty());
        if has_allow && !self.allow_domains.iter().any(|p| host_matches_pattern(&host, p)) {
            return Err(format!("domain '{host}' is not in website policy allow_domains"));
        }
        Ok(())
    }
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || (a == 100 && (64..=127).contains(&b)) // CGNAT 100.64.0.0/10
                || (a == 192 && b == 0 && c == 2) // TEST-NET-1
                || (a == 198 && (b == 18 || b == 19)) // benchmarking
                || (a == 198 && b == 51 && c == 100) // TEST-NET-2
                || (a == 203 && b == 0 && c == 113) // TEST-NET-3
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_v6_unique_local(v6)
                || is_v6_unicast_link_local(v6)
                || is_v6_documentation(v6)
        }
    }
}

fn is_v6_unique_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_v6_unicast_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

fn is_v6_documentation(v6: Ipv6Addr) -> bool {
    let seg = v6.segments();
    seg[0] == 0x2001 && seg[1] == 0x0db8
}

/// Extract `(scheme, host, port)` from an HTTP(S) URL.
fn parse_url_authority(raw: &str) -> Result<(String, String, u16), String> {
    let url = raw.trim();
    if url.is_empty() || url.bytes().any(|b| b <= 0x1f || b == 0x7f) {
        return Err("invalid URL".to_owned());
    }
    let Some((scheme_raw, rest)) = url.split_once("://") else {
        return Err("URL must use http:// or https://".to_owned());
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("disallowed URL scheme '{scheme}' (only http/https)"));
    }
    let default_port: u16 = if scheme == "https" { 443 } else { 80 };

    let authority_end = rest
        .find(['/', '\\', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    // Strip userinfo using the LAST '@' so `http://good@evil/...` checks `evil`.
    let hostport = authority
        .rsplit_once('@')
        .map_or(authority, |(_, hp)| hp);
    if hostport.is_empty() {
        return Err("URL missing host".to_owned());
    }

    let (host, port) = if let Some(after_open) = hostport.strip_prefix('[') {
        let Some((v6, tail)) = after_open.split_once(']') else {
            return Err("unclosed IPv6 literal in URL".to_owned());
        };
        let port = if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>().map_err(|_| "invalid port in URL".to_owned())?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err("invalid IPv6 authority in URL".to_owned());
        };
        (v6.to_ascii_lowercase(), port)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|_| "invalid port in URL".to_owned())?;
        (h.to_ascii_lowercase(), port)
    } else {
        (hostport.to_ascii_lowercase(), default_port)
    };

    if host.is_empty() {
        return Err("URL missing host".to_owned());
    }
    Ok((scheme, host, port))
}

/// Resolve a host exactly once using `resolver`, reject every non-public answer,
/// and return the validated socket addresses so the HTTP client can pin to this
/// exact answer set (preventing DNS-rebinding TOCTOU between validation and connect).
fn resolve_public_addrs_with<F>(
    host: &str,
    port: u16,
    resolver: F,
) -> Result<Vec<SocketAddr>, String>
where
    F: FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String>,
{
    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "metadata.google.internal"
        || host == "metadata.goog"
    {
        return Err(format!("refused host '{host}'"));
    }

    // Check IP literals directly without invoking DNS resolution.
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err(format!("refused non-public IP '{ip}'"));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let addrs = resolver(host, port)?;
    if addrs.is_empty() {
        return Err(format!("no addresses resolved for '{host}'"));
    }
    for sa in &addrs {
        if is_forbidden_ip(sa.ip()) {
            return Err(format!("refused resolved non-public IP '{}'", sa.ip()));
        }
    }
    Ok(addrs)
}

fn resolve_public_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    resolve_public_addrs_with(host, port, |h, p| {
        (h, p)
            .to_socket_addrs()
            .map(|iter| iter.collect())
            .map_err(|e| format!("DNS resolution failed for '{h}': {e}"))
    })
}

/// Validate a URL against SSRF targets (schemes, metadata names, private/local IPs).
pub fn is_safe_url(raw: &str) -> Result<(), String> {
    let (_scheme, host, port) = parse_url_authority(raw)?;
    resolve_public_addrs(&host, port).map(|_| ())
}

fn build_pinned_client(
    host: &str,
    resolved: &[SocketAddr],
) -> Result<reqwest::blocking::Client, String> {
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(Policy::none())
        .user_agent(concat!("ariadne-rs/", env!("CARGO_PKG_VERSION")));
    if host.parse::<IpAddr>().is_err() {
        builder = builder.resolve_to_addrs(host, resolved);
    }
    builder
        .build()
        .map_err(|e| format!("web_fetch client error: {e}"))
}

/// Lightly strip `<script>`, `<style>`, and HTML tags for compact model input.
pub fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut stripped = String::with_capacity(html.len());
    let mut i = 0;
    let bytes = html.as_bytes();
    let lb = lower.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &lb[i..];
            if rest.starts_with(b"<script")
                && let Some(end) = lower[i..].find("</script>")
            {
                i += end + "</script>".len();
                stripped.push(' ');
                continue;
            }
            if rest.starts_with(b"<style")
                && let Some(end) = lower[i..].find("</style>")
            {
                i += end + "</style>".len();
                stripped.push(' ');
                continue;
            }
            if let Some(gt) = html[i..].find('>') {
                let tag = &lb[i + 1..i + gt];
                if tag.starts_with(b"br")
                    || tag.starts_with(b"p")
                    || tag.starts_with(b"/p")
                    || tag.starts_with(b"div")
                    || tag.starts_with(b"/div")
                    || tag.starts_with(b"li")
                    || tag.starts_with(b"/h")
                {
                    stripped.push('\n');
                } else {
                    stripped.push(' ');
                }
                i += gt + 1;
                continue;
            }
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        stripped.push(ch);
        i += ch.len_utf8();
    }

    let mut out = String::with_capacity(stripped.len());
    let mut last_nl = false;
    for line in stripped.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if !last_nl && !out.is_empty() {
                out.push('\n');
                last_nl = true;
            }
        } else {
            out.push_str(&collapsed);
            out.push('\n');
            last_nl = false;
        }
    }
    out.trim().to_owned()
}

pub fn fetch_url(url: &str, max_bytes: usize) -> Result<Value, String> {
    fetch_url_with_policy(url, max_bytes, &WebsitePolicy::default())
}

pub fn fetch_url_with_policy(
    url: &str,
    max_bytes: usize,
    policy: &WebsitePolicy,
) -> Result<Value, String> {
    let (_scheme, host, port) = parse_url_authority(url)?;
    policy.check_host(&host)?;
    // Pin reqwest to the exact DNS answers that passed the SSRF policy so it
    // cannot perform a second lookup at connect time (DNS-rebinding SSRF).
    let resolved = resolve_public_addrs(&host, port)?;
    let cap = max_bytes.clamp(256, HARD_WEB_MAX_BYTES);
    let client = build_pinned_client(&host, &resolved)?;

    let resp = client
        .get(url)
        .send()
        .map_err(|e| format!("web_fetch failed: {e}"))?;
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();

    let mut body = Vec::new();
    let mut truncated = false;
    let mut reader = resp.take((cap + 1) as u64);
    reader
        .read_to_end(&mut body)
        .map_err(|e| format!("web_fetch read failed: {e}"))?;
    if body.len() > cap {
        body.truncate(cap);
        truncated = true;
    }

    let raw_text = String::from_utf8_lossy(&body).into_owned();
    let final_text = if content_type.to_ascii_lowercase().contains("text/html") {
        html_to_text(&raw_text)
    } else {
        raw_text
    };

    Ok(json!({
        "url": url,
        "status": status,
        "content_type": content_type,
        "bytes": body.len(),
        "truncated": truncated,
        "body": final_text,
    }))
}

pub fn web_tool_entries() -> Vec<ToolEntry> {
    web_tool_entries_with_policy(WebsitePolicy::default())
}

pub fn web_tool_entries_with_policy(policy: WebsitePolicy) -> Vec<ToolEntry> {
    vec![ToolEntry {
        name: "web_fetch".to_owned(),
        toolset: "web".to_owned(),
        description: "Fetch a public HTTP/HTTPS page (SSRF-guarded, no redirects, bounded bytes)".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Public http:// or https:// URL"},
                "max_bytes": {"type": "integer", "minimum": 256, "maximum": HARD_WEB_MAX_BYTES, "description": "Response byte cap (default 32768)"}
            },
            "required": ["url"]
        }),
        handler: Some(Arc::new(move |args: &Value| {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string 'url'".to_owned())?;
            let max_bytes = args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_WEB_MAX_BYTES as u64) as usize;
            Ok(fetch_url_with_policy(url, max_bytes, &policy)?.to_string())
        })),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_ssrf_schemes_metadata_and_mapped_ipv6() {
        assert!(is_safe_url("file:///etc/passwd").is_err());
        assert!(is_safe_url("gopher://1.1.1.1/").is_err());
        assert!(is_safe_url("javascript:alert(1)").is_err());
        assert!(is_safe_url("http://127.0.0.1:8080/v1/models").is_err());
        assert!(is_safe_url("http://169.254.169.254/latest/meta-data/").is_err());
        assert!(is_safe_url("http://[::ffff:169.254.169.254]/").is_err());
        assert!(is_safe_url("http://[::ffff:127.0.0.1]/").is_err());
        assert!(is_safe_url("http://[::1]/").is_err());
        assert!(is_safe_url("http://10.0.0.1/").is_err());
        assert!(is_safe_url("http://192.168.1.15/").is_err());
        assert!(is_safe_url("http://metadata.google.internal/").is_err());
        assert!(is_safe_url("http://metadata.goog/").is_err());
        assert!(is_safe_url("http://1.1.1.1@127.0.0.1/").is_err());
    }

    #[test]
    fn allows_public_ip_literal() {
        assert!(is_safe_url("https://1.1.1.1/").is_ok());
        assert!(is_safe_url("http://8.8.8.8:80/test").is_ok());
    }

    #[test]
    fn strips_html_scripts_and_tags() {
        let html = "<html><head><style>body{}</style><script>alert(1)</script></head><body><h1>Hello</h1><p>World   test</p></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Hello"));
        assert!(text.contains("World test"));
        assert!(!text.contains("alert(1)"));
        assert!(!text.contains("body{}"));
    }

    #[test]
    fn website_policy_enforces_allow_deny_and_subdomains() {
        let p = WebsitePolicy {
            allow_domains: vec!["example.com".to_owned()],
            deny_domains: vec!["admin.example.com".to_owned()],
        };
        assert!(p.check_host("example.com").is_ok());
        assert!(p.check_host("docs.example.com").is_ok());
        assert!(p.check_host("admin.example.com").is_err());
        assert!(p.check_host("sub.admin.example.com").is_err());
        assert!(p.check_host("other.org").is_err());
        assert!(p.check_host("notexample.com").is_err());

        let open = WebsitePolicy {
            allow_domains: vec![],
            deny_domains: vec!["blocked.test".to_owned()],
        };
        assert!(open.check_host("anything.org").is_ok());
        assert!(open.check_host("blocked.test").is_err());
    }

    #[test]
    fn resolve_public_addrs_resolves_once_and_rejects_mixed_or_mapped() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Pure public answer set: called exactly once.
        let calls = AtomicUsize::new(0);
        let pub_addr: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let out = resolve_public_addrs_with("example.com", 443, |h, p| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!((h, p), ("example.com", 443));
            Ok(vec![pub_addr])
        })
        .unwrap();
        assert_eq!(out, vec![pub_addr]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // IP literal bypasses resolver completely.
        let calls = AtomicUsize::new(0);
        let lit = resolve_public_addrs_with("1.1.1.1", 80, |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![])
        })
        .unwrap();
        assert_eq!(lit, vec!["1.1.1.1:80".parse().unwrap()]);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Mixed public + private answer must be rejected.
        let mixed = resolve_public_addrs_with("rebind.example", 80, |_, _| {
            Ok(vec![
                "93.184.216.34:80".parse().unwrap(),
                "127.0.0.1:80".parse().unwrap(),
            ])
        });
        assert!(mixed.is_err());

        // IPv4-mapped IPv6 metadata address must be rejected.
        let mapped = resolve_public_addrs_with("rebind-v6.example", 80, |_, _| {
            Ok(vec!["[::ffff:169.254.169.254]:80".parse().unwrap()])
        });
        assert!(mapped.is_err());

        // Empty DNS result must be rejected.
        let empty = resolve_public_addrs_with("empty.example", 80, |_, _| Ok(vec![]));
        assert!(empty.is_err());
    }

    #[test]
    fn pinned_client_connects_to_validated_addr_and_preserves_host_header() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            );
            req
        });

        let client = build_pinned_client("rebind.invalid", &[addr]).unwrap();
        let url = format!("http://rebind.invalid:{}/hello", addr.port());
        let resp = client.get(&url).send().unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(resp.text().unwrap(), "ok");

        let req = srv.join().unwrap().to_ascii_lowercase();
        assert!(
            req.contains(&format!("host: rebind.invalid:{}", addr.port()))
                || req.contains("host: rebind.invalid\r\n"),
            "missing original Host header in request: {req}"
        );
    }
}
