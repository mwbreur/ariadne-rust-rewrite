//! `ariadne stack-manifest` — a versioned, secret-free description of the configured local
//! inference stack, for optional external observers (issue #67; coordinated with
//! mwbreur/realtime-atlas#12/#27 by documentation only).
//!
//! The manifest answers "what local services exist, on which endpoints, owned by which
//! processes, declaring which capabilities" without giving an observer any secret, any private
//! path, or any runtime dependency on Ariadne. It is emitted as JSON from
//! `ariadne stack-manifest --json`; the plain form prints a short human summary.
//!
//! ## What is never serialized
//!
//! - API keys, passwords, authorization headers, tokens. The builder reads a fixed whitelist of
//!   stack.conf keys (hosts, ports, enable flags, model repo/file names, slot counts) — nothing
//!   else, and no environment variables at all.
//! - Prompt text, generated content, session data: the manifest describes topology, not traffic.
//! - Absolute model/cache/install paths: model identity is reduced to a deliberately limited
//!   display name (`<repo>/<file-basename>`); directories never appear.
//! - The home directory itself appears only as a one-way hash (the stack instance id), never as
//!   a path string.
//!
//! Diagnostic error strings are sanitized too: invalid addresses are reported as generic codes
//! (`invalid-address`) without echoing the offending value back.
//!
//! ## Determinism
//!
//! Given fixed inputs (conf values, home path, clock timestamp, observed processes, generation
//! counters), the rendered bytes are stable: endpoint order is the fixed role order
//! main → auxiliary → vision → afe, object keys are alphabetically sorted by serde_json's
//! BTreeMap, identities are SHA-256 derivations (never random per run), and the stack instance id
//! is derived from the home directory alone. Probing is off unless requested, so network state
//! cannot perturb the output unless the operator opts in.
//!
//! ## Process identity and generation
//!
//! Where a pid file exists under `<home>/run`, each endpoint carries a process block:
//! pid, executable basename, procfs start ticks on Linux (field 22 of /proc/<pid>/stat; best
//! effort elsewhere), a stable `identity` hash over (pid, start ticks, executable) and a
//! `generation` counter. Two services running the same binary get distinct identities because
//! their pids differ; a restart produces a new identity (new pid and/or start ticks), so
//! consumers can tell old metrics belong to a dead process. The generation counter lives in a
//! small sidecar next to the pid files and increments whenever the observed identity changes —
//! the only state this read-only report ever writes, and only when something actually changed.
//!
//! ## Metric scope
//!
//! Every endpoint declares `metric_scope` so consumers cannot double-count GPU/RAM/process
//! counters:
//! - `"process"` — resource metrics belong to the serving process; dedupe by process identity.
//! - `"endpoint"` — the endpoint is a slot inside another endpoint's shared process; its own
//!   counters are endpoint-level while the process-level ones are counted once under the owner.
//! - `"host"` — reserved for machine-wide entries (none today); documented so the vocabulary is
//!   forward-compatible.
//!
//! Roles sharing one process keep their role distinction: aux served as slot 0 of main keeps its
//! own endpoint entry (role `auxiliary`, same address, same process identity as main) instead of
//! being folded into main.
//!
//! ## Schema evolution & compatibility policy
//!
//! - The manifest schema is versioned (`schema_version`). Current: **2**. Version **1** was the
//!   draft shape circulated during the realtime-atlas coordination (#12/#27): same top-level
//!   fields minus `metric_scope`, `process` blocks and the `compatibility` block, plus fields
//!   that did not survive into the final shape.
//! - Readers MUST ignore unknown fields (`parse_manifest` does: it never sets
//!   `deny_unknown_fields`) and MUST tolerate missing optional fields. Writers treat additive
//!   changes as minor: new fields may appear without bumping `schema_version`; removing or
//!   renaming a field bumps the major version.
//! - Supported versions: [1, 2]. A manifest carrying any other version is rejected with a
//!   sanitized error (no content echoed), so an observer fails loudly rather than misreading.
//! - Telemetry compatibility is declared per stack in the `compatibility` block (Prometheus text
//!   exposition, `llamacpp:` namespace) so observers know what `/metrics` will look like without
//!   probing.
//! - Loopback defaults are preserved verbatim; a non-loopback bind is reported explicitly
//!   (`exposure: "explicit-remote"`), never silently normalised. Remote exposure stays a
//!   configuration decision the operator makes in stack.conf — the manifest only reports it.
//!
//! ## Integration boundary
//!
//! Ariadne neither starts, stops nor depends on any observer. With no observer installed the
//! stack behaves exactly as before; the manifest command itself touches nothing but the conf,
//! the pid files and its own tiny generation sidecars.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::stack_conf::{Paths, StackConf, load_conf};

