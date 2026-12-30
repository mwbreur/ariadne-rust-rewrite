//! `Stack` — the local inference stack: processes, launch lines, commands. Faithful port of C++
//! src/limbo/stack.cpp (the Stack class + every cmd_* command) onto ariadne's Out, proc.rs,
//! spawn.rs and stack_conf.rs helpers; the fake-llama-server lifecycle tests follow issue #32.
//! The module is unix-only (`pub mod stack` is cfg-gated in lib.rs), so libc, /proc state and
//! process groups are used directly.
//!
//! Documented deviations from the C++ (all forced by the Rust harness or issue #32):
//!  * stop_one keeps its own CONT→TERM→KILL ladder (a paused server never sees the TERM that
//!    follows, so CONT goes first) instead of spawn::end_process — the ladder is literal.
//!  * cmd_watch's loop is split into `watch_loop`, which takes a scrape closure and a cycle
//!    bound; production passes the real scrape and usize::MAX, tests drive the decisions with
//!    canned metric maps (issue #32 testability). The "non-empty first scrape" refusal lives in
//!    watch_loop so tests can exercise it through the same closure.
//!  * The limbo launch merges the router-mode flags via lib.rs `router_argv` at the launch
//!    boundary (issue #32); the C++ limbo_argv has no such merge and stays pure.
//!  * cmd_setup's heavy steps (git clone / cmake / make) are private fns; cmd_setup itself is
//!    never run in CI tests (no GPU, network or toolchain needed to gate this crate).

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::proc::{
    a3b_threads, health_ok, machine_physical_cores, port_up, read_text, sample_decode_rate, scrape,
    socket_up, write_text,
};
use crate::proc::{pid_alive, proc_state, probe_nvcc, run, run_capture, which};
use crate::spawn::{poll_exit, spawn_process, Launch};
use crate::stack_conf::{human_size, load_conf, Paths, StackConf};

pub const SERVERS: [&str; 3] = ["main", "aux", "vis"];
/// PROFILES — the accepted profile names (C++ kProfiles).
pub const PROFILES: [&str; 4] = ["dense", "a3b", "strata", "limbo"];

pub fn is_profile(s: &str) -> bool {
    PROFILES.contains(&s)
}

const A3B_ALIAS: &str = "qwen3.6-35b-a3b";

// ─────────────────────────── output (C++ Out) ───────────────────────────

