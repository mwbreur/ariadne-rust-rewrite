use std::path::PathBuf;
use std::time::Duration;

use ariadne_core::{AriadneHome, Config};
use ariadne_desktop::{
    DesktopClient, MAX_BINARY_BYTES, MAX_METADATA_BYTES, PROTOCOL_VERSION, TcpProxyClient,
    default_socket_path,
};
use ariadne_tools::{ToolRegistry, desktop_tool_entries, fs_tool_entries, shell_tool_entries};
use serde_json::json;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_help() {
    println!(
        "ariadne {VERSION} — Rust rewrite (Windows & Linux, TUI-first)\n\
         \n\
         USAGE:\n\
         \tariadne [--home PATH] [COMMAND]\n\
         \n\
         COMMANDS:\n\
         \tstatus          Show resolved runtime home, config, and pod defaults\n\
         \ttools           List registered tool schemas (fs, shell, desktop v{PROTOCOL_VERSION})\n\
         \tdesktop-health  Ping the configured desktopd pod (Unix socket or tcp_addr)\n\
         \thelp            Show this help message\n\
         \n\
         FLAGS:\n\
         \t--home PATH     Override Ariadne home directory (default: DD_HOME or ~/ariadne)\n\
         \t-h, --help      Show help\n\
         \t-V, --version   Show version"
    );
}

fn parse_args() -> (AriadneHome, Option<String>) {
    let mut args = std::env::args().skip(1);
    let mut home_path: Option<PathBuf> = None;
    let mut cmd: Option<String> = None;

    while let Some(arg) = args.next() {
        if arg == "--home" {
            let val = args.next().unwrap_or_else(|| {
                eprintln!("ariadne: --home requires a path");
                std::process::exit(2);
            });
            home_path = Some(PathBuf::from(val));
        } else if cmd.is_none() {
            cmd = Some(arg);
        } else {
            eprintln!("ariadne: unexpected argument '{arg}' (run with --help)");
            std::process::exit(2);
        }
    }

    let root = home_path.unwrap_or_else(AriadneHome::default_home);
    (AriadneHome::new(root), cmd)
}

fn load_config(home: &AriadneHome) -> Config {
    match Config::load_or_default(&home.config_file()) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("ariadne: {e}");
            std::process::exit(1);
        }
    }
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
    println!("ariadne {VERSION} ({os}/{arch})");
    println!("home:           {}", home.root().display());
    println!(
        "config:         {} ({})",
        home.config_file().display(),
        if cfg_exists { "loaded" } else { "defaults" }
    );
    println!("model:          {} @ {}", cfg.model.name, cfg.model.base_url);
    println!("desktop:        enabled={} sock={sock}", cfg.desktop.enabled);
    if !cfg.desktop.tcp_addr.is_empty() {
        println!("desktop_tcp:    {}", cfg.desktop.tcp_addr);
    }
    println!(
        "desktop_proto:  v{PROTOCOL_VERSION} (meta cap {} B, bin cap {} B)",
        MAX_METADATA_BYTES, MAX_BINARY_BYTES
    );
    println!(
        "learn:          enabled={} shared={}",
        cfg.learn.enabled, cfg.learn.shared
    );
}

fn print_tools() {
    let mut reg = ToolRegistry::new();
    for entry in fs_tool_entries() {
        reg.register(entry);
    }
    for entry in shell_tool_entries() {
        reg.register(entry);
    }
    for entry in desktop_tool_entries() {
        reg.register(entry);
    }
    for entry in reg.all() {
        println!("{:<22} [{}] {}", entry.name, entry.toolset, entry.description);
    }
}

fn desktop_health(cfg: &Config) -> i32 {
    let timeout = Duration::from_millis(cfg.desktop.timeout_ms.max(500));
    let res = if !cfg.desktop.tcp_addr.is_empty() {
        TcpProxyClient::new(cfg.desktop.tcp_addr.clone(), timeout).call("health", json!({}))
    } else {
        #[cfg(unix)]
        {
            let path = if cfg.desktop.socket_path.is_empty() {
                default_socket_path()
            } else {
                PathBuf::from(&cfg.desktop.socket_path)
            };
            ariadne_desktop::UnixSocketClient::new(path, timeout).call("health", json!({}))
        }
        #[cfg(not(unix))]
        {
            eprintln!(
                "ariadne: desktopd uses AF_UNIX on Linux. On Windows, set desktop.tcp_addr in config.yaml to an SSH-forwarded proxy."
            );
            return 1;
        }
    };

    match res {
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
    let (home, cmd) = parse_args();
    match cmd.as_deref() {
        None | Some("-h") | Some("--help") | Some("help") => print_help(),
        Some("-V") | Some("--version") | Some("version") => {
            println!("ariadne {VERSION}");
        }
        Some("status") => {
            let cfg = load_config(&home);
            print_status(&home, &cfg);
        }
        Some("tools") => print_tools(),
        Some("desktop-health") => {
            let cfg = load_config(&home);
            std::process::exit(desktop_health(&cfg));
        }
        Some(other) => {
            eprintln!("ariadne: unknown command '{other}' (run with --help)");
            std::process::exit(2);
        }
    }
}
