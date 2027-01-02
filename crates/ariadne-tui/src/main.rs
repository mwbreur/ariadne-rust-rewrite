mod app;
mod headless;
mod markdown;
mod serve;
mod server_status;
mod tui;

use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;

use ariadne_agent::fetch_models_list;
use ariadne_core::{
    AriadneHome, Config, Logbook, ProviderProfile, ProviderStore, Session, builtin_provider_presets,
    list_sessions,
};
use ariadne_cron::JobStore;
use ariadne_desktop::{MAX_BINARY_BYTES, MAX_METADATA_BYTES, PROTOCOL_VERSION, default_socket_path};
use ariadne_gateway::DeviceStore;
use ariadne_know::{Catalogue, replay_catalogue};
use ariadne_learn::Ledger;
use ariadne_tools::{
    MazeClient, ToolRegistry, desktop_tool_entries, fs_tool_entries, patch_tool_entries,
    shell_tool_entries, vision_tool_entries, web_tool_entries,
};
use serde_json::json;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
struct CliOverrides {
    home: Option<PathBuf>,
    base_url: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    serve_key: Option<String>,
    resume: Option<String>,
    desktop: bool,
    no_vision: bool,
    read_only: bool,
    confirm: bool,
    open: bool,
    strict_config: bool,
}

enum Command {
    Help,
    Version,
    Default,
    Tui,
    Ask(String),
    Serve(String),
    Web(Option<String>),
    Init { force: bool },
    Status,
    Doctor,
    Logs(usize),
    Tools,
    Learn(Vec<String>),
    Skills(Vec<String>),
    Cron(Vec<String>),
    Gateway(Vec<String>),
    Provider(Vec<String>),
    Limbo(Vec<String>),
    StackManifest(Vec<String>),
    Lab(Vec<String>),
    Sessions,
    DesktopHealth,
}

fn print_help() {
    println!(
        "ariadne {VERSION} — Rust rewrite (Windows & Linux, TUI-first)\n\
         \n\
         USAGE:\n\
         \tariadne [FLAGS] [COMMAND]\n\
         \n\
         COMMANDS:\n\
         \ttui             Start the interactive TUI (default when stdin is a TTY)\n\
         \tweb [ADDR|PORT] Start Web Mission Control (default 127.0.0.1:8090) and open browser\n\
         \task <PROMPT>    Run one turn headlessly (streams to stdout)\n\
         \t-p <PROMPT>     Alias for `ask`\n\
         \tstatus          Show resolved runtime home, config, and pod defaults\n\
         \tinit [--force]  Scaffold starter config.yaml and example skill in home\n\
         \tdoctor          Probe live LLM, MazeMaker, desktopd, and local stores with latencies\n\
         \tlogs [N]        Show last N lines from <home>/logs/ariadne.log (default 40)\n\
         \ttools           List registered tool schemas (fs, shell, vision, web, skills, cron, maze, desktop v{PROTOCOL_VERSION})\n\
         \tlearn [...]     status | why <skill> | report | forget <skill> | export | compact\n\
         \tskills [...]    list | search <query> | route <prompt> | view <name> [file] | replay <file> [--k N]\n\
         \tcron [...]      list | add <name> <schedule> <prompt> | pause <id> | resume <id> | remove <id> | run\n\
         \tgateway [...]   devices | pair <name> | revoke <id>\n\
         \tprovider [...]  list | add <name> <url> [model] [key|$ENV] | use <name|default> | remove <name> | presets | test [name]\n\
        	\tlimbo [...]     local inference stack: start|stop|status|restart|setup|command|logs|conf|report|bench|tune|afe|watch\n\
         \tstack-manifest [--json] [--probe]  versioned, secret-free description of the local stack (#67)\n\
        	\tlab [...]      evolution laboratory: list | run <corpus.json> | score | promote | rollback | show\n\
         \tsessions        List saved sessions (newest first)\n\
         \tdesktop-health  Ping the configured desktopd pod (Unix socket or tcp_addr)\n\
         \thelp            Show this help message\n\
         \n\
         FLAGS:\n\
         \t--home PATH       Override Ariadne home directory (default: DD_HOME or ~/ariadne)\n\
         \t--base-url URL    Override model.base_url\n\
         \t--model NAME      Override model.name\n\
         \t--api-key KEY     Override model.api_key\n\
         \t--resume ID       Resume a saved session in the TUI\n\
         \t--serve ADDR      Run OpenAI-compatible HTTP API on ADDR (supports stream:true SSE)\n\
         \t--open            Open the Web Mission Control UI in the default browser (--serve)\n\
         \t--serve-key KEY   Optional Bearer token required by --serve\n\
         \t--desktop         Enable desktopd tools (requires READY health check)\n\
         \t--read-only       Disable mutating tools (fs/shell/cron/maze/desktop)\n\
         \t--confirm         Prompt [y/N] in the TUI before running mutating tools\n\
         \t--no-vision       Disable image parts on the wire\n\
         \t--strict-config   Fail on unknown top-level config keys or invalid desktop settings\n\
         \t-h, --help        Show help\n\
         \t-V, --version     Show version"
    );
}

fn need_value(flag: &str, args: &mut impl Iterator<Item = String>) -> String {
    args.next().unwrap_or_else(|| {
        eprintln!("ariadne: {flag} requires a value");
        std::process::exit(2);
    })
}