fn paint(on: bool, code: &str, s: &str) -> String {
    if on {
        format!("{code}{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

const K_GREEN: &str = "\x1b[32m";
const K_YELLOW: &str = "\x1b[33m";
const K_RED: &str = "\x1b[31m";
const K_DIM: &str = "\x1b[2m";
const K_HEAD: &str = "\x1b[1;36m";

/// The C++ Out: quiet suppresses everything; colour codes only when asked.
#[derive(Debug, Clone)]
pub struct Out {
    pub quiet: bool,
    pub color: bool,
}

impl Out {
    pub fn ok(&self, t: &str, d: &str) {
        if self.quiet {
            return;
        }
        println!(
            "  {} {t}{}",
            paint(self.color, K_GREEN, "✓"),
            if d.is_empty() { String::new() } else { format!(" {}", paint(self.color, K_DIM, d)) }
        );
    }
    pub fn warn(&self, t: &str, d: &str) {
        if self.quiet {
            return;
        }
        println!(
            "  {} {t}{}",
            paint(self.color, K_YELLOW, "⚠"),
            if d.is_empty() { String::new() } else { format!(" {}", paint(self.color, K_DIM, d)) }
        );
    }
    pub fn bad(&self, t: &str, d: &str) {
        if self.quiet {
            return;
        }
        println!(
            "  {} {t}{}",
            paint(self.color, K_RED, "✗"),
            if d.is_empty() { String::new() } else { format!(" {}", paint(self.color, K_DIM, d)) }
        );
    }
    pub fn dim(&self, t: &str) {
        if self.quiet {
            return;
        }
        println!(
            "  {} {}",
            paint(self.color, K_DIM, "·"),
            paint(self.color, K_DIM, t)
        );
    }
    pub fn note(&self, t: &str) {
        if self.quiet {
            return;
        }
        println!("    {}", paint(self.color, K_DIM, t));
    }
    pub fn section(&self, t: &str) {
        if self.quiet {
            return;
        }
        println!("\n{}", paint(self.color, K_HEAD, &format!("◆ {t}")));
    }
    pub fn line(&self, t: &str) {
        if !self.quiet {
            println!("{t}");
        }
    }
}

// ─────────────────── interruptible sleep (C++ g_interrupted / nap) ───────────────────

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_sig: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Install the SIGINT handler once so Ctrl-C flips the interrupt flag (the loops poll it).
fn install_sigint() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if ONCE.set(()).is_err() {
        return;
    }
    unsafe {
        libc::signal(
            libc::SIGINT,
            on_sigint as *const () as usize,
        );
    }
}

/// Sleep `seconds`, waking every 100 ms to check the interrupt flag (C++ nap).
fn nap(seconds: f64) {
    let step = Duration::from_millis(100);
    let mut left = Duration::from_secs_f64(seconds.max(0.0));
    while !INTERRUPTED.load(Ordering::Relaxed) && !left.is_zero() {
        std::thread::sleep(step.min(left));
        left = left.saturating_sub(step);
    }
}

// ─────────────────────────── small helpers ───────────────────────────

fn base(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn executable(p: &str) -> bool {
    if p.is_empty() {
        return false;
    }
    // libc::access expects a NUL-terminated C string. Rust's str::as_ptr()
    // only points to UTF-8 bytes and is not guaranteed to have a trailing NUL.
    // Reject embedded NULs rather than passing an invalid path to libc.
    let Ok(path) = std::ffi::CString::new(p) else {
        return false;
    };
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

/// The first quoted value after an "exe" key in JSON text (C++ regex `"exe"\s*:\s*"([^"]*)"`).
fn find_exe_key(json: &str) -> Option<String> {
    let mut idx = 0;
    while let Some(pos) = json[idx..].find("\"exe\"") {
        let start = idx + pos + 5;
        let rest = &json[start..];
        let trimmed = rest.trim_start();
        if let Some(after_colon) = trimmed.strip_prefix(':') {
            let after_ws = after_colon.trim_start();
            if let Some(body) = after_ws.strip_prefix('"')
                && let Some(end) = body.find('"') {
                    return Some(body[..end].to_string());
                }
        }
        idx = start;
    }
    None
}

/// %g-ish formatting for the watchdog's doubles.
fn fmt_g(v: f64) -> String {
    if v == v.trunc() && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn fmt1(v: f64) -> String {
    format!("{v:.1}")
}

/// Build the Stack a cmd_* runs under: quiet from the CLI, colour when stdout is a TTY.
fn stack_for(a: &crate::Args) -> Stack {
    let mut s = Stack::new(&a.home);
    s.out.quiet = a.quiet;
    s.out.color = std::io::stdout().is_terminal();
    s
}
// ─────────────────────────── the Stack object ───────────────────────────

/// The whole stack: one home directory, the derived paths, and an Out for printing. The C++
/// class holds conf_, paths_, out_; here the conf is per-call (cmd_status/cmd_command build a
/// second one exactly as C++ does), so the struct keeps that shape plus `home` for rebuilding.
pub struct Stack {
    pub home: PathBuf,
    pub paths: Paths,
    pub out: Out,
}

impl Stack {
    /// Build around a HOME directory; quiet=false, colour off (the cmd_* builders set both).
    pub fn new(home: &Path) -> Self {
        Stack {
            home: home.to_path_buf(),
            paths: Paths::new(home),
            out: Out { quiet: false, color: false },
        }
    }

    /// Load <home>/stack.conf (importing ~/.daedalus/stack.conf once); when `create`, first run
    /// writes the defaults and says so through the dim channel (announce=false keeps it down).
    pub fn conf(&self, create: bool, announce: bool) -> StackConf {
        let (c, note) = load_conf(&self.paths, create);
        if announce
            && let Some(n) = note {
                self.out.dim(&n);
            }
        c
    }

    // ───────── pid/log files and state ─────────

    pub fn pid_file(&self, name: &str) -> PathBuf {
        self.paths.run().join(format!("{name}.pid"))
    }

    pub fn log_file(&self, name: &str) -> PathBuf {
        self.paths.logs().join(format!("{name}.log"))
    }

    /// The pid in the file, or 0 when there is none (C++ pid_of: whole string must parse, > 0).
    pub fn pid_of(&self, name: &str) -> i32 {
        let s = read_text(&self.pid_file(name));
        match s.parse::<i64>() {
            Ok(v) if v > 0 => v as i32,
            _ => 0,
        }
    }

    /// "stopped" / "paused" / "running" — /proc state starting with 'T' is paused.
    pub fn state_of(&self, name: &str) -> String {
        let pid = self.pid_of(name);
        if !pid_alive(pid) {
            return "stopped".to_string();
        }
        if proc_state(pid).starts_with('T') {
            "paused".to_string()
        } else {
            "running".to_string()
        }
    }

    /// Launch one server: idempotent when already up (warn + true), pid file + log on success.
    pub fn start_one(&self, name: &str, l: &Launch) -> bool {
        let state = self.state_of(name);
        if state != "stopped" {
            self.out.warn(&format!("{name} already {state}"), "");
            return true;
        }
        if l.argv.is_empty() {
            self.out.bad(&format!("{name} has no launch line"), "");
            return false;
        }
        let exe = which(&l.argv[0]);
        if exe.is_empty() {
            self.out.bad(
                &format!("{name} failed to launch"),
                &format!("({} not found)", l.argv[0]),
            );
            return false;
        }
        let log = self.log_file(name);
        match spawn_process(&exe, &l.argv, &l.cwd, &l.env, Some(&log)) {
            Ok(pid) => {
                write_text(&self.pid_file(name), &pid.to_string());
                self.out.dim(&format!("{name} starting…"));
                true
            }
            Err(e) => {
                self.out.bad(&format!("{name} failed to launch"), &format!("({e})"));
                false
            }
        }
    }

    /// Wait up to `seconds` for our own process to answer /health. A dead child ends the wait
    /// immediately; another server on the port does not count (C++ wait_ready).
    pub fn wait_ready(&self, name: &str, host: &str, port: i32, seconds: i64) -> bool {
        install_sigint();
        let mut waited: i64 = 0;
        while waited < seconds && !INTERRUPTED.load(Ordering::Relaxed) {
            // Our own process has to be the one alive: another server on the port answers 200 too.
            let pid = self.pid_of(name);
            if pid > 0 {
                unsafe {
                    libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
                }
                poll_exit(pid);
            }
            if pid <= 0 || !pid_alive(pid) {
                self.out.bad(
                    &format!("{name} died"),
                    &format!("— ariadne limbo logs {name}"),
                );
                return false;
            }
            if health_ok(host, port) {
                self.out.ok(&format!("{name} up on {host}:{port}"), "");
                return true;
            }
            nap(2.0);
            waited += 2;
        }
        self.out.bad(
            &format!("{name} did not answer within {seconds}s"),
            &format!("— ariadne limbo logs {name}"),
        );
        false
    }

    /// Stop one server. CONT goes FIRST (a paused server never sees the TERM that follows), then
    /// TERM with grace*2 × 500 ms steps, then KILL with 20 × 100 ms, then the pid file goes.
    /// This ladder is deliberately NOT spawn::end_process — C++ stop_one owns it (deviation).
    pub fn stop_one(&self, name: &str, grace_s: f64) {
        let pid = self.pid_of(name);
        if !pid_alive(pid) {
            let _ = std::fs::remove_file(self.pid_file(name));
            return;
        }
        unsafe {
            libc::kill(pid, libc::SIGCONT);
            libc::kill(pid, libc::SIGTERM);
        }
        let steps = (grace_s * 2.0).max(0.0) as i32;
        for _ in 0..steps {
            unsafe {
                libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
            }
            if !pid_alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if pid_alive(pid) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            for _ in 0..20 {
                unsafe {
                    libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
                }
                if !pid_alive(pid) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let _ = std::fs::remove_file(self.pid_file(name));
        self.out.ok(&format!("{name} stopped"), "");
    }

    // ───────── profiles ─────────

    /// The profile main is serving right now, "" when nothing valid is recorded.
    pub fn running_profile(&self) -> String {
        let s = read_text(&self.paths.run().join("main.profile"));
        if is_profile(&s) {
            s
        } else {
            String::new()
        }
    }

    pub fn default_profile(&self, c: &StackConf) -> String {
        let s = c.str("MAIN_PROFILE", "dense");
        if is_profile(&s) {
            s
        } else {
            "dense".to_string()
        }
    }
}

impl Stack {
    // ───────── model resolution ─────────

    /// STRATA_DIR (or $HOME/projects/strata-origin-upstream) joined with the run config name.
    pub fn strata_config(&self, c: &StackConf) -> String {
        let b = {
            let d = c.str("STRATA_DIR", "");
            if d.is_empty() {
                format!("{}/projects/strata-origin-upstream", crate::stack_conf::home_dir())
            } else {
                d
            }
        };
        let cfg = c.str("STRATA_CONFIG", "strata-coder-iq1_m.json");
        let p = PathBuf::from(&cfg);
        if p.is_absolute() {
            cfg
        } else {
            PathBuf::from(&b).join(p).to_string_lossy().into_owned()
        }
    }

    /// The a3b repo/file, falling back to whatever the AFE model resolution names. The AFE
    /// model-resolution gap belongs to another child — stay compatible and read through afe::get.
    pub fn a3b_repo_file(&self, c: &StackConf) -> (String, String) {
        (
            c.str("A3B_REPO", &crate::afe::get(c, "AFE_REPO")),
            c.str("A3B_FILE", &crate::afe::get(c, "AFE_FILE")),
        )
    }

    /// (model path or "", how-to-get-it) per profile. strata checks its run config's "exe".
    pub fn profile_model(&self, c: &StackConf, profile: &str) -> (String, String) {
        if profile == "strata" {
            // the run config names the engine and the model; both must be there
            let cfg = self.strata_config(c);
            let how = format!("check STRATA_DIR / STRATA_CONFIG in {}", self.paths.conf().display());
            let json = read_text(Path::new(&cfg));
            if json.is_empty() {
                return (String::new(), how);
            }
            let exe = match find_exe_key(&json) {
                Some(e) => e,
                None => return (String::new(), how),
            };
            if !executable(&exe) {
                return (String::new(), how);
            }
            return (cfg, how);
        }
        if profile == "a3b" {
            let (repo, file) = self.a3b_repo_file(c);
            return (
                crate::stack_conf::model_path(&repo, &file, &self.paths),
                "ariadne limbo setup".into(),
            );
        }
        if profile == "limbo" {
            // limbo-engine serves the main model unless LIMBO_REPO / LIMBO_FILE name another
            let repo = c.str("LIMBO_REPO", &c.str("MAIN_REPO", ""));
            let file = c.str("LIMBO_FILE", &c.str("MAIN_FILE", ""));
            return (
                crate::stack_conf::model_path(&repo, &file, &self.paths),
                "ariadne limbo setup".into(),
            );
        }
        (
            crate::stack_conf::model_path(
                &c.str("MAIN_REPO", ""),
                &c.str("MAIN_FILE", ""),
                &self.paths,
            ),
            "ariadne limbo setup".into(),
        )
    }

    /// The vision projector: an MMPROJ override (absolute, or a bare name retried through the HF
    /// cache), else MAIN_MMPROJ_FILE inside the main repo resolution. "" when there is none.
    pub fn mmproj(&self, c: &StackConf) -> String {
        let explicit = c.str("MMPROJ", "");
        if !explicit.is_empty() {
            if Path::new(&explicit).is_file() {
                return explicit;
            }
            // a bare file name in MMPROJ gets one retry through the HF cache
            if Path::new(&explicit).parent().map(|p| p.as_os_str().is_empty()).unwrap_or(true) {
                let r = crate::stack_conf::model_path(
                    &c.str("MAIN_REPO", ""),
                    &explicit,
                    &self.paths,
                );
                if !r.is_empty() {
                    return r;
                }
            }
            return explicit;
        }
        let named = c.str("MAIN_MMPROJ_FILE", "");
        if named.is_empty() {
            return String::new();
        }
        crate::stack_conf::model_path(&c.str("MAIN_REPO", ""), &named, &self.paths)
    }

    // ───────── fetch (setup + the download path) ─────────

    /// Get one model file: already on disk → true; the hf CLI when present; else a resumable curl
    /// into <home>/models/<org>--<name>/<file>.part, renamed once complete.
    pub fn fetch(&self, repo: &str, file: &str, label: &str) -> bool {
        if !crate::stack_conf::model_path(repo, file, &self.paths).is_empty() {
            self.out.ok(&format!("{label} present"), "");
            return true;
        }
        if repo.is_empty() || file.is_empty() {
            return false;
        }
        self.out.line(&format!("  fetching {label} ({file})…"));
        if !which("hf").is_empty() {
            let rc = run(
                &["hf".to_string(), "download".to_string(), repo.to_string(), file.to_string()],
                "",
            );
            return rc == 0 && !crate::stack_conf::model_path(repo, file, &self.paths).is_empty();
        }
        // No hf CLI: the same file over HTTPS into <home>/models, resumable.
        let Some(dst) = crate::stack_conf::local_model_file(repo, file, &self.paths) else {
            return false;
        };
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let part = format!("{}.part", dst.to_string_lossy());
        let url = format!("https://huggingface.co/{repo}/resolve/main/{file}");
        let rc = run(
            &[
                "curl".to_string(),
                "-fL".to_string(),
                "--retry".to_string(),
                "5".to_string(),
                "--retry-delay".to_string(),
                "5".to_string(),
                "-C".to_string(),
                "-".to_string(),
                "-o".to_string(),
                part.clone(),
                url,
            ],
            "",
        );
        if rc != 0 {
            return false;
        }
        std::fs::rename(&part, &dst).is_ok()
    }
}

impl Stack {
    // ───────── launch lines ─────────

    /// The dense profile: llama-server with the adaptive-KV flags, speculation and vision.
    pub fn main_argv(&self, c: &StackConf, model: &str) -> Vec<String> {
        let kv_pool = c.str("MAIN_KV_POOL", "");
        let slots = c.integer("MAIN_SLOTS", 1);
        // Block KV streaming needs one KV stream: a unified buffer collapses any slot count to one.
        let needs_unified = !kv_pool.is_empty() && slots != 1;
        let mut a: Vec<String> = vec![
            c.server().to_string_lossy().into_owned(),
            "--model".into(),
            model.into(),
            "--host".into(),
            c.str("MAIN_HOST", "127.0.0.1"),
            "--port".into(),
            c.integer("MAIN_PORT", 8080).to_string(),
            "--ctx-size".into(),
            c.integer("MAIN_CTX", 131072).to_string(),
        ];
        let slot_ctx = c.str("MAIN_SLOT_CTX", "");
        if !slot_ctx.is_empty() {
            a.extend([
                "--kv-unified-per-slot".to_string(),
                c.integer("MAIN_SLOT_CTX", 0).to_string(),
            ]);
        }
        if !kv_pool.is_empty() {
            a.extend(["--kv-stream-stage-mib".to_string(), kv_pool]);
        }
        a.extend([
            "-ctk".into(),
            c.str("MAIN_CTK", "q8_0"),
            "-ctv".into(),
            c.str("MAIN_CTV", "q4_0"),
            "-fa".into(),
            "on".into(),
            "-ngl".into(),
            c.integer("MAIN_NGL", 99).to_string(),
            "-t".into(),
            c.integer("MAIN_THREADS", 8).to_string(),
            "-np".into(),
            slots.to_string(),
            "-b".into(),
            "512".into(),
            "-ub".into(),
            "512".into(),
            "--temp".into(),
            c.str("MAIN_TEMP", "1.0"),
            "--top-k".into(),
            "20".into(),
            "--min-p".into(),
            "0.00".into(),
            "--top-p".into(),
            "0.95".into(),
        ]);
        // --reasoning on pinned enable_thinking; auto lets the template think unless told none.
        let reasoning = c.str("MAIN_REASONING", "auto");
        if reasoning != "auto" {
            a.extend(["--reasoning".to_string(), reasoning]);
        }
        let budget = c.integer("MAIN_REASONING_BUDGET", -1);
        if budget != -1 {
            a.extend(["--reasoning-budget".to_string(), budget.to_string()]);
        }
        let load_mode = c.str("MAIN_LOAD_MODE", "mlock");
        if load_mode != "auto" {
            a.extend(["--load-mode".to_string(), load_mode]);
        }
        a.extend([
            "-ctxcp".into(),
            c.integer("MAIN_CTX_CHECKPOINTS", 8).to_string(),
            "--ctx-checkpoints-total".into(),
            c.integer("MAIN_CTX_CHECKPOINTS_TOTAL", 6).to_string(),
        ]);
        if !c.str("MAIN_SEED", "").is_empty() {
            a.extend(["--seed".to_string(), c.integer("MAIN_SEED", -1).to_string()]);
        }
        // --slot-save-path: the harness's KV watermarks erase a slot's leftover KV; --metrics feeds watch.
        let slots_dir = self.paths.slots().to_string_lossy().into_owned();
        a.extend([
            "--cache-ram".into(),
            c.integer("MAIN_CACHE_RAM", 2048).to_string(),
            "--slot-save-path".into(),
            c.str("MAIN_SLOT_SAVE_PATH", &slots_dir),
            "--metrics".into(),
        ]);
        if needs_unified || c.flag("MAIN_KV_UNIFIED", false) {
            // Under -kvu --cache-idle-slots clears the idle slot's prefix on every task of the other.
            a.extend(["-kvu".to_string(), "--no-cache-idle-slots".to_string()]);
        }
        let draft_repo = c.str("MAIN_DRAFT_REPO", "");
        let draft_file = c.str("MAIN_DRAFT_FILE", "");
        let draft = if draft_file.is_empty() {
            String::new()
        } else {
            crate::stack_conf::model_path(&draft_repo, &draft_file, &self.paths)
        };
        if !draft.is_empty() {
            let spec = c.str("MAIN_SPEC_TYPE", "draft-dflash,ngram-mod");
            a.extend([
                "--model-draft".into(),
                draft.clone(),
                "-ngld".into(),
                c.integer("MAIN_NGL", 99).to_string(),
                "--spec-type".into(),
                spec.clone(),
                "--spec-draft-n-max".into(),
                c.integer("MAIN_DRAFT_N_MAX", 2).to_string(),
                "--spec-draft-n-min".into(),
                c.integer("MAIN_DRAFT_N_MIN", 0).to_string(),
            ]);
            if spec.contains("ngram-mod") {
                a.extend([
                    "--spec-ngram-mod-n-match".into(),
                    c.integer("MAIN_NGRAM_N_MATCH", 16).to_string(),
                    "--spec-ngram-mod-n-min".into(),
                    c.integer("MAIN_NGRAM_N_MIN", 16).to_string(),
                    "--spec-ngram-mod-n-max".into(),
                    c.integer("MAIN_NGRAM_N_MAX", 31).to_string(),
                ]);
            }
            a.extend([
                "-ctkd".into(),
                c.str("MAIN_DRAFT_CTK", "q8_0"),
                "-ctvd".into(),
                c.str("MAIN_DRAFT_CTV", "q8_0"),
            ]);
            self.out.dim(&format!("speculative: {spec} ({})", base(&draft)));
        } else {
            a.extend([
                "--spec-type".into(),
                "draft-mtp,ngram-mod".into(),
                "--spec-draft-n-max".into(),
                "2".into(),
                "--spec-ngram-mod-n-match".into(),
                "24".into(),
                "--spec-ngram-mod-n-min".into(),
                "24".into(),
                "--spec-ngram-mod-n-max".into(),
                "32".into(),
            ]);
            if !draft_repo.is_empty() || !draft_file.is_empty() {
                self.out.warn("DFlash2 draft model missing", "— run: ariadne limbo setup");
            }
            self.out.dim("speculative: MTP + ngram-mod (no draft model configured)");
        }
        let projector = self.mmproj(c);
        let present = !projector.is_empty() && Path::new(&projector).is_file();
        if c.flag("MAIN_VISION", false) {
            if present {
                // --no-mmproj-offload keeps the ~890 MB tower in host RAM beside a 27B at -ngl 99.
                a.extend([
                    "-mm".into(),
                    projector.clone(),
                    "--no-mmproj-offload".into(),
                    "--image-min-tokens".into(),
                    "1024".into(),
                    "--image-max-tokens".into(),
                    "2048".into(),
                ]);
                self.out.dim(&format!("vision: {}", base(&projector)));
            } else {
                self.out.warn("MAIN_VISION=1 but no projector", "— vision calls will 500");
                self.out.note("fetch it with: ariadne limbo setup");
            }
        } else if present {
            self.out.dim("vision: off (MAIN_VISION=0) — projector present, set MAIN_VISION=1 to use it");
        } else {
            self.out.note("vision: off — no projector fetched either (ariadne limbo setup to get one)");
        }
        a
    }

    /// The a3b MoE profile: CPU-offloaded experts on their own thread budget, MTP+ngram speculation.
    pub fn a3b_argv(&self, c: &StackConf, model: &str) -> Vec<String> {
        let slots = c.integer("MAIN_SLOTS", 1);
        let mut a: Vec<String> = vec![
            c.server().to_string_lossy().into_owned(),
            "--model".into(),
            model.into(),
            "-a".into(),
            c.str("A3B_ALIAS", A3B_ALIAS),
            "--host".into(),
            c.str("MAIN_HOST", "127.0.0.1"),
            "--port".into(),
            c.integer("MAIN_PORT", 8080).to_string(),
            "--ctx-size".into(),
            c.integer("A3B_CTX", c.integer("MAIN_CTX", 131072)).to_string(),
            "-ctk".into(),
            c.str("MAIN_CTK", "q8_0"),
            "-ctv".into(),
            c.str("MAIN_CTV", "q4_0"),
            "-fa".into(),
            "on".into(),
            "-ngl".into(),
            c.integer("MAIN_NGL", 99).to_string(),
            "--n-cpu-moe".into(),
            c.integer("A3B_N_CPU_MOE", 0).to_string(),
            // offloaded expert layers are CPU work on every token: they run on these threads
            "-t".into(),
            a3b_threads(c, machine_physical_cores()).to_string(),
            "-np".into(),
            slots.to_string(),
            "-b".into(),
            c.integer("A3B_BATCH", 2048).to_string(),
            "-ub".into(),
            c.integer("A3B_UBATCH", 2048).to_string(),
            "--temp".into(),
            "1.0".into(),
            "--top-k".into(),
            "20".into(),
            "--min-p".into(),
            "0.00".into(),
            "--top-p".into(),
            "0.95".into(),
            "--presence-penalty".into(),
            "0.0".into(),
            "--repeat-penalty".into(),
            "1.0".into(),
            "--reasoning".into(),
            "on".into(),
            "--reasoning-preserve".into(),
            "--reasoning-format".into(),
            "deepseek".into(),
            // a3b's budget differs from dense's -1: the 35B spends its thinking on real work
            "--reasoning-budget".into(),
            c.integer("MAIN_REASONING_BUDGET", 12000).to_string(),
            "--jinja".into(),
            "--cont-batching".into(),
            "--cache-ram".into(),
            c.integer("MAIN_CACHE_RAM", 2048).to_string(),
            "--metrics".into(),
            // the DFlash2 drafter is trained against the 27B; the MTP GGUF carries its own head
            "--spec-type".into(),
            "draft-mtp,ngram-mod".into(),
            "--spec-draft-n-max".into(),
            "2".into(),
            "--spec-ngram-mod-n-match".into(),
            "24".into(),
            "--spec-ngram-mod-n-min".into(),
            "24".into(),
            "--spec-ngram-mod-n-max".into(),
            "32".into(),
        ];
        if slots != 1 || c.flag("MAIN_KV_UNIFIED", false) {
            a.extend(["-kvu".to_string(), "--no-cache-idle-slots".to_string()]);
        }
        self.out.dim("speculative: MTP + ngram-mod (a3b)");
        // A3B_VISION, not MAIN_VISION: a projector belongs to its model.
        if c.flag("A3B_VISION", false) {
            let (repo, file) = self.a3b_repo_file(c);
            let _ = file;
            let projector = crate::stack_conf::model_path(
                &repo,
                &c.str("A3B_MMPROJ_FILE", "mmproj-BF16.gguf"),
                &self.paths,
            );
            if !projector.is_empty() {
                a.extend([
                    "-mm".into(),
                    projector.clone(),
                    "--no-mmproj-offload".into(),
                    "--image-min-tokens".into(),
                    "1024".into(),
                    "--image-max-tokens".into(),
                    "2048".into(),
                ]);
                self.out.dim(&format!("vision: {}", base(&projector)));
            } else {
                self.out.warn("A3B_VISION=1 but the a3b projector is missing", "— run: ariadne limbo setup");
            }
        }
        a
    }
}

impl Stack {
    /// Strata's python server: its own venv when there is one, else the system python3.
    pub fn strata_argv(&self, c: &StackConf, cfg: &str) -> Vec<String> {
        let b = {
            let d = c.str("STRATA_DIR", "");
            if d.is_empty() {
                Path::new(cfg).parent().unwrap_or(Path::new(".")).to_path_buf()
            } else {
                PathBuf::from(d)
            }
        };
        let py = b.join(".venv/bin/python");
        vec![
            if py.is_file() {
                py.to_string_lossy().into_owned()
            } else {
                "python3".into()
            },
            b.join("serve/server.py").to_string_lossy().into_owned(),
            "--engine".into(),
            "strata".into(),
            "--config".into(),
            cfg.into(),
            "--port".into(),
            c.integer("MAIN_PORT", 8080).to_string(),
        ]
    }

    /// limbo-engine's server: one shared K/V pool for every slot; LIMBO_ARGS rides on the end.
    /// Pure C++ line — the router-mode merge happens at the launch boundary (main_launch_for).
    pub fn limbo_argv(&self, c: &StackConf, model: &str) -> Vec<String> {
        let mut a: Vec<String> = vec![
            c.limbo_server().to_string_lossy().into_owned(),
            "-m".into(),
            model.into(),
            "--host".into(),
            c.str("MAIN_HOST", "127.0.0.1"),
            "--port".into(),
            c.integer("MAIN_PORT", 8080).to_string(),
            "--ctx".into(),
            c.integer("LIMBO_CTX", c.integer("MAIN_CTX", 65536)).to_string(),
            "--slots".into(),
            c.integer("LIMBO_SLOTS", 2).to_string(),
            "--kv".into(),
            c.str("LIMBO_KV", "auto"),
            "--spec".into(),
            c.str("LIMBO_SPEC", "auto"),
            "--temperature".into(),
            c.str("MAIN_TEMP", "1.0"),
            "--top-k".into(),
            "20".into(),
            "--top-p".into(),
            "0.95".into(),
            "--min-p".into(),
            "0".into(),
        ];
        // LIMBO_ARGS: whitespace-split extra server flags (C++ istringstream >> word).
        for w in c.str("LIMBO_ARGS", "").split_whitespace() {
            a.push(w.to_string());
        }
        a
    }

    /// The launch line for a profile: resolved model, argv builder, env and cwd. Model "" when
    /// nothing is on disk (the caller then reports how to get it). Pure C++ main_launch.
    pub fn main_launch(&self, c: &StackConf, profile: &str) -> Launch {
        let mut l = Launch {
            model: self.profile_model(c, profile).0,
            argv: Vec::new(),
            env: Vec::new(),
            cwd: String::new(),
        };
        if l.model.is_empty() {
            return l;
        }
        if profile == "strata" {
            l.argv = self.strata_argv(c, &l.model);
            // cwd is the strata base: serve/server.py's grandparent.
            l.cwd = Path::new(&l.argv[1])
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            return l;
        }
        if profile == "limbo" {
            l.argv = self.limbo_argv(c, &l.model);
            return l;
        }
        if profile == "a3b" {
            l.argv = self.a3b_argv(c, &l.model);
            if c.flag("A3B_CUDA_UNIFIED_MEMORY", false) {
                l.env.push(("GGML_CUDA_ENABLE_UNIFIED_MEMORY".into(), "1".into()));
            }
            return l;
        }
        l.argv = self.main_argv(c, &l.model);
        if c.flag("MAIN_CUDA_UNIFIED_MEMORY", false) {
            l.env.push(("GGML_CUDA_ENABLE_UNIFIED_MEMORY".into(), "1".into()));
        }
        l
    }

    /// main_launch with the router-mode flags merged at the launch boundary (issue #32 — beyond
    /// the C++): CLI wins over the optional LIMBO_MODELS_* conf keys via lib.rs router_argv.
    fn main_launch_for(&self, c: &StackConf, profile: &str, a: &crate::Args) -> Launch {
        let mut l = self.main_launch(c, profile);
        if profile == "limbo" && !l.argv.is_empty() {
            for f in crate::router_argv(a, c) {
                if !l.argv.contains(&f) {
                    l.argv.push(f);
                }
            }
        }
        l
    }
}

fn capitalize(s: &str) -> String {
    let mut chs = s.chars();
    match chs.next() {
        Some(c) => c.to_ascii_uppercase().to_string() + chs.as_str(),
        None => String::new(),
    }
}

/// SIGSTOP/SIGCONT every live server pid (no pid file → nothing to signal). The section header is
/// the verb capitalised, exactly like C++; each server says what happened to it.
fn signal_all(s: &Stack, sig: libc::c_int, verb: &str) -> i32 {
    s.out.section(&capitalize(verb));
    let mut touched = false;
    for name in SERVERS {
        let pid = s.pid_of(name);
        if !pid_alive(pid) {
            continue;
        }
        unsafe {
            if libc::kill(pid, sig) == 0 {
                s.out.ok(&format!("{name} {verb}"), "");
                touched = true;
            } else {
                let e = std::io::Error::last_os_error();
                s.out.bad(&format!("{name} could not be {verb}"), &format!("({e})"));
            }
        }
    }
    if !touched {
        s.out.warn("nothing running", "");
    }
    0
}

pub fn cmd_pause(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    install_sigint();
    let r = signal_all(&s, libc::SIGSTOP, "paused");
    s.out.note("weights stay loaded; resume with: ariadne limbo resume");
    r
}

pub fn cmd_resume(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    install_sigint();
    signal_all(&s, libc::SIGCONT, "resumed")
}

fn do_stop(s: &Stack) -> i32 {
    s.out.section("Stopping");
    for n in ["vis", "aux", "main"] {
        // Strata frees its expert arena on TERM, which takes longer than 10 s.
        let grace = if n == "main" && s.running_profile() == "strata" { 120.0 } else { 10.0 };
        s.stop_one(n, grace);
    }
    let _ = std::fs::remove_file(s.paths.run().join("main.profile"));
    0
}

pub fn cmd_stop(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    install_sigint();
    do_stop(&s)
}

pub fn cmd_restart(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    install_sigint();
    // no model named: restart what is running, never quietly a different profile
    let prof = a.launch_profile();
    let prof = if !prof.is_empty() { prof } else { s.running_profile() };
    let c0 = s.conf(false, false);
    let prof = if !prof.is_empty() { prof } else { s.default_profile(&c0) };
    do_stop(&s);
    do_start(&s, &c0, &prof, a)
}

fn do_start(s: &Stack, c: &StackConf, profile: &str, a: &crate::Args) -> i32 {
    if !is_profile(profile) {
        s.out.bad(
            &format!("unknown profile '{profile}'"),
            &format!("— pick one of {}", PROFILES.join(", ")),
        );
        return 1;
    }
    if profile == "limbo" && !executable(&c.limbo_server().to_string_lossy()) {
        s.out.bad(
            &format!("limbo_serve_gpu not built at {}", c.limbo_server().display()),
            "— run: ariadne limbo setup",
        );
        return 1;
    }
    if profile != "strata" && profile != "limbo" && !executable(&c.server().to_string_lossy()) {
        s.out.bad("llama-server not built", "— run: ariadne limbo setup");
        return 1;
    }
    let (model, how) = s.profile_model(c, profile);
    if model.is_empty() {
        s.out.bad(&format!("{profile} model missing"), &format!("— run: {how}"));
        return 1;
    }
    // never two models on one machine: whatever is serving now keeps the GPU
    let current = s.running_profile();
    if s.state_of("main") != "stopped" && !current.is_empty() && current != profile {
        s.out.bad(
            &format!("main is already serving {current} — never two models"),
            &format!("— switch with: ariadne limbo restart {profile}"),
        );
        return 1;
    }
    if crate::afe_unix::serving(s, c) {
        let (h, p) = crate::afe_unix::host_port(c);
        s.out.bad(
            &format!("AFE model is serving on {h}:{p} — never two models"),
            "— stop it first: ariadne limbo afe stop",
        );
        return 1;
    }
    s.out.section(&format!("Starting ({profile})"));
    let (mh, mp) = c.host_port("main");
    if s.state_of("main") == "stopped" && port_up(&mh, mp) {
        s.out.bad(
            &format!("{mh}:{mp} is already served by a process ariadne did not start"),
            "— never two models: stop that server, or keep using it as it is",
        );
        return 1;
    }
    let l = s.main_launch_for(c, profile, a);
    if !s.start_one("main", &l) {
        return 1;
    }
    // main READY before the helper: two loads at once swap the machine.
    if !s.wait_ready("main", &mh, mp, if profile == "strata" { 900 } else { 300 }) {
        let _ = std::fs::remove_file(s.paths.run().join("main.profile"));
        return 1;
    }
    let _ = write_text(&s.paths.run().join("main.profile"), profile);

    if c.enabled("aux") {
        let aux =
            crate::stack_conf::model_path(&c.str("AUX_REPO", ""), &c.str("AUX_FILE", ""), &s.paths);
        let (ah, ap) = c.host_port("aux");
        if ap == mp {
            s.out.note(&format!(
                "aux shares main's port ({mp}) — served by slot 0 of the main process"
            ));
        } else if !aux.is_empty() {
            // --reasoning off: with thinking on, a small helper spends its budget thinking
            let al = Launch {
                model: aux.clone(),
                argv: vec![
                    c.server().to_string_lossy().into_owned(),
                    "--model".into(), aux,
                    "--host".into(), ah.clone(),
                    "--port".into(), ap.to_string(),
                    "--ctx-size".into(), c.integer("AUX_CTX", 12096).to_string(),
                    "-ngl".into(), "0".into(),
                    "-t".into(), c.integer("AUX_THREADS", 6).to_string(),
                    "-np".into(), "2".into(),
                    "-b".into(), "512".into(),
                    "-ub".into(), "512".into(),
                    "--cont-batching".into(),
                    "--jinja".into(),
                    "--temp".into(), "0.3".into(),
                    "--top-p".into(), "0.9".into(),
                    "--reasoning".into(), "off".into(),
                ],
                env: Vec::new(),
                cwd: String::new(),
            };
            if s.start_one("aux", &al) {
                s.wait_ready("aux", &ah, ap, 180);
            }
        } else {
            s.out.warn("aux model missing", "— skipping");
        }
    }
    if c.enabled("vis") {
        let vis = crate::stack_conf::model_path(
            &c.str("VIS_REPO", ""),
            &c.str("VIS_FILE", ""),
            &s.paths,
        );
        let vmm = crate::stack_conf::model_path(
            &c.str("VIS_REPO", ""),
            &c.str("VIS_MMPROJ_FILE", ""),
            &s.paths,
        );
        if vis.is_empty() || vmm.is_empty() {
            s.out.warn(
                "VIS_ENABLED=1 but model/projector missing",
                "— run: ariadne limbo setup",
            );
        } else {
            let (vh, vp) = c.host_port("vis");
            let vl = Launch {
                model: vis.clone(),
                argv: vec![
                    c.server().to_string_lossy().into_owned(),
                    "--model".into(), vis,
                    "-mm".into(), vmm,
                    "--host".into(), vh.clone(),
                    "--port".into(), vp.to_string(),
                    "--ctx-size".into(), c.integer("VIS_CTX", 16384).to_string(),
                    "-ngl".into(), "0".into(),
                    "-t".into(), c.integer("VIS_THREADS", 4).to_string(),
                    "-np".into(), "2".into(),
                    "-b".into(), "512".into(),
                    "-ub".into(), "512".into(),
                    "--cont-batching".into(),
                    "--jinja".into(),
                    "--reasoning".into(), "off".into(),
                ],
                env: Vec::new(),
                cwd: String::new(),
            };
            if s.start_one("vis", &vl) {
                s.wait_ready("vis", &vh, vp, 300);
            }
            s.out.note(&format!(
                "point auxiliary.vision.base_url at http://{vh}:{vp}/v1"
            ));
        }
    }
    0
}

pub fn cmd_start(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    install_sigint();
    let c = s.conf(true, true);
    let prof = a.launch_profile();
    let prof = if !prof.is_empty() { prof } else { s.default_profile(&c) };
    do_start(&s, &c, &prof, a)
}

// ─────────────────────────── status / report ───────────────────────────

/// The status table (C++ cmd_status body): one line per enabled server in SERVERS order. aux on
/// main's port is slot 0 of the main process and has no pid of its own; a live port with no pid
/// file means something else answered there. Shared with cmd_report's servers section.
fn do_status(s: &Stack, c: &StackConf) {
    let main_port = c.host_port("main").1;
    for name in SERVERS {
        if !c.enabled(name) {
            continue;
        }
        let (host, port) = c.host_port(name);
        let at = format!("{host}:{port}");
        if name == "aux" && port == main_port {
            // aux sharing main's port is slot 0 of the main process, with no pid of its own
            if s.state_of("main") == "running" {
                s.out.ok(&format!("aux  slot 0 of main on {at}"), "");
            } else {
                s.out.dim("aux  stopped (slot 0 of main)");
            }
            continue;
        }
        let state = s.state_of(name);
        let pid = s.pid_of(name).to_string();
        let mut label = name.to_string();
        if name == "main" && !s.running_profile().is_empty() {
            label = format!("main ({})", s.running_profile());
        }
        if state == "running" {
            if port_up(&host, port) {
                s.out.ok(&format!("{label}  {at}  pid {pid}"), "");
            } else {
                s.out.warn(&format!("{label}  pid {pid}"), "— process up, port not answering yet");
            }
        } else if state == "paused" {
            s.out.warn(&format!("{label}  pid {pid}"), "— paused");
        } else if port_up(&host, port) {
            s.out.warn(&format!("{label}  {at} answering"), "— not started by ariadne (no pid file)");
        } else {
            s.out.dim(&format!("{label}  stopped"));
        }
    }
    if !which("nvidia-smi").is_empty() {
        let (rc, mut vram) = run_capture(
            &[
                "nvidia-smi".to_string(),
                "--query-gpu=memory.used,memory.total".to_string(),
                "--format=csv,noheader".to_string(),
            ],
            10,
        );
        while vram.ends_with('\n') {
            vram.pop();
        }
        if rc == 0 && !vram.is_empty() {
            s.out.note(&format!("VRAM: {vram}"));
        }
    }
}

pub fn cmd_status(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    // C++ cmd_status(nullptr) → conf() with its defaults: create and announce.
    let c = s.conf(true, true);
    do_status(&s, &c);
    0
}

/// Read-only report (C++ cmd_report): toolchain, sources, on-disk models, memory backend, the
/// status table and the AFE line. conf(false, false) — a report never writes stack.conf.
pub fn cmd_report(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    let c = s.conf(false, false);
    report_toolchain(&s);
    report_sources(&s, &c);
    report_models(&s, &c);
    report_memory(&s);
    s.out.section("Inference servers");
    do_status(&s, &c);
    s.out.section("mazemaker AFE model");
    let _ = crate::afe::cmd_status(&s, &c);
    s.out.line("");
    0
}

fn report_toolchain(s: &Stack) {
    s.out.section("Inference toolchain");
    for tool in ["git", "cmake", "curl"] {
        if !which(tool).is_empty() {
            s.out.ok(tool, "");
        } else {
            s.out.bad(tool, "— required");
        }
    }
    if !which("hf").is_empty() {
        s.out.ok("hf (huggingface CLI)", "");
    } else {
        s.out.dim(&format!(
            "hf missing — downloads go through curl into {}",
            s.paths.models().display()
        ));
    }
    let nvcc = probe_nvcc();
    if nvcc.path.is_empty() {
        s.out.warn(
            "nvcc missing",
            "— not on PATH, $CUDA_HOME or in /usr/local/cuda*, /opt/cuda; the CUDA build needs the toolkit, setup builds for the CPU without it",
        );
    } else if nvcc.major != 0 && nvcc.major < 12 {
        s.out.warn(
            &format!("nvcc {}", nvcc.version()),
            &format!(
                "— limbo-engine is C++20 and needs CUDA 12 or newer: {}",
                nvcc.path
            ),
        );
    } else {
        s.out.ok(&format!("nvcc {}", nvcc.version()), &format!("at {}", nvcc.path));
    }
    if !which("nvidia-smi").is_empty() {
        s.out.ok("nvidia-smi", "");
    } else {
        s.out.warn("no nvidia-smi", "— CPU only");
    }
}

fn report_sources(s: &Stack, c: &StackConf) {
    s.out.section("Inference sources");
    if c.llama_dir().join(".git").is_dir() {
        s.out.ok(&format!("llama.cpp at {}", c.llama_dir().display()), "");
    } else {
        s.out.bad("llama.cpp missing", "— run: ariadne limbo setup");
    }
    if executable(&c.server().to_string_lossy()) {
        s.out.ok("llama-server built", "");
    } else {
        s.out.bad("llama-server not built", "— run: ariadne limbo setup");
    }
    if executable(&c.limbo_server().to_string_lossy()) {
        s.out.ok(
            "limbo_serve_gpu built",
            &format!("({})", c.limbo_server().display()),
        );
    } else if s.default_profile(c) == "limbo" {
        s.out.bad("limbo_serve_gpu not built", "— run: ariadne limbo setup");
    } else {
        s.out.dim("limbo_serve_gpu not built — the limbo profile needs it (ariadne limbo setup)");
    }
}

fn report_models(s: &Stack, c: &StackConf) {
    s.out.section("Local models");
    let main_model = crate::stack_conf::model_path(
        &c.str("MAIN_REPO", ""),
        &c.str("MAIN_FILE", ""),
        &s.paths,
    );
    if !main_model.is_empty() {
        s.out.ok(
            &format!("main (dense): {}", base(&main_model)),
            &format!("({})", human_size(Path::new(&main_model))),
        );
    } else {
        s.out.bad("main model missing", "— run: ariadne limbo setup");
    }
    let a3b = s.profile_model(c, "a3b").0;
    if !a3b.is_empty() {
        s.out.ok(
            &format!("main (a3b):   {}", base(&a3b)),
            &format!(
                "({}) — ariadne limbo start a3b",
                human_size(Path::new(&a3b))
            ),
        );
    } else {
        s.out.dim("main (a3b): not downloaded — ariadne limbo setup");
    }
    if c.enabled("aux") {
        let aux = crate::stack_conf::model_path(
            &c.str("AUX_REPO", ""),
            &c.str("AUX_FILE", ""),
            &s.paths,
        );
        if !aux.is_empty() {
            s.out.ok(
                &format!("aux:  {}", base(&aux)),
                &format!("({})", human_size(Path::new(&aux))),
            );
        } else {
            s.out.bad("aux model missing", "— run: ariadne limbo setup");
        }
    }
    let draft_repo = c.str("MAIN_DRAFT_REPO", "");
    let draft_file = c.str("MAIN_DRAFT_FILE", "");
    if !draft_repo.is_empty() || !draft_file.is_empty() {
        let d = if draft_file.is_empty() {
            String::new()
        } else {
            crate::stack_conf::model_path(&draft_repo, &draft_file, &s.paths)
        };
        if !d.is_empty() {
            s.out.ok(
                &format!("draft (DFlash2): {}", base(&d)),
                &format!("({})", human_size(Path::new(&d))),
            );
        } else {
            s.out.bad("DFlash2 draft model configured but missing", "— run: ariadne limbo setup");
        }
    } else {
        s.out.warn(
            "no DFlash2 draft model configured",
            "— running MTP + ngram-mod instead",
        );
    }
    let projector = s.mmproj(c);
    if projector.is_empty() {
        s.out.warn("no vision projector", "— image input will 500 ('provide the mmproj')");
    } else if !std::fs::metadata(&projector).map(|m| m.is_file()).unwrap_or(false) {
        s.out.warn("MMPROJ set but not found", &format!("({projector})"));
    } else if !c.flag("MAIN_VISION", false) {
        s.out.dim(&format!(
            "vision: off (MAIN_VISION=0) — {} present, not loaded",
            base(&projector)
        ));
    } else {
        // a projector from another model loads, then fails at the first image
        let pdim = crate::stack_conf::gguf_value(Path::new(&projector), "clip.vision.projection_dim");
        let pname = crate::stack_conf::gguf_value(Path::new(&projector), "general.name");
        let detail = if pdim.is_empty() {
            String::new()
        } else {
            format!(
                "— {}, projection_dim={}",
                if pname.is_empty() { "?" } else { pname.as_str() },
                pdim
            )
        };
        s.out.ok(&format!("mmproj: {}", base(&projector)), &detail);
    }
}

fn report_memory(s: &Stack) {
    s.out.section("Memory backend");
    let url = std::env::var("MM_WONDERLAND_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8765".to_string());
    // strip the scheme, then everything from the first '/' (C++ regex + substr)
    let stripped = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url.as_str());
    let hp = stripped.split('/').next().unwrap_or("").to_string();
    let (mm_host, mm_port) = match hp.find(':') {
        // atoi on the port tail: garbage parses as 0, exactly like C++
        Some(i) => (hp[..i].to_string(), hp[i + 1..].parse::<i32>().unwrap_or(0)),
        None => (hp, 8765),
    };
    let host = if mm_host.is_empty() { "127.0.0.1" } else { mm_host.as_str() };
    if socket_up(host, mm_port, 3000) {
        s.out.ok(&format!("mazemaker listening on {host}:{mm_port}"), "");
    } else {
        s.out.bad(&format!("mazemaker NOT reachable at {url}"), "");
    }
}

// ─────────── setup: every heavy external step lives in a private fn (CI never runs cmd_setup) ──

/// MemAvailable from /proc/meminfo in GiB; None when unreadable (C++ parses the same line).
fn mem_available_gib() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            return rest.trim().parse::<f64>().ok().map(|kb| kb / (1024.0 * 1024.0));
        }
    }
    None
}

/// git clone --branch <LLAMA_BRANCH> <LLAMA_REPO> into llama_dir. Heavy and networked: private,
/// so no test ever reaches it; cmd_setup itself is never run in CI (issue #32).
fn heavy_clone_llama(c: &StackConf) -> bool {
    let dir = c.llama_dir();
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    run(
        &[
            "git".to_string(),
            "clone".to_string(),
            "--branch".to_string(),
            c.str("LLAMA_BRANCH", "feature/adaptive-kv-stream"),
            c.str("LLAMA_REPO", ""),
            dir.to_string_lossy().into_owned(),
        ],
        "",
    ) == 0
}

/// cmake configure + llama-server build. Heavy: private, CI never runs it. The job cap is cores
/// or what free RAM holds at ~1.5 GiB per compiler, whichever is smaller (the OOM lesson from
/// the C++ comment stays verbatim).
fn heavy_build_llama(s: &Stack, c: &StackConf, nvcc: &crate::proc::Nvcc) -> bool {
    let dir = c.llama_dir();
    let build = dir.join("build");
    let mut cfg = vec![
        "cmake".to_string(),
        "-S".to_string(),
        dir.to_string_lossy().into_owned(),
        "-B".to_string(),
        build.to_string_lossy().into_owned(),
        "-DCMAKE_BUILD_TYPE=Release".to_string(),
    ];
    // cmake looks for nvcc on PATH, which is where a /usr/local/cuda-X.Y install is not: name
    // the one found.
    if !nvcc.path.is_empty() {
        cfg.push("-DGGML_CUDA=ON".to_string());
        cfg.push("-DGGML_CUDA_FA_ALL_QUANTS=ON".to_string());
        cfg.push(format!("-DCMAKE_CUDA_COMPILER={}", nvcc.path));
    }
    let logical = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1);
    let mut jobs = logical.max(1);
    if let Some(gib) = mem_available_gib() {
        jobs = jobs.min((gib / 1.5) as i64).max(1);
    }
    s.out.dim(&format!("compiling with {jobs} job(s) (cores and free RAM)"));
    run(&cfg, "") == 0
        && run(
            &[
                "cmake".to_string(),
                "--build".to_string(),
                build.to_string_lossy().into_owned(),
                "--config".to_string(),
                "Release".to_string(),
                "--target".to_string(),
                "llama-server".to_string(),
                "-j".to_string(),
                jobs.to_string(),
            ],
            "",
        )
        == 0
}

/// The limbo-engine section of setup: `make cuda-info` survey, then the build with nvcc's
/// temporaries inside the tree (never the shared /tmp). Err(()) only when the `limbo` profile is
/// the default and cannot be served — the sole hard stop; every other failure prints and lets
/// the rest of setup continue (C++ semantics, line for line).
fn setup_limbo(s: &Stack, c: &StackConf, nvcc: &crate::proc::Nvcc) -> Result<(), ()> {
    let dir = c.limbo_dir();
    if !dir.join(".git").is_dir() {
        if s.default_profile(c) == "limbo" {
            s.out.bad(
                &format!("limbo-engine not found at {}", dir.display()),
                &format!(
                    "— git clone https://github.com/ITERFORM/Limbo.git {} (or set LIMBO_DIR / LIMBO_BIN)",
                    dir.display()
                ),
            );
            return Err(());
        }
        return Ok(());
    }
    if nvcc.path.is_empty() {
        // The tree is there and the compiler is not. Only the `limbo` profile needs the engine,
        // so only it stops here.
        if s.default_profile(c) == "limbo" {
            s.out.bad(
                "limbo-engine needs the CUDA toolkit",
                "— nvcc is not on PATH, $CUDA_HOME, /usr/local/cuda* or /opt/cuda: install CUDA 12 or newer, or set NVCC",
            );
            return Err(());
        }
        return Ok(());
    }
    let tmp = dir.join("build/tmp/ariadne-setup");
    let _ = std::fs::create_dir_all(&tmp);
    s.out.section("limbo-engine");
    s.out.dim(&format!("nvcc {} at {}", nvcc.version(), nvcc.path));
    let dir_s = dir.to_string_lossy().into_owned();
    let nvcc_arg = format!("NVCC={}", nvcc.path);
    // The tree knows which GPU architectures it can build for, and which GPUs this machine has:
    // `make cuda-info` reports both, as "limbo cuda: ..." lines, and "off" when it will not build
    // here. A tree from before that target has none to report, and the build below says what it
    // says.
    let mut off = false;
    let mut off_why = String::new();
    let (rc, info) = run_capture(
        &[
            "make".to_string(),
            "-s".to_string(),
            "--no-print-directory".to_string(),
            "-C".to_string(),
            dir_s.clone(),
            "cuda-info".to_string(),
            nvcc_arg.clone(),
        ],
        30,
    );
    if rc == 0 {
        for line in info.lines() {
            let Some(what) = line.strip_prefix("limbo cuda: ") else {
                continue;
            };
            if what.starts_with("off") {
                off = true;
                off_why = what.to_string();
            } else if !what.starts_with("nvcc ") {
                // the nvcc line was already said above, from the compiler setup found
                s.out.dim(what);
            }
        }
    }
    if off {
        s.out.bad("limbo-engine will not build on this machine", &off_why);
        if s.default_profile(c) == "limbo" {
            return Err(());
        }
    } else {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get() as i64)
            .unwrap_or(1);
        let rc = run(
            &[
                "env".to_string(),
                format!("TMPDIR={}", tmp.display()),
                "nice".to_string(),
                "-n".to_string(),
                "10".to_string(),
                "make".to_string(),
                "-C".to_string(),
                dir_s,
                "-j".to_string(),
                (cores / 2).max(1).to_string(),
                "lib".to_string(),
                "cuda".to_string(),
                "serve-gpu".to_string(),
                nvcc_arg,
            ],
            "",
        );
        if rc != 0 {
            s.out.bad("limbo-engine build failed", "");
            if s.default_profile(c) == "limbo" {
                return Err(());
            }
        } else {
            s.out.ok("limbo_serve_gpu ready", "");
        }
    }
    Ok(())
}

/// The thread-budget section: physical cores, the proposal, and the write-back into stack.conf
/// when the configured counts differ. Returns the conf for the rest of setup (reloaded after a
/// successful patch, exactly like C++ `c = conf(false, false)`).
fn setup_threads(s: &Stack, c: &StackConf) -> StackConf {
    let physical = machine_physical_cores();
    let (pm, pa, pv) = crate::stack_conf::propose_threads(physical);
    let cm = c.integer("MAIN_THREADS", 0);
    let ca = c.integer("AUX_THREADS", 0);
    let cv = c.integer("VIS_THREADS", 0);
    s.out.section("thread budget (pure physical cores)");
    let logical = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1);
    s.out.line(&format!(
        "  hardware       : {physical} physical core(s), {logical} logical CPU(s)"
    ));
    s.out.line(&format!("  current conf   : MAIN={cm} AUX={ca} VIS={cv}"));
    s.out.line(&format!(
        "  proposed       : MAIN={pm} AUX={pa} VIS={pv} (sum <= {physical})"
    ));
    if cm != pm || ca != pa || cv != pv {
        let mut text = std::fs::read_to_string(s.paths.conf()).unwrap_or_default();
        if !text.is_empty() && crate::stack_conf::patch_threads(&mut text, pm, pa, pv)
            && std::fs::write(s.paths.conf(), text).is_ok() {
                s.out.ok("stack.conf updated to match physical cores", "");
                return s.conf(false, false);
            }
        s.out.warn("could not rewrite stack.conf — edit it by hand", "");
        return c.clone();
    }
    s.out.ok("stack.conf already on physical-core budget", "");
    c.clone()
}

