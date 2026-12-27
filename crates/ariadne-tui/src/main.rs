mod app;
mod headless;
mod markdown;
mod serve;
mod tui;

use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;

use ariadne_core::{AriadneHome, Config, list_sessions, load_session};
use ariadne_cron::JobStore;
use ariadne_desktop::{MAX_BINARY_BYTES, MAX_METADATA_BYTES, PROTOCOL_VERSION, default_socket_path};
use ariadne_gateway::DeviceStore;
use ariadne_know::Catalogue;
use ariadne_learn::Ledger;
use ariadne_tools::{
    ToolRegistry, desktop_tool_entries, fs_tool_entries, patch_tool_entries, shell_tool_entries,
    vision_tool_entries, web_tool_entries,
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
}

enum Command {
    Help,
    Version,
    Default,
    Tui,
    Ask(String),
    Serve(String),
    Status,
    Tools,
    Learn(Vec<String>),
    Skills(Vec<String>),
    Cron(Vec<String>),
    Gateway(Vec<String>),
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
         \task <PROMPT>    Run one turn headlessly (streams to stdout)\n\
         \t-p <PROMPT>     Alias for `ask`\n\
         \tstatus          Show resolved runtime home, config, and pod defaults\n\
         \ttools           List registered tool schemas (fs, shell, vision, web, skills, cron, maze, desktop v{PROTOCOL_VERSION})\n\
         \tlearn [...]     status | compact\n\
         \tskills [...]    list | search <query> | view <name> [file]\n\
         \tcron [...]      list | add <name> <schedule> <prompt> | pause <id> | resume <id> | remove <id> | run\n\
         \tgateway [...]   devices | pair <name> | revoke <id>\n\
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
         \t--serve-key KEY   Optional Bearer token required by --serve\n\
         \t--desktop         Enable desktopd tools (requires READY health check)\n\
         \t--read-only       Disable mutating tools (fs/shell/cron/maze/desktop)\n\
         \t--no-vision       Disable image parts on the wire\n\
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
            "--desktop" => ov.desktop = true,
            "--read-only" => ov.read_only = true,
            "--no-vision" => ov.no_vision = true,
            "-h" | "--help" | "help" => return (ov, Command::Help),
            "-V" | "--version" | "version" => return (ov, Command::Version),
            "tui" if cmd.is_none() => cmd = Some(Command::Tui),
            "status" if cmd.is_none() => cmd = Some(Command::Status),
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

fn load_config(home: &AriadneHome, ov: &CliOverrides) -> Config {
    let mut cfg = match Config::load_or_default(&home.config_file()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ariadne: {e}");
            std::process::exit(1);
        }
    };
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
        "status" => match Ledger::load_readonly(&dir) {
            Ok(st) => {
                let pct = st
                    .tool_success_pct()
                    .map(|p| format!("{p}%"))
                    .unwrap_or_else(|| "n/a".to_owned());
                println!("learn dir:   {}", dir.display());
                println!("records:     {} (torn {} B)", st.records, st.torn_bytes);
                println!("turns:       {}/{} ok", st.turns_ok, st.turns);
                println!("tool calls:  {}/{} ok ({pct})", st.tool_ok, st.tool_calls);
                println!("pins:        {}", st.pins);
                if !st.by_tool.is_empty() {
                    println!("by tool:");
                    for (name, ts) in &st.by_tool {
                        let avg = if ts.calls > 0 { ts.total_ms / ts.calls } else { 0 };
                        println!("  {:<22} {}/{} ok (avg {avg}ms)", name, ts.ok, ts.calls);
                    }
                }
                0
            }
            Err(e) => {
                eprintln!("ariadne learn: {e}");
                1
            }
        },
        other => {
            eprintln!("ariadne learn: unknown subcommand '{other}' (use: status | compact)");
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
        other => {
            eprintln!("ariadne skills: unknown subcommand '{other}' (use: list | search | view)");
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
                eprintln!("usage: ariadne cron add <name> <schedule> <prompt...>");
                return 2;
            }
            let prompt = subargs[3..].join(" ");
            match store.create(&subargs[1], &subargs[2], &prompt) {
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
    println!("{:<22} [{}] Search local skills catalogue with BM25F", "skills_search", "skills");
    println!("{:<22} [{}] Read a skill SKILL.md or nested file safely", "skills_view", "skills");
    println!("{:<22} [{}] List scheduled cron jobs", "cron_list", "cron");
    println!("{:<22} [{}] Create a scheduled cron job", "cron_create", "cron");
    println!("{:<22} [{}] Pause a cron job by id", "cron_pause", "cron");
    println!("{:<22} [{}] Resume a paused cron job by id", "cron_resume", "cron");
    println!("{:<22} [{}] Delete a cron job by id", "cron_remove", "cron");
    println!("{:<22} [{}] Run a bounded subagent on a focused subtask", "delegate_task", "delegation");
    println!("{:<22} [{}] Recall relevant facts from MazeMaker (when maze:ok)", "mazemaker_recall", "maze");
    println!("{:<22} [{}] Store a discrete fact in MazeMaker (when maze:ok)", "mazemaker_remember", "maze");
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
            serve::run_serve(&home, &cfg, &addr, key)
        }
        Command::Tui => {
            let cfg = load_config(&home, &ov);
            let resumed = ov.resume.as_deref().map(|id| match load_session(&home.sessions(), id) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("ariadne: {e}");
                    std::process::exit(1);
                }
            });
            tui::run_tui(&home, &cfg, resumed)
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
                let resumed = ov.resume.as_deref().map(|id| match load_session(&home.sessions(), id) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("ariadne: {e}");
                        std::process::exit(1);
                    }
                });
                tui::run_tui(&home, &cfg, resumed)
            }
        }
    };

    if code != 0 {
        std::process::exit(code);
    }
}
