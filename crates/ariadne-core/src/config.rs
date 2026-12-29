use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config at {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid YAML config: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub model: ModelConfig,
    pub agent: AgentConfig,
    pub display: DisplayConfig,
    pub logging: LoggingConfig,
    pub context: ContextConfig,
    pub compression: CompressionConfig,
    pub desktop: DesktopConfig,
    pub memory: MemoryConfig,
    pub learn: LearnConfig,
    pub mcp: McpConfig,
    /// Upstream alias for `mcp.servers`. Merged into `mcp.servers` during load.
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub tool_output: ToolOutputConfig,
    pub command_denylist: Vec<String>,
    pub web: WebPolicyConfig,
    pub tools: ToolsConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayConfig {
    pub skin: String,
    pub show_reasoning: bool,
    pub verbose: String,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            skin: "neural".to_owned(),
            show_reasoning: true,
            verbose: "normal".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    pub path: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_owned(),
            path: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    pub payload_tape: bool,
    pub reasoning_window: usize,
    pub tool_group_ttl: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            payload_tape: true,
            reasoning_window: 3,
            tool_group_ttl: 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatermarksConfig {
    pub low: f64,
    pub high: f64,
    pub hard: f64,
}

impl Default for WatermarksConfig {
    fn default() -> Self {
        Self {
            low: 0.7,
            high: 0.88,
            hard: 0.95,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompressionConfig {
    pub fast_layer_tokens: u64,
    pub watermarks: WatermarksConfig,
    pub hot_swap_hard_ratio: f64,
    pub protect_last_n: usize,
    pub prewarm: bool,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            fast_layer_tokens: 128_000,
            watermarks: WatermarksConfig::default(),
            hot_swap_hard_ratio: 0.9,
            protect_last_n: 10,
            prewarm: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolOutputConfig {
    pub max_bytes: usize,
    pub max_lines: usize,
    pub max_line_length: usize,
    pub read_bytes: usize,
}

impl Default for ToolOutputConfig {
    fn default() -> Self {
        Self {
            max_bytes: 8_000,
            max_lines: 2_000,
            max_line_length: 4_000,
            read_bytes: 1_048_576,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebPolicyConfig {
    pub allow_domains: Vec<String>,
    pub deny_domains: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    pub disabled: Vec<String>,
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub timeout_ms: u64,
    pub enabled: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            headers: BTreeMap::new(),
            timeout_ms: 30_000,
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    pub base_url: String,
    pub name: String,
    pub api_key: String,
    pub vision: bool,
    pub reasoning_effort: String,
    pub referer: String,
    pub app_title: String,
    pub app_categories: String,
    pub attribution: String,
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            name: "qwen4-35b-a3b-gsq-rco-iq2_s".to_owned(),
            api_key: String::new(),
            vision: true,
            reasoning_effort: String::new(),
            referer: String::new(),
            app_title: String::new(),
            app_categories: String::new(),
            attribution: String::new(),
            extra: serde_json::Map::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    #[serde(alias = "max_turns")]
    pub max_iterations: usize,
    pub system_prompt: String,
    pub reasoning_effort: String,
    pub thinking_budget: u64,
    pub load_agents_md: bool,
    pub agents_md_max_bytes: usize,
    pub retry: RetryConfig,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_iterations: 64,
            system_prompt: String::new(),
            reasoning_effort: String::new(),
            thinking_budget: 0,
            load_agents_md: true,
            agents_md_max_bytes: 24_576,
            retry: RetryConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetryConfig {
    pub attempts: usize,
    pub budget_ms: u64,
    pub retry_after_cap_ms: u64,
    pub retry_after_total_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            attempts: 3,
            budget_ms: 60_000,
            retry_after_cap_ms: 300_000,
            retry_after_total_ms: 240_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopConfig {
    pub enabled: bool,
    pub socket_path: String,
    /// Optional TCP address (e.g. `127.0.0.1:19443`) for Windows/remote SSH-forwarded `desktopd`.
    pub tcp_addr: String,
    pub timeout_ms: u64,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            socket_path: "~/.local/share/ariadne-desktop/run/desktop.sock".to_owned(),
            tcp_addr: String::new(),
            timeout_ms: 10_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub mazemaker_url: String,
    #[serde(alias = "turn_recall")]
    pub auto_recall: bool,
    pub auto_soak: bool,
    pub enrich_timeout_ms: u64,
    pub recall_timeout_ms: u64,
    pub recall_chars: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            mazemaker_url: "http://127.0.0.1:8765".to_owned(),
            auto_recall: true,
            auto_soak: true,
            enrich_timeout_ms: 20_000,
            recall_timeout_ms: 120_000,
            recall_chars: 2_400,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LearnConfig {
    pub enabled: bool,
    pub shared: bool,
}

impl Default for LearnConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            shared: true,
        }
    }
}

impl Config {
    pub fn from_yaml_str(text: &str) -> Result<Self, ConfigError> {
        let mut cfg: Self = serde_yaml_ng::from_str(text)?;
        for (name, server) in cfg.mcp_servers.clone() {
            cfg.mcp.servers.entry(name).or_insert(server);
        }
        if cfg.model.reasoning_effort.is_empty() && !cfg.agent.reasoning_effort.is_empty() {
            cfg.model.reasoning_effort = cfg.agent.reasoning_effort.clone();
        }
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_yaml_str(&text)
    }

    /// Load `path` if it exists; return `Config::default()` if not found.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_yaml_str(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Apply environment overrides (env takes precedence over `config.yaml`,
    /// matching `ITERFORM/Ariadne@23b7bf6`).
    pub fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("DD_BASE_URL")
            && !v.is_empty()
        {
            self.model.base_url = v;
        }
        if let Ok(v) = std::env::var("DD_MODEL")
            && !v.is_empty()
        {
            self.model.name = v;
        }
        if let Ok(v) = std::env::var("DD_API_KEY")
            && !v.is_empty()
        {
            self.model.api_key = v;
        }
        if let Ok(v) = std::env::var("DD_WIRE_ATTEMPTS")
            && let Ok(n) = v.parse::<usize>()
        {
            self.agent.retry.attempts = n.max(1);
        }
        if let Ok(v) = std::env::var("DD_WIRE_BUDGET_MS")
            && let Ok(n) = v.parse::<u64>()
        {
            self.agent.retry.budget_ms = n;
        }
        if let Ok(v) = std::env::var("DD_WIRE_CAP_MS")
            && let Ok(n) = v.parse::<u64>()
        {
            self.agent.retry.retry_after_cap_ms = n;
        }
        if let Ok(v) = std::env::var("DD_WIRE_TOTAL_MS")
            && let Ok(n) = v.parse::<u64>()
        {
            self.agent.retry.retry_after_total_ms = n;
        }
        if let Ok(v) = std::env::var("DD_MAX_TURNS")
            && let Ok(n) = v.parse::<usize>()
        {
            self.agent.max_iterations = n.max(1);
        }
        if let Ok(v) = std::env::var("DD_REASONING_EFFORT")
            && !v.is_empty()
        {
            self.model.reasoning_effort = v;
        }
        if let Ok(v) = std::env::var("DD_VERBOSE")
            && !v.is_empty()
        {
            self.display.verbose = v;
        }
        if let Ok(v) = std::env::var("DD_LOG")
            && !v.is_empty()
        {
            self.logging.level = v;
        }
        if let Ok(v) = std::env::var("DD_FAST_LAYER")
            && let Ok(n) = v.parse::<u64>()
        {
            self.compression.fast_layer_tokens = n;
        }
        if let Ok(v) = std::env::var("DD_NO_SOAK") {
            let trimmed = v.trim();
            if !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("0")
                && !trimmed.eq_ignore_ascii_case("false")
            {
                self.memory.auto_soak = false;
            }
        }
        if let Ok(v) = std::env::var("DD_NO_AGENTS_MD") {
            let trimmed = v.trim();
            if !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("0")
                && !trimmed.eq_ignore_ascii_case("false")
            {
                self.agent.load_agents_md = false;
            }
        }
        if let Ok(v) = std::env::var("DESKTOPD_SOCKET")
            && !v.is_empty()
        {
            self.desktop.socket_path = v;
        }
        if let Ok(v) = std::env::var("DESKTOPD_TCP_ADDR")
            && !v.is_empty()
        {
            self.desktop.tcp_addr = v;
        }
    }
}

/// Expand a leading `~/` (or `~\` on Windows) using `USERPROFILE` / `HOME`.
pub fn expand_tilde(raw: &str) -> std::path::PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        #[cfg(windows)]
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
        #[cfg(not(windows))]
        let home = std::env::var_os("HOME");
        if let Some(h) = home {
            return std::path::PathBuf::from(h).join(rest);
        }
    }
    std::path::PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_partial_yaml_with_defaults() {
        let cfg = Config::from_yaml_str(
            r#"
model:
  base_url: "http://127.0.0.1:9000/v1"
desktop:
  enabled: true
  tcp_addr: "127.0.0.1:19443"
"#,
        )
        .unwrap();
        assert_eq!(cfg.model.base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(cfg.model.name, "qwen4-35b-a3b-gsq-rco-iq2_s");
        assert!(cfg.model.vision);
        assert_eq!(cfg.agent.max_iterations, 64);
        assert!(cfg.agent.system_prompt.is_empty());
        assert!(cfg.desktop.enabled);
        assert_eq!(cfg.desktop.tcp_addr, "127.0.0.1:19443");
        assert_eq!(cfg.memory.mazemaker_url, "http://127.0.0.1:8765");
        assert!(cfg.memory.auto_recall);
        assert!(cfg.memory.auto_soak);
        assert!(cfg.learn.enabled && cfg.learn.shared);
    }

    #[test]
    fn parses_starter_example_config() {
        let text = include_str!("../../../examples/config.yaml");
        let cfg = Config::from_yaml_str(text).unwrap();
        assert_eq!(cfg.model.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(cfg.model.name, "qwen4-35b-a3b-gsq-rco-iq2_s");
        assert!(cfg.model.vision);
        assert_eq!(cfg.desktop.timeout_ms, 10_000);
        assert!(cfg.desktop.tcp_addr.is_empty());
        assert_eq!(cfg.memory.mazemaker_url, "http://127.0.0.1:8765");
    }

    #[test]
    fn expand_tilde_leaves_non_tilde_paths_unchanged() {
        assert_eq!(
            expand_tilde("/run/ariadne/desktop.sock"),
            std::path::PathBuf::from("/run/ariadne/desktop.sock")
        );
        assert_eq!(
            expand_tilde("relative/config.yaml"),
            std::path::PathBuf::from("relative/config.yaml")
        );
        let expanded = expand_tilde("~/.local/share/ariadne-desktop/run/desktop.sock");
        assert!(expanded.ends_with(".local/share/ariadne-desktop/run/desktop.sock"));
        let expanded_win = expand_tilde("~\\ariadne\\config.yaml");
        assert!(expanded_win.ends_with("ariadne/config.yaml") || expanded_win.ends_with("ariadne\\config.yaml"));
    }

    #[test]
    fn parses_mcp_servers_with_defaults() {
        let cfg = Config::from_yaml_str(
            r#"
mcp:
  servers:
    docs:
      url: "http://127.0.0.1:9100/mcp"
      headers:
        Authorization: "Bearer ${DOCS_TOKEN}"
"#,
        )
        .unwrap();
        let docs = &cfg.mcp.servers["docs"];
        assert_eq!(docs.url, "http://127.0.0.1:9100/mcp");
        assert!(docs.enabled);
        assert_eq!(docs.timeout_ms, 30_000);
        assert_eq!(docs.headers["Authorization"], "Bearer ${DOCS_TOKEN}");
    }

    #[test]
    fn parses_web_policy_and_tools_config() {
        let cfg = Config::from_yaml_str(
            r#"
web:
  allow_domains: ["example.com", "rust-lang.org"]
  deny_domains: ["evil.example.com"]
tools:
  disabled: ["run_terminal"]
  read_only: true
"#,
        )
        .unwrap();
        assert_eq!(cfg.web.allow_domains, vec!["example.com", "rust-lang.org"]);
        assert_eq!(cfg.web.deny_domains, vec!["evil.example.com"]);
        assert_eq!(cfg.tools.disabled, vec!["run_terminal"]);
        assert!(cfg.tools.read_only);
    }

    #[test]
    fn parses_model_effort_attribution_extra_and_retry_total() {
        let cfg = Config::from_yaml_str(
            r#"
model:
  reasoning_effort: "high"
  referer: "https://example.com"
  app_title: "Ariadne"
  extra:
    provider:
      allow_fallbacks: false
"#,
        )
        .unwrap();
        assert_eq!(cfg.model.reasoning_effort, "high");
        assert_eq!(cfg.model.referer, "https://example.com");
        assert_eq!(cfg.model.app_title, "Ariadne");
        assert_eq!(
            cfg.model.extra.get("provider").and_then(|p| p.get("allow_fallbacks")),
            Some(&serde_json::json!(false))
        );
        assert_eq!(cfg.agent.retry.retry_after_cap_ms, 300_000);
        assert_eq!(cfg.agent.retry.retry_after_total_ms, 240_000);
    }

    #[test]
    fn parses_upstream_style_config_aliases_and_sections() {
        let cfg = Config::from_yaml_str(
            r#"
model:
  base_url: "http://127.0.0.1:8080/v1"
  app_categories: "cli-agent"
  attribution: "on"
agent:
  max_turns: 128
  reasoning_effort: "xhigh"
  thinking_budget: 4096
display:
  skin: "mint"
  show_reasoning: false
  verbose: "full"
logging:
  level: "debug"
  path: "~/ariadne/logs/harness.jsonl"
context:
  payload_tape: true
  reasoning_window: 5
  tool_group_ttl: 12
compression:
  fast_layer_tokens: 65536
  watermarks:
    low: 0.6
    high: 0.85
    hard: 0.94
  hot_swap_hard_ratio: 0.9
  protect_last_n: 8
  prewarm: false
memory:
  turn_recall: false
  enrich_timeout_ms: 15000
  recall_timeout_ms: 90000
  recall_chars: 1800
mcp_servers:
  mazemaker:
    url: "http://127.0.0.1:8765/mcp"
    enabled: true
tool_output:
  max_bytes: 16000
  max_lines: 3000
  max_line_length: 8000
  read_bytes: 2097152
command_denylist: ["mkfs", "dd"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.model.app_categories, "cli-agent");
        assert_eq!(cfg.model.attribution, "on");
        assert_eq!(cfg.agent.max_iterations, 128);
        assert_eq!(cfg.agent.reasoning_effort, "xhigh");
        assert_eq!(cfg.model.reasoning_effort, "xhigh");
        assert_eq!(cfg.agent.thinking_budget, 4096);
        assert_eq!(cfg.display.skin, "mint");
        assert!(!cfg.display.show_reasoning);
        assert_eq!(cfg.display.verbose, "full");
        assert_eq!(cfg.logging.level, "debug");
        assert_eq!(cfg.context.reasoning_window, 5);
        assert_eq!(cfg.context.tool_group_ttl, 12);
        assert_eq!(cfg.compression.fast_layer_tokens, 65_536);
        assert_eq!(cfg.compression.watermarks.high, 0.85);
        assert!(!cfg.compression.prewarm);
        assert!(!cfg.memory.auto_recall);
        assert_eq!(cfg.memory.recall_chars, 1800);
        assert!(cfg.mcp.servers.contains_key("mazemaker"));
        assert_eq!(cfg.tool_output.max_bytes, 16_000);
        assert_eq!(cfg.tool_output.max_lines, 3_000);
        assert_eq!(cfg.command_denylist, vec!["mkfs", "dd"]);
        assert!(cfg.agent.load_agents_md);
        assert_eq!(cfg.agent.agents_md_max_bytes, 24_576);
    }

    #[test]
    fn parses_agents_md_config_overrides() {
        let cfg = Config::from_yaml_str(
            r#"
agent:
  load_agents_md: false
  agents_md_max_bytes: 8192
"#,
        )
        .unwrap();
        assert!(!cfg.agent.load_agents_md);
        assert_eq!(cfg.agent.agents_md_max_bytes, 8_192);
    }
}