pub fn cmd_setup(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    // C++ cmd_setup → conf() with its defaults: create and announce.
    let c = setup_threads(&s, &s.conf(true, true));

    s.out.section("llama.cpp (adaptive KV streaming)");
    // llama.cpp and limbo-engine both build for the GPU with it.
    let nvcc = probe_nvcc();
    // A missing tool is named before anything runs, never discovered as a bare "build failed".
    let built = executable(&c.server().to_string_lossy());
    let mut missing: Vec<&str> = Vec::new();
    if !c.llama_dir().join(".git").is_dir() && which("git").is_empty() {
        missing.push("git");
    }
    if !built && which("cmake").is_empty() {
        missing.push("cmake");
    }
    if !built && which("c++").is_empty() && which("g++").is_empty() && which("clang++").is_empty() {
        missing.push("a C++ compiler (g++)");
    }
    if !missing.is_empty() {
        s.out.bad(
            "cannot build llama.cpp",
            &format!(
                "— missing: {}; install it and rerun: ariadne limbo setup",
                missing.join(", ")
            ),
        );
        return 1;
    }
    if !c.llama_dir().join(".git").is_dir() {
        if !heavy_clone_llama(&c) {
            s.out.bad("clone failed", "");
            return 1;
        }
    } else {
        s.out.ok("already cloned", "");
    }
    // Re-checked after the clone: a tree can arrive with its build already in place.
    if !executable(&c.server().to_string_lossy()) {
        if nvcc.path.is_empty() {
            s.out.warn(
                "no nvcc",
                "— building for the CPU; install the CUDA toolkit and rerun setup for the GPU",
            );
        } else {
            s.out.dim(&format!("CUDA {} at {}", nvcc.version(), nvcc.path));
        }
        s.out.line("  building (this takes a while)…");
        if !heavy_build_llama(&s, &c, &nvcc) {
            s.out.bad("build failed", "");
            return 1;
        }
    }
    s.out.ok("llama-server ready", "");

    // limbo-engine: built where its tree is, with nvcc's temporaries inside it (never /tmp).
    // --afe skips it: the AFE model runs on llama-server, whatever MAIN_PROFILE says.
    if !a.afe_only && setup_limbo(&s, &c, &nvcc).is_err() {
        return 1;
    }

    s.out.section("Models");
    if which("hf").is_empty() && which("curl").is_empty() {
        s.out.bad("neither hf nor curl", "— cannot download models");
        return 1;
    }
    if a.afe_only {
        // mazemaker's AFE model and nothing else: the stack's own models are tens of GB a pod
        // upgraded for AFE never runs.
        if !s.fetch(
            &crate::afe::get(&c, "AFE_REPO"),
            &crate::afe::get(&c, "AFE_FILE"),
            "AFE (mazemaker)",
        ) {
            s.out.bad("AFE model download failed", "— retry: ariadne limbo setup --afe");
            return 1;
        }
        s.out.line("");
        s.out.ok(
            "setup complete (AFE only)",
            "— ariadne limbo afe start; size it for this card: ariadne limbo tune afe",
        );
        return 0;
    }
    if !s.fetch(&c.str("MAIN_REPO", ""), &c.str("MAIN_FILE", ""), "main") {
        return 1;
    }
    // the projector is a separate download; without it the first image 500s
    let mmproj_file = c.str("MAIN_MMPROJ_FILE", "");
    if !mmproj_file.is_empty() && !s.fetch(&c.str("MAIN_REPO", ""), &mmproj_file, "mmproj") {
        s.out.warn("mmproj download failed", "— vision stays off");
    }
    let draft_repo = c.str("MAIN_DRAFT_REPO", "");
    let draft_file = c.str("MAIN_DRAFT_FILE", "");
    if !draft_repo.is_empty()
        && !draft_file.is_empty()
        && !draft_file.starts_with('/')
        && !draft_file.starts_with('~')
        && !draft_file.starts_with("./")
        && !s.fetch(&draft_repo, &draft_file, "DFlash2 draft")
    {
        s.out.warn("DFlash2 draft download failed", "— falls back to MTP + ngram-mod");
    }
    if c.enabled("aux") && !s.fetch(&c.str("AUX_REPO", ""), &c.str("AUX_FILE", ""), "aux") {
        return 1;
    }
    if c.enabled("vis") {
        let vis_repo = c.str("VIS_REPO", "");
        if !vis_repo.is_empty() {
            s.fetch(&vis_repo, &c.str("VIS_FILE", ""), "vision model");
            s.fetch(&vis_repo, &c.str("VIS_MMPROJ_FILE", ""), "vision mmproj");
        } else {
            s.out.warn(
                "VIS_ENABLED=1 but VIS_REPO is empty",
                &format!("— set it in {}", s.paths.conf().display()),
            );
        }
    }
    // fetched beforehand, so a nightly pass never finds it missing
    if crate::afe::enabled(&c)
        && !s.fetch(
            &crate::afe::get(&c, "AFE_REPO"),
            &crate::afe::get(&c, "AFE_FILE"),
            "AFE (mazemaker)",
        )
    {
        s.out.bad("AFE model download failed", "— retry: ariadne limbo afe fetch");
        return 1;
    }
    let (ar, af) = s.a3b_repo_file(&c);
    if !s.fetch(&ar, &af, "a3b (limbo start a3b)") {
        s.out.warn(
            "a3b model download failed",
            "— `ariadne limbo start a3b` stays unavailable",
        );
    }
    s.out.line("");
    s.out.ok("setup complete", "— ariadne limbo start");
    0
}

