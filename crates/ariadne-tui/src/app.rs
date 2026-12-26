//! Shared runtime wiring for interactive TUI, headless mode, and `--serve`.

use std::sync::Arc;
use std::time::Duration;

use ariadne_agent::{Agent, AgentOptions, OpenAiClient, default_system_prompt};
use ariadne_core::{AriadneHome, Config};
use ariadne_desktop::{DesktopClient, TcpProxyClient};
use ariadne_know::Catalogue;
use ariadne_tools::{
    MazeClient, ToolEntry, ToolRegistry, desktop_tool_entries_with_client, fs_tool_entries,
    maze_tool_entries, patch_tool_entries, shell_tool_entries, vision_tool_entries,
    web_tool_entries,
};
use serde_json::{Value, json};

/// Live status of optional external pods and local knowledge detected at startup.
#[derive(Clone)]
pub struct RuntimeInfo {
    pub desktop_ready: bool,
    pub maze_ready: bool,
    pub maze_client: Option<Arc<MazeClient>>,
    pub catalogue: Arc<Catalogue>,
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

fn skills_tool_entries(cat: Arc<Catalogue>) -> Vec<ToolEntry> {
    let s_cat = Arc::clone(&cat);
    let v_cat = cat;
    vec![
        ToolEntry {
            name: "skills_search".to_owned(),
            toolset: "skills".to_owned(),
            description: "Search the local skills catalogue with BM25F ranking".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20, "description": "Max results (default 5)"}
                },
                "required": ["query"]
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'query'".to_owned())?;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 20) as usize;
                let hits = s_cat.search(query, limit);
                Ok(json!({ "query": query, "count": hits.len(), "hits": hits }).to_string())
            })),
        },
        ToolEntry {
            name: "skills_view".to_owned(),
            toolset: "skills".to_owned(),
            description: "Read a skill's SKILL.md (or a relative file inside its directory)".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Skill name"},
                    "file": {"type": "string", "description": "Optional relative file inside the skill directory"}
                },
                "required": ["name"]
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'name'".to_owned())?;
                let file = args.get("file").and_then(Value::as_str);
                v_cat.view(name, file)
            })),
        },
    ]
}

/// Build the shared `ToolRegistry`. Optional pod toolsets (`desktop_*`, `mazemaker_*`)
/// are registered only when enabled/configured AND their health probe succeeds.
pub fn build_registry(home: &AriadneHome, cfg: &Config) -> (Arc<ToolRegistry>, RuntimeInfo) {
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

    let catalogue = Arc::new(Catalogue::load_dir(&home.skills()));
    for entry in skills_tool_entries(Arc::clone(&catalogue)) {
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
        catalogue,
    };
    (Arc::new(reg), info)
}

/// Construct a ready-to-run `Agent` from `AriadneHome` and `Config`.
pub fn build_agent(home: &AriadneHome, cfg: &Config) -> Result<(Agent, RuntimeInfo), String> {
    let (registry, info) = build_registry(home, cfg);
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
    let mut agent = Agent::new(Box::new(llm), registry, sys, opts);
    if cfg.memory.auto_recall
        && let Some(ref client) = info.maze_client
    {
        let c = Arc::clone(client);
        agent.set_recall_hook(Box::new(move |prompt: &str| {
            let trimmed = prompt.trim();
            if trimmed.chars().count() < 12 {
                return None;
            }
            match c.call_tool("mazemaker_recall", json!({ "query": trimmed, "limit": 3 })) {
                Ok(text) if !text.trim().is_empty() && !text.contains("\"count\":0") => Some(text),
                _ => None,
            }
        }));
    }
    Ok((agent, info))
}
