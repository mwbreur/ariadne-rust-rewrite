//! Process helpers ported from C++ src/limbo/stack.cpp: `which`, the CUDA toolkit search,
//! `run`/`run_capture`, /proc state, liveness, port probing and the metrics scrape.
//!
//! Pure string parsing (metrics, nvcc release, thread math) stays platform-free so tests run
//! everywhere; anything touching /proc, libc or fork stays under cfg(unix).

use std::collections::BTreeMap;

use crate::stack_conf::StackConf;

// ---- portable pure functions -----------------------------------------------------------

/// The address a probe should use: a server bound to 0.0.0.0/:: was probed there, the client
/// refused the address, and every probe failed — start waited out its timeout on a loaded
/// model, and "never two models" did not see a server already on the port.
pub fn probe_addr(host: &str) -> String {
    if host.is_empty() || host == "0.0.0.0" || host == "::" || host == "[::]" {
        "127.0.0.1".to_string()
    } else {
        host.to_string()
    }
}

/// Prometheus text exposition: `llamacpp:<name> <value>` lines, no labels. The llamacpp:
/// prefix is stripped (it is namespace, not name); # comments and labelled series skipped.
pub fn parse_metrics(body: &str) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for line in body.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, val)) = line.split_once(' ') else { continue };
        if !name.starts_with("llamacpp:") || name.contains('{') {
            continue;
        }
        let v: f64 = match val.trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        out.insert(name["llamacpp:".len()..].to_string(), v);
    }
    out
}

/// Decode rate in tok/s between two metric samples. -1 means "no verdict": an empty sample or
/// a non-advancing counter — idle must never look slow (the watchdog would restart a healthy
/// server that simply had no work).
pub fn sample_decode_rate(prev: &BTreeMap<String, f64>, cur: &BTreeMap<String, f64>) -> f64 {
    if prev.is_empty() || cur.is_empty() {
        return -1.0;
    }
    let at = |m: &BTreeMap<String, f64>, k: &str| -> f64 {
        *m.get(k).unwrap_or(&0.0)
    };
    let dt = at(cur, "tokens_predicted_total") - at(prev, "tokens_predicted_total");
    let ds = at(cur, "tokens_predicted_seconds_total")
        - at(prev, "tokens_predicted_seconds_total");
    if dt <= 0.0 || ds <= 0.0 {
        return -1.0;
    }
    dt / ds
}

/// a3b threads: not MAIN_THREADS — the dense profile runs on the card and a desktop conf held
/// 1 there, which a3b inherited: 18 layers of experts decoding on one thread. Measured on a
/// 4060 Ti box: 4/8/12 threads gave the same prefill and decode, 16 fought the GPU.
pub fn a3b_threads(c: &StackConf, physical: i64) -> i64 {
    let t = c.integer("A3B_THREADS", 0);
    if t > 0 {
        return t;
    }
    (physical / 2).clamp(4, 12)
}

/// "release 12.4" out of `nvcc --version` output — the leftmost match of the C++ regex
/// `release ([0-9]+)\.([0-9]+)` (stack.cpp). The port also honours a bare major ("release 13"
/// → minor 0), which real nvcc output never needs; text that names no release matches nothing.
pub fn parse_nvcc_release(text: &str) -> Option<(i32, i32)> {
    let b = text.as_bytes();
    let mut i = 0;
    while i + 8 <= b.len() {
        if &b[i..i + 8] != b"release " {
            i += 1;
            continue;
        }
        let major_start = i + 8;
        let mut j = major_start;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j == major_start {
            i += 8; // "release " with no digits behind it: keep scanning
            continue;
        }
        let major = text[major_start..j].parse().unwrap_or(0);
        let mut minor = 0;
        if j < b.len() && b[j] == b'.' {
            let minor_start = j + 1;
            let mut k = minor_start;
            while k < b.len() && b[k].is_ascii_digit() {
                k += 1;
            }
            if k > minor_start {
                minor = text[minor_start..k].parse().unwrap_or(0);
            }
        }
        return Some((major, minor));
    }
    None
}

/// Whole file text with trailing '\n'/' ' trimmed (C++ read_text). "" when unreadable.
pub fn read_text(p: &std::path::Path) -> String {
    let mut s = std::fs::read_to_string(p).unwrap_or_default();
    while s.ends_with('\n') || s.ends_with(' ') {
        s.pop();
    }
    s
}

/// Write the whole file, creating parent directories (C++ write_text). False when it failed.
pub fn write_text(p: &std::path::Path, s: &str) -> bool {
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(p, s).is_ok()
}