// ─────────────────────────── logs ───────────────────────────

/// `ariadne limbo logs [name] [-n N] [--no-follow]` — the C++ shells out to tail(1); here the
/// file is read in Rust (no tail dependency) and follow mode polls appended bytes until Ctrl-C
/// or the log goes missing. Output bypasses Out like `run(tail …)` did: never quiet-suppressed.
pub fn cmd_logs(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    install_sigint();
    // C++ name.empty() ? "main" : name — an absent or empty positional still means main.
    let name = a.pos.first().filter(|n| !n.is_empty()).map(String::as_str).unwrap_or("main");
    let target = s.log_file(name);
    if !target.exists() {
        s.out.bad(&format!("no log for {name}"), &format!("({})", target.display()));
        return 1;
    }
    let n = a.lines.max(0) as usize;
    let text = std::fs::read_to_string(&target).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    for line in all.iter().skip(all.len().saturating_sub(n)) {
        println!("{line}");
    }
    if !a.follow {
        return 0;
    }
    // Follow: poll the file every second, print whole lines as they land. A truncated or rotated
    // log restarts from byte 0 (C++ tail --follow-name behaviour); a vanished log ends the watch.
    use std::io::{Read, Seek, SeekFrom};
    let mut offset = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    let mut pending = String::new(); // a partial last line, completed by the next chunk
    while !INTERRUPTED.load(Ordering::Relaxed) {
        nap(1.0);
        if INTERRUPTED.load(Ordering::Relaxed) || !target.exists() {
            break;
        }
        let Ok(meta) = std::fs::metadata(&target) else {
            break;
        };
        if meta.len() < offset {
            offset = 0;
            pending.clear();
        }
        let mut file = match std::fs::File::open(&target) {
            Ok(f) => f,
            Err(_) => break,
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            break;
        }
        let mut buf: Vec<u8> = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            break;
        }
        offset += buf.len() as u64;
        pending.push_str(&String::from_utf8_lossy(&buf));
        while let Some(nl) = pending.find('\n') {
            let line: String = pending.drain(..=nl).collect();
            println!("{}", line.trim_end_matches('\n'));
        }
    }
    0
}

