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
    #[error("invalid config: {0}")]
    Validation(String),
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
    pub skills: SkillsConfig,
    pub knowledge: KnowledgeConfig,
    pub learn: LearnConfig,
    pub tool_search: ToolSearchConfig,
    pub mcp: McpConfig,
    /// Upstream alias for `mcp.servers`. Merged into `mcp.servers` during load.
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub tool_output: ToolOutputConfig,
    pub command_denylist: Vec<String>,
    pub web: WebPolicyConfig,
    pub tools: ToolsConfig,
    pub highlight: HighlightConfig,
    pub approvals: ApprovalsConfig,
    pub execution: ExecutionConfig,
    /// Cron execution pipeline options (issue #59): script confinement dir,
    /// watchdog defaults and ticker cadence.
    pub cron: CronConfig,
    /// Bounded two-hop sub-agent delegation limits (#60).
    pub delegation: DelegationConfig,
    /// Live server slots & metrics monitoring cadence (#61).
    pub server_status: ServerStatusConfig,
    /// OpenAI-compatible HTTP server / Web Mission Control options.
    pub serve: ServeConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServeConfig {
    /// Bearer token required by `--serve` / `web` (also settable via `DD_SERVE_KEY` or `--serve-key`).
    pub api_key: String,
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
    /// Newest reasoning blocks kept whole at an epoch start; older ones are dropped
    /// from the prompt (soaked into MazeMaker when the memory hook is attached).
    pub reasoning_window: usize,
    pub tool_group_ttl: usize,
    /// Newest image-bearing messages kept whole at an epoch start (< 0 keeps all).
    /// Payloads are only ever dropped at an epoch boundary — never per request —
    /// so the KV-cache prefix survives new screenshots (upstream 68c3752).
    pub image_window: i64,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            payload_tape: true,
            reasoning_window: 3,
            tool_group_ttl: 8,
            image_window: 4,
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
pub struct McpToolOverride {
    pub enabled: bool,
}

impl Default for McpToolOverride {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub url: String,
    pub transport: String,
    pub instructions: String,
    pub headers: BTreeMap<String, String>,
    pub timeout_ms: u64,
    pub enabled: bool,
    pub tools: BTreeMap<String, McpToolOverride>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            transport: "http".to_owned(),
            instructions: String::new(),
            headers: BTreeMap::new(),
            timeout_ms: 30_000,
            enabled: true,
            tools: BTreeMap::new(),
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

fn default_stall_timeout_ms() -> u64 {
    120_000
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetryConfig {
    pub attempts: usize,
    pub budget_ms: u64,
    pub retry_after_cap_ms: u64,
    pub retry_after_total_ms: u64,
    /// Max idle time waiting for SSE data before cutting the stream (0 disables).
    #[serde(default = "default_stall_timeout_ms")]
    pub stall_timeout_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            attempts: 3,
            budget_ms: 60_000,
            retry_after_cap_ms: 300_000,
            retry_after_total_ms: 240_000,
            stall_timeout_ms: default_stall_timeout_ms(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopTransportConfig {
    pub socket: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopCaptureConfig {
    pub max_bytes: usize,
}

impl Default for DesktopCaptureConfig {
    fn default() -> Self {
        Self {
            max_bytes: 8 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSecurityConfig {
    pub allow_host_display: bool,
    pub require_fresh_observation: bool,
}

impl Default for DesktopSecurityConfig {
    fn default() -> Self {
        Self {
            allow_host_display: false,
            require_fresh_observation: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopLimitsConfig {
    pub max_actions_per_task: usize,
}

impl Default for DesktopLimitsConfig {
    fn default() -> Self {
        Self {
            max_actions_per_task: 120,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopViewerConfig {
    pub cmd: String,
    pub host: String,
    pub port: u16,
    pub readonly: bool,
}

impl Default for DesktopViewerConfig {
    fn default() -> Self {
        Self {
            cmd: "vncviewer".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 5900,
            readonly: true,
        }
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopConfig {
    pub enabled: bool,
    pub socket_path: String,
    /// Optional TCP address (e.g. `127.0.0.1:19443`) for Windows/remote SSH-forwarded `desktopd`.
    pub tcp_addr: String,
    pub timeout_ms: u64,
    pub transport: DesktopTransportConfig,
    pub capture: DesktopCaptureConfig,
    pub security: DesktopSecurityConfig,
    pub limits: DesktopLimitsConfig,
    pub viewer: DesktopViewerConfig,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            socket_path: "~/.local/share/ariadne-desktop/run/desktop.sock".to_owned(),
            tcp_addr: String::new(),
            timeout_ms: 10_000,
            transport: DesktopTransportConfig::default(),
            capture: DesktopCaptureConfig::default(),
            security: DesktopSecurityConfig::default(),
            limits: DesktopLimitsConfig::default(),
            viewer: DesktopViewerConfig::default(),
        }
    }
}

impl DesktopConfig {
    pub fn effective_socket_path(&self) -> &str {
        if !self.transport.socket.trim().is_empty() {
            self.transport.socket.trim()
        } else {
            &self.socket_path
        }
    }

    pub fn effective_timeout_ms(&self) -> u64 {
        if self.transport.timeout_ms > 0 {
            self.transport.timeout_ms
        } else {
            self.timeout_ms
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.security.allow_host_display {
            return Err(
                "desktop.security.allow_host_display must be false (host X11/Wayland mounting is forbidden)"
                    .to_owned(),
            );
        }
        if self.capture.max_bytes == 0 || self.capture.max_bytes > 16 * 1024 * 1024 {
            return Err("desktop.capture.max_bytes must be in 1..=16777216".to_owned());
        }
        if self.limits.max_actions_per_task == 0 {
            return Err("desktop.limits.max_actions_per_task must be >= 1".to_owned());
        }
        if !is_loopback_host(&self.viewer.host) {
            return Err(
                "desktop.viewer.host must be loopback (127.0.0.1, localhost, or ::1)".to_owned(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemorySoakConfig {
    pub window_turns: usize,
}

impl Default for MemorySoakConfig {
    fn default() -> Self {
        Self { window_turns: 18 }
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
    /// #95 layered & deferred deep-recall behavior (upstream `knowledge.deep*` / policy defaults).
    pub deep: MemoryDeepConfig,
    pub soak: MemorySoakConfig,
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
            deep: MemoryDeepConfig::default(),
            soak: MemorySoakConfig::default(),
        }
    }
}

/// #95 deep-recall configuration. The defaults mirror `ariadne_know::deep::DeepConfig` (the engine's
/// own defaults) — the two must stay in step; app.rs maps this section onto DeepConfig at build time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryDeepConfig {
    /// rows one recall brings back (upstream Recaller limit).
    pub limit: usize,
    /// how much of each row ONE recall brings back (memory.recall_chars).
    pub max_chars: usize,
    /// a turn start waits UP TO this long for the pod's recall (knowledge.deep_ms).
    pub deep_ms: u64,
    /// ... and this long when the question is about the past; also the ceiling measured patience
    /// climbs to and the before-final budget (knowledge.deep_recall_ms).
    pub deep_recall_ms: u64,
    /// the pod's recall block room, in tokens (knowledge.budget.deep_tokens).
    pub deep_tokens: usize,
    /// the turn's total room (knowledge.budget.max_turn_tokens).
    pub max_turn_tokens: usize,
    /// at most this many shift recalls per turn (knowledge.mid_turn.shift_deep_per_turn).
    pub shift_deep_per_turn: usize,
    /// ask the pod about the work in flight when a turn ends with an open ledger.
    pub proactive: bool,
    /// the memory is owed to the turn that asked: wait before finalizing.
    pub deep_required: bool,
}

impl Default for MemoryDeepConfig {
    fn default() -> Self {
        Self {
            limit: 24,
            max_chars: 2_400,
            deep_ms: 8_000,
            deep_recall_ms: 20_000,
            deep_tokens: 6_500,
            max_turn_tokens: 4_000,
            shift_deep_per_turn: 2,
            proactive: true,
            deep_required: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    pub enabled: bool,
    pub auto_route: bool,
    pub maze: bool,
    pub external_dirs: Vec<String>,
    pub disabled: Vec<String>,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_route: true,
            maze: true,
            external_dirs: Vec::new(),
            disabled: Vec::new(),
        }
    }
}

/// Issue #59: cron execution pipeline options (parity with upstream `cron.*` +
/// `DD_CRON_*`). Every field has a default, so existing configs stay valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CronConfig {
    /// Directory pre-run scripts must live in. Empty means `<home>/cron/scripts`.
    pub scripts_dir: String,
    /// Per-job wall-clock watchdog default in seconds; jobs may override via
    /// `timeout_seconds`. 0 disables the limit.
    pub timeout_seconds: u64,
    /// Wall-clock bound for pre-run scripts, in seconds.
    pub script_timeout_seconds: u64,
    /// Background ticker cadence in seconds (serve mode).
    pub tick_seconds: u64,
}

impl Default for CronConfig {
    fn default() -> Self {
        Self {
            scripts_dir: String::new(),
            timeout_seconds: 600,
            script_timeout_seconds: 120,
            tick_seconds: 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeBudgetConfig {
    pub turn_tokens: usize,
    pub hint_tokens: usize,
    pub max_turn_tokens: usize,
    pub deep_tokens: usize,
}

impl Default for KnowledgeBudgetConfig {
    fn default() -> Self {
        Self {
            turn_tokens: 900,
            hint_tokens: 300,
            max_turn_tokens: 4_000,
            deep_tokens: 2_500,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeConfidenceConfig {
    pub offer_score: f64,
    pub offer_mass: f64,
    pub calibrated_at: usize,
    pub open_score: f64,
    pub memory_offer_mass: f64,
    pub memory_offer_score: f64,
    pub memory_open_score: f64,
}

impl Default for KnowledgeConfidenceConfig {
    fn default() -> Self {
        Self {
            offer_score: 0.15,
            offer_mass: 9.5,
            calibrated_at: 502,
            open_score: 0.4,
            memory_offer_mass: 8.0,
            memory_offer_score: 0.2,
            memory_open_score: 0.45,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeRefusalConfig {
    pub enabled: bool,
    pub offers: usize,
    pub floor: f64,
    pub probe_turns: usize,
}

impl Default for KnowledgeRefusalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            offers: 8,
            floor: 0.15,
            probe_turns: 12,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeRankConfig {
    pub name: f64,
    pub tags: f64,
    pub group: f64,
    pub gist: f64,
    pub k1: f64,
}

impl Default for KnowledgeRankConfig {
    fn default() -> Self {
        Self {
            name: 8.0,
            tags: 3.0,
            group: 1.5,
            gist: 1.0,
            k1: 2.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeMidTurnConfig {
    pub shift: bool,
    pub shift_deep: bool,
    pub shift_deep_per_turn: usize,
    pub failure: bool,
    pub stall: bool,
}

impl Default for KnowledgeMidTurnConfig {
    fn default() -> Self {
        Self {
            shift: true,
            shift_deep: true,
            shift_deep_per_turn: 2,
            failure: true,
            stall: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeConfig {
    pub deep_ms: u64,
    pub deep_recall_ms: u64,
    pub proactive: bool,
    pub deep_required: bool,
    pub budget: KnowledgeBudgetConfig,
    pub confidence: KnowledgeConfidenceConfig,
    pub refusal: KnowledgeRefusalConfig,
    pub rank: KnowledgeRankConfig,
    pub mid_turn: KnowledgeMidTurnConfig,
    pub rules: bool,
    pub stopword_languages: Vec<String>,
    /// Operator-pinned curated memory ids and their trigger terms (upstream
    /// `knowledge.standing_memories`, f213e3e / issue #88): when a pin's term surfaces in the
    /// turn topic, the pinned card rides along as a standing_memory note.
    pub standing_memories: BTreeMap<String, String>,
}

impl Default for KnowledgeConfig {
    fn default() -> Self {
        Self {
            deep_ms: 8_000,
            deep_recall_ms: 20_000,
            proactive: true,
            deep_required: true,
            budget: KnowledgeBudgetConfig::default(),
            confidence: KnowledgeConfidenceConfig::default(),
            refusal: KnowledgeRefusalConfig::default(),
            rank: KnowledgeRankConfig::default(),
            mid_turn: KnowledgeMidTurnConfig::default(),
            rules: true,
            stopword_languages: vec!["en".to_owned()],
            standing_memories: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LearnConfig {
    pub enabled: bool,
    pub shared: bool,
    pub feedback: bool,
    pub author: bool,
    pub max_drafts_per_day: usize,
}

impl Default for LearnConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            shared: true,
            feedback: true,
            author: false,
            max_drafts_per_day: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolSearchConfig {
    pub enabled: bool,
    pub threshold_pct: f64,
    pub search_default_limit: usize,
    pub max_search_limit: usize,
    pub always_load: Vec<String>,
}

impl Default for ToolSearchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_pct: 5.0,
            search_default_limit: 5,
            max_search_limit: 20,
            always_load: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HighlightConfig {
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalsConfig {
    pub cron_mode: String,
}

impl Default for ApprovalsConfig {
    fn default() -> Self {
        Self {
            cron_mode: "off".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FabricGrantConfig {
    pub capability: String,
    pub scope: String,
    pub budget: u64,
    pub expires_unix: u64,
}

/// One commit-gate verification adapter entry (issue #40). Plain data mirroring
/// `ariadne_exec::VerifyAdapter` — core cannot depend on ariadne-exec, so the
/// application maps validated entries at wiring time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FabricGateAdapterConfig {
    /// `"build"`, `"test"`, or `"invariant"` — validated at load ([`Self::validate`]).
    pub kind: String,
    /// Shell command run in the workspace (required for build/test kinds).
    pub command: String,
    /// Real-time budget in seconds; `0` uses the adapter default. Clamped by exec.
    pub timeout_secs: u64,
    /// Per-stream output cap in bytes; `0` uses the adapter default. Clamped by exec.
    pub max_output_bytes: u64,
    /// Filesystem paths that must exist for an invariant gate to pass.
    pub must_exist: Vec<String>,
    /// Filesystem paths that must NOT exist for an invariant gate to pass.
    pub must_not_exist: Vec<String>,
}

impl FabricGateAdapterConfig {
    /// Validate one entry at config load (issue #40): unknown kinds, build/test
    /// without a command, and pathless invariants are rejected with a clear
    /// reason instead of being silently ignored.
    pub fn validate(&self) -> Result<(), String> {
        match self.kind.trim() {
            "build" | "test" => {
                if self.command.trim().is_empty() {
                    Err(format!("kind '{}' requires a non-empty 'command'", self.kind.trim()))
                } else {
                    Ok(())
                }
            }
            "invariant" => {
                if self.must_exist.is_empty() && self.must_not_exist.is_empty() {
                    Err("kind 'invariant' requires at least one of 'must_exist' / 'must_not_exist'".to_owned())
                } else {
                    Ok(())
                }
            }
            other => Err(format!(
                "unknown kind '{other}' (expected 'build', 'test', or 'invariant')"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecutionFabricConfig {
    pub enabled: bool,
    pub max_parallel: u32,
    pub journal_dir: String,
    pub artifact_dir: String,
    pub process_profile: String,
    #[serde(default)]
    pub grants: Vec<FabricGrantConfig>,
    /// Commit-gate verify adapters (issue #40). Empty = the gate is configured
    /// off; `ariadne doctor` states that explicitly instead of implying that
    /// mutating nodes are verified when they are not.
    #[serde(default)]
    pub commit_gate_adapters: Vec<FabricGateAdapterConfig>,
}

impl Default for ExecutionFabricConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_parallel: 1,
            journal_dir: String::new(),
            artifact_dir: String::new(),
            process_profile: "full".to_owned(),
            grants: Vec::new(),
            commit_gate_adapters: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecutionConfig {
    pub fabric: ExecutionFabricConfig,
}

/// Bounded sub-agent delegation limits (issue #60, RC-0.3.0 parity).
/// Mirrors the upstream contract: batches of up to `max_batch` requested tasks
/// (bounded at runtime by `max_concurrent`), a hard depth ceiling of
/// `max_depth` hops below the parent agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DelegationConfig {
    /// Master switch; when false `delegate_task` is not registered at all.
    pub enabled: bool,
    /// Hard ceiling on requested tasks per `delegate_task` call (upstream: 32).
    pub max_batch: usize,
    /// Hard depth ceiling: parent is depth 0, a child is depth 1, a grandchild
    /// is depth 2. Children at depth == max_depth get no `delegate_task`.
    pub max_depth: u32,
    /// Runtime capacity: how many children may run concurrently. Extra batch
    /// lanes block on a semaphore instead of decoding unbounded work.
    pub max_concurrent: usize,
    /// Per-call deadline in seconds applied to the whole delegation tree
    /// (children + grandchildren). 0 disables the deadline.
    pub call_timeout_secs: u64,
}

impl Default for DelegationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_batch: 32,
            max_depth: 2,
            max_concurrent: 4,
            call_timeout_secs: 0,
        }
    }
}

/// Live server slots & metrics monitoring knobs (issue #61, RC-0.3.0 parity).
/// The TUI polls the inference server's `/slots` and `/metrics` endpoints in
/// the background; `poll_interval_secs` sets the cadence and doubles as the
/// staleness horizon (data older than 2x the interval is marked stale), while
/// `request_timeout_secs` bounds every individual HTTP probe so a wedged
/// server can never stall the poller or the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerStatusConfig {
    /// Seconds between background poll rounds (both endpoints, one round).
    pub poll_interval_secs: u64,
    /// Per-request deadline applied to every slots/metrics probe.
    pub request_timeout_secs: u64,
}

impl Default for ServerStatusConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: 5,
            request_timeout_secs: 5,
        }
    }
}

const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "model",
    "agent",
    "display",
    "logging",
    "context",
    "compression",
    "desktop",
    "memory",
    "skills",
    "knowledge",
    "learn",
    "tool_search",
    "mcp",
    "mcp_servers",
    "tool_output",
    "command_denylist",
    "web",
    "tools",
    "highlight",
    "approvals",
    "execution",
    "cron",
    "delegation",
    "server_status",
];

impl Config {
    pub fn from_yaml_str(text: &str) -> Result<Self, ConfigError> {
        let mut cfg: Self = serde_yaml_ng::from_str(text)?;
        for (name, server) in cfg.mcp_servers.clone() {
            cfg.mcp.servers.entry(name).or_insert(server);
        }
        if cfg.model.reasoning_effort.is_empty() && !cfg.agent.reasoning_effort.is_empty() {
            cfg.model.reasoning_effort = cfg.agent.reasoning_effort.clone();
        }
        if !cfg.desktop.transport.socket.trim().is_empty() {
            cfg.desktop.socket_path = cfg.desktop.transport.socket.trim().to_owned();
        }
        if cfg.desktop.transport.timeout_ms > 0 {
            cfg.desktop.timeout_ms = cfg.desktop.transport.timeout_ms;
        }
        for (i, adapter) in cfg.execution.fabric.commit_gate_adapters.iter().enumerate() {
            adapter.validate().map_err(|reason| {
                ConfigError::Validation(format!(
                    "execution.fabric.commit_gate_adapters[{i}]: {reason}"
                ))
            })?;
        }
        cfg.merge_knowledge_deep_aliases();
        Ok(cfg)
    }

    pub fn unknown_top_level_keys(text: &str) -> Result<Vec<String>, ConfigError> {
        let val: serde_yaml_ng::Value = serde_yaml_ng::from_str(text)?;
        let Some(map) = val.as_mapping() else {
            return Ok(Vec::new());
        };
        let mut unknown = Vec::new();
        for key in map.keys() {
            if let Some(s) = key.as_str()
                && !KNOWN_TOP_LEVEL_KEYS.contains(&s)
            {
                unknown.push(s.to_owned());
            }
        }
        unknown.sort();
        Ok(unknown)
    }

    pub fn from_yaml_str_strict(text: &str) -> Result<Self, ConfigError> {
        let unknown = Self::unknown_top_level_keys(text)?;
        if !unknown.is_empty() {
            return Err(ConfigError::Validation(format!(
                "unknown top-level key(s): {}",
                unknown.join(", ")
            )));
        }
        let cfg = Self::from_yaml_str(text)?;
        if cfg.desktop.enabled {
            cfg.desktop.validate().map_err(ConfigError::Validation)?;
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

    /// Mirror upstream `knowledge.deep_*` / `knowledge.budget.*` /
    /// `knowledge.mid_turn.shift_deep_per_turn` into `memory.deep` when the
    /// operator only configured the upstream `knowledge:` section.
    fn merge_knowledge_deep_aliases(&mut self) {
        let def_d = MemoryDeepConfig::default();
        let def_k = KnowledgeConfig::default();
        if self.memory.deep != def_d {
            return;
        }
        if self.knowledge.deep_ms != def_k.deep_ms {
            self.memory.deep.deep_ms = self.knowledge.deep_ms;
        }
        if self.knowledge.deep_recall_ms != def_k.deep_recall_ms {
            self.memory.deep.deep_recall_ms = self.knowledge.deep_recall_ms;
        }
        if self.knowledge.proactive != def_k.proactive {
            self.memory.deep.proactive = self.knowledge.proactive;
        }
        if self.knowledge.deep_required != def_k.deep_required {
            self.memory.deep.deep_required = self.knowledge.deep_required;
        }
        if self.knowledge.budget.deep_tokens != def_k.budget.deep_tokens {
            self.memory.deep.deep_tokens = self.knowledge.budget.deep_tokens;
        }
        if self.knowledge.budget.max_turn_tokens != def_k.budget.max_turn_tokens {
            self.memory.deep.max_turn_tokens = self.knowledge.budget.max_turn_tokens;
        }
        if self.knowledge.mid_turn.shift_deep_per_turn != def_k.mid_turn.shift_deep_per_turn {
            self.memory.deep.shift_deep_per_turn = self.knowledge.mid_turn.shift_deep_per_turn;
        }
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
        if let Ok(v) = std::env::var("DD_SERVE_KEY")
            && !v.is_empty()
        {
            self.serve.api_key = v;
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
        // Cron pipeline overrides (issue #59, parity with upstream `DD_CRON_*`).
        if let Ok(v) = std::env::var("DD_CRON_SCRIPTS_DIR")
            && !v.is_empty()
        {
            self.cron.scripts_dir = v;
        }
        if let Ok(v) = std::env::var("DD_CRON_TIMEOUT_SECONDS")
            && let Ok(n) = v.parse::<u64>()
        {
            self.cron.timeout_seconds = n;
        }
        if let Ok(v) = std::env::var("DD_CRON_SCRIPT_TIMEOUT_SECONDS")
            && let Ok(n) = v.parse::<u64>()
        {
            self.cron.script_timeout_seconds = n;
        }
        if let Ok(v) = std::env::var("DD_CRON_TICK_SECONDS")
            && let Ok(n) = v.parse::<u64>()
        {
            self.cron.tick_seconds = n.max(1);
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
    fn parses_and_validates_commit_gate_adapters() {
        let text = "execution:\n  fabric:\n    enabled: true\n    commit_gate_adapters:\n      - kind: build\n        command: cargo build\n      - kind: invariant\n        must_exist:\n          - out.txt\n";
        let cfg = Config::from_yaml_str(text).unwrap();
        let a = &cfg.execution.fabric.commit_gate_adapters;
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].kind, "build");
        assert_eq!(a[0].command, "cargo build");
        assert_eq!(a[1].must_exist, vec!["out.txt".to_owned()]);

        let bad_kind = "execution:\n  fabric:\n    commit_gate_adapters:\n      - kind: lint\n        command: cargo clippy\n";
        let err = Config::from_yaml_str(bad_kind).unwrap_err();
        assert!(
            format!("{err}").contains("unknown kind 'lint'"),
            "unexpected error: {err}"
        );

        let no_cmd = "execution:\n  fabric:\n    commit_gate_adapters:\n      - kind: test\n";
        let err2 = Config::from_yaml_str(no_cmd).unwrap_err();
        assert!(
            format!("{err2}").contains("requires a non-empty 'command'"),
            "unexpected error: {err2}"
        );

        let no_paths = "execution:\n  fabric:\n    commit_gate_adapters:\n      - kind: invariant\n";
        let err3 = Config::from_yaml_str(no_paths).unwrap_err();
        assert!(
            format!("{err3}").contains("must_exist"),
            "unexpected error: {err3}"
        );

        // Serialization round-trip preserves every field.
        let yaml = serde_yaml_ng::to_string(&cfg.execution.fabric.commit_gate_adapters).unwrap();
        let back: Vec<FabricGateAdapterConfig> = serde_yaml_ng::from_str(&yaml).unwrap();
        assert_eq!(back, cfg.execution.fabric.commit_gate_adapters);
    }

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
    fn parses_server_status_config_with_defaults() {
        let cfg = Config::from_yaml_str("server_status:\n  poll_interval_secs: 7\n").unwrap();
        assert_eq!(cfg.server_status.poll_interval_secs, 7);
        assert_eq!(cfg.server_status.request_timeout_secs, 5);
        assert!(Config::default().server_status.eq(&Default::default()));
        assert!(
            Config::unknown_top_level_keys("server_status:\n  poll_interval_secs: 7\n")
                .unwrap()
                .is_empty(),
            "server_status must be a known top-level key"
        );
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
  image_window: 6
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
        assert_eq!(cfg.context.image_window, 6);
        assert_eq!(Config::default().context.image_window, 4);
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

    #[test]
    fn parses_rc030_sections_and_nested_desktop_config() {
        let cfg = Config::from_yaml_str_strict(
            r#"
memory:
  soak:
    window_turns: 24
skills:
  enabled: true
  auto_route: true
  maze: false
  external_dirs: ["./skills-maze"]
  disabled: ["noisy"]
knowledge:
  deep_ms: 6000
  deep_recall_ms: 15000
  proactive: false
  deep_required: true
  budget:
    turn_tokens: 700
    hint_tokens: 200
    max_turn_tokens: 3000
    deep_tokens: 2000
  confidence:
    offer_score: 0.2
    offer_mass: 10.0
    calibrated_at: 400
    open_score: 0.5
    memory_offer_mass: 7.0
    memory_offer_score: 0.25
    memory_open_score: 0.5
  refusal:
    enabled: true
    offers: 6
    floor: 0.1
    probe_turns: 10
  rank:
    name: 9.0
    tags: 3.5
    group: 1.5
    gist: 1.0
    k1: 1.8
  mid_turn:
    shift: true
    shift_deep: false
    shift_deep_per_turn: 1
    failure: true
    stall: false
  rules: true
  stopword_languages: ["en", "de"]
  standing_memories:
    "103443": issue sweep
learn:
  enabled: true
  feedback: false
  author: true
  max_drafts_per_day: 5
tool_search:
  enabled: true
  threshold_pct: 4.5
  search_default_limit: 8
  max_search_limit: 16
  always_load: ["mazemaker_recall"]
mcp_servers:
  mazemaker:
    enabled: true
    transport: http
    url: "http://127.0.0.1:8765/mcp"
    instructions: harness
    tools:
      mazemaker_prune:
        enabled: false
highlight:
  paths: ["./skills"]
approvals:
  cron_mode: "off"
execution:
  fabric:
    enabled: true
    max_parallel: 4
    journal_dir: "/tmp/jnl"
    artifact_dir: "/tmp/art"
    process_profile: "restricted"
desktop:
  enabled: true
  transport:
    socket: "/tmp/desktop.sock"
    timeout_ms: 4500
  capture:
    max_bytes: 4194304
  security:
    allow_host_display: false
    require_fresh_observation: true
  limits:
    max_actions_per_task: 50
  viewer:
    cmd: "vncviewer"
    host: "127.0.0.1"
    port: 5901
    readonly: true
"#,
        )
        .unwrap();
        assert_eq!(cfg.memory.soak.window_turns, 24);
        assert!(!cfg.skills.maze);
        assert_eq!(cfg.skills.external_dirs, vec!["./skills-maze"]);
        assert_eq!(cfg.knowledge.deep_ms, 6_000);
        assert_eq!(cfg.knowledge.stopword_languages, vec!["en", "de"]);
        assert_eq!(
            cfg.knowledge.standing_memories.get("103443").map(String::as_str),
            Some("issue sweep")
        );
        assert!(cfg.learn.author);
        assert_eq!(cfg.learn.max_drafts_per_day, 5);
        assert_eq!(cfg.tool_search.always_load, vec!["mazemaker_recall"]);
        assert!(
            !cfg.mcp.servers["mazemaker"].tools["mazemaker_prune"].enabled
        );
        assert_eq!(cfg.highlight.paths, vec!["./skills"]);
        assert_eq!(cfg.approvals.cron_mode, "off");
        assert!(cfg.execution.fabric.enabled);
        assert_eq!(cfg.execution.fabric.max_parallel, 4);
        assert_eq!(cfg.desktop.effective_socket_path(), "/tmp/desktop.sock");
        assert_eq!(cfg.desktop.socket_path, "/tmp/desktop.sock");
        assert_eq!(cfg.desktop.effective_timeout_ms(), 4_500);
        assert_eq!(cfg.desktop.limits.max_actions_per_task, 50);
        assert_eq!(cfg.desktop.viewer.port, 5901);
    }

    #[test]
    fn strict_config_rejects_unknown_keys_and_unsafe_desktop() {
        let unknown = Config::unknown_top_level_keys("bogus_key: 1\nanother: 2\n").unwrap();
        assert_eq!(unknown, vec!["another", "bogus_key"]);
        assert!(Config::from_yaml_str_strict("bogus_key: 1\n").is_err());

        let err_disp = Config::from_yaml_str_strict(
            "desktop:\n  enabled: true\n  security:\n    allow_host_display: true\n",
        )
        .unwrap_err();
        assert!(err_disp.to_string().contains("allow_host_display"));

        let err_host = Config::from_yaml_str_strict(
            "desktop:\n  enabled: true\n  viewer:\n    host: \"0.0.0.0\"\n",
        )
        .unwrap_err();
        assert!(err_host.to_string().contains("loopback"));
    }

    #[test]
    fn fabric_example_configs_load_and_validate() {
        // Issue #51: examples/ configs are documentation — prove they load and
        // validate through the real config path so docs cannot silently drift.
        let starter = include_str!("../../../examples/config-fabric-starter.yaml");
        let cfg = Config::from_yaml_str(starter).expect("starter example must load");
        let fab = &cfg.execution.fabric;
        assert!(fab.enabled);
        assert_eq!(fab.process_profile, "restricted");
        assert_eq!(fab.grants.len(), 2);
        assert_eq!(fab.commit_gate_adapters.len(), 1);
        assert_eq!(fab.commit_gate_adapters[0].kind, "test");

        let restrictive = include_str!("../../../examples/config-fabric-restrictive.yaml");
        let cfg2 = Config::from_yaml_str(restrictive).expect("restrictive example must load");
        let fab2 = &cfg2.execution.fabric;
        assert!(fab2.enabled);
        assert_eq!(fab2.process_profile, "sandboxed");
        assert_eq!(fab2.grants.len(), 2);
        assert_eq!(fab2.commit_gate_adapters.len(), 3);
        assert_eq!(fab2.commit_gate_adapters[2].kind, "invariant");
        assert!(!fab2.commit_gate_adapters[2].must_exist.is_empty());
    }

    #[test]
    fn fabric_defaults_match_documented_setup() {
        // SETUP.md §6 documents these exact defaults; keep them honest.
        let d = ExecutionFabricConfig::default();
        assert!(!d.enabled, "docs: fabric is off by default");
        assert_eq!(d.process_profile, "full", "docs: full is the default profile");
        assert!(d.grants.is_empty(), "docs: no grants by default");
        assert!(
            d.commit_gate_adapters.is_empty(),
            "docs: no verification adapters by default"
        );
        assert_eq!(d.journal_dir, "");
        assert_eq!(d.artifact_dir, "");
        assert_eq!(d.max_parallel, 1);
    }

    /// Issue #59: the `cron` section must be a known top-level key (strict
    /// mode rejects unknown keys) and parse with documented defaults.
    #[test]
    fn cron_section_parses_and_passes_strict_validation() {
        let cfg = Config::from_yaml_str_strict(
            "cron:\n  timeout_seconds: 90\n  tick_seconds: 15\n",
        )
        .expect("cron section must be a known top-level key");
        assert_eq!(cfg.cron.timeout_seconds, 90);
        assert_eq!(cfg.cron.tick_seconds, 15);
        // Unset fields keep their documented defaults.
        assert_eq!(cfg.cron.script_timeout_seconds, 120);
        assert!(cfg.cron.scripts_dir.is_empty());
    }

    #[test]
    fn knowledge_deep_aliases_propagate_into_memory_deep() {
        let cfg = Config::from_yaml_str(
            "knowledge:\n  deep_ms: 1234\n  deep_required: false\nserve:\n  api_key: secret-k\n",
        )
        .unwrap();
        assert_eq!(cfg.memory.deep.deep_ms, 1234);
        assert!(!cfg.memory.deep.deep_required);
        assert_eq!(cfg.serve.api_key, "secret-k");
    }
}
