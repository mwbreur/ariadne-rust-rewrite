//! `ariadne limbo` — the machine's own llama.cpp stack, a faithful Rust port of C++ src/limbo/.
//!
//! main  the model the harness talks to (profile dense, a3b, strata or limbo), MAIN_PORT
//! aux   a CPU helper on its own port, or slot 0 of main when it shares the port
//! vis   an optional CPU vision endpoint
//! afe   mazemaker's extraction model on :8888, never beside the others
//!
//! A server is a pid file in <home>/run and a log in <home>/logs/stack. It runs in its own
//! session (its own process group), so it outlives the CLI that started it.
//!
//! Platform: the real implementation is unix-only; on other platforms the crate still compiles
//! and `run_limbo` reports an honest refusal (exit code 2).

pub mod bench;
pub mod manifest;
pub mod proc;
#[cfg(unix)]
pub mod spawn;
#[cfg(unix)]
pub mod stack;
pub mod stack_conf;
pub mod tune;

#[cfg(unix)]
mod afe_unix;
#[cfg(not(unix))]
mod afe_stub;

/// mazemaker's AFE model on :8888, owned by limbo like every model. Never two models: AFE does
/// not start while main/aux/vis serve, or when the card already has more than
/// AFE_VRAM_BLOCK_MIB in use; `ariadne limbo start` refuses while AFE serves.
pub mod afe {
    #[cfg(unix)]
    pub use crate::afe_unix::*;
    #[cfg(not(unix))]
    pub use crate::afe_stub::*;
}

use std::io::Write;

/// `ariadne limbo [...]` — the exact CLI surface of C++ src/limbo/limbo_main.cpp, plus the
/// router-mode flags from issue #32 (--models-preset/--models-max/--models-autoload) that ride
/// onto the launched server argv. Returns the process exit code.
#[cfg(unix)]
pub fn run_limbo(args: &[String], home: &std::path::Path) -> i32 {
    let a = Args::parse(args, home);
    match a.cmd.as_str() {
        "status" => stack::cmd_status(&a),
        "report" => stack::cmd_report(&a),
        "setup" => stack::cmd_setup(&a),
        "start" => stack::cmd_start(&a),
        "stop" => stack::cmd_stop(&a),
        "restart" => stack::cmd_restart(&a),
        "pause" => stack::cmd_pause(&a),
        "resume" => stack::cmd_resume(&a),
        "logs" => stack::cmd_logs(&a),
        "conf" => stack::cmd_conf(&a),
        "command" => stack::cmd_command(&a),
        "watch" => stack::cmd_watch(&a),
        "bench" => bench::cmd_bench(&a),
        "tune" => tune::cmd_tune(&a),
        "afe" => afe::cmd_afe(&a),
        _ => {
            usage();
            2
        }
    }
}

/// Non-unix platforms: an honest refusal, exit code 2 like any unsupported invocation. The C++
/// subsystem is unix-only (own process groups, /proc state, SIGSTOP/SIGCONT); a fake would lie.
#[cfg(not(unix))]
pub fn run_limbo(_args: &[String], _home: &std::path::Path) -> i32 {
    eprintln!("limbo: the local inference stack is not supported on this platform (unix only)");
    2
}

/// Router-mode flags (issue #32 — beyond the C++ original): they ride onto the launched server's
/// argv for llama-server-style multi-model serving. CLI flags win; the optional stack.conf keys
/// LIMBO_MODELS_PRESET / LIMBO_MODELS_MAX / LIMBO_MODELS_AUTOLOAD are read when present (they are
/// never part of kDefaultConf, which stays byte-identical to the C++ for parity).
pub fn router_argv(a: &Args, c: &crate::stack_conf::StackConf) -> Vec<String> {
    let mut out = Vec::new();
    let preset = if !a.models_preset.is_empty() {
        a.models_preset.clone()
    } else {
        c.str("LIMBO_MODELS_PRESET", "")
    };
    if !preset.is_empty() {
        out.push("--models-preset".to_string());
        out.push(preset);
    }
    let max = if !a.models_max.is_empty() {
        a.models_max.clone()
    } else {
        c.str("LIMBO_MODELS_MAX", "")
    };
    if !max.is_empty() {
        out.push("--models-max".to_string());
        out.push(max);
    }
    if a.models_autoload || c.flag("LIMBO_MODELS_AUTOLOAD", false) {
        out.push("--models-autoload".to_string());
    }
    out
}