// ─────────────────────────── conf ───────────────────────────

/// `ariadne limbo conf` — path + what happened on a first run, then every live value grouped the
/// way C++ groups it: llama.cpp dir, one line per enabled server, logs dir.
pub fn cmd_conf(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    let conf_path = s.paths.conf();
    let existed = conf_path.exists();
    // C++ load_conf(paths_, true, &note): a first run imports the doctor's file or writes defaults.
    let (c, note) = crate::stack_conf::load_conf(&s.paths, true);
    s.out.section("Stack configuration");
    // say which of the two a first run did
    if existed {
        s.out.ok(&conf_path.display().to_string(), "");
    } else {
        let why = note.filter(|n| !n.is_empty()).unwrap_or_else(|| "created".to_string());
        s.out.ok(&conf_path.display().to_string(), &format!("({why})"));
    }
    s.out.note(&format!("llama.cpp   {}", c.llama_dir().display()));
    for name in SERVERS {
        if !c.enabled(name) {
            continue;
        }
        let (h, p) = c.host_port(name);
        let up = name.to_uppercase();
        // C++ pads the lower-case name to 11 columns and reads <UPPER>_REPO (— when unset).
        s.out.note(&format!(
            "{name:<11} {} → {h}:{p}",
            c.str(&format!("{up}_REPO"), "—")
        ));
    }
    s.out.note(&format!("logs        {}", s.paths.logs().display()));
    s.out.line("");
    0
}