fn parse_args() -> (CliOverrides, Command) {
    let mut args = std::env::args().skip(1);
    let mut ov = CliOverrides::default();
    let mut cmd: Option<Command> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--home" => ov.home = Some(PathBuf::from(need_value("--home", &mut args))),
            "--base-url" => ov.base_url = Some(need_value("--base-url", &mut args)),
            "--model" => ov.model = Some(need_value("--model", &mut args)),
            "--api-key" => ov.api_key = Some(need_value("--api-key", &mut args)),
            "--resume" => ov.resume = Some(need_value("--resume", &mut args)),
            "--serve-key" => ov.serve_key = Some(need_value("--serve-key", &mut args)),
            "--serve" if cmd.is_none() => {
                cmd = Some(Command::Serve(need_value("--serve", &mut args)));
            }
            "--open" => ov.open = true,
            "--desktop" => ov.desktop = true,
            "--read-only" => ov.read_only = true,
            "--confirm" => ov.confirm = true,
            "--no-vision" => ov.no_vision = true,
            "--strict-config" => ov.strict_config = true,
            "-h" | "--help" | "help" => return (ov, Command::Help),
            "-V" | "--version" | "version" => return (ov, Command::Version),
            "tui" if cmd.is_none() => cmd = Some(Command::Tui),
            "web" if cmd.is_none() => {
                let mut rest = args.peekable();
                let mut target = None;
                let mut leftovers = Vec::new();
                if let Some(first) = rest.next() {
                    if first.starts_with('-') {
                        leftovers.push(first);
                    } else {
                        target = Some(first);
                    }
                }
                for a in leftovers.into_iter().chain(rest) {
                    match a.as_str() {
                        "--desktop" => ov.desktop = true,
                        "--read-only" => ov.read_only = true,
                        "--no-vision" => ov.no_vision = true,
                        "--open" => ov.open = true,
                        other => {
                            eprintln!("ariadne: unexpected argument '{other}' (run with --help)");
                            std::process::exit(2);
                        }
                    }
                }
                return (ov, Command::Web(target));
            }
            "status" if cmd.is_none() => cmd = Some(Command::Status),
            "init" if cmd.is_none() => {
                let force = args.any(|a| a == "--force");
                return (ov, Command::Init { force });
            }
            "doctor" if cmd.is_none() => cmd = Some(Command::Doctor),
            "logs" if cmd.is_none() => {
                let n = args
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(40);
                return (ov, Command::Logs(n));
            }
            "tools" if cmd.is_none() => cmd = Some(Command::Tools),
            "learn" if cmd.is_none() => {
                return (ov, Command::Learn(args.collect()));
            }
            "skills" if cmd.is_none() => {
                return (ov, Command::Skills(args.collect()));
            }
            "cron" if cmd.is_none() => {
                return (ov, Command::Cron(args.collect()));
            }
            "gateway" if cmd.is_none() => {
                return (ov, Command::Gateway(args.collect()));
            }
            "provider" if cmd.is_none() => {
                return (ov, Command::Provider(args.collect()));
            }
            "limbo" if cmd.is_none() => {
                return (ov, Command::Limbo(args.collect()));
            }
            "stack-manifest" if cmd.is_none() => {
                return (ov, Command::StackManifest(args.collect()));
            }
            "lab" if cmd.is_none() => {
                return (ov, Command::Lab(args.collect()));
            }
            "sessions" if cmd.is_none() => cmd = Some(Command::Sessions),
            "desktop-health" if cmd.is_none() => cmd = Some(Command::DesktopHealth),
            "ask" | "-p" if cmd.is_none() => {
                let rest: Vec<String> = args.collect();
                if rest.is_empty() {
                    eprintln!("ariadne: '{arg}' requires a prompt");
                    std::process::exit(2);
                }
                return (ov, Command::Ask(rest.join(" ")));
            }
            other => {
                eprintln!("ariadne: unexpected argument '{other}' (run with --help)");
                std::process::exit(2);
            }
        }
    }

    (ov, cmd.unwrap_or(Command::Default))
}

/// Config load failures are a first-run wall (issue #76): name the file,
/// the likely cause, and the recovery path instead of a bare parse error.
fn config_load_failed(home: &AriadneHome, err: &dyn std::fmt::Display) -> ! {
    eprintln!("ariadne: could not load config {}: {err}", home.config_file().display());
    eprintln!("  fix: check the YAML syntax and keys in that file — docs/SETUP.md has");
    eprintln!("       copy-paste configs per backend. 'ariadne init --force' rewrites");
    eprintln!("       the starter config (back the old one up first if it matters).");
    std::process::exit(1);
}