/// Physical cores of THIS machine: /proc/cpuinfo text parsed by stack_conf::physical_cores,
/// falling back to the logical count. Plain string parsing of /proc is allowed off-unix too;
/// on other platforms there is no cpuinfo and the fallback carries it.
pub fn machine_physical_cores() -> i64 {
    let text = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    // available_parallelism is Rust's hardware_concurrency (never 0; Err → 1 like the C++ guard).
    let logical = std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(1);
    crate::stack_conf::physical_cores(&text, if logical > 0 { logical } else { 1 })
}

// ---- unix-only: PATH lookup, CUDA toolkit, child processes, /proc state, signals ---------

#[cfg(unix)]
mod sys {
    use super::parse_nvcc_release;
    use std::path::Path;

    pub struct Nvcc {
        pub path: String,
        pub major: i32,
        pub minor: i32,
    }

    impl Nvcc {
        /// "12.4" — the version as reported, "" when unknown.
        pub fn version(&self) -> String {
            if self.major == 0 {
                String::new()
            } else if self.minor == 0 {
                format!("{}", self.major)
            } else {
                format!("{}.{}", self.major, self.minor)
            }
        }
    }

    /// $PATH walk for an executable; a name containing '/' is checked directly. "" when absent.
    pub fn which(name: &str) -> String {
        if name.contains('/') {
            return if executable(Path::new(name)) {
                name.to_string()
            } else {
                String::new()
            };
        }
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
        for dir in path.split(':') {
            let cand = if dir.is_empty() { ".".to_string() } else { dir.to_string() };
            let cand = format!("{cand}/{name}");
            if executable(Path::new(&cand)) {
                return cand;
            }
        }
        String::new()
    }

    fn executable(p: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(p) {
            Ok(md) => md.is_file() && md.permissions().mode() & 0o111 != 0,
            Err(_) => false,
        }
    }

