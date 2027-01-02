//! Headless / one-shot runner (`ariadne ask "..."` or piped stdin).

use std::io::{self, Write};

use ariadne_agent::{AgentEvent, RunOutcome};
use ariadne_core::{AriadneHome, Config, Logbook};

use crate::app::build_agent;

pub fn run_headless(home: &AriadneHome, cfg: &Config, prompt: &str) -> i32 {
    let logbook = Logbook::for_config(&home.logs(), &cfg.logging);
    let (mut agent, _info) = match build_agent(home, cfg) {
        Ok(v) => v,
        Err(e) => {
            logbook.error("headless", &format!("init failed: {e}"));
            eprintln!("ariadne: {e}");
            return 1;
        }
    };
    logbook.info("headless", &format!("start model={} prompt_bytes={}", cfg.model.name, prompt.len()));
    let mut start_fields = serde_json::Map::new();
    start_fields.insert("model".to_owned(), serde_json::json!(cfg.model.name));
    start_fields.insert(
        "prompt".to_owned(),
        serde_json::json!(prompt.chars().take(240).collect::<String>()),
    );
    logbook.write_jsonl("INFO", "agent", "turn.start", None, start_fields);

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut wrote_content = false;
    let mut last_err: Option<String> = None;
    let mut reply_buf = String::new();

    let outcome = agent.run(prompt, &mut |ev| match ev {
        AgentEvent::Content(chunk) => {
            if reply_buf.len() < 480 {
                reply_buf.push_str(&chunk);
            }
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
        AgentEvent::Metrics(_) => {}
        AgentEvent::MemoryRecalled { chars, .. } => {
            let _ = writeln!(stderr, "[maze] recalled {chars} chars");
        }
        AgentEvent::Steered(_) => {}
        AgentEvent::WindowAdjusted { window } => {
            let _ = writeln!(stderr, "[tape] adjusted to fit window={window}");
        }
        AgentEvent::TapeUpdated(_) => {}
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
            last_err = Some(msg.clone());
            let _ = writeln!(stderr, "[error] {msg}");
        }
    });

    let mut end_fields = serde_json::Map::new();
    end_fields.insert("outcome".to_owned(), serde_json::json!(format!("{outcome:?}")));
    let reply_preview: String = reply_buf.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect();
    if !reply_preview.is_empty() {
        end_fields.insert("reply".to_owned(), serde_json::json!(reply_preview));
    }
    if let Some(ref e) = last_err {
        end_fields.insert("error".to_owned(), serde_json::json!(e.chars().take(240).collect::<String>()));
    }
    logbook.write_jsonl("INFO", "agent", "turn.end", None, end_fields);

    match outcome {
        RunOutcome::Finished => {
            logbook.info("headless", "finished ok");
            0
        }
        RunOutcome::Interrupted => {
            logbook.warn("headless", "interrupted");
            130
        }
        RunOutcome::MaxIterations | RunOutcome::Failed => {
            logbook.error(
                "headless",
                &format!("failed outcome={outcome:?} err={}", last_err.as_deref().unwrap_or("")),
            );
            1
        }
    }
}