fn load_config(home: &AriadneHome, ov: &CliOverrides) -> Config {
    let mut cfg = if ov.strict_config {
        match std::fs::read_to_string(home.config_file()) {
            Ok(text) => match Config::from_yaml_str_strict(&text) {
                Ok(c) => c,
                Err(e) => config_load_failed(home, &e),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => config_load_failed(home, &e),
        }
    } else {
        match Config::load_or_default(&home.config_file()) {
            Ok(c) => c,
            Err(e) => config_load_failed(home, &e),
        }
    };
    if let Ok(pstore) = ProviderStore::load_or_default(&home.providers_file())
        && let Some(active) = pstore.active_profile()
    {
        active.apply_to_model_config(&mut cfg.model);
    }
    cfg.apply_env_overrides();
    if let Some(v) = &ov.base_url {
        cfg.model.base_url = v.clone();
    }
    if let Some(v) = &ov.model {
        cfg.model.name = v.clone();
    }
    if let Some(v) = &ov.api_key {
        cfg.model.api_key = v.clone();
    }
    if ov.desktop {
        cfg.desktop.enabled = true;
    }
    if ov.read_only {
        cfg.tools.read_only = true;
    }
    if ov.no_vision {
        cfg.model.vision = false;
    }
    cfg
}

fn print_status(home: &AriadneHome, cfg: &Config) {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let cfg_exists = home.config_file().is_file();
    let sock = if cfg.desktop.socket_path.is_empty() {
        default_socket_path().display().to_string()
    } else {
        cfg.desktop.socket_path.clone()
    };
    let (reg, info) = app::build_registry(home, cfg);
    println!("ariadne {VERSION} ({os}/{arch})");
    println!("home:           {}", home.root().display());
    println!(
        "config:         {} ({})",
        home.config_file().display(),
        if cfg_exists { "loaded" } else { "defaults" }
    );
    println!(
        "model:          {} @ {} (vision={})",
        cfg.model.name, cfg.model.base_url, cfg.model.vision
    );
    println!(
        "tools:          {} active (skills={}, cron={}, mcp={}, maze_ready={}, desktop_ready={}, read_only={})",
        reg.len() + 1, // +1 for delegate_task attached on parent Agent
        info.catalogue.len(),
        info.cron_jobs,
        info.mcp_tools,
        info.maze_ready,
        info.desktop_ready,
        info.read_only
    );
    println!(
        "maze:           {} ({})",
        if info.maze_ready { "ok" } else { "off" },
        if cfg.memory.mazemaker_url.is_empty() {
            "disabled"
        } else {
            &cfg.memory.mazemaker_url
        }
    );
    println!("desktop:        enabled={} sock={sock}", cfg.desktop.enabled);
    if !cfg.desktop.tcp_addr.is_empty() {
        println!("desktop_tcp:    {}", cfg.desktop.tcp_addr);
    }
    println!(
        "desktop_proto:  v{PROTOCOL_VERSION} (meta cap {} B, bin cap {} B)",
        MAX_METADATA_BYTES, MAX_BINARY_BYTES
    );
    let learn_recs = Ledger::load_readonly(&home.learn())
        .map(|s| s.records)
        .unwrap_or(0);
    println!(
        "learn:          enabled={} shared={} ({learn_recs} records)",
        cfg.learn.enabled, cfg.learn.shared
    );
}

fn print_learn(home: &AriadneHome, subargs: &[String]) -> i32 {
    let dir = home.learn();
    let paths = ariadne_learn::inspect::InspectPaths {
        learn_dir: dir.clone(),
        skills_root: home.skills(),
    };
    let action = subargs.first().map(String::as_str).unwrap_or("status");
    match action {
        "compact" => match Ledger::open_shared(&dir).and_then(|l| l.compact_snapshot()) {
            Ok(seq) => {
                println!("compacted snapshot at seq={seq} in {}", dir.display());
                0
            }
            Err(e) => {
                eprintln!("ariadne learn compact: {e}");
                1
            }
        },
        "status" => {
            let res = ariadne_learn::inspect::status(&paths);
            if res.ok {
                print!("{}", res.text);
                0
            } else {
                eprintln!("ariadne learn status: {}", res.text);
                1
            }
        }
        "why" => {
            let Some(skill) = subargs.get(1) else {
                eprintln!("usage: ariadne learn why <skill>");
                return 2;
            };
            let res = ariadne_learn::inspect::why(&paths, skill);
            if res.ok {
                print!("{}", res.text);
                0
            } else {
                eprintln!("ariadne learn why: {}", res.text);
                1
            }
        }
        "report" => {
            let res = ariadne_learn::inspect::report(&paths);
            if res.ok {
                print!("{}", res.text);
                0
            } else {
                eprintln!("ariadne learn report: {}", res.text);
                1
            }
        }
        "forget" => {
            let Some(skill) = subargs.get(1) else {
                eprintln!("usage: ariadne learn forget <skill>");
                return 2;
            };
            let res = ariadne_learn::inspect::forget(&paths, skill, ariadne_core::now_unix());
            if res.ok {
                println!("{}", res.text);
                0
            } else {
                eprintln!("ariadne learn forget: {}", res.text);
                1
            }
        }
        "export" => {
            let res = ariadne_learn::inspect::export_jsonl(&paths);
            if res.ok {
                print!("{}", res.text);
                0
            } else {
                eprintln!("ariadne learn export: {}", res.text);
                1
            }
        }
        other => {
            eprintln!(
                "ariadne learn: unknown subcommand '{other}' (use: status | why <skill> | report | forget <skill> | export | compact)"
            );
            2
        }
    }
}

fn print_skills(home: &AriadneHome, subargs: &[String]) -> i32 {
    let dir = home.skills();
    let cat = Catalogue::load_dir(&dir);
    let action = subargs.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" => {
            if cat.is_empty() {
                println!("no skills found in {}", dir.display());
                return 0;
            }
            for c in cat.cards() {
                println!("{:<24} {}", c.name, c.description);
            }
            0
        }
        "search" => {
            let query = subargs[1..].join(" ");
            if query.trim().is_empty() {
                eprintln!("usage: ariadne skills search <query>");
                return 2;
            }
            let hits = cat.search(&query, 10);
            if hits.is_empty() {
                println!("no skills matched '{query}'");
                return 0;
            }
            for h in hits {
                println!("{:<24} ({:.2}) {}", h.name, h.score, h.description);
            }
            0
        }
        "route" => {
            let prompt = subargs[1..].join(" ");
            if prompt.trim().is_empty() {
                eprintln!("usage: ariadne skills route <prompt>");
                return 2;
            }
            let priors = Ledger::load_readonly(&home.learn())
                .map(|s| s.priors())
                .unwrap_or_default();
            let hits = cat.route(&prompt, 10, &priors);
            if hits.is_empty() {
                println!("no skills routed for '{prompt}'");
                return 0;
            }
            for h in hits {
                println!("{:<24} ({:.2}) {}", h.name, h.score, h.description);
            }
            0
        }
        "view" => {
            let Some(name) = subargs.get(1) else {
                eprintln!("usage: ariadne skills view <name> [file]");
                return 2;
            };
            let rel = subargs.get(2).map(String::as_str);
            match cat.view(name, rel) {
                Ok(text) => {
                    print!("{text}");
                    0
                }
                Err(e) => {
                    eprintln!("ariadne skills view: {e}");
                    1
                }
            }
        }
        "replay" => {
            let Some(file) = subargs.get(1) else {
                eprintln!("usage: ariadne skills replay <file> [--k N]");
                return 2;
            };
            let mut k = 3usize;
            let mut i = 2usize;
            while i < subargs.len() {
                if subargs[i] == "--k" {
                    let Some(val) = subargs.get(i + 1) else {
                        eprintln!("ariadne skills replay: --k requires a positive integer");
                        return 2;
                    };
                    match val.parse::<usize>() {
                        Ok(n) if n > 0 => k = n,
                        _ => {
                            eprintln!("ariadne skills replay: invalid --k '{val}'");
                            return 2;
                        }
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            let content = match std::fs::read_to_string(file) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("ariadne skills replay: cannot read '{file}': {e}");
                    return 1;
                }
            };
            let priors = Ledger::load_readonly(&home.learn())
                .map(|s| s.priors())
                .unwrap_or_default();
            let sum = replay_catalogue(&cat, &content, k, &priors);
            println!(
                "replay: total={} hit@1={} ({:.1}%) hit@{k}={} ({:.1}%) misses={}",
                sum.total,
                sum.hit_at_1,
                sum.prec_at_1() * 100.0,
                sum.hit_at_k,
                sum.hit_rate() * 100.0,
                sum.misses.len()
            );
            for m in &sum.misses {
                println!("  MISS  {m}");
            }
            0
        }
        other => {
            eprintln!("ariadne skills: unknown subcommand '{other}' (use: list | search | route | view | replay)");
            2
        }
    }
}