// ─────────────────────────── command ───────────────────────────

/// Shell quoting (C++ shell_quote): the safe charset passes through bare, anything else gets
/// single-quote wrapped with the '"'\'"'"' dance around embedded quotes. Hand-rolled — no regex.
/// Quote one token for copy-pasteable shell (issue #32 test seam): the safe charset passes
/// through unchanged; anything else is single-quote wrapped, embedded ' escaped as '"'"'.
pub fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '_' | '-')
        });
    if safe {
        return s.to_string();
    }
    let mut q = String::from("'");
    for ch in s.chars() {
        if ch == '\'' {
            q.push_str("'\"'\"'");
        } else {
            q.push(ch);
        }
    }
    q.push('\'');
    q
}

/// A flag token, per the C++ regex ^--?[a-z]: a dash (optionally doubled) then a LOWERCASE
/// letter. "-1" is therefore a value, not a flag — faithful to the original's quirk.
pub fn is_flag_token(t: &str) -> bool {
    let b = t.as_bytes();
    if b.is_empty() || b[0] != b'-' {
        return false;
    }
    let mut i = 1;
    if i < b.len() && b[i] == b'-' {
        i += 1;
    }
    i < b.len() && b[i].is_ascii_lowercase()
}

/// The launch line as copy-pasteable shell (C++ format_command): env KEY=VALUE prefix, then one
/// option per line joined with " \\". Values that look like flags stay attached to their option.
pub fn format_command(l: &Launch) -> String {
    if l.argv.is_empty() {
        return String::new();
    }
    let mut first = String::new();
    for (k, v) in &l.env {
        first.push_str(&format!("{k}={} ", shell_quote(v)));
    }
    first.push_str(&shell_quote(&l.argv[0]));
    let mut lines = vec![first];
    let mut i = 1usize;
    while i < l.argv.len() {
        let takes = i + 1 < l.argv.len() && !is_flag_token(&l.argv[i + 1]);
        let mut ln = format!("  {}", shell_quote(&l.argv[i]));
        if takes {
            ln.push(' ');
            ln.push_str(&shell_quote(&l.argv[i + 1]));
            i += 2;
        } else {
            i += 1;
        }
        lines.push(ln);
    }
    let mut out = String::new();
    for (n, line) in lines.iter().enumerate() {
        out.push_str(line);
        out.push_str(if n + 1 < lines.len() { " \\\n" } else { "\n" });
    }
    out
}

