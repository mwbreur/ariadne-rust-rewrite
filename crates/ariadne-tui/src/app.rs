//! Shared runtime wiring for both interactive TUI and headless mode.

use std::sync::Arc;
use std::time::Duration;

use ariadne_agent::{Agent, AgentOptions, OpenAiClient, default_system_prompt};
use ariadne_core::Config;
use ariadne_desktop::{DesktopClient, TcpProxyClient};
use ariadne_tools::{
    MazeClient, ToolRegistry, desktop_tool_entries_with_client, fs_tool_entries,
    maze_tool_entries, patch_tool_entries, shell_tool_entries, vision_tool_entries,
    web_tool_entries,
};
use serde_json::json;

/// Live status of optional external pods detected at startup.
#[derive(Clone)]
pub struct RuntimeInfo {
    pub desktop_ready: bool,
    pub maze_ready: bool,
    pub maze_client: Option<Arc<MazeClient>>,
}

/// Construct a `DesktopClient` from config, returning `None` if no transport is configured
/// for this OS.
pub fn make_desktop_client(cfg: &Config) -> Option<Arc<dyn DesktopClient>> {
    let timeout = Duration::from_millis(cfg.desktop.timeout_ms.max(500));
    if !cfg.desktop.tcp_addr.is_empty() {
        return Some(Arc::new(TcpProxyClient::new(
            cfg.desktop.tcp_addr.clone(),
            timeout,
        )));
    }
    #[cfg(unix)]
    {
        let path = if cfg.desktop.socket_path.is_empty() {
            ariadne_desktop::default_socket_path()
        } else {
            ariadne_core::expand_tilde(&cfg.desktop.socket_path)
        };
        Some(Arc::new(ariadne_desktop::UnixSocketClient::new(path, timeout)))
    }
    #[cfg(not(unix))]
    {
        let _ = timeout;
        None
    }
}

/// Build the shared `ToolRegistry`. Optional pod toolsets (`desktop_*`, `mazemaker_*`)
/// are registered only when enabled/configured AND their health probe succeeds.
pub fn build_registry(cfg: &Config) -> (Arc<ToolRegistry>, RuntimeInfo) {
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

    let mut desktop_ready = false;
    if cfg.desktop.enabled
        && let Some(client) = make_desktop_client(cfg)
        && let Ok((resp, _)) = client.call("health", json!({}))
        && resp.ok
        && resp.data.get("health").and_then(|v| v.as_str()) == Some("READY")
    {
        for entry in desktop_tool_entries_with_client(client) {
            reg.register(entry);
        }
        desktop_ready = true;
    }

    let mut maze_ready = false;
    let mut maze_client = None;
    if !cfg.memory.mazemaker_url.trim().is_empty()
        && let Ok(client) = MazeClient::new(&cfg.memory.mazemaker_url)
    {
        let arc = Arc::new(client);
        if arc.probe() {
            for entry in maze_tool_entries(Arc::clone(&arc)) {
                reg.register(entry);
            }
            maze_ready = true;
            maze_client = Some(arc);
        }
    }

    let info = RuntimeInfo {
        desktop_ready,
        maze_ready,
        maze_client,
    };
    (Arc::new(reg), info)
}

/// Construct a ready-to-run `Agent` from `Config`.
pub fn build_agent(cfg: &Config) -> Result<(Agent, RuntimeInfo), String> {
    let (registry, info) = build_registry(cfg);
    let llm = OpenAiClient::new(
        &cfg.model.base_url,
        &cfg.model.name,
        &cfg.model.api_key,
        cfg.agent.retry.clone(),
    )
    .map_err(|e| e.to_string())?;
    let sys = if cfg.agent.system_prompt.trim().is_empty() {
        default_system_prompt(info.desktop_ready, info.maze_ready)
    } else {
        cfg.agent.system_prompt.clone()
    };
    let opts = AgentOptions {
        max_iterations: cfg.agent.max_iterations,
        vision: cfg.model.vision,
    };
    Ok((Agent::new(Box::new(llm), registry, sys, opts), info))
}