fn print_cron(home: &AriadneHome, cfg: &Config, subargs: &[String]) -> i32 {
    let store = JobStore::new(home.cron());
    let action = subargs.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" => match store.list(true) {
            Ok(jobs) if jobs.is_empty() => {
                println!("no cron jobs in {}", store.dir().display());
                0
            }
            Ok(jobs) => {
                for j in jobs {
                    let st = if j.enabled { "enabled" } else { "paused" };
                    println!("{:<26} {:<8} {:<12} {} — {}", j.id, st, j.schedule, j.name, j.prompt);
                }
                0
            }
            Err(e) => {
                eprintln!("ariadne cron list: {e}");
                1
            }
        },
        "add" => {
            if subargs.len() < 4 {
                eprintln!(
                    "usage: ariadne cron add <name> <schedule> [--model NAME] [--base-url URL] <prompt...>"
                );
                return 2;
            }
            let mut model: Option<String> = None;
            let mut base_url: Option<String> = None;
            let mut prompt_parts = Vec::new();
            let mut i = 3usize;
            while i < subargs.len() {
                match subargs[i].as_str() {
                    "--model" if i + 1 < subargs.len() => {
                        model = Some(subargs[i + 1].clone());
                        i += 2;
                    }
                    "--base-url" if i + 1 < subargs.len() => {
                        base_url = Some(subargs[i + 1].clone());
                        i += 2;
                    }
                    other => {
                        prompt_parts.push(other);
                        i += 1;
                    }
                }
            }
            let prompt = prompt_parts.join(" ");
            match store.create_with_routing(&subargs[1], &subargs[2], &prompt, model, base_url) {
                Ok(j) => {
                    println!("created {} ({})", j.id, j.schedule);
                    0
                }
                Err(e) => {
                    eprintln!("ariadne cron add: {e}");
                    1
                }
            }
        }
        "pause" => {
            let Some(id) = subargs.get(1) else {
                eprintln!("usage: ariadne cron pause <id> [reason]");
                return 2;
            };
            let reason = if subargs.len() > 2 {
                Some(subargs[2..].join(" "))
            } else {
                None
            };
            match store.pause(id, reason) {
                Ok(Some(j)) => {
                    println!("paused {}", j.id);
                    0
                }
                Ok(None) => {
                    eprintln!("ariadne cron pause: not found '{id}'");
                    1
                }
                Err(e) => {
                    eprintln!("ariadne cron pause: {e}");
                    1
                }
            }
        }
        "resume" => {
            let Some(id) = subargs.get(1) else {
                eprintln!("usage: ariadne cron resume <id>");
                return 2;
            };
            match store.resume(id) {
                Ok(Some(j)) => {
                    println!("resumed {}", j.id);
                    0
                }
                Ok(None) => {
                    eprintln!("ariadne cron resume: not found '{id}'");
                    1
                }
                Err(e) => {
                    eprintln!("ariadne cron resume: {e}");
                    1
                }
            }
        }
        "remove" => {
            let Some(id) = subargs.get(1) else {
                eprintln!("usage: ariadne cron remove <id>");
                return 2;
            };
            match store.remove(id) {
                Ok(true) => {
                    println!("removed {id}");
                    0
                }
                Ok(false) => {
                    eprintln!("ariadne cron remove: not found '{id}'");
                    1
                }
                Err(e) => {
                    eprintln!("ariadne cron remove: {e}");
                    1
                }
            }
        }
        "run" => match app::run_due_cron_jobs(home, cfg) {
            Ok(n) => {
                println!("executed {n} due cron job(s)");
                0
            }
            Err(e) => {
                eprintln!("ariadne cron run: {e}");
                1
            }
        },
        other => {
            eprintln!("ariadne cron: unknown subcommand '{other}' (use: list | add | pause | resume | remove | run)");
            2
        }
    }
}

fn print_gateway(home: &AriadneHome, subargs: &[String]) -> i32 {
    let store = DeviceStore::new(home.gateway());
    let action = subargs.first().map(String::as_str).unwrap_or("devices");
    match action {
        "devices" | "list" => match store.list() {
            Ok(devices) if devices.is_empty() => {
                println!("no paired devices in {}", store.dir().display());
                0
            }
            Ok(devices) => {
                for d in devices {
                    let st = if d.revoked { "revoked" } else { "active" };
                    println!("{:<22} {:<8} {:>10}  {}", d.id, st, d.paired_unix, d.name);
                }
                0
            }
            Err(e) => {
                eprintln!("ariadne gateway devices: {e}");
                1
            }
        },
        "pair" => {
            let name = subargs[1..].join(" ");
            if name.trim().is_empty() {
                eprintln!("usage: ariadne gateway pair <name>");
                return 2;
            }
            match store.pair(&name) {
                Ok((dev, token)) => {
                    println!("paired {} ({})", dev.id, dev.name);
                    println!("token (shown once): {token}");
                    0
                }
                Err(e) => {
                    eprintln!("ariadne gateway pair: {e}");
                    1
                }
            }
        }
        "revoke" => {
            let Some(id) = subargs.get(1) else {
                eprintln!("usage: ariadne gateway revoke <id>");
                return 2;
            };
            match store.revoke(id) {
                Ok(Some(dev)) => {
                    println!("revoked {} ({})", dev.id, dev.name);
                    0
                }
                Ok(None) => {
                    eprintln!("ariadne gateway revoke: not found '{id}'");
                    1
                }
                Err(e) => {
                    eprintln!("ariadne gateway revoke: {e}");
                    1
                }
            }
        }
        other => {
            eprintln!("ariadne gateway: unknown subcommand '{other}' (use: devices | pair | revoke)");
            2
        }
    }
}

fn run_init(home: &AriadneHome, force: bool) -> i32 {
    if let Err(e) = std::fs::create_dir_all(home.root()) {
        eprintln!("ariadne init: failed creating {}: {e}", home.root().display());
        return 1;
    }
    let cfg_path = home.config_file();
    if cfg_path.exists() && !force {
        println!("config exists (use --force to overwrite): {}", cfg_path.display());
    } else {
        let starter = include_str!("../../../examples/config.yaml");
        if let Err(e) = std::fs::write(&cfg_path, starter) {
            eprintln!("ariadne init: failed writing {}: {e}", cfg_path.display());
            return 1;
        }
        println!("wrote {}", cfg_path.display());
    }

    let skill_dir = home.skills().join("ariadne-ops");
    let skill_path = skill_dir.join("SKILL.md");
    if skill_path.exists() && !force {
        println!("starter skill exists: {}", skill_path.display());
    } else {
        if let Err(e) = std::fs::create_dir_all(&skill_dir) {
            eprintln!("ariadne init: failed creating {}: {e}", skill_dir.display());
            return 1;
        }
        let body = "\
---\n\
name: ariadne-ops\n\
description: Diagnose Ariadne pods (LLM, MazeMaker, desktopd) and local stores\n\
tags: [ops, doctor, health, pods]\n\
triggers: [doctor, health, pods]\n\
---\n\
Use `run_terminal` with `ariadne doctor` to probe live pod latencies and inspect local store counts.\n";
        if let Err(e) = std::fs::write(&skill_path, body) {
            eprintln!("ariadne init: failed writing {}: {e}", skill_path.display());
            return 1;
        }
        println!("wrote {}", skill_path.display());
    }
    println!();
    println!("Next steps:");
    println!("  1. Edit {} — set model.base_url and model.name", cfg_path.display());
    println!("     for your inference endpoint (copy-paste configs: docs/SETUP.md).");
    println!("     No MazeMaker? Set memory.mazemaker_url to \"\" for standalone mode.");
    println!("  2. ariadne doctor   # verify the endpoint answers and the model exists");
    println!("  3. ariadne          # launch the TUI (or: ariadne web)");
    0
}