/// The schema version this build emits.
pub const SCHEMA_VERSION: u32 = 2;
/// Versions `parse_manifest` accepts (see the compatibility policy above).
pub const SUPPORTED_SCHEMA_VERSIONS: &[u32] = &[1, SCHEMA_VERSION];

/// One running server, as observed from pid files + procfs. Platform-best-effort: outside Linux
/// `start_ticks` and `executable` may be empty — identity then rests on the pid alone, which is
/// still honest ("where available").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedProcess {
    pub pid: i32,
    /// procfs starttime (clock ticks since boot), Linux only.
    pub start_ticks: Option<u64>,
    /// Executable basename only — absolute install paths are never serialized.
    pub executable: String,
}

impl ObservedProcess {
    /// Stable identity over (pid, start ticks, executable): distinct per service even for the
    /// same binary, and fresh after a restart. Derived, never random.
    pub fn identity(&self) -> String {
        format!(
            "proc-{}",
            hex64(&format!("{}:{}:{}", self.pid, self.start_ticks.unwrap_or(0), self.executable))
        )
    }
}

fn hex64(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    let d = h.finalize();
    let mut out = String::with_capacity(16);
    for b in &d[..8] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Probe result for one endpoint: (reachable, ready). `ready` needs HTTP 200 on /health.
pub type ProbeOutcome = (bool, bool);

/// Everything the pure builder needs. Owned, fixed inputs in → fixed bytes out.
pub struct ManifestInputs {
    /// The Ariadne home directory; hashed (never serialized) into the stack instance id.
    pub home: PathBuf,
    pub conf: StackConf,
    pub build_version: String,
    /// Unix seconds for `generated_at` — injected, so output is byte-stable under test.
    pub now_unix: i64,
    /// Keyed by pid-file role name: "main", "aux", "vis", "afe". Absent key = not running.
    pub observed: BTreeMap<String, ObservedProcess>,
    /// Persisted generation counters per pid-file role name (see `reconcile_generations`).
    pub generations: BTreeMap<String, u64>,
    /// Keyed the same way; absent key = not probed (observed availability stays null).
    pub probes: BTreeMap<String, ProbeOutcome>,
}

impl ManifestInputs {
    pub fn new(
        home: impl Into<PathBuf>,
        conf: StackConf,
        build_version: impl Into<String>,
        now_unix: i64,
        observed: BTreeMap<String, ObservedProcess>,
        generations: BTreeMap<String, u64>,
    ) -> Self {
        Self {
            home: home.into(),
            conf,
            build_version: build_version.into(),
            now_unix,
            observed,
            generations,
            probes: BTreeMap::new(),
        }
    }
}

/// Role table: (endpoint id, role label, pid-file name, required?, optional?).
const ROLES: [(&str, &str, &str, bool, bool); 4] = [
    ("main", "main", "main", true, false),
    ("aux", "auxiliary", "aux", false, true),
    ("vision", "vision", "vis", false, true),
    ("afe", "afe", "afe", false, true),
];

/// Build the manifest as a serde_json Value. Pure: no env, no network, no clock.
pub fn build_manifest(i: &ManifestInputs) -> Value {
    let c = &i.conf;
    let (mh, mp) = c.host_port("main");
    let stack_id = format!("stk-{}", hex64(&format!("stack:{}", i.home.display())));

    let mut endpoints = Vec::with_capacity(ROLES.len());
    for (id, role, pid_name, required, optional) in ROLES {
        endpoints.push(endpoint_object(i, id, role, pid_name, required, optional, &mh, mp));
    }

    json!({
        "schema_version": SCHEMA_VERSION,
        "ariadne_version": i.build_version,
        "stack_id": stack_id,
        "generated_at": i.now_unix,
        "endpoints": endpoints,
        "compatibility": {
            "schema_versions_supported": SUPPORTED_SCHEMA_VERSIONS,
            "telemetry": {
                "format": "prometheus-text",
                "namespace": "llamacpp:",
                "version": 1,
            },
        },
    })
}

/// Render deterministically: pretty JSON + trailing newline. Byte-stable for fixed inputs.
pub fn render_manifest(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".to_string());
    s.push('\n');
    s
}

#[allow(clippy::too_many_arguments)]
fn endpoint_object(
    i: &ManifestInputs,
    id: &str,
    role: &str,
    pid_name: &str,
    required: bool,
    optional: bool,
    main_host: &str,
    main_port: i32,
) -> Value {
    let c = &i.conf;
    let (host, port) = match role {
        "main" => (main_host.to_string(), main_port),
        "auxiliary" => c.host_port("aux"),
        "vision" => c.host_port("vis"),
        _ => ("127.0.0.1".to_string(), c.integer("AFE_PORT", 8888) as i32),
    };
    let enabled = match role {
        "main" => true, // always declared
        "auxiliary" => c.enabled("aux"),
        "vision" => c.enabled("vis"),
        _ => c.flag("AFE_ENABLED", true),
    };

    // Address validation: sanitize everything unparseable into a generic code — never echo the
    // value back (a hostile conf could hide a secret-shaped string in MAIN_HOST).
    let addr_ok = valid_host(&host) && valid_port(port);
    let exposure = if !addr_ok {
        None
    } else if is_loopback(&host) {
        Some("loopback")
    } else {
        // 0.0.0.0/:: bind every interface; anything else is an explicit remote bind. Both are
        // reported, never normalised away.
        Some("explicit-remote")
    };

    let loopback = addr_ok && is_loopback(&host);
    let (host_out, port_out): (String, i32) =
        if addr_ok { (host.clone(), port) } else { (String::new(), 0) };
    let mut address = json!({
        "host": host_out,
        "port": port_out,
        "protocol": "http",
        "loopback": loopback,
    });
    if let Some(e) = exposure {
        address["exposure"] = json!(e);
    }

    // Aux served as slot 0 of main shares main's process — same identity, same generation,
    // role kept distinct. Its metrics are endpoint-scoped; main's are process-scoped.
    let shares_main = role == "auxiliary" && addr_ok && host == main_host && port == main_port;
    let scope = if shares_main { "endpoint" } else { "process" };
    let proc_name = if shares_main { "main" } else { pid_name };

    let mut ep = json!({
        "id": id,
        "role": role,
        "address": address,
        "valid": addr_ok,
        "enabled": enabled,
        "required": required,
        "optional": optional,
        "capabilities": capabilities(role, c),
        "metric_scope": scope,
        "observed": observed_block(i, pid_name),
    });
    if !addr_ok {
        ep["error"] = json!("invalid-address");
    }

    if let Some(p) = i.observed.get(proc_name) {
        let gnum = *i.generations.get(proc_name).unwrap_or(&0);
        ep["process"] = json!({
            "pid": p.pid,
            "generation": gnum,
            "start_ticks": p.start_ticks,
            "executable": p.executable,
            "identity": p.identity(),
        });
    }

    // Model display identity: repo + file BASENAME only. Absolute MMPROJ/LLAMA_DIR-style paths
    // are reduced to their file name; cache directories never appear.
    let (repo_key, file_key) = match role {
        "main" => ("MAIN_REPO", "MAIN_FILE"),
        "auxiliary" => ("AUX_REPO", "AUX_FILE"),
        "vision" => ("VIS_REPO", "VIS_FILE"),
        _ => ("AFE_REPO", "AFE_FILE"),
    };
    let display = model_display(&c.str(repo_key, ""), &c.str(file_key, ""));
    if !display.is_empty() {
        ep["model"] = json!({ "display": display });
    }
    if role == "main" {
        ep["slots"] = json!(c.integer("MAIN_SLOTS", 1));
    }
    ep
}

fn capabilities(role: &str, c: &StackConf) -> Vec<&'static str> {
    match role {
        "main" => {
            let mut v = vec!["chat", "health", "metrics", "slots"];
            if c.flag("MAIN_VISION", false) {
                v.push("vision");
            }
            v
        }
        "auxiliary" => vec!["chat", "health", "metrics"],
        "vision" => vec!["vision", "health", "metrics"],
        _ => vec!["health", "metrics"],
    }
}