pub fn cmd_command(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    // C++ conf(true, false): create when missing, but silent.
    let c = s.conf(true, false);
    let mut profile = a.launch_profile();
    if profile.is_empty() {
        profile = s.running_profile();
    }
    if profile.is_empty() {
        profile = s.default_profile(&c);
    }
    // The C++ resolves the launch through a quiet copy so resolution never chatters; the bad
    // line below goes through the real Out.
    let quiet = Stack {
        home: s.home.clone(),
        paths: s.paths.clone(),
        out: Out {
            quiet: true,
            color: s.out.color,
        },
    };
    let l = quiet.main_launch(&c, &profile);
    if l.model.is_empty() {
        s.out.bad(
            &format!("{profile} model missing"),
            &format!("— run: {}", s.profile_model(&c, &profile).1),
        );
        return 1;
    }
    print!("{}", format_command(&l));
    0
}

// ─────────────────────────── watch ───────────────────────────

/// The watchdog decision loop, split out of cmd_watch so a test can drive it with a canned scrape
/// closure and a small cycle bound (issue #32 seam; production passes the real `scrape` and
/// usize::MAX). Trip counting, cooldown and the stop → relaunch → wait_ready restart happen here
/// verbatim from C++ Stack::cmd_watch; the non-empty-first-scrape refusal lives here too so tests
/// exercise it through the same closure.
#[allow(clippy::too_many_arguments)]
pub fn watch_loop(
    s: &Stack,
    c: &StackConf,
    host: &str,
    port: i32,
    threshold: f64,
    interval: f64,
    trips_needed: i32,
    cooldown: f64,
    mut scrape: impl FnMut() -> BTreeMap<String, f64>,
    max_cycles: usize,
) -> i32 {
    let start = Instant::now();
    let now = || start.elapsed().as_secs_f64();
    let mut prev = scrape();
    if prev.is_empty() {
        s.out.bad(
            "/metrics returned nothing",
            "— the server needs --metrics (ariadne limbo start passes it)",
        );
        return 1;
    }
    let mut trips = 0;
    let mut last_restart = 0.0;
    let mut cycles = 0;
    while !INTERRUPTED.load(Ordering::Relaxed) && cycles < max_cycles {
        nap(interval);
        if INTERRUPTED.load(Ordering::Relaxed) {
            break;
        }
        cycles += 1;
        let cur = scrape();
        let rate = sample_decode_rate(&prev, &cur);
        if !cur.is_empty() {
            prev = cur; // a dead-but-restarting server must not poison the baseline
        }
        if rate < 0.0 {
            continue; // idle: a low tok/s must never read as slow
        }
        if rate >= threshold {
            if trips != 0 {
                s.out.dim(&format!("recovered at {} tok/s", fmt1(rate)));
            }
            trips = 0;
            continue;
        }
        trips += 1;
        s.out.warn(
            &format!("{} tok/s", fmt1(rate)),
            &format!(
                "— below {} ({}/{})",
                fmt_g(threshold),
                trips,
                trips_needed
            ),
        );
        if trips < trips_needed {
            continue;
        }
        let since = now() - last_restart;
        if last_restart > 0.0 && since < cooldown {
            s.out.dim(&format!(
                "cooldown: {}s before another restart",
                (cooldown - since) as i64
            ));
            continue;
        }
        s.out.bad("sustained slow generation", "— restarting the main server");
        let mut profile = s.running_profile();
        if profile.is_empty() {
            profile = s.default_profile(c);
        }
        // strata frees its expert arena on TERM — same grace ladder as do_stop
        let grace = if profile == "strata" { 120.0 } else { 10.0 };
        s.stop_one("main", grace);
        let l = s.main_launch(c, &profile);
        if l.model.is_empty() {
            s.out.bad(&format!("{} model missing", profile), "— cannot restart");
            return 1;
        }
        if !s.start_one("main", &l) {
            return 1;
        }
        write_text(&s.paths.run().join("main.profile"), &profile);
        if !s.wait_ready("main", host, port, 300) {
            return 1;
        }
        last_restart = now();
        trips = 0;
        prev = scrape(); // fresh baseline right after the restart
    }
    s.out.line("");
    s.out.dim("watchdog stopped");
    0
}