fn print_logs(home: &AriadneHome, max_lines: usize) -> i32 {
    let lb = Logbook::default_at(&home.logs());
    let lines = lb.tail(max_lines);
    if lines.is_empty() {
        println!("no log entries at {}", lb.path().display());
        return 0;
    }
    for line in lines {
        println!("{line}");
    }
    0
}

/// Strip credentials/query/fragment from a URL before printing it (issue #76):
/// doctor output gets pasted into bug reports, so it must never carry a key
/// that a user embedded in `model.base_url` or `memory.mazemaker_url`.
fn redact_url_for_display(url: &str) -> String {
    let trimmed = url.trim();
    let no_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    let no_query = no_fragment.split('?').next().unwrap_or(no_fragment);
    if let Some(scheme_end) = no_query.find("://") {
        let rest = &no_query[scheme_end + 3..];
        let authority_end = rest.find('/').unwrap_or(rest.len());
        if let Some(at) = rest[..authority_end].rfind('@') {
            return format!("{}://{}", &no_query[..scheme_end], &rest[at + 1..]);
        }
    }
    no_query.to_owned()
}

/// Turn the `/models` probe result into doctor lines a new user can act on
/// (issue #76): what was contacted (redacted), what happened, and the exact
/// config key/flag to change. Returns `(lines, llm_ok)`; `llm_ok` drives the
/// doctor exit code. A model-name mismatch is a warning, not a failure —
/// some endpoints accept aliases their `/models` list does not show.
fn llm_doctor_lines(
    result: &Result<Vec<String>, String>,
    base_url: &str,
    model: &str,
    has_key: bool,
    elapsed_ms: u128,
) -> (Vec<String>, bool) {
    let shown = redact_url_for_display(base_url);
    let trimmed = base_url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return (
            vec![
                format!("  llm       ERROR model.base_url '{shown}' is not an http(s) URL"),
                "            fix: set model.base_url to your endpoint including /v1,".to_owned(),
                "            e.g. \"http://127.0.0.1:8080/v1\" (or pass --base-url; see docs/SETUP.md)".to_owned(),
            ],
            false,
        );
    }
    match result {
        Ok(models) if models.iter().any(|m| m == model) => (
            vec![format!(
                "  llm       ok in {elapsed_ms}ms ({shown}/models) — model '{model}' available"
            )],
            true,
        ),
        Ok(models) if models.is_empty() => (
            vec![
                format!("  llm       WARNING in {elapsed_ms}ms ({shown}/models) — endpoint answered but listed no models"),
                "            fix: check model.base_url ends in /v1 and a model is loaded;".to_owned(),
                format!("            configured model.name is '{model}' (override with --model)"),
            ],
            true,
        ),
        Ok(models) => {
            let sample: Vec<&str> = models.iter().take(5).map(String::as_str).collect();
            (
                vec![
                    format!("  llm       WARNING in {elapsed_ms}ms ({shown}/models) — model '{model}' not in endpoint list"),
                    format!("            endpoint offers: {}", sample.join(", ")),
                    "            fix: set model.name to one of those (or --model NAME);".to_owned(),
                    "            ignore this if your endpoint accepts aliases it does not list".to_owned(),
                ],
                true,
            )
        }
        Err(e) if e == "HTTP 401" || e == "HTTP 403" => (
            vec![
                format!("  llm       ERROR {e} in {elapsed_ms}ms ({shown}/models) — endpoint requires a valid API key"),
                if has_key {
                    "            fix: the configured key was rejected — check model.api_key".to_owned()
                } else {
                    "            fix: no API key is configured — set model.api_key".to_owned()
                },
                "            (or DD_API_KEY / --api-key) to a key for this endpoint".to_owned(),
            ],
            false,
        ),
        Err(e) if e == "HTTP 404" => (
            vec![
                format!("  llm       ERROR {e} in {elapsed_ms}ms ({shown}/models) — no /models route there"),
                "            fix: model.base_url probably misses the /v1 suffix or the port".to_owned(),
                "            is wrong, e.g. \"http://127.0.0.1:8080/v1\" (docs/SETUP.md)".to_owned(),
            ],
            false,
        ),
        Err(e) if e.starts_with("HTTP ") => (
            vec![
                format!("  llm       ERROR {e} in {elapsed_ms}ms ({shown}/models)"),
                "            fix: the endpoint answered with an error — check its logs,".to_owned(),
                "            then model.base_url / model.name in config.yaml".to_owned(),
            ],
            false,
        ),
        Err(e) => (
            vec![
                format!("  llm       ERROR in {elapsed_ms}ms ({shown}/models): {e}"),
                "            fix: is your inference server running and listening there?".to_owned(),
                "            Check model.base_url (host, port, /v1 suffix) in config.yaml,".to_owned(),
                "            or pass --base-url URL. Copy-paste configs: docs/SETUP.md".to_owned(),
            ],
            false,
        ),
    }
}

