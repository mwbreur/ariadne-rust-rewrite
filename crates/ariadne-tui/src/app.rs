//! Shared runtime wiring for both interactive TUI and headless mode.

use std::sync::Arc;
use std::time::Duration;

use ariadne_agent::{Agent, AgentOptions, OpenAiClient, default_system_prompt};
use ariadne_core::Config;
use ariadne_desktop::{DesktopClient, TcpProxyClient};
use ariadne_tools::{
    ToolRegistry, desktop_tool_entries_with_client, fs_tool_entries, shell_tool_entries,
};
use serde_json::json;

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

/// Build the shared `ToolRegistry`. Desktop tools are only registered when
/// `cfg.desktop.enabled` is true AND the `desktopd` pod responds READY to `health`.
pub fn build_registry(cfg: &Config) -> (Arc<ToolRegistry>, bool) {
    let mut reg = ToolRegistry::new();
    for entry in fs_tool_entries() {
        reg.register(entry);
    }
    for entry in shell_tool_entries() {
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

    (Arc::new(reg), desktop_ready)
}

/// Construct a ready-to-run `Agent` from `Config`.
pub fn build_agent(cfg: &Config) -> Result<(Agent, bool), String> {
    let (registry, desktop_ready) = build_registry(cfg);
    let llm = OpenAiClient::new(
        &cfg.model.base_url,
        &cfg.model.name,
        &cfg.model.api_key,
        cfg.agent.retry.clone(),
    )
    .map_err(|e| e.to_string())?;
    let sys = if cfg.agent.system_prompt.trim().is_empty() {
        default_system_prompt(desktop_ready)
    } else {
        cfg.agent.system_prompt.clone()
    };
    let opts = AgentOptions {
        max_iterations: cfg.agent.max_iterations,
        vision: cfg.model.vision,
    };
    Ok((Agent::new(Box::new(llm), registry, sys, opts), desktop_ready))
}
