//! PLACEHOLDER — Stack + commands; replaced by the full port during integration.
//! Signatures here are the crate's contract.
use std::path::{Path, PathBuf};

use crate::spawn::Launch;
use crate::stack_conf::{load_conf, Paths, StackConf};

pub const SERVERS: [&str; 3] = ["main", "aux", "vis"];
pub const PROFILES: [&str; 4] = ["dense", "a3b", "strata", "limbo"];

pub fn is_profile(s: &str) -> bool {
    PROFILES.contains(&s)
}

/// The C++ Out: quiet suppresses everything; colour codes only when asked.
#[derive(Debug, Clone)]
pub struct Out {
    pub quiet: bool,
    pub color: bool,
}

impl Out {
    pub fn ok(&self, t: &str, d: &str) {
        if !self.quiet {
            println!("  ✓ {t}{}", if d.is_empty() { String::new() } else { format!(" {d}") });
        }
    }
    pub fn warn(&self, t: &str, d: &str) {
        if !self.quiet {
            println!("  ⚠ {t}{}", if d.is_empty() { String::new() } else { format!(" {d}") });
        }
    }
    pub fn bad(&self, t: &str, d: &str) {
        if !self.quiet {
            println!("  ✗ {t}{}", if d.is_empty() { String::new() } else { format!(" {d}") });
        }
    }
    pub fn dim(&self, t: &str) {
        if !self.quiet {
            println!("  · {t}");
        }
    }
    pub fn note(&self, t: &str) {
        if !self.quiet {
            println!("    {t}");
        }
    }
    pub fn section(&self, t: &str) {
        if !self.quiet {
            println!("\n◆ {t}");
        }
    }
    pub fn line(&self, t: &str) {
        if !self.quiet {
            println!("{t}");
        }
    }
}

pub struct Stack {
    pub paths: Paths,
    pub out: Out,
}

impl Stack {
    pub fn new(home: &Path) -> Self {
        Stack { paths: Paths::new(home), out: Out { quiet: false, color: false } }
    }
    pub fn conf(&self, create: bool, announce: bool) -> StackConf {
        let (c, note) = load_conf(&self.paths, create);
        if announce {
            if let Some(n) = note {
                self.out.dim(&n);
            }
        }
        c
    }
    pub fn pid_file(&self, name: &str) -> PathBuf {
        self.paths.run().join(format!("{name}.pid"))
    }
    pub fn log_file(&self, name: &str) -> PathBuf {
        self.paths.logs().join(format!("{name}.log"))
    }
    pub fn pid_of(&self, name: &str) -> i32 {
        0
    }
    pub fn state_of(&self, name: &str) -> String {
        "stopped".to_string()
    }
    pub fn start_one(&self, name: &str, l: &Launch) -> bool {
        let _ = (name, l);
        false
    }
    pub fn wait_ready(&self, name: &str, host: &str, port: i32, seconds: i64) -> bool {
        let _ = (name, host, port, seconds);
        false
    }
    pub fn stop_one(&self, name: &str, grace_s: f64) {
        let _ = (name, grace_s);
    }
    pub fn running_profile(&self) -> String {
        String::new()
    }
    pub fn default_profile(&self, c: &StackConf) -> String {
        let s = c.str("MAIN_PROFILE", "dense");
        if is_profile(&s) {
            s
        } else {
            "dense".to_string()
        }
    }
    pub fn strata_config(&self, c: &StackConf) -> String {
        let _ = c;
        String::new()
    }
    pub fn a3b_repo_file(&self, c: &StackConf) -> (String, String) {
        let _ = c;
        (String::new(), String::new())
    }
    pub fn profile_model(&self, c: &StackConf, profile: &str) -> (String, String) {
        let _ = (c, profile);
        (String::new(), String::new())
    }
    pub fn mmproj(&self, c: &StackConf) -> String {
        let _ = c;
        String::new()
    }
    pub fn main_argv(&self, c: &StackConf, model: &str) -> Vec<String> {
        let _ = (c, model);
        Vec::new()
    }
    pub fn a3b_argv(&self, c: &StackConf, model: &str) -> Vec<String> {
        let _ = (c, model);
        Vec::new()
    }
    pub fn strata_argv(&self, c: &StackConf, cfg: &str) -> Vec<String> {
        let _ = (c, cfg);
        Vec::new()
    }
    pub fn limbo_argv(&self, c: &StackConf, model: &str) -> Vec<String> {
        let _ = (c, model);
        Vec::new()
    }
    pub fn main_launch(&self, c: &StackConf, profile: &str) -> Launch {
        let _ = (c, profile);
        Launch::default()
    }
    pub fn fetch(&self, repo: &str, file: &str, label: &str) -> bool {
        let _ = (repo, file, label);
        false
    }
}

pub fn shell_quote(s: &str) -> String {
    format!("'{s}'")
}
pub fn format_command(l: &Launch) -> String {
    let _ = l;
    String::new()
}

pub fn cmd_status(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_report(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_setup(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_start(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_stop(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_restart(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_pause(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_resume(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_logs(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_conf(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_command(a: &crate::Args) -> i32 {
    let _ = a;
    2
}
pub fn cmd_watch(a: &crate::Args) -> i32 {
    let _ = a;
    2
}