/// The usage block, verbatim from limbo_main.cpp plus the router flags.
pub fn usage() {
    let text = "\
usage: ariadne limbo <command> [...]

  status                  what is up on which port, with model + KV state
  report                  one line for `ariadne limbo report` (plain, no colour)
  setup [--afe-only]      thread budget, llama.cpp fork and models (never beside AFE)
  start [profile]         dense | a3b | strata | limbo (default: MAIN_PROFILE); never beside AFE
  stop                    stop what is running (the AFE model counts too)
  restart [profile]       stop, then start again
  pause / resume          SIGSTOP / SIGCONT the running server
  logs [main|aux|vis|afe] [-n N] [--no-follow]
  conf                    print stack.conf and where it lives
  command <profile>       the exact argv a `start` would run (one option per line)
  watch [-t T] [-i S] [-n N] [--cooldown S]   restart on an API stall, once every cooldown

  bench [--profile P] [--url URL] [--runs N] [--clients N] [--long] [--think] [--quick]
        [--no-start] [--keep] [--compare NAME] [--out PATH]
                          what this box serves with: chat TTFT/decode + prompt-processing, as a report

  tune [main|afe] [--dry-run] [--reserve-mib N] [--profile P] [--ctx N...]
                          size stack.conf for THIS card by measuring it (one model at a time)

  afe status|fetch|start|stop|wake|idle-check
                          mazemaker's AFE model on :8888, never beside the stack

router mode (rides onto the launched server argv, llama-server style):
  --models-preset PATH    served model presets file
  --models-max N          max loaded models at once
  --models-autoload       serve every preset's model eagerly

exit: 0 ok · 1 failed · 2 usage error
";
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
}

/// Parsed CLI arguments. Every field mirrors the C++ Option struct plus limbo_main.cpp's argv.
#[derive(Debug, Clone)]
pub struct Args {
    pub cmd: String,
    /// trailing positional (profile for start/restart/command; name+flags for logs)
    pub pos: Vec<String>,
    /// stack.conf location
    pub home: std::path::PathBuf,
    // bench
    pub url: String,
    pub out: String,
    pub compare: String,
    pub runs: i32,
    pub clients: i32,
    pub long_: bool,
    pub think: bool,
    pub quick: bool,
    pub no_start: bool,
    pub keep: bool,
    // watch
    pub threshold: f64,
    pub interval: f64,
    pub trips: i32,
    pub cooldown: f64,
    // logs
    pub lines: i32,
    pub follow: bool,
    // setup / tune
    pub afe_only: bool,
    pub dry_run: bool,
    pub reserve_mib: i64,
    pub ctx: Vec<i64>,
    // router mode (issue #32): ride onto the launched server argv.
    pub models_preset: String,
    pub models_max: String,
    pub models_autoload: bool,
    /// --quiet/-q: the C++ Out builders say nothing when quiet.
    pub quiet: bool,
}

impl Args {
    /// Parse `args` for the subcommand after "limbo". Unknown commands end up in `cmd` and the
    /// dispatch prints usage (exit 2), exactly like C++.
    pub fn parse(args: &[String], home: &std::path::Path) -> Self {
        let mut a = Self {
            cmd: String::new(),
            pos: Vec::new(),
            home: home.to_path_buf(),
            url: String::new(),
            out: String::new(),
            compare: String::new(),
            runs: 3,
            clients: 0,
            long_: false,
            think: false,
            quick: false,
            no_start: false,
            keep: false,
            // limbo_main.cpp's defaults, verbatim: watch 20/30/3/300, logs main/200/follow.
            threshold: 20.0,
            interval: 30.0,
            trips: 3,
            cooldown: 300.0,
            lines: 200,
            follow: true,
            afe_only: false,
            dry_run: false,
            reserve_mib: 1024,
            ctx: Vec::new(),
            models_preset: String::new(),
            models_max: String::new(),
            models_autoload: false,
            quiet: false,
        };
        let mut it = args.iter().peekable();
        // Leading --home/-C (and its value) may precede the command; peek rather than consume,
        // so the first bare token survives to become `cmd` itself.
        while let Some(t) = it.peek() {
            match t.as_str() {
                "--home" | "-C" => {
                    it.next();
                    if let Some(v) = it.next() {
                        a.home = std::path::PathBuf::from(v);
                    }
                    continue;
                }
                _ if t.starts_with('-') => {
                    it.next();
                    continue; // tolerated before the command (C++ behaves so)
                }
                _ => break,
            }
        }
        if let Some(t) = it.next() {
            a.cmd = t.clone();
        }
        let cmd = a.cmd.clone();
        while let Some(t) = it.next() {
            // Value-taking options first; everything else is positional or a known flag.
            match t.as_str() {
                "--url" => a.url = next_val(&mut it),
                "--out" => a.out = next_val(&mut it),
                "--compare" => a.compare = next_val(&mut it),
                "--runs" => a.runs = parse_int(&next_val(&mut it), 3).max(1) as i32,
                "--clients" => a.clients = parse_int(&next_val(&mut it), 0) as i32,
                "--profile" => a.pos.push(next_val(&mut it)), // profile= (bench/tune) rides as positional too
                "--models-preset" => a.models_preset = next_val(&mut it),
                "--models-max" => a.models_max = next_val(&mut it),
                "--threshold" | "-t" => a.threshold = parse_f64(&next_val(&mut it), 20.0),
                "--interval" | "-i" => a.interval = parse_f64(&next_val(&mut it), 30.0),
                "--trips" | "-n" | "--lines" => {
                    let v = parse_int(&next_val(&mut it), 3);
                    if cmd == "logs" {
                        a.lines = v.max(1) as i32;
                    } else {
                        a.trips = v as i32;
                    }
                }
                "--cooldown" => a.cooldown = parse_f64(&next_val(&mut it), 300.0),
                "--ctx" => a.ctx.push(parse_int(&next_val(&mut it), 0)),
                "--reserve-mib" => a.reserve_mib = parse_int(&next_val(&mut it), 1024).max(0),
                "--long" => a.long_ = true,
                "--think" => a.think = true,
                "--quick" => a.quick = true,
                "--no-start" => a.no_start = true,
                "--keep" => a.keep = true,
                "--no-follow" => a.follow = false,
                "--afe-only" => a.afe_only = true,
                "--dry-run" => a.dry_run = true,
                "--models-autoload" => a.models_autoload = true,
                "--quiet" | "-q" => a.quiet = true,
                other => {
                    if other.starts_with('-') {
                        eprintln!("limbo: unknown option '{}'", other);
                        std::process::exit(2);
                    }
                    a.pos.push(other.to_string());
                }
            }
        }
        a
    }