fn run_doctor(home: &AriadneHome, cfg: &Config) -> i32 {
    use std::time::{Duration, Instant};

    println!("ariadne doctor — v{VERSION} ({}/{})", std::env::consts::OS, std::env::consts::ARCH);
    let config_exists = home.config_file().is_file();
    println!(
        "  home      {} (config: {})",
        home.root().display(),
        if config_exists { "loaded" } else { "defaults" }
    );
    if !config_exists {
        println!("  config    not found — using built-in defaults (limbo on 127.0.0.1:8080)");
        println!("            fix: run 'ariadne init' to scaffold config.yaml, then edit");
        println!("            model.base_url / model.name for your endpoint (docs/SETUP.md)");
    }

    // 1. LLM endpoint probe: /models doubles as the wrong-model check (#76).
    let t0 = Instant::now();
    let probe = fetch_models_list(&cfg.model.base_url, &cfg.model.api_key, Duration::from_secs(3));
    let (llm_lines, llm_ok) = llm_doctor_lines(
        &probe,
        &cfg.model.base_url,
        &cfg.model.name,
        !cfg.model.api_key.trim().is_empty(),
        t0.elapsed().as_millis(),
    );
    for line in llm_lines {
        println!("{line}");
    }

    // 2. MazeMaker probe (optional: offline is guidance, not a doctor failure)
    if cfg.memory.mazemaker_url.trim().is_empty() {
        println!("  mazemaker disabled (standalone mode — this is fine)");
    } else {
        let tm = Instant::now();
        let ok = MazeClient::new(&cfg.memory.mazemaker_url)
            .map(|c| c.probe())
            .unwrap_or(false);
        println!(
            "  mazemaker {} in {}ms ({})",
            if ok { "ok" } else { "offline" },
            tm.elapsed().as_millis(),
            redact_url_for_display(&cfg.memory.mazemaker_url)
        );
        if !ok {
            println!("            fix: start MazeMaker, or clear memory.mazemaker_url in");
            println!("            config.yaml to run standalone without memory probing");
        }
    }

    // 3. desktopd probe
    if !cfg.desktop.enabled {
        println!("  desktopd  disabled");
    } else if let Err(e) = cfg.desktop.validate() {
        println!("  desktopd  invalid config: {e}");
    } else if let Some(client) = app::make_desktop_client(cfg) {
        let td = Instant::now();
        match client.call("health", json!({})) {
            Ok((resp, _)) if resp.ok => println!(
                "  desktopd  {} in {}ms",
                resp.data.get("health").and_then(|v| v.as_str()).unwrap_or("ok"),
                td.elapsed().as_millis()
            ),
            Ok((resp, _)) => println!("  desktopd  error {:?} in {}ms", resp.error, td.elapsed().as_millis()),
            Err(e) => println!("  desktopd  error {:?}: {} ({}ms)", e.code, e.message, td.elapsed().as_millis()),
        }
    } else {
        println!("  desktopd  enabled but no transport configured for this OS");
    }

    // 4. Local stores
    let skills = Catalogue::load_dir(&home.skills()).len();
    let cron_n = JobStore::new(home.cron()).list(true).map(|v| v.len()).unwrap_or(0);
    let devs = DeviceStore::new(home.gateway()).list().unwrap_or_default();
    let active_devs = devs.iter().filter(|d| !d.revoked).count();
    let revoked_devs = devs.len() - active_devs;
    let learn_line = match Ledger::load_readonly(&home.learn()) {
        Ok(st) => format!("{} records (torn {} B)", st.records, st.torn_bytes),
        Err(e) => format!("error: {e}"),
    };
    let log_path = Logbook::for_config(&home.logs(), &cfg.logging)
        .path()
        .to_path_buf();
    let log_bytes = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    println!("  skills    {skills}");
    println!("  cron      {cron_n} job(s)");
    println!("  gateway   {active_devs} active / {revoked_devs} revoked device(s)");
    println!("  learn     {learn_line}");
    println!("  logbook   {log_bytes} B ({})", log_path.display());
    if let Ok(text) = std::fs::read_to_string(home.config_file())
        && let Ok(unknown) = Config::unknown_top_level_keys(&text)
        && !unknown.is_empty()
    {
        println!("  config    WARNING unknown top-level key(s): {}", unknown.join(", "));
    }

    // 5. Execution fabric, sandbox profile and commit gate (issues #39/#40). The
    // gate line states the truth either way: with no configured adapters, mutating
    // nodes are NOT verified — never implied otherwise.
    let fab = &cfg.execution.fabric;
    if !fab.enabled {
        println!(
            "  fabric    disabled — exec journal inactive; run_terminal runs without kernel isolation by configuration"
        );
    } else {
        let profile = fab.process_profile.trim();
        println!(
            "  fabric    enabled (profile: {})",
            if profile.is_empty() { "full" } else { profile }
        );
        for line in ariadne_exec::sandbox_capability_summary() {
            println!("  sandbox   {line}");
        }
        let adapters = &fab.commit_gate_adapters;
        if adapters.is_empty() {
            println!(
                "  gate      no commit-gate adapters configured — mutating nodes are NOT verified (opt in via execution.fabric.commit_gate_adapters)"
            );
        } else {
            let described: Vec<String> = adapters
                .iter()
                .map(|a| {
                    let kind = a.kind.trim();
                    match kind {
                        "build" | "test" => {
                            let cmd: String = a.command.chars().take(48).collect();
                            format!("{kind}({cmd})")
                        }
                        other => format!(
                            "{other}({} path rule(s))",
                            a.must_exist.len() + a.must_not_exist.len()
                        ),
                    }
                })
                .collect();
            println!("  gate      {} adapter(s): {}", adapters.len(), described.join(", "));
        }
    }
    if llm_ok {
        println!("doctor: ok — endpoint reachable; launch with 'ariadne' (or 'ariadne web')");
        0
    } else {
        println!("doctor: problems found — see the llm line above; docs/SETUP.md §7 has the fixes");
        1
    }
}
fn print_sessions(home: &AriadneHome) -> i32 {
    let dir = home.sessions();
    let list = list_sessions(&dir);
    if list.is_empty() {
        println!("no saved sessions in {}", dir.display());
        return 0;
    }
    for s in list {
        println!("{:<24} {:>3} msgs  [{}] {}", s.id, s.message_count, s.model, s.title);
    }
    0
}