    /// Where nvcc might live: $CUDA_HOME/$CUDA_PATH, then $PATH, then the standard installs,
    /// then every /usr/local/cuda-X.Y newest-first by the numbers ("cuda-12.10" sorts before
    /// "cuda-12.9" as text — so compare numerically, not lexically).
    pub fn nvcc_search_dirs() -> Vec<String> {
        let mut dirs = Vec::new();
        for var in ["CUDA_HOME", "CUDA_PATH"] {
            if let Ok(home) = std::env::var(var)
                && !home.is_empty() {
                    dirs.push(format!("{home}/bin"));
                }
        }
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
        for dir in path.split(':') {
            dirs.push(if dir.is_empty() { ".".to_string() } else { dir.to_string() });
        }
        dirs.push("/usr/local/cuda/bin".to_string());
        dirs.push("/opt/cuda/bin".to_string());
        let mut releases: Vec<((i32, i32), String)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/usr/local") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(rest) = name.strip_prefix("cuda-") {
                    // sscanf "%d.%d" >= 1: a leading integer is enough.
                    let mut parts = rest.split('.');
                    let major: i32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    let minor: i32 = parts.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
                    if major > 0 || minor > 0 {
                        releases.push(((major, minor), format!("{}/{name}/bin", "/usr/local")));
                    }
                }
            }
        }
        releases.sort_by_key(|r| std::cmp::Reverse(r.0)); // newest first
        for r in releases {
            dirs.push(r.1);
        }
        dirs
    }

    pub fn find_nvcc(dirs: &[String]) -> String {
        for dir in dirs {
            let cand = if dir.is_empty() { "./nvcc".to_string() } else { format!("{dir}/nvcc") };
            if executable(Path::new(&cand)) {
                return cand;
            }
        }
        String::new()
    }

    /// $NVCC first (a name or a path), then the search dirs; then `--version` for the release.
    pub fn probe_nvcc() -> Nvcc {
        let mut n = Nvcc { path: String::new(), major: 0, minor: 0 };
        if let Ok(chosen) = std::env::var("NVCC")
            && !chosen.is_empty() {
                n.path = which(&chosen);
            }
        if n.path.is_empty() {
            n.path = find_nvcc(&nvcc_search_dirs());
        }
        if n.path.is_empty() {
            return n;
        }
        let (code, text) = run_capture(&[n.path.clone(), "--version".to_string()], 10);
        if code == 0
            && let Some((major, minor)) = parse_nvcc_release(&text) {
                n.major = major;
                n.minor = minor;
            }
        n
    }

    /// Run a child to completion in `cwd` ("" = inherit). Exit code; 127 when it could not run,
    /// 128+signal when a signal ended it — the same contract as C++ run().
    pub fn run(argv: &[String], cwd: &str) -> i32 {
        if argv.is_empty() {
            return 127;
        }
        let status = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(if cwd.is_empty() { "." } else { cwd })
            .status();
        match status {
            Ok(st) => exit_code(&st),
            Err(_) => {
                eprintln!("  could not run {}: no such program", argv[0]);
                127
            }
        }
    }

    #[cfg(unix)]
    fn exit_code(st: &std::process::ExitStatus) -> i32 {
        use std::os::unix::process::ExitStatusExt;
        if let Some(code) = st.code() {
            return code;
        }
        128 + st.signal().unwrap_or(0)
    }

    /// Run a child capturing stdout, stderr and stdin to /dev/null, with a wall-clock timeout.
    /// Returns (exit code, captured stdout); -1 when it could not run or was killed on timeout.
    pub fn run_capture(argv: &[String], timeout_s: i64) -> (i32, String) {
        if argv.is_empty() {
            return (-1, String::new());
        }
        let mut child = match std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return (-1, String::new()),
        };
        // The reader thread drains stdout so the deadline is measured against the pipe, not a
        // blocking read: C++ polls the fd against the deadline and kills on timeout.
        let stdout = child.stdout.take();
        let reader = std::thread::spawn(move || {
            use std::io::Read;
            let mut out = String::new();
            if let Some(mut pipe) = stdout {
                let _ = pipe.read_to_string(&mut out);
            }
            out
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_s.max(0) as u64);
        let status = loop {
            match child.try_wait() {
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return (-1, reader.join().unwrap_or_default());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Ok(Some(st)) => break st,
                Err(_) => return (-1, String::new()),
            }
        };
        (exit_code(&status), reader.join().unwrap_or_default())
    }

    /// The state letter from /proc/<pid>/stat on Linux ('R','S','D','T','Z',...), or via
    /// `ps -o state= -p <pid>` on non-Linux Unix (macOS/BSD where /proc does not exist);
    /// "" when unknown.
    #[cfg(target_os = "linux")]
    pub fn proc_state(pid: i32) -> String {
        let raw = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(r) => r,
            Err(_) => return String::new(),
        };
        // The comm field is parenthesised and may contain spaces: cut after the LAST ')'.
        let Some(close) = raw.rfind(')') else { return String::new() };
        raw[close + 1..]
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string()
    }

    #[cfg(not(target_os = "linux"))]
    pub fn proc_state(pid: i32) -> String {
        let Ok(out) = std::process::Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
        else {
            return String::new();
        };
        if !out.status.success() {
            return String::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string()
    }

    /// Alive and not a zombie: signal 0 succeeds on a zombie too, so /proc settles it. A dead
    /// child lingers as a zombie until reaped, and pid_alive must say "gone" for it.
    pub fn pid_alive(pid: i32) -> bool {
        if pid <= 0 {
            return false;
        }
        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EPERM) {
                return false;
            }
        }
        !proc_state(pid).starts_with('Z')
    }

    /// Anything listening at all: the mazemaker pod speaks MCP and has no health route.
    pub fn socket_up(host: &str, port: i32, timeout_ms: i64) -> bool {
        use std::net::ToSocketAddrs;
        let host = if host.is_empty() { "127.0.0.1".to_string() } else { host.to_string() };
        let Ok(addrs) = (host.as_str(), port as u16).to_socket_addrs() else { return false };
        for addr in addrs {
            if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(timeout_ms.max(0) as u64)).is_ok() {
                return true;
            }
        }
        false
    }
}

#[cfg(unix)]
pub use sys::{find_nvcc, nvcc_search_dirs, pid_alive, proc_state, probe_nvcc, run, run_capture, socket_up, which, Nvcc};

/// HTTP GET with a short timeout and a body cap — the Rust replacement for C++ net::get / curl.
/// (status, body); status None means a transport error (refused, timeout, DNS). Portable:
/// reqwest blocking works on every platform this crate builds for.
pub fn http_get(url: &str, timeout_ms: i64, max_bytes: usize) -> (Option<u16>, String) {
    let client = match reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_millis(timeout_ms.max(1) as u64))
        .build()
    {
        Ok(c) => c,
        Err(_) => return (None, String::new()),
    };
    let resp = match client.get(url).send() {
        Ok(r) => r,
        Err(_) => return (None, String::new()),
    };
    let status = resp.status().as_u16();
    // Capped read: at most max_bytes off the wire, then one lossy decode. blocking::Response
    // implements std::io::Read, so the C++ 8 KiB read loop ports directly.
    let mut raw: Vec<u8> = Vec::new();
    let mut reader = resp;
    use std::io::Read as _;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len() + n > max_bytes {
                    raw.extend_from_slice(&buf[..max_bytes.saturating_sub(raw.len())]);
                    break; // cap reached mid-chunk
                }
                raw.extend_from_slice(&buf[..n]);
            }
            Err(_) => break,
        }
    }
    (Some(status), String::from_utf8_lossy(&raw).into_owned())
}