fn observed_block(i: &ManifestInputs, pid_name: &str) -> Value {
    match i.probes.get(pid_name) {
        Some((reachable, ready)) => json!({
            "available": reachable,
            "ready": *ready,
            "last_observed": i.now_unix,
        }),
        // Not probed (or probed and skipped): absence is NOT failure — null says "unknown".
        None => json!({ "available": null, "ready": null, "last_observed": null }),
    }
}

/// Limited display identity for a model: "<repo>/<file basename>", or just the basename/repo
/// when one side is empty. Absolute paths collapse to their file name — nothing else survives.
fn model_display(repo: &str, file: &str) -> String {
    let base = if file.is_empty() {
        String::new()
    } else {
        Path::new(file)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let repo = repo.trim();
    if repo.is_empty() {
        return base;
    }
    if base.is_empty() {
        return repo.to_string();
    }
    format!("{repo}/{base}")
}

// ---- address validation ---------------------------------------------------------------

/// IPv4 literal, IPv6 literal (contains ':'), or the bare name "localhost". Anything else —
/// slashes, control characters, spaces, env-var leftovers — is invalid.
pub fn valid_host(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    if host.contains(':') {
        return host.parse::<std::net::Ipv6Addr>().is_ok();
    }
    host.parse::<std::net::Ipv4Addr>().is_ok()
}

pub fn valid_port(port: i32) -> bool {
    (1..=65535).contains(&port)
}

fn is_loopback(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return ip.is_loopback();
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        return ip.is_loopback();
    }
    false
}

