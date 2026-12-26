//! Headless / one-shot runner (`ariadne ask "..."` or piped stdin).

use std::io::{self, Write};

use ariadne_agent::{AgentEvent, RunOutcome};
use ariadne_core::{AriadneHome, Config};

use crate::app::build_agent;

pub fn run_headless(home: &AriadneHome, cfg: &Config, prompt: &str) -> i32 {
    let (mut agent, _info) = match build_agent(home, cfg) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ariadne: {e}");
            return 1;
        }
    };

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut wrote_content = false;

    let outcome = agent.run(prompt, &mut |ev| match ev {
        AgentEvent::Content(chunk) => {
            let _ = write!(stdout, "{chunk}");
            let _ = stdout.flush();
            wrote_content = true;
        }
        AgentEvent::Reasoning(_) => {}
        AgentEvent::TurnStarted { .. } => {}
        AgentEvent::ToolCallStarted { name } => {
            if wrote_content {
                let _ = writeln!(stdout);
                wrote_content = false;
            }
            let _ = writeln!(stderr, "[tool] calling {name}...");
        }
        AgentEvent::ToolCall { name, arguments, .. } => {
            let preview: String = arguments.chars().take(160).collect();
            let _ = writeln!(stderr, "[tool] {name} {preview}");
        }
        AgentEvent::ToolResult { name, ok, output, .. } => {
            let tag = if ok { "ok" } else { "err" };
            let preview: String = output.chars().take(200).collect();
            let _ = writeln!(stderr, "[tool:{tag}] {name}: {preview}");
        }
        AgentEvent::Retry { attempt, wait_ms, reason } => {
            let _ = writeln!(stderr, "[retry #{attempt} in {wait_ms}ms] {reason}");
        }
        AgentEvent::MemoryRecalled { chars } => {
            let _ = writeln!(stderr, "[maze] recalled {chars} chars");
        }
        AgentEvent::WindowAdjusted { window } => {
            let _ = writeln!(stderr, "[tape] adjusted to fit window={window}");
        }
        AgentEvent::Finished { .. } => {
            if wrote_content {
                let _ = writeln!(stdout);
                wrote_content = false;
            }
        }
        AgentEvent::Interrupted => {
            let _ = writeln!(stderr, "[interrupted]");
        }
        AgentEvent::Error(msg) => {
            let _ = writeln!(stderr, "[error] {msg}");
        }
    });

    match outcome {
        RunOutcome::Finished => 0,
        RunOutcome::Interrupted => 130,
        RunOutcome::MaxIterations | RunOutcome::Failed => 1,
    }
}