fn print_tools() {
    let mut reg = ToolRegistry::new();
    for entry in fs_tool_entries() {
        reg.register(entry);
    }
    for entry in patch_tool_entries() {
        reg.register(entry);
    }
    for entry in shell_tool_entries() {
        reg.register(entry);
    }
    for entry in vision_tool_entries() {
        reg.register(entry);
    }
    for entry in web_tool_entries() {
        reg.register(entry);
    }
    for entry in desktop_tool_entries() {
        reg.register(entry);
    }
    for entry in reg.all() {
        println!("{:<22} [{}] {}", entry.name, entry.toolset, entry.description);
    }
    println!("{:<22} [skills] Search local skills catalogue with BM25F", "skills_search");
    println!("{:<22} [skills] Read a skill SKILL.md or nested file safely", "skills_view");
    println!("{:<22} [cron] List scheduled cron jobs", "cron_list");
    println!("{:<22} [cron] Create a scheduled cron job", "cron_create");
    println!("{:<22} [cron] Pause a cron job by id", "cron_pause");
    println!("{:<22} [cron] Resume a paused cron job by id", "cron_resume");
    println!("{:<22} [cron] Delete a cron job by id", "cron_remove");
    println!("{:<22} [delegation] Run a bounded subagent on a focused subtask", "delegate_task");
    println!("{:<22} [maze] Recall relevant facts from MazeMaker (when maze:ok)", "mazemaker_recall");
    println!("{:<22} [maze] Fetch full memory bodies by id(s) (when maze:ok)", "mazemaker_get");
    println!("{:<22} [maze] Traverse related graph edges from a memory_id (when maze:ok)", "mazemaker_think");
    println!("{:<22} [maze] Browse recent memories by label prefix (when maze:ok)", "mazemaker_browse");
    println!("{:<22} [maze] Store a discrete fact in MazeMaker (when maze:ok)", "mazemaker_remember");
}

fn desktop_health(cfg: &Config) -> i32 {
    let Some(client) = app::make_desktop_client(cfg) else {
        eprintln!(
            "ariadne: desktopd uses AF_UNIX on Linux. On Windows, set desktop.tcp_addr in config.yaml to an SSH-forwarded proxy."
        );
        return 1;
    };

    match client.call("health", json!({})) {
        Ok((resp, _)) if resp.ok => {
            println!("{}", serde_json::to_string_pretty(&resp.data).unwrap_or_default());
            0
        }
        Ok((resp, _)) => {
            eprintln!("ariadne: desktopd returned error: {:?}", resp.error);
            1
        }
        Err(e) => {
            eprintln!("ariadne: desktopd {:?}: {}", e.code, e.message);
            1
        }
    }
}

fn print_provider(home: &AriadneHome, cfg: &Config, subargs: &[String]) -> i32 {
    let path = home.providers_file();
    let mut store = match ProviderStore::load_or_default(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ariadne: {e}");
            return 1;
        }
    };
    let action = subargs.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" | "ls" => {
            let def_cfg = Config::load_or_default(&home.config_file()).unwrap_or_else(|_| cfg.clone());
            let def_mark = if store.active.is_none() { "*" } else { " " };
            println!(
                "{def_mark} default   {}  model={}  (config.yaml)",
                def_cfg.model.base_url, def_cfg.model.name
            );
            for p in &store.providers {
                let mark = if store
                    .active
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(&p.name))
                {
                    "*"
                } else {
                    " "
                };
                println!(
                    "{mark} {:<9} {}  model={}  key={}",
                    p.name,
                    p.base_url,
                    if p.model.is_empty() { "-" } else { &p.model },
                    p.masked_api_key()
                );
            }
            println!("\nstore: {}", path.display());
            0
        }
        "add" => {
            if subargs.len() < 3 {
                eprintln!("usage: ariadne provider add <name> <base_url> [model] [api_key_or_$ENV]");
                return 2;
            }
            let profile = ProviderProfile {
                name: subargs[1].clone(),
                base_url: subargs[2].clone(),
                model: subargs.get(3).cloned().unwrap_or_default(),
                api_key: subargs.get(4).cloned().unwrap_or_default(),
                vision: true,
                reasoning_effort: String::new(),
                referer: String::new(),
                app_title: String::new(),
            };
            let name = profile.name.clone();
            if let Err(e) = store.upsert(profile).and_then(|()| store.save(&path)) {
                eprintln!("ariadne: {e}");
                return 1;
            }
            println!("saved provider '{}'", name.trim().to_ascii_lowercase());
            0
        }
        "use" => {
            let Some(target) = subargs.get(1) else {
                eprintln!("usage: ariadne provider use <name|default>");
                return 2;
            };
            if let Err(e) = store.set_active(Some(target)).and_then(|()| store.save(&path)) {
                eprintln!("ariadne: {e}");
                return 1;
            }
            println!(
                "active provider: {}",
                store.active.as_deref().unwrap_or("default (config.yaml)")
            );
            0
        }
        "remove" | "rm" => {
            let Some(target) = subargs.get(1) else {
                eprintln!("usage: ariadne provider remove <name>");
                return 2;
            };
            if !store.remove(target) {
                eprintln!("ariadne: unknown provider '{target}'");
                return 1;
            }
            if let Err(e) = store.save(&path) {
                eprintln!("ariadne: {e}");
                return 1;
            }
            println!("removed provider '{target}'");
            0
        }
        "presets" => {
            for p in builtin_provider_presets() {
                let key_hint = if p.api_key.is_empty() {
                    "\"\"".to_owned()
                } else {
                    p.masked_api_key()
                };
                println!(
                    "ariadne provider add {} {} \"\" {}",
                    p.name, p.base_url, key_hint
                );
            }
            0
        }
        "test" => {
            let (label, url, key) = if let Some(target) = subargs.get(1) {
                if target == "default" {
                    ("default".to_owned(), cfg.model.base_url.clone(), cfg.model.api_key.clone())
                } else if let Some(p) = store.get(target) {
                    (p.name.clone(), p.base_url.clone(), p.resolve_api_key())
                } else {
                    eprintln!("ariadne: unknown provider '{target}'");
                    return 1;
                }
            } else {
                (
                    store.active.clone().unwrap_or_else(|| "default".to_owned()),
                    cfg.model.base_url.clone(),
                    cfg.model.api_key.clone(),
                )
            };
            match fetch_models_list(&url, &key, std::time::Duration::from_secs(5)) {
                Ok(models) => {
                    println!("ok: {label} ({url}) — {} model(s)", models.len());
                    for m in models.iter().take(10) {
                        println!("  - {m}");
                    }
                    0
                }
                Err(e) => {
                    eprintln!("error: {label} ({url}): {e}");
                    1
                }
            }
        }
        other => {
            eprintln!("ariadne: unknown provider action '{other}' (list|add|use|remove|presets|test)");
            2
        }
    }
}

/// --resume ID resolution (#63): keyed/local session files first, then the local
/// harness.jsonl transcript as a resume summary — so a session killed mid-first-turn
/// (before any snapshot was written) still resumes offline instead of erroring out.
fn resume_into_session(home: &AriadneHome, id: &str) -> Session {
    match ariadne_core::resume_session(
        &home.sessions(),
        &home.logs().join("harness.jsonl"),
        id,
    ) {
        Ok(ariadne_core::ResumeOutcome::Saved { session, .. }) | Ok(ariadne_core::ResumeOutcome::HistorySummary { session }) => session,
        Err(e) => {
            eprintln!("ariadne: {e}");
            std::process::exit(1);
        }
    }
}