// ---- tolerant parsing (readers / compatibility tests) -----------------------------------

#[derive(Debug, Deserialize)]
pub struct ParsedEndpoint {
    pub id: String,
    pub role: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Optional since v1; absent in the v1 draft shape.
    #[serde(default)]
    pub metric_scope: Option<String>,
    #[serde(default)]
    pub process: Option<ParsedProcess>,
}

#[derive(Debug, Deserialize)]
pub struct ParsedProcess {
    pub pid: i64,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub identity: String,
}

#[derive(Debug, Deserialize)]
pub struct ParsedManifest {
    pub schema_version: u32,
    #[serde(default)]
    pub ariadne_version: String,
    #[serde(default)]
    pub stack_id: String,
    #[serde(default)]
    pub generated_at: i64,
    #[serde(default)]
    pub endpoints: Vec<ParsedEndpoint>,
    /// Optional since v2; the compatibility block did not exist in the v1 draft.
    #[serde(default)]
    pub compatibility: Option<Value>,
}

/// Parse manifest JSON tolerantly: unknown fields ignored, optional fields defaulted. Errors are
/// sanitized — serde messages can quote offending values, so they never reach the caller.
pub fn parse_manifest(text: &str) -> Result<ParsedManifest, String> {
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Err("malformed manifest JSON".to_string()),
    };
    let parsed: ParsedManifest = match serde_json::from_value(v) {
        Ok(p) => p,
        Err(_) => return Err("manifest JSON does not match the expected schema".to_string()),
    };
    if !SUPPORTED_SCHEMA_VERSIONS.contains(&parsed.schema_version) {
        return Err(format!(
            "unsupported manifest schema version (supported: {})",
            SUPPORTED_SCHEMA_VERSIONS
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(parsed)
}

// ---- observation: pid files, procfs, generation sidecars -------------------------------

/// Liveness: the stack's own zombie-aware check on unix; a plain truthy answer elsewhere
/// (there is no portable process table to consult). Best effort, never fatal.
#[cfg(unix)]
fn pid_running(pid: i32) -> bool {
    crate::proc::pid_alive(pid)
}

#[cfg(not(unix))]
fn pid_running(_pid: i32) -> bool {
    true
}

/// Read <run>/<name>.pid for every role; assemble what procfs can tell us. Best effort:
/// missing files, dead pids and unreadable procfs yield no entry (never an error).
pub fn collect_observed(run_dir: &Path) -> BTreeMap<String, ObservedProcess> {
    let mut out = BTreeMap::new();
    for (_, _, pid_name, _, _) in ROLES {
        let pid = read_pid(&run_dir.join(format!("{pid_name}.pid")));
        if pid <= 0 || !pid_running(pid) {
            continue;
        }
        out.insert(
            pid_name.to_string(),
            ObservedProcess {
                pid,
                start_ticks: proc_start_ticks(pid),
                executable: exe_basename(pid),
            },
        );
    }
    out
}

fn read_pid(p: &Path) -> i32 {
    match std::fs::read_to_string(p) {
        Ok(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0)
            .map(|v| v as i32)
            .unwrap_or(0),
        Err(_) => 0,
    }
}

/// procfs starttime (field 22 of /proc/<pid>/stat, clock ticks since boot). Linux only;
/// None elsewhere or when unreadable. Comm may contain spaces: cut after the LAST ')'.
#[cfg(target_os = "linux")]
pub fn proc_start_ticks(pid: i32) -> Option<u64> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = raw.rfind(')')?;
    let tail = &raw[close + 1..];
    // field 3 is the first token after comm; starttime is field 22 → index 19 in tail.
    let f: Vec<&str> = tail.split_whitespace().collect();
    f.get(19)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
pub fn proc_start_ticks(_pid: i32) -> Option<u64> {
    None
}

/// Executable basename via /proc/<pid>/exe; "" where unavailable. Basename only, always.
#[cfg(unix)]
pub fn exe_basename(pid: i32) -> String {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(p) => p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

#[cfg(not(unix))]
pub fn exe_basename(_pid: i32) -> String {
    String::new()
}

/// Generation bookkeeping: <run>/<name>.gen holds "<generation> <identity>". When the observed
/// identity differs from the stored one (a restart), the counter increments and is rewritten —
/// consumers must not attach old metrics to a new process. First sighting starts at 1.
pub fn reconcile_generations(run_dir: &Path, observed: &BTreeMap<String, ObservedProcess>) -> BTreeMap<String, u64> {
    let mut gens = BTreeMap::new();
    for (_, _, pid_name, _, _) in ROLES {
        let path = run_dir.join(format!("{pid_name}.gen"));
        let stored = std::fs::read_to_string(&path).unwrap_or_default();
        let (mut g, stored_identity) = match stored.split_once(' ') {
            Some((g, ident)) => (g.trim().parse::<u64>().unwrap_or(0), ident.trim().to_string()),
            None => (0, String::new()),
        };
        match observed.get(pid_name) {
            Some(p) => {
                let identity = p.identity();
                if identity != stored_identity {
                    g += 1;
                    let _ = std::fs::create_dir_all(run_dir);
                    let _ = std::fs::write(&path, format!("{g} {identity}\n"));
                }
                gens.insert(pid_name.to_string(), g.max(1));
            }
            None => {
                gens.insert(pid_name.to_string(), g);
            }
        }
    }
    gens
}

// ---- CLI ------------------------------------------------------------------------------

/// `ariadne stack-manifest [--json] [--probe]` — exit code, printing to stdout/stderr.
/// Probing is opt-in (--probe, 500 ms timeout); an unreachable optional service is reported,
/// never fatal.
pub fn cmd_stack_manifest(args: &[String], home: &Path) -> i32 {
    let mut want_json = false;
    let mut want_probe = false;
    for a in args {
        match a.as_str() {
            "--json" => want_json = true,
            "--probe" => want_probe = true,
            _ => {
                eprintln!("stack-manifest: unknown argument (usage: ariadne stack-manifest [--json] [--probe])");
                return 2;
            }
        }
    }

    let paths = Paths::new(home.to_path_buf());
    // create=false: a read-only report leaves the conf untouched.
    let (conf, _) = load_conf(&paths, false);
    let observed = collect_observed(&paths.run());
    let generations = reconcile_generations(&paths.run(), &observed);

    let mut probes = BTreeMap::new();
    if want_probe {
        for (_, _, pid_name, _, _) in ROLES {
            let (host, port) = endpoint_address(&conf, pid_name);
            let url = format!("http://{}:{}/health", crate::proc::probe_addr(&host), port);
            let (status, _) = crate::proc::http_get(&url, 500, 1024);
            probes.insert(pid_name.to_string(), (status.is_some(), status == Some(200)));
        }
    }

    let inputs = ManifestInputs::new(
        paths.home.clone(),
        conf,
        env!("CARGO_PKG_VERSION"),
        unix_now(),
        observed,
        generations,
    );
    let mut inputs = inputs;
    inputs.probes = probes;
    let manifest = build_manifest(&inputs);

    if want_json {
        println!("{}", render_manifest(&manifest));
        return 0;
    }
    print_human(&manifest);
    0
}

fn endpoint_address(c: &StackConf, pid_name: &str) -> (String, i32) {
    match pid_name {
        "aux" => c.host_port("aux"),
        "vis" => c.host_port("vis"),
        "afe" => ("127.0.0.1".to_string(), c.integer("AFE_PORT", 8888) as i32),
        _ => c.host_port("main"),
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Human summary: ids, roles, addresses, scopes, process state — no secrets, no absolute paths.
fn print_human(m: &Value) {
    let stack = m["stack_id"].as_str().unwrap_or("?");
    println!(
        "ariadne stack manifest — schema {} (ariadne {})",
        m["schema_version"],
        m["ariadne_version"]
    );
    println!("stack: {stack}");
    if let Some(eps) = m["endpoints"].as_array() {
        for ep in eps {
            let id = ep["id"].as_str().unwrap_or("?");
            let a = &ep["address"];
            let addr = format!(
                "http://{}:{}",
                a["host"].as_str().unwrap_or(""),
                a["port"].as_u64().unwrap_or(0)
            );
            let exposure = a["exposure"].as_str().unwrap_or("?");
            let state = if ep["enabled"].as_bool().unwrap_or(false) {
                "enabled"
            } else {
                "disabled"
            };
            let caps: Vec<String> = ep["capabilities"]
                .as_array()
                .map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let scope = ep["metric_scope"].as_str().unwrap_or("?");
            let proc = if ep["process"].is_null() {
                "stopped".to_string()
            } else {
                format!(
                    "pid {} gen {}",
                    ep["process"]["pid"].as_i64().unwrap_or(0),
                    ep["process"]["generation"].as_u64().unwrap_or(0)
                )
            };
            println!(
                "{:<8} {:<26} {:<15} {:<9} caps: [{}] scope: {:<8} {}",
                id,
                addr,
                exposure,
                state,
                caps.join(" "),
                scope,
                proc
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXED_NOW: i64 = 1_735_689_600; // 2025-01-01T00:00:00Z
    const SENTINEL_KEY: &str = "***";
    const SENTINEL_PASS: &str = "hunter2-not-a-real-password";
    const SENTINEL_PROMPT: &str = "summarize-the-private-session-contents";

    /// A representative stack.conf fixture: main+aux share :8080, vision disabled, AFE on
    /// :8888, plus junk keys carrying secret-shaped values that must never surface.
    fn representative_conf() -> StackConf {
        let mut v = BTreeMap::new();
        v.insert("MAIN_HOST".to_string(), "127.0.0.1".to_string());
        v.insert("MAIN_PORT".to_string(), "8080".to_string());
        v.insert("MAIN_SLOTS".to_string(), "3".to_string());
        v.insert("MAIN_REPO".to_string(), "ISTA-DASLab/Qwen3.8-27B-GSQ-RCO-GGUF".to_string());
        // Absolute path: redacted to the basename in the display identity.
        v.insert("MAIN_FILE".to_string(), "/abs/models/Qwen3.8-27B-IQ3_XXS.gguf".to_string());
        v.insert("AUX_HOST".to_string(), "127.0.0.1".to_string());
        v.insert("AUX_PORT".to_string(), "8080".to_string()); // slot 0 of main
        v.insert("AUX_ENABLED".to_string(), "1".to_string());
        v.insert("AUX_REPO".to_string(), "ISTA-DASLab/Qwen3.8-27B-GSQ-RCO-GGUF".to_string());
        v.insert("AUX_FILE".to_string(), "Qwen3.8-27B-IQ3_XXS.gguf".to_string());
        v.insert("VIS_ENABLED".to_string(), "0".to_string()); // optional, disabled: reflected, not failed
        v.insert("VIS_PORT".to_string(), "8082".to_string());
        v.insert("AFE_ENABLED".to_string(), "1".to_string());
        v.insert("AFE_PORT".to_string(), "8888".to_string());
        v.insert("AFE_REPO".to_string(), "unsloth/Qwen3.6-35B-A3B-MTP-GGUF".to_string());
        v.insert("AFE_FILE".to_string(), "Qwen3.6-35B-A3B-UD-IQ3_XXS.gguf".to_string());
        // Secret-shaped junk: the builder whitelists keys, so none of this can leak.
        v.insert("OPENAI_API_KEY".to_string(), SENTINEL_KEY.to_string());
        v.insert("DB_PASSWORD".to_string(), SENTINEL_PASS.to_string());
        v.insert("LAST_PROMPT".to_string(), SENTINEL_PROMPT.to_string());
        StackConf::new(v)
    }

    fn fake_processes() -> BTreeMap<String, ObservedProcess> {
        let mut m = BTreeMap::new();
        m.insert(
            "main".to_string(),
            ObservedProcess {
                pid: 4242,
                start_ticks: Some(9_876_543),
                executable: "llama-server".into(),
            },
        );
        m.insert(
            "afe".to_string(),
            ObservedProcess {
                pid: 5300,
                start_ticks: Some(9_876_999),
                executable: "llama-server".into(),
            },
        );
        m
    }

    fn fixed_inputs(conf: &StackConf, home: &Path, observed: &BTreeMap<String, ObservedProcess>, gens: &BTreeMap<String, u64>) -> ManifestInputs {
        ManifestInputs::new(home, conf.clone(), "1.7.5", FIXED_NOW, observed.clone(), gens.clone())
    }

    #[test]
    fn golden_fixture_matches_representative_stack() {
        let conf = representative_conf();
        let observed = fake_processes();
        let gens = BTreeMap::new();
        let v = build_manifest(&fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens));
        let rendered = render_manifest(&v);
        if std::env::var("ARW_WRITE_GOLDEN").is_ok() {
            std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/manifest_golden.json"), &rendered).unwrap();
            println!("golden fixture written");
            return;
        }
        let golden = include_str!("../tests/manifest_golden.json");
        assert_eq!(rendered, golden, "manifest output drifted from the golden fixture");
    }

    #[test]
    fn deterministic_output_byte_stable() {
        let conf = representative_conf();
        let observed = fake_processes();
        let gens = BTreeMap::new();
        let a = render_manifest(&build_manifest(&fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens)));
        let b = render_manifest(&build_manifest(&fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens)));
        assert_eq!(a, b);
        // Identities derive from inputs, not from a random seed: same input → same id; different
        // homes → different ids.
        let id1 = build_manifest(&fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens))["stack_id"]
            .as_str()
            .unwrap()
            .to_string();
        let id2 = build_manifest(&fixed_inputs(&conf, Path::new("/other/home"), &observed, &gens))["stack_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(id1, id2, "different homes must derive different stack ids");
        assert!(id1.starts_with("stk-"));
    }

    #[test]
    fn role_sharing_preserved_with_shared_process() {
        let conf = representative_conf(); // AUX_PORT == MAIN_PORT
        let observed = fake_processes();
        let mut gens = BTreeMap::new();
        gens.insert("main".to_string(), 3);
        let v = build_manifest(&fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens));
        let eps = v["endpoints"].as_array().unwrap();
        let main = &eps[0];
        let aux = &eps[1];
        assert_eq!(main["role"], "main");
        assert_eq!(aux["role"], "auxiliary"); // role distinction kept, not folded into main
        assert_eq!(main["address"]["port"], 8080);
        assert_eq!(aux["address"]["port"], 8080);
        // Same process identity + generation for the shared server...
        assert_eq!(main["process"]["identity"], aux["process"]["identity"]);
        assert_eq!(main["process"]["generation"], 3);
        assert_eq!(aux["process"]["generation"], 3);
        // ...but different metric scope: aux is a slot inside main's process.
        assert_eq!(main["metric_scope"], "process");
        assert_eq!(aux["metric_scope"], "endpoint");
    }

    #[test]
    fn distinct_process_identities_for_same_binary() {
        let a = ObservedProcess {
            pid: 100,
            start_ticks: Some(1000),
            executable: "llama-server".into(),
        };
        let b = ObservedProcess {
            pid: 200,
            start_ticks: Some(1000),
            executable: "llama-server".into(),
        };
        let c = ObservedProcess {
            pid: 100,
            start_ticks: Some(2000),
            executable: "llama-server".into(),
        };
        assert_ne!(a.identity(), b.identity(), "same binary, different pids → distinct identities");
        assert_ne!(a.identity(), c.identity(), "same pid, restarted → distinct identity");
        assert_eq!(a.identity(), a.clone().identity(), "identity is derived, not random");
    }

    #[test]
    fn disabled_optional_services_reflected_without_failure() {
        let conf = representative_conf(); // VIS_ENABLED=0
        let observed = fake_processes();
        let gens = BTreeMap::new();
        let v = build_manifest(&fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens));
        let vis = &v["endpoints"][2];
        assert_eq!(vis["id"], "vision");
        assert_eq!(vis["enabled"], false);
        assert_eq!(vis["optional"], true);
        assert_eq!(vis["required"], false);
        assert!(vis.get("error").is_none(), "a disabled optional service is not an error");
        assert_eq!(vis["observed"]["available"], Value::Null, "unprobed ≠ failed");
    }

    #[test]
    fn unreachable_optional_service_does_not_fail_manifest() {
        let conf = representative_conf();
        let observed = fake_processes();
        let gens = BTreeMap::new();
        let mut inputs = fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens);
        inputs.probes.insert("vis".to_string(), (false, false)); // unreachable
        let v = build_manifest(&inputs);
        let vis = &v["endpoints"][2];
        assert_eq!(vis["observed"]["available"], false);
        assert_eq!(vis["observed"]["ready"], false);
        assert!(vis.get("error").is_none(), "an unreachable optional service is reported, not fatal");
    }

    #[test]
    fn generation_refreshes_after_simulated_restart() {
        let dir = std::env::temp_dir().join(format!("arw-manifest-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // First sighting: generation starts at 1.
        let p1 = ObservedProcess {
            pid: 111,
            start_ticks: Some(500),
            executable: "llama-server".into(),
        };
        let obs1 = BTreeMap::from([("main".to_string(), p1.clone())]);
        let g1 = reconcile_generations(&dir, &obs1);
        assert_eq!(g1["main"], 1);
        // Unchanged process: generation holds.
        let g1b = reconcile_generations(&dir, &obs1);
        assert_eq!(g1b["main"], 1);
        // Simulated restart: new pid + new start ticks → identity changes → generation refreshes.
        let p2 = ObservedProcess {
            pid: 222,
            start_ticks: Some(777),
            executable: "llama-server".into(),
        };
        let obs2 = BTreeMap::from([("main".to_string(), p2.clone())]);
        let g2 = reconcile_generations(&dir, &obs2);
        assert_eq!(g2["main"], 2, "restart must refresh the generation");
        assert_ne!(p1.identity(), p2.identity());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secrets_absent_from_serialized_output_and_error_strings() {
        let conf = representative_conf();
        let observed = fake_processes();
        let gens = BTreeMap::new();
        let rendered = render_manifest(&build_manifest(&fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens)));
        for sentinel in [SENTINEL_KEY, SENTINEL_PASS, SENTINEL_PROMPT] {
            assert!(!rendered.contains(sentinel), "secret leaked into manifest output");
        }
        // Absolute model paths are redacted to the basename.
        assert!(!rendered.contains("/abs/models"));
        assert!(rendered.contains("Qwen3.8-27B-IQ3_XXS.gguf"));
        // Sanitized parse errors: serde can quote offending values, so they must never escape.
        let hostile = format!(r#"{{"schema_version":"{SENTINEL_KEY}"}}"#);
        let err = parse_manifest(&hostile).unwrap_err();
        assert!(!err.contains(SENTINEL_KEY), "parse error echoed a secret-shaped value");
        let err2 = parse_manifest("not json at all").unwrap_err();
        assert!(!err2.contains("not json"), "parse error echoed malformed input");
    }

    #[test]
    fn parses_previous_schema_version_tolerating_unknown_fields() {
        // The v1 draft shape: no metric_scope/process/compatibility, one unknown legacy field.
        let v1 = r#"{
            "schema_version": 1,
            "ariadne_version": "1.7.4",
            "stack_id": "stk-0123456789abcdef",
            "generated_at": 1700000000,
            "legacy_note": "draft shape from realtime-atlas#12",
            "endpoints": [
                {"id": "main", "role": "main", "enabled": true, "optional": false,
                 "capabilities": ["chat", "health"]}
            ]
        }"#;
        let m = parse_manifest(v1).expect("v1 draft must parse tolerantly");
        assert_eq!(m.schema_version, 1);
        assert_eq!(m.endpoints.len(), 1);
        assert_eq!(m.endpoints[0].metric_scope, None);
        assert_eq!(m.compatibility, None);
        // Unknown schema versions fail loudly, sanitized.
        let bad = r#"{"schema_version": 99, "endpoints": []}"#;
        let err = parse_manifest(bad).unwrap_err();
        assert!(err.contains("unsupported"));
    }

    #[test]
    fn address_validation_and_exposure_policy() {
        assert!(valid_host("127.0.0.1"));
        assert!(valid_host("::1"));
        assert!(valid_host("localhost"));
        assert!(!valid_host("0.0.0.0x"));
        assert!(!valid_host(""));
        assert!(!valid_host("127.0.0.1/path")); // slashes refused
        assert!(valid_port(8080));
        assert!(!valid_port(0));
        assert!(!valid_port(70000));
        assert!(is_loopback("127.0.0.1") && is_loopback("::1") && is_loopback("localhost"));
        assert!(!is_loopback("0.0.0.0"));
        assert!(!is_loopback("10.0.0.5"));

        // A remote bind stays explicit — never normalised to loopback.
        let mut v = BTreeMap::new();
        v.insert("MAIN_HOST".to_string(), "0.0.0.0".to_string());
        v.insert("MAIN_PORT".to_string(), "8080".to_string());
        let conf = StackConf::new(v);
        let observed = BTreeMap::new();
        let gens = BTreeMap::new();
        let m = build_manifest(&fixed_inputs(&conf, Path::new("/home/observer"), &observed, &gens));
        let main = &m["endpoints"][0];
        assert_eq!(main["address"]["exposure"], "explicit-remote");
        assert_eq!(main["address"]["loopback"], false);

        // An invalid host is reported generically without echoing the value.
        let mut v2 = BTreeMap::new();
        v2.insert("MAIN_HOST".to_string(), format!("evil{SENTINEL_KEY}host"));
        let conf2 = StackConf::new(v2);
        let m2 = build_manifest(&fixed_inputs(&conf2, Path::new("/home/observer"), &observed, &gens));
        let main2 = &m2["endpoints"][0];
        assert_eq!(main2["valid"], false);
        assert_eq!(main2["error"], "invalid-address");
        let s2 = render_manifest(&m2);
        assert!(!s2.contains(SENTINEL_KEY), "invalid-address reporting must not echo the value");
    }
}