/// The server answers /health at all (any status): "is something there".
pub fn port_up(host: &str, port: i32) -> bool {
    let url = format!("http://{}:{}/health", probe_addr(host), port);
    let (status, _) = http_get(&url, 3000, 4096);
    status.is_some()
}

/// /health answered 200: "the server is ready for work".
pub fn health_ok(host: &str, port: i32) -> bool {
    let url = format!("http://{}:{}/health", probe_addr(host), port);
    let (status, _) = http_get(&url, 3000, 4096);
    status == Some(200)
}

/// The /metrics scrape for the watchdog; empty map when the server does not answer.
pub fn scrape(host: &str, port: i32) -> BTreeMap<String, f64> {
    let url = format!("http://{}:{}/metrics", probe_addr(host), port);
    let (status, body) = http_get(&url, 3000, 1 << 20);
    if status.is_some() {
        parse_metrics(&body)
    } else {
        BTreeMap::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_addr_maps_wildcards_to_loopback() {
        assert_eq!(probe_addr(""), "127.0.0.1");
        assert_eq!(probe_addr("0.0.0.0"), "127.0.0.1");
        assert_eq!(probe_addr("::"), "127.0.0.1");
        assert_eq!(probe_addr("[::]"), "127.0.0.1");
        assert_eq!(probe_addr("127.0.0.1"), "127.0.0.1");
        assert_eq!(probe_addr("localhost"), "localhost");
    }

    #[test]
    fn parse_metrics_keeps_llamacpp_counters_only() {
        let body = "# TYPE llamacpp:tokens_predicted_total counter\n\
llamacpp:tokens_predicted_total 42\n\
llamacpp:n_eval_total{model=\"x\"} 7\n\
other_counter 3\n\
llamacpp:not_a_number abc\n\
noperiod 5\n";
        let m = parse_metrics(body);
        assert_eq!(m.len(), 1);
        assert!((m["tokens_predicted_total"] - 42.0).abs() < 1e-9);
    }

    #[test]
    fn decode_rate_and_no_verdicts() {
        let mut prev = BTreeMap::new();
        prev.insert("tokens_predicted_total".to_string(), 10.0);
        prev.insert("tokens_predicted_seconds_total".to_string(), 2.0);
        let mut cur = prev.clone();
        cur.insert("tokens_predicted_total".to_string(), 30.0);
        cur.insert("tokens_predicted_seconds_total".to_string(), 4.0);
        assert!((sample_decode_rate(&prev, &cur) - 10.0).abs() < 1e-9);
        // empty sample → no verdict
        assert_eq!(sample_decode_rate(&BTreeMap::new(), &cur), -1.0);
        // counters did not advance (idle) → no verdict, never "slow"
        assert_eq!(sample_decode_rate(&prev, &prev), -1.0);
        // missing keys read as 0 → dt <= 0 → no verdict
        let mut other = BTreeMap::new();
        other.insert("unrelated".to_string(), 1.0);
        assert_eq!(sample_decode_rate(&prev, &other), -1.0);
    }

    #[test]
    fn nvcc_release_parsing() {
        assert_eq!(parse_nvcc_release("nvcc: NVIDIA (R) Cuda compiler driver\nrelease 12.4"), Some((12, 4)));
        assert_eq!(parse_nvcc_release("release 13"), Some((13, 0)));
        assert_eq!(parse_nvcc_release("no version here"), None);
    }

    #[test]
    fn a3b_threads_rule() {
        let mut v = crate::stack_conf::Values::new();
        let c = crate::stack_conf::StackConf::new(v.clone());
        assert_eq!(a3b_threads(&c, 8), 4); // clamp floor
        assert_eq!(a3b_threads(&c, 16), 8);
        assert_eq!(a3b_threads(&c, 64), 12); // clamp ceiling
        v.insert("A3B_THREADS".to_string(), "6".to_string());
        let c2 = crate::stack_conf::StackConf::new(v);
        assert_eq!(a3b_threads(&c2, 64), 6); // explicit wins
    }

    #[cfg(unix)]
    #[test]
    fn proc_state_reports_current_process_alive() {
        let st = proc_state(std::process::id() as i32);
        assert!(!st.is_empty(), "expected non-empty process state for self");
        assert!(!st.starts_with('Z'), "current process must not be a zombie: {st}");
    }
}