fn main() {
    let (ov, cmd) = parse_args();
    let home_root = ov.home.clone().unwrap_or_else(AriadneHome::default_home);
    let home = AriadneHome::new(home_root);

    let code = match cmd {
        Command::Help => {
            print_help();
            0
        }
        Command::Version => {
            println!("ariadne {VERSION}");
            0
        }
        Command::Status => {
            let cfg = load_config(&home, &ov);
            print_status(&home, &cfg);
            0
        }
        Command::Init { force } => run_init(&home, force),
        Command::Doctor => {
            let cfg = load_config(&home, &ov);
            run_doctor(&home, &cfg)
        }
        Command::Logs(n) => print_logs(&home, n),
        Command::Tools => {
            print_tools();
            0
        }
        Command::Learn(ref subargs) => print_learn(&home, subargs),
        Command::Skills(ref subargs) => print_skills(&home, subargs),
        Command::Cron(ref subargs) => {
            let cfg = load_config(&home, &ov);
            print_cron(&home, &cfg, subargs)
        }
        Command::Gateway(ref subargs) => print_gateway(&home, subargs),
        Command::Provider(ref subargs) => {
            let cfg = load_config(&home, &ov);
            print_provider(&home, &cfg, subargs)
        }
        Command::Limbo(ref subargs) => ariadne_limbo::run_limbo(subargs, home.root()),
        Command::StackManifest(ref subargs) => ariadne_limbo::manifest::cmd_stack_manifest(subargs, home.root()),
        Command::Lab(ref subargs) => ariadne_lab::run_lab(subargs, home.root()),
        Command::Sessions => print_sessions(&home),
        Command::DesktopHealth => {
            let cfg = load_config(&home, &ov);
            desktop_health(&cfg)
        }
        Command::Ask(prompt) => {
            let cfg = load_config(&home, &ov);
            headless::run_headless(&home, &cfg, &prompt)
        }
        Command::Serve(addr) => {
            let cfg = load_config(&home, &ov);
            let key = ov.serve_key.as_deref().unwrap_or("");
            serve::run_serve(&home, &cfg, &addr, key, ov.open, false)
        }
        Command::Web(target) => {
            let cfg = load_config(&home, &ov);
            let key = ov.serve_key.as_deref().unwrap_or("");
            let addr = serve::resolve_web_bind(target.as_deref());
            serve::run_serve(&home, &cfg, &addr, key, true, true)
        }
        Command::Tui => {
            let cfg = load_config(&home, &ov);
            let resumed = ov.resume.as_deref().map(|id| resume_into_session(&home, id));
            tui::run_tui(&home, &cfg, resumed, ov.confirm)
        }
        Command::Default => {
            let cfg = load_config(&home, &ov);
            if !io::stdin().is_terminal() && ov.resume.is_none() {
                let mut prompt = String::new();
                if let Err(e) = io::stdin().read_to_string(&mut prompt) {
                    eprintln!("ariadne: failed reading stdin: {e}");
                    1
                } else if prompt.trim().is_empty() {
                    print_help();
                    0
                } else {
                    headless::run_headless(&home, &cfg, prompt.trim())
                }
            } else {
                let resumed = ov.resume.as_deref().map(|id| resume_into_session(&home, id));
                tui::run_tui(&home, &cfg, resumed, ov.confirm)
            }
        }
    };

    if code != 0 {
        std::process::exit(code);
    }
}

#[cfg(test)]
mod doctor_guidance_tests {
    use super::{llm_doctor_lines, redact_url_for_display};

    #[test]
    fn redact_url_strips_credentials_and_query() {
        assert_eq!(
            redact_url_for_display("http://user:secret@127.0.0.1:8080/v1?key=abc#frag"),
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            redact_url_for_display("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/v1"
        );
    }

    #[test]
    fn doctor_llm_ok_when_model_listed() {
        let (lines, ok) = llm_doctor_lines(
            &Ok(vec!["qwen".to_owned()]),
            "http://127.0.0.1:8080/v1",
            "qwen",
            false,
            12,
        );
        assert!(ok);
        assert!(lines[0].contains("ok"), "{lines:?}");
    }

    #[test]
    fn doctor_llm_warns_on_wrong_model_with_alternatives() {
        let (lines, ok) = llm_doctor_lines(
            &Ok(vec!["llama3".to_owned(), "mistral".to_owned()]),
            "http://127.0.0.1:11434/v1",
            "qwen",
            false,
            9,
        );
        assert!(ok, "alias-accepting endpoints must not fail doctor");
        let joined = lines.join("\n");
        assert!(joined.contains("WARNING"), "{joined}");
        assert!(joined.contains("llama3"), "{joined}");
        assert!(joined.contains("model.name"), "{joined}");
    }

    #[test]
    fn doctor_llm_401_points_at_api_key() {
        let (lines, ok) = llm_doctor_lines(
            &Err("HTTP 401".to_owned()),
            "https://api.openai.com/v1",
            "gpt-4.1",
            false,
            30,
        );
        assert!(!ok);
        let joined = lines.join("\n");
        assert!(joined.contains("no API key is configured"), "{joined}");
        assert!(joined.contains("DD_API_KEY"), "{joined}");
    }

    #[test]
    fn doctor_llm_unreachable_names_endpoint_and_fix() {
        let (lines, ok) = llm_doctor_lines(
            &Err("error sending request".to_owned()),
            "http://127.0.0.1:8080/v1",
            "qwen",
            false,
            3000,
        );
        assert!(!ok);
        let joined = lines.join("\n");
        assert!(joined.contains("127.0.0.1:8080"), "{joined}");
        assert!(joined.contains("model.base_url"), "{joined}");
        assert!(joined.contains("docs/SETUP.md"), "{joined}");
    }

    #[test]
    fn doctor_llm_rejects_non_http_base_url() {
        let (lines, ok) = llm_doctor_lines(
            &Err("builder error".to_owned()),
            "127.0.0.1:8080/v1",
            "qwen",
            false,
            0,
        );
        assert!(!ok);
        assert!(lines.join("\n").contains("not an http(s) URL"), "{lines:?}");
    }
}
