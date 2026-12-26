use ariadne_core::AriadneHome;
use ariadne_desktop::{MAX_BINARY_BYTES, MAX_METADATA_BYTES, PROTOCOL_VERSION, default_socket_path};
use ariadne_tools::{ToolRegistry, desktop_tool_entries};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_help() {
    println!(
        "ariadne {VERSION} — Rust rewrite (Windows & Linux, TUI-first)\n\
         \n\
         USAGE:\n\
         \tariadne [COMMAND]\n\
         \n\
         COMMANDS:\n\
         \tstatus      Show resolved runtime home and pod connection defaults\n\
         \ttools       List registered tool schemas (desktop_* v{PROTOCOL_VERSION})\n\
         \thelp        Show this help message\n\
         \n\
         FLAGS:\n\
         \t-h, --help      Show help\n\
         \t-V, --version   Show version"
    );
}

fn print_status() {
    let home = AriadneHome::new(AriadneHome::default_home());
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    println!("ariadne {VERSION} ({os}/{arch})");
    println!("home:           {}", home.root().display());
    println!("config:         {}", home.config_file().display());
    println!("desktop_sock:   {}", default_socket_path().display());
    println!(
        "desktop_proto:  v{PROTOCOL_VERSION} (meta cap {} B, bin cap {} B)",
        MAX_METADATA_BYTES, MAX_BINARY_BYTES
    );
}

fn print_tools() {
    let mut reg = ToolRegistry::new();
    for entry in desktop_tool_entries() {
        reg.register(entry);
    }
    for entry in reg.all() {
        println!("{:<22} [{}] {}", entry.name, entry.toolset, entry.description);
    }
}

fn main() {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        None | Some("-h") | Some("--help") | Some("help") => print_help(),
        Some("-V") | Some("--version") | Some("version") => {
            println!("ariadne {VERSION}");
        }
        Some("status") => print_status(),
        Some("tools") => print_tools(),
        Some(other) => {
            eprintln!("ariadne: unknown command '{other}' (run with --help)");
            std::process::exit(2);
        }
    }
}
