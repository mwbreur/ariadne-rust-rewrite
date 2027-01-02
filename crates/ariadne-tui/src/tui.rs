//! Interactive `ratatui` TUI with syntax-highlighted Markdown, live telemetry
//! sidebar, switchable skins, clipboard copy, transcript export, and MazeMaker.

use std::collections::VecDeque;
#[cfg(not(windows))]
use std::io::IsTerminal;
use std::io::Write;
use std::path::Path;
#[cfg(not(windows))]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;

use ariadne_agent::{
    AgentEvent, CallMetrics, OpenAiClient, RunOutcome, TapeSnapshot, clean_model_display_name,
    fetch_model_context_length, fetch_models_list, probe_models_endpoint, probe_server_props,
};
use ariadne_core::config::CompressionConfig;
use ariadne_core::{
    AriadneHome, Config, HistoryIndex, HistoryLoadOptions, HistoryStep, LogLevel, Logbook,
    Message, ModelConfig, ProviderProfile, ProviderStore, Session, SessionHistory,
    builtin_provider_presets, derive_title, list_sessions, load_session,
    load_session_history_with_sessions, new_session_id, now_unix, save_session,
};
use ariadne_cron::JobStore;
use ariadne_gateway::DeviceStore;
use ariadne_know::Catalogue;
use ariadne_learn::{Ledger, RecordKind};
use ariadne_tools::{
    DesktopActionBudget, MazeClient, ToolGate, redact_desktop_args, write_file_atomic,
};
use crate::server_status;
use ratatui::DefaultTerminal;
#[cfg(not(windows))]
use ratatui::crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::SetTitle;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

use crate::app::{
    AgentsMdEntry, RuntimeInfo, SharedModelConfig, SubagentStatus, SubagentStore, SubagentTile,
    TodoItem, TodoStatus, TodoStore, build_agent,
};
use crate::markdown::{Skin, Theme, lerp_rgb, render_markdown_with_blocks_width, tri_gradient_spans};

const SIDEBAR_AUTO_MIN_WIDTH: u16 = 100;
const SIDEBAR_WIDTH: u16 = 34;
const MAX_HISTORY_ENTRIES: usize = 200;
const LOGO: &[&str] = &[
    "╔═╗ ╔═╗ ╔═╗ ╔═╗ ╔╦╗ ╦ ╦ ╔═╗",
    "╠═╣ ╠═╝ ║║  ╠═╣  ║║ ║╱║ ║╣ ",
    "╩ ╩ ║ ╩ ╚═╝ ╩ ╩ ═╩╝ ╩ ╩ ╚═╝",
];
const WINGS: &[(&str, &str)] = &[
    ("«◉", "◉»"),
    ("«◈", "◈»"),
    ("«◆", "◆»"),
    ("«○", "○»"),
    ("«●", "●»"),
];
const VERBS: &[&str] = &[
    "weaving synapses",
    "firing neurons",
    "mapping the maze",
    "consulting the archives",
    "following the corridor",
];
const WELCOME_TEXT: &str = "△ The maze opens. The cortex remembers.";
const RESPONSE_LABEL: &str = "△ ARIADNE △";
const PROMPT_SYMBOL: &str = "◇ ▸ ";
const SPARK: &[char] = &['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const SLASH_COMMANDS: &[&str] = &[
    "/clear",
    "/compact",
    "/confirm",
    "/context",
    "/copy",
    "/cron",
    "/desktop",
    "/doctor",
    "/effort",
    "/exit",
    "/gateway",
    "/help",
    "/history",
    "/interrupt",
    "/learn",
    "/log",
    "/maze",
    "/metrics",
    "/mcp",
    "/model",
    "/new",
    "/pin",
    "/plan",
    "/provider",
    "/quit",
    "/reasoning",
    "/rebase",
    "/resume",
    "/retry",
    "/save",
    "/sessions",
    "/sidebar",
    "/skills",
    "/skin",
    "/slots",
    "/status",
    "/tab",
    "/tools",
    "/turns",
    "/verbose",
    "/web",
];

fn load_history(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut items: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    if items.len() > MAX_HISTORY_ENTRIES {
        items.drain(..items.len() - MAX_HISTORY_ENTRIES);
    }
    items
}

fn save_history(path: &Path, items: &[String]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let start = items.len().saturating_sub(MAX_HISTORY_ENTRIES);
    let body = items[start..]
        .iter()
        .map(|s| s.replace(['\r', '\n'], " "))
        .collect::<Vec<_>>()
        .join("\n");
    let _ = write_file_atomic(path, &body);
}

enum UiCmd {
    Send(String),
    Restore(Vec<Message>),
    SetModel(String),
    SetProvider(ModelConfig),
    SetWindow(i64),
    ProbeModels { base_url: String, api_key: String, model: String },
    TestProvider { name: String, base_url: String, api_key: String },
    /// Force one immediate slots+metrics poll round (#61).
    RefreshServerStatus,
    SetEffort(String),
    SetMaxTurns(usize),
    Compact,
    Rebase(Option<String>),
    Reset,
    Quit,
}

#[derive(Debug, Clone)]
enum ActiveModal {
    ProviderPicker {
        selected: usize,
        note: String,
    },
    ProviderAdd {
        fields: [String; 4], // [name, base_url, api_key, model]
        focus: usize,
        preset_idx: usize,
        err: String,
    },
    ModelPicker {
        filter: String,
        selected: usize,
        loading: bool,
        err: String,
    },
    /// Read-only live slot table overlay (#61), fed by the background poller.
    Slots,
    /// Read-only live metrics overlay (#61), fed by the background poller.
    Metrics,
    /// Read-only tool schema details overlay (#112), opened by `/tools <name>`.
    /// Presentation only: opening or closing never touches the transcript and never executes a tool.
    ToolDetails {
        name: String,
        toolset: String,
        description: String,
        params: Value,
        scroll: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Chat,
    Cpp,
    Agents,
    History,
    Options,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryFilter {
    All,
    Errors,
    Tools,
    Wire,
    Delegates,
    Fabric,
}

impl HistoryFilter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Errors,
            Self::Errors => Self::Tools,
            Self::Tools => Self::Wire,
            Self::Wire => Self::Delegates,
            Self::Delegates => Self::Fabric,
            Self::Fabric => Self::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Errors => "errors",
            Self::Tools => "tools",
            Self::Wire => "wire",
            Self::Delegates => "delegates",
            Self::Fabric => "fabric",
        }
    }

    fn matches(self, s: &HistoryStep) -> bool {
        match self {
            Self::All => true,
            Self::Errors => s.is_error,
            Self::Tools => s.cat == "tool",
            Self::Wire => s.cat == "wire",
            Self::Delegates => s.cat == "delegate",
            Self::Fabric => s.cat == "execution",
        }
    }
}

#[derive(Debug, Clone)]
struct HistoryBrowserState {
    index: HistoryIndex,
    loaded: bool,
    loading: bool,
    session_sel: usize,
    in_replay: bool,
    step_sel: usize,
    filter: HistoryFilter,
    raw_json: bool,
}

impl Default for HistoryBrowserState {
    fn default() -> Self {
        Self {
            index: HistoryIndex::default(),
            loaded: false,
            loading: false,
            session_sel: 0,
            in_replay: false,
            step_sel: 0,
            filter: HistoryFilter::All,
            raw_json: false,
        }
    }
}

impl HistoryBrowserState {
    fn selected_session(&self) -> Option<&SessionHistory> {
        self.index.sessions.get(self.session_sel)
    }

    fn filtered_steps(&self) -> Vec<usize> {
        let Some(sess) = self.selected_session() else {
            return Vec::new();
        };
        sess.steps
            .iter()
            .enumerate()
            .filter(|(_, s)| self.filter.matches(s))
            .map(|(i, _)| i)
            .collect()
    }

    fn clamp_selection(&mut self) {
        if self.index.sessions.is_empty() {
            self.session_sel = 0;
            self.in_replay = false;
            self.step_sel = 0;
            return;
        }
        if self.session_sel >= self.index.sessions.len() {
            self.session_sel = self.index.sessions.len() - 1;
        }
        let n = self.filtered_steps().len();
        if n == 0 {
            self.step_sel = 0;
        } else if self.step_sel >= n {
            self.step_sel = n - 1;
        }
    }

    fn jump_turn(&mut self, forward: bool) {
        let idxs = self.filtered_steps();
        let Some(sess) = self.selected_session() else {
            return;
        };
        if idxs.is_empty() {
            return;
        }
        let cur_pos = self.step_sel.min(idxs.len() - 1);
        let cur_turn = sess.steps[idxs[cur_pos]].turn;
        if forward {
            if let Some(pos) = idxs
                .iter()
                .enumerate()
                .skip(cur_pos + 1)
                .find(|(_, si)| sess.steps[**si].turn > cur_turn)
                .map(|(p, _)| p)
            {
                self.step_sel = pos;
            }
        } else if let Some(prev_turn) = idxs
            .iter()
            .take(cur_pos)
            .rev()
            .find(|si| sess.steps[**si].turn < cur_turn)
            .map(|si| sess.steps[*si].turn)
            && let Some(pos) = idxs
                .iter()
                .position(|si| sess.steps[*si].turn == prev_turn)
        {
            self.step_sel = pos;
        }
    }
}

struct PendingApproval {
    name: String,
    args: String,
    reply: mpsc::Sender<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReasonView {
    Hide,
    Tail,
    Full,
}

impl ReasonView {
    fn next(self) -> Self {
        match self {
            Self::Hide => Self::Tail,
            Self::Tail => Self::Full,
            Self::Full => Self::Hide,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Hide => Self::Full,
            Self::Tail => Self::Hide,
            Self::Full => Self::Tail,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Hide => "hide",
            Self::Tail => "tail",
            Self::Full => "full",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Hide => 0,
            Self::Tail => 1,
            Self::Full => 2,
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hide" | "off" | "none" => Some(Self::Hide),
            "tail" | "short" | "show" | "on" => Some(Self::Tail),
            "full" | "all" => Some(Self::Full),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verbosity {
    Minimal,
    Normal,
    Verbose,
}

impl Verbosity {
    fn next(self) -> Self {
        match self {
            Self::Minimal => Self::Normal,
            Self::Normal => Self::Verbose,
            Self::Verbose => Self::Minimal,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Minimal => Self::Verbose,
            Self::Normal => Self::Minimal,
            Self::Verbose => Self::Normal,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Minimal => "off",
            Self::Normal => "normal",
            Self::Verbose => "on",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Minimal => 0,
            Self::Normal => 1,
            Self::Verbose => 2,
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "minimal" | "quiet" => Some(Self::Minimal),
            "normal" | "default" => Some(Self::Normal),
            "on" | "verbose" | "full" => Some(Self::Verbose),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CopyTarget {
    Input,
    Entry(usize),
    Code {
        entry_idx: usize,
        block_idx: usize,
        code: String,
    },
}

type CopyKey = (usize, Option<usize>);

/// Compute `(fast_layer, high_at, rebase_at)` using the same watermark formula
/// as `TapeWindow` / upstream `TapeEngine`, so the sidebar stays accurate even
/// before the first LLM call.
fn compute_tape_bounds(n_ctx: u64, cfg: &CompressionConfig) -> (u64, u64, u64) {
    let win = n_ctx as i64;
    let low = cfg.watermarks.low.clamp(0.10, 0.95);
    let high = cfg.watermarks.high.clamp(low, 0.97);
    let hard = cfg.watermarks.hard.clamp(high, 0.98);
    let mut f = if cfg.fast_layer_tokens > 0 {
        cfg.fast_layer_tokens as i64
    } else {
        win
    };
    if f > 0 && win > 0 {
        f = f.min(win - win / 16);
    }
    let mut rebase_at = if f > 0 {
        ((f as f64) * hard) as i64
    } else if win > 0 {
        ((win as f64) * hard) as i64
    } else {
        0
    };
    if win > 0 && rebase_at > 0 {
        rebase_at = rebase_at.min((win - 1024).max(0));
    }
    let high_at = if f > 0 {
        ((f as f64) * high) as i64
    } else if rebase_at > 0 {
        ((rebase_at as f64) * (high / hard.max(0.01))) as i64
    } else {
        0
    };
    (f.max(0) as u64, high_at.max(0) as u64, rebase_at.max(0) as u64)
}

enum WorkerMsg {
    Event(AgentEvent),
    Done(RunOutcome, Vec<Message>, i64, u64),
    Compacted { before: i64, after: i64, changed: bool, snap: TapeSnapshot },
    Rebased { before: i64, after: i64, epoch: u64, snap: TapeSnapshot },
    ApprovalRequest { name: String, args: String, reply: mpsc::Sender<bool> },
    MazeCounts(u64, u64),
    HistoryLoaded(HistoryIndex),
    ProviderProbed {
        base_url: String,
        model: String,
        server_model: Option<String>,
        n_ctx: u64,
        vision: Option<bool>,
        models: Result<Vec<String>, String>,
    },
    ProviderTestResult(String),
    /// One live-server poll outcome (slots and/or metrics) from the #61 poller.
    ServerStatus(server_status::ServerUpdate),
}

fn fmt_tok(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", (n as f64) / 1000.0)
    } else {
        n.to_string()
    }
}

fn fmt_secs(secs: f32) -> String {
    let s = secs.max(0.0);
    if s < 60.0 {
        format!("{s:.1}s")
    } else if s < 3600.0 {
        let total = s as u64;
        format!("{}m{:02}s", total / 60, total % 60)
    } else {
        let total = s as u64;
        format!("{}h{:02}m{:02}s", total / 3600, (total % 3600) / 60, total % 60)
    }
}

fn fmt_ms(ms: u64) -> String {
    if ms >= 60_000 {
        fmt_secs(ms as f32 / 1000.0)
    } else if ms >= 1000 {
        format!("{:.1}s", (ms as f64) / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

#[cfg(windows)]
fn clock_hhmmss() -> String {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTimeWin {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }
    let mut st = SystemTimeWin::default();
    // SAFETY: `st` is a valid, properly aligned writable `SYSTEMTIME` struct.
    unsafe { GetLocalTime(&mut st) };
    format!("{:02}:{:02}:{:02}", st.hour, st.minute, st.second)
}

#[cfg(not(windows))]
fn clock_hhmmss() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() % 86_400)
        .unwrap_or(0);
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MazeRowKind {
    Curated,
    Thought,
    Turn,
    Linked,
}

#[derive(Debug, Clone)]
struct MazeRow {
    kind: MazeRowKind,
    id: Option<i64>,
    label: String,
    score: Option<f64>,
    snippet: String,
}

enum Entry {
    Welcome,
    User { text: String, clock: String },
    Assistant { text: String, ms: u64 },
    Reasoning { text: String, ms: u64, resolved: bool },
    Tool {
        name: String,
        args: String,
        result: Option<(bool, String, u64)>,
    },
    Memory {
        chars: usize,
        text: String,
        rows: Vec<MazeRow>,
        ms: u64,
    },
    Notice(String),
    Error(String),
}

/// UTF-8 safe single-line input buffer with byte-aligned cursor and history.
#[derive(Debug, Default)]
struct InputState {
    text: String,
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    draft: String,
}

impl InputState {
    fn insert_char(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.history_idx = None;
    }

    fn insert_str(&mut self, s: &str) {
        let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
        self.history_idx = None;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
    }

    fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = self.text[self.cursor..]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
        self.text.drain(self.cursor..self.cursor + next);
    }

    fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
    }

    fn move_right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let step = self.text[self.cursor..]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
        self.cursor += step;
    }

    fn move_home(&mut self) {
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.cursor = self.text.len();
    }

    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.history_idx = None;
    }

    fn take(&mut self) -> String {
        let out = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.history_idx = None;
        self.draft.clear();
        let trimmed = out.trim();
        if !trimmed.is_empty() && self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(trimmed.to_owned());
        }
        out
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_idx {
            None => {
                self.draft = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next_idx);
        self.text = self.history[next_idx].clone();
        self.cursor = self.text.len();
    }

    fn history_next(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 < self.history.len() {
            let next = idx + 1;
            self.history_idx = Some(next);
            self.text = self.history[next].clone();
        } else {
            self.history_idx = None;
            self.text = std::mem::take(&mut self.draft);
        }
        self.cursor = self.text.len();
    }

    fn line_count(&self) -> usize {
        self.text.split('\n').count().max(1)
    }

    fn cursor_line_col(&self) -> (usize, usize) {
        let before = &self.text[..self.cursor];
        let line = before.bytes().filter(|&b| b == b'\n').count();
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let col = UnicodeWidthStr::width(&before[line_start..]);
        (line, col)
    }

    #[cfg(test)]
    fn display_cursor_col(&self) -> usize {
        UnicodeWidthStr::width(&self.text[..self.cursor])
    }

    fn tab_complete_slash(&mut self) {
        if !self.text.starts_with('/') || self.text.contains(char::is_whitespace) {
            return;
        }
        let matches: Vec<&str> = SLASH_COMMANDS
            .iter()
            .copied()
            .filter(|cmd| cmd.starts_with(self.text.as_str()))
            .collect();
        if let Some(&first) = matches.first() {
            if self.text == first && matches.len() > 1 {
                // Already exact match with more options; stay put.
                return;
            }
            self.text = first.to_owned();
            self.cursor = self.text.len();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SlashCmd {
    Help,
    Interrupt,
    Clear,
    Compact,
    Context,
    Confirm,
    Tools(Option<String>),
    Status,
    Sidebar,
    Learn(Option<String>),
    Log(Option<String>),
    Desktop(Option<String>),
    Mcp,
    Metrics,
    Slots,
    Pin(String),
    Plan(Option<String>),
    Rebase(Option<String>),
    Retry,
    Tab(Option<String>),
    Turns(Option<String>),
    Skills(Option<String>),
    Sessions,
    History(Option<String>),
    Resume(String),
    Copy,
    Save(String),
    Cron(Option<String>),
    Doctor,
    Gateway(Option<String>),
    Model(Option<String>),
    Provider(Option<String>),
    Effort(Option<String>),
    Reasoning(Option<String>),
    Verbose(Option<String>),
    Skin(Option<String>),
    Maze(String),
    Web(Option<String>),
    Quit,
}

fn parse_slash(raw: &str) -> Option<SlashCmd> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    let arg = parts.next().map(str::trim).filter(|s| !s.is_empty());
    match head {
        "/help" => Some(SlashCmd::Help),
        "/interrupt" => Some(SlashCmd::Interrupt),
        "/clear" | "/new" => Some(SlashCmd::Clear),
        "/compact" => Some(SlashCmd::Compact),
        "/context" => Some(SlashCmd::Context),
        "/confirm" => Some(SlashCmd::Confirm),
        "/tools" => Some(SlashCmd::Tools(arg.map(str::to_owned))),
        "/status" => Some(SlashCmd::Status),
        "/sidebar" => Some(SlashCmd::Sidebar),
        "/learn" => Some(SlashCmd::Learn(arg.map(str::to_owned))),
        "/log" => Some(SlashCmd::Log(arg.map(str::to_owned))),
        "/desktop" => Some(SlashCmd::Desktop(arg.map(str::to_owned))),
        "/mcp" => Some(SlashCmd::Mcp),
        "/metrics" => Some(SlashCmd::Metrics),
        "/slots" => Some(SlashCmd::Slots),
        "/pin" => arg.map(|n| SlashCmd::Pin(n.to_owned())),
        "/plan" => Some(SlashCmd::Plan(arg.map(str::to_owned))),
        "/rebase" => Some(SlashCmd::Rebase(arg.map(str::to_owned))),
        "/retry" => Some(SlashCmd::Retry),
        "/tab" => Some(SlashCmd::Tab(arg.map(str::to_owned))),
        "/turns" => Some(SlashCmd::Turns(arg.map(str::to_owned))),
        "/skills" => Some(SlashCmd::Skills(arg.map(str::to_owned))),
        "/sessions" => Some(SlashCmd::Sessions),
        "/history" => Some(SlashCmd::History(arg.map(str::to_owned))),
        "/resume" => arg.map(|id| SlashCmd::Resume(id.to_owned())),
        "/copy" => Some(SlashCmd::Copy),
        "/save" => arg.map(|p| SlashCmd::Save(p.to_owned())),
        "/cron" => Some(SlashCmd::Cron(arg.map(str::to_owned))),
        "/doctor" => Some(SlashCmd::Doctor),
        "/gateway" => Some(SlashCmd::Gateway(arg.map(str::to_owned))),
        "/model" => Some(SlashCmd::Model(arg.map(str::to_owned))),
        "/provider" => Some(SlashCmd::Provider(arg.map(str::to_owned))),
        "/effort" => Some(SlashCmd::Effort(arg.map(str::to_owned))),
        "/reasoning" => Some(SlashCmd::Reasoning(arg.map(str::to_owned))),
        "/verbose" => Some(SlashCmd::Verbose(arg.map(str::to_owned))),
        "/skin" => Some(SlashCmd::Skin(arg.map(str::to_owned))),
        "/maze" => arg.map(|q| SlashCmd::Maze(q.to_owned())),
        "/web" => Some(SlashCmd::Web(arg.map(str::to_owned))),
        "/quit" | "/exit" => Some(SlashCmd::Quit),
        _ => None,
    }
}

fn theme_window_rgb(th: &Theme) -> (u8, u8, u8) {
    if let Color::Rgb(r, g, b) = th.bg {
        (r, g, b)
    } else if let Color::Rgb(r, g, b) = th.bar_bg {
        (r, g, b)
    } else {
        (0x10, 0x05, 0x1C)
    }
}

#[cfg(any(windows, test))]
fn theme_border_rgb(th: &Theme) -> (u8, u8, u8) {
    if let Color::Rgb(r, g, b) = th.border {
        (r, g, b)
    } else {
        (0xB0, 0x26, 0xFF)
    }
}

#[cfg(windows)]
fn rgb_to_colorref(rgb: (u8, u8, u8)) -> u32 {
    (rgb.0 as u32) | ((rgb.1 as u32) << 8) | ((rgb.2 as u32) << 16)
}

#[cfg(windows)]
fn apply_windows_console_chrome(bg: (u8, u8, u8), border: (u8, u8, u8), is_dark: bool) {
    use std::ffi::c_void;

    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;
    const IMAGE_ICON: u32 = 1;
    const LR_DEFAULTSIZE: u32 = 0x0040;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_CAPTION_COLOR: u32 = 35;

    unsafe extern "system" {
        fn GetConsoleWindow() -> *mut c_void;
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        fn LoadImageW(
            h_inst: *mut c_void,
            name: *const u16,
            r#type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> *mut c_void;
        fn SendMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    unsafe {
        let hwnd = GetConsoleWindow();
        if hwnd.is_null() {
            return;
        }
        let dark_val: i32 = i32::from(is_dark);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_val as *const i32).cast::<c_void>(),
            std::mem::size_of::<i32>() as u32,
        );
        let caption = rgb_to_colorref(bg);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&caption as *const u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
        let bcol = rgb_to_colorref(border);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&bcol as *const u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
        // Set window icon from embedded PE resource ID 1 (assets/ariadne.ico via winresource).
        let hinst = GetModuleHandleW(std::ptr::null());
        if !hinst.is_null() {
            let icon = LoadImageW(
                hinst,
                std::ptr::without_provenance::<u16>(1),
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE,
            );
            if !icon.is_null() {
                let _ = SendMessageW(hwnd, WM_SETICON, ICON_SMALL, icon as isize);
                let _ = SendMessageW(hwnd, WM_SETICON, ICON_BIG, icon as isize);
            }
        }
    }
}

fn apply_window_chrome(th: &Theme) {
    let bg = theme_window_rgb(th);
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]11;#{:02x}{:02x}{:02x}\x07", bg.0, bg.1, bg.2);
    let _ = out.flush();
    #[cfg(windows)]
    apply_windows_console_chrome(bg, theme_border_rgb(th), th.skin != Skin::Paper);
}

fn reset_window_chrome() {
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]111\x07");
    let _ = out.flush();
}

struct TerminalGuard {
    terminal: DefaultTerminal,
    #[cfg(windows)]
    prev_out_cp: u32,
    #[cfg(windows)]
    prev_in_cp: u32,
}

impl TerminalGuard {
    fn enter() -> Self {
        #[cfg(windows)]
        let (prev_out_cp, prev_in_cp) = {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetConsoleOutputCP() -> u32;
                fn SetConsoleOutputCP(w_code_page_id: u32) -> i32;
                fn GetConsoleCP() -> u32;
                fn SetConsoleCP(w_code_page_id: u32) -> i32;
            }
            unsafe {
                let prev_out = GetConsoleOutputCP();
                let prev_in = GetConsoleCP();
                let _ = SetConsoleOutputCP(65001);
                let _ = SetConsoleCP(65001);
                (prev_out, prev_in)
            }
        };
        let terminal = ratatui::init();
        #[cfg(not(windows))]
        let _ = execute!(
            std::io::stdout(),
            SetTitle("△ Ariadne"),
            EnableMouseCapture,
            EnableBracketedPaste
        );
        #[cfg(windows)]
        let _ = execute!(std::io::stdout(), SetTitle("△ Ariadne"), EnableMouseCapture);
        Self {
            terminal,
            #[cfg(windows)]
            prev_out_cp,
            #[cfg(windows)]
            prev_in_cp,
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        reset_window_chrome();
        #[cfg(not(windows))]
        let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
        #[cfg(windows)]
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        ratatui::restore();
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetConsoleOutputCP(w_code_page_id: u32) -> i32;
                fn SetConsoleCP(w_code_page_id: u32) -> i32;
            }
            unsafe {
                if self.prev_out_cp != 0 {
                    let _ = SetConsoleOutputCP(self.prev_out_cp);
                }
                if self.prev_in_cp != 0 {
                    let _ = SetConsoleCP(self.prev_in_cp);
                }
            }
        }
    }
}

type RenderConfigKey = (usize, usize, u8, usize, usize);

struct CachedEntry {
    fp: u64,
    lines: Vec<Line<'static>>,
    line_voffsets: Vec<usize>,
    total_vrows: usize,
    hits: Vec<(usize, usize, CopyTarget)>,
}

fn visual_row_count(line: &Line<'static>, width: usize) -> usize {
    let w_cap = width.max(1);
    if line.width() <= w_cap {
        1
    } else {
        wrap_spans_to_width(line.spans.clone(), w_cap).len().max(1)
    }
}

fn build_cached_entry(
    fp: u64,
    lines: Vec<Line<'static>>,
    raw_hits: Vec<(usize, usize, CopyTarget)>,
    inner_width: usize,
) -> CachedEntry {
    let w_cap = inner_width.max(1);
    let mut line_voffsets = Vec::with_capacity(lines.len());
    let mut total_vrows = 0usize;
    for l in &lines {
        line_voffsets.push(total_vrows);
        total_vrows += visual_row_count(l, w_cap);
    }
    let hits = raw_hits
        .into_iter()
        .filter_map(|(line_idx, col, target)| {
            line_voffsets
                .get(line_idx)
                .map(|&voff| (voff, col, target))
        })
        .collect();
    CachedEntry {
        fp,
        lines,
        line_voffsets,
        total_vrows,
        hits,
    }
}

struct TuiState {
    entries: Vec<Entry>,
    input: InputState,
    theme: Theme,
    busy: bool,
    busy_since: Option<Instant>,
    turn_chars: usize,
    spinner_tick: usize,
    reason_view: ReasonView,
    verbosity: Verbosity,
    show_help_modal: bool,
    tab: Tab,
    opt_sel: usize,
    tab_hits: Vec<(u16, u16, Tab)>,
    copy_hits: Vec<(u16, u16, CopyTarget)>,
    history_hits: Vec<(u16, usize, bool)>,
    copy_flash: Option<(CopyKey, Instant)>,
    transient_note: Option<(String, bool, Instant)>,
    entry_cache_key: Option<RenderConfigKey>,
    entry_cache: Vec<Option<CachedEntry>>,
    skin_path: std::path::PathBuf,
    sidebar_override: Option<bool>,
    auto_scroll: bool,
    scroll: usize,
    max_scroll: usize,
    status_note: String,
    tool_list: Vec<String>,
    tool_specs: Vec<(String, String, String, Value)>,
    logbook: Logbook,
    desktop_budget: Option<DesktopActionBudget>,
    turns_completed: usize,
    tool_ok: usize,
    tool_err: usize,
    chars_streamed: usize,
    last_turn_secs: f32,
    recent_tools: Vec<(String, bool, u64)>,
    tool_started_at: Option<Instant>,
    model: String,
    effort: String,
    base_url: String,
    api_key: String,
    cwd: String,
    desktop_ready: bool,
    maze_ready: bool,
    maze_counts: Option<(u64, u64)>,
    maze_client: Option<Arc<MazeClient>>,
    catalogue: Arc<Catalogue>,
    ledger: Option<Ledger>,
    session_id: String,
    session_created: u64,
    active_plan: Option<(u32, String)>,
    est_tokens: i64,
    n_ctx: u64,
    rebase_at: u64,
    high_at: u64,
    fast_layer: u64,
    tape_level: &'static str,
    rebases: u64,
    epoch: u64,
    msg_count: usize,
    calls_total: usize,
    deferred_tools: usize,
    last_metrics: CallMetrics,
    tps_hist: Vec<f64>,
    read_only: bool,
    confirm_mode: bool,
    pending_approval: Option<PendingApproval>,
    mcp_tools: usize,
    cron_jobs: usize,
    sessions_dir: std::path::PathBuf,
    cron_dir: std::path::PathBuf,
    gateway_dir: std::path::PathBuf,
    history_path: std::path::PathBuf,
    home: AriadneHome,
    cfg: Config,
    web_url: Option<String>,
    prompt_queue: Arc<Mutex<VecDeque<String>>>,
    last_prompt: Option<String>,
    max_turns: usize,
    current_iter: usize,
    turn_tool_calls: usize,
    subagents: SubagentStore,
    todos: TodoStore,
    agents_md: Vec<AgentsMdEntry>,
    base_model_cfg: ModelConfig,
    provider_store: ProviderStore,
    active_model: SharedModelConfig,
    available_models: Vec<String>,
    active_modal: Option<ActiveModal>,
    slots_snapshot: Option<server_status::Snapshot<Vec<server_status::SlotRow>>>,
    metrics_snapshot: Option<server_status::Snapshot<Vec<server_status::MetricSample>>>,
    slots_issue: Option<server_status::PollFailure>,
    metrics_issue: Option<server_status::PollFailure>,
    history: HistoryBrowserState,
    history_tx: Option<mpsc::Sender<WorkerMsg>>,
}

impl TuiState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        model: String,
        base_url: String,
        api_key: String,
        info: RuntimeInfo,
        tool_list: Vec<String>,
        ledger: Option<Ledger>,
        sessions_dir: std::path::PathBuf,
        cron_dir: std::path::PathBuf,
        gateway_dir: std::path::PathBuf,
        history_path: std::path::PathBuf,
        home: AriadneHome,
        cfg: Config,
        resumed: Option<&Session>,
        confirm_mode: bool,
        n_ctx: u64,
    ) -> Self {
        let cwd = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "unknown".to_owned());
        let (session_id, session_created, mut entries) = match resumed {
            Some(s) => {
                let mut e = vec![
                    Entry::Welcome,
                    Entry::Notice(format!("resumed session {} ({} messages)", s.id, s.messages.len())),
                ];
                for m in &s.messages {
                    match m.role.as_str() {
                        "user" => {
                            let body = if let Some(after) = m.content.find("</memory-context>") {
                                m.content[after + "</memory-context>".len()..].trim()
                            } else {
                                m.content.as_str()
                            };
                            e.push(Entry::User {
                                text: body.to_owned(),
                                clock: String::new(),
                            });
                        }
                        "assistant" if !m.content.is_empty() => {
                            e.push(Entry::Assistant {
                                text: m.content.clone(),
                                ms: 0,
                            });
                        }
                        _ => {}
                    }
                }
                (s.id.clone(), s.created_unix, e)
            }
            None => (new_session_id(), now_unix(), vec![Entry::Welcome]),
        };
        let _ = &mut entries;
        let input = InputState {
            history: load_history(&history_path),
            ..Default::default()
        };
        let skin_path = history_path.with_file_name("skin.txt");
        let initial_skin = std::fs::read_to_string(&skin_path)
            .ok()
            .and_then(|s| Skin::parse(&s))
            .or_else(|| Skin::parse(&cfg.display.skin))
            .unwrap_or(Skin::Neural);
        let initial_reason_view = if !cfg.display.show_reasoning {
            ReasonView::Hide
        } else {
            ReasonView::Tail
        };
        let initial_verbosity = match cfg.display.verbose.trim().to_ascii_lowercase().as_str() {
            "off" | "minimal" => Verbosity::Minimal,
            "full" | "on" | "verbose" => Verbosity::Verbose,
            _ => Verbosity::Normal,
        };
        let init_msgs = resumed.map_or(0, |s| s.messages.len());
        let max_turns = cfg.agent.max_iterations;
        let base_model_cfg = Config::load_or_default(&home.config_file())
            .map(|c| c.model)
            .unwrap_or_else(|_| cfg.model.clone());
        let provider_store =
            ProviderStore::load_or_default(&home.providers_file()).unwrap_or_default();
        let active_model = Arc::clone(&info.active_model);
        let logbook = Logbook::for_config(&home.logs(), &cfg.logging);
        let desktop_budget = info.desktop_budget.clone();
        let init_status = if info.agents_md.is_empty() {
            "idle".to_owned()
        } else {
            let total_bytes: usize = info.agents_md.iter().map(|e| e.bytes).sum();
            format!("loaded AGENTS.md ({total_bytes} bytes)")
        };
        let (fast_layer, high_at, rebase_at) = compute_tape_bounds(n_ctx, &cfg.compression);
        Self {
            entries,
            input,
            theme: initial_skin.theme(),
            busy: false,
            busy_since: None,
            turn_chars: 0,
            spinner_tick: 0,
            reason_view: initial_reason_view,
            verbosity: initial_verbosity,
            show_help_modal: false,
            tab: Tab::Chat,
            opt_sel: 0,
            tab_hits: Vec::new(),
            copy_hits: Vec::new(),
            history_hits: Vec::new(),
            copy_flash: None,
            transient_note: None,
            entry_cache_key: None,
            entry_cache: Vec::new(),
            skin_path,
            sidebar_override: None,
            auto_scroll: true,
            scroll: 0,
            max_scroll: 0,
            status_note: init_status,
            tool_list,
            tool_specs: Vec::new(),
            logbook,
            desktop_budget,
            turns_completed: 0,
            tool_ok: 0,
            tool_err: 0,
            chars_streamed: 0,
            last_turn_secs: 0.0,
            recent_tools: Vec::new(),
            tool_started_at: None,
            model,
            effort: String::new(),
            base_url,
            api_key,
            cwd,
            desktop_ready: info.desktop_ready,
            maze_ready: info.maze_ready,
            maze_counts: None,
            maze_client: info.maze_client,
            catalogue: info.catalogue,
            ledger,
            session_id,
            session_created,
            active_plan: None,
            est_tokens: 0,
            n_ctx,
            rebase_at,
            high_at,
            fast_layer,
            tape_level: "ok",
            rebases: 0,
            epoch: 0,
            msg_count: init_msgs,
            calls_total: 0,
            deferred_tools: info.deferred_tools,
            last_metrics: CallMetrics::default(),
            tps_hist: Vec::new(),
            read_only: info.read_only,
            confirm_mode,
            pending_approval: None,
            mcp_tools: info.mcp_tools,
            cron_jobs: info.cron_jobs,
            subagents: info.subagents,
            todos: info.todos,
            agents_md: info.agents_md,
            base_model_cfg,
            provider_store,
            active_model,
            available_models: Vec::new(),
            active_modal: None,
            slots_snapshot: None,
            metrics_snapshot: None,
            slots_issue: None,
            metrics_issue: None,
            history: HistoryBrowserState::default(),
            history_tx: None,
            sessions_dir,
            cron_dir,
            gateway_dir,
            history_path,
            home,
            cfg,
            web_url: None,
            prompt_queue: Arc::new(Mutex::new(VecDeque::new())),
            last_prompt: None,
            max_turns,
            current_iter: 0,
            turn_tool_calls: 0,
        }
    }

    fn persist_transcript(&self, messages: Vec<Message>) {
        // Reuse the persisted session's dd-... key across rewrites so repeated turns do
        // not orphan stale index entries; empty on first save (save_session backfills).
        let prior_key = load_session(&self.sessions_dir, &self.session_id)
            .map(|s| s.session_key)
            .unwrap_or_default();
        let session = Session {
            id: self.session_id.clone(),
            session_key: prior_key,
            created_unix: self.session_created,
            updated_unix: now_unix(),
            model: self.model.clone(),
            title: derive_title(&messages),
            messages,
        };
        let _ = save_session(&self.sessions_dir, &session);
    }

    fn sidebar_visible(&self, width: u16) -> bool {
        match self.sidebar_override {
            Some(v) => v && width >= 72,
            None => width >= SIDEBAR_AUTO_MIN_WIDTH,
        }
    }

    fn last_assistant_text(&self) -> Option<&str> {
        self.entries.iter().rev().find_map(|e| match e {
            Entry::Assistant { text, .. } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
    }

    fn set_skin(&mut self, skin: Skin) {
        self.theme = skin.theme();
        let _ = write_file_atomic(&self.skin_path, skin.name());
        apply_window_chrome(&self.theme);
    }

    fn export_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "# Ariadne Session\n\n- Model: `{}`\n- Endpoint: `{}`\n- Working dir: `{}`\n\n---\n\n",
            self.model, self.base_url, self.cwd
        ));
        for entry in &self.entries {
            match entry {
                Entry::Welcome => {}
                Entry::User { text, .. } => out.push_str(&format!("## User\n\n{text}\n\n")),
                Entry::Assistant { text, .. } => out.push_str(&format!("## Ariadne\n\n{text}\n\n")),
                Entry::Reasoning { text, .. } => {
                    if self.reason_view != ReasonView::Hide {
                        out.push_str(&format!("> *Thinking:* {text}\n\n"));
                    }
                }
                Entry::Tool { name, args, result } => {
                    out.push_str(&format!("- **call `{name}`** `{args}`\n"));
                    if let Some((ok, output, _)) = result {
                        let badge = if *ok { "ok" } else { "err" };
                        out.push_str(&format!("  - `{badge}` `{name}`: {output}\n\n"));
                    } else {
                        out.push('\n');
                    }
                }
                Entry::Memory { chars, text, .. } => {
                    out.push_str(&format!("> *MazeMaker ({chars} chars):* {text}\n\n"));
                }
                Entry::Notice(t) => out.push_str(&format!("*{t}*\n\n")),
                Entry::Error(t) => out.push_str(&format!("**Error:** {t}\n\n")),
            }
        }
        out
    }

    fn apply_agent_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::TurnStarted { iteration } => {
                self.current_iter = iteration;
                self.status_note = format!("step {iteration}/{}", self.max_turns);
            }
            AgentEvent::Content(chunk) => {
                let n = chunk.chars().count();
                self.turn_chars += n;
                self.chars_streamed += n;
                let elapsed = self
                    .busy_since
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                if let Some(Entry::Reasoning { resolved, ms, .. }) = self.entries.last_mut()
                    && !*resolved
                {
                    *resolved = true;
                    if *ms == 0 {
                        *ms = elapsed;
                    }
                }
                if let Some(Entry::Assistant { text, .. }) = self.entries.last_mut() {
                    text.push_str(&chunk);
                } else {
                    self.entries.push(Entry::Assistant {
                        text: chunk,
                        ms: 0,
                    });
                }
            }
            AgentEvent::Reasoning(chunk) => {
                if let Some(Entry::Reasoning { text, resolved, .. }) = self.entries.last_mut()
                    && !*resolved
                {
                    text.push_str(&chunk);
                } else {
                    self.entries.push(Entry::Reasoning {
                        text: chunk,
                        ms: 0,
                        resolved: false,
                    });
                }
            }
            AgentEvent::ToolCallStarted { name } => {
                self.status_note = format!("tool: {name}...");
            }
            AgentEvent::ToolCall { name, arguments, .. } => {
                self.turn_tool_calls += 1;
                self.tool_started_at = Some(Instant::now());
                let safe_args = redact_desktop_args(&name, &arguments);
                self.logbook
                    .debug("tool", &format!("call {name} args={}", clip_chars(&safe_args, 240)));
                let mut f = serde_json::Map::new();
                f.insert("tool".to_owned(), json!(name));
                f.insert("args".to_owned(), json!(clip_preview(&safe_args, 240)));
                self.logbook
                    .write_jsonl("INFO", "tool", "call", Some(&self.session_id), f);
                let summary = summarize_tool_args(&name, &safe_args);
                self.entries.push(Entry::Tool {
                    name,
                    args: summary,
                    result: None,
                });
            }
            AgentEvent::ToolResult { name, ok, output, .. } => {
                let ms = self
                    .tool_started_at
                    .take()
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                if ok {
                    self.tool_ok += 1;
                } else {
                    self.tool_err += 1;
                }
                self.recent_tools.push((name.clone(), ok, ms));
                if self.recent_tools.len() > 10 {
                    self.recent_tools.remove(0);
                }
                if let Some(ref ledger) = self.ledger {
                    let _ = ledger.record(RecordKind::ToolOutcome {
                        name: name.clone(),
                        ok,
                        duration_ms: ms,
                    });
                }
                let mut f = serde_json::Map::new();
                f.insert("tool".to_owned(), json!(name));
                f.insert("ok".to_owned(), json!(ok));
                f.insert("ms".to_owned(), json!(ms));
                let lvl = if ok { "INFO" } else { "ERROR" };
                self.logbook
                    .write_jsonl(lvl, "tool", "done", Some(&self.session_id), f);
                let summary = summarize_tool_result(&name, ok, &output);
                if let Some(Entry::Tool { result, .. }) = self.entries.iter_mut().rev().find(|e| {
                    matches!(e, Entry::Tool { name: n, result: None, .. } if n == &name)
                }) {
                    *result = Some((ok, summary, ms));
                } else {
                    self.entries.push(Entry::Tool {
                        name,
                        args: String::new(),
                        result: Some((ok, summary, ms)),
                    });
                }
            }
            AgentEvent::Retry { attempt, wait_ms, reason } => {
                self.entries.push(Entry::Notice(format!(
                    "retry #{attempt} in {wait_ms}ms: {reason}"
                )));
            }
            AgentEvent::Metrics(m) => {
                self.calls_total += 1;
                if m.gen_tps > 0.0 {
                    self.tps_hist.push(m.gen_tps);
                    if self.tps_hist.len() > 16 {
                        self.tps_hist.remove(0);
                    }
                }
                let mut f = serde_json::Map::new();
                f.insert("in_tokens".to_owned(), json!(m.prompt_tokens));
                f.insert("out_tokens".to_owned(), json!(m.completion_tokens));
                f.insert("cached_tokens".to_owned(), json!(m.cached_tokens));
                f.insert("ms".to_owned(), json!(m.latency_ms));
                self.logbook
                    .write_jsonl("INFO", "wire", "done", Some(&self.session_id), f);
                self.last_metrics = m;
            }
            AgentEvent::MemoryRecalled { chars, summary } => {
                let rows = parse_maze_rows(&summary);
                let text = format_maze_memories(&summary).unwrap_or(summary);
                let ms = self
                    .busy_since
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                self.entries.push(Entry::Memory { chars, text, rows, ms });
            }
            AgentEvent::Steered(prompts) => {
                let n = prompts.len();
                for p in prompts {
                    self.entries.push(Entry::User {
                        text: p,
                        clock: clock_hhmmss(),
                    });
                }
                self.entries.push(Entry::Notice(format!(
                    "steered · {n} prompt{} entered this turn",
                    if n == 1 { "" } else { "s" }
                )));
                self.auto_scroll = true;
            }
            AgentEvent::WindowAdjusted { window } => {
                if window > 0 {
                    self.n_ctx = window as u64;
                }
                self.entries.push(Entry::Notice(format!(
                    "⟲ context tape adjusted to fit window={window}"
                )));
            }
            AgentEvent::TapeUpdated(snap) => {
                self.est_tokens = snap.tokens;
                self.epoch = snap.epoch;
                self.msg_count = snap.msg_count;
                self.rebase_at = snap.rebase_at.max(0) as u64;
                self.high_at = snap.high_at.max(0) as u64;
                self.fast_layer = snap.fast_layer.max(0) as u64;
                self.tape_level = snap.level;
                self.rebases = snap.rebases;
                if snap.window > 0 && self.n_ctx == 0 {
                    self.n_ctx = snap.window as u64;
                }
            }
            AgentEvent::Finished { iterations } => {
                self.turns_completed += 1;
                let ms = self
                    .busy_since
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(0);
                if let Some(t) = self.busy_since {
                    self.last_turn_secs = t.elapsed().as_secs_f32();
                }
                let card_ms = if self.last_metrics.latency_ms > 0 {
                    self.last_metrics.latency_ms
                } else {
                    ms
                };
                for e in self.entries.iter_mut().rev() {
                    match e {
                        Entry::Assistant { ms: ams, .. } if *ams == 0 => {
                            *ams = card_ms;
                            break;
                        }
                        Entry::Reasoning { resolved, ms: rms, .. } if !*resolved => {
                            *resolved = true;
                            if *rms == 0 {
                                *rms = ms;
                            }
                        }
                        Entry::User { .. } => break,
                        _ => {}
                    }
                }
                if let Some(ref ledger) = self.ledger {
                    let _ = ledger.record(RecordKind::TurnEnd {
                        iterations: iterations as u32,
                        ok: true,
                        duration_ms: ms,
                    });
                }
                self.status_note = format!(
                    "done ({iterations} turn{} · {:.1}s)",
                    if iterations == 1 { "" } else { "s" },
                    self.last_turn_secs
                );
            }
            AgentEvent::Interrupted => {
                self.entries.push(Entry::Notice("interrupted".to_owned()));
                self.status_note = "interrupted".to_owned();
            }
            AgentEvent::Error(msg) => {
                let mut f = serde_json::Map::new();
                f.insert("error".to_owned(), json!(clip_preview(&msg, 240)));
                self.logbook
                    .write_jsonl("ERROR", "agent", "error", Some(&self.session_id), f);
                self.entries.push(Entry::Error(msg));
                self.status_note = "error".to_owned();
            }
        }
    }

    fn scroll_up(&mut self, lines: usize) {
        self.auto_scroll = false;
        self.scroll = self.scroll.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        let next = self.scroll.saturating_add(lines);
        if next >= self.max_scroll {
            self.scroll = self.max_scroll;
            self.auto_scroll = true;
        } else {
            self.scroll = next;
        }
    }

    fn build_splash(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let th = &self.theme;
        let w = width as usize;
        let h = height as usize;
        let logo_w = UnicodeWidthStr::width(LOGO[0]);
        let pad_left = |tw: usize| " ".repeat(w.saturating_sub(tw) / 2);

        let mut lines = Vec::new();
        if h < 10 || w < logo_w + 2 {
            let top = h / 2;
            for _ in 0..top {
                lines.push(Line::raw(""));
            }
            lines.push(Line::from(vec![
                Span::raw(pad_left(UnicodeWidthStr::width(WELCOME_TEXT))),
                Span::styled(
                    WELCOME_TEXT,
                    Style::default().fg(th.accent).add_modifier(Modifier::ITALIC),
                ),
            ]));
            return lines;
        }

        let top = h.saturating_sub(10) / 2;
        for _ in 0..top {
            lines.push(Line::raw(""));
        }
        let lx = pad_left(logo_w);
        for row in LOGO {
            let mut spans = Vec::with_capacity(row.len() + 1);
            spans.push(Span::raw(lx.clone()));
            spans.extend(tri_gradient_spans(row, th.border, th.title, th.gold, true));
            lines.push(Line::from(spans));
        }
        lines.push(Line::raw(""));
        let sub = format!(
            "ariadne agent harness  ·  {}",
            clean_model_display_name(&self.model)
        );
        lines.push(Line::from(vec![
            Span::raw(pad_left(UnicodeWidthStr::width(sub.as_str()))),
            Span::styled(sub, Style::default().fg(th.muted)),
        ]));
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::raw(pad_left(UnicodeWidthStr::width(WELCOME_TEXT))),
            Span::styled(
                WELCOME_TEXT,
                Style::default().fg(th.accent).add_modifier(Modifier::ITALIC),
            ),
        ]));
        lines.push(Line::raw(""));
        let hint = "enter send  ·  esc interrupt  ·  ↑↓ history  ·  pgup/pgdn scroll  ·  /help";
        lines.push(Line::from(vec![
            Span::raw(pad_left(UnicodeWidthStr::width(hint))),
            Span::styled(hint, Style::default().fg(th.muted)),
        ]));
        lines
    }

    fn active_tool_count(&self) -> usize {
        self.tool_list.len().saturating_sub(self.deferred_tools)
    }

    fn set_transient_note(&mut self, msg: impl Into<String>, is_err: bool) {
        let msg = msg.into();
        self.status_note = msg.clone();
        self.transient_note = Some((msg, is_err, Instant::now()));
    }

    fn copy_badge(&self, key: CopyKey) -> (&'static str, Style) {
        let flashed = self
            .copy_flash
            .is_some_and(|(k, at)| k == key && at.elapsed() < Duration::from_millis(1500));
        if flashed {
            (
                "✓",
                Style::default()
                    .fg(self.theme.ok)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (
                "❐",
                Style::default()
                    .fg(self.theme.border)
                    .add_modifier(Modifier::BOLD),
            )
        }
    }

    #[cfg(test)]
    fn build_lines(&self, body_width: usize) -> (Vec<Line<'static>>, Vec<(usize, usize, CopyTarget)>) {
        let box_w = body_width.max(30);
        let mut lines = Vec::new();
        let mut raw_hits: Vec<(usize, usize, CopyTarget)> = Vec::new();
        let mut turn_num = 0usize;
        let tool_max_rows = match self.verbosity {
            Verbosity::Minimal => 2,
            Verbosity::Normal => 6,
            Verbosity::Verbose => 24,
        };
        let mem_max_rows = match self.verbosity {
            Verbosity::Minimal => 5,
            Verbosity::Normal => 10,
            Verbosity::Verbose => 24,
        };
        for (entry_idx, entry) in self.entries.iter().enumerate() {
            if matches!(entry, Entry::User { .. }) {
                turn_num += 1;
            }
            let base = lines.len();
            let (e_lines, e_hits) =
                self.build_entry_lines(entry_idx, entry, turn_num, box_w, tool_max_rows, mem_max_rows);
            lines.extend(e_lines);
            for (l_idx, col, target) in e_hits {
                raw_hits.push((base + l_idx, col, target));
            }
        }
        lines.extend(self.build_busy_tail());
        (lines, raw_hits)
    }

    fn build_entry_lines(
        &self,
        entry_idx: usize,
        entry: &Entry,
        turn_num: usize,
        box_w: usize,
        tool_max_rows: usize,
        mem_max_rows: usize,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize, CopyTarget)>) {
        let th = &self.theme;
        let mut lines = Vec::new();
        let mut raw_hits: Vec<(usize, usize, CopyTarget)> = Vec::new();
        let (badge_g, badge_st) = self.copy_badge((entry_idx, None));
        let badge_w = UnicodeWidthStr::width(badge_g);
        match entry {
                Entry::Welcome => {}
                Entry::User { text, clock } => {
                    if turn_num > 1 {
                        let label = format!(" turn {turn_num} ");
                        let lw = UnicodeWidthStr::width(label.as_str());
                        let rem = box_w.saturating_sub(lw);
                        let left = rem / 2;
                        let right = rem - left;
                        lines.push(Line::from(vec![
                            Span::styled("─".repeat(left), Style::default().fg(th.session_border)),
                            Span::styled(label, Style::default().fg(th.muted)),
                            Span::styled("─".repeat(right), Style::default().fg(th.session_border)),
                        ]));
                        lines.push(Line::raw(""));
                    }
                    let bar = Style::default().fg(th.gold);
                    let mut left_w = 5usize; // "▍ " + "you"
                    let mut hdr = vec![
                        Span::styled("▍ ", bar),
                        Span::styled(
                            "you",
                            Style::default().fg(th.gold).add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if !clock.is_empty() {
                        let clk = format!(" · {clock}");
                        left_w += UnicodeWidthStr::width(clk.as_str());
                        hdr.push(Span::styled(clk, Style::default().fg(th.muted)));
                    }
                    let pad = box_w.saturating_sub(left_w + badge_w);
                    if pad > 0 {
                        hdr.push(Span::raw(" ".repeat(pad)));
                    }
                    hdr.push(Span::styled(badge_g, badge_st));
                    let hdr_line = lines.len();
                    lines.push(Line::from(hdr));
                    raw_hits.push((hdr_line, box_w.saturating_sub(badge_w), CopyTarget::Entry(entry_idx)));
                    let user_inner_w = box_w.saturating_sub(2).max(1);
                    for part in text.split('\n') {
                        for (mut row_spans, _) in wrap_spans_to_width(
                            vec![Span::styled(part.to_owned(), Style::default().fg(th.text))],
                            user_inner_w,
                        ) {
                            row_spans.insert(0, Span::styled("▍ ", bar));
                            lines.push(Line::from(row_spans));
                        }
                    }
                    lines.push(Line::raw(""));
                }
                Entry::Assistant { text, ms } => {
                    let b_st = Style::default().fg(th.response);
                    let inner_w = box_w.saturating_sub(4).max(1);
                    let label_w = UnicodeWidthStr::width(RESPONSE_LABEL);
                    let meta = if *ms > 0 {
                        Some(fmt_ms(*ms))
                    } else {
                        None
                    };
                    let mut hdr = vec![Span::styled("╭─┤ ", b_st)];
                    hdr.extend(tri_gradient_spans(
                        RESPONSE_LABEL,
                        th.title,
                        th.hot,
                        th.gold,
                        true,
                    ));
                    if let Some(ref ms_txt) = meta
                        && box_w >= label_w + UnicodeWidthStr::width(ms_txt.as_str()) + 14
                    {
                        let meta_w = UnicodeWidthStr::width(ms_txt.as_str());
                        let fill = box_w.saturating_sub(label_w + meta_w + 12);
                        hdr.push(Span::styled(
                            format!(" ├{}┤ ", "─".repeat(fill)),
                            b_st,
                        ));
                        hdr.push(Span::styled(ms_txt.clone(), Style::default().fg(th.muted)));
                        hdr.push(Span::styled(" ├─", b_st));
                    } else {
                        let fill = box_w.saturating_sub(label_w + 7);
                        hdr.push(Span::styled(format!(" ├{}", "─".repeat(fill)), b_st));
                    }
                    hdr.push(Span::styled(badge_g, badge_st));
                    let hdr_line = lines.len();
                    lines.push(Line::from(hdr));
                    raw_hits.push((hdr_line, box_w.saturating_sub(badge_w), CopyTarget::Entry(entry_idx)));

                    let (md_lines, code_blocks) = render_markdown_with_blocks_width(text, th, inner_w);
                    for (ml_idx, ml) in md_lines.into_iter().enumerate() {
                        if let Some((b_idx, (_, raw_code))) = code_blocks
                            .iter()
                            .enumerate()
                            .find(|(_, (li, _))| *li == ml_idx)
                        {
                            let (cb_g, cb_st) = self.copy_badge((entry_idx, Some(b_idx)));
                            let cb_w = UnicodeWidthStr::width(cb_g);
                            let mut hdr_txt: String = ml
                                .spans
                                .iter()
                                .map(|s| s.content.as_ref())
                                .collect();
                            let max_left = inner_w.saturating_sub(cb_w + 1);
                            while UnicodeWidthStr::width(hdr_txt.as_str()) > max_left {
                                hdr_txt.pop();
                            }
                            let cur_w = UnicodeWidthStr::width(hdr_txt.as_str());
                            if cur_w < max_left {
                                hdr_txt.push_str(&"─".repeat(max_left - cur_w));
                            }
                            let line_idx = lines.len();
                            lines.push(Line::from(vec![
                                Span::styled("│ ", b_st),
                                Span::styled(hdr_txt, Style::default().fg(th.accent_alt)),
                                Span::raw(" "),
                                Span::styled(cb_g, cb_st),
                                Span::styled(" │", b_st),
                            ]));
                            raw_hits.push((
                                line_idx,
                                2 + inner_w.saturating_sub(cb_w),
                                CopyTarget::Code {
                                    entry_idx,
                                    block_idx: b_idx,
                                    code: raw_code.clone(),
                                },
                            ));
                            continue;
                        }
                        for (mut row_spans, row_w) in wrap_spans_to_width(ml.spans, inner_w) {
                            let pad = inner_w.saturating_sub(row_w);
                            row_spans.insert(0, Span::styled("│ ", b_st));
                            if pad > 0 {
                                row_spans.push(Span::raw(" ".repeat(pad)));
                            }
                            row_spans.push(Span::styled(" │", b_st));
                            lines.push(Line::from(row_spans));
                        }
                    }
                    lines.push(Line::from(Span::styled(
                        format!("╰{}╯", "─".repeat(box_w.saturating_sub(2))),
                        b_st,
                    )));
                    lines.push(Line::raw(""));
                }
                Entry::Reasoning { text, ms, resolved } => {
                    let head = if *resolved {
                        "◈ thought"
                    } else {
                        "◈ thinking"
                    };
                    let est_tok = text.len().div_ceil(4).max(1) as u64;
                    let mut meta = format!(
                        "{}{} tok",
                        if *resolved { "" } else { "≈" },
                        fmt_tok(est_tok)
                    );
                    if *ms > 0 {
                        meta.push_str(&format!(" · {}", fmt_ms(*ms)));
                    }
                    let dim_st = Style::default().fg(th.dim);
                    let head_st = Style::default()
                        .fg(th.accent)
                        .add_modifier(Modifier::ITALIC | Modifier::BOLD);
                    let txt_st = Style::default().fg(th.muted).add_modifier(Modifier::ITALIC);
                    if self.reason_view == ReasonView::Hide || self.verbosity == Verbosity::Minimal {
                        lines.push(Line::from(vec![
                            Span::styled(head, Style::default().fg(th.accent).add_modifier(Modifier::ITALIC)),
                            Span::styled(
                                format!(" · {meta} · /reasoning tail"),
                                Style::default().fg(th.muted),
                            ),
                        ]));
                        lines.push(Line::raw(""));
                        return (lines, raw_hits);
                    }
                    let inner_w = box_w.saturating_sub(4).max(1);
                    let head_w = UnicodeWidthStr::width(head);
                    let meta_w = UnicodeWidthStr::width(meta.as_str());
                    let mut hdr = vec![
                        Span::styled("╭╌┤ ", dim_st),
                        Span::styled(head, head_st),
                    ];
                    if box_w >= head_w + meta_w + 14 {
                        let fill = box_w.saturating_sub(head_w + meta_w + 12);
                        hdr.push(Span::styled(
                            format!(" ├{}┤ ", "╌".repeat(fill)),
                            dim_st,
                        ));
                        hdr.push(Span::styled(meta, Style::default().fg(th.muted)));
                        hdr.push(Span::styled(" ├╌", dim_st));
                    } else {
                        let fill = box_w.saturating_sub(head_w + 7);
                        hdr.push(Span::styled(format!(" ├{}", "╌".repeat(fill)), dim_st));
                    }
                    hdr.push(Span::styled(badge_g, badge_st));
                    let hdr_line = lines.len();
                    lines.push(Line::from(hdr));
                    raw_hits.push((hdr_line, box_w.saturating_sub(badge_w), CopyTarget::Entry(entry_idx)));
                    let body = if text.is_empty() { "…" } else { text.as_str() };
                    let mut wrapped_rows = Vec::new();
                    for part in body.split('\n') {
                        for pair in
                            wrap_spans_to_width(vec![Span::styled(part.to_owned(), txt_st)], inner_w)
                        {
                            wrapped_rows.push(pair);
                        }
                    }
                    let hidden = if self.reason_view == ReasonView::Tail
                        && self.verbosity != Verbosity::Verbose
                        && wrapped_rows.len() > 10
                    {
                        wrapped_rows.len() - 10
                    } else {
                        0
                    };
                    if hidden > 0 {
                        let note = format!("↑ {hidden} lines · /reasoning full");
                        let nw = UnicodeWidthStr::width(note.as_str());
                        let pad = inner_w.saturating_sub(nw);
                        let mut spans = vec![
                            Span::styled("┆ ", dim_st),
                            Span::styled(note, Style::default().fg(th.muted)),
                        ];
                        if pad > 0 {
                            spans.push(Span::raw(" ".repeat(pad)));
                        }
                        spans.push(Span::styled(" ┆", dim_st));
                        lines.push(Line::from(spans));
                    }
                    for (mut row_spans, row_w) in wrapped_rows.into_iter().skip(hidden) {
                        let pad = inner_w.saturating_sub(row_w);
                        row_spans.insert(0, Span::styled("┆ ", dim_st));
                        if pad > 0 {
                            row_spans.push(Span::raw(" ".repeat(pad)));
                        }
                        row_spans.push(Span::styled(" ┆", dim_st));
                        lines.push(Line::from(row_spans));
                    }
                    lines.push(Line::from(Span::styled(
                        format!("╰{}╯", "╌".repeat(box_w.saturating_sub(2))),
                        dim_st,
                    )));
                    lines.push(Line::raw(""));
                }
                Entry::Tool { name, args, result } => {
                    let border_col = match result {
                        Some((false, _, _)) => th.err,
                        None => th.accent,
                        Some((true, _, _)) => th.dim,
                    };
                    let b_st = Style::default().fg(border_col);
                    let (status_txt, status_st) = match result {
                        None => ("… running".to_owned(), Style::default().fg(th.hot)),
                        Some((true, _, ms)) => (
                            if *ms > 0 {
                                format!("✓ {}", fmt_ms(*ms))
                            } else {
                                "✓ done".to_owned()
                            },
                            Style::default().fg(th.ok),
                        ),
                        Some((false, _, ms)) => (
                            if *ms > 0 {
                                format!("✗ {}", fmt_ms(*ms))
                            } else {
                                "✗ failed".to_owned()
                            },
                            Style::default().fg(th.err),
                        ),
                    };
                    let status_w = UnicodeWidthStr::width(status_txt.as_str());
                    let max_name_w = box_w.saturating_sub(status_w + 9).max(1);
                    let shown_name = clip_chars(name, max_name_w);
                    let name_w = UnicodeWidthStr::width(shown_name.as_str());
                    let fill = box_w.saturating_sub(name_w + status_w + 8);
                    let hdr_line = lines.len();
                    lines.push(Line::from(vec![
                        Span::styled("┌ ", b_st),
                        Span::styled("▸", Style::default().fg(th.gold).add_modifier(Modifier::BOLD)),
                        Span::raw(" "),
                        Span::styled(
                            shown_name,
                            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(format!(" {} ", "─".repeat(fill)), b_st),
                        Span::styled(status_txt, status_st),
                        Span::styled(" ", b_st),
                        Span::styled(badge_g, badge_st),
                    ]));
                    raw_hits.push((hdr_line, box_w.saturating_sub(badge_w), CopyTarget::Entry(entry_idx)));
                    let inner_w = box_w.saturating_sub(4).max(1);
                    if !args.is_empty() {
                        for part in args.split('\n') {
                            for (mut row_spans, row_w) in wrap_spans_to_width(
                                vec![Span::styled(part.to_owned(), Style::default().fg(th.muted))],
                                inner_w,
                            ) {
                                let pad = inner_w.saturating_sub(row_w);
                                row_spans.insert(0, Span::styled("│ ", b_st));
                                if pad > 0 {
                                    row_spans.push(Span::raw(" ".repeat(pad)));
                                }
                                row_spans.push(Span::styled(" │", b_st));
                                lines.push(Line::from(row_spans));
                            }
                        }
                    }
                    let (res_line, res_col) = match result {
                        Some((ok, output, _)) => (
                            format!("◂ {output}"),
                            if *ok { th.text } else { th.err },
                        ),
                        None if name == "delegate_task" => {
                            let running: Vec<SubagentTile> = self
                                .subagents
                                .lock()
                                .map(|v| {
                                    v.iter()
                                        .filter(|t| t.status == SubagentStatus::Running)
                                        .cloned()
                                        .collect()
                                })
                                .unwrap_or_default();
                            if running.is_empty() {
                                ("◂ spawning subagent… · F3 for AGENTS".to_owned(), th.hot)
                            } else {
                                let first = &running[0];
                                let elapsed = first.started_at.elapsed().as_secs_f32();
                                let tool_seg = first
                                    .current_tool
                                    .as_deref()
                                    .map(|t| format!(" ({t})"))
                                    .unwrap_or_default();
                                let count_word = if running.len() == 1 {
                                    "1 subagent".to_owned()
                                } else {
                                    format!("{} subagents", running.len())
                                };
                                (
                                    format!(
                                        "◂ running {count_word} · #{} turn {}/{}{tool_seg} {} · F3 for AGENTS",
                                        first.id,
                                        first.iteration,
                                        first.max_iterations,
                                        fmt_secs(elapsed)
                                    ),
                                    th.hot,
                                )
                            }
                        }
                        None => ("◂ …".to_owned(), th.muted),
                    };
                    let mut res_rows = Vec::new();
                    for part in res_line.split('\n') {
                        for pair in wrap_spans_to_width(
                            vec![Span::styled(part.to_owned(), Style::default().fg(res_col))],
                            inner_w,
                        ) {
                            res_rows.push(pair);
                        }
                    }
                    let hidden_res = res_rows.len().saturating_sub(tool_max_rows);
                    for (mut row_spans, row_w) in res_rows.into_iter().take(tool_max_rows) {
                        let pad = inner_w.saturating_sub(row_w);
                        row_spans.insert(0, Span::styled("│ ", b_st));
                        if pad > 0 {
                            row_spans.push(Span::raw(" ".repeat(pad)));
                        }
                        row_spans.push(Span::styled(" │", b_st));
                        lines.push(Line::from(row_spans));
                    }
                    if hidden_res > 0 {
                        let note = format!("… +{hidden_res} rows · /verbose on");
                        let nw = UnicodeWidthStr::width(note.as_str());
                        let pad = inner_w.saturating_sub(nw);
                        let mut spans = vec![
                            Span::styled("│ ", b_st),
                            Span::styled(note, Style::default().fg(th.muted)),
                        ];
                        if pad > 0 {
                            spans.push(Span::raw(" ".repeat(pad)));
                        }
                        spans.push(Span::styled(" │", b_st));
                        lines.push(Line::from(spans));
                    }
                    lines.push(Line::from(Span::styled(
                        format!("└{}┘", "─".repeat(box_w.saturating_sub(2))),
                        b_st,
                    )));
                    lines.push(Line::raw(""));
                }
                Entry::Memory {
                    chars,
                    text,
                    rows,
                    ms,
                } => {
                    let b_st = Style::default().fg(th.dim);
                    let inner_w = box_w.saturating_sub(4).max(1);
                    let head = "◈ mazemaker";
                    let head_w = UnicodeWidthStr::width(head);
                    let meta = if !rows.is_empty() {
                        if *ms > 0 {
                            format!("{} recalled · {}", rows.len(), fmt_ms(*ms))
                        } else {
                            format!("{} recalled", rows.len())
                        }
                    } else {
                        format!("{} chars", fmt_tok(*chars as u64))
                    };
                    let meta_w = UnicodeWidthStr::width(meta.as_str());
                    let mut hdr = vec![
                        Span::styled("╭─┤ ", b_st),
                        Span::styled(
                            head,
                            Style::default().fg(th.gold).add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if box_w >= head_w + meta_w + 14 {
                        let fill = box_w.saturating_sub(head_w + meta_w + 12);
                        hdr.push(Span::styled(format!(" ├{}┤ ", "─".repeat(fill)), b_st));
                        hdr.push(Span::styled(meta, Style::default().fg(th.muted)));
                        hdr.push(Span::styled(" ├─", b_st));
                    } else {
                        let fill = box_w.saturating_sub(head_w + 7);
                        hdr.push(Span::styled(format!(" ├{}", "─".repeat(fill)), b_st));
                    }
                    hdr.push(Span::styled(badge_g, badge_st));
                    let hdr_line = lines.len();
                    lines.push(Line::from(hdr));
                    raw_hits.push((hdr_line, box_w.saturating_sub(badge_w), CopyTarget::Entry(entry_idx)));

                    if !rows.is_empty() && self.verbosity != Verbosity::Verbose {
                        let label_col = 24usize.min(inner_w / 3);
                        let hidden = rows.len().saturating_sub(mem_max_rows);
                        for row in rows.iter().take(mem_max_rows) {
                            let (glyph, g_col) = match row.kind {
                                MazeRowKind::Curated => ("◆ ", th.gold),
                                MazeRowKind::Thought => ("~ ", th.label),
                                MazeRowKind::Turn => ("≡ ", th.accent),
                                MazeRowKind::Linked => ("↳ ", th.hot),
                            };
                            let id_str = row
                                .id
                                .map(|i| format!("#{i} "))
                                .unwrap_or_default();
                            let score_str = row
                                .score
                                .map(|sc| format!(" {sc:.2} "))
                                .unwrap_or_else(|| " ".to_owned());

                            let mut row_spans = vec![
                                Span::styled("│ ", b_st),
                                Span::styled(glyph, Style::default().fg(g_col)),
                            ];
                            let mut used = UnicodeWidthStr::width(glyph);
                            if !id_str.is_empty() && used + UnicodeWidthStr::width(id_str.as_str()) <= inner_w {
                                used += UnicodeWidthStr::width(id_str.as_str());
                                row_spans.push(Span::styled(id_str, Style::default().fg(th.gold)));
                            }
                            if label_col > 0 && used + label_col <= inner_w {
                                let lbl = clip_to_display_width(&row.label, label_col);
                                let lbl_w = UnicodeWidthStr::width(lbl.as_str());
                                let l_pad = label_col.saturating_sub(lbl_w);
                                row_spans.push(Span::styled(lbl, Style::default().fg(th.label)));
                                if l_pad > 0 {
                                    row_spans.push(Span::raw(" ".repeat(l_pad)));
                                }
                                used += label_col;
                            }
                            let score_w = UnicodeWidthStr::width(score_str.as_str());
                            if used + score_w <= inner_w {
                                row_spans.push(Span::styled(score_str, Style::default().fg(th.muted)));
                                used += score_w;
                            }
                            let rem = inner_w.saturating_sub(used);
                            let snip = clip_to_display_width(&row.snippet, rem);
                            let snip_w = UnicodeWidthStr::width(snip.as_str());
                            row_spans.push(Span::styled(snip, Style::default().fg(th.text)));
                            used += snip_w;
                            let pad = inner_w.saturating_sub(used);
                            if pad > 0 {
                                row_spans.push(Span::raw(" ".repeat(pad)));
                            }
                            row_spans.push(Span::styled(" │", b_st));
                            lines.push(Line::from(row_spans));
                        }
                        if hidden > 0 {
                            let note = format!("… +{hidden} more · /verbose on");
                            let nw = UnicodeWidthStr::width(note.as_str());
                            let pad = inner_w.saturating_sub(nw);
                            let mut spans = vec![
                                Span::styled("│ ", b_st),
                                Span::styled(note, Style::default().fg(th.muted)),
                            ];
                            if pad > 0 {
                                spans.push(Span::raw(" ".repeat(pad)));
                            }
                            spans.push(Span::styled(" │", b_st));
                            lines.push(Line::from(spans));
                        }
                    } else {
                        let display_text = format_maze_memories(text).unwrap_or_else(|| text.clone());
                        let mut mem_rows = Vec::new();
                        for part in display_text.split('\n') {
                            for pair in wrap_spans_to_width(
                                vec![Span::styled(part.to_owned(), Style::default().fg(th.text))],
                                inner_w,
                            ) {
                                mem_rows.push(pair);
                            }
                        }
                        let hidden = mem_rows.len().saturating_sub(mem_max_rows);
                        for (mut row_spans, row_w) in mem_rows.into_iter().take(mem_max_rows) {
                            let pad = inner_w.saturating_sub(row_w);
                            row_spans.insert(0, Span::styled("│ ", b_st));
                            if pad > 0 {
                                row_spans.push(Span::raw(" ".repeat(pad)));
                            }
                            row_spans.push(Span::styled(" │", b_st));
                            lines.push(Line::from(row_spans));
                        }
                        if hidden > 0 {
                            let note = format!("… +{hidden} more · /verbose on");
                            let nw = UnicodeWidthStr::width(note.as_str());
                            let pad = inner_w.saturating_sub(nw);
                            let mut spans = vec![
                                Span::styled("│ ", b_st),
                                Span::styled(note, Style::default().fg(th.muted)),
                            ];
                            if pad > 0 {
                                spans.push(Span::raw(" ".repeat(pad)));
                            }
                            spans.push(Span::styled(" │", b_st));
                            lines.push(Line::from(spans));
                        }
                    }
                    lines.push(Line::from(Span::styled(
                        format!("╰{}╯", "─".repeat(box_w.saturating_sub(2))),
                        b_st,
                    )));
                    lines.push(Line::raw(""));
                }
                Entry::Notice(text) => {
                    let notice_inner_w = box_w.saturating_sub(4).max(1);
                    for part in text.split('\n') {
                        for (row_idx, (mut row_spans, _)) in wrap_spans_to_width(
                            vec![Span::styled(part.to_owned(), Style::default().fg(th.accent))],
                            notice_inner_w,
                        )
                        .into_iter()
                        .enumerate()
                        {
                            let pfx = if row_idx == 0 { "  ◈ " } else { "    " };
                            row_spans.insert(0, Span::styled(pfx, Style::default().fg(th.accent)));
                            lines.push(Line::from(row_spans));
                        }
                    }
                }
                Entry::Error(text) => {
                    let e_st = Style::default().fg(th.err);
                    let inner_w = box_w.saturating_sub(4).max(1);
                    let label = "✗ error";
                    let label_w = UnicodeWidthStr::width(label);
                    let fill = box_w.saturating_sub(label_w + 7);
                    let hdr_line = lines.len();
                    lines.push(Line::from(vec![
                        Span::styled("╭─┤ ", e_st),
                        Span::styled(label, e_st.add_modifier(Modifier::BOLD)),
                        Span::styled(format!(" ├{}", "─".repeat(fill)), e_st),
                        Span::styled(badge_g, badge_st),
                    ]));
                    raw_hits.push((hdr_line, box_w.saturating_sub(badge_w), CopyTarget::Entry(entry_idx)));
                    for part in text.split('\n') {
                        for (mut row_spans, row_w) in wrap_spans_to_width(
                            vec![Span::styled(part.to_owned(), e_st)],
                            inner_w,
                        ) {
                            let pad = inner_w.saturating_sub(row_w);
                            row_spans.insert(0, Span::styled("│ ", e_st));
                            if pad > 0 {
                                row_spans.push(Span::raw(" ".repeat(pad)));
                            }
                            row_spans.push(Span::styled(" │", e_st));
                            lines.push(Line::from(row_spans));
                        }
                    }
                    lines.push(Line::from(Span::styled(
                        format!("╰{}╯", "─".repeat(box_w.saturating_sub(2))),
                        e_st,
                    )));
                    lines.push(Line::raw(""));
                }
            }
        (lines, raw_hits)
    }

    fn build_busy_tail(&self) -> Vec<Line<'static>> {
        let th = &self.theme;
        let mut lines = Vec::new();
        if self.busy {
            let streaming = matches!(
                self.entries.last(),
                Some(Entry::Assistant { .. }) | Some(Entry::Reasoning { resolved: false, .. })
            );
            if !streaming {
                let (wl, wr) = WINGS[(self.spinner_tick / 4) % WINGS.len()];
                let label = if self.status_note.is_empty() {
                    VERBS[(self.turns_completed * 7 + self.spinner_tick / 20) % VERBS.len()]
                } else {
                    self.status_note.as_str()
                };
                let elapsed = self
                    .busy_since
                    .map(|t| t.elapsed().as_secs_f32())
                    .unwrap_or(0.0);
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {wl} {label} "),
                        Style::default().fg(th.title).add_modifier(Modifier::ITALIC),
                    ),
                    Span::styled(
                        format!("· {} {wr}", fmt_secs(elapsed)),
                        Style::default().fg(th.muted),
                    ),
                ]));
                lines.push(Line::raw(""));
            }
        }
        lines
    }

    fn entry_fingerprint(&self, entry_idx: usize, entry: &Entry, turn_num: usize) -> Option<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        if matches!(entry, Entry::Tool { name, result: None, .. } if name == "delegate_task") {
            return None;
        }

        let mut h = DefaultHasher::new();
        entry_idx.hash(&mut h);
        let flash_subkey = self
            .copy_flash
            .filter(|((ei, _), at)| *ei == entry_idx && at.elapsed() < Duration::from_millis(1500))
            .map(|((_, bi), _)| bi);
        flash_subkey.hash(&mut h);

        let hash_edges = |s: &str, h: &mut DefaultHasher| {
            let b = s.as_bytes();
            b.len().hash(h);
            b[..b.len().min(32)].hash(h);
            b[b.len().saturating_sub(32)..].hash(h);
        };
        match entry {
            Entry::Welcome => 0u8.hash(&mut h),
            Entry::User { text, clock } => {
                1u8.hash(&mut h);
                turn_num.hash(&mut h);
                hash_edges(text, &mut h);
                clock.hash(&mut h);
            }
            Entry::Assistant { text, ms } => {
                2u8.hash(&mut h);
                hash_edges(text, &mut h);
                ms.hash(&mut h);
            }
            Entry::Reasoning { text, ms, resolved } => {
                3u8.hash(&mut h);
                hash_edges(text, &mut h);
                ms.hash(&mut h);
                resolved.hash(&mut h);
            }
            Entry::Tool { name, args, result } => {
                4u8.hash(&mut h);
                name.hash(&mut h);
                hash_edges(args, &mut h);
                match result {
                    None => 0u8.hash(&mut h),
                    Some((ok, out, ms)) => {
                        1u8.hash(&mut h);
                        ok.hash(&mut h);
                        hash_edges(out, &mut h);
                        ms.hash(&mut h);
                    }
                }
            }
            Entry::Memory { chars, text, rows, ms } => {
                5u8.hash(&mut h);
                chars.hash(&mut h);
                hash_edges(text, &mut h);
                rows.len().hash(&mut h);
                ms.hash(&mut h);
            }
            Entry::Notice(text) => {
                6u8.hash(&mut h);
                hash_edges(text, &mut h);
            }
            Entry::Error(text) => {
                7u8.hash(&mut h);
                hash_edges(text, &mut h);
            }
        }
        Some(h.finish())
    }

    fn sync_entry_cache(&mut self, body_w: usize, inner_w: usize) {
        let cfg_key: RenderConfigKey = (
            body_w,
            inner_w,
            self.theme.skin as u8,
            self.reason_view.index(),
            self.verbosity.index(),
        );
        if self.entry_cache_key != Some(cfg_key) {
            self.entry_cache.clear();
            self.entry_cache_key = Some(cfg_key);
        }
        self.entry_cache.truncate(self.entries.len());
        self.entry_cache.resize_with(self.entries.len(), || None);

        let box_w = body_w.max(30);
        let tool_max_rows = match self.verbosity {
            Verbosity::Minimal => 2,
            Verbosity::Normal => 6,
            Verbosity::Verbose => 24,
        };
        let mem_max_rows = match self.verbosity {
            Verbosity::Minimal => 5,
            Verbosity::Normal => 10,
            Verbosity::Verbose => 24,
        };
        let mut turn_num = 0usize;
        for idx in 0..self.entries.len() {
            if matches!(self.entries[idx], Entry::User { .. }) {
                turn_num += 1;
            }
            let fp = self.entry_fingerprint(idx, &self.entries[idx], turn_num);
            if let Some(f) = fp
                && self.entry_cache[idx].as_ref().is_some_and(|c| c.fp == f)
            {
                continue;
            }
            let (e_lines, e_hits) = self.build_entry_lines(
                idx,
                &self.entries[idx],
                turn_num,
                box_w,
                tool_max_rows,
                mem_max_rows,
            );
            let stored_fp = fp.unwrap_or(u64::MAX);
            self.entry_cache[idx] = Some(build_cached_entry(stored_fp, e_lines, e_hits, inner_w));
        }
    }

    fn draw_sidebar(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let th = &self.theme;
        let b_st = Style::default().fg(th.session_border);
        let head = Style::default()
            .fg(th.session_label)
            .add_modifier(Modifier::BOLD);
        let lab = Style::default().fg(th.label);
        let val = Style::default().fg(th.text);
        let mut_st = Style::default().fg(th.muted);

        let secs = self
            .busy_since
            .map(|t| t.elapsed().as_secs_f32())
            .unwrap_or(self.last_turn_secs);
        let server = self
            .base_url
            .trim_start_matches("http://")
            .trim_start_matches("https://")
            .trim_end_matches("/v1");

        let sh = 8u16;
        let rest = area.height.saturating_sub(sh);
        let todos: Vec<TodoItem> = self
            .todos
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default();
        let plh = if !todos.is_empty() && rest >= 12 {
            (todos.len().min(5) as u16) + 2
        } else {
            0u16
        };
        let rest_after_plan = rest.saturating_sub(plh);
        let eh = if rest_after_plan >= 12 { 7u16 } else { 0u16 };
        let tph = if rest_after_plan.saturating_sub(eh) >= 13 {
            8u16
        } else {
            0u16
        };
        let mut constraints = vec![Constraint::Length(sh)];
        if plh > 0 {
            constraints.push(Constraint::Length(plh));
        }
        if eh > 0 {
            constraints.push(Constraint::Length(eh));
        }
        if tph > 0 {
            constraints.push(Constraint::Length(tph));
        }
        constraints.push(Constraint::Min(3));
        let panels = Layout::vertical(constraints).split(area);
        let mut p_idx = 0usize;

        // 1. session box
        let s_row = |k: &'static str, v: String, vs: Style| {
            Line::from(vec![
                Span::styled(format!(" {k:<8}"), lab),
                Span::styled(clip_chars(&v, 22), vs),
            ])
        };
        let session_lines = vec![
            s_row("model", clean_model_display_name(&self.model), val),
            s_row("server", server.to_owned(), val),
            s_row(
                "effort",
                if !self.effort.is_empty() && self.effort != "off" {
                    format!("{} · {}", self.effort, self.reason_view.label())
                } else {
                    match self.reason_view {
                        ReasonView::Hide => "auto".to_owned(),
                        ReasonView::Tail => "on · tail".to_owned(),
                        ReasonView::Full => "on · full".to_owned(),
                    }
                },
                Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
            ),
            s_row(
                "turn",
                format!(
                    "{}/{} · {} calls",
                    self.current_iter, self.max_turns, self.turn_tool_calls
                ),
                val,
            ),
            s_row(
                "session",
                format!("{} turns · {} calls", self.turns_completed, self.calls_total),
                val,
            ),
            s_row(
                "work",
                fmt_secs(secs),
                if self.busy {
                    Style::default().fg(th.hot).add_modifier(Modifier::BOLD)
                } else {
                    val
                },
            ),
        ];
        frame.render_widget(
            Paragraph::new(session_lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(b_st)
                    .title(sidebar_title("session".to_owned(), b_st, head)),
            ),
            panels[p_idx],
        );
        p_idx += 1;

        // 1b. plan box (live `todo` items: ┤ plan · N open of M ├)
        if plh > 0 {
            let open_n = todos.iter().filter(|t| t.status.is_open()).count();
            let total_n = todos.len();
            let plan_lines: Vec<Line<'static>> = todos
                .iter()
                .take(5)
                .map(|item| {
                    let (glyph, g_st, txt_st) = match item.status {
                        TodoStatus::InProgress => (
                            "▸",
                            Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
                        ),
                        TodoStatus::Pending => (
                            "○",
                            Style::default().fg(th.muted),
                            Style::default().fg(th.muted),
                        ),
                        TodoStatus::Done => (
                            "✓",
                            Style::default().fg(th.ok),
                            Style::default().fg(th.dim),
                        ),
                        TodoStatus::Dropped => (
                            "×",
                            Style::default().fg(th.dim),
                            Style::default().fg(th.dim),
                        ),
                    };
                    Line::from(vec![
                        Span::styled(format!(" {glyph} "), g_st),
                        Span::styled(clip_chars(&item.content, 27), txt_st),
                    ])
                })
                .collect();
            frame.render_widget(
                Paragraph::new(plan_lines).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(b_st)
                        .title(sidebar_title(
                            format!("plan · {open_n} open of {total_n}"),
                            b_st,
                            head,
                        )),
                ),
                panels[p_idx],
            );
            p_idx += 1;
        }

        // 2. engine box (real gen t/s + multicolor sparkline, prefill t/s, gradient ctx bar, last call)
        if eh > 0 {
            let m = &self.last_metrics;
            let engine_lines = if self.calls_total == 0 {
                vec![Line::from(Span::styled(" waiting for the first call", mut_st))]
            } else {
                let gen_txt = if m.gen_tps > 0.0 {
                    format!("{:.1} t/s", m.gen_tps)
                } else {
                    "—".to_owned()
                };
                let spark = sparkline_spans(&self.tps_hist, th);
                let prefill_txt = if m.pp_tps > 0.0 {
                    format!("{:.1} t/s", m.pp_tps)
                } else {
                    "—".to_owned()
                };
                let ctx_line = if self.n_ctx > 0 {
                    let frac = ((m.prompt_tokens as f64) / (self.n_ctx as f64)).clamp(0.0, 1.0);
                    let pct = (frac * 100.0 + 0.5) as u64;
                    let bw = 12usize;
                    let filled = (frac * bw as f64 + 0.5).clamp(0.0, bw as f64) as usize;
                    let mut spans = vec![Span::styled(" ctx     ", lab)];
                    spans.extend(gradient_bar_spans(filled, bw, th));
                    spans.push(Span::styled(format!(" {pct}%"), val));
                    Line::from(spans)
                } else {
                    s_row("ctx", format!("{} tok", fmt_tok(m.prompt_tokens)), val)
                };
                let ctx_sub = if self.n_ctx > 0 {
                    Line::from(vec![
                        Span::raw("         "),
                        Span::styled(
                            format!("{} / {}", fmt_tok(m.prompt_tokens), fmt_tok(self.n_ctx)),
                            mut_st,
                        ),
                    ])
                } else {
                    Line::raw("")
                };
                let last_txt = if m.cached_tokens > 0 {
                    format!(
                        "{} tok · {} · {}c",
                        fmt_tok(m.completion_tokens),
                        fmt_ms(m.latency_ms),
                        fmt_tok(m.cached_tokens)
                    )
                } else {
                    format!("{} tok · {}", fmt_tok(m.completion_tokens), fmt_ms(m.latency_ms))
                };
                let gen_pad = 12usize.saturating_sub(gen_txt.len());
                let mut gen_spans = vec![
                    Span::styled(" gen     ", lab),
                    Span::styled(gen_txt, val),
                    Span::raw(" ".repeat(gen_pad)),
                ];
                gen_spans.extend(spark);
                vec![
                    Line::from(gen_spans),
                    s_row("prefill", prefill_txt, val),
                    ctx_line,
                    ctx_sub,
                    s_row("last", last_txt, val),
                ]
            };
            frame.render_widget(
                Paragraph::new(engine_lines).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(b_st)
                        .title(sidebar_title("engine".to_owned(), b_st, head)),
                ),
                panels[p_idx],
            );
            p_idx += 1;
        }

        // 3. tape · epoch N box (matching upstream ui.cpp)
        if tph > 0 {
            let m = &self.last_metrics;
            let est = self.est_tokens.max(0) as u64;
            let rebase_at = if self.rebase_at > 0 {
                self.rebase_at
            } else if self.n_ctx > 0 {
                compute_tape_bounds(self.n_ctx, &self.cfg.compression).2
            } else {
                32_000
            };
            let frac = ((est as f64) / (rebase_at.max(1) as f64)).clamp(0.0, 1.0);
            let bw = 10usize;
            let filled = (frac * bw as f64 + 0.5).clamp(0.0, bw as f64) as usize;
            let (reuse_txt, reuse_st) = if m.prompt_tokens > 0 {
                let pct = ((m.cached_tokens as f64) * 100.0 / (m.prompt_tokens as f64) + 0.5) as u64;
                let col = if pct >= 90 {
                    th.ok
                } else if pct >= 50 {
                    th.warn
                } else {
                    th.err
                };
                (
                    format!("{pct}% of {}", fmt_tok(m.prompt_tokens)),
                    Style::default().fg(col),
                )
            } else {
                ("—".to_owned(), mut_st)
            };
            let learn_rec = self.ledger.as_ref().map(|l| l.stats().records).unwrap_or(0);
            let maze_txt = match self.maze_counts {
                Some((nodes, edges)) => format!("{} nodes · {} edges", fmt_tok(nodes), fmt_tok(edges)),
                None if self.maze_ready => format!("● ok · {learn_rec} rec"),
                None => format!("○ down · {learn_rec} rec"),
            };
            let mut win_spans = vec![Span::styled(" window  ", lab)];
            win_spans.extend(gradient_bar_spans(filled, bw, th));
            win_spans.push(Span::styled(
                format!(" {}/{}", fmt_tok(est), fmt_tok(rebase_at)),
                mut_st,
            ));
            let tape_lines = vec![
                Line::from(win_spans),
                s_row("reuse", reuse_txt, reuse_st),
                s_row(
                    "history",
                    format!("{} msgs · tape {}", self.msg_count, fmt_tok(est)),
                    val,
                ),
                s_row(
                    "tools",
                    format!("{} in · {} deferred", self.active_tool_count(), self.deferred_tools),
                    val,
                ),
                s_row(
                    "maze",
                    maze_txt,
                    Style::default().fg(if self.maze_ready { th.ok } else { th.err }),
                ),
                s_row("code", "10 grammars".to_owned(), Style::default().fg(th.ok)),
            ];
            frame.render_widget(
                Paragraph::new(tape_lines).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(b_st)
                        .title(sidebar_title(
                            format!("tape · epoch {}", self.epoch),
                            b_st,
                            head,
                        )),
                ),
                panels[p_idx],
            );
            p_idx += 1;
        }

        // 4. tools box
        let tools_area = panels[p_idx];
        let mut tool_lines = Vec::new();
        if self.recent_tools.is_empty() {
            for label in [
                "fs · patch · shell".to_owned(),
                format!("skills ({}) · cron ({})", self.catalogue.len(), self.cron_jobs),
                format!("mcp ({}) · web · vision", self.mcp_tools),
            ] {
                tool_lines.push(Line::from(vec![
                    Span::styled(" ◇ ", Style::default().fg(th.accent)),
                    Span::styled(label, val),
                ]));
            }
            tool_lines.push(Line::from(Span::styled("   no calls yet", mut_st)));
        } else {
            let inner_w = tools_area.width.saturating_sub(2) as usize;
            for (name, ok, ms) in self
                .recent_tools
                .iter()
                .rev()
                .take(tools_area.height.saturating_sub(2) as usize)
            {
                let (glyph, col) = if *ok { ("✓", th.ok) } else { ("✗", th.err) };
                let ms_str = if *ms == 0 {
                    "<1ms".to_owned()
                } else {
                    fmt_ms(*ms)
                };
                let max_name = inner_w.saturating_sub(ms_str.len() + 4).max(8);
                let shown = clip_chars(name, max_name);
                let gap = inner_w.saturating_sub(3 + UnicodeWidthStr::width(shown.as_str()) + ms_str.len());
                tool_lines.push(Line::from(vec![
                    Span::styled(format!(" {glyph} "), Style::default().fg(col)),
                    Span::styled(shown, val),
                    Span::raw(" ".repeat(gap)),
                    Span::styled(ms_str, mut_st),
                ]));
            }
        }
        frame.render_widget(
            Paragraph::new(tool_lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(b_st)
                    .title(sidebar_title(
                        format!("tools · {}", self.tool_list.len()),
                        b_st,
                        head,
                    )),
            ),
            tools_area,
        );
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let th = self.theme;
        let area = frame.area();
        if th.bg != Color::Reset {
            frame.render_widget(Block::default().style(Style::default().bg(th.bg)), area);
        }
        let input_height = (self.input.line_count() as u16 + 2).clamp(3, 6);
        let chunks = Layout::vertical([
            Constraint::Min(4),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .split(area);

        // 1. Main body: borderless transcript (+ optional right sidebar matching upstream ui.cpp)
        let (transcript_area, sidebar_area) = if self.sidebar_visible(area.width) {
            let body = Layout::horizontal([Constraint::Min(50), Constraint::Length(SIDEBAR_WIDTH)])
                .split(chunks[0]);
            (body[0], Some(body[1]))
        } else {
            (chunks[0], None)
        };

        let is_splash = self.entries.len() == 1 && matches!(self.entries[0], Entry::Welcome);

        // Build exact upstream top tab bar: ┤ △ ARIADNE ├─┤ C++ ├─┤ AGENTS ├─┤ OPTIONS ├
        let delegates_running = self
            .subagents
            .lock()
            .map(|v| v.iter().filter(|t| t.status == SubagentStatus::Running).count())
            .unwrap_or(0);
        let full_specs: [(Tab, String); 5] = [
            (Tab::Chat, "△ ARIADNE".to_owned()),
            (Tab::Cpp, "C++".to_owned()),
            (
                Tab::Agents,
                if delegates_running > 0 {
                    format!("AGENTS ●{delegates_running}")
                } else {
                    "AGENTS".to_owned()
                },
            ),
            (Tab::History, "HISTORY".to_owned()),
            (Tab::Options, "OPTIONS".to_owned()),
        ];
        let full_total: u16 = full_specs
            .iter()
            .enumerate()
            .map(|(i, (_, l))| {
                UnicodeWidthStr::width(l.as_str()) as u16 + 4 + u16::from(i + 1 < full_specs.len())
            })
            .sum();
        let tab_specs: [(Tab, String); 5] =
            if full_total <= transcript_area.width.saturating_sub(4) {
                full_specs
            } else {
                [
                    (Tab::Chat, "ARIADNE".to_owned()),
                    (Tab::Cpp, "C++".to_owned()),
                    (
                        Tab::Agents,
                        if delegates_running > 0 {
                            format!("AG●{delegates_running}")
                        } else {
                            "AG".to_owned()
                        },
                    ),
                    (Tab::History, "HIST".to_owned()),
                    (Tab::Options, "OPT".to_owned()),
                ]
            };
        let b_st = Style::default().fg(th.border);
        let mut title_spans: Vec<Span<'static>> = Vec::new();
        self.tab_hits.clear();
        let mut cx = transcript_area.x.saturating_add(2);
        for (idx, (t, label)) in tab_specs.iter().enumerate() {
            let lw = UnicodeWidthStr::width(label.as_str()) as u16;
            let tw = lw + 4;
            if cx + tw > transcript_area.x + transcript_area.width.saturating_sub(2) {
                break;
            }
            if idx == 0 {
                title_spans.push(Span::styled("─", b_st));
            }
            title_spans.push(Span::styled("┤ ", b_st));
            if *t == self.tab {
                title_spans.extend(tri_gradient_spans(label, th.border, th.title, th.gold, true));
            } else if *t == Tab::Agents && delegates_running > 0 {
                title_spans.push(Span::styled(
                    label.clone(),
                    Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                ));
            } else {
                title_spans.push(Span::styled(label.clone(), Style::default().fg(th.muted)));
            }
            title_spans.push(Span::styled(" ├", b_st));
            self.tab_hits.push((cx, cx + tw, *t));
            cx += tw;
            if idx + 1 < tab_specs.len() {
                title_spans.push(Span::styled("─", b_st));
                cx += 1;
            }
        }

        let main_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(b_st)
            .title_top(Line::from(title_spans));
        let main_inner = main_block.inner(transcript_area);
        frame.render_widget(main_block, transcript_area);

        self.copy_hits.clear();
        self.history_hits.clear();
        match self.tab {
            Tab::Chat => {
                if is_splash {
                    let lines = self.build_splash(main_inner.width, main_inner.height);
                    frame.render_widget(Paragraph::new(lines), main_inner);
                } else {
                    let body_w = main_inner.width.saturating_sub(1) as usize;
                    let inner_width = main_inner.width.max(1) as usize;
                    let inner_height = main_inner.height as usize;
                    self.sync_entry_cache(body_w, inner_width);

                    let busy_tail = self.build_busy_tail();
                    let mut busy_voffsets = Vec::with_capacity(busy_tail.len());
                    let mut busy_vrows = 0usize;
                    for l in &busy_tail {
                        busy_voffsets.push(busy_vrows);
                        busy_vrows += visual_row_count(l, inner_width);
                    }

                    let entries_vrows: usize = self
                        .entry_cache
                        .iter()
                        .flatten()
                        .map(|c| c.total_vrows)
                        .sum();
                    let total_vrows = entries_vrows + busy_vrows;
                    self.max_scroll = total_vrows.saturating_sub(inner_height);
                    if self.auto_scroll || self.scroll > self.max_scroll {
                        self.scroll = self.max_scroll;
                    }
                    let view_start = self.scroll;
                    let view_end = view_start + inner_height;

                    let mut visible_lines: Vec<Line<'static>> = Vec::with_capacity(inner_height + 4);
                    let mut intra_line_skip = 0usize;
                    let mut cur_vrow = 0usize;
                    for cached in self.entry_cache.iter().flatten() {
                        if cur_vrow >= view_end {
                            break;
                        }
                        let entry_end = cur_vrow + cached.total_vrows;
                        if entry_end <= view_start {
                            cur_vrow = entry_end;
                            continue;
                        }
                        let rel_start = view_start.saturating_sub(cur_vrow);
                        let rel_end = (view_end - cur_vrow).min(cached.total_vrows);
                        for (i, line) in cached.lines.iter().enumerate() {
                            let voff = cached.line_voffsets[i];
                            if voff >= rel_end {
                                break;
                            }
                            let vnext = cached
                                .line_voffsets
                                .get(i + 1)
                                .copied()
                                .unwrap_or(cached.total_vrows);
                            if vnext <= rel_start {
                                continue;
                            }
                            if visible_lines.is_empty() {
                                intra_line_skip = rel_start.saturating_sub(voff);
                            }
                            visible_lines.push(line.clone());
                        }
                        for (local_vrow, col, target) in &cached.hits {
                            let abs_vrow = cur_vrow + *local_vrow;
                            if abs_vrow >= view_start && abs_vrow < view_end {
                                self.copy_hits.push((
                                    main_inner.x.saturating_add(*col as u16),
                                    main_inner.y.saturating_add((abs_vrow - view_start) as u16),
                                    target.clone(),
                                ));
                            }
                        }
                        cur_vrow = entry_end;
                    }
                    if !busy_tail.is_empty() && cur_vrow < view_end && cur_vrow + busy_vrows > view_start {
                        let rel_start = view_start.saturating_sub(cur_vrow);
                        let rel_end = (view_end - cur_vrow).min(busy_vrows);
                        for (i, line) in busy_tail.into_iter().enumerate() {
                            let voff = busy_voffsets[i];
                            if voff >= rel_end {
                                break;
                            }
                            let vnext = busy_voffsets
                                .get(i + 1)
                                .copied()
                                .unwrap_or(busy_vrows);
                            if vnext <= rel_start {
                                continue;
                            }
                            if visible_lines.is_empty() {
                                intra_line_skip = rel_start.saturating_sub(voff);
                            }
                            visible_lines.push(line);
                        }
                    }
                    let paragraph = Paragraph::new(visible_lines).wrap(Wrap { trim: false });
                    frame.render_widget(
                        paragraph.scroll((intra_line_skip as u16, 0)),
                        main_inner,
                    );
                }
            }
            Tab::Cpp => {
                let m = &self.last_metrics;
                let lab = Style::default().fg(th.label);
                let val = Style::default().fg(th.text);
                let head = Style::default()
                    .fg(th.session_label)
                    .add_modifier(Modifier::BOLD);
                let kv = |k: &'static str, v: String| {
                    Line::from(vec![
                        Span::styled(format!("  {k:<14}"), lab),
                        Span::styled(v, val),
                    ])
                };
                let lines = vec![
                    Line::from(Span::styled("ENGINE", head)),
                    kv("model", clean_model_display_name(&self.model)),
                    kv("endpoint", self.base_url.clone()),
                    kv(
                        "context",
                        if self.n_ctx > 0 {
                            format!("{} tokens", fmt_tok(self.n_ctx))
                        } else {
                            "unknown".to_owned()
                        },
                    ),
                    kv("gen", format!("{:.1} t/s", m.gen_tps)),
                    kv("prefill", format!("{:.1} t/s", m.pp_tps)),
                    kv(
                        "last call",
                        format!(
                            "in {} · out {} · cached {} · {}",
                            fmt_tok(m.prompt_tokens),
                            fmt_tok(m.completion_tokens),
                            fmt_tok(m.cached_tokens),
                            fmt_ms(m.latency_ms)
                        ),
                    ),
                    Line::raw(""),
                    Line::from(Span::styled("HARNESS", head)),
                    kv("runtime", "ariadne-rust-rewrite (9 crates)".to_owned()),
                    kv("epoch", self.epoch.to_string()),
                    kv(
                        "tools",
                        format!(
                            "{} active · {} deferred",
                            self.active_tool_count(),
                            self.deferred_tools
                        ),
                    ),
                    kv("skills", self.catalogue.len().to_string()),
                    kv("cron / mcp", format!("{} / {}", self.cron_jobs, self.mcp_tools)),
                    kv(
                        "pods",
                        format!(
                            "maze:{}  desktop:{}",
                            if self.maze_ready { "ok" } else { "off" },
                            if self.desktop_ready { "ready" } else { "off" }
                        ),
                    ),
                    kv(
                        "mode",
                        format!(
                            "read_only={}  confirm={}",
                            self.read_only, self.confirm_mode
                        ),
                    ),
                    kv(
                        "learn",
                        self.ledger
                            .as_ref()
                            .map(|l| format!("{} records", l.stats().records))
                            .unwrap_or_else(|| "disabled".to_owned()),
                    ),
                ];
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), main_inner);
            }
            Tab::Agents => {
                let mut tiles: Vec<SubagentTile> = self
                    .subagents
                    .lock()
                    .map(|v| v.iter().rev().cloned().collect())
                    .unwrap_or_default();
                let total = tiles.len();
                let running = tiles
                    .iter()
                    .filter(|t| t.status == SubagentStatus::Running)
                    .count();
                let layout = Layout::vertical([Constraint::Length(2), Constraint::Min(0)])
                    .split(main_inner);
                let header = vec![Line::from(vec![
                    Span::styled(
                        "DELEGATED SUBAGENT LANES",
                        Style::default().fg(th.session_label).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" · {running} running · {total} total · F1 chat"),
                        Style::default().fg(th.muted),
                    ),
                ])];
                frame.render_widget(Paragraph::new(header), layout[0]);

                if tiles.is_empty() {
                    let empty = Paragraph::new(Line::from(Span::styled(
                        "  no delegated subagents yet — ask Ariadne to use delegate_task",
                        Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
                    )));
                    frame.render_widget(empty, layout[1]);
                } else {
                    tiles.truncate(6);
                    let cols = if layout[1].width >= 96 && tiles.len() >= 2 {
                        2
                    } else {
                        1
                    };
                    let max_rows = 3;
                    let visible_count = tiles.len().min(cols * max_rows);
                    let rows = visible_count.div_ceil(cols);
                    let row_constraints: Vec<Constraint> = (0..rows)
                        .map(|_| Constraint::Ratio(1, rows as u32))
                        .collect();
                    let row_rects = Layout::vertical(row_constraints).split(layout[1]);

                    for (idx, tile) in tiles.into_iter().take(visible_count).enumerate() {
                        let r = idx / cols;
                        let c = idx % cols;
                        let cell = if cols == 2 {
                            Layout::horizontal([
                                Constraint::Percentage(50),
                                Constraint::Percentage(50),
                            ])
                            .split(row_rects[r])[c]
                        } else {
                            row_rects[r]
                        };
                        let (glyph, border_col, status_col) = match tile.status {
                            SubagentStatus::Running => ("●", th.hot, th.hot),
                            SubagentStatus::Completed => ("✓", th.ok, th.ok),
                            SubagentStatus::MaxIterations => ("!", th.warn, th.warn),
                            SubagentStatus::Failed | SubagentStatus::Interrupted => {
                                ("✗", th.err, th.err)
                            }
                        };
                        let elapsed_ms = tile
                            .finished_ms
                            .unwrap_or_else(|| tile.started_at.elapsed().as_millis() as u64);
                        let title = format!(
                            " #{} · {glyph} {} · {} ",
                            tile.id,
                            tile.status.label(),
                            fmt_ms(elapsed_ms)
                        );
                        let block = Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(border_col))
                            .title_top(Line::from(Span::styled(
                                title,
                                Style::default().fg(status_col).add_modifier(Modifier::BOLD),
                            )));
                        let inner = block.inner(cell);
                        frame.render_widget(block, cell);

                        if inner.width == 0 || inner.height == 0 {
                            continue;
                        }
                        let w = inner.width.max(8) as usize;
                        if inner.height > 7 {
                            let sections = Layout::vertical([
                                Constraint::Length(6),
                                Constraint::Length(1),
                                Constraint::Min(0),
                            ])
                            .split(inner);
                            let (fixed_lines, output_lines) = build_subagent_tile_parts(
                                &tile,
                                w,
                                sections[2].height as usize,
                                &th,
                            );
                            frame.render_widget(Paragraph::new(fixed_lines), sections[0]);
                            frame.render_widget(
                                Paragraph::new(Line::from(Span::styled(
                                    "─".repeat(inner.width as usize),
                                    Style::default().fg(th.dim),
                                ))),
                                sections[1],
                            );
                            frame.render_widget(Paragraph::new(output_lines), sections[2]);
                        } else if inner.height == 7 {
                            let sections = Layout::vertical([
                                Constraint::Length(6),
                                Constraint::Min(0),
                            ])
                            .split(inner);
                            let (fixed_lines, output_lines) = build_subagent_tile_parts(
                                &tile,
                                w,
                                sections[1].height as usize,
                                &th,
                            );
                            frame.render_widget(Paragraph::new(fixed_lines), sections[0]);
                            frame.render_widget(Paragraph::new(output_lines), sections[1]);
                        } else {
                            let (mut fixed_lines, _) = build_subagent_tile_parts(&tile, w, 0, &th);
                            fixed_lines.truncate(inner.height as usize);
                            frame.render_widget(Paragraph::new(fixed_lines), inner);
                        }
                    }
                }
            }
            Tab::History => {
                let x = main_inner.x;
                let y = main_inner.y;
                let w = main_inner.width;
                let h_rows = main_inner.height;
                let hist = &self.history;
                if hist.index.sessions.is_empty() {
                    let msg = if hist.loading {
                        "HISTORY · loading harness.jsonl …"
                    } else {
                        "HISTORY · 0 sessions"
                    };
                    let mut lines = vec![Line::from(Span::styled(
                        msg,
                        Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                    ))];
                    if h_rows > 2 {
                        lines.push(Line::raw(""));
                        lines.push(Line::from(Span::styled(
                            "no logged sessions yet — run a turn or raise /log debug|full, then press R to reload",
                            Style::default().fg(th.muted),
                        )));
                    }
                    frame.render_widget(Paragraph::new(lines), main_inner);
                } else if !hist.in_replay {
                    // ---- Mode 0: RC-0.3.0 columned Session List ----
                    let n_sess = hist.index.sessions.len();
                    let hdr = format!(
                        "HISTORY · {n_sess} session{} ({} events)",
                        if n_sess == 1 { "" } else { "s" },
                        hist.index.total_lines
                    );
                    let help = "↑↓/wheel scroll · enter/→ step into · r resume · R reload";
                    let hdr_w = UnicodeWidthStr::width(hdr.as_str()) as u16;
                    let help_w = UnicodeWidthStr::width(help) as u16;
                    let hdr_line = if w >= 72 && w > hdr_w + help_w + 2 {
                        let gap = (w - hdr_w - help_w) as usize;
                        Line::from(vec![
                            Span::styled(
                                hdr,
                                Style::default()
                                    .fg(th.session_label)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::raw(" ".repeat(gap)),
                            Span::styled(help, Style::default().fg(th.muted)),
                        ])
                    } else {
                        Line::from(Span::styled(
                            clip_chars(&hdr, w as usize),
                            Style::default()
                                .fg(th.session_label)
                                .add_modifier(Modifier::BOLD),
                        ))
                    };
                    frame.render_widget(Paragraph::new(hdr_line), Rect::new(x, y, w, 1));

                    if h_rows >= 4 {
                        let wide = w >= 92;
                        let col_id: usize = 15;
                        let col_when: usize = if wide { 17 } else { 10 };
                        let col_mod: usize = if wide { 18 } else { 0 };
                        let col_stat: usize = if wide { 24 } else { 18 };
                        let used = 2 + col_id + col_when + col_mod + col_stat;
                        let prev_w = (w as usize).saturating_sub(used);
                        let lab_st = Style::default().fg(th.label);

                        let mut h_spans = vec![
                            Span::raw("  "),
                            Span::styled(pad_clip_col("SESSION", col_id), lab_st),
                            Span::styled(pad_clip_col(if wide { "STARTED" } else { "TIME" }, col_when), lab_st),
                        ];
                        if wide {
                            h_spans.push(Span::styled(pad_clip_col("MODEL", col_mod), lab_st));
                        }
                        h_spans.push(Span::styled(pad_clip_col("STATS", col_stat), lab_st));
                        if prev_w >= 8 {
                            h_spans.push(Span::styled(pad_clip_col("PREVIEW", prev_w), lab_st));
                        }
                        frame.render_widget(
                            Paragraph::new(Line::from(h_spans)),
                            Rect::new(x, y + 2, w, 1),
                        );

                        let detail_h: u16 = if h_rows >= 12 { 4 } else { 0 };
                        let list_y = y + 3;
                        let list_h = h_rows.saturating_sub(3 + detail_h).max(1) as usize;
                        let sel_idx = hist.session_sel.min(n_sess - 1);
                        let scroll = sel_idx
                            .saturating_sub(list_h / 2)
                            .min(n_sess.saturating_sub(list_h));

                        for row in 0..list_h {
                            let idx = scroll + row;
                            if idx >= n_sess {
                                break;
                            }
                            let sh = &hist.index.sessions[idx];
                            let sel = idx == sel_idx;
                            let bg = if sel { th.bar_bg } else { Color::Reset };
                            let ry = list_y + row as u16;
                            let when = if wide {
                                sh.started_at.get(..16).unwrap_or(&sh.started_at)
                            } else {
                                sh.started_at.get(11..19).unwrap_or(&sh.started_at)
                            };
                            let model_txt = if sh.model.is_empty() {
                                "—".to_owned()
                            } else {
                                clean_model_display_name(&sh.model)
                            };
                            let cpct = sh.cache_pct();
                            let mut stat = format!("{}t {}⚙", sh.turns, sh.tool_calls);
                            if let Some(p) = cpct {
                                stat.push_str(&format!(" {p}%"));
                            }
                            if sh.errors > 0 {
                                stat.push_str(&format!(" !{}", sh.errors));
                            }
                            let stat_fg = if sh.errors > 0 {
                                th.err
                            } else if cpct.is_some_and(|p| p >= 80) {
                                th.ok
                            } else {
                                th.text
                            };
                            let mut spans = vec![
                                Span::styled(
                                    if sel { "▸ " } else { "  " },
                                    Style::default()
                                        .fg(th.hot)
                                        .bg(bg)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    pad_clip_col(&sh.id, col_id),
                                    if sel {
                                        Style::default()
                                            .fg(th.title)
                                            .bg(bg)
                                            .add_modifier(Modifier::BOLD)
                                    } else {
                                        Style::default().fg(th.accent).bg(bg)
                                    },
                                ),
                                Span::styled(
                                    pad_clip_col(when, col_when),
                                    Style::default().fg(th.muted).bg(bg),
                                ),
                            ];
                            if wide {
                                spans.push(Span::styled(
                                    pad_clip_col(&model_txt, col_mod),
                                    Style::default().fg(th.text).bg(bg),
                                ));
                            }
                            spans.push(Span::styled(
                                pad_clip_col(&stat, col_stat),
                                Style::default().fg(stat_fg).bg(bg),
                            ));
                            if prev_w >= 8 {
                                spans.push(Span::styled(
                                    pad_clip_col(&sh.preview, prev_w),
                                    Style::default()
                                        .fg(if sel { th.text } else { th.muted })
                                        .bg(bg),
                                ));
                            }
                            frame.render_widget(
                                Paragraph::new(Line::from(spans)).style(Style::default().bg(bg)),
                                Rect::new(x, ry, w, 1),
                            );
                            self.history_hits.push((ry, idx, false));
                        }

                        if detail_h > 0 {
                            let sh = &hist.index.sessions[sel_idx];
                            let by = y + h_rows - detail_h;
                            let mut meta = format!(
                                "{} · {} steps · {} turns · {} wire · {} tools",
                                sh.id,
                                sh.steps.len(),
                                sh.turns,
                                sh.llm_calls,
                                sh.tool_calls
                            );
                            if sh.delegates > 0 {
                                meta.push_str(&format!(" · {} delegates", sh.delegates));
                            }
                            if sh.in_tokens > 0 {
                                meta.push_str(&format!(" · {} in", fmt_tok(sh.in_tokens.max(0) as u64)));
                                if let Some(p) = sh.cache_pct() {
                                    meta.push_str(&format!(" ({p}% cached)"));
                                }
                                meta.push_str(&format!(" / {} out", fmt_tok(sh.out_tokens.max(0) as u64)));
                            }
                            if sh.duration_s() > 0.0 {
                                meta.push_str(&format!(" · {}", fmt_ms((sh.duration_s() * 1000.0) as u64)));
                            }
                            let mut detail_lines = vec![
                                Line::from(Span::styled(
                                    "─".repeat(w as usize),
                                    Style::default().fg(th.dim),
                                )),
                                Line::from(Span::styled(
                                    clip_chars(&meta, w as usize),
                                    Style::default().fg(th.gold),
                                )),
                            ];
                            let prev_max = detail_h.saturating_sub(2) as usize;
                            if prev_max > 0 && !sh.preview.is_empty() {
                                detail_lines.push(Line::from(Span::styled(
                                    sh.preview.clone(),
                                    Style::default().fg(th.text),
                                )));
                            }
                            frame.render_widget(
                                Paragraph::new(detail_lines).wrap(Wrap { trim: false }),
                                Rect::new(x, by, w, detail_h),
                            );
                        }
                    }
                } else if let Some(sess) = hist.selected_session() {
                    // ---- Mode 1: RC-0.3.0 Step-by-Step Replay View ----
                    let filtered = hist.filtered_steps();
                    let back_btn = "◂ SESSIONS";
                    let mut shdr = format!("  {}", sess.id);
                    if !sess.model.is_empty() {
                        shdr.push_str(&format!(" · {}", clean_model_display_name(&sess.model)));
                    }
                    shdr.push_str(&format!(" · {}t · {}⚙", sess.turns, sess.tool_calls));
                    if let Some(p) = sess.cache_pct() {
                        shdr.push_str(&format!(" · {p}% KV"));
                    }
                    if sess.errors > 0 {
                        shdr.push_str(&format!(" · {} err", sess.errors));
                    }
                    let fbadge = format!(" [{}]", hist.filter.label().to_ascii_uppercase());
                    let back_w = UnicodeWidthStr::width(back_btn) as u16;
                    let fbadge_w = UnicodeWidthStr::width(fbadge.as_str()) as u16;
                    let mid_budget = w.saturating_sub(back_w + fbadge_w + 1) as usize;
                    let shdr_clipped = clip_chars(&shdr, mid_budget);
                    let used = back_w + UnicodeWidthStr::width(shdr_clipped.as_str()) as u16 + fbadge_w;
                    let gap = w.saturating_sub(used) as usize;
                    let hdr_line = Line::from(vec![
                        Span::styled(
                            back_btn,
                            Style::default()
                                .fg(th.bar_bg)
                                .bg(th.accent)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            shdr_clipped,
                            Style::default()
                                .fg(th.session_label)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" ".repeat(gap)),
                        Span::styled(
                            fbadge,
                            Style::default()
                                .fg(if hist.filter == HistoryFilter::Errors {
                                    th.err
                                } else {
                                    th.gold
                                })
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]);
                    frame.render_widget(Paragraph::new(hdr_line), Rect::new(x, y, w, 1));
                    self.history_hits.push((y, 0, true));

                    if h_rows >= 5 {
                        let nav_hint = format!(
                            "↑↓/jk step · ←→/[] turn · f filter · d/enter {} · c copy · r resume · esc/bksp back",
                            if hist.raw_json { "parsed" } else { "raw JSON" }
                        );
                        frame.render_widget(
                            Paragraph::new(Line::from(Span::styled(
                                clip_chars(&nav_hint, w as usize),
                                Style::default().fg(th.muted),
                            ))),
                            Rect::new(x, y + 1, w, 1),
                        );

                        if filtered.is_empty() {
                            frame.render_widget(
                                Paragraph::new(Line::from(Span::styled(
                                    format!(
                                        "no steps match filter [{}] — press f to switch filter",
                                        hist.filter.label().to_ascii_uppercase()
                                    ),
                                    Style::default().fg(th.warn),
                                ))),
                                Rect::new(x, y + 3, w, 1),
                            );
                        } else {
                            let n_steps = filtered.len();
                            let sel_pos = hist.step_sel.min(n_steps - 1);
                            let avail = h_rows.saturating_sub(3);
                            let detail_h: u16 = if avail >= 10 {
                                (avail * 42 / 100).max(5)
                            } else if avail >= 6 {
                                4
                            } else {
                                0
                            };
                            let list_y = y + 3;
                            let list_h = avail.saturating_sub(detail_h).max(1) as usize;
                            let scroll = sel_pos
                                .saturating_sub(list_h / 2)
                                .min(n_steps.saturating_sub(list_h));

                            for row in 0..list_h {
                                let fidx = scroll + row;
                                if fidx >= n_steps {
                                    break;
                                }
                                let st = &sess.steps[filtered[fidx]];
                                let is_sel = fidx == sel_pos;
                                let bg = if is_sel { th.bar_bg } else { Color::Reset };
                                let ry = list_y + row as u16;
                                let tbadge = if st.turn > 0 {
                                    format!("T{}", st.turn)
                                } else {
                                    "--".to_owned()
                                };
                                let cat_col = if st.is_error {
                                    th.err
                                } else if st.is_warn {
                                    th.warn
                                } else if st.cat == "agent" {
                                    th.title
                                } else if st.cat == "tool" {
                                    th.ok
                                } else if st.cat == "wire" {
                                    th.accent
                                } else {
                                    th.gold
                                };
                                let tag = format!(
                                    "[{}]",
                                    if st.cat.is_empty() { "ev" } else { &st.cat }
                                );
                                let mut used_cols = 2 + 5 + 4 + 9 + 12;
                                let mut spans = vec![
                                    Span::styled(
                                        if is_sel { "▸ " } else { "  " },
                                        Style::default()
                                            .fg(th.hot)
                                            .bg(bg)
                                            .add_modifier(Modifier::BOLD),
                                    ),
                                    Span::styled(
                                        pad_clip_col(&format!("#{:03}", st.seq), 5),
                                        Style::default().fg(th.muted).bg(bg),
                                    ),
                                    Span::styled(
                                        pad_clip_col(&tbadge, 4),
                                        Style::default().fg(th.dim).bg(bg),
                                    ),
                                    Span::styled(
                                        pad_clip_col(&st.clock, 9),
                                        Style::default().fg(th.muted).bg(bg),
                                    ),
                                ];
                                if w >= 86 {
                                    let dlt = if st.delta_ms > 0.5 {
                                        format!("+{}", fmt_ms(st.delta_ms as u64))
                                    } else {
                                        String::new()
                                    };
                                    spans.push(Span::styled(
                                        pad_clip_col(&dlt, 8),
                                        Style::default().fg(th.dim).bg(bg),
                                    ));
                                    used_cols += 8;
                                }
                                let cat_st = if st.is_error {
                                    Style::default()
                                        .fg(cat_col)
                                        .bg(bg)
                                        .add_modifier(Modifier::BOLD)
                                } else {
                                    Style::default().fg(cat_col).bg(bg)
                                };
                                spans.push(Span::styled(pad_clip_col(&tag, 12), cat_st));
                                let head_w = (w as usize).saturating_sub(used_cols);
                                if head_w > 0 {
                                    let hcol = if st.is_error {
                                        th.err
                                    } else if is_sel || st.cat == "agent" {
                                        th.text
                                    } else {
                                        th.muted
                                    };
                                    let h_st = if is_sel {
                                        Style::default()
                                            .fg(hcol)
                                            .bg(bg)
                                            .add_modifier(Modifier::BOLD)
                                    } else {
                                        Style::default().fg(hcol).bg(bg)
                                    };
                                    spans.push(Span::styled(
                                        pad_clip_col(&st.headline, head_w),
                                        h_st,
                                    ));
                                }
                                frame.render_widget(
                                    Paragraph::new(Line::from(spans))
                                        .style(Style::default().bg(bg)),
                                    Rect::new(x, ry, w, 1),
                                );
                                self.history_hits.push((ry, fidx, false));
                            }

                            if detail_h >= 4 {
                                let st = &sess.steps[filtered[sel_pos]];
                                let dy = list_y + list_h as u16;
                                let db_col = if st.is_error { th.err } else { th.border };
                                let mut dtitle = format!(
                                    " step {}/{} (#{}) · {}.{} · {}",
                                    sel_pos + 1,
                                    n_steps,
                                    st.seq,
                                    st.cat,
                                    st.ev,
                                    st.clock
                                );
                                if st.delta_ms > 0.5 {
                                    dtitle.push_str(&format!(" (+{})", fmt_ms(st.delta_ms as u64)));
                                }
                                if hist.raw_json {
                                    dtitle.push_str(" · RAW JSON");
                                }
                                dtitle.push(' ');
                                let dblock = Block::default()
                                    .borders(Borders::ALL)
                                    .border_type(BorderType::Rounded)
                                    .border_style(Style::default().fg(db_col))
                                    .title(Span::styled(
                                        clip_chars(&dtitle, w.saturating_sub(4) as usize),
                                        Style::default()
                                            .fg(if st.is_error {
                                                th.err
                                            } else {
                                                th.session_label
                                            })
                                            .add_modifier(Modifier::BOLD),
                                    ));
                                let inner = dblock.inner(Rect::new(x, dy, w, detail_h));
                                frame.render_widget(dblock, Rect::new(x, dy, w, detail_h));

                                let mut ins_lines = Vec::new();
                                if hist.raw_json {
                                    let pretty = serde_json::from_str::<Value>(&st.raw_json)
                                        .ok()
                                        .and_then(|v| serde_json::to_string_pretty(&v).ok())
                                        .unwrap_or_else(|| st.raw_json.clone());
                                    for line in pretty.lines() {
                                        ins_lines.push(Line::from(Span::styled(
                                            line.to_owned(),
                                            Style::default().fg(th.text),
                                        )));
                                    }
                                } else if st.fields.is_empty() {
                                    ins_lines.push(Line::from(Span::styled(
                                        st.headline.clone(),
                                        Style::default().fg(th.text),
                                    )));
                                } else {
                                    let kw: usize = 14;
                                    for fld in &st.fields {
                                        let vcol = if st.is_error
                                            && matches!(fld.key.as_str(), "why" | "error" | "said")
                                        {
                                            th.err
                                        } else {
                                            th.text
                                        };
                                        ins_lines.push(Line::from(vec![
                                            Span::styled(
                                                pad_clip_col(&fld.key, kw),
                                                Style::default().fg(th.label),
                                            ),
                                            Span::styled(fld.value.clone(), Style::default().fg(vcol)),
                                        ]));
                                    }
                                }
                                frame.render_widget(
                                    Paragraph::new(ins_lines).wrap(Wrap { trim: false }),
                                    inner,
                                );
                            }
                        }
                    }
                }
            }
            Tab::Options => {
                let mut lines = vec![
                    Line::from(Span::styled(
                        "↑↓ choose · ←→ or enter changes · F1–F5 or Alt+1–5 switch tabs",
                        Style::default().fg(th.muted),
                    )),
                    Line::raw(""),
                ];
                let active_prov_label = self
                    .provider_store
                    .active
                    .clone()
                    .unwrap_or_else(|| "default".to_owned());
                let prov_choice = format!("{active_prov_label} ({})", self.base_url);
                let model_choice = clean_model_display_name(&self.model);
                let opts: [(&str, Vec<String>, usize, &str); 7] = [
                    (
                        "verbosity",
                        vec!["off".to_owned(), "normal".to_owned(), "on".to_owned()],
                        self.verbosity.index(),
                        "cap tool & memory card rows (same as /verbose)",
                    ),
                    (
                        "reasoning",
                        vec!["hide".to_owned(), "tail".to_owned(), "full".to_owned()],
                        self.reason_view.index(),
                        "thought boxes: hidden, newest 10 lines, or full",
                    ),
                    (
                        "sidebar",
                        vec!["auto".to_owned(), "hidden".to_owned()],
                        usize::from(self.sidebar_override == Some(false)),
                        "right-side session / engine / tape / tools panel",
                    ),
                    (
                        "confirm",
                        vec!["off".to_owned(), "on".to_owned()],
                        usize::from(self.confirm_mode),
                        "prompt [y/N] before running mutating tools",
                    ),
                    (
                        "skin",
                        vec![
                            "neural".to_owned(),
                            "sable".to_owned(),
                            "slate".to_owned(),
                            "amber".to_owned(),
                            "mint".to_owned(),
                            "graphite".to_owned(),
                            "paper".to_owned(),
                        ],
                        match th.skin {
                            Skin::Neural => 0,
                            Skin::Sable => 1,
                            Skin::Slate => 2,
                            Skin::Amber => 3,
                            Skin::Mint => 4,
                            Skin::Graphite => 5,
                            Skin::Paper => 6,
                        },
                        "live color palette, persisted (Ctrl+L / /skin)",
                    ),
                    (
                        "provider",
                        vec![prov_choice],
                        0,
                        "←→ cycle saved providers · enter opens /provider manager",
                    ),
                    (
                        "model",
                        vec![model_choice],
                        0,
                        "←→ cycle discovered models · enter opens live /model picker",
                    ),
                ];
                for (i, (name, choices, cur, help)) in opts.iter().enumerate() {
                    let sel = i == self.opt_sel;
                    let mut spans = vec![
                        Span::styled(
                            if sel { "▸ " } else { "  " },
                            Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{name:<12}"),
                            if sel {
                                Style::default().fg(th.text).add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(th.label)
                            },
                        ),
                    ];
                    for (ci, ch) in choices.iter().enumerate() {
                        let st = if ci == *cur {
                            Style::default()
                                .fg(th.bar_bg)
                                .bg(th.accent)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(th.muted)
                        };
                        spans.push(Span::styled(format!(" {ch} "), st));
                        spans.push(Span::raw(" "));
                    }
                    lines.push(Line::from(spans));
                    lines.push(Line::from(Span::styled(
                        format!("              {help}"),
                        Style::default().fg(th.dim),
                    )));
                    lines.push(Line::raw(""));
                }
                lines.push(Line::from(Span::styled(
                    "about",
                    Style::default().fg(th.session_label).add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(vec![
                    Span::styled("  version   ", Style::default().fg(th.label)),
                    Span::styled(
                        format!(
                            "ariadne v{} ({}/{})",
                            env!("CARGO_PKG_VERSION"),
                            std::env::consts::OS,
                            std::env::consts::ARCH
                        ),
                        Style::default().fg(th.text),
                    ),
                ]));
                lines.push(Line::from(vec![
                    Span::styled("  model     ", Style::default().fg(th.label)),
                    Span::styled(
                        clean_model_display_name(&self.model),
                        Style::default().fg(th.text),
                    ),
                ]));
                lines.push(Line::from(vec![
                    Span::styled("  endpoint  ", Style::default().fg(th.label)),
                    Span::styled(self.base_url.clone(), Style::default().fg(th.text)),
                ]));
                lines.push(Line::from(vec![
                    Span::styled("  tools     ", Style::default().fg(th.label)),
                    Span::styled(
                        if self.deferred_tools > 0 {
                            format!(
                                "{} active ({} deferred) · max {} turns",
                                self.active_tool_count(),
                                self.deferred_tools,
                                self.max_turns
                            )
                        } else {
                            format!(
                                "{} active · max {} turns",
                                self.active_tool_count(),
                                self.max_turns
                            )
                        },
                        Style::default().fg(th.text),
                    ),
                ]));
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), main_inner);
            }
        }

        if let Some(sb) = sidebar_area {
            self.draw_sidebar(frame, sb);
        }

        // 2. Prompt box (rounded, "you" in gold, "◇ ❯ " in hot bold)
        let (top_right, border_col) = if let Some(ref req) = self.pending_approval {
            (
                format!(
                    " confirm '{}' [y/N]: {} ",
                    req.name,
                    clip_chars(&req.args, 42)
                ),
                th.warn,
            )
        } else if self.busy {
            let q_len = self
                .prompt_queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .len();
            if q_len > 0 {
                (format!(" queued: {q_len} · esc interrupts "), th.warn)
            } else {
                (" esc interrupts ".to_owned(), th.dim)
            }
        } else {
            (String::new(), th.border)
        };
        let b_st = Style::default().fg(border_col);
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(b_st)
            .title_top(Line::from(Span::styled(
                " you ",
                Style::default().fg(th.gold).add_modifier(Modifier::BOLD),
            )))
            .title_bottom(
                Line::from(Span::styled(
                    " enter send · ctrl+c/❐ copy · ↑↓ history · /help ",
                    Style::default().fg(th.muted),
                ))
                .right_aligned(),
            );
        if !self.input.text.is_empty() {
            let flashed = self.copy_flash.is_some_and(|(k, at)| {
                k == (usize::MAX, None) && at.elapsed() < Duration::from_millis(1200)
            });
            let (badge_glyph, badge_col) = if flashed {
                ("✓", th.ok)
            } else {
                ("❐", th.border)
            };
            let mut tr_spans = Vec::new();
            if !top_right.is_empty() {
                tr_spans.push(Span::styled(top_right, Style::default().fg(th.warn)));
            } else {
                tr_spans.push(Span::raw(" "));
            }
            tr_spans.push(Span::styled(
                badge_glyph,
                Style::default().fg(badge_col).add_modifier(Modifier::BOLD),
            ));
            block = block.title_top(Line::from(tr_spans).right_aligned());
            let badge_x = chunks[1].x + chunks[1].width.saturating_sub(2);
            self.copy_hits.push((badge_x, chunks[1].y, CopyTarget::Input));
        } else if !top_right.is_empty() {
            block = block.title_top(
                Line::from(Span::styled(top_right, Style::default().fg(th.warn))).right_aligned(),
            );
        }

        let prompt_w = UnicodeWidthStr::width(PROMPT_SYMBOL);
        let input_inner_w = chunks[1].width.saturating_sub(2 + prompt_w as u16) as usize;
        let input_inner_h = chunks[1].height.saturating_sub(2) as usize;
        let (cursor_line, cursor_col) = self.input.cursor_line_col();
        let v_scroll = cursor_line.saturating_sub(input_inner_h.saturating_sub(1)) as u16;
        let h_scroll = cursor_col.saturating_sub(input_inner_w.saturating_sub(1)) as u16;

        let mut input_lines = Vec::new();
        if self.input.text.is_empty() {
            let ph = if self.busy {
                "type ahead — wait or press esc"
            } else {
                "ask the maze…"
            };
            input_lines.push(Line::from(vec![
                Span::styled(
                    PROMPT_SYMBOL,
                    Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    ph,
                    Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
                ),
            ]));
        } else {
            for (i, part) in self
                .input
                .text
                .split('\n')
                .enumerate()
                .skip(v_scroll as usize)
                .take(input_inner_h.max(1))
            {
                let pfx = if i == 0 { PROMPT_SYMBOL } else { "    " };
                input_lines.push(Line::from(vec![
                    Span::styled(
                        pfx,
                        Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(part.to_owned(), Style::default().fg(th.user)),
                ]));
            }
        }
        frame.render_widget(
            Paragraph::new(input_lines)
                .block(block)
                .scroll((0, h_scroll)),
            chunks[1],
        );
        let max_x = chunks[1].x + chunks[1].width.saturating_sub(2);
        let max_y = chunks[1].y + chunks[1].height.saturating_sub(2);
        let cursor_x = (chunks[1].x + 1 + prompt_w as u16 + (cursor_col as u16).saturating_sub(h_scroll))
            .min(max_x);
        let cursor_y = (chunks[1].y + 1 + (cursor_line as u16).saturating_sub(v_scroll))
            .min(max_y);
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));

        // 3. Bottom status bar (exact upstream paint_status)
        let bg = th.bar_bg;
        let (left_txt, left_st) = if self.busy {
            if self.status_note.starts_with("tool:") {
                (
                    format!("▸ {}", self.status_note.trim_start_matches("tool:").trim()),
                    Style::default().fg(th.gold).bg(bg).add_modifier(Modifier::BOLD),
                )
            } else if self.turn_chars > 0 {
                (
                    format!("▸ answering · {} ch", self.turn_chars),
                    Style::default().fg(th.hot).bg(bg).add_modifier(Modifier::BOLD),
                )
            } else {
                let (wl, wr) = WINGS[(self.spinner_tick / 4) % WINGS.len()];
                let verb = VERBS[(self.turns_completed * 7 + self.spinner_tick / 20) % VERBS.len()];
                (
                    format!("{wl} {verb} {wr}"),
                    Style::default().fg(th.title).bg(bg).add_modifier(Modifier::ITALIC),
                )
            }
        } else if let Some((ref msg, is_err, at)) = self.transient_note
            && at.elapsed() < Duration::from_millis(2500)
        {
            (
                format!("{} {msg}", if is_err { "✗" } else { "✓" }),
                Style::default()
                    .fg(if is_err { th.err } else { th.ok })
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (
                "● ready".to_owned(),
                Style::default().fg(th.ok).bg(bg).add_modifier(Modifier::BOLD),
            )
        };
        let secs = self
            .busy_since
            .map(|t| t.elapsed().as_secs_f32())
            .unwrap_or(self.last_turn_secs);
        let ro_seg = if self.read_only { " │ RO" } else { "" };
        let cf_seg = if self.confirm_mode { " │ CONFIRM" } else { "" };
        let tps_seg = if self.last_metrics.gen_tps > 0.0 {
            format!(" │ {:.1} t/s", self.last_metrics.gen_tps)
        } else {
            String::new()
        };
        let ctx_seg = if self.n_ctx > 0 && self.last_metrics.prompt_tokens > 0 {
            let pct = ((self.last_metrics.prompt_tokens as f64) * 100.0 / (self.n_ctx as f64) + 0.5) as u64;
            format!(" │ ctx {pct}%")
        } else {
            String::new()
        };
        let reuse_seg = if self.last_metrics.prompt_tokens > 0 && self.last_metrics.cached_tokens > 0 {
            let pct = ((self.last_metrics.cached_tokens as f64) * 100.0
                / (self.last_metrics.prompt_tokens as f64)
                + 0.5) as u64;
            format!(" │ reuse {pct}%")
        } else {
            String::new()
        };
        let step_seg = if self.busy {
            format!(
                "step {}/{} · {} calls",
                self.current_iter, self.max_turns, self.turn_tool_calls
            )
        } else {
            format!("turn {} · max {}", self.turns_completed, self.max_turns)
        };
        let mid_text = format!(
            " │ work {} │ {step_seg}{tps_seg}{ctx_seg}{reuse_seg} │ {} tools{ro_seg}{cf_seg}",
            fmt_secs(secs),
            self.tool_list.len()
        );
        let brand = "△ Ariadne";
        let used = 1 + UnicodeWidthStr::width(left_txt.as_str()) + UnicodeWidthStr::width(mid_text.as_str());
        let gap = (chunks[2].width as usize)
            .saturating_sub(used + UnicodeWidthStr::width(brand) + 1);
        let bar_line = Line::from(vec![
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(left_txt, left_st),
            Span::styled(mid_text, Style::default().fg(th.bar_fg).bg(bg)),
            Span::styled(" ".repeat(gap), Style::default().bg(bg)),
            Span::styled(brand, Style::default().fg(th.muted).bg(bg)),
            Span::styled(" ", Style::default().bg(bg)),
        ]);
        frame.render_widget(Paragraph::new(bar_line).style(Style::default().bg(bg)), chunks[2]);

        if self.show_help_modal {
            let mw = area.width.saturating_sub(6).min(72);
            let mh = area.height.saturating_sub(4).min(20);
            let modal = Rect::new(
                area.x + (area.width.saturating_sub(mw)) / 2,
                area.y + (area.height.saturating_sub(mh)) / 2,
                mw,
                mh,
            );
            frame.render_widget(Clear, modal);
            let lines = vec![
                Line::from(Span::styled(
                    "KEYBOARD SHORTCUTS",
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from("  F1–F5         Switch tabs (ARIADNE / C++ / AGENTS / HISTORY / OPTIONS)"),
                Line::from("  Alt+1–5       Switch tabs directly"),
                Line::from("  F12           Toggle this help overlay"),
                Line::from("  Ctrl+L        Cycle skin (neural/sable/slate/amber/mint/graphite/paper)"),
                Line::from("  Ctrl+B        Toggle live Inspector sidebar"),
                Line::from("  Ctrl+R        Cycle reasoning view (hide/tail/full)"),
                Line::from("  Shift/Alt+↵   Insert newline in prompt"),
                Line::from("  Tab           Autocomplete /slash command"),
                Line::from("  ↑ / ↓         Prompt history (persisted)"),
                Line::from("  PageUp/Down   Scroll transcript"),
                Line::from("  Esc / Ctrl+C  Close modal / interrupt active turn"),
                Line::raw(""),
                Line::from(Span::styled(
                    "SLASH COMMANDS",
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                )),
                Line::from("  /doctor  /status  /tools  /model [name]  /confirm  /compact"),
                Line::from("  /plan [show|clear|<text>]  /rebase [note]  /context  /tab <name>"),
                Line::from("  /effort [level]  /skills [q]  /cron [...]  /gateway [...]"),
                Line::from("  /sessions  /resume <id>  /reasoning [hide|tail|full]  /verbose"),
                Line::from("  /skin [name]  /learn  /pin <note>  /maze <q>  /copy  /save <path>"),
                Line::from("  /web [port]  /retry  /interrupt  /turns [n]  /mcp  /slots  /metrics  /clear  /quit"),
                Line::raw(""),
                Line::from(Span::styled(
                    "Press F12 or Esc to close",
                    Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
                )),
            ];
            let overlay = Paragraph::new(lines)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(th.accent))
                        .title(Span::styled(
                            " Ariadne Help ",
                            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                        )),
                )
                .wrap(Wrap { trim: false });
            frame.render_widget(overlay, modal);
        }
        if let Some(ref active_modal) = self.active_modal {
            self.draw_active_modal(frame, area, active_modal);
        }
    }

    fn filtered_models(&self, filter: &str) -> Vec<String> {
        let needle = filter.trim().to_ascii_lowercase();
        self.available_models
            .iter()
            .filter(|m| needle.is_empty() || m.to_ascii_lowercase().contains(&needle))
            .cloned()
            .collect()
    }

    fn draw_active_modal(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        modal_state: &ActiveModal,
    ) {
        let th = &self.theme;
        match modal_state {
            ActiveModal::Slots => self.draw_slots_panel(frame, area),
            ActiveModal::Metrics => self.draw_metrics_panel(frame, area),
            ActiveModal::ToolDetails { name, toolset, description, params, scroll } => {
                self.draw_tool_details_panel(frame, area, name, toolset, description, params, *scroll);
            }
            ActiveModal::ProviderPicker { selected, note } => {
                let mw = area.width.saturating_sub(6).clamp(40, 78);
                let row_count = (self.provider_store.providers.len() + 1) as u16;
                let mh = (row_count + 7).min(area.height.saturating_sub(4)).max(10);
                let rect = Rect::new(
                    area.x + area.width.saturating_sub(mw) / 2,
                    area.y + area.height.saturating_sub(mh) / 2,
                    mw,
                    mh,
                );
                frame.render_widget(Clear, rect);
                let mut lines = Vec::new();
                let def_active = self.provider_store.active.is_none();
                let def_sel = *selected == 0;
                lines.push(Line::from(vec![
                    Span::styled(
                        if def_sel { "▸ " } else { "  " },
                        Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        if def_active { "* " } else { "  " },
                        Style::default().fg(th.ok).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{:<14}", "default"),
                        if def_sel {
                            Style::default().fg(th.text).add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(th.label)
                        },
                    ),
                    Span::styled(
                        format!("{}  (config.yaml)", self.base_model_cfg.base_url),
                        Style::default().fg(th.muted),
                    ),
                ]));
                for (i, p) in self.provider_store.providers.iter().enumerate() {
                    let sel = *selected == i + 1;
                    let act = self
                        .provider_store
                        .active
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(&p.name));
                    let model_txt = if p.model.is_empty() { "-" } else { &p.model };
                    lines.push(Line::from(vec![
                        Span::styled(
                            if sel { "▸ " } else { "  " },
                            Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            if act { "* " } else { "  " },
                            Style::default().fg(th.ok).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{:<14}", clip_chars(&p.name, 14)),
                            if sel {
                                Style::default().fg(th.text).add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(th.label)
                            },
                        ),
                        Span::styled(
                            format!("{}  {}  key:{}", p.base_url, model_txt, p.masked_api_key()),
                            Style::default().fg(th.muted),
                        ),
                    ]));
                }
                if !note.is_empty() {
                    lines.push(Line::raw(""));
                    lines.push(Line::from(Span::styled(
                        format!("  {note}"),
                        Style::default().fg(th.gold),
                    )));
                }
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(
                    "  ↑↓ select · enter switch · a add · p preset · t test · d delete · esc close",
                    Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
                )));
                let overlay = Paragraph::new(lines)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(th.accent))
                            .title(Span::styled(
                                " Providers (/provider) ",
                                Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                            )),
                    )
                    .wrap(Wrap { trim: false });
                frame.render_widget(overlay, rect);
            }
            ActiveModal::ProviderAdd {
                fields,
                focus,
                preset_idx,
                err,
            } => {
                let mw = area.width.saturating_sub(6).clamp(44, 74);
                let mh = 15u16.min(area.height.saturating_sub(4));
                let rect = Rect::new(
                    area.x + area.width.saturating_sub(mw) / 2,
                    area.y + area.height.saturating_sub(mh) / 2,
                    mw,
                    mh,
                );
                frame.render_widget(Clear, rect);
                let presets = builtin_provider_presets();
                let preset_name = presets
                    .get(*preset_idx % presets.len())
                    .map(|p| p.name.as_str())
                    .unwrap_or("limbo");
                let labels = [
                    ("Name", "e.g. openrouter or my-limbo"),
                    ("Base URL", "http://127.0.0.1:8080/v1"),
                    ("API Key", "literal or $OPENROUTER_API_KEY"),
                    ("Model", "leave empty to pick from /v1/models"),
                ];
                let mut lines = vec![
                    Line::from(Span::styled(
                        format!("  F2 cycles presets (next: {preset_name}) · Ctrl+V pastes"),
                        Style::default().fg(th.muted),
                    )),
                    Line::raw(""),
                ];
                for (idx, (label, hint)) in labels.iter().enumerate() {
                    let is_focus = *focus == idx;
                    let raw = &fields[idx];
                    let shown = if idx == 2 && !raw.is_empty() && !raw.starts_with('$') {
                        "•".repeat(raw.chars().count().min(40))
                    } else {
                        raw.clone()
                    };
                    let val_span = if raw.is_empty() {
                        Span::styled((*hint).to_owned(), Style::default().fg(th.dim))
                    } else {
                        Span::styled(
                            format!("{shown}{}", if is_focus { "▏" } else { "" }),
                            Style::default().fg(th.text),
                        )
                    };
                    lines.push(Line::from(vec![
                        Span::styled(
                            if is_focus { "▸ " } else { "  " },
                            Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{label:<10}"),
                            if is_focus {
                                Style::default().fg(th.gold).add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(th.label)
                            },
                        ),
                        val_span,
                    ]));
                }
                if !err.is_empty() {
                    lines.push(Line::raw(""));
                    lines.push(Line::from(Span::styled(
                        format!("  ✗ {err}"),
                        Style::default().fg(th.err),
                    )));
                }
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(
                    "  Tab/↑↓ field · Enter next/save · Ctrl+S save · F2 preset · Esc back",
                    Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
                )));
                let overlay = Paragraph::new(lines)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(th.accent))
                            .title(Span::styled(
                                " Add Provider ",
                                Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                            )),
                    )
                    .wrap(Wrap { trim: false });
                frame.render_widget(overlay, rect);
            }
            ActiveModal::ModelPicker {
                filter,
                selected,
                loading,
                err,
            } => {
                let filtered = self.filtered_models(filter);
                let mw = area.width.saturating_sub(6).clamp(40, 74);
                let mh = 18u16.min(area.height.saturating_sub(4)).max(10);
                let rect = Rect::new(
                    area.x + area.width.saturating_sub(mw) / 2,
                    area.y + area.height.saturating_sub(mh) / 2,
                    mw,
                    mh,
                );
                frame.render_widget(Clear, rect);
                let max_items = mh.saturating_sub(7) as usize;
                let mut lines = vec![
                    Line::from(vec![
                        Span::styled("  filter: ", Style::default().fg(th.label)),
                        Span::styled(
                            format!("{filter}▏"),
                            Style::default().fg(th.gold).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::raw(""),
                ];
                if *loading && filtered.is_empty() {
                    lines.push(Line::from(Span::styled(
                        "  loading models from /v1/models…",
                        Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
                    )));
                } else if !err.is_empty() && filtered.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("  ✗ {err}"),
                        Style::default().fg(th.err),
                    )));
                    if !filter.trim().is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!("  press Enter to use '{}' anyway", filter.trim()),
                            Style::default().fg(th.muted),
                        )));
                    }
                } else if filtered.is_empty() {
                    lines.push(Line::from(Span::styled(
                        if filter.trim().is_empty() {
                            "  no models returned — type a model name and press Enter".to_owned()
                        } else {
                            format!("  no match — press Enter to use '{}'", filter.trim())
                        },
                        Style::default().fg(th.muted),
                    )));
                } else {
                    let start = selected
                        .saturating_sub(max_items.saturating_sub(1))
                        .min(filtered.len().saturating_sub(max_items.max(1)));
                    for (idx, m) in filtered.iter().enumerate().skip(start).take(max_items.max(1)) {
                        let sel = idx == *selected;
                        let cur = m == &self.model;
                        lines.push(Line::from(vec![
                            Span::styled(
                                if sel { "▸ " } else { "  " },
                                Style::default().fg(th.hot).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                if cur { "* " } else { "  " },
                                Style::default().fg(th.ok).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                m.clone(),
                                if sel {
                                    Style::default().fg(th.text).add_modifier(Modifier::BOLD)
                                } else {
                                    Style::default().fg(th.label)
                                },
                            ),
                        ]));
                    }
                }
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(
                    "  type filter · ↑↓ select · enter switch · ctrl+r refresh · esc close",
                    Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
                )));
                let overlay = Paragraph::new(lines)
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(th.accent))
                            .title(Span::styled(
                                format!(" Models ({}) ", clip_chars(&self.base_url, 32)),
                                Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                            )),
                    )
                    .wrap(Wrap { trim: false });
                frame.render_widget(overlay, rect);
            }
        }
    }

    /// Shared status line for the #61 monitoring panels: loading / fresh /
    /// stale / unsupported / error, derived purely from snapshot age vs the
    /// configured 2x-interval staleness horizon.
    fn server_panel_status_line(
        &self,
        has_data: bool,
        issue: Option<&server_status::PollFailure>,
        age: Option<Duration>,
    ) -> Line<'static> {
        let th = &self.theme;
        let interval = Duration::from_secs(self.cfg.server_status.poll_interval_secs.max(1));
        let phase = server_status::classify_phase(has_data, issue, age, 2 * interval);
        let (txt, fg) = match phase {
            server_status::PanelPhase::Loading => ("polling server…".to_owned(), th.muted),
            server_status::PanelPhase::Fresh => ("data fresh".to_owned(), th.ok),
            server_status::PanelPhase::Stale => {
                let ago = age
                    .map(|a| fmt_secs(a.as_secs_f32()))
                    .unwrap_or_else(|| "?".to_owned());
                (
                    format!("last refresh {ago} ago — STALE (> 2x interval)"),
                    th.gold,
                )
            }
            server_status::PanelPhase::Unsupported => {
                let r = issue.map(|f| f.to_string()).unwrap_or_default();
                (format!("unsupported — {r}"), th.err)
            }
            server_status::PanelPhase::Error => {
                let m = issue
                    .map(|f| f.to_string())
                    .unwrap_or_else(|| "unavailable".to_owned());
                (format!("error — {m} (will retry)"), th.err)
            }
        };
        Line::from(Span::styled(format!("  {txt}"), Style::default().fg(fg)))
    }

    /// #112: dedicated read-only tool schema overlay for `/tools <name>`. Renders the tool name,
    /// description, required fields, per-property types and the full input schema; long schemas
    /// scroll, narrow windows keep the panel inside the terminal, and nothing here mutates state.
    // one modal variant feeds one drawer; a param bundle would only add indirection (repo precedent: same allow elsewhere).
    #[allow(clippy::too_many_arguments)]
    fn draw_tool_details_panel(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        name: &str,
        toolset: &str,
        description: &str,
        params: &Value,
        scroll: usize,
    ) {
        let th = &self.theme;
        // slots-style clamp: the panel never exceeds the terminal on narrow windows
        let mw = area.width.saturating_sub(4).clamp(28, 90).min(area.width.max(1));
        let mh = area.height.saturating_sub(4).clamp(10, 26).min(area.height.max(1));
        let rect = Rect::new(
            area.x + area.width.saturating_sub(mw) / 2,
            area.y + area.height.saturating_sub(mh) / 2,
            mw,
            mh,
        );
        frame.render_widget(Clear, rect);
        let inner_w = rect.width.saturating_sub(2).max(1) as usize;

        let mut content: Vec<Line<'static>> = Vec::new();
        content.push(Line::from(vec![
            Span::styled(
                format!("TOOL · {name}"),
                Style::default().fg(th.label).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  [{toolset}]"), Style::default().fg(th.muted)),
        ]));
        content.push(Line::raw(""));
        let desc = description.trim();
        if !desc.is_empty() {
            for row in wrap_spans_to_width(vec![Span::raw(desc.to_owned())], inner_w) {
                content.push(Line::from(row.0));
            }
            content.push(Line::raw(""));
        }
        let required: Vec<&str> = params
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        content.push(Line::from(Span::styled(
            if required.is_empty() {
                "required: —".to_owned()
            } else {
                format!("required: {}", required.join(", "))
            },
            Style::default().fg(th.text),
        )));
        if let Some(props) = params.get("properties").and_then(Value::as_object)
            && !props.is_empty()
        {
            content.push(Line::raw(""));
            content.push(Line::from(Span::styled("parameters:", Style::default().fg(th.label))));
            for (k, spec) in props {
                let ty = spec.get("type").and_then(Value::as_str).unwrap_or("any");
                let req = if required.contains(&k.as_str()) { " (required)" } else { "" };
                let pdesc = spec.get("description").and_then(Value::as_str).unwrap_or("");
                let line = if pdesc.is_empty() {
                    format!("  {k}: {ty}{req}")
                } else {
                    format!("  {k}: {ty}{req} — {pdesc}")
                };
                for row in wrap_spans_to_width(vec![Span::raw(line)], inner_w) {
                    content.push(Line::from(row.0));
                }
            }
        }
        if let Ok(pretty) = serde_json::to_string_pretty(params) {
            content.push(Line::raw(""));
            content.push(Line::from(Span::styled(
                "input schema:",
                Style::default().fg(th.label),
            )));
            for text in pretty.lines() {
                for row in wrap_spans_to_width(vec![Span::raw(text.to_owned())], inner_w) {
                    content.push(Line::from(row.0));
                }
            }
        }

        let footer_h = 1u16;
        let viewport = rect.height.saturating_sub(footer_h).max(1) as usize;
        let total = content.len();
        // clamp on resize too: a shrink never shows past the end, a grow never shows blanks
        let start = scroll.min(total.saturating_sub(1));
        let end = (start + viewport).min(total);
        frame.render_widget(
            Paragraph::new(content[start..end].to_vec()),
            Rect::new(
                rect.x + 1,
                rect.y,
                rect.width.saturating_sub(2),
                rect.height.saturating_sub(footer_h),
            ),
        );
        let pos = if total > viewport {
            format!(
                "lines {}–{} / {} · ↑↓ scroll · PgUp/PgDn page · Home top · Esc close",
                start + 1,
                end,
                total
            )
        } else {
            "↑↓ scroll · Esc close".to_owned()
        };
        frame.render_widget(
            Paragraph::new(vec![Line::from(Span::styled(
                format!("  {pos}"),
                Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
            ))]),
            Rect::new(rect.x, rect.y + rect.height.saturating_sub(1), rect.width, 1),
        );
    }

    /// Read-only live slot table (#61). Renders sanitized fields only: id,
    /// n_ctx, processing state. Never the URL, never auth material.
    fn draw_slots_panel(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let th = &self.theme;
        let mw = area.width.saturating_sub(6).clamp(48, 84);
        let mh = 20u16.min(area.height.saturating_sub(4)).max(8);
        let rect = Rect::new(
            area.x + area.width.saturating_sub(mw) / 2,
            area.y + area.height.saturating_sub(mh) / 2,
            mw,
            mh,
        );
        frame.render_widget(Clear, rect);
        let snap = self.slots_snapshot.as_ref();
        let mut lines = vec![
            Line::from(Span::styled(
                "SLOT TABLE — sanitized view (id · n_ctx · state)",
                Style::default().fg(th.label),
            )),
            Line::raw(""),
            self.server_panel_status_line(
                snap.is_some(),
                self.slots_issue.as_ref(),
                snap.map(|s| s.fetched_at.elapsed()),
            ),
        ];
        if let Some(snap) = snap {
            if let Some(issue) = &self.slots_issue {
                lines.push(Line::from(Span::styled(
                    format!("  last poll: {issue}"),
                    Style::default().fg(th.muted),
                )));
            }
            if snap.data.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  server reports zero slots",
                    Style::default().fg(th.muted),
                )));
            }
            let max_rows = mh.saturating_sub(8) as usize;
            for row in snap.data.iter().take(max_rows.max(1)) {
                let ctx = row
                    .n_ctx
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "—".to_owned());
                let (state_txt, state_fg) = if row.is_processing {
                    ("processing", th.ok)
                } else {
                    ("idle", th.muted)
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("#{:<4}", row.id), Style::default().fg(th.text)),
                    Span::styled(format!("n_ctx={ctx:<9} "), Style::default().fg(th.text)),
                    Span::styled(state_txt, Style::default().fg(state_fg)),
                ]));
            }
            if snap.data.len() > max_rows.max(1) {
                lines.push(Line::from(Span::styled(
                    format!("  … {} more", snap.data.len() - max_rows.max(1)),
                    Style::default().fg(th.muted),
                )));
            }
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            format!(
                "  esc close · polls every {}s · sanitized fields only",
                self.cfg.server_status.poll_interval_secs.max(1)
            ),
            Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
        )));
        let overlay = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(th.accent))
                    .title(Span::styled(
                        " Live Slots (/slots) ",
                        Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                    )),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(overlay, rect);
    }

    /// Read-only live metrics list (#61). Renders sanitized named samples
    /// (metric name + numeric value); labels and any raw exposition text are
    /// not shown. Never the URL, never auth material.
    fn draw_metrics_panel(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let th = &self.theme;
        let mw = area.width.saturating_sub(6).clamp(48, 84);
        let mh = 20u16.min(area.height.saturating_sub(4)).max(8);
        let rect = Rect::new(
            area.x + area.width.saturating_sub(mw) / 2,
            area.y + area.height.saturating_sub(mh) / 2,
            mw,
            mh,
        );
        frame.render_widget(Clear, rect);
        let snap = self.metrics_snapshot.as_ref();
        let mut lines = vec![
            Line::from(Span::styled(
                "METRICS — sanitized samples (name · value)",
                Style::default().fg(th.label),
            )),
            Line::raw(""),
            self.server_panel_status_line(
                snap.is_some(),
                self.metrics_issue.as_ref(),
                snap.map(|s| s.fetched_at.elapsed()),
            ),
        ];
        if let Some(snap) = snap {
            if let Some(issue) = &self.metrics_issue {
                lines.push(Line::from(Span::styled(
                    format!("  last poll: {issue}"),
                    Style::default().fg(th.muted),
                )));
            }
            if snap.data.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  server reports no metrics",
                    Style::default().fg(th.muted),
                )));
            }
            let max_rows = mh.saturating_sub(8) as usize;
            for sample in snap.data.iter().take(max_rows.max(1)) {
                let name = clip_chars(&sample.name, 40);
                lines.push(Line::from(vec![
                    Span::styled(name, Style::default().fg(th.text)),
                    Span::styled(format!("  {}", sample.value), Style::default().fg(th.gold)),
                ]));
            }
            if snap.data.len() > max_rows.max(1) {
                lines.push(Line::from(Span::styled(
                    format!("  … {} more", snap.data.len() - max_rows.max(1)),
                    Style::default().fg(th.muted),
                )));
            }
        }
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            format!(
                "  esc close · labels hidden · polls every {}s",
                self.cfg.server_status.poll_interval_secs.max(1)
            ),
            Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
        )));
        let overlay = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(th.accent))
                    .title(Span::styled(
                        " Live Metrics (/metrics) ",
                        Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                    )),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(overlay, rect);
    }
}

fn entry_copy_text(entry: &Entry) -> Option<String> {
    match entry {
        Entry::User { text, .. } => Some(text.clone()),
        Entry::Assistant { text, .. } => Some(text.clone()),
        Entry::Reasoning { text, .. } => Some(text.clone()),
        Entry::Tool { name, args, result } => {
            let mut s = if args.is_empty() {
                name.clone()
            } else {
                format!("{name} {args}")
            };
            if let Some((_, out, _)) = result
                && !out.is_empty()
            {
                s.push('\n');
                s.push_str(out);
            }
            Some(s)
        }
        Entry::Memory { text, .. } => Some(text.clone()),
        Entry::Error(text) => Some(text.clone()),
        _ => None,
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn encode_utf16_nul(text: &str) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::with_capacity(text.len() + 1);
    out.extend(text.encode_utf16());
    out.push(0);
    out
}

#[cfg(windows)]
fn copy_to_windows_clipboard(text: &str) -> Result<(), String> {
    use std::ffi::c_void;

    const GMEM_MOVEABLE: u32 = 0x0002;
    const CF_UNICODETEXT: u32 = 13;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
        fn CloseClipboard() -> i32;
    }

    let units = encode_utf16_nul(text);
    let byte_len = units
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or_else(|| "clipboard payload too large".to_owned())?;

    unsafe {
        let mut opened = false;
        for attempt in 0..5 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            if attempt < 4 {
                thread::sleep(Duration::from_millis(10));
            }
        }
        if !opened {
            return Err("could not open Windows clipboard".to_owned());
        }

        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            let _ = CloseClipboard();
            return Err("GlobalAlloc failed for clipboard".to_owned());
        }
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return Err("GlobalLock failed for clipboard".to_owned());
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
        let _ = GlobalUnlock(hmem);

        let _ = EmptyClipboard();
        let res = SetClipboardData(CF_UNICODETEXT, hmem);
        if res.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return Err("SetClipboardData failed".to_owned());
        }
        let _ = CloseClipboard();
        Ok(())
    }
}

fn normalize_for_clipboard(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

const MAX_OSC52_BYTES: usize = 74_994;

#[cfg_attr(windows, allow(dead_code))]
fn format_osc52_sequence(payload: &str, tmux: bool, sel: char) -> String {
    let mut end = payload.len().min(MAX_OSC52_BYTES);
    while end > 0 && !payload.is_char_boundary(end) {
        end -= 1;
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&payload.as_bytes()[..end]);
    let seq = format!("\x1b]52;{sel};{b64}\x07");
    if !tmux {
        return seq;
    }
    let mut esc = String::with_capacity(seq.len() + 8);
    for ch in seq.chars() {
        if ch == '\x1b' {
            esc.push('\x1b');
        }
        esc.push(ch);
    }
    format!("\x1bPtmux;{esc}\x1b\\")
}

#[cfg(not(windows))]
fn run_local_clipboard(candidates: &[(&str, &[&str])], payload: &str) -> bool {
    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(payload.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}

fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let text = normalize_for_clipboard(text);
    #[cfg(windows)]
    {
        copy_to_windows_clipboard(text)
    }
    #[cfg(not(windows))]
    {
        let mode = std::env::var("DD_CLIP").unwrap_or_default();
        if mode == "off" {
            return Err("clipboard disabled (DD_CLIP=off)".to_owned());
        }
        let mut candidates: Vec<(&'static str, &'static [&'static str])> = Vec::new();
        if mode != "osc52" {
            #[cfg(target_os = "macos")]
            candidates.push(("pbcopy", &[]));
            if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
                candidates.push(("wl-copy", &[]));
            }
            if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
                candidates.push(("xclip", &["-selection", "clipboard"]));
                candidates.push(("xsel", &["--clipboard", "--input"]));
            }
            if std::env::var_os("TERMUX_VERSION").is_some_and(|v| !v.is_empty()) {
                candidates.push(("termux-clipboard-set", &[]));
            }
        }
        if std::io::stdout().is_terminal() {
            if !candidates.is_empty() {
                let owned = text.to_owned();
                thread::spawn(move || {
                    let _ = run_local_clipboard(&candidates, &owned);
                });
            }
            let tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
            let mut seq = format_osc52_sequence(text, tmux, 'c');
            seq.push_str(&format_osc52_sequence(text, tmux, 'p'));
            let mut out = std::io::stdout().lock();
            out.write_all(seq.as_bytes())
                .and_then(|()| out.flush())
                .map_err(|e| format!("osc52 write failed: {e}"))?;
            Ok(())
        } else if run_local_clipboard(&candidates, text) {
            Ok(())
        } else {
            Err("no clipboard tool available (wl-copy / xclip / xsel / pbcopy)".to_owned())
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn decode_utf16_nul(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let decoded = String::from_utf16_lossy(&units[..end]);
    if let Some(stripped) = decoded.strip_prefix('\u{FEFF}') {
        stripped.to_owned()
    } else {
        decoded
    }
}

#[cfg(windows)]
fn read_from_windows_clipboard() -> Result<String, String> {
    use std::ffi::c_void;

    const CF_UNICODETEXT: u32 = 13;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalSize(h_mem: *mut c_void) -> usize;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: *mut c_void) -> i32;
        fn GetClipboardData(u_format: u32) -> *mut c_void;
        fn CloseClipboard() -> i32;
    }

    unsafe {
        let mut opened = false;
        for attempt in 0..5 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            if attempt < 4 {
                thread::sleep(Duration::from_millis(10));
            }
        }
        if !opened {
            return Err("could not open Windows clipboard".to_owned());
        }

        let hmem = GetClipboardData(CF_UNICODETEXT);
        if hmem.is_null() {
            let _ = CloseClipboard();
            return Ok(String::new());
        }
        let max_units = GlobalSize(hmem) / std::mem::size_of::<u16>();
        if max_units == 0 {
            let _ = CloseClipboard();
            return Ok(String::new());
        }
        let ptr = GlobalLock(hmem) as *const u16;
        if ptr.is_null() {
            let _ = CloseClipboard();
            return Err("GlobalLock failed for clipboard".to_owned());
        }
        let slice = std::slice::from_raw_parts(ptr, max_units);
        let text = decode_utf16_nul(slice);
        let _ = GlobalUnlock(hmem);
        let _ = CloseClipboard();
        Ok(text)
    }
}

fn read_from_clipboard() -> Result<String, String> {
    #[cfg(windows)]
    {
        read_from_windows_clipboard()
    }
    #[cfg(not(windows))]
    {
        let candidates: &[(&str, &[&str])] = &[
            ("wl-paste", &["--no-newline"]),
            ("xclip", &["-o", "-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--output"]),
            ("pbpaste", &[]),
            ("termux-clipboard-get", &[]),
        ];
        for (bin, args) in candidates {
            if let Ok(output) = Command::new(bin).args(*args).output()
                && output.status.success()
                && let Ok(text) = String::from_utf8(output.stdout)
            {
                return Ok(text);
            }
        }
        Err("no clipboard tool available (wl-paste / xclip / xsel / pbpaste)".to_owned())
    }
}

fn paste_from_clipboard(state: &mut TuiState) {
    match read_from_clipboard() {
        Ok(text) if !text.is_empty() => {
            let len = text.len();
            state.input.insert_str(&text);
            state.set_transient_note(format!("pasted {len} bytes"), false);
        }
        Ok(_) => {
            state.set_transient_note("clipboard is empty", true);
        }
        Err(_) => {
            state.set_transient_note("paste failed", true);
        }
    }
}

fn summarize_tool_args(name: &str, raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return clip_chars(raw, 120);
    };
    match name {
        "read_file" | "write_file" | "view_image" => {
            v.get("path").and_then(Value::as_str).unwrap_or("").to_owned()
        }
        "edit_file" => {
            let p = v.get("path").and_then(Value::as_str).unwrap_or("");
            format!("{p} (replace)")
        }
        "list_dir" => v.get("path").and_then(Value::as_str).unwrap_or(".").to_owned(),
        "grep_files" => {
            let pat = v.get("pattern").and_then(Value::as_str).unwrap_or("");
            let p = v.get("path").and_then(Value::as_str).unwrap_or(".");
            format!("\"{pat}\" in {p}")
        }
        "web_fetch" => v.get("url").and_then(Value::as_str).unwrap_or("").to_owned(),
        "run_terminal" => {
            let cmd = v.get("cmd").and_then(Value::as_str).unwrap_or("");
            clip_chars(cmd, 120)
        }
        "job" => {
            let act = v.get("action").and_then(Value::as_str).unwrap_or("");
            if let Some(id) = v.get("job_id").and_then(Value::as_str) {
                format!("{act} {id}")
            } else {
                act.to_owned()
            }
        }
        "mazemaker_recall" => {
            let q = v.get("query").and_then(Value::as_str).unwrap_or("");
            format!("\"{}\"", clip_chars(q, 100))
        }
        "mazemaker_get" => {
            if let Some(arr) = v.get("memory_ids").and_then(Value::as_array) {
                let ids: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_i64)
                    .map(|id| id.to_string())
                    .collect();
                format!("ids=[{}]", clip_chars(&ids.join(", "), 100))
            } else if let Some(id) = v.get("memory_id").and_then(Value::as_i64) {
                format!("id={id}")
            } else {
                String::new()
            }
        }
        "mazemaker_think" => {
            let id = v.get("memory_id").and_then(Value::as_i64).unwrap_or(0);
            if let Some(d) = v.get("depth").and_then(Value::as_i64) {
                format!("id={id} depth={d}")
            } else {
                format!("id={id}")
            }
        }
        "mazemaker_browse" => {
            if let Some(p) = v.get("label_prefix").and_then(Value::as_str) {
                p.to_owned()
            } else if let Some(lim) = v.get("limit").and_then(Value::as_i64) {
                format!("limit={lim}")
            } else {
                "recent".to_owned()
            }
        }
        "mazemaker_remember" => {
            let t = v
                .get("label")
                .or_else(|| v.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            clip_chars(t, 100)
        }
        "delegate_task" => {
            let g = v.get("goal").and_then(Value::as_str).unwrap_or("");
            clip_chars(g, 100)
        }
        "desktop_type" => {
            if v.get("secret").and_then(Value::as_bool) == Some(true) {
                "[REDACTED] (secret)".to_owned()
            } else {
                let t = v.get("text").and_then(Value::as_str).unwrap_or("");
                clip_chars(t, 100)
            }
        }
        "desktop_click" => {
            let dx = v.get("dx").and_then(Value::as_i64).unwrap_or(0);
            let dy = v.get("dy").and_then(Value::as_i64).unwrap_or(0);
            let target = v
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| v.get("window_id").and_then(Value::as_i64).map(|id| format!("#{id}")))
                .unwrap_or_default();
            if target.is_empty() {
                format!("({dx}, {dy})")
            } else {
                format!("{target} ({dx}, {dy})")
            }
        }
        "desktop_launch" => v.get("app_id").and_then(Value::as_str).unwrap_or("").to_owned(),
        "desktop_key" => v
            .get("keys")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default(),
        "desktop_focus" | "desktop_close" => v
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| v.get("window_id").and_then(Value::as_i64).map(|id| format!("#{id}")))
            .unwrap_or_default(),
        "desktop_scroll" => format!("clicks={}", v.get("clicks").and_then(Value::as_i64).unwrap_or(0)),
        "desktop_wait" => v.get("title").and_then(Value::as_str).unwrap_or("").to_owned(),
        "desktop_clipboard_set" => {
            let t = v.get("text").and_then(Value::as_str).unwrap_or("");
            clip_chars(t, 80)
        }
        _ => clip_chars(raw, 120),
    }
}

fn format_tool_detail(name: &str, toolset: &str, description: &str, params: &Value) -> String {
    let mut lines = vec![format!("tool: {name}  [{toolset}]")];
    if !description.trim().is_empty() {
        lines.push(format!("  {description}"));
    }
    if let Some(props) = params.get("properties").and_then(Value::as_object)
        && !props.is_empty()
    {
        let required: Vec<&str> = params
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        lines.push("parameters:".to_owned());
        for (k, spec) in props {
            let ty = spec
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("any");
            let req = if required.contains(&k.as_str()) {
                " (required)"
            } else {
                ""
            };
            let desc = spec
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            if desc.is_empty() {
                lines.push(format!("  {k}: {ty}{req}"));
            } else {
                lines.push(format!("  {k}: {ty}{req} — {desc}"));
            }
        }
    }
    lines.join("\n")
}

/// Resolve a dynamic `/<mcp-server> [tool] [--help]` command.
/// Returns `None` for Unix paths (containing a second `/` in the command word)
/// or unknown server names.
fn parse_mcp_slash(raw: &str, cfg: &Config) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    if head.is_empty() || head.contains('/') || !cfg.mcp.servers.contains_key(head) {
        return None;
    }
    let arg = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    Some((head.to_owned(), arg))
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract `(mm_dd_hh_mm, rest)` when a memory begins with `session:... @ YYYY-MM-DDTHH:MM:...`.
fn split_session_header(content: &str) -> (Option<String>, &str) {
    let trimmed = content.trim_start();
    let Some((first_line, rest)) = trimmed.split_once('\n') else {
        return (None, content);
    };
    if !first_line.starts_with("session:") {
        return (None, content);
    }
    let stamp = first_line.split_once(" @ ").and_then(|(_, ts)| {
        let b = ts.trim().as_bytes();
        // YYYY-MM-DDTHH:MM
        if b.len() >= 16 && b[4] == b'-' && b[7] == b'-' && (b[10] == b'T' || b[10] == b' ') && b[13] == b':' {
            Some(format!("{} {}", &ts.trim()[5..10], &ts.trim()[11..16]))
        } else {
            None
        }
    });
    (stamp, rest.trim_start())
}

fn parse_maze_rows(raw: &str) -> Vec<MazeRow> {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let Some(items) = (match &val {
        Value::Array(arr) => Some(arr.as_slice()),
        Value::Object(map) => map
            .get("memories")
            .or_else(|| map.get("results"))
            .and_then(Value::as_array)
            .map(Vec::as_slice),
        _ => None,
    }) else {
        return Vec::new();
    };

    let mut rows = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.contains_key("_hint") && !obj.contains_key("id") && !obj.contains_key("content") {
            continue;
        }
        if obj.get("found").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let mem = obj.get("memory").and_then(Value::as_object).unwrap_or(obj);
        let id = mem
            .get("id")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_i64);
        let raw_label = mem
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_content = mem
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("");

        if id.is_none() && raw_label.is_none() && raw_content.is_empty() {
            continue;
        }

        let (stamp, body_src) = split_session_header(raw_content);
        let label = match (raw_label, stamp.as_deref()) {
            (Some(l), Some(ts)) if l.starts_with("auto:reasoning:") => format!("thought {ts}"),
            (Some(l), Some(ts)) if l.starts_with("auto:turn:") => format!("turn {ts}"),
            (Some(l), _) => l.to_owned(),
            (None, _) => String::new(),
        };
        let kind = if raw_label.is_some_and(|l| l.starts_with("auto:reasoning:")) {
            MazeRowKind::Thought
        } else if raw_label.is_some_and(|l| l.starts_with("auto:turn:")) {
            MazeRowKind::Turn
        } else if obj.get("linked").and_then(Value::as_bool) == Some(true) {
            MazeRowKind::Linked
        } else {
            MazeRowKind::Curated
        };
        let score = obj
            .get("similarity")
            .or_else(|| obj.get("score"))
            .and_then(Value::as_f64);

        let body = if let Some(after_u) = body_src.strip_prefix("=== USER ===") {
            if let Some((user_part, asst_part)) = after_u.split_once("=== ASSISTANT ===") {
                let u = clip_chars(&collapse_ws(user_part), 90);
                let a = collapse_ws(asst_part);
                if a.is_empty() {
                    format!("“{u}”")
                } else {
                    format!("“{u}” → {a}")
                }
            } else {
                let u = clip_chars(&collapse_ws(after_u), 90);
                format!("“{u}”")
            }
        } else if let Some(after_r) = body_src.strip_prefix("=== REASONING ===") {
            collapse_ws(after_r)
        } else {
            collapse_ws(body_src)
        };
        let snippet = clip_chars(&body, 220);

        rows.push(MazeRow {
            kind,
            id,
            label,
            score,
            snippet,
        });
    }
    rows
}

fn format_maze_memories(raw: &str) -> Option<String> {
    let parsed = parse_maze_rows(raw);
    if parsed.is_empty() {
        return None;
    }
    let lines: Vec<String> = parsed
        .into_iter()
        .filter_map(|row| {
            let mut head = Vec::new();
            if let Some(i) = row.id {
                head.push(format!("#{i}"));
            }
            if !row.label.is_empty() {
                head.push(row.label);
            }
            let head_str = head.join(" ");
            match (head_str.is_empty(), row.snippet.is_empty()) {
                (false, false) => Some(format!("{head_str}  {}", row.snippet)),
                (false, true) => Some(head_str),
                (true, false) => Some(row.snippet),
                (true, true) => None,
            }
        })
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn clip_to_display_width(s: &str, max_w: usize) -> String {
    use unicode_width::UnicodeWidthChar;

    if max_w == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(s) <= max_w {
        return s.to_owned();
    }
    let budget = max_w.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > budget {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

fn summarize_tool_result(name: &str, ok: bool, raw: &str) -> String {
    if !ok {
        if let Ok(v) = serde_json::from_str::<Value>(raw)
            && let Some(e) = v.get("error").and_then(Value::as_str)
        {
            return clip_chars(e, 160);
        }
        return clip_chars(raw, 160);
    }
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return clip_chars(raw.lines().next().unwrap_or(""), 160);
    };
    match name {
        "mazemaker_recall" | "mazemaker_browse" | "mazemaker_get" | "mazemaker_think" => {
            let items: Option<&[Value]> = match &v {
                Value::Array(arr) => Some(arr.as_slice()),
                Value::Object(map) => map
                    .get("memories")
                    .or_else(|| map.get("results"))
                    .and_then(Value::as_array)
                    .map(Vec::as_slice),
                _ => None,
            };
            if let Some(arr) = items {
                let real: Vec<&Value> = arr
                    .iter()
                    .filter(|item| {
                        item.as_object().is_some_and(|o| {
                            !(o.contains_key("_hint")
                                && !o.contains_key("id")
                                && !o.contains_key("content"))
                                && o.get("found").and_then(Value::as_bool) != Some(false)
                        })
                    })
                    .collect();
                let count = real.len();
                let previews: Vec<String> = real
                    .iter()
                    .take(3)
                    .map(|item| {
                        let mem = item.get("memory").unwrap_or(item);
                        let id = mem
                            .get("id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_i64);
                        let label = mem
                            .get("label")
                            .and_then(Value::as_str)
                            .map(|l| clip_chars(l, 28));
                        match (id, label) {
                            (Some(i), Some(l)) => format!("#{i} {l}"),
                            (Some(i), None) => format!("#{i}"),
                            (None, Some(l)) => l,
                            (None, None) => "item".to_owned(),
                        }
                    })
                    .collect();
                let noun = if count == 1 { "memory" } else { "memories" };
                if previews.is_empty() {
                    format!("0 {noun}")
                } else {
                    format!("{count} {noun}: {}", previews.join(", "))
                }
            } else {
                clip_chars(raw, 160)
            }
        }
        "read_file" => format!("{} bytes", v.get("bytes").and_then(Value::as_u64).unwrap_or(0)),
        "write_file" => format!("wrote {} bytes", v.get("bytes").and_then(Value::as_u64).unwrap_or(0)),
        "edit_file" => format!(
            "{} replacement(s), {} bytes",
            v.get("replacements").and_then(Value::as_u64).unwrap_or(0),
            v.get("bytes").and_then(Value::as_u64).unwrap_or(0)
        ),
        "list_dir" => format!("{} entries", v.get("count").and_then(Value::as_u64).unwrap_or(0)),
        "grep_files" => format!("{} match(es)", v.get("count").and_then(Value::as_u64).unwrap_or(0)),
        "web_fetch" => format!(
            "HTTP {} ({} B)",
            v.get("status").and_then(Value::as_u64).unwrap_or(0),
            v.get("bytes").and_then(Value::as_u64).unwrap_or(0)
        ),
        "run_terminal" => {
            let code = v.get("exit_code").and_then(Value::as_i64).unwrap_or(-1);
            let ms = v.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
            format!("exit {code} ({ms}ms)")
        }
        "delegate_task" => {
            let status = v.get("status").and_then(Value::as_str).unwrap_or("done");
            let iters = v.get("iterations").and_then(Value::as_u64).unwrap_or(0);
            format!("{status} ({iters} turns)")
        }
        "todo" => {
            let open = v.get("open").and_then(Value::as_u64).unwrap_or(0);
            let total = v.get("total").and_then(Value::as_u64).unwrap_or(0);
            format!("{open} open of {total}")
        }
        _ => clip_chars(raw, 160),
    }
}

fn sidebar_title(label: String, b_st: Style, head: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled("┤ ", b_st),
        Span::styled(label, head),
        Span::styled(" ├", b_st),
    ])
}

fn gradient_bar_spans(filled: usize, total: usize, th: &Theme) -> Vec<Span<'static>> {
    let mint = Color::Rgb(0x44, 0xEE, 0x99);
    let lime = Color::Rgb(0xAA, 0xEE, 0x55);
    let amber = Color::Rgb(0xFF, 0xAA, 0x33);
    let coral = Color::Rgb(0xFF, 0x55, 0x66);
    let mut spans = Vec::with_capacity(total);
    let denom = total.saturating_sub(1).max(1) as f32;
    for i in 0..total {
        if i < filled {
            let t = i as f32 / denom;
            let col = if t < 0.35 {
                lerp_rgb(mint, lime, t / 0.35)
            } else if t < 0.72 {
                lerp_rgb(lime, amber, (t - 0.35) / 0.37)
            } else {
                lerp_rgb(amber, coral, (t - 0.72) / 0.28)
            };
            spans.push(Span::styled("▰", Style::default().fg(col)));
        } else {
            spans.push(Span::styled("▱", Style::default().fg(th.dim)));
        }
    }
    spans
}

fn sparkline_spans(hist: &[f64], th: &Theme) -> Vec<Span<'static>> {
    if hist.is_empty() {
        return Vec::new();
    }
    let mx = hist.iter().copied().fold(0.0_f64, f64::max);
    let start = hist.len().saturating_sub(10);
    let slice = &hist[start..];
    let orange = Color::Rgb(0xFF, 0x8C, 0x42);
    let denom = slice.len().saturating_sub(1).max(1) as f32;
    slice
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let lvl = if mx > 0.0 {
                ((v / mx) * 7.0 + 0.5).clamp(0.0, 7.0) as usize
            } else {
                0
            };
            let t = i as f32 / denom;
            let col = if t < 0.5 {
                lerp_rgb(th.gold, orange, t * 2.0)
            } else {
                lerp_rgb(orange, th.hot, (t - 0.5) * 2.0)
            };
            Span::styled(SPARK[lvl].to_string(), Style::default().fg(col))
        })
        .collect()
}

fn build_subagent_tile_parts(
    tile: &SubagentTile,
    width: usize,
    output_height: usize,
    th: &Theme,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let val_w = width.saturating_sub(8).max(8);
    let status_col = match tile.status {
        SubagentStatus::Running => th.hot,
        SubagentStatus::Completed => th.ok,
        SubagentStatus::MaxIterations => th.warn,
        SubagentStatus::Failed | SubagentStatus::Interrupted => th.err,
    };
    let (state_text, state_col) = if let Some(ref tool) = tile.current_tool {
        (format!("▸ {tool}…"), th.gold)
    } else {
        (
            format!(
                "{} · {} tool{}",
                tile.status.label(),
                tile.tool_calls,
                if tile.tool_calls == 1 { "" } else { "s" }
            ),
            status_col,
        )
    };
    let action_0 = tile.recent_actions.first().map(String::as_str).unwrap_or("—");
    let action_1 = tile.recent_actions.get(1).map(String::as_str).unwrap_or("—");
    let elapsed_ms = tile
        .finished_ms
        .unwrap_or_else(|| tile.started_at.elapsed().as_millis() as u64);
    let fixed_lines = vec![
        Line::from(vec![
            Span::styled("goal:   ", Style::default().fg(th.label)),
            Span::styled(
                clip_chars(&tile.goal, val_w),
                Style::default().fg(th.text).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("folder: ", Style::default().fg(th.label)),
            Span::styled(
                clip_chars(&tile.folder, val_w),
                Style::default().fg(th.muted),
            ),
        ]),
        Line::from(vec![
            Span::styled("state:  ", Style::default().fg(th.label)),
            Span::styled(clip_chars(&state_text, val_w), Style::default().fg(state_col)),
        ]),
        Line::from(vec![
            Span::styled("action: ", Style::default().fg(th.label)),
            Span::styled(
                clip_chars(action_0, val_w),
                Style::default().fg(if tile.recent_actions.is_empty() {
                    th.muted
                } else {
                    th.accent
                }),
            ),
        ]),
        Line::from(vec![
            Span::styled("action: ", Style::default().fg(th.label)),
            Span::styled(
                clip_chars(action_1, val_w),
                Style::default().fg(if tile.recent_actions.len() < 2 {
                    th.muted
                } else {
                    th.accent
                }),
            ),
        ]),
        Line::from(vec![
            Span::styled("turn:   ", Style::default().fg(th.label)),
            Span::styled(
                clip_chars(
                    &format!(
                        "{}/{} · {}",
                        tile.iteration,
                        tile.max_iterations,
                        fmt_ms(elapsed_ms)
                    ),
                    val_w,
                ),
                Style::default().fg(th.muted),
            ),
        ]),
    ];

    if output_height == 0 {
        return (fixed_lines, Vec::new());
    }
    let source = if !tile.output_stream.trim().is_empty() {
        tile.output_stream.as_str()
    } else if let Some(ref err) = tile.error {
        err.as_str()
    } else {
        tile.summary.as_str()
    };
    let wrap_w = width.max(8);
    let mut wrapped: Vec<Line<'static>> = Vec::new();
    for raw in source.split('\n') {
        let style = if raw.starts_with("◈ ") {
            Style::default().fg(th.muted).add_modifier(Modifier::ITALIC)
        } else if raw.starts_with("▸ ") {
            Style::default().fg(th.accent)
        } else if raw.starts_with("◂ ") {
            Style::default().fg(th.muted)
        } else if raw.starts_with("✗ ") {
            Style::default().fg(th.err)
        } else {
            Style::default().fg(th.text)
        };
        for (spans, _) in wrap_spans_to_width(vec![Span::styled(raw.to_owned(), style)], wrap_w) {
            wrapped.push(Line::from(spans));
        }
    }
    while wrapped
        .last()
        .is_some_and(|l| l.to_string().trim().is_empty())
    {
        wrapped.pop();
    }
    let skip = wrapped.len().saturating_sub(output_height);
    let output_lines: Vec<Line<'static>> = wrapped.into_iter().skip(skip).collect();
    (fixed_lines, output_lines)
}

fn wrap_spans_to_width(spans: Vec<Span<'static>>, max_w: usize) -> Vec<(Vec<Span<'static>>, usize)> {
    use unicode_width::UnicodeWidthChar;

    let cap = max_w.max(1);
    let mut flat: Vec<(String, Style, usize)> = Vec::new();
    for sp in spans {
        let mut span_clusters: Vec<String> = Vec::new();
        for ch in sp.content.chars() {
            let join_prev = if let Some(prev) = span_clusters.last() {
                prev.ends_with('\u{200D}')
                    || matches!(ch, '\u{FE0F}' | '\u{FE0E}' | '\u{200D}' | '\u{20E3}')
                    || ('\u{1F3FB}'..='\u{1F3FF}').contains(&ch)
                    || (UnicodeWidthChar::width(ch) == Some(0) && !ch.is_control())
            } else {
                false
            };
            if join_prev {
                if let Some(prev) = span_clusters.last_mut() {
                    prev.push(ch);
                }
            } else {
                span_clusters.push(ch.to_string());
            }
        }
        for cluster in span_clusters {
            let cw = UnicodeWidthStr::width(cluster.as_str());
            flat.push((cluster, sp.style, cw));
        }
    }
    if flat.is_empty() {
        return vec![(Vec::new(), 0)];
    }

    let mut rows: Vec<(Vec<Span<'static>>, usize)> = Vec::new();
    let mut start = 0usize;
    while start < flat.len() {
        let mut end = start;
        let mut w = 0usize;
        while end < flat.len() {
            let cw = flat[end].2;
            if w + cw > cap && end > start {
                break;
            }
            w += cw;
            end += 1;
        }
        let (emit_end, next_start) = if end == flat.len() {
            (end, end)
        } else if let Some(ws_idx) = (start..end)
            .rev()
            .find(|&idx| flat[idx].0.chars().all(char::is_whitespace))
            .filter(|&idx| idx > start)
        {
            let mut trimmed_end = ws_idx;
            while trimmed_end > start && flat[trimmed_end - 1].0.chars().all(char::is_whitespace) {
                trimmed_end -= 1;
            }
            let mut ns = ws_idx;
            while ns < flat.len() && flat[ns].0.chars().all(char::is_whitespace) {
                ns += 1;
            }
            (trimmed_end, ns)
        } else {
            (end.max(start + 1), end.max(start + 1))
        };

        let mut row_spans: Vec<Span<'static>> = Vec::new();
        if emit_end > start {
            let mut cur_style = flat[start].1;
            let mut buf = String::new();
            for (cluster, st, _) in &flat[start..emit_end] {
                if *st != cur_style {
                    if !buf.is_empty() {
                        row_spans.push(Span::styled(std::mem::take(&mut buf), cur_style));
                    }
                    cur_style = *st;
                }
                buf.push_str(cluster);
            }
            if !buf.is_empty() {
                row_spans.push(Span::styled(buf, cur_style));
            }
        }
        let row_w: usize = row_spans.iter().map(Span::width).sum();
        rows.push((row_spans, row_w));
        start = next_start;
    }
    rows
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn enter_is_burst_paste(batch: &[Event], idx: usize) -> bool {
    if batch[idx + 1..]
        .iter()
        .any(|e| matches!(e, Event::Key(k) if k.kind != KeyEventKind::Release))
    {
        return true;
    }
    let char_count = batch
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::Key(k) if k.kind != KeyEventKind::Release && matches!(k.code, KeyCode::Char(_))
            )
        })
        .count();
    char_count >= 6
}

fn is_plain_char(ev: &Event, ch: char) -> bool {
    matches!(
        ev,
        Event::Key(k)
            if k.kind != KeyEventKind::Release
                && k.code == KeyCode::Char(ch)
                && !k.modifiers.contains(KeyModifiers::CONTROL)
                && !k.modifiers.contains(KeyModifiers::ALT)
    )
}

fn sanitize_leaked_sgr_mouse(batch: Vec<Event>) -> Vec<Event> {
    let mut keys: Vec<(usize, KeyEvent)> = Vec::new();
    for (idx, ev) in batch.iter().enumerate() {
        if let Event::Key(k) = ev
            && k.kind != KeyEventKind::Release
        {
            keys.push((idx, *k));
        }
    }
    if keys.len() < 7 {
        return batch;
    }

    let mut drop_mask = vec![false; batch.len()];
    let mut pos = 0;
    while pos < keys.len() {
        let (start_batch_idx, start_key) = keys[pos];
        let is_lt = start_key.code == KeyCode::Char('<')
            && !start_key.modifiers.contains(KeyModifiers::CONTROL)
            && !start_key.modifiers.contains(KeyModifiers::ALT);
        if !is_lt {
            pos += 1;
            continue;
        }

        let mut cur = pos + 1;
        // 1..=4 ASCII digits (button code)
        let b_start = cur;
        while cur < keys.len()
            && cur - b_start < 4
            && matches!(keys[cur].1.code, KeyCode::Char(c) if c.is_ascii_digit())
            && !keys[cur].1.modifiers.contains(KeyModifiers::CONTROL)
            && !keys[cur].1.modifiers.contains(KeyModifiers::ALT)
        {
            cur += 1;
        }
        let b_len = cur - b_start;
        if b_len == 0 || cur >= keys.len() || !is_plain_char(&batch[keys[cur].0], ';') {
            pos += 1;
            continue;
        }
        cur += 1; // ';'

        // optional '-' + 1..=5 ASCII digits (x)
        if cur < keys.len() && is_plain_char(&batch[keys[cur].0], '-') {
            cur += 1;
        }
        let x_start = cur;
        while cur < keys.len()
            && cur - x_start < 5
            && matches!(keys[cur].1.code, KeyCode::Char(c) if c.is_ascii_digit())
            && !keys[cur].1.modifiers.contains(KeyModifiers::CONTROL)
            && !keys[cur].1.modifiers.contains(KeyModifiers::ALT)
        {
            cur += 1;
        }
        let x_len = cur - x_start;
        if x_len == 0 || cur >= keys.len() || !is_plain_char(&batch[keys[cur].0], ';') {
            pos += 1;
            continue;
        }
        cur += 1; // ';'

        // optional '-' + 1..=5 ASCII digits (y)
        if cur < keys.len() && is_plain_char(&batch[keys[cur].0], '-') {
            cur += 1;
        }
        let y_start = cur;
        while cur < keys.len()
            && cur - y_start < 5
            && matches!(keys[cur].1.code, KeyCode::Char(c) if c.is_ascii_digit())
            && !keys[cur].1.modifiers.contains(KeyModifiers::CONTROL)
            && !keys[cur].1.modifiers.contains(KeyModifiers::ALT)
        {
            cur += 1;
        }
        let y_len = cur - y_start;
        if y_len == 0
            || cur >= keys.len()
            || !(is_plain_char(&batch[keys[cur].0], 'M')
                || is_plain_char(&batch[keys[cur].0], 'm'))
        {
            pos += 1;
            continue;
        }

        let end_batch_idx = keys[cur].0;
        let mut drop_end = end_batch_idx;
        if let Some(Event::Key(rk)) = batch.get(drop_end + 1)
            && rk.kind == KeyEventKind::Release
            && rk.code == keys[cur].1.code
        {
            drop_end += 1;
        }
        let mut drop_start = start_batch_idx;
        let mut back = pos;
        if back > 0
            && (is_plain_char(&batch[keys[back - 1].0], '[')
                || is_plain_char(&batch[keys[back - 1].0], '{'))
        {
            back -= 1;
            drop_start = keys[back].0;
        }
        if back > 0 && keys[back - 1].1.code == KeyCode::Esc {
            drop_start = keys[back - 1].0;
        }
        for slot in &mut drop_mask[drop_start..=drop_end] {
            *slot = true;
        }
        pos = cur + 1;
    }

    if !drop_mask.iter().any(|&d| d) {
        return batch;
    }
    batch
        .into_iter()
        .enumerate()
        .filter_map(|(i, ev)| (!drop_mask[i]).then_some(ev))
        .collect()
}

pub fn run_tui(
    home: &AriadneHome,
    cfg: &Config,
    resume_session: Option<Session>,
    confirm: bool,
) -> i32 {
    let (mut agent, info) = match build_agent(home, cfg) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ariadne: {e}");
            return 1;
        }
    };
    if let Some(ref s) = resume_session {
        agent.restore_transcript(s.messages.clone());
    }
    let ledger = if cfg.learn.enabled {
        Ledger::open_shared(home.learn()).ok()
    } else {
        None
    };

    let interrupt: Arc<AtomicBool> = agent.interrupt_handle();
    let confirm_flag = Arc::new(AtomicBool::new(confirm));
    let model = agent.model().to_owned();
    let tool_list: Vec<String> = agent
        .tools()
        .names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let tool_specs: Vec<(String, String, String, Value)> = agent
        .tools()
        .all()
        .map(|e| {
            (
                e.name.clone(),
                e.toolset.clone(),
                e.description.clone(),
                e.parameters.clone(),
            )
        })
        .collect();

    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCmd>();
    let (ev_tx, ev_rx) = mpsc::channel::<WorkerMsg>();
    let prompt_queue: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));

    {
        let q_hook = Arc::clone(&prompt_queue);
        agent.set_steer_hook(Box::new(move || {
            let mut q = q_hook.lock().unwrap_or_else(|p| p.into_inner());
            q.drain(..).collect()
        }));
    }

    if let Some(ref client) = info.maze_client {
        let mc = Arc::clone(client);
        let tx = ev_tx.clone();
        thread::spawn(move || {
            if let Some((nodes, edges)) = mc.corpus_counts() {
                let _ = tx.send(WorkerMsg::MazeCounts(nodes, edges));
            }
        });
    }

    {
        let hook_confirm = Arc::clone(&confirm_flag);
        let hook_interrupt = Arc::clone(&interrupt);
        let hook_tx = ev_tx.clone();
        agent.set_approval_hook(Arc::new(move |name, args| {
            if !hook_confirm.load(Ordering::Relaxed) || !ToolGate::is_mutating_tool(name) {
                return true;
            }
            if hook_interrupt.load(Ordering::SeqCst) {
                return false;
            }
            let (tx, rx) = mpsc::channel::<bool>();
            if hook_tx
                .send(WorkerMsg::ApprovalRequest {
                    name: name.to_owned(),
                    args: args.to_owned(),
                    reply: tx,
                })
                .is_err()
            {
                return false;
            }
            rx.recv().unwrap_or(false)
        }));
    }

    // Background live-server poller (#61): sends channel messages only, so
    // the render loop stays dirty-driven. The api_key rides inside the
    // closure and is never emitted into UI state or messages.
    let server_poll_cfg = server_status::PollerConfig {
        base_url: cfg.model.base_url.clone(),
        api_key: cfg.model.api_key.clone(),
        interval: Duration::from_secs(cfg.server_status.poll_interval_secs.max(1)),
        timeout: Duration::from_secs(cfg.server_status.request_timeout_secs.max(1)),
    };
    {
        let poll_cfg = server_poll_cfg.clone();
        let poll_tx = ev_tx.clone();
        thread::spawn(move || {
            server_status::run_poll_loop(poll_cfg, move |upd| {
                poll_tx.send(WorkerMsg::ServerStatus(upd)).is_ok()
            });
        });
    }
    let worker_server_poll = server_poll_cfg.clone();
    let worker_active_model = Arc::clone(&info.active_model);
    // #95: the deep-recall state machine and the ledger ride into the worker so the turn can
    // prefetch the NEXT question's memory at its end (upstream end-of-turn proactive leg).
    let worker_deep = info.deep.clone();
    let worker_todos = Arc::clone(&info.todos);
    let worker_retry = cfg.agent.retry.clone();
    let worker_ev_tx = ev_tx.clone();
    let history_tx = ev_tx.clone();
    let worker = thread::spawn(move || {
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                UiCmd::Send(prompt) => {
                    let outcome = agent.run(&prompt, &mut |ev| {
                        let _ = ev_tx.send(WorkerMsg::Event(ev));
                    });
                    // #95 end-of-turn prefetch: with an open ledger, ask the pod about the work in
                    // flight while nothing waits on it — the answer rides the NEXT turn's recall.
                    if let Some(deep) = &worker_deep {
                        let open: Vec<String> = worker_todos
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .iter()
                            .filter(|t| !matches!(t.status, TodoStatus::Done | TodoStatus::Dropped))
                            .map(|t| format!("{}: {}", t.id, t.content))
                            .collect();
                        if !open.is_empty() {
                            deep.lock().unwrap_or_else(|p| p.into_inner())
                                .end_turn_prefetch(&prompt, &open.join("\n"));
                        }
                    }
                    let snapshot = agent.transcript().to_vec();
                    let est = agent.est_tokens();
                    let epoch = agent.epoch();
                    let _ = ev_tx.send(WorkerMsg::Done(outcome, snapshot, est, epoch));
                }
                UiCmd::Restore(messages) => {
                    agent.restore_transcript(messages);
                }
                UiCmd::SetModel(name) => {
                    agent.set_model(name.clone());
                    if let Ok(mut am) = worker_active_model.lock() {
                        am.name = name;
                    }
                }
                UiCmd::SetProvider(mcfg) => {
                    if let Ok(client) = OpenAiClient::new(
                        &mcfg.base_url,
                        &mcfg.name,
                        &mcfg.api_key,
                        worker_retry.clone(),
                    ) {
                        let client = client.with_request_options(
                            mcfg.reasoning_effort.clone(),
                            mcfg.referer.clone(),
                            mcfg.app_title.clone(),
                            mcfg.extra.clone(),
                        );
                        agent.set_llm(Box::new(client), mcfg.vision);
                        if let Ok(mut am) = worker_active_model.lock() {
                            *am = mcfg.clone();
                        }
                        let tx = worker_ev_tx.clone();
                        let url = mcfg.base_url;
                        let key = mcfg.api_key;
                        let mdl = mcfg.name;
                        thread::spawn(move || {
                            let props = probe_server_props(&url, &key, Duration::from_secs(2));
                            let server_model = props.as_ref().and_then(|p| p.model_name.clone());
                            let n_ctx = fetch_model_context_length(
                                &url,
                                &key,
                                &mdl,
                                Duration::from_secs(2),
                            )
                            .or_else(|| props.as_ref().and_then(|p| p.n_ctx))
                            .unwrap_or(0);
                            let vision = props.and_then(|p| p.vision);
                            let models = fetch_models_list(&url, &key, Duration::from_secs(3));
                            let _ = tx.send(WorkerMsg::ProviderProbed {
                                base_url: url,
                                model: mdl,
                                server_model,
                                n_ctx,
                                vision,
                                models,
                            });
                        });
                    }
                }
                UiCmd::SetWindow(w) => {
                    agent.set_window(w);
                }
                UiCmd::ProbeModels {
                    base_url,
                    api_key,
                    model,
                } => {
                    let tx = worker_ev_tx.clone();
                    thread::spawn(move || {
                        let props =
                            probe_server_props(&base_url, &api_key, Duration::from_secs(2));
                        let server_model = props.as_ref().and_then(|p| p.model_name.clone());
                        let n_ctx = fetch_model_context_length(
                            &base_url,
                            &api_key,
                            &model,
                            Duration::from_secs(2),
                        )
                        .or_else(|| props.as_ref().and_then(|p| p.n_ctx))
                        .unwrap_or(0);
                        let vision = props.and_then(|p| p.vision);
                        let models =
                            fetch_models_list(&base_url, &api_key, Duration::from_secs(4));
                        let _ = tx.send(WorkerMsg::ProviderProbed {
                            base_url,
                            model,
                            server_model,
                            n_ctx,
                            vision,
                            models,
                        });
                    });
                }
                UiCmd::TestProvider {
                    name,
                    base_url,
                    api_key,
                } => {
                    let tx = worker_ev_tx.clone();
                    thread::spawn(move || {
                        let msg = match fetch_models_list(
                            &base_url,
                            &api_key,
                            Duration::from_secs(4),
                        ) {
                            Ok(ms) => format!("ok: {name} — {} model(s)", ms.len()),
                            Err(e) => format!("failed: {name} — {e}"),
                        };
                        let _ = tx.send(WorkerMsg::ProviderTestResult(msg));
                    });
                }
                UiCmd::SetEffort(level) => {
                    agent.set_reasoning_effort(level);
                }
                UiCmd::SetMaxTurns(n) => {
                    agent.set_max_iterations(n);
                }
                UiCmd::Compact => {
                    let (before, after, changed) = agent.compact();
                    let snap = agent.tape_snapshot();
                    let _ = ev_tx.send(WorkerMsg::Compacted { before, after, changed, snap });
                }
                UiCmd::Rebase(note) => {
                    let (before, after, epoch) = agent.rebase(note);
                    let snap = agent.tape_snapshot();
                    let _ = ev_tx.send(WorkerMsg::Rebased { before, after, epoch, snap });
                }
                UiCmd::Reset => {
                    agent.reset();
                    let _ = ev_tx.send(WorkerMsg::Event(AgentEvent::TapeUpdated(
                        agent.tape_snapshot(),
                    )));
                }
                UiCmd::RefreshServerStatus => {
                    let tx = worker_ev_tx.clone();
                    let scfg = worker_server_poll.clone();
                    thread::spawn(move || {
                        server_status::poll_round(&scfg, &mut |upd| {
                            let _ = tx.send(WorkerMsg::ServerStatus(upd));
                        });
                    });
                }
                UiCmd::Quit => break,
            }
        }
    });

    let mut term = TerminalGuard::enter();
    let server_props = ariadne_agent::probe_server_props(
        &cfg.model.base_url,
        &cfg.model.api_key,
        Duration::from_secs(2),
    );
    let mut model = model;
    if model.trim().is_empty() {
        if let Some(name) = server_props.as_ref().and_then(|p| p.model_name.clone()) {
            model = name;
        } else if let Ok(ms) = fetch_models_list(
            &cfg.model.base_url,
            &cfg.model.api_key,
            Duration::from_secs(2),
        )
            && ms.len() == 1
        {
            model = clean_model_display_name(&ms[0]);
        }
    }
    let n_ctx = fetch_model_context_length(
        &cfg.model.base_url,
        &cfg.model.api_key,
        &model,
        Duration::from_secs(2),
    )
    .or_else(|| server_props.as_ref().and_then(|p| p.n_ctx))
    .unwrap_or(0);
    let mut state = TuiState::new(
        model,
        cfg.model.base_url.clone(),
        cfg.model.api_key.clone(),
        info,
        tool_list,
        ledger,
        home.sessions(),
        home.cron(),
        home.gateway(),
        home.state().join("history.txt"),
        home.clone(),
        cfg.clone(),
        resume_session.as_ref(),
        confirm,
        n_ctx,
    );
    state.effort = cfg.model.reasoning_effort.clone();
    state.tool_specs = tool_specs;
    state.history_tx = Some(history_tx);
    state.prompt_queue = Arc::clone(&prompt_queue);
    if n_ctx > 0 {
        let _ = cmd_tx.send(UiCmd::SetWindow(n_ctx as i64));
    }
    apply_window_chrome(&state.theme);
    let mut should_quit = false;
    let mut last_key_at: Option<Instant> = None;
    let mut needs_redraw = true;
    let mut last_draw = Instant::now();

    while !should_quit {
        while let Ok(msg) = ev_rx.try_recv() {
            needs_redraw = true;
            match msg {
                WorkerMsg::Event(ev) => state.apply_agent_event(ev),
                WorkerMsg::Done(outcome, snapshot, est, epoch) => {
                    let ms = state
                        .busy_since
                        .map(|t| t.elapsed().as_millis() as u64)
                        .unwrap_or(0);
                    let reply_preview = snapshot
                        .iter()
                        .rev()
                        .find(|m| m.role == "assistant" && !m.content.is_empty())
                        .map(|m| clip_preview(&m.content, 240))
                        .unwrap_or_default();
                    let mut f = serde_json::Map::new();
                    f.insert("outcome".to_owned(), json!(format!("{outcome:?}")));
                    f.insert("ms".to_owned(), json!(ms));
                    if !reply_preview.is_empty() {
                        f.insert("reply".to_owned(), json!(reply_preview));
                    }
                    state.logbook.write_jsonl(
                        "INFO",
                        "agent",
                        "turn.end",
                        Some(&state.session_id),
                        f,
                    );
                    state.busy = false;
                    state.busy_since = None;
                    state.est_tokens = est;
                    state.epoch = epoch;
                    state.msg_count = snapshot.len();
                    if outcome == RunOutcome::MaxIterations {
                        state.status_note = "max iterations".to_owned();
                    }
                    state.persist_transcript(snapshot);
                    if outcome == RunOutcome::Interrupted {
                        let dropped = {
                            let mut q = state
                                .prompt_queue
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            let n = q.len();
                            q.clear();
                            n
                        };
                        if dropped > 0 {
                            state.entries.push(Entry::Notice(format!(
                                "cleared {dropped} queued prompt{}",
                                if dropped == 1 { "" } else { "s" }
                            )));
                        }
                    } else {
                        let (next, left) = {
                            let mut q = state
                                .prompt_queue
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            (q.pop_front(), q.len())
                        };
                        if let Some(prompt) = next {
                            start_user_turn(&mut state, prompt, &cmd_tx);
                            if left > 0 {
                                state.entries.push(Entry::Notice(format!(
                                    "still queued ({left}) — the rest follow this turn"
                                )));
                            }
                        }
                    }
                }
                WorkerMsg::Compacted { before, after, changed, snap } => {
                    state.apply_agent_event(AgentEvent::TapeUpdated(snap));
                    if changed {
                        let note = format!("compacted tape: ~{before} -> ~{after} est tokens");
                        state.entries.push(Entry::Notice(note));
                        state.status_note = format!("compacted (~{after} tok)");
                    } else {
                        state.entries.push(Entry::Notice(format!(
                            "nothing to compact (~{before} est tokens)"
                        )));
                    }
                }
                WorkerMsg::Rebased { before, after, epoch, snap } => {
                    state.apply_agent_event(AgentEvent::TapeUpdated(snap));
                    state.entries.push(Entry::Notice(format!(
                        "rebased context -> epoch {epoch} (~{before} -> ~{after} est tokens)"
                    )));
                    state.status_note = format!("rebased (epoch {epoch})");
                }
                WorkerMsg::ApprovalRequest { name, args, reply } => {
                    state.pending_approval = Some(PendingApproval { name, args, reply });
                    state.status_note = "awaiting approval [y/N]".to_owned();
                }
                WorkerMsg::MazeCounts(nodes, edges) => {
                    state.maze_counts = Some((nodes, edges));
                }
                WorkerMsg::HistoryLoaded(idx) => {
                    state.history.index = idx;
                    state.history.loaded = true;
                    state.history.loading = false;
                    state.history.clamp_selection();
                }
                WorkerMsg::ProviderProbed {
                    base_url,
                    model: probed_model,
                    server_model,
                    n_ctx,
                    vision,
                    models,
                } => {
                    if base_url == state.base_url {
                        if state.model.trim().is_empty() {
                            if let Some(sm) = server_model {
                                state.model = sm;
                            } else if let Ok(ref ms) = models
                                && ms.len() == 1
                            {
                                state.model = clean_model_display_name(&ms[0]);
                            }
                        }
                        if n_ctx > 0 && (probed_model.is_empty() || probed_model == state.model) {
                            state.n_ctx = n_ctx;
                            let (fl, hi, rb) = compute_tape_bounds(n_ctx, &state.cfg.compression);
                            state.fast_layer = fl;
                            state.high_at = hi;
                            state.rebase_at = rb;
                            let _ = cmd_tx.send(UiCmd::SetWindow(n_ctx as i64));
                        }
                        if let Some(v) = vision {
                            state.cfg.model.vision = v;
                        }
                        match models {
                            Ok(ms) => {
                                state.available_models = ms;
                                if let Some(ActiveModal::ModelPicker {
                                    loading, err, ..
                                }) = &mut state.active_modal
                                {
                                    *loading = false;
                                    err.clear();
                                }
                            }
                            Err(e) => {
                                if let Some(ActiveModal::ModelPicker {
                                    loading, err, ..
                                }) = &mut state.active_modal
                                {
                                    *loading = false;
                                    *err = e;
                                }
                            }
                        }
                    }
                }
                WorkerMsg::ProviderTestResult(msg) => {
                    state.status_note = msg.clone();
                    if let Some(ActiveModal::ProviderPicker { note, .. }) =
                        &mut state.active_modal
                    {
                        *note = msg;
                    }
                }
                WorkerMsg::ServerStatus(update) => match update {
                    server_status::ServerUpdate::Slots(res) => {
                        server_status::apply_update(
                            &mut state.slots_snapshot,
                            &mut state.slots_issue,
                            res,
                        );
                    }
                    server_status::ServerUpdate::Metrics(res) => {
                        server_status::apply_update(
                            &mut state.metrics_snapshot,
                            &mut state.metrics_issue,
                            res,
                        );
                    }
                },
            }
        }
        if state.busy && last_draw.elapsed() >= Duration::from_millis(33) {
            state.spinner_tick = state.spinner_tick.wrapping_add(1);
            needs_redraw = true;
        }
        if state
            .copy_flash
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_millis(1500))
        {
            state.copy_flash = None;
            needs_redraw = true;
        }
        if state
            .transient_note
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() >= Duration::from_millis(2500))
        {
            state.transient_note = None;
            needs_redraw = true;
        }

        if needs_redraw {
            if term.terminal.draw(|f| state.draw(f)).is_err() {
                break;
            }
            needs_redraw = false;
            last_draw = Instant::now();
        }

        if !event::poll(Duration::from_millis(33)).unwrap_or(false) {
            continue;
        }
        let term_w = term.terminal.size().map(|s| s.width).unwrap_or(120);
        let drain_start = Instant::now();
        let mut batch = Vec::new();
        let mut non_release_keys = 0usize;
        let mut broke = false;
        loop {
            let Ok(ev) = event::read() else {
                broke = true;
                break;
            };
            let coalesce_wait = match &ev {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    non_release_keys += 1;
                    let wait = if k.code == KeyCode::Enter
                        && (non_release_keys >= 2
                            || last_key_at
                                .is_some_and(|t| t.elapsed() < Duration::from_millis(60)))
                    {
                        Some(Duration::from_millis(30))
                    } else if matches!(k.code, KeyCode::Esc | KeyCode::Char('<')) {
                        Some(Duration::from_millis(5))
                    } else {
                        None
                    };
                    if matches!(k.code, KeyCode::Char(_) | KeyCode::Enter) {
                        last_key_at = Some(Instant::now());
                    }
                    wait
                }
                _ => None,
            };
            batch.push(ev);
            if batch.len() >= 16384 {
                break;
            }
            if !event::poll(Duration::ZERO).unwrap_or(false) {
                let wait = coalesce_wait.or_else(|| {
                    (non_release_keys >= 4 && drain_start.elapsed() < Duration::from_millis(120))
                        .then(|| Duration::from_millis(8))
                });
                match wait {
                    Some(w) if event::poll(w).unwrap_or(false) => continue,
                    _ => break,
                }
            }
        }
        let batch = sanitize_leaked_sgr_mouse(batch);
        for (idx, ev) in batch.iter().enumerate() {
            match ev {
                Event::Mouse(m) => {
                    if !matches!(m.kind, MouseEventKind::Moved) {
                        needs_redraw = true;
                    }
                    match m.kind {
                    MouseEventKind::ScrollUp => {
                        if state.tab == Tab::History {
                            if state.history.in_replay {
                                state.history.step_sel = state.history.step_sel.saturating_sub(1);
                            } else {
                                state.history.session_sel = state.history.session_sel.saturating_sub(1);
                            }
                        } else {
                            state.scroll_up(3);
                        }
                    }
                    MouseEventKind::ScrollDown => {
                        if state.tab == Tab::History {
                            if state.history.in_replay {
                                let n = state.history.filtered_steps().len();
                                if n > 0 {
                                    state.history.step_sel = (state.history.step_sel + 1).min(n - 1);
                                }
                            } else if !state.history.index.sessions.is_empty() {
                                state.history.session_sel = (state.history.session_sel + 1)
                                    .min(state.history.index.sessions.len() - 1);
                            }
                        } else {
                            state.scroll_down(3);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Right) => paste_from_clipboard(&mut state),
                    MouseEventKind::Down(MouseButton::Left) if m.row == 0 => {
                        if let Some((_, _, tab)) = state
                            .tab_hits
                            .iter()
                            .copied()
                            .find(|(x0, x1, _)| m.column >= *x0 && m.column < *x1)
                        {
                            switch_tab(&mut state, tab);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if state.tab == Tab::History
                            && let Some((_, idx, is_back)) = state
                                .history_hits
                                .iter()
                                .copied()
                                .find(|(ry, _, _)| m.row == *ry)
                        {
                            if is_back {
                                state.history.in_replay = false;
                            } else if !state.history.in_replay {
                                if state.history.session_sel == idx {
                                    state.history.in_replay = true;
                                    state.history.step_sel = 0;
                                    state.history.filter = HistoryFilter::All;
                                } else {
                                    state.history.session_sel = idx;
                                }
                            } else {
                                state.history.step_sel = idx;
                            }
                        } else if let Some((_, _, target)) = state
                            .copy_hits
                            .iter()
                            .find(|(hx, hy, _)| {
                                m.row == *hy
                                    && m.column >= hx.saturating_sub(1)
                                    && m.column <= hx.saturating_add(1)
                            })
                            .map(|(x, y, t)| (*x, *y, t.clone()))
                        {
                            let (key, maybe_text) = match target {
                                CopyTarget::Input => (
                                    (usize::MAX, None),
                                    (!state.input.text.is_empty())
                                        .then(|| state.input.text.clone()),
                                ),
                                CopyTarget::Entry(idx) => (
                                    (idx, None),
                                    state.entries.get(idx).and_then(entry_copy_text),
                                ),
                                CopyTarget::Code {
                                    entry_idx,
                                    block_idx,
                                    code,
                                } => ((entry_idx, Some(block_idx)), Some(code)),
                            };
                            if let Some(text) = maybe_text {
                                match copy_to_clipboard(&text) {
                                    Ok(()) => {
                                        state.copy_flash = Some((key, Instant::now()));
                                        state.set_transient_note(
                                            format!("copied {} bytes", text.len()),
                                            false,
                                        );
                                    }
                                    Err(_) => {
                                        state.set_transient_note("copy failed", true);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
                }
                Event::Resize(_, _) => {
                    needs_redraw = true;
                }
                Event::Paste(text) => {
                    needs_redraw = true;
                    state.input.insert_str(text);
                }
                Event::Key(key) => {
                    // On Windows, crossterm emits Press, Repeat, and Release; ignore Release only.
                    if key.kind == KeyEventKind::Release {
                        continue;
                    }
                    needs_redraw = true;
                    if key.code == KeyCode::Enter
                        && !key.modifiers.contains(KeyModifiers::SHIFT)
                        && !key.modifiers.contains(KeyModifiers::ALT)
                        && !key.modifiers.contains(KeyModifiers::CONTROL)
                        && enter_is_burst_paste(&batch, idx)
                    {
                        // Burst-pasted newline on Windows: insert '\n' instead of submitting partial lines.
                        state.input.insert_char('\n');
                    } else {
                        handle_key(
                            *key,
                            &mut state,
                            term_w,
                            &cmd_tx,
                            &interrupt,
                            &confirm_flag,
                            &mut should_quit,
                        );
                    }
                }
                _ => {}
            }
            if should_quit {
                break;
            }
        }
        if broke {
            break;
        }
    }

    interrupt.store(true, Ordering::SeqCst);
    if let Some(pending) = state.pending_approval.take() {
        let _ = pending.reply.send(false);
    }
    let _ = cmd_tx.send(UiCmd::Quit);
    drop(term);
    let _ = worker.join();
    0
}

fn handle_key(
    key: KeyEvent,
    state: &mut TuiState,
    term_width: u16,
    cmd_tx: &mpsc::Sender<UiCmd>,
    interrupt: &AtomicBool,
    confirm_flag: &AtomicBool,
    should_quit: &mut bool,
) {
    if let Some(pending) = state.pending_approval.take() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let _ = pending.reply.send(true);
                state.status_note = format!("approved {}", pending.name);
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Enter => {
                let _ = pending.reply.send(false);
                state.status_note = format!("denied {}", pending.name);
            }
            _ => {
                state.pending_approval = Some(pending);
            }
        }
        return;
    }

    if handle_modal_key(key, state, cmd_tx) {
        return;
    }

    if handle_history_key(key, state, cmd_tx) {
        return;
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match key.code {
        KeyCode::Char('c') if ctrl => {
            if state.busy {
                interrupt.store(true, Ordering::SeqCst);
                clear_prompt_queue(state);
                state.status_note = "interrupting...".to_owned();
            } else if !state.input.text.is_empty() {
                let text = state.input.text.clone();
                match copy_to_clipboard(&text) {
                    Ok(()) => {
                        state.copy_flash = Some(((usize::MAX, None), Instant::now()));
                        state.set_transient_note(
                            format!(
                                "copied input ({} bytes) — ctrl+c again on empty input to quit",
                                text.len()
                            ),
                            false,
                        );
                    }
                    Err(_) => {
                        state.set_transient_note("copy failed", true);
                    }
                }
            } else {
                *should_quit = true;
            }
        }
        KeyCode::Char('c') if alt => {
            if !state.input.text.is_empty() {
                let text = state.input.text.clone();
                match copy_to_clipboard(&text) {
                    Ok(()) => {
                        state.copy_flash = Some(((usize::MAX, None), Instant::now()));
                        state.set_transient_note(
                            format!("copied input ({} bytes)", text.len()),
                            false,
                        );
                    }
                    Err(_) => {
                        state.set_transient_note("copy failed", true);
                    }
                }
            }
        }
        KeyCode::Char('x') if ctrl => {
            if !state.input.text.is_empty() {
                let text = state.input.text.clone();
                match copy_to_clipboard(&text) {
                    Ok(()) => {
                        state.input.clear();
                        state.copy_flash = Some(((usize::MAX, None), Instant::now()));
                        state.set_transient_note(
                            format!("cut input ({} bytes)", text.len()),
                            false,
                        );
                    }
                    Err(_) => {
                        state.set_transient_note("copy failed", true);
                    }
                }
            }
        }
        KeyCode::Char('v') | KeyCode::Char('V') if ctrl => paste_from_clipboard(state),
        KeyCode::Insert if shift => paste_from_clipboard(state),
        KeyCode::Char('d') if ctrl => {
            if state.input.text.is_empty() && !state.busy {
                *should_quit = true;
            }
        }
        KeyCode::Char('r') if ctrl => {
            state.reason_view = state.reason_view.next();
            state.status_note = format!("reasoning: {}", state.reason_view.label());
        }
        KeyCode::Char('l') if ctrl => {
            let next = state.theme.skin.next();
            state.set_skin(next);
            state.status_note = format!("skin: {}", next.name());
        }
        KeyCode::Char('b') if ctrl => {
            let cur = state.sidebar_visible(term_width);
            state.sidebar_override = Some(!cur);
        }
        KeyCode::Char('u') if ctrl => {
            state.input.clear();
        }
        KeyCode::F(1) => switch_tab(state, Tab::Chat),
        KeyCode::F(2) => switch_tab(state, Tab::Cpp),
        KeyCode::F(3) => switch_tab(state, Tab::Agents),
        KeyCode::F(4) => switch_tab(state, Tab::History),
        KeyCode::F(5) => switch_tab(state, Tab::Options),
        KeyCode::F(12) => {
            state.show_help_modal = !state.show_help_modal;
        }
        KeyCode::Char('1') if alt => switch_tab(state, Tab::Chat),
        KeyCode::Char('2') if alt => switch_tab(state, Tab::Cpp),
        KeyCode::Char('3') if alt => switch_tab(state, Tab::Agents),
        KeyCode::Char('4') if alt => switch_tab(state, Tab::History),
        KeyCode::Char('5') if alt => switch_tab(state, Tab::Options),
        KeyCode::Right if ctrl && state.input.text.is_empty() => {
            let next = cycle_tab(state.tab, 1);
            switch_tab(state, next);
        }
        KeyCode::Left if ctrl && state.input.text.is_empty() => {
            let prev = cycle_tab(state.tab, -1);
            switch_tab(state, prev);
        }
        KeyCode::Esc => {
            if state.show_help_modal {
                state.show_help_modal = false;
            } else if state.busy {
                interrupt.store(true, Ordering::SeqCst);
                clear_prompt_queue(state);
                state.status_note = "interrupting...".to_owned();
            }
        }
        KeyCode::PageUp => state.scroll_up(10),
        KeyCode::PageDown => state.scroll_down(10),
        KeyCode::Up if shift => state.scroll_up(3),
        KeyCode::Down if shift => state.scroll_down(3),
        KeyCode::Up if state.tab == Tab::Options => {
            state.opt_sel = (state.opt_sel + 6) % 7;
        }
        KeyCode::Down if state.tab == Tab::Options => {
            state.opt_sel = (state.opt_sel + 1) % 7;
        }
        KeyCode::Left | KeyCode::Right if state.tab == Tab::Options => {
            let back = key.code == KeyCode::Left;
            match state.opt_sel {
                0 => {
                    state.verbosity = if back {
                        state.verbosity.prev()
                    } else {
                        state.verbosity.next()
                    };
                }
                1 => {
                    state.reason_view = if back {
                        state.reason_view.prev()
                    } else {
                        state.reason_view.next()
                    };
                }
                2 => {
                    let hide = state.sidebar_override != Some(false);
                    state.sidebar_override = Some(!hide);
                }
                3 => {
                    state.confirm_mode = !state.confirm_mode;
                    confirm_flag.store(state.confirm_mode, Ordering::Relaxed);
                }
                4 => {
                    let next = if back {
                        state.theme.skin.prev()
                    } else {
                        state.theme.skin.next()
                    };
                    state.set_skin(next);
                }
                5 => {
                    let total = state.provider_store.providers.len() + 1;
                    let cur = state
                        .provider_store
                        .active
                        .as_deref()
                        .and_then(|a| {
                            state
                                .provider_store
                                .providers
                                .iter()
                                .position(|p| p.name.eq_ignore_ascii_case(a))
                                .map(|i| i + 1)
                        })
                        .unwrap_or(0);
                    let next_idx = if back { (cur + total - 1) % total } else { (cur + 1) % total };
                    let target = if next_idx == 0 {
                        "default".to_owned()
                    } else {
                        state.provider_store.providers[next_idx - 1].name.clone()
                    };
                    apply_provider_switch(state, &target, cmd_tx);
                }
                6 if !state.available_models.is_empty() => {
                    let total = state.available_models.len();
                    let cur = state
                        .available_models
                        .iter()
                        .position(|m| m == &state.model)
                        .unwrap_or(0);
                    let next_idx = if back { (cur + total - 1) % total } else { (cur + 1) % total };
                    let chosen = state.available_models[next_idx].clone();
                    apply_model_switch(state, &chosen, cmd_tx);
                }
                _ => {}
            }
        }
        KeyCode::Up => state.input.history_prev(),
        KeyCode::Down => state.input.history_next(),
        KeyCode::Left => state.input.move_left(),
        KeyCode::Right => state.input.move_right(),
        KeyCode::Tab => state.input.tab_complete_slash(),
        KeyCode::Home => state.input.move_home(),
        KeyCode::End => state.input.move_end(),
        KeyCode::Backspace => state.input.backspace(),
        KeyCode::Delete => state.input.delete(),
        KeyCode::Enter if shift || alt => state.input.insert_char('\n'),
        KeyCode::Enter if state.tab == Tab::Options && state.input.text.is_empty() => {
            match state.opt_sel {
                0 => state.verbosity = state.verbosity.next(),
                1 => state.reason_view = state.reason_view.next(),
                2 => {
                    let hide = state.sidebar_override != Some(false);
                    state.sidebar_override = Some(!hide);
                }
                3 => {
                    state.confirm_mode = !state.confirm_mode;
                    confirm_flag.store(state.confirm_mode, Ordering::Relaxed);
                }
                4 => {
                    let next = state.theme.skin.next();
                    state.set_skin(next);
                }
                5 => {
                    open_provider_picker(state);
                }
                6 => {
                    open_model_picker(state, cmd_tx);
                }
                _ => {}
            }
        }
        KeyCode::Enter => {
            let text = state.input.take();
            save_history(&state.history_path, &state.input.history);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return;
            }
            if let Some(sc) = parse_slash(trimmed) {
                match sc {
                    SlashCmd::Help => state.entries.push(Entry::Notice(
                        "Commands: /help (or F12), F1–F5 / Alt+1–5 / /tab <chat|cpp|agents|history|options>, /history [session], /provider [list|add <name> <url> [model] [key|$ENV]|use <name|default>|remove <name>], /model [name], /web [port], /retry, /interrupt, /turns [n], /mcp, /<server> [tool] [--help], /desktop [status|watch|snapshot], /doctor, /status, /context, /tools [name], /effort [level], /confirm, /compact, /plan [show|clear|<text>], /rebase [note], /skills [q], /cron [list|pause|resume|remove <id>], /gateway [devices|pair <name>|revoke <id>], /sessions, /resume <id>, /learn, /pin <note>, /sidebar (Ctrl+B), /skin [neural|sable|slate|amber|mint|graphite|paper] (Ctrl+L), /maze <q>, /copy, /save <path>, /reasoning (Ctrl+R), /verbose [off|normal|on], /log [off|error|warn|info|debug|full], /clear (/new), /slots, /metrics, /quit"
                            .to_owned(),
                    )),
                    SlashCmd::History(target) => {
                        switch_tab(state, Tab::History);
                        if let Some(want) = target
                            && let Some(pos) = state
                                .history
                                .index
                                .sessions
                                .iter()
                                .position(|s| s.id == want || s.id.starts_with(&want))
                        {
                            state.history.session_sel = pos;
                            state.history.step_sel = 0;
                            state.history.in_replay = true;
                        }
                    }
                    SlashCmd::Interrupt => {
                        if state.busy {
                            interrupt.store(true, Ordering::SeqCst);
                            clear_prompt_queue(state);
                            state.status_note = "interrupting...".to_owned();
                        } else {
                            state.entries.push(Entry::Notice("nothing is running".to_owned()));
                        }
                    }
                    SlashCmd::Retry => {
                        if state.busy {
                            state.entries.push(Entry::Notice(
                                "/retry: a turn is running — /interrupt first, or wait for it".to_owned(),
                            ));
                        } else if let Some(prev) = state.last_prompt.clone() {
                            start_user_turn(state, prev, cmd_tx);
                        } else {
                            state.entries.push(Entry::Notice(
                                "/retry: nothing has been asked yet".to_owned(),
                            ));
                        }
                    }
                    SlashCmd::Turns(arg) => match arg {
                        None => state.entries.push(Entry::Notice(format!(
                            "max turns per prompt: {} (usage: /turns <1..=100000>)",
                            state.max_turns
                        ))),
                        Some(raw) => match raw.parse::<usize>() {
                            Ok(n) if (1..=100_000).contains(&n) => {
                                state.max_turns = n;
                                let _ = cmd_tx.send(UiCmd::SetMaxTurns(n));
                                state.entries.push(Entry::Notice(format!(
                                    "max turns per prompt set to {n}"
                                )));
                            }
                            _ => state.entries.push(Entry::Error(
                                "usage: /turns <1..=100000>".to_owned(),
                            )),
                        },
                    },
                    SlashCmd::Mcp => {
                        if state.cfg.mcp.servers.is_empty() {
                            state.entries.push(Entry::Notice(
                                "mcp: no external MCP servers configured in config.yaml".to_owned(),
                            ));
                        } else {
                            let mut lines = vec![format!(
                                "mcp servers ({} total live tools):",
                                state.mcp_tools
                            )];
                            for (name, sc) in &state.cfg.mcp.servers {
                                let flag = if sc.enabled { "enabled" } else { "disabled" };
                                lines.push(format!("  {name} [{flag}] {}", sc.url));
                            }
                            state.entries.push(Entry::Notice(lines.join("\n")));
                        }
                    }
                    SlashCmd::Doctor => {
                        let t0 = Instant::now();
                        let llm_line = match probe_models_endpoint(
                            &state.base_url,
                            &state.api_key,
                            Duration::from_secs(3),
                        ) {
                            Ok(code) => format!("llm: HTTP {code} ({}ms)", t0.elapsed().as_millis()),
                            Err(e) => format!("llm: ERROR ({e})"),
                        };
                        let maze_line = match &state.maze_client {
                            Some(c) => {
                                let tm = Instant::now();
                                let ok = c.probe();
                                format!(
                                    "maze: {} ({}ms)",
                                    if ok { "ok" } else { "offline" },
                                    tm.elapsed().as_millis()
                                )
                            }
                            None => "maze: off".to_owned(),
                        };
                        let desk_line = if state.desktop_ready { "desk: ready" } else { "desk: off" };
                        let learn_line = match &state.ledger {
                            Some(l) => format!("learn: {} rec", l.stats().records),
                            None => "learn: off".to_owned(),
                        };
                        state.entries.push(Entry::Notice(format!(
                            "doctor — {llm_line} | {maze_line} | {desk_line} | {learn_line} | skills={} | tools={}",
                            state.catalogue.len(),
                            state.tool_list.len()
                        )));
                    }
                    SlashCmd::Confirm => {
                        state.confirm_mode = !state.confirm_mode;
                        confirm_flag.store(state.confirm_mode, Ordering::Relaxed);
                        state.entries.push(Entry::Notice(format!(
                            "mutating tool confirmation: {}",
                            if state.confirm_mode { "on" } else { "off" }
                        )));
                    }
                    SlashCmd::Effort(arg) => match arg {
                        None => {
                            let cur = if state.effort.is_empty() {
                                "auto (unset)"
                            } else {
                                state.effort.as_str()
                            };
                            state.entries.push(Entry::Notice(format!(
                                "reasoning effort: {cur} (levels: off, low, medium, high, xhigh, max, ultra)"
                            )));
                        }
                        Some(raw) => {
                            let level = raw.trim().to_ascii_lowercase();
                            if matches!(
                                level.as_str(),
                                "off" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
                            ) {
                                state.effort = level.clone();
                                state.status_note = format!("effort: {level}");
                                state.entries.push(Entry::Notice(format!(
                                    "reasoning effort set to '{level}'"
                                )));
                                let _ = cmd_tx.send(UiCmd::SetEffort(level));
                            } else {
                                state.entries.push(Entry::Error(
                                    "unknown effort (use: off, low, medium, high, xhigh, max, ultra)"
                                        .to_owned(),
                                ));
                            }
                        }
                    },
                    SlashCmd::Model(name) => match name {
                        None => open_model_picker(state, cmd_tx),
                        Some(m) => {
                            apply_model_switch(state, &m, cmd_tx);
                            state.entries.push(Entry::Notice(format!("switched model to {m}")));
                        }
                    },
                    SlashCmd::Provider(raw) => match raw.as_deref().map(str::trim) {
                        None | Some("") => open_provider_picker(state),
                        Some("list") | Some("ls") => {
                            let mut out = vec![format!(
                                "{} default   {}  model={}  (config.yaml)",
                                if state.provider_store.active.is_none() { "*" } else { " " },
                                state.base_model_cfg.base_url,
                                state.base_model_cfg.name
                            )];
                            for p in &state.provider_store.providers {
                                let act = state
                                    .provider_store
                                    .active
                                    .as_deref()
                                    .is_some_and(|a| a.eq_ignore_ascii_case(&p.name));
                                out.push(format!(
                                    "{} {:<9} {}  model={}  key={}",
                                    if act { "*" } else { " " },
                                    p.name,
                                    p.base_url,
                                    if p.model.is_empty() { "-" } else { &p.model },
                                    p.masked_api_key()
                                ));
                            }
                            state.entries.push(Entry::Notice(out.join("\n")));
                        }
                        Some(rest) => {
                            let parts: Vec<&str> = rest.split_whitespace().collect();
                            match parts.first().copied() {
                                Some("add") if parts.len() >= 3 => {
                                    let profile = ProviderProfile {
                                        name: parts[1].to_owned(),
                                        base_url: parts[2].to_owned(),
                                        model: parts.get(3).copied().unwrap_or("").to_owned(),
                                        api_key: parts.get(4).copied().unwrap_or("").to_owned(),
                                        vision: true,
                                        reasoning_effort: String::new(),
                                        referer: String::new(),
                                        app_title: String::new(),
                                    };
                                    let norm = match state.provider_store.upsert(profile) {
                                        Ok(()) => parts[1].trim().to_ascii_lowercase(),
                                        Err(e) => {
                                            state.entries.push(Entry::Error(e));
                                            return;
                                        }
                                    };
                                    if let Err(e) = state
                                        .provider_store
                                        .save(&state.home.providers_file())
                                    {
                                        state.entries.push(Entry::Error(e));
                                        return;
                                    }
                                    let model_empty = parts
                                        .get(3)
                                        .copied()
                                        .unwrap_or("")
                                        .trim()
                                        .is_empty();
                                    apply_provider_switch(state, &norm, cmd_tx);
                                    state.entries.push(Entry::Notice(format!(
                                        "saved and switched to provider '{norm}' ({})",
                                        state.base_url
                                    )));
                                    if model_empty {
                                        open_model_picker(state, cmd_tx);
                                    }
                                }
                                Some("use") if parts.len() >= 2 => {
                                    apply_provider_switch(state, parts[1], cmd_tx);
                                }
                                Some("remove") | Some("rm") if parts.len() >= 2 => {
                                    let target = parts[1];
                                    let was_active = state
                                        .provider_store
                                        .active
                                        .as_deref()
                                        .is_some_and(|a| a.eq_ignore_ascii_case(target));
                                    if state.provider_store.remove(target) {
                                        let _ = state
                                            .provider_store
                                            .save(&state.home.providers_file());
                                        if was_active {
                                            apply_provider_switch(state, "default", cmd_tx);
                                        }
                                        state.entries.push(Entry::Notice(format!(
                                            "removed provider '{target}'"
                                        )));
                                    } else {
                                        state.entries.push(Entry::Error(format!(
                                            "unknown provider '{target}'"
                                        )));
                                    }
                                }
                                Some(target) if parts.len() == 1 => {
                                    apply_provider_switch(state, target, cmd_tx);
                                }
                                _ => state.entries.push(Entry::Error(
                                    "usage: /provider [list|add <name> <url> [model] [key|$ENV]|use <name|default>|remove <name>]"
                                        .to_owned(),
                                )),
                            }
                        }
                    },
                    SlashCmd::Cron(raw) => {
                        let store = JobStore::new(&state.cron_dir);
                        let args: Vec<&str> = raw
                            .as_deref()
                            .unwrap_or("list")
                            .split_whitespace()
                            .collect();
                        match args.first().copied().unwrap_or("list") {
                            "list" => match store.list(true) {
                                Ok(jobs) => {
                                    state.cron_jobs = jobs.len();
                                    if jobs.is_empty() {
                                        state.entries.push(Entry::Notice("no cron jobs".to_owned()));
                                    } else {
                                        let lines: Vec<String> = jobs
                                            .iter()
                                            .map(|j| {
                                                let st = if j.enabled { "enabled" } else { "paused" };
                                                format!("{} [{} {}] {}", j.id, st, j.schedule, j.name)
                                            })
                                            .collect();
                                        state.entries.push(Entry::Notice(lines.join("\n")));
                                    }
                                }
                                Err(e) => state.entries.push(Entry::Error(e.to_string())),
                            },
                            "pause" => match args.get(1) {
                                Some(id) => match store.pause(id, None) {
                                    Ok(Some(j)) => state.entries.push(Entry::Notice(format!("paused {}", j.id))),
                                    Ok(None) => state.entries.push(Entry::Error(format!("cron job '{id}' not found"))),
                                    Err(e) => state.entries.push(Entry::Error(e.to_string())),
                                },
                                None => state.entries.push(Entry::Error("usage: /cron pause <id>".to_owned())),
                            },
                            "resume" => match args.get(1) {
                                Some(id) => match store.resume(id) {
                                    Ok(Some(j)) => state.entries.push(Entry::Notice(format!("resumed {}", j.id))),
                                    Ok(None) => state.entries.push(Entry::Error(format!("cron job '{id}' not found"))),
                                    Err(e) => state.entries.push(Entry::Error(e.to_string())),
                                },
                                None => state.entries.push(Entry::Error("usage: /cron resume <id>".to_owned())),
                            },
                            "remove" => match args.get(1) {
                                Some(id) => match store.remove(id) {
                                    Ok(true) => {
                                        state.cron_jobs = store.list(true).map(|v| v.len()).unwrap_or(0);
                                        state.entries.push(Entry::Notice(format!("removed {id}")));
                                    }
                                    Ok(false) => state.entries.push(Entry::Error(format!("cron job '{id}' not found"))),
                                    Err(e) => state.entries.push(Entry::Error(e.to_string())),
                                },
                                None => state.entries.push(Entry::Error("usage: /cron remove <id>".to_owned())),
                            },
                            other => state.entries.push(Entry::Error(format!(
                                "unknown /cron subcommand '{other}' (use: list | pause <id> | resume <id> | remove <id>)"
                            ))),
                        }
                    }
                    SlashCmd::Gateway(raw) => {
                        let store = DeviceStore::new(&state.gateway_dir);
                        let trimmed = raw.as_deref().unwrap_or("devices").trim();
                        let (verb, rest) = trimmed
                            .split_once(char::is_whitespace)
                            .map_or((trimmed, ""), |(v, r)| (v, r.trim()));
                        match verb {
                            "devices" | "list" => match store.list() {
                                Ok(devs) if devs.is_empty() => {
                                    state.entries.push(Entry::Notice("no paired devices".to_owned()));
                                }
                                Ok(devs) => {
                                    let lines: Vec<String> = devs
                                        .iter()
                                        .map(|d| {
                                            let st = if d.revoked { "revoked" } else { "active" };
                                            format!("{} [{}] {}", d.id, st, d.name)
                                        })
                                        .collect();
                                    state.entries.push(Entry::Notice(lines.join("\n")));
                                }
                                Err(e) => state.entries.push(Entry::Error(e.to_string())),
                            },
                            "pair" => {
                                if rest.is_empty() {
                                    state.entries.push(Entry::Error("usage: /gateway pair <name>".to_owned()));
                                } else {
                                    match store.pair(rest) {
                                        Ok((dev, token)) => state.entries.push(Entry::Notice(format!(
                                            "paired {} ({})\ntoken (shown once): {token}",
                                            dev.id, dev.name
                                        ))),
                                        Err(e) => state.entries.push(Entry::Error(e.to_string())),
                                    }
                                }
                            }
                            "revoke" => {
                                if rest.is_empty() {
                                    state.entries.push(Entry::Error("usage: /gateway revoke <id>".to_owned()));
                                } else {
                                    match store.revoke(rest) {
                                        Ok(Some(dev)) => state.entries.push(Entry::Notice(format!(
                                            "revoked {} ({})",
                                            dev.id, dev.name
                                        ))),
                                        Ok(None) => state.entries.push(Entry::Error(format!(
                                            "device '{rest}' not found"
                                        ))),
                                        Err(e) => state.entries.push(Entry::Error(e.to_string())),
                                    }
                                }
                            }
                            other => state.entries.push(Entry::Error(format!(
                                "unknown /gateway subcommand '{other}' (use: devices | pair <name> | revoke <id>)"
                            ))),
                        }
                    }
                    SlashCmd::Compact => {
                        if state.busy {
                            state.entries.push(Entry::Notice(
                                "Wait for the current turn to finish before running /compact.".to_owned(),
                            ));
                        } else {
                            let _ = cmd_tx.send(UiCmd::Compact);
                        }
                    }
                    SlashCmd::Context => {
                        let pct = if state.n_ctx > 0 && state.est_tokens > 0 {
                            format!(
                                "{:.1}%",
                                (state.est_tokens as f64) * 100.0 / (state.n_ctx as f64)
                            )
                        } else {
                            "n/a".to_owned()
                        };
                        let ctx_str = if state.n_ctx > 0 {
                            state.n_ctx.to_string()
                        } else {
                            "unknown".to_owned()
                        };
                        let plan_str = match &state.active_plan {
                            Some((rev, text)) => format!("rev {rev} ({} chars)", text.len()),
                            None => "none".to_owned(),
                        };
                        let agents_md_str = if state.agents_md.is_empty() {
                            "none".to_owned()
                        } else {
                            state
                                .agents_md
                                .iter()
                                .map(|e| {
                                    let trunc = if e.truncated { ", truncated" } else { "" };
                                    format!("{} ({} B{trunc})", e.scope, e.bytes)
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        let rebase_str = if state.rebase_at > 0 {
                            state.rebase_at.to_string()
                        } else {
                            "n/a".to_owned()
                        };
                        let high_str = if state.high_at > 0 {
                            state.high_at.to_string()
                        } else {
                            "n/a".to_owned()
                        };
                        state.entries.push(Entry::Notice(format!(
                            "context: ~{} / {ctx_str} tokens ({pct}, {}) | rebase_at {rebase_str} (high {high_str}) | epoch {} | rebases {} | {} messages | plan: {plan_str} | agents.md: {agents_md_str}",
                            state.est_tokens, state.tape_level, state.epoch, state.rebases, state.msg_count
                        )));
                    }
                    SlashCmd::Tab(arg) => match arg.as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
                        Some("chat") | Some("ariadne") | Some("1") => switch_tab(state, Tab::Chat),
                        Some("cpp") | Some("c++") | Some("2") => switch_tab(state, Tab::Cpp),
                        Some("agents") | Some("3") => switch_tab(state, Tab::Agents),
                        Some("history") | Some("sessions") | Some("4") => {
                            switch_tab(state, Tab::History);
                        }
                        Some("options") | Some("opts") | Some("5") => switch_tab(state, Tab::Options),
                        _ => state.entries.push(Entry::Error(
                            "usage: /tab <chat|cpp|agents|history|options>".to_owned(),
                        )),
                    },
                    SlashCmd::Plan(arg) => match arg.as_deref().map(str::trim) {
                        None | Some("show") => {
                            if let Some((rev, ref text)) = state.active_plan {
                                state.entries.push(Entry::Notice(format!(
                                    "plan rev {rev} (session {}):\n{text}",
                                    state.session_id
                                )));
                            } else if let Some(ref client) = state.maze_client {
                                match client.call_tool(
                                    "mazemaker_browse",
                                    json!({ "label_prefix": "ariadne:plan:", "limit": 5 }),
                                ) {
                                    Ok(out) => {
                                        let shown = format_maze_memories(&out).unwrap_or(out);
                                        state.entries.push(Entry::Notice(format!(
                                            "no active plan in this session. Recent MazeMaker plans:\n{shown}"
                                        )));
                                    }
                                    Err(e) => state.entries.push(Entry::Notice(format!(
                                        "no active plan (MazeMaker browse failed: {e})"
                                    ))),
                                }
                            } else {
                                state.entries.push(Entry::Notice(
                                    "no active plan (use /plan <text> to set one)".to_owned(),
                                ));
                            }
                        }
                        Some("clear") => {
                            state.active_plan = None;
                            state.todos.lock().unwrap_or_else(|p| p.into_inner()).clear();
                            state.entries.push(Entry::Notice("cleared active plan".to_owned()));
                        }
                        Some(raw) => {
                            let body = raw
                                .strip_prefix("set ")
                                .map(str::trim)
                                .unwrap_or(raw)
                                .to_owned();
                            if body.is_empty() {
                                state.entries.push(Entry::Error("usage: /plan <text>".to_owned()));
                            } else {
                                let rev = state.active_plan.as_ref().map_or(1, |(r, _)| r + 1);
                                let label = format!("ariadne:plan:{}:{rev}", state.session_id);
                                state.active_plan = Some((rev, body.clone()));
                                if !state.read_only
                                    && let Some(ref client) = state.maze_client
                                {
                                    let mc = Arc::clone(client);
                                    let lbl = label.clone();
                                    let content = body.clone();
                                    let _ = thread::Builder::new().spawn(move || {
                                        let _ = mc.call_tool(
                                            "mazemaker_remember",
                                            json!({ "label": lbl, "content": content }),
                                        );
                                    });
                                    state.entries.push(Entry::Notice(format!(
                                        "saved plan rev {rev} ({label})"
                                    )));
                                } else {
                                    state.entries.push(Entry::Notice(format!(
                                        "set local plan rev {rev} (not persisted to MazeMaker)"
                                    )));
                                }
                            }
                        }
                    },
                    SlashCmd::Rebase(note) => {
                        if state.busy {
                            state.entries.push(Entry::Notice(
                                "Wait for the current turn to finish before running /rebase.".to_owned(),
                            ));
                        } else {
                            let mut parts = Vec::new();
                            if let Some((rev, ref plan)) = state.active_plan {
                                parts.push(format!("Active plan (rev {rev}):\n{plan}"));
                            }
                            if let Some(n) = note
                                && !n.trim().is_empty()
                            {
                                parts.push(n);
                            }
                            let combined = if parts.is_empty() {
                                None
                            } else {
                                Some(parts.join("\n\n"))
                            };
                            let _ = cmd_tx.send(UiCmd::Rebase(combined));
                        }
                    }
                    SlashCmd::Sessions => {
                        let list = list_sessions(&state.sessions_dir);
                        if list.is_empty() {
                            state.entries.push(Entry::Notice("no saved sessions yet".to_owned()));
                        } else {
                            let lines: Vec<String> = list
                                .iter()
                                .take(10)
                                .map(|s| format!("{} ({} msgs) — {}", s.id, s.message_count, s.title))
                                .collect();
                            state.entries.push(Entry::Notice(lines.join("\n")));
                        }
                    }
                    SlashCmd::Resume(id) => {
                        if state.busy {
                            interrupt.store(true, Ordering::SeqCst);
                        }
                        // #63: keyed/local files first, harness.jsonl transcript as the
                        // offline fallback — sessions killed before any snapshot still resume.
                        match ariadne_core::resume_session(
                            &state.sessions_dir,
                            &state.home.logs().join("harness.jsonl"),
                            &id,
                        ) {
                            Ok(ariadne_core::ResumeOutcome::Saved { session: s, .. })
                            | Ok(ariadne_core::ResumeOutcome::HistorySummary { session: s }) => {
                                state.session_id = s.id.clone();
                                state.session_created = s.created_unix;
                                state.entries.clear();
                                state.entries.push(Entry::Welcome);
                                state.entries.push(Entry::Notice(format!(
                                    "resumed session {} ({} messages)",
                                    s.id,
                                    s.messages.len()
                                )));
                                for m in &s.messages {
                                    match m.role.as_str() {
                                        "user" => {
                                            let body = if let Some(after) = m.content.find("</memory-context>") {
                                                m.content[after + "</memory-context>".len()..].trim()
                                            } else {
                                                m.content.as_str()
                                            };
                                            state.entries.push(Entry::User {
                                                text: body.to_owned(),
                                                clock: String::new(),
                                            });
                                        }
                                        "assistant" if !m.content.is_empty() => {
                                            state.entries.push(Entry::Assistant {
                                                text: m.content.clone(),
                                                ms: 0,
                                            });
                                        }
                                        _ => {}
                                    }
                                }
                                state.auto_scroll = true;
                                state.status_note = "resumed".to_owned();
                                let _ = cmd_tx.send(UiCmd::Restore(s.messages));
                            }
                            Err(e) => state.entries.push(Entry::Error(e)),
                        }
                    }
                    SlashCmd::Skills(query) => {
                        match query.as_deref() {
                            None => {
                                if state.catalogue.is_empty() {
                                    state.entries.push(Entry::Notice("no local skills found (add SKILL.md under <home>/skills/)".to_owned()));
                                } else {
                                    let names: Vec<&str> = state.catalogue.cards().iter().map(|c| c.name.as_str()).collect();
                                    state.entries.push(Entry::Notice(format!(
                                        "skills ({}): {}",
                                        names.len(),
                                        names.join(", ")
                                    )));
                                }
                            }
                            Some(q) => {
                                let hits = state.catalogue.search(q, 5);
                                if hits.is_empty() {
                                    state.entries.push(Entry::Notice(format!("no skills matched '{q}'")));
                                } else {
                                    let lines: Vec<String> = hits
                                        .iter()
                                        .map(|h| format!("{} ({:.2}) — {}", h.name, h.score, h.description))
                                        .collect();
                                    state.entries.push(Entry::Notice(lines.join("\n")));
                                }
                            }
                        }
                    }
                    SlashCmd::Learn(arg) => {
                        let paths = ariadne_learn::inspect::InspectPaths {
                            learn_dir: state.home.learn(),
                            skills_root: state.home.skills(),
                        };
                        let raw = arg.as_deref().unwrap_or("status").trim();
                        let mut parts = raw.splitn(2, char::is_whitespace);
                        let sub = parts.next().unwrap_or("status");
                        let rest = parts.next().map(str::trim).unwrap_or("");
                        match sub {
                            "status" | "" => {
                                let res = ariadne_learn::inspect::status(&paths);
                                if res.ok {
                                    state.entries.push(Entry::Notice(res.text.trim_end().to_owned()));
                                } else {
                                    state.entries.push(Entry::Error(res.text));
                                }
                            }
                            "why" => {
                                if rest.is_empty() {
                                    state.entries.push(Entry::Notice("usage: /learn why <skill>".to_owned()));
                                } else {
                                    let res = ariadne_learn::inspect::why(&paths, rest);
                                    if res.ok {
                                        state.entries.push(Entry::Notice(res.text.trim_end().to_owned()));
                                    } else {
                                        state.entries.push(Entry::Error(res.text));
                                    }
                                }
                            }
                            "report" => {
                                let res = ariadne_learn::inspect::report(&paths);
                                if res.ok {
                                    state.entries.push(Entry::Notice(res.text.trim_end().to_owned()));
                                } else {
                                    state.entries.push(Entry::Error(res.text));
                                }
                            }
                            "forget" => {
                                if state.read_only {
                                    state.entries.push(Entry::Error("read-only mode is enabled".to_owned()));
                                } else if rest.is_empty() {
                                    state.entries.push(Entry::Notice("usage: /learn forget <skill>".to_owned()));
                                } else {
                                    let res = ariadne_learn::inspect::forget(&paths, rest, ariadne_core::now_unix());
                                    if res.ok {
                                        state.entries.push(Entry::Notice(res.text));
                                    } else {
                                        state.entries.push(Entry::Error(res.text));
                                    }
                                }
                            }
                            "export" => {
                                let res = ariadne_learn::inspect::export_jsonl(&paths);
                                if res.ok {
                                    let count = res.text.lines().filter(|l| !l.trim().is_empty()).count();
                                    let preview: String = res.text.chars().take(1200).collect();
                                    let msg = if preview.len() < res.text.len() {
                                        format!("learn export ({count} lines, truncated):\n{preview}…")
                                    } else {
                                        format!("learn export ({count} lines):\n{}", res.text.trim_end())
                                    };
                                    state.entries.push(Entry::Notice(msg));
                                } else {
                                    state.entries.push(Entry::Error(res.text));
                                }
                            }
                            "compact" => {
                                if state.read_only {
                                    state.entries.push(Entry::Error("read-only mode is enabled".to_owned()));
                                } else {
                                    match &state.ledger {
                                        Some(l) => match l.compact_snapshot() {
                                            Ok(seq) => state.entries.push(Entry::Notice(format!(
                                                "learn snapshot compacted at seq={seq}"
                                            ))),
                                            Err(e) => state.entries.push(Entry::Error(e.to_string())),
                                        },
                                        None => state.entries.push(Entry::Notice("learn ledger is disabled".to_owned())),
                                    }
                                }
                            }
                            _ => {
                                state.entries.push(Entry::Notice(
                                    "usage: /learn [status | why <skill> | report | forget <skill> | export | compact]".to_owned(),
                                ));
                            }
                        }
                    }
                    SlashCmd::Pin(note) => match &state.ledger {
                        Some(l) => match l.record(RecordKind::Pin { note: note.clone() }) {
                            Ok(seq) => state.entries.push(Entry::Notice(format!(
                                "pinned (#{seq}): {note}"
                            ))),
                            Err(e) => state.entries.push(Entry::Error(e.to_string())),
                        },
                        None => state.entries.push(Entry::Error("learn ledger is disabled".to_owned())),
                    },
                    SlashCmd::Status => state.entries.push(Entry::Notice(format!(
                        "model={} @ {} | tools={} | skin={} | maze={} | desktop={}",
                        state.model,
                        state.base_url,
                        state.tool_list.len(),
                        state.theme.skin.name(),
                        if state.maze_ready { "ok" } else { "off" },
                        if state.desktop_ready { "ready" } else { "off" },
                    ))),
                    SlashCmd::Slots => {
                        state.active_modal = Some(ActiveModal::Slots);
                        let _ = cmd_tx.send(UiCmd::RefreshServerStatus);
                    }
                    SlashCmd::Metrics => {
                        state.active_modal = Some(ActiveModal::Metrics);
                        let _ = cmd_tx.send(UiCmd::RefreshServerStatus);
                    }
                    SlashCmd::Sidebar => {
                        let cur = state.sidebar_visible(term_width);
                        state.sidebar_override = Some(!cur);
                    }
                    SlashCmd::Copy => match state.last_assistant_text().map(str::to_owned) {
                        Some(text) => match copy_to_clipboard(&text) {
                            Ok(()) => {
                                state.set_transient_note(
                                    format!("copied {} bytes", text.len()),
                                    false,
                                );
                                state.entries.push(Entry::Notice(format!(
                                    "copied last reply ({} bytes) to clipboard",
                                    text.len()
                                )));
                            }
                            Err(e) => {
                                state.set_transient_note("copy failed", true);
                                state.entries.push(Entry::Error(e));
                            }
                        },
                        None => state.entries.push(Entry::Notice("nothing to copy yet".to_owned())),
                    },
                    SlashCmd::Save(path) => {
                        let md = state.export_markdown();
                        match write_file_atomic(Path::new(&path), &md) {
                            Ok(()) => state.entries.push(Entry::Notice(format!(
                                "saved transcript to {path} ({} bytes)",
                                md.len()
                            ))),
                            Err(e) => state.entries.push(Entry::Error(e)),
                        }
                    }
                    SlashCmd::Clear => {
                        if state.busy {
                            interrupt.store(true, Ordering::SeqCst);
                        }
                        state.entries.clear();
                        state.entries.push(Entry::Welcome);
                        state.session_id = new_session_id();
                        state.session_created = now_unix();
                        state.auto_scroll = true;
                        state.scroll = 0;
                        state.turns_completed = 0;
                        state.tool_ok = 0;
                        state.tool_err = 0;
                        state.chars_streamed = 0;
                        state.recent_tools.clear();
                        state.status_note = "cleared".to_owned();
                        let _ = cmd_tx.send(UiCmd::Reset);
                    }
                    SlashCmd::Tools(None) => state.entries.push(Entry::Notice(format!(
                        "Active tools ({}): {}\n(use /tools <name> for schema details)",
                        state.tool_list.len(),
                        state.tool_list.join(", ")
                    ))),
                    SlashCmd::Tools(Some(want)) => {
                        let found = state
                            .tool_specs
                            .iter()
                            .find(|(n, _, _, _)| n == &want)
                            .or_else(|| {
                                state
                                    .tool_specs
                                    .iter()
                                    .find(|(n, _, _, _)| n.eq_ignore_ascii_case(&want))
                            });
                        match found {
                            // #112: the details ride in a dedicated modal, not a transcript notice —
                            // the conversation is not mutated and no tool is executed.
                            Some((n, ts, desc, params)) => state.active_modal = Some(ActiveModal::ToolDetails {
                                name: n.clone(),
                                toolset: ts.clone(),
                                description: desc.clone(),
                                params: params.clone(),
                                scroll: 0,
                            }),
                            None => state.entries.push(Entry::Error(format!(
                                "unknown tool '{want}' (use /tools to list active tools)"
                            ))),
                        }
                    }
                    SlashCmd::Log(None) => state.entries.push(Entry::Notice(format!(
                        "logbook: level={} path={} written={}",
                        state.logbook.level().as_str(),
                        state.logbook.path().display(),
                        state.logbook.entries_written()
                    ))),
                    SlashCmd::Log(Some(raw)) => match LogLevel::parse(&raw) {
                        Some(lvl) => {
                            state.logbook.set_level(lvl);
                            state
                                .entries
                                .push(Entry::Notice(format!("log level: {}", lvl.as_str())));
                        }
                        None => state.entries.push(Entry::Error(
                            "unknown log level (use: off, error, warn, info, debug, full)"
                                .to_owned(),
                        )),
                    },
                    SlashCmd::Desktop(arg) => match arg.as_deref() {
                        None | Some("status") => {
                            let d = &state.cfg.desktop;
                            let transport = if !d.tcp_addr.is_empty() {
                                format!("tcp={}", d.tcp_addr)
                            } else {
                                format!("sock={}", d.effective_socket_path())
                            };
                            let val_line = match d.validate() {
                                Ok(()) => "ok".to_owned(),
                                Err(e) => format!("INVALID ({e})"),
                            };
                            let budget_line = match &state.desktop_budget {
                                Some(b) => format!("{}/{}", b.used(), b.limit()),
                                None => format!("0/{}", d.limits.max_actions_per_task),
                            };
                            let health = if !d.enabled {
                                "disabled".to_owned()
                            } else if let Some(client) = crate::app::make_desktop_client(&state.cfg)
                            {
                                match client.call("health", serde_json::json!({})) {
                                    Ok((resp, _)) if resp.ok => resp
                                        .data
                                        .get("health")
                                        .and_then(Value::as_str)
                                        .unwrap_or("ok")
                                        .to_owned(),
                                    Ok((resp, _)) => format!("error {:?}", resp.error),
                                    Err(e) => format!("error {:?}: {}", e.code, e.message),
                                }
                            } else {
                                "no transport configured".to_owned()
                            };
                            state.entries.push(Entry::Notice(format!(
                                "desktop: enabled={} ready={} health={health}\n  {transport} timeout={}ms capture_cap={} B\n  config={val_line} actions={budget_line}\n  viewer={} {}:{} readonly={}",
                                d.enabled,
                                state.desktop_ready,
                                d.effective_timeout_ms(),
                                d.capture.max_bytes,
                                d.viewer.cmd,
                                d.viewer.host,
                                d.viewer.port,
                                d.viewer.readonly
                            )));
                        }
                        Some("watch") => {
                            let v = &state.cfg.desktop.viewer;
                            match ariadne_desktop::launch_readonly_viewer(
                                &v.cmd,
                                &v.host,
                                v.port,
                                v.readonly,
                            ) {
                                Ok(pid) => state.entries.push(Entry::Notice(format!(
                                    "desktop viewer launched (pid={pid}): {} {}:{} readonly={}",
                                    v.cmd, v.host, v.port, v.readonly
                                ))),
                                Err(e) => state.entries.push(Entry::Error(e)),
                            }
                        }
                        Some("snapshot") => {
                            if !state.cfg.desktop.enabled {
                                state.entries.push(Entry::Error(
                                    "desktop is disabled (set desktop.enabled: true or pass --desktop)"
                                        .to_owned(),
                                ));
                            } else if let Some(client) = crate::app::make_desktop_client(&state.cfg)
                            {
                                match client.call("desktop_snapshot", serde_json::json!({})) {
                                    Ok((resp, bin)) if resp.ok => {
                                        let cap_id = resp
                                            .data
                                            .get("capture_id")
                                            .and_then(Value::as_u64)
                                            .unwrap_or(0);
                                        let win_n = resp
                                            .data
                                            .get("windows")
                                            .and_then(Value::as_array)
                                            .map_or(0, Vec::len);
                                        state.entries.push(Entry::Notice(format!(
                                            "desktop snapshot: rev={} capture_id={cap_id} windows={win_n} png={} B",
                                            resp.revision,
                                            bin.len()
                                        )));
                                    }
                                    Ok((resp, _)) => state.entries.push(Entry::Error(format!(
                                        "desktop snapshot error: {:?}",
                                        resp.error
                                    ))),
                                    Err(e) => state.entries.push(Entry::Error(format!(
                                        "desktop snapshot {:?}: {}",
                                        e.code, e.message
                                    ))),
                                }
                            } else {
                                state.entries.push(Entry::Error(
                                    "no desktop transport configured for this OS".to_owned(),
                                ));
                            }
                        }
                        Some(other) => state.entries.push(Entry::Error(format!(
                            "unknown /desktop action '{other}' (use: status, watch, snapshot)"
                        ))),
                    },
                    SlashCmd::Reasoning(arg) => {
                        let next = match arg.as_deref() {
                            None => Some(state.reason_view.next()),
                            Some(w) => ReasonView::parse(w),
                        };
                        match next {
                            Some(v) => {
                                state.reason_view = v;
                                state.entries.push(Entry::Notice(format!(
                                    "reasoning view: {}",
                                    v.label()
                                )));
                            }
                            None => state.entries.push(Entry::Error(
                                "unknown reasoning view (use: hide, tail, full)".to_owned(),
                            )),
                        }
                    }
                    SlashCmd::Verbose(arg) => {
                        let next = match arg.as_deref() {
                            None => Some(state.verbosity.next()),
                            Some(w) => Verbosity::parse(w),
                        };
                        match next {
                            Some(v) => {
                                state.verbosity = v;
                                state.entries.push(Entry::Notice(format!(
                                    "verbosity: {}",
                                    v.label()
                                )));
                            }
                            None => state.entries.push(Entry::Error(
                                "unknown verbosity (use: off, normal, on)".to_owned(),
                            )),
                        }
                    }
                    SlashCmd::Skin(name) => {
                        let next = match name.as_deref() {
                            None => Some(state.theme.skin.next()),
                            Some(n) => Skin::parse(n),
                        };
                        match next {
                            Some(skin) => {
                                state.set_skin(skin);
                                state.entries.push(Entry::Notice(format!("skin: {}", skin.name())));
                            }
                            None => state.entries.push(Entry::Error(
                                "unknown skin (use: neural, sable, slate, amber, mint, graphite, paper)".to_owned(),
                            )),
                        }
                    }
                    SlashCmd::Maze(query) => {
                        if let Some(ref client) = state.maze_client {
                            let args_summary = format!("\"{}\"", clip_chars(&query, 100));
                            let started = Instant::now();
                            match client.call_tool("mazemaker_recall", json!({ "query": query, "limit": 5 })) {
                                Ok(out) => {
                                    let ms = started.elapsed().as_millis() as u64;
                                    let formatted = format_maze_memories(&out).unwrap_or(out);
                                    state.entries.push(Entry::Tool {
                                        name: "mazemaker_recall".to_owned(),
                                        args: args_summary,
                                        result: Some((true, format!("{} chars", formatted.len()), ms)),
                                    });
                                    state.entries.push(Entry::Assistant { text: formatted, ms });
                                }
                                Err(e) => {
                                    let ms = started.elapsed().as_millis() as u64;
                                    state.entries.push(Entry::Tool {
                                        name: "mazemaker_recall".to_owned(),
                                        args: args_summary,
                                        result: Some((false, e.clone(), ms)),
                                    });
                                    state.entries.push(Entry::Error(e));
                                }
                            }
                            state.auto_scroll = true;
                        } else {
                            state.entries.push(Entry::Error(
                                "MazeMaker is not connected (check memory.mazemaker_url)".to_owned(),
                            ));
                        }
                    }
                    SlashCmd::Web(arg) => {
                        if arg.is_none()
                            && let Some(ref url) = state.web_url
                        {
                            match crate::serve::open_browser(url) {
                                Ok(()) => state.entries.push(Entry::Notice(format!(
                                    "opened Mission Control in browser: {url}"
                                ))),
                                Err(e) => state.entries.push(Entry::Error(format!(
                                    "server running at {url}, but {e}"
                                ))),
                            }
                        } else {
                            let bind = crate::serve::resolve_web_bind(arg.as_deref());
                            match crate::serve::spawn_serve_background(
                                state.home.clone(),
                                state.cfg.clone(),
                                &bind,
                                String::new(),
                            ) {
                                Ok(url) => {
                                    state.web_url = Some(url.clone());
                                    state.status_note = format!("web: {url}");
                                    match crate::serve::open_browser(&url) {
                                        Ok(()) => state.entries.push(Entry::Notice(format!(
                                            "Mission Control running at {url} (opened in browser)"
                                        ))),
                                        Err(e) => state.entries.push(Entry::Notice(format!(
                                            "Mission Control running at {url} ({e})"
                                        ))),
                                    }
                                }
                                Err(e) => state.entries.push(Entry::Error(e)),
                            }
                        }
                    }
                    SlashCmd::Quit => *should_quit = true,
                }
                return;
            }
            if let Some((server, arg)) = parse_mcp_slash(trimmed, &state.cfg) {
                let ts_prefixed = format!("mcp:{server}");
                let server_tools: Vec<&(String, String, String, Value)> = state
                    .tool_specs
                    .iter()
                    .filter(|(_, ts, _, _)| ts == &ts_prefixed || ts == &server)
                    .collect();
                let want_tool = arg.as_deref().and_then(|a| {
                    let toks: Vec<&str> = a.split_whitespace().collect();
                    match toks.as_slice() {
                        [] | ["--help"] | ["-h"] | ["help"] => None,
                        ["help", t] | [t, "--help"] | [t, "-h"] | [t] => Some(*t),
                        [t, ..] => Some(*t),
                    }
                });
                if let Some(t) = want_tool {
                    let suffix = format!("{server}_{t}");
                    let found = server_tools
                        .iter()
                        .find(|(n, _, _, _)| n == t || n == &suffix)
                        .or_else(|| {
                            server_tools.iter().find(|(n, _, _, _)| {
                                n.eq_ignore_ascii_case(t) || n.ends_with(&format!("_{t}"))
                            })
                        });
                    match found {
                        Some((n, ts, desc, params)) => state
                            .entries
                            .push(Entry::Notice(format_tool_detail(n, ts, desc, params))),
                        None => state.entries.push(Entry::Error(format!(
                            "mcp/{server}: unknown tool '{t}' ({} active)",
                            server_tools.len()
                        ))),
                    }
                } else {
                    let sc = &state.cfg.mcp.servers[&server];
                    let mut lines = vec![format!(
                        "mcp/{server} [{}] {} ({} tools)",
                        if sc.enabled { "enabled" } else { "disabled" },
                        sc.url,
                        server_tools.len()
                    )];
                    for (n, _, desc, _) in server_tools {
                        lines.push(format!("  {n} — {}", clip_chars(desc, 90)));
                    }
                    state.entries.push(Entry::Notice(lines.join("\n")));
                }
                return;
            }
            if state.busy {
                let n = {
                    let mut q = state
                        .prompt_queue
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    q.push_back(trimmed.to_owned());
                    q.len()
                };
                state.status_note = format!("queued ({n})");
                state.entries.push(Entry::Notice(format!(
                    "queued ({n}) — enters this turn at its next round boundary, or runs next"
                )));
                state.auto_scroll = true;
                return;
            }
            start_user_turn(state, trimmed.to_owned(), cmd_tx);
        }
        KeyCode::Char(c) if !ctrl => {
            state.input.insert_char(c);
        }
        _ => {}
    }
}

fn clear_prompt_queue(state: &TuiState) -> usize {
    let mut q = state
        .prompt_queue
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let n = q.len();
    q.clear();
    n
}

fn open_provider_picker(state: &mut TuiState) {
    let selected = state
        .provider_store
        .active
        .as_deref()
        .and_then(|a| {
            state
                .provider_store
                .providers
                .iter()
                .position(|p| p.name.eq_ignore_ascii_case(a))
                .map(|i| i + 1)
        })
        .unwrap_or(0);
    state.active_modal = Some(ActiveModal::ProviderPicker {
        selected,
        note: String::new(),
    });
}

fn open_model_picker(state: &mut TuiState, cmd_tx: &mpsc::Sender<UiCmd>) {
    let selected = state
        .available_models
        .iter()
        .position(|m| m == &state.model)
        .unwrap_or(0);
    state.active_modal = Some(ActiveModal::ModelPicker {
        filter: String::new(),
        selected,
        loading: true,
        err: String::new(),
    });
    let _ = cmd_tx.send(UiCmd::ProbeModels {
        base_url: state.base_url.clone(),
        api_key: state.api_key.clone(),
        model: state.model.clone(),
    });
}

fn apply_model_switch(state: &mut TuiState, model: &str, cmd_tx: &mpsc::Sender<UiCmd>) {
    let m = model.trim().to_owned();
    if m.is_empty() {
        return;
    }
    state.model = m.clone();
    state.cfg.model.name = m.clone();
    if let Ok(mut am) = state.active_model.lock() {
        am.name = m.clone();
    }
    if state.provider_store.set_active_model(&m) {
        let _ = state.provider_store.save(&state.home.providers_file());
    }
    state.status_note = format!("model: {m}");
    let _ = cmd_tx.send(UiCmd::SetModel(m.clone()));
    let _ = cmd_tx.send(UiCmd::ProbeModels {
        base_url: state.base_url.clone(),
        api_key: state.api_key.clone(),
        model: m,
    });
}

fn apply_provider_switch(state: &mut TuiState, name: &str, cmd_tx: &mpsc::Sender<UiCmd>) {
    if let Err(e) = state.provider_store.set_active(Some(name)) {
        state.entries.push(Entry::Error(e));
        return;
    }
    let _ = state.provider_store.save(&state.home.providers_file());

    let mut next_cfg = state.base_model_cfg.clone();
    let label = if let Some(p) = state.provider_store.active_profile() {
        p.apply_to_model_config(&mut next_cfg);
        p.name.clone()
    } else {
        "default".to_owned()
    };
    state.base_url = next_cfg.base_url.clone();
    state.api_key = next_cfg.api_key.clone();
    state.model = next_cfg.name.clone();
    state.cfg.model = next_cfg.clone();
    state.available_models.clear();
    if let Ok(mut am) = state.active_model.lock() {
        *am = next_cfg.clone();
    }
    state.status_note = if state.model.is_empty() {
        format!("provider: {label}")
    } else {
        format!("provider: {label} ({})", clean_model_display_name(&state.model))
    };
    let _ = cmd_tx.send(UiCmd::SetProvider(next_cfg));
}

fn handle_modal_key(
    key: KeyEvent,
    state: &mut TuiState,
    cmd_tx: &mpsc::Sender<UiCmd>,
) -> bool {
    let Some(mut modal) = state.active_modal.take() else {
        return false;
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match &mut modal {
        ActiveModal::Slots | ActiveModal::Metrics => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            _ => state.active_modal = Some(modal),
        },
        // #112: the schema modal scrolls; Esc/q closes. Nothing here can execute a tool.
        ActiveModal::ToolDetails { scroll, .. } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Up | KeyCode::Char('k') => {
                *scroll = scroll.saturating_sub(1);
                state.active_modal = Some(modal);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *scroll = scroll.saturating_add(1);
                state.active_modal = Some(modal);
            }
            KeyCode::PageUp => {
                *scroll = scroll.saturating_sub(10);
                state.active_modal = Some(modal);
            }
            KeyCode::PageDown => {
                *scroll = scroll.saturating_add(10);
                state.active_modal = Some(modal);
            }
            KeyCode::Home => {
                *scroll = 0;
                state.active_modal = Some(modal);
            }
            _ => state.active_modal = Some(modal),
        },
        ActiveModal::ProviderPicker { selected, note } => {
            let total = state.provider_store.providers.len() + 1;
            match key.code {
                KeyCode::Esc => return true,
                KeyCode::Up => {
                    *selected = (*selected + total - 1) % total;
                    state.active_modal = Some(modal);
                }
                KeyCode::Down => {
                    *selected = (*selected + 1) % total;
                    state.active_modal = Some(modal);
                }
                KeyCode::Enter => {
                    let target = if *selected == 0 {
                        "default".to_owned()
                    } else {
                        state.provider_store.providers[*selected - 1].name.clone()
                    };
                    apply_provider_switch(state, &target, cmd_tx);
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    state.active_modal = Some(ActiveModal::ProviderAdd {
                        fields: [String::new(), String::new(), String::new(), String::new()],
                        focus: 0,
                        preset_idx: 0,
                        err: String::new(),
                    });
                }
                KeyCode::Char('p') | KeyCode::Char('P') => {
                    let presets = builtin_provider_presets();
                    let p = &presets[0];
                    state.active_modal = Some(ActiveModal::ProviderAdd {
                        fields: [p.name.clone(), p.base_url.clone(), p.api_key.clone(), p.model.clone()],
                        focus: 2,
                        preset_idx: 1,
                        err: String::new(),
                    });
                }
                KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Delete => {
                    if *selected == 0 {
                        *note = "cannot delete default (config.yaml)".to_owned();
                        state.active_modal = Some(modal);
                    } else {
                        let name = state.provider_store.providers[*selected - 1].name.clone();
                        let was_active = state
                            .provider_store
                            .active
                            .as_deref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(&name));
                        state.provider_store.remove(&name);
                        let _ = state.provider_store.save(&state.home.providers_file());
                        if was_active {
                            apply_provider_switch(state, "default", cmd_tx);
                        }
                        let new_total = state.provider_store.providers.len() + 1;
                        *selected = (*selected).min(new_total - 1);
                        *note = format!("removed '{name}'");
                        state.active_modal = Some(modal);
                    }
                }
                KeyCode::Char('t') | KeyCode::Char('T') => {
                    let (name, url, key) = if *selected == 0 {
                        (
                            "default".to_owned(),
                            state.base_model_cfg.base_url.clone(),
                            state.base_model_cfg.api_key.clone(),
                        )
                    } else {
                        let p = &state.provider_store.providers[*selected - 1];
                        (p.name.clone(), p.base_url.clone(), p.resolve_api_key())
                    };
                    *note = format!("testing {name}…");
                    let _ = cmd_tx.send(UiCmd::TestProvider {
                        name,
                        base_url: url,
                        api_key: key,
                    });
                    state.active_modal = Some(modal);
                }
                _ => state.active_modal = Some(modal),
            }
        }
        ActiveModal::ProviderAdd {
            fields,
            focus,
            preset_idx,
            err,
        } => {
            let try_save =
                |state: &mut TuiState, fields: &[String; 4]| -> Result<(String, bool), String> {
                    let name = ProviderStore::validate_name(&fields[0])?;
                    let model_empty = fields[3].trim().is_empty();
                    let profile = ProviderProfile {
                        name: name.clone(),
                        base_url: fields[1].clone(),
                        api_key: fields[2].clone(),
                        model: fields[3].clone(),
                        vision: true,
                        reasoning_effort: String::new(),
                        referer: if fields[1].contains("openrouter.ai") {
                            "https://github.com/ITERFORM/Ariadne".to_owned()
                        } else {
                            String::new()
                        },
                        app_title: if fields[1].contains("openrouter.ai") {
                            "Ariadne".to_owned()
                        } else {
                            String::new()
                        },
                    };
                    state.provider_store.upsert(profile)?;
                    state.provider_store.save(&state.home.providers_file())?;
                    Ok((name, model_empty))
                };
            match key.code {
                KeyCode::Esc => open_provider_picker(state),
                KeyCode::Tab | KeyCode::Down => {
                    *focus = (*focus + 1) % 4;
                    state.active_modal = Some(modal);
                }
                KeyCode::BackTab | KeyCode::Up => {
                    *focus = (*focus + 3) % 4;
                    state.active_modal = Some(modal);
                }
                KeyCode::F(2) => {
                    let presets = builtin_provider_presets();
                    let p = &presets[*preset_idx % presets.len()];
                    *fields = [p.name.clone(), p.base_url.clone(), p.api_key.clone(), p.model.clone()];
                    *preset_idx = (*preset_idx + 1) % presets.len();
                    err.clear();
                    state.active_modal = Some(modal);
                }
                KeyCode::Char('s') | KeyCode::Char('S') if ctrl => match try_save(state, fields) {
                    Ok((name, model_empty)) => {
                        apply_provider_switch(state, &name, cmd_tx);
                        state.entries.push(Entry::Notice(format!(
                            "saved and switched to provider '{name}'"
                        )));
                        if model_empty {
                            open_model_picker(state, cmd_tx);
                        }
                    }
                    Err(e) => {
                        *err = e;
                        state.active_modal = Some(modal);
                    }
                },
                KeyCode::Enter => {
                    if *focus < 3 {
                        *focus += 1;
                        state.active_modal = Some(modal);
                    } else {
                        match try_save(state, fields) {
                            Ok((name, model_empty)) => {
                                apply_provider_switch(state, &name, cmd_tx);
                                state.entries.push(Entry::Notice(format!(
                                    "saved and switched to provider '{name}'"
                                )));
                                if model_empty {
                                    open_model_picker(state, cmd_tx);
                                }
                            }
                            Err(e) => {
                                *err = e;
                                state.active_modal = Some(modal);
                            }
                        }
                    }
                }
                KeyCode::Char('v') | KeyCode::Char('V') if ctrl => {
                    if let Ok(clip) = read_from_clipboard() {
                        let cleaned = clip.replace(['\r', '\n'], "");
                        fields[*focus].push_str(&cleaned);
                    }
                    state.active_modal = Some(modal);
                }
                KeyCode::Backspace => {
                    fields[*focus].pop();
                    state.active_modal = Some(modal);
                }
                KeyCode::Char(c) if !ctrl && !(shift && c == '\t') => {
                    fields[*focus].push(c);
                    err.clear();
                    state.active_modal = Some(modal);
                }
                _ => state.active_modal = Some(modal),
            }
        }
        ActiveModal::ModelPicker {
            filter,
            selected,
            loading,
            err,
        } => {
            let filtered = state.filtered_models(filter);
            match key.code {
                KeyCode::Esc => return true,
                KeyCode::Up if !filtered.is_empty() => {
                    let n = filtered.len();
                    *selected = (*selected + n - 1) % n;
                    state.active_modal = Some(modal);
                }
                KeyCode::Down if !filtered.is_empty() => {
                    let n = filtered.len();
                    *selected = (*selected + 1) % n;
                    state.active_modal = Some(modal);
                }
                KeyCode::Char('r') | KeyCode::Char('R') if ctrl => {
                    *loading = true;
                    err.clear();
                    let _ = cmd_tx.send(UiCmd::ProbeModels {
                        base_url: state.base_url.clone(),
                        api_key: state.api_key.clone(),
                        model: state.model.clone(),
                    });
                    state.active_modal = Some(modal);
                }
                KeyCode::Backspace => {
                    filter.pop();
                    *selected = 0;
                    state.active_modal = Some(modal);
                }
                KeyCode::Enter => {
                    let choice = filtered
                        .get(*selected)
                        .cloned()
                        .or_else(|| {
                            let t = filter.trim();
                            (!t.is_empty()).then(|| t.to_owned())
                        });
                    if let Some(m) = choice {
                        apply_model_switch(state, &m, cmd_tx);
                        state.entries.push(Entry::Notice(format!("switched model to {m}")));
                    }
                }
                KeyCode::Char(c) if !ctrl => {
                    filter.push(c);
                    *selected = 0;
                    state.active_modal = Some(modal);
                }
                _ => state.active_modal = Some(modal),
            }
        }
    }
    true
}

fn clip_preview(s: &str, max_chars: usize) -> String {
    let squashed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (i, ch) in squashed.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn pad_clip_col(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if width == 0 {
        return String::new();
    }
    let max_text = width.saturating_sub(1);
    let mut out = String::new();
    let mut cur_w = 0usize;
    let chars: Vec<char> = s.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cur_w + cw > max_text {
            break;
        }
        if i + 1 < chars.len() && cur_w + cw == max_text && UnicodeWidthChar::width(chars[i + 1]).unwrap_or(0) > 0 {
            out.push('…');
            cur_w += 1;
            break;
        }
        out.push(ch);
        cur_w += cw;
    }
    while cur_w < width {
        out.push(' ');
        cur_w += 1;
    }
    out
}

fn cycle_tab(cur: Tab, delta: isize) -> Tab {
    const ORDER: [Tab; 5] = [Tab::Chat, Tab::Cpp, Tab::Agents, Tab::History, Tab::Options];
    let idx = ORDER.iter().position(|&t| t == cur).unwrap_or(0) as isize;
    let next = (idx + delta).rem_euclid(ORDER.len() as isize) as usize;
    ORDER[next]
}

fn switch_tab(state: &mut TuiState, tab: Tab) {
    state.tab = tab;
    if tab == Tab::History && !state.history.loading {
        trigger_history_reload(state);
    }
}

fn trigger_history_reload(state: &mut TuiState) {
    let path = state.logbook.jsonl_path();
    let sessions_dir = state.sessions_dir.clone();
    if let Some(tx) = state.history_tx.clone() {
        state.history.loading = true;
        thread::spawn(move || {
            let idx = load_session_history_with_sessions(
                &path,
                &sessions_dir,
                &HistoryLoadOptions::default(),
            );
            let _ = tx.send(WorkerMsg::HistoryLoaded(idx));
        });
    } else {
        state.history.index = load_session_history_with_sessions(
            &path,
            &sessions_dir,
            &HistoryLoadOptions::default(),
        );
        state.history.loaded = true;
        state.history.loading = false;
        state.history.clamp_selection();
    }
}

fn handle_history_key(key: KeyEvent, state: &mut TuiState, cmd_tx: &mpsc::Sender<UiCmd>) -> bool {
    if state.tab != Tab::History
        || !state.input.text.is_empty()
        || state.show_help_modal
        || matches!(key.code, KeyCode::F(_))
        || key.modifiers.contains(KeyModifiers::CONTROL)
        || key.modifiers.contains(KeyModifiers::ALT)
    {
        return false;
    }
    if !state.history.in_replay {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                state.history.session_sel = state.history.session_sel.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !state.history.index.sessions.is_empty() {
                    state.history.session_sel = (state.history.session_sel + 1)
                        .min(state.history.index.sessions.len() - 1);
                }
                true
            }
            KeyCode::Enter | KeyCode::Right => {
                if state.history.selected_session().is_some() {
                    state.history.in_replay = true;
                    state.history.step_sel = 0;
                    state.history.filter = HistoryFilter::All;
                }
                true
            }
            KeyCode::Char('r') => {
                if let Some(sid) = state.history.selected_session().map(|s| s.id.clone()) {
                    match load_session(&state.sessions_dir, &sid) {
                        Ok(sess) => {
                            state.session_id = sess.id.clone();
                            state.session_created = sess.created_unix;
                            state.msg_count = sess.messages.len();
                            state.tab = Tab::Chat;
                            state.entries.push(Entry::Notice(format!(
                                "resumed session {} ({} messages)",
                                sess.id,
                                sess.messages.len()
                            )));
                            let _ = cmd_tx.send(UiCmd::Restore(sess.messages));
                        }
                        Err(_) => {
                            state.status_note = format!("session '{sid}' not found in state/sessions");
                        }
                    }
                }
                true
            }
            KeyCode::Char('R') => {
                trigger_history_reload(state);
                true
            }
            _ => false,
        }
    } else {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => {
                state.history.in_replay = false;
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                state.history.step_sel = state.history.step_sel.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let n = state.history.filtered_steps().len();
                if n > 0 {
                    state.history.step_sel = (state.history.step_sel + 1).min(n - 1);
                }
                true
            }
            KeyCode::Char('[') | KeyCode::Left => {
                state.history.jump_turn(false);
                true
            }
            KeyCode::Char(']') | KeyCode::Right => {
                state.history.jump_turn(true);
                true
            }
            KeyCode::Char('f') => {
                state.history.filter = state.history.filter.next();
                state.history.step_sel = 0;
                true
            }
            KeyCode::Char('J') | KeyCode::Char('d') | KeyCode::Enter | KeyCode::Tab => {
                state.history.raw_json = !state.history.raw_json;
                true
            }
            KeyCode::Char('c') => {
                let filtered = state.history.filtered_steps();
                if let Some(sess) = state.history.selected_session()
                    && let Some(&si) = filtered.get(state.history.step_sel)
                {
                    let raw = sess.steps[si].raw_json.clone();
                    match copy_to_clipboard(&raw) {
                        Ok(()) => state.set_transient_note(
                            format!("copied step JSON ({} B)", raw.len()),
                            false,
                        ),
                        Err(_) => state.set_transient_note("copy failed", true),
                    }
                }
                true
            }
            KeyCode::Char('r') => {
                if let Some(sid) = state.history.selected_session().map(|s| s.id.clone()) {
                    match load_session(&state.sessions_dir, &sid) {
                        Ok(sess) => {
                            state.session_id = sess.id.clone();
                            state.session_created = sess.created_unix;
                            state.msg_count = sess.messages.len();
                            state.tab = Tab::Chat;
                            state.entries.push(Entry::Notice(format!(
                                "resumed session {} ({} messages)",
                                sess.id,
                                sess.messages.len()
                            )));
                            let _ = cmd_tx.send(UiCmd::Restore(sess.messages));
                        }
                        Err(_) => {
                            state.status_note = format!("session '{sid}' not found in state/sessions");
                        }
                    }
                }
                true
            }
            KeyCode::Char('R') => {
                trigger_history_reload(state);
                true
            }
            _ => false,
        }
    }
}

fn start_user_turn(state: &mut TuiState, prompt: String, cmd_tx: &mpsc::Sender<UiCmd>) {
    state.last_prompt = Some(prompt.clone());
    let mut f = serde_json::Map::new();
    f.insert("model".to_owned(), json!(state.model));
    f.insert("prompt".to_owned(), json!(clip_preview(&prompt, 240)));
    state.logbook.write_jsonl(
        "INFO",
        "agent",
        "turn.start",
        Some(&state.session_id),
        f,
    );
    state.entries.push(Entry::User {
        text: prompt.clone(),
        clock: clock_hhmmss(),
    });
    state.auto_scroll = true;
    state.busy = true;
    state.busy_since = Some(Instant::now());
    state.turn_chars = 0;
    state.current_iter = 0;
    state.turn_tool_calls = 0;
    state.status_note = "sending...".to_owned();
    let _ = cmd_tx.send(UiCmd::Send(prompt));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{new_subagent_store, new_todo_store};

    #[test]
    fn input_handles_multibyte_utf8_cursor_edits() {
        let mut input = InputState::default();
        for c in "aé中b".chars() {
            input.insert_char(c);
        }
        assert_eq!(input.text, "aé中b");
        assert_eq!(input.display_cursor_col(), 5);

        input.move_left();
        input.backspace();
        assert_eq!(input.text, "aéb");

        input.move_home();
        input.delete();
        assert_eq!(input.text, "éb");

        input.move_end();
        input.insert_char('!');
        assert_eq!(input.take(), "éb!");
        assert!(input.text.is_empty());
        assert_eq!(input.cursor, 0);
    }

    #[test]
    fn input_history_cycles_and_restores_draft() {
        let mut input = InputState::default();
        for c in "first".chars() {
            input.insert_char(c);
        }
        assert_eq!(input.take(), "first");
        for c in "second".chars() {
            input.insert_char(c);
        }
        assert_eq!(input.take(), "second");
        for c in "wip".chars() {
            input.insert_char(c);
        }
        input.history_prev();
        assert_eq!(input.text, "second");
        input.history_prev();
        assert_eq!(input.text, "first");
        input.history_next();
        assert_eq!(input.text, "second");
        input.history_next();
        assert_eq!(input.text, "wip");
    }

    #[test]
    fn parses_known_slash_commands() {
        assert_eq!(parse_slash("/help"), Some(SlashCmd::Help));
        assert_eq!(parse_slash("/slots"), Some(SlashCmd::Slots));
        assert_eq!(parse_slash("/metrics"), Some(SlashCmd::Metrics));
        assert_eq!(parse_slash("/status"), Some(SlashCmd::Status));
        assert_eq!(parse_slash("/sidebar"), Some(SlashCmd::Sidebar));
        assert_eq!(parse_slash("/learn"), Some(SlashCmd::Learn(None)));
        assert_eq!(parse_slash("/learn why foo"), Some(SlashCmd::Learn(Some("why foo".to_owned()))));
        assert_eq!(parse_slash("/learn report"), Some(SlashCmd::Learn(Some("report".to_owned()))));
        assert_eq!(parse_slash("/learn forget foo"), Some(SlashCmd::Learn(Some("forget foo".to_owned()))));
        assert_eq!(parse_slash("/learn export"), Some(SlashCmd::Learn(Some("export".to_owned()))));
        assert_eq!(parse_slash("/pin ship it"), Some(SlashCmd::Pin("ship it".to_owned())));
        assert_eq!(parse_slash("/pin"), None);
        assert_eq!(parse_slash("/skills"), Some(SlashCmd::Skills(None)));
        assert_eq!(parse_slash("/skills rust"), Some(SlashCmd::Skills(Some("rust".to_owned()))));
        assert_eq!(parse_slash("/sessions"), Some(SlashCmd::Sessions));
        assert_eq!(parse_slash("/resume s-1"), Some(SlashCmd::Resume("s-1".to_owned())));
        assert_eq!(parse_slash("/resume"), None);
        assert_eq!(parse_slash("/copy"), Some(SlashCmd::Copy));
        assert_eq!(parse_slash("/save out.md"), Some(SlashCmd::Save("out.md".to_owned())));
        assert_eq!(parse_slash("/save"), None);
        assert_eq!(parse_slash("/cron"), Some(SlashCmd::Cron(None)));
        assert_eq!(parse_slash("/cron list"), Some(SlashCmd::Cron(Some("list".to_owned()))));
        assert_eq!(parse_slash("/doctor"), Some(SlashCmd::Doctor));
        assert_eq!(parse_slash("/gateway"), Some(SlashCmd::Gateway(None)));
        assert_eq!(parse_slash("/gateway pair laptop"), Some(SlashCmd::Gateway(Some("pair laptop".to_owned()))));
        assert_eq!(parse_slash("/model"), Some(SlashCmd::Model(None)));
        assert_eq!(parse_slash("/model qwen4"), Some(SlashCmd::Model(Some("qwen4".to_owned()))));
        assert_eq!(parse_slash("/effort"), Some(SlashCmd::Effort(None)));
        assert_eq!(parse_slash("/effort xhigh"), Some(SlashCmd::Effort(Some("xhigh".to_owned()))));
        assert_eq!(parse_slash("/clear"), Some(SlashCmd::Clear));
        assert_eq!(parse_slash("/compact"), Some(SlashCmd::Compact));
        assert_eq!(parse_slash("/confirm"), Some(SlashCmd::Confirm));
        assert_eq!(parse_slash("/new"), Some(SlashCmd::Clear));
        assert_eq!(parse_slash("/tools"), Some(SlashCmd::Tools(None)));
        assert_eq!(
            parse_slash("/tools read_file"),
            Some(SlashCmd::Tools(Some("read_file".to_owned())))
        );
        assert_eq!(parse_slash("/log"), Some(SlashCmd::Log(None)));
        assert_eq!(
            parse_slash("/log debug"),
            Some(SlashCmd::Log(Some("debug".to_owned())))
        );
        assert_eq!(parse_slash("/desktop"), Some(SlashCmd::Desktop(None)));
        assert_eq!(
            parse_slash("/desktop watch"),
            Some(SlashCmd::Desktop(Some("watch".to_owned())))
        );
        assert_eq!(
            parse_slash("/desktop snapshot"),
            Some(SlashCmd::Desktop(Some("snapshot".to_owned())))
        );
        assert_eq!(parse_slash("/reasoning"), Some(SlashCmd::Reasoning(None)));
        assert_eq!(parse_slash("/reasoning full"), Some(SlashCmd::Reasoning(Some("full".to_owned()))));
        assert_eq!(parse_slash("/verbose on"), Some(SlashCmd::Verbose(Some("on".to_owned()))));
        assert_eq!(parse_slash("/skin"), Some(SlashCmd::Skin(None)));
        assert_eq!(parse_slash("/skin matrix"), Some(SlashCmd::Skin(Some("matrix".to_owned()))));
        assert_eq!(parse_slash("/maze ports"), Some(SlashCmd::Maze("ports".to_owned())));
        assert_eq!(parse_slash("/maze"), None);
        assert_eq!(parse_slash("/quit"), Some(SlashCmd::Quit));
        assert_eq!(parse_slash("/exit"), Some(SlashCmd::Quit));
        assert_eq!(parse_slash("/unknown"), None);
        assert_eq!(parse_slash("hello"), None);
    }

    #[test]
    fn tab_completes_slash_commands_and_history_persists() {
        let mut input = InputState::default();
        for c in "/re".chars() {
            input.insert_char(c);
        }
        input.tab_complete_slash();
        assert_eq!(input.text, "/reasoning");

        input.clear();
        for c in "/se".chars() {
            input.insert_char(c);
        }
        input.tab_complete_slash();
        assert_eq!(input.text, "/sessions");

        let hist_file = std::env::temp_dir().join(format!("ariadne-hist-test-{}.txt", std::process::id()));
        save_history(&hist_file, &["one".to_owned(), "two".to_owned()]);
        assert_eq!(load_history(&hist_file), vec!["one", "two"]);
        let _ = std::fs::remove_file(&hist_file);
    }

    #[test]
    fn export_markdown_includes_user_and_assistant() {
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: true,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-unit-sessions"),
            std::env::temp_dir().join("ariadne-tui-unit-cron"),
            std::env::temp_dir().join("ariadne-tui-unit-gateway"),
            std::env::temp_dir().join("ariadne-tui-unit-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-unit-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        st.entries.push(Entry::User {
            text: "hi".to_owned(),
            clock: "02:33:50".to_owned(),
        });
        st.entries.push(Entry::Reasoning {
            text: "thinking through the greeting".to_owned(),
            ms: 482,
            resolved: true,
        });
        st.entries.push(Entry::Tool {
            name: "run_terminal".to_owned(),
            args: "echo hi".to_owned(),
            result: Some((true, "exit 0".to_owned(), 120)),
        });
        st.entries.push(Entry::Memory {
            chars: 120,
            text: "recalled fact: ports 8080/8765/9443".to_owned(),
            rows: Vec::new(),
            ms: 0,
        });
        st.entries.push(Entry::Assistant {
            text: "hello!\n\n```rust\nfn main() {}\n```".to_owned(),
            ms: 2300,
        });
        st.entries.push(Entry::Error("boom".to_owned()));
        st.entries.push(Entry::User {
            text: "follow up".to_owned(),
            clock: "02:34:10".to_owned(),
        });
        let md = st.export_markdown();
        assert!(md.contains("## User\n\nhi"));
        assert!(md.contains("## Ariadne\n\nhello!"));
        assert_eq!(
            st.last_assistant_text(),
            Some("hello!\n\n```rust\nfn main() {}\n```")
        );

        assert_eq!(st.reason_view, ReasonView::Tail);
        for w in [40usize, 80, 110] {
            let (lines, hits) = st.build_lines(w);
            assert_eq!(hits.len(), 8, "expected 7 entry + 1 code-block copy hits");
            assert!(hits.iter().any(|(_, _, t)| matches!(t, CopyTarget::Code { code, .. } if code == "fn main() {}")));
            let divider = lines.iter().find(|l| {
                let s: String = l.spans.iter().map(|sp| sp.content.as_ref()).collect();
                s.contains("turn 2")
            });
            assert!(divider.is_some(), "missing turn 2 divider at box_w={w}");
            assert_eq!(divider.unwrap().width(), w, "divider width mismatch at box_w={w}");
            let card: Vec<&Line<'static>> = lines
                .iter()
                .filter(|l| {
                    let s: String = l.spans.iter().map(|sp| sp.content.as_ref()).collect();
                    s.starts_with('╭')
                        || s.starts_with('┌')
                        || s.starts_with('│')
                        || s.starts_with('┆')
                        || s.starts_with('╰')
                        || s.starts_with('└')
                })
                .collect();
            assert!(card.len() >= 18);
            for line in card {
                assert_eq!(line.width(), w, "width mismatch at box_w={w}");
            }
        }
    }

    #[test]
    fn tab_bar_switches_via_f_keys_and_options_toggles() {
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-tab-sessions"),
            std::env::temp_dir().join("ariadne-tui-tab-cron"),
            std::env::temp_dir().join("ariadne-tui-tab-gateway"),
            std::env::temp_dir().join("ariadne-tui-tab-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-tab-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        let (tx, _rx) = mpsc::channel();
        let interrupt = AtomicBool::new(false);
        let confirm = AtomicBool::new(false);
        let mut quit = false;

        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        handle_key(press(KeyCode::F(2)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.tab, Tab::Cpp);
        handle_key(press(KeyCode::F(3)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.tab, Tab::Agents);
        handle_key(press(KeyCode::F(4)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.tab, Tab::History);
        handle_key(press(KeyCode::F(5)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.tab, Tab::Options);
        assert_eq!(st.verbosity, Verbosity::Normal);
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.verbosity, Verbosity::Verbose);
        handle_key(press(KeyCode::Down), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.reason_view, ReasonView::Tail);
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.reason_view, ReasonView::Full);
        handle_key(press(KeyCode::F(1)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.tab, Tab::Chat);
    }

    #[test]
    fn multiline_cursor_line_col_and_history_flattening() {
        let mut input = InputState::default();
        for c in "hi\na中\nz".chars() {
            input.insert_char(c);
        }
        assert_eq!(input.line_count(), 3);
        assert_eq!(input.cursor_line_col(), (2, 1));
        input.move_left(); // before 'z'
        assert_eq!(input.cursor_line_col(), (2, 0));
        input.move_left(); // end of "a中"
        assert_eq!(input.cursor_line_col(), (1, 3));
        input.move_left(); // before '中'
        assert_eq!(input.cursor_line_col(), (1, 1));

        let hist_file =
            std::env::temp_dir().join(format!("ariadne-hist-ml-{}.txt", std::process::id()));
        save_history(&hist_file, &["line1\nline2".to_owned()]);
        assert_eq!(load_history(&hist_file), vec!["line1 line2"]);
        let _ = std::fs::remove_file(&hist_file);
    }

    #[test]
    fn encodes_utf16_nul_without_bom_for_windows_clipboard() {
        for sample in ["pwsh", "✅ → — ⚠️"] {
            let units = encode_utf16_nul(sample);
            assert_ne!(units.first().copied(), Some(0xFEFF));
            assert_eq!(units.last().copied(), Some(0));
            let decoded = String::from_utf16(&units[..units.len() - 1]).unwrap();
            assert_eq!(decoded, sample);
        }
    }

    #[test]
    fn decodes_utf16_nul_and_strips_bom_for_windows_paste() {
        let mut normal = encode_utf16_nul(r"E:\Blood-Coding");
        normal.extend_from_slice(&[b'X' as u16, b'Y' as u16]); // trailing garbage after NUL
        assert_eq!(decode_utf16_nul(&normal), r"E:\Blood-Coding");

        let mut with_bom = vec![0xFEFF];
        with_bom.extend(encode_utf16_nul(r"E:\Blood-Coding"));
        assert_eq!(decode_utf16_nul(&with_bom), r"E:\Blood-Coding");
    }

    #[test]
    fn bracketed_paste_normalizes_crlf_and_cr() {
        let mut input = InputState::default();
        input.insert_str("a\r\nb\rc");
        assert_eq!(input.text, "a\nb\nc");
        assert_eq!(input.line_count(), 3);
    }

    #[test]
    fn parses_plan_rebase_context_and_tab_slash_commands() {
        assert_eq!(parse_slash("/context"), Some(SlashCmd::Context));
        assert_eq!(parse_slash("/plan"), Some(SlashCmd::Plan(None)));
        assert_eq!(
            parse_slash("/plan ship v1.2.0"),
            Some(SlashCmd::Plan(Some("ship v1.2.0".to_owned())))
        );
        assert_eq!(parse_slash("/rebase"), Some(SlashCmd::Rebase(None)));
        assert_eq!(
            parse_slash("/rebase keep focus"),
            Some(SlashCmd::Rebase(Some("keep focus".to_owned())))
        );
        assert_eq!(
            parse_slash("/tab options"),
            Some(SlashCmd::Tab(Some("options".to_owned())))
        );
        assert_eq!(parse_slash("/web"), Some(SlashCmd::Web(None)));
        assert_eq!(
            parse_slash("/web 8095"),
            Some(SlashCmd::Web(Some("8095".to_owned())))
        );
        assert_eq!(parse_slash("/retry"), Some(SlashCmd::Retry));
        assert_eq!(parse_slash("/interrupt"), Some(SlashCmd::Interrupt));
        assert_eq!(
            parse_slash("/turns 32"),
            Some(SlashCmd::Turns(Some("32".to_owned())))
        );
        assert_eq!(parse_slash("/mcp"), Some(SlashCmd::Mcp));
    }

    #[test]
    fn prompt_entered_while_busy_queues_and_esc_clears() {
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-q-sessions"),
            std::env::temp_dir().join("ariadne-tui-q-cron"),
            std::env::temp_dir().join("ariadne-tui-q-gateway"),
            std::env::temp_dir().join("ariadne-tui-q-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-q-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        let (tx, _rx) = mpsc::channel();
        let interrupt = AtomicBool::new(false);
        let confirm = AtomicBool::new(false);
        let mut quit = false;

        st.busy = true;
        st.input.insert_str("follow up question");
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            120,
            &tx,
            &interrupt,
            &confirm,
            &mut quit,
        );
        assert_eq!(
            st.prompt_queue.lock().unwrap().front().map(String::as_str),
            Some("follow up question")
        );
        assert!(st.status_note.contains("queued (1)"));

        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut st,
            120,
            &tx,
            &interrupt,
            &confirm,
            &mut quit,
        );
        assert!(interrupt.load(Ordering::SeqCst));
        assert!(st.prompt_queue.lock().unwrap().is_empty());
    }

    #[test]
    fn formats_mazemaker_recall_json_cleanly() {
        let raw = r#"[{"id": 69802, "label": "auto:reasoning:dd-6b300ebd-1be7:6b306b04", "content": "session:dd-6b300ebd-1be7 @ 2026-12-27T02:33:56Z\n\n=== REASONING ===\nThe recalled memory corroborates what I already reported.", "similarity": 0.6591}, {"id": 69801, "label": "auto:turn:dd-6b300ebd-1be7:6b306b02", "content": "session:dd-6b300ebd-1be7 @ 2026-12-27T02:33:55Z\n\n=== USER ===\nhello\n\n=== ASSISTANT ===\nNothing changes from that recall.", "similarity": 0.61}, {"id": 71403, "label": "auto:turn:1798361752", "content": "=== USER ===\nrecall memories\n\n=== ASSISTANT ===\nHere is the recall output.", "similarity": 0.58}, {"id": 69900, "label": "status:nodedeck-banner-ci-green-6d87c01", "content": "NodeDeck banner fix shipped CI-green.", "similarity": 0.55}, {"_hint": "Snippets shown."}]"#;

        let formatted = format_maze_memories(raw).expect("should format maze array");
        assert!(formatted.contains("#69802 thought 12-27 02:33  The recalled memory corroborates what I already reported."));
        assert!(formatted.contains("#69801 turn 12-27 02:33  “hello” → Nothing changes from that recall."));
        assert!(formatted.contains("#71403 auto:turn:1798361752  “recall memories” → Here is the recall output."));
        assert!(formatted.contains("#69900 status:nodedeck-banner-ci-green-6d87c01  NodeDeck banner fix shipped CI-green."));
        assert!(!formatted.contains("_hint"));
        assert!(!formatted.contains("\"similarity\""));
        assert!(!formatted.contains("(sim "));
        assert!(!formatted.contains("=== USER ==="));
        assert!(!formatted.contains("=== REASONING ==="));

        let summary = summarize_tool_result("mazemaker_recall", true, raw);
        assert!(summary.starts_with("4 memories: #69802 "));
        assert!(summary.contains("#69801 "));

        let wrapped = format!(r#"{{"memories": {raw}}}"#);
        assert!(format_maze_memories(&wrapped).is_some());
    }

    #[test]
    fn memory_recalled_event_formats_large_json_for_display_and_copy() {
        let padding = "x".repeat(2500);
        let raw = format!(
            r#"[{{"id": 71243, "label": "auto:turn:1798359133", "content": "details: {padding}", "similarity": 0.71}}, {{"_hint": "Snippets shown."}}]"#
        );
        assert!(raw.len() > 2500);

        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: true,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-mem-sessions"),
            std::env::temp_dir().join("ariadne-tui-mem-cron"),
            std::env::temp_dir().join("ariadne-tui-mem-gateway"),
            std::env::temp_dir().join("ariadne-tui-mem-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-mem-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        st.apply_agent_event(AgentEvent::MemoryRecalled {
            chars: raw.len(),
            summary: raw,
        });
        let copied = entry_copy_text(st.entries.last().unwrap()).expect("copy text");
        assert!(copied.starts_with("#71243 auto:turn:1798359133  details: "));
        assert!(!copied.contains("_hint"));
        assert!(!copied.contains("\"similarity\""));
    }

    #[test]
    fn long_multiline_paste_with_urls_submits_on_enter() {
        let sample = "2. Unleashed Firmware\r\nWeb UI: SSH access is active on the Master AP by default. To ensure an admin account can log in via SSH, go to Admin & Services > System > Roles (or Administrators) and verify the user role has Allow Unleashed Administration permissions.\r\nCLI: Once connected via SSH to the Master AP, enter enable to access privileged commands, and use ap-mode to enter individual AP CLI commands. [[1](https://interworks.com/blog/2022/02/24/upgrading-ruckus-unleashed-ap-with-ssh/), [2](https://www.youtube.com/watch?v=1TKHs9dYTc8&t=526), [3](https://nguvu.org/wi-fi/ruckus-unleashed-setup/)]";

        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-paste-sessions"),
            std::env::temp_dir().join("ariadne-tui-paste-cron"),
            std::env::temp_dir().join("ariadne-tui-paste-gateway"),
            std::env::temp_dir().join("ariadne-tui-paste-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-paste-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        let (tx, rx) = mpsc::channel();
        let interrupt = AtomicBool::new(false);
        let confirm = AtomicBool::new(false);
        let mut quit = false;

        st.input.insert_str(sample);
        assert_eq!(st.input.line_count(), 3);
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            120,
            &tx,
            &interrupt,
            &confirm,
            &mut quit,
        );
        assert!(st.busy);
        assert!(st.input.text.is_empty());
        assert!(matches!(rx.try_recv(), Ok(UiCmd::Send(s)) if s.contains("Unleashed Firmware") && s.contains("ruckus-unleashed-setup")));
    }

    #[test]
    fn theme_window_rgb_and_colorref_match_skin() {
        assert_eq!(theme_window_rgb(&Skin::Neural.theme()), (0x10, 0x05, 0x1C));
        assert_eq!(theme_window_rgb(&Skin::Paper.theme()), (0xEF, 0xEA, 0xE0));
        assert_eq!(theme_border_rgb(&Skin::Neural.theme()), (0xB0, 0x26, 0xFF));
        #[cfg(windows)]
        assert_eq!(rgb_to_colorref((0x10, 0x05, 0x1C)), 0x001C_0510);
    }

    #[test]
    fn user_and_notice_lines_wrap_without_scroll_drift() {
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-wrap-sessions"),
            std::env::temp_dir().join("ariadne-tui-wrap-cron"),
            std::env::temp_dir().join("ariadne-tui-wrap-gateway"),
            std::env::temp_dir().join("ariadne-tui-wrap-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-wrap-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        st.entries.push(Entry::User {
            text: "This is a deliberately long multi-sentence user prompt designed to wrap cleanly across several rows inside a narrow chat viewport without causing ratatui scroll drift.".to_owned(),
            clock: "12:34:56".to_owned(),
        });
        st.entries.push(Entry::Notice(
            "This is a deliberately long status notice message that should also wrap cleanly with an indented continuation prefix inside the viewport.".to_owned(),
        ));
        let (lines, _) = st.build_lines(50);
        assert!(
            lines.len() > 4,
            "expected multi-line wrapping for user and notice entries, got {} lines",
            lines.len()
        );
        for line in &lines {
            assert!(
                line.width() <= 50,
                "line exceeded box width 50: width={} content={:?}",
                line.width(),
                line.to_string()
            );
        }
        let visual_lines: usize = lines
            .iter()
            .map(|l| {
                let w = l.width();
                if w == 0 { 1 } else { w.div_ceil(51) }
            })
            .sum();
        assert_eq!(visual_lines, lines.len());
    }

    #[test]
    fn busy_state_shows_inline_activity_indicator_until_streaming() {
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-busy-sessions"),
            std::env::temp_dir().join("ariadne-tui-busy-cron"),
            std::env::temp_dir().join("ariadne-tui-busy-gateway"),
            std::env::temp_dir().join("ariadne-tui-busy-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-busy-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        let (tx, _rx) = mpsc::channel();
        start_user_turn(&mut st, "hello".to_owned(), &tx);
        let (lines, _) = st.build_lines(80);
        assert!(lines.iter().any(|l| l.to_string().contains("sending...")));

        st.entries.push(Entry::Assistant {
            text: "hi".to_owned(),
            ms: 0,
        });
        let (lines, _) = st.build_lines(80);
        assert!(!lines.iter().any(|l| l.to_string().contains("sending...")));

        st.busy = false;
        let (lines, _) = st.build_lines(80);
        assert!(!lines.iter().any(|l| l.to_string().contains("sending...")));
    }

    #[test]
    fn enter_burst_paste_ignores_release_and_mouse_events() {
        let enter_press = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let enter_release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        let mouse = Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        let next_char = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));

        assert!(!enter_is_burst_paste(&[enter_press.clone(), enter_release], 0));
        assert!(!enter_is_burst_paste(&[enter_press.clone(), mouse], 0));
        assert!(enter_is_burst_paste(&[enter_press, next_char], 0));
    }

    #[test]
    fn enter_burst_paste_detects_trailing_newline_after_paste() {
        let mut batch: Vec<Event> = "abcdef"
            .chars()
            .map(|c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
            .collect();
        batch.push(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(enter_is_burst_paste(&batch, batch.len() - 1));
    }

    #[test]
    fn sanitize_leaked_sgr_mouse_strips_sequences_and_preserves_text() {
        let to_events = |s: &str| -> Vec<Event> {
            s.chars()
                .map(|c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
                .collect()
        };
        let to_string = |evs: Vec<Event>| -> String {
            evs.into_iter()
                .filter_map(|e| match e {
                    Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                        KeyCode::Char(c) => Some(c),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };

        assert_eq!(
            to_string(sanitize_leaked_sgr_mouse(to_events("<65;58;15M"))),
            ""
        );
        assert_eq!(
            to_string(sanitize_leaked_sgr_mouse(to_events(
                "<65;58;15M{<64;58;15M"
            ))),
            ""
        );

        let mut esc_seq = vec![
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('['),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )),
        ];
        for c in "<64;120;-40M".chars() {
            esc_seq.push(Event::Key(KeyEvent::new(
                KeyCode::Char(c),
                KeyModifiers::NONE,
            )));
            esc_seq.push(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char(c),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )));
        }
        assert!(sanitize_leaked_sgr_mouse(esc_seq).is_empty());

        assert_eq!(
            to_string(sanitize_leaked_sgr_mouse(to_events("hello <world>"))),
            "hello <world>"
        );
        assert_eq!(
            to_string(sanitize_leaked_sgr_mouse(to_events("a < 5; b > 3"))),
            "a < 5; b > 3"
        );
    }

    #[test]
    fn agents_tab_tracks_running_subagent_tiles_and_chat_progress() {
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-agents-sessions"),
            std::env::temp_dir().join("ariadne-tui-agents-cron"),
            std::env::temp_dir().join("ariadne-tui-agents-gateway"),
            std::env::temp_dir().join("ariadne-tui-agents-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-agents-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        st.subagents.lock().unwrap().push(SubagentTile {
            id: 1,
            goal: "audit auth flow".to_owned(),
            folder: "E:\\Iterform\\ariadne".to_owned(),
            status: SubagentStatus::Running,
            iteration: 2,
            max_iterations: 12,
            current_tool: Some("read_file".to_owned()),
            tool_calls: 3,
            started_at: Instant::now(),
            finished_ms: None,
            recent_actions: vec!["▸ read_file src/auth.rs".to_owned(), "✓ list_dir".to_owned()],
            recent_log: vec!["spawned".to_owned(), "turn 2/12".to_owned(), "▸ read_file".to_owned()],
            output_stream: String::new(),
            summary: String::new(),
            error: None,
        });
        st.entries.push(Entry::Tool {
            name: "delegate_task".to_owned(),
            args: "audit auth flow".to_owned(),
            result: None,
        });

        let running_count = st
            .subagents
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.status == SubagentStatus::Running)
            .count();
        assert_eq!(running_count, 1);

        let (lines, _) = st.build_lines(100);
        let text: String = lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("running 1 subagent"), "got:\n{text}");
        assert!(text.contains("#1 turn 2/12 (read_file)"), "got:\n{text}");
        assert!(text.contains("F3 for AGENTS"), "got:\n{text}");
    }

    #[test]
    fn subagent_tile_keeps_fixed_header_and_scrolls_output_tail() {
        let th = Skin::Neural.theme();
        let stream = (1..=20)
            .map(|i| format!("output line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tile = SubagentTile {
            id: 2,
            goal: "scan crates for panics".to_owned(),
            folder: "E:\\Iterform\\ariadne".to_owned(),
            status: SubagentStatus::Running,
            iteration: 3,
            max_iterations: 12,
            current_tool: Some("run_terminal".to_owned()),
            tool_calls: 4,
            started_at: Instant::now(),
            finished_ms: Some(1234),
            recent_actions: vec![
                "▸ read_file src/main.rs".to_owned(),
                "▸ run_terminal cargo test".to_owned(),
            ],
            recent_log: Vec::new(),
            output_stream: stream,
            summary: String::new(),
            error: None,
        };
        let (fixed, output) = build_subagent_tile_parts(&tile, 60, 4, &th);
        assert_eq!(fixed.len(), 6);
        assert!(fixed[0].to_string().starts_with("goal:"));
        assert!(fixed[1].to_string().starts_with("folder:"));
        assert!(fixed[2].to_string().starts_with("state:"));
        assert!(fixed[3].to_string().starts_with("action:"));
        assert!(fixed[4].to_string().starts_with("action:"));
        assert!(fixed[5].to_string().starts_with("turn:"));
        assert_eq!(output.len(), 4);
        let out_text: String = output
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(out_text.contains("output line 20"), "got:\n{out_text}");
        assert!(!out_text.contains("output line 1\n") && out_text != "output line 1");
    }

    #[test]
    fn turn_step_and_tool_calls_track_live_max_turns() {
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-turn-sessions"),
            std::env::temp_dir().join("ariadne-tui-turn-cron"),
            std::env::temp_dir().join("ariadne-tui-turn-gateway"),
            std::env::temp_dir().join("ariadne-tui-turn-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-turn-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        let (tx, _rx) = mpsc::channel();
        let interrupt = AtomicBool::new(false);
        let confirm = AtomicBool::new(false);
        let mut quit = false;

        st.current_iter = 9;
        st.turn_tool_calls = 7;
        start_user_turn(&mut st, "inspect".to_owned(), &tx);
        assert_eq!(st.current_iter, 0);
        assert_eq!(st.turn_tool_calls, 0);

        st.apply_agent_event(AgentEvent::TurnStarted { iteration: 3 });
        assert_eq!(st.current_iter, 3);
        assert_eq!(st.status_note, "step 3/64");

        st.apply_agent_event(AgentEvent::ToolCall {
            id: "call_1".to_owned(),
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
        });
        assert_eq!(st.turn_tool_calls, 1);

        st.input.insert_str("/turns 128");
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut st,
            120,
            &tx,
            &interrupt,
            &confirm,
            &mut quit,
        );
        assert_eq!(st.max_turns, 128);

        st.apply_agent_event(AgentEvent::TurnStarted { iteration: 4 });
        assert_eq!(st.current_iter, 4);
        assert_eq!(st.status_note, "step 4/128");
    }

    #[test]
    fn formats_mazemaker_get_results_without_raw_json_or_user_marker() {
        let raw = r#"{"count": 2, "results": [{"id": 74592, "found": true, "memory": {"id": 74592, "label": "auto:turn:1798411366", "content": "=== USER ===\nlooks good, 1 more test"}}, {"id": 74591, "found": false}]}"#;
        let formatted = format_maze_memories(raw).expect("formatted mazemaker_get");
        assert_eq!(formatted, "#74592 auto:turn:1798411366  “looks good, 1 more test”");
        assert!(!formatted.contains("=== USER ==="));
        assert!(!formatted.contains("{\"count\""));

        let summary = summarize_tool_result("mazemaker_get", true, raw);
        assert_eq!(summary, "1 memory: #74592 auto:turn:1798411366");
        assert!(!summary.contains("=== USER ==="));
        assert!(!summary.contains("{\"count\""));
    }

    #[test]
    fn sidebar_helpers_render_multicolor_sparkline_gradient_and_todo_summary() {
        let th = Skin::Neural.theme();
        let spark = sparkline_spans(&[20.0, 30.0, 38.0, 28.0, 42.0], &th);
        assert_eq!(spark.len(), 5);
        let spark_colors: std::collections::HashSet<Color> =
            spark.iter().filter_map(|s| s.style.fg).collect();
        assert!(spark_colors.len() >= 3, "expected multicolor sparkline, got {spark_colors:?}");

        let bar = gradient_bar_spans(6, 10, &th);
        assert_eq!(bar.len(), 10);
        let bar_colors: std::collections::HashSet<Color> =
            bar[..6].iter().filter_map(|s| s.style.fg).collect();
        assert!(bar_colors.len() >= 3, "expected gradient ctx/window bar, got {bar_colors:?}");

        assert_eq!(
            summarize_tool_result("todo", true, r#"{"open":4,"total":4,"items":[]}"#),
            "4 open of 4"
        );
    }

    #[test]
    fn mazemaker_card_renders_single_line_aligned_rows_and_recalled_header() {
        let raw = r#"[
            {"id": 77035, "label": "bug:tui-topo-ascii-purity", "content": "NodeDeck TUI network-topology lines fixed 2026-12-28", "similarity": 0.51},
            {"id": 69842, "label": "auto:reasoning:dd-1:1", "content": "session:dd-1 @ 2026-12-27T01:44:00Z\n\n=== REASONING ===\nNext switch builder to ASCII borders.", "similarity": 0.56},
            {"id": 76769, "label": "auto:turn:1798448518", "content": "=== USER ===\nOk first make issues\n\n=== ASSISTANT ===\nPlan ready", "similarity": 0.50}
        ]"#;
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: true,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-maze-row-sessions"),
            std::env::temp_dir().join("ariadne-tui-maze-row-cron"),
            std::env::temp_dir().join("ariadne-tui-maze-row-gateway"),
            std::env::temp_dir().join("ariadne-tui-maze-row-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-maze-row-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        st.apply_agent_event(AgentEvent::MemoryRecalled {
            chars: raw.len(),
            summary: raw.to_owned(),
        });
        let (lines, _) = st.build_lines(110);
        let rendered: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert!(rendered[0].contains("3 recalled"), "hdr={:?}", rendered[0]);
        assert!(rendered.iter().any(|l| l.contains("◆ #77035") && l.contains("0.51")));
        assert!(rendered.iter().any(|l| l.contains("~ #69842") && l.contains("0.56")));
        assert!(rendered.iter().any(|l| l.contains("≡ #76769") && l.contains("0.50")));
        for line in &lines {
            if !line.spans.is_empty() {
                assert_eq!(line.width(), 110, "width mismatch on {:?}", line.to_string());
            }
        }
    }

    #[test]
    fn wrap_spans_prefers_word_boundaries_over_mid_word_splits() {
        let rows = wrap_spans_to_width(
            vec![Span::raw("check the headerstijl/hero-overlay and such")],
            24,
        );
        let texts: Vec<String> = rows
            .into_iter()
            .map(|(spans, _)| spans.into_iter().map(|s| s.content.into_owned()).collect())
            .collect();
        assert_eq!(texts[0], "check the");
        assert!(texts[1].contains("headerstijl/hero-overlay"), "got: {texts:?}");

        let long_rows = wrap_spans_to_width(vec![Span::raw("abcdefghijkl")], 5);
        let long_texts: Vec<String> = long_rows
            .into_iter()
            .map(|(spans, _)| spans.into_iter().map(|s| s.content.into_owned()).collect())
            .collect();
        assert_eq!(long_texts, vec!["abcde", "fghij", "kl"]);
    }

    #[test]
    fn wrap_spans_matches_line_width_for_keycap_and_vs16_emojis() {
        for sample in [
            "## 3\u{FE0F}\u{20E3} Quick verification",
            "│ 1\u{FE0F}\u{20E3} │ ⚠️ ok │",
        ] {
            let rows = wrap_spans_to_width(vec![Span::raw(sample)], 80);
            for (row_spans, row_w) in &rows {
                assert_eq!(*row_w, Line::from(row_spans.clone()).width(), "sample={sample}");
            }
        }

        let boundary = wrap_spans_to_width(vec![Span::raw("a3\u{FE0F}\u{20E3}b")], 2);
        let texts: Vec<String> = boundary
            .into_iter()
            .map(|(spans, row_w)| {
                assert_eq!(row_w, Line::from(spans.clone()).width());
                spans.into_iter().map(|s| s.content.into_owned()).collect()
            })
            .collect();
        assert_eq!(texts, vec!["a", "3\u{FE0F}\u{20E3}", "b"]);
    }

    #[test]
    fn normalizes_clipboard_trailing_newlines() {
        assert_eq!(normalize_for_clipboard("pwsh\r\n"), "pwsh");
        assert_eq!(normalize_for_clipboard("a\nb\n\n"), "a\nb");
        assert_eq!(normalize_for_clipboard("line1\nline2\r"), "line1\nline2");
        assert_eq!(normalize_for_clipboard("clean"), "clean");
    }

    #[test]
    fn formats_work_timer_in_seconds_minutes_and_hours() {
        assert_eq!(fmt_secs(0.4), "0.4s");
        assert_eq!(fmt_secs(59.9), "59.9s");
        assert_eq!(fmt_secs(60.0), "1m00s");
        assert_eq!(fmt_secs(379.0), "6m19s");
        assert_eq!(fmt_secs(3665.0), "1h01m05s");
        assert_eq!(fmt_ms(65_000), "1m05s");
        assert_eq!(fmt_ms(1_500), "1.5s");
        assert_eq!(fmt_ms(42), "42ms");
    }

    #[test]
    fn per_entry_cache_reuses_prior_entries_during_streaming_and_slices_viewport() {
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-cache-sessions"),
            std::env::temp_dir().join("ariadne-tui-cache-cron"),
            std::env::temp_dir().join("ariadne-tui-cache-gateway"),
            std::env::temp_dir().join("ariadne-tui-cache-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-cache-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        for i in 0..25 {
            st.entries.push(Entry::User {
                text: format!("Question {i}"),
                clock: "12:00:00".to_owned(),
            });
            st.entries.push(Entry::Assistant {
                text: format!("Answer {i}\n\n```rust\nfn f_{i}() {{}}\n```"),
                ms: 120,
            });
        }
        let body_w = 80usize;
        let inner_w = 81usize;
        st.sync_entry_cache(body_w, inner_w);
        assert_eq!(st.entry_cache.len(), st.entries.len());
        let prior_fps: Vec<(u64, usize)> = st.entry_cache[..st.entries.len() - 1]
            .iter()
            .map(|c| {
                let c = c.as_ref().unwrap();
                (c.fp, c.lines.len())
            })
            .collect();
        let last_fp_before = st.entry_cache.last().unwrap().as_ref().unwrap().fp;

        if let Some(Entry::Assistant { text, .. }) = st.entries.last_mut() {
            text.push_str("\nStreaming more text.");
        }
        st.sync_entry_cache(body_w, inner_w);
        let prior_fps_after: Vec<(u64, usize)> = st.entry_cache[..st.entries.len() - 1]
            .iter()
            .map(|c| {
                let c = c.as_ref().unwrap();
                (c.fp, c.lines.len())
            })
            .collect();
        assert_eq!(prior_fps, prior_fps_after);
        assert_ne!(
            st.entry_cache.last().unwrap().as_ref().unwrap().fp,
            last_fp_before
        );

        let cached_vrows: usize = st.entry_cache.iter().flatten().map(|c| c.total_vrows).sum();
        let (all_lines, _) = st.build_lines(body_w);
        let full_vrows: usize = all_lines
            .iter()
            .map(|l| {
                let w = l.width();
                if w == 0 { 1 } else { w.div_ceil(inner_w) }
            })
            .sum();
        assert_eq!(cached_vrows, full_vrows);

        st.max_scroll = 100_000;
        st.scroll = 70_000;
        st.scroll_down(5_000);
        assert_eq!(st.scroll, 75_000);
        st.scroll_up(10_000);
        assert_eq!(st.scroll, 65_000);
    }

    #[test]
    fn provider_and_model_modals_add_switch_and_persist() {
        assert_eq!(parse_slash("/provider"), Some(SlashCmd::Provider(None)));
        assert_eq!(
            parse_slash("/provider add or https://openrouter.ai/api/v1"),
            Some(SlashCmd::Provider(Some(
                "add or https://openrouter.ai/api/v1".to_owned()
            )))
        );

        let home_dir = std::env::temp_dir().join(format!(
            "ariadne-tui-prov-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "init-model".to_owned(),
            "http://127.0.0.1:8080/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            home_dir.join("sessions"),
            home_dir.join("cron"),
            home_dir.join("gateway"),
            home_dir.join("history.txt"),
            AriadneHome::new(home_dir.clone()),
            Config::default(),
            None,
            false,
            102_400,
        );
        let (tx, rx) = mpsc::channel();
        let interrupt = AtomicBool::new(false);
        let confirm = AtomicBool::new(false);
        let mut quit = false;
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

        // Open /provider picker and jump into Add form.
        open_provider_picker(&mut st);
        assert!(matches!(st.active_modal, Some(ActiveModal::ProviderPicker { .. })));
        handle_key(press(KeyCode::Char('a')), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(matches!(st.active_modal, Some(ActiveModal::ProviderAdd { .. })));

        // Type name, URL, env key, and leave model blank to auto-open ModelPicker.
        for c in "or".chars() {
            handle_key(press(KeyCode::Char(c)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        }
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        for c in "https://openrouter.ai/api/v1".chars() {
            handle_key(press(KeyCode::Char(c)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        }
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        for c in "$OPENROUTER_API_KEY".chars() {
            handle_key(press(KeyCode::Char(c)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        }
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        // Save with empty Model field -> switches provider and auto-opens live ModelPicker.
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);

        assert!(matches!(
            st.active_modal,
            Some(ActiveModal::ModelPicker { loading: true, .. })
        ));
        assert_eq!(st.base_url, "https://openrouter.ai/api/v1");
        assert!(matches!(rx.try_recv(), Ok(UiCmd::SetProvider(_))));
        assert!(matches!(rx.try_recv(), Ok(UiCmd::ProbeModels { .. })));

        let saved = ProviderStore::load_or_default(&st.home.providers_file()).unwrap();
        assert_eq!(saved.active.as_deref(), Some("or"));
        assert_eq!(saved.providers.len(), 1);
        assert!(saved.providers[0].model.is_empty());

        // Filter and pick a model from the auto-opened ModelPicker.
        st.available_models = vec!["alpha-1".to_owned(), "beta-2".to_owned()];
        for c in "beta".chars() {
            handle_key(press(KeyCode::Char(c)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        }
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(st.active_modal.is_none());
        assert_eq!(st.model, "beta-2");
        assert!(matches!(rx.try_recv(), Ok(UiCmd::SetModel(m)) if m == "beta-2"));
        let saved2 = ProviderStore::load_or_default(&st.home.providers_file()).unwrap();
        assert_eq!(saved2.active_profile().unwrap().model, "beta-2");

        let _ = std::fs::remove_dir_all(&home_dir);
    }

    #[test]
    fn desktop_redaction_tool_detail_and_mcp_slash_routing() {
        assert_eq!(
            summarize_tool_args("desktop_type", r#"{"text":"top-secret","secret":true}"#),
            "[REDACTED] (secret)"
        );
        assert_eq!(
            summarize_tool_args("desktop_type", r#"{"text":"hello","secret":false}"#),
            "hello"
        );
        assert_eq!(
            summarize_tool_args("desktop_click", r#"{"title":"term","dx":10,"dy":20}"#),
            "term (10, 20)"
        );

        let detail = format_tool_detail(
            "read_file",
            "fs",
            "Read a file",
            &serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "file path"}
                },
                "required": ["path"]
            }),
        );
        assert!(detail.contains("tool: read_file  [fs]"));
        assert!(detail.contains("path: string (required) — file path"));

        let mut cfg = Config::default();
        cfg.mcp.servers.insert(
            "pulse".to_owned(),
            ariadne_core::McpServerConfig {
                url: "http://127.0.0.1:9999/mcp".to_owned(),
                ..Default::default()
            },
        );
        assert_eq!(
            parse_mcp_slash("/pulse status --help", &cfg),
            Some(("pulse".to_owned(), Some("status --help".to_owned())))
        );
        // Unix paths must never be intercepted as MCP commands.
        assert_eq!(parse_mcp_slash("/home/user/notes.md", &cfg), None);
        assert_eq!(parse_mcp_slash("/unknown foo", &cfg), None);
    }

    #[test]
    fn history_tab_navigation_turn_jump_filter_and_raw_toggle() {
        assert_eq!(parse_slash("/history"), Some(SlashCmd::History(None)));
        assert_eq!(
            parse_slash("/history s-1"),
            Some(SlashCmd::History(Some("s-1".to_owned())))
        );

        let dir = std::env::temp_dir().join(format!("ariadne-tui-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logs = dir.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("harness.jsonl"),
            concat!(
                r#"{"t":1700000000.0,"lvl":"info","cat":"agent","ev":"turn.start","session":"s-a","prompt":"turn one"}"#,
                "\n",
                r#"{"t":1700000001.0,"lvl":"info","cat":"tool","ev":"call","session":"s-a","tool":"read_file","args":"a.rs"}"#,
                "\n",
                r#"{"t":1700000002.0,"lvl":"info","cat":"agent","ev":"turn.start","session":"s-a","prompt":"turn two"}"#,
                "\n",
                r#"{"t":1700000003.0,"lvl":"error","cat":"tool","ev":"done","session":"s-a","tool":"read_file","ok":false,"error":"missing"}"#,
                "\n"
            ),
        )
        .unwrap();

        let info = RuntimeInfo {
        desktop_perceiver: None,
        desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            dir.join("sessions"),
            dir.join("cron"),
            dir.join("gateway"),
            dir.join("history.txt"),
            AriadneHome::new(dir.clone()),
            Config::default(),
            None,
            false,
            102_400,
        );
        let (tx, _rx) = mpsc::channel();
        let interrupt = AtomicBool::new(false);
        let confirm = AtomicBool::new(false);
        let mut quit = false;
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

        // F4 loads synchronously when history_tx is None.
        handle_key(press(KeyCode::F(4)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.tab, Tab::History);
        assert_eq!(st.history.index.sessions.len(), 1);
        assert!(!st.history.in_replay);

        // Enter opens replay; ] jumps to turn 2; [ jumps back to turn 1.
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(st.history.in_replay);
        assert_eq!(st.history.step_sel, 0);
        handle_key(press(KeyCode::Char(']')), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.history.step_sel, 2);
        handle_key(press(KeyCode::Char('[')), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.history.step_sel, 0);

        // f cycles filter to Errors (only 1 error step); J toggles raw JSON; Esc returns to list.
        handle_key(press(KeyCode::Char('f')), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.history.filter, HistoryFilter::Errors);
        assert_eq!(st.history.filtered_steps().len(), 1);
        handle_key(press(KeyCode::Char('J')), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(st.history.raw_json);
        handle_key(press(KeyCode::Esc), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(!st.history.in_replay);

        // Rendering Tab::History Mode 0 keeps the top tab bar and RC-0.3.0 column headers.
        let backend = ratatui::backend::TestBackend::new(140, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| st.draw(f)).unwrap();
        let buf = terminal.backend().buffer();
        let row0: String = (0..140).map(|x| buf[(x, 0)].symbol()).collect();
        let all_m0: String = (0..30)
            .map(|y| (0..140).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(row0.contains("ARIADNE"), "missing ARIADNE tab on row 0: {row0}");
        assert!(row0.contains("HISTORY"), "missing HISTORY tab on row 0: {row0}");
        assert!(row0.contains("OPTIONS"), "missing OPTIONS tab on row 0: {row0}");
        for col in ["SESSION", "STARTED", "MODEL", "STATS", "PREVIEW"] {
            assert!(all_m0.contains(col), "missing column {col} in Mode 0:\n{all_m0}");
        }

        // Rendering Mode 1 (Replay) shows clickable back badge, filter badge, and Step Inspector box.
        st.history.in_replay = true;
        terminal.draw(|f| st.draw(f)).unwrap();
        let buf1 = terminal.backend().buffer();
        let all_m1: String = (0..30)
            .map(|y| (0..140).map(|x| buf1[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all_m1.contains("◂ SESSIONS"), "missing back badge:\n{all_m1}");
        assert!(all_m1.contains("[ERRORS]"), "missing filter badge:\n{all_m1}");
        assert!(all_m1.contains("[agent]") || all_m1.contains("[tool]"), "missing category col:\n{all_m1}");
        st.history.in_replay = false;

        // F5 switches directly from History to Options; Ctrl+Left/Right cycles tabs.
        handle_key(press(KeyCode::F(5)), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.tab, Tab::Options);
        handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
            &mut st,
            120,
            &tx,
            &interrupt,
            &confirm,
            &mut quit,
        );
        assert_eq!(st.tab, Tab::History);
        handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL),
            &mut st,
            120,
            &tx,
            &interrupt,
            &confirm,
            &mut quit,
        );
        assert_eq!(st.tab, Tab::Options);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn osc52_formats_plain_tmux_and_utf8_safe_truncation() {
        let plain = format_osc52_sequence("hi", false, 'c');
        assert_eq!(plain, "\x1b]52;c;aGk=\x07");

        let tmux = format_osc52_sequence("hi", true, 'p');
        assert_eq!(tmux, "\x1bPtmux;\x1b\x1b]52;p;aGk=\x07\x1b\\");

        // Place a 4-byte UTF-8 emoji straddling MAX_OSC52_BYTES so truncation must step back cleanly.
        let mut big = "a".repeat(MAX_OSC52_BYTES - 1);
        big.push('😀');
        let seq = format_osc52_sequence(&big, false, 'c');
        let b64 = seq
            .strip_prefix("\x1b]52;c;")
            .and_then(|s| s.strip_suffix('\x07'))
            .expect("valid osc52 envelope");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("valid base64");
        let s = std::str::from_utf8(&decoded).expect("must stay valid utf-8");
        assert_eq!(s.len(), MAX_OSC52_BYTES - 1);
    }

    #[test]
    fn cached_entry_vrows_match_word_wrap() {
        // Width 12: "aaaa bbbbbbb ccccc" (18 chars) has div_ceil(18, 12) == 2,
        // but word-wrapping puts "aaaa", "bbbbbbb", and "ccccc" onto 3 visual rows.
        let lines = vec![
            Line::from("aaaa bbbbbbb ccccc"),
            Line::from("second header"),
        ];
        let w = 12usize;
        assert_eq!(visual_row_count(&lines[0], w), 3);
        let cached = build_cached_entry(
            1,
            lines,
            vec![(1, 10, CopyTarget::Entry(0))],
            w,
        );
        assert_eq!(cached.line_voffsets, vec![0, 3]);
        assert_eq!(cached.hits.len(), 1);
        assert_eq!(cached.hits[0].0, 3);
        assert_eq!(cached.total_vrows, 5);
    }

    // ---- #112: /tools <name> schema details modal ----

    fn tools_modal_state() -> (
        TuiState,
        mpsc::Sender<UiCmd>,
        AtomicBool,
        AtomicBool,
    ) {
        let info = RuntimeInfo {
            desktop_perceiver: None,
            desktop_client: None,
            desktop_ready: false,
            maze_ready: false,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
            subagents: new_subagent_store(),
            todos: new_todo_store(),
            deep: None,
            agents_md: Vec::new(),
            active_model: Arc::new(Mutex::new(ModelConfig::default())),
            desktop_budget: None,
            deferred_tools: 0,
            tripwire_rules: 0,
        };
        let mut st = TuiState::new(
            "m".to_owned(),
            "http://x/v1".to_owned(),
            String::new(),
            info,
            vec![],
            None,
            std::env::temp_dir().join("ariadne-tui-tools-sessions"),
            std::env::temp_dir().join("ariadne-tui-tools-cron"),
            std::env::temp_dir().join("ariadne-tui-tools-gateway"),
            std::env::temp_dir().join("ariadne-tui-tools-history.txt"),
            AriadneHome::new(std::env::temp_dir().join("ariadne-tui-tools-home")),
            Config::default(),
            None,
            false,
            102_400,
        );
        st.tool_specs = vec![(
            "read_file".to_owned(),
            "core".to_owned(),
            "Read a file from disk.".to_owned(),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "file to read" },
                    "offset": { "type": "integer" },
                },
                "required": ["path"],
            }),
        )];
        let (tx, _rx) = mpsc::channel();
        let interrupt = AtomicBool::new(false);
        let confirm = AtomicBool::new(false);
        (st, tx, interrupt, confirm)
    }

    #[test]
    fn tools_name_opens_the_schema_modal_without_touching_the_transcript() {
        let (mut st, tx, interrupt, confirm) = tools_modal_state();
        let mut quit = false;
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let before = st.entries.len();
        st.input.insert_str("/tools read_file");
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(
            matches!(st.active_modal, Some(ActiveModal::ToolDetails { ref name, scroll: 0, .. }) if name == "read_file"),
            "expected the ToolDetails modal, got {:?}", st.active_modal
        );
        // the conversation transcript is NOT mutated and no tool ran
        assert_eq!(st.entries.len(), before);
        assert_eq!(st.tool_ok, 0);
        assert_eq!(st.tool_err, 0);

        // Esc closes; the transcript stays untouched
        handle_key(press(KeyCode::Esc), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(st.active_modal.is_none());
        assert_eq!(st.entries.len(), before);
    }

    #[test]
    fn tools_unknown_name_reports_and_opens_nothing() {
        let (mut st, tx, interrupt, confirm) = tools_modal_state();
        let mut quit = false;
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let before = st.entries.len();
        st.input.insert_str("/tools no_such_tool");
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(st.active_modal.is_none());
        assert_eq!(st.entries.len(), before + 1);
        assert!(matches!(st.entries.last(), Some(Entry::Error(msg)) if msg.contains("unknown tool")));
    }

    #[test]
    fn tools_modal_scrolls_long_schemas_and_clamps() {
        let (mut st, tx, interrupt, confirm) = tools_modal_state();
        let mut quit = false;
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        // a schema big enough to need scrolling
        let mut props = serde_json::Map::new();
        for i in 0..40 {
            props.insert(
                format!("field_{i:02}"),
                serde_json::json!({ "type": "string", "description": format!("the field number {i}") }),
            );
        }
        st.tool_specs[0].3 = serde_json::json!({ "type": "object", "properties": props });
        st.input.insert_str("/tools read_file");
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(st.active_modal.is_some());

        let scroll = |st: &TuiState| match &st.active_modal {
            Some(ActiveModal::ToolDetails { scroll, .. }) => *scroll,
            _ => panic!("modal closed"),
        };
        handle_key(press(KeyCode::Down), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(scroll(&st), 1);
        handle_key(press(KeyCode::Char('j')), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(scroll(&st), 2);
        handle_key(press(KeyCode::PageDown), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(scroll(&st), 12);
        handle_key(press(KeyCode::Up), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(scroll(&st), 11);
        handle_key(press(KeyCode::Home), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(scroll(&st), 0);
        // clamped at the top: Up never underflows
        handle_key(press(KeyCode::Up), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(scroll(&st), 0);
        // q also closes
        handle_key(press(KeyCode::Char('q')), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(st.active_modal.is_none());
    }

    #[test]
    fn tools_modal_renders_on_narrow_and_wide_terminals() {
        let (mut st, tx, interrupt, confirm) = tools_modal_state();
        let mut quit = false;
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        st.input.insert_str("/tools read_file");
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert!(st.active_modal.is_some());

        for (w, h) in [(40u16, 12u16), (80, 24), (140, 30)] {
            let backend = ratatui::backend::TestBackend::new(w, h);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| st.draw(f)).unwrap();
            let buf = terminal.backend().buffer();
            let all: String = (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(all.contains("TOOL"), "missing TOOL header at {w}x{h}:\n{all}");
            assert!(all.contains("read_file"), "missing tool name at {w}x{h}:\n{all}");
            assert!(all.contains("required: path"), "missing required field at {w}x{h}:\n{all}");
        }
    }

    #[test]
    fn options_shows_configured_max_turns_and_active_deferred_counts() {
        let (mut st, tx, interrupt, confirm) = tools_modal_state();
        let mut quit = false;
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

        st.tab = Tab::Options;
        st.max_turns = 6400;
        st.tool_list = (0..26).map(|i| format!("tool_{i}")).collect();
        st.deferred_tools = 8;

        let render = |st: &mut TuiState| -> String {
            let backend = ratatui::backend::TestBackend::new(120, 40);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| st.draw(f)).unwrap();
            let buf = terminal.backend().buffer();
            (0..40)
                .map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let with_deferred = render(&mut st);
        assert!(
            with_deferred.contains("18 active (8 deferred) · max 6400 turns"),
            "unexpected OPTIONS tools line:\n{with_deferred}"
        );
        assert!(!with_deferred.contains("max 64 turns"));

        st.deferred_tools = 0;
        let without_deferred = render(&mut st);
        assert!(
            without_deferred.contains("26 active · max 6400 turns"),
            "unexpected OPTIONS tools line:\n{without_deferred}"
        );

        st.input.insert_str("/turns 6400");
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.max_turns, 6400);

        st.input.insert_str("/turns 0");
        handle_key(press(KeyCode::Enter), &mut st, 120, &tx, &interrupt, &confirm, &mut quit);
        assert_eq!(st.max_turns, 6400);
    }

    #[test]
    fn tape_updated_event_updates_sidebar_window_mid_turn() {
        let (mut st, _tx, _interrupt, _confirm) = tools_modal_state();
        st.busy = true;
        st.n_ctx = 102_400;
        st.apply_agent_event(AgentEvent::TapeUpdated(TapeSnapshot {
            tokens: 51_200,
            rebase_at: 91_200,
            high_at: 84_480,
            fast_layer: 96_000,
            window: 102_400,
            epoch: 2,
            msg_count: 14,
            rebases: 1,
            level: "ok",
        }));

        let backend = ratatui::backend::TestBackend::new(140, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| st.draw(f)).unwrap();
        let buf = terminal.backend().buffer();
        let all: String = (0..40)
            .map(|y| (0..140).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(all.contains("epoch 2"), "missing live epoch 2 in sidebar:\n{all}");
        assert!(all.contains("14 msgs"), "missing live msg_count in sidebar:\n{all}");
        assert!(all.contains("51.2k/91.2k"), "missing live window/rebase_at bar in sidebar:\n{all}");
    }
}