/// `ariadne limbo watch` — throughput watchdog (C++ Stack::cmd_watch): clamp the knobs, print the
/// banner, verify main is answering, then hand the decision loop to watch_loop with the real
/// scrape and an unbounded cycle count.
pub fn cmd_watch(a: &crate::Args) -> i32 {
    let s = stack_for(a);
    install_sigint();
    let c = s.conf(true, false);
    let (host, port) = c.host_port("main");
    // the clamps C++ applies before anything else prints
    let interval = if a.interval >= 5.0 {
        a.interval
    } else {
        5.0
    };
    let trips_needed = if a.trips >= 1 {
        a.trips
    } else {
        1
    };
    let cooldown = if a.cooldown >= 0.0 {
        a.cooldown
    } else {
        0.0
    };
    s.out.section("Throughput watchdog");
    s.out.dim(&format!(
        "{}:{} · restart below {} tok/s for {} consecutive {}s windows · cooldown {}s",
        host,
        port,
        fmt_g(a.threshold),
        trips_needed,
        fmt_g(interval),
        fmt_g(cooldown)
    ));
    if !port_up(&host, port) {
        s.out.bad("main server is not up", "— nothing to watch");
        return 1;
    }
    watch_loop(
        &s,
        &c,
        &host,
        port,
        a.threshold,
        interval,
        trips_needed,
        cooldown,
        || scrape(&host, port),
        usize::MAX,
    )
}