    /// bench/tune profile: first positional that is not the tune target, else empty.
    pub fn profile_arg(&self, cmd: &str) -> String {
        for p in &self.pos {
            if !(cmd == "tune" && (p == "main" || p == "afe")) {
                return p.clone();
            }
        }
        String::new()
    }

    /// The profile positional: start/restart/command take it as pos[0], bench/tune via --profile.
    pub fn launch_profile(&self) -> String {
        if self.cmd == "start" || self.cmd == "restart" || self.cmd == "command" {
            return self.pos.first().cloned().unwrap_or_default();
        }
        self.profile_arg(&self.cmd)
    }
}

pub fn parse_int(s: &str, def: i64) -> i64 {
    s.trim().parse::<i64>().unwrap_or(def)
}

pub fn parse_f64(s: &str, def: f64) -> f64 {
    s.trim().parse::<f64>().unwrap_or(def)
}

/// The next argv token (an option's value); "" when the flag ran off the end.
fn next_val(it: &mut std::iter::Peekable<std::slice::Iter<'_, String>>) -> String {
    it.next().cloned().unwrap_or_default()
}

/// The ariadne home root (conf(), run/, logs/... hang off it). On unix falls back to $HOME/.ariadne;
/// elsewhere the caller must pass --home explicitly.
#[cfg(unix)]
pub fn default_home() -> std::path::PathBuf {
    if let Ok(h) = std::env::var("ARIADNE_HOME")
        && !h.is_empty() {
            return std::path::PathBuf::from(h);
        }
    std::env::var("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".ariadne"))
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
}

#[cfg(not(unix))]
pub fn default_home() -> std::path::PathBuf {
    std::env::var("ARIADNE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::var("USERPROFILE").map(std::path::PathBuf::from).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_subcommand_and_flags() {
        let args: Vec<String> = ["bench", "--runs", "5", "--long", "--clients", "4"]
            .iter().map(|s| s.to_string()).collect();
        let a = Args::parse(&args, std::path::Path::new("/tmp/h"));
        assert_eq!(a.cmd, "bench");
        assert_eq!(a.runs, 5);
        assert!(a.long_);
        assert_eq!(a.clients, 4);
    }

    #[test]
    fn router_flags_parse() {
        let args: Vec<String> = ["start", "dense", "--models-preset", "/m/p.json",
                                 "--models-max", "3", "--models-autoload"]
            .iter().map(|s| s.to_string()).collect();
        let a = Args::parse(&args, std::path::Path::new("/tmp/h"));
        assert_eq!(a.cmd, "start");
        assert_eq!(a.launch_profile(), "dense");
        assert_eq!(a.models_preset, "/m/p.json");
        assert_eq!(a.models_max, "3");
        assert!(a.models_autoload);
    }

    #[test]
    fn logs_n_becomes_lines_not_trips() {
        let args: Vec<String> = ["logs", "main", "-n", "10"].iter().map(|s| s.to_string()).collect();
        let a = Args::parse(&args, std::path::Path::new("/tmp/h"));
        assert_eq!(a.lines, 10);
        assert_eq!(a.trips, 3);
    }
}