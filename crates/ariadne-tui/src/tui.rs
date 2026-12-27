//! Interactive `ratatui` TUI with syntax-highlighted Markdown, live telemetry
//! sidebar, switchable skins, clipboard copy, transcript export, and MazeMaker.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use ariadne_agent::{AgentEvent, RunOutcome, probe_models_endpoint};
use ariadne_core::{
    AriadneHome, Config, Message, Session, derive_title, list_sessions, load_session,
    new_session_id, now_unix, save_session,
};
use ariadne_cron::JobStore;
use ariadne_gateway::DeviceStore;
use ariadne_know::Catalogue;
use ariadne_learn::{Ledger, RecordKind};
use ariadne_tools::{MazeClient, ToolGate, write_file_atomic};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

use crate::app::{RuntimeInfo, build_agent};
use crate::markdown::{Skin, Theme, render_markdown};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SIDEBAR_AUTO_MIN_WIDTH: u16 = 115;
const MAX_HISTORY_ENTRIES: usize = 200;
const SLASH_COMMANDS: &[&str] = &[
    "/clear",
    "/compact",
    "/confirm",
    "/copy",
    "/cron",
    "/doctor",
    "/exit",
    "/gateway",
    "/help",
    "/learn",
    "/maze",
    "/model",
    "/new",
    "/pin",
    "/quit",
    "/reasoning",
    "/resume",
    "/save",
    "/sessions",
    "/sidebar",
    "/skills",
    "/skin",
    "/status",
    "/tools",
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
    Compact,
    Reset,
    Quit,
}

struct PendingApproval {
    name: String,
    args: String,
    reply: mpsc::Sender<bool>,
}

enum WorkerMsg {
    Event(AgentEvent),
    Done(RunOutcome, Vec<Message>, i64),
    Compacted { before: i64, after: i64, changed: bool },
    ApprovalRequest { name: String, args: String, reply: mpsc::Sender<bool> },
}

enum Entry {
    Welcome,
    User(String),
    Assistant(String),
    Reasoning(String),
    ToolCall { name: String, args: String },
    ToolResult { name: String, ok: bool, output: String },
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
    Clear,
    Compact,
    Confirm,
    Tools,
    Status,
    Sidebar,
    Learn,
    Pin(String),
    Skills(Option<String>),
    Sessions,
    Resume(String),
    Copy,
    Save(String),
    Cron(Option<String>),
    Doctor,
    Gateway(Option<String>),
    Model(Option<String>),
    ToggleReasoning,
    Skin(Option<String>),
    Maze(String),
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
        "/clear" | "/new" => Some(SlashCmd::Clear),
        "/compact" => Some(SlashCmd::Compact),
        "/confirm" => Some(SlashCmd::Confirm),
        "/tools" => Some(SlashCmd::Tools),
        "/status" => Some(SlashCmd::Status),
        "/sidebar" => Some(SlashCmd::Sidebar),
        "/learn" => Some(SlashCmd::Learn),
        "/pin" => arg.map(|n| SlashCmd::Pin(n.to_owned())),
        "/skills" => Some(SlashCmd::Skills(arg.map(str::to_owned))),
        "/sessions" => Some(SlashCmd::Sessions),
        "/resume" => arg.map(|id| SlashCmd::Resume(id.to_owned())),
        "/copy" => Some(SlashCmd::Copy),
        "/save" => arg.map(|p| SlashCmd::Save(p.to_owned())),
        "/cron" => Some(SlashCmd::Cron(arg.map(str::to_owned))),
        "/doctor" => Some(SlashCmd::Doctor),
        "/gateway" => Some(SlashCmd::Gateway(arg.map(str::to_owned))),
        "/model" => Some(SlashCmd::Model(arg.map(str::to_owned))),
        "/reasoning" => Some(SlashCmd::ToggleReasoning),
        "/skin" => Some(SlashCmd::Skin(arg.map(str::to_owned))),
        "/maze" => arg.map(|q| SlashCmd::Maze(q.to_owned())),
        "/quit" | "/exit" => Some(SlashCmd::Quit),
        _ => None,
    }
}

struct TerminalGuard {
    terminal: DefaultTerminal,
}

impl TerminalGuard {
    fn enter() -> Self {
        let terminal = ratatui::init();
        let _ = execute!(std::io::stdout(), EnableMouseCapture);
        Self { terminal }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        ratatui::restore();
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
    show_reasoning: bool,
    show_help_modal: bool,
    sidebar_override: Option<bool>,
    auto_scroll: bool,
    scroll: u16,
    max_scroll: u16,
    status_note: String,
    tool_list: Vec<String>,
    turns_completed: usize,
    tool_ok: usize,
    tool_err: usize,
    chars_streamed: usize,
    last_turn_secs: f32,
    recent_tools: Vec<(String, bool, u64)>,
    tool_started_at: Option<Instant>,
    model: String,
    base_url: String,
    api_key: String,
    cwd: String,
    desktop_ready: bool,
    maze_ready: bool,
    maze_client: Option<Arc<MazeClient>>,
    catalogue: Arc<Catalogue>,
    ledger: Option<Ledger>,
    session_id: String,
    session_created: u64,
    est_tokens: i64,
    read_only: bool,
    confirm_mode: bool,
    pending_approval: Option<PendingApproval>,
    mcp_tools: usize,
    cron_jobs: usize,
    sessions_dir: std::path::PathBuf,
    cron_dir: std::path::PathBuf,
    gateway_dir: std::path::PathBuf,
    history_path: std::path::PathBuf,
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
        resumed: Option<&Session>,
        confirm_mode: bool,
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
                            e.push(Entry::User(body.to_owned()));
                        }
                        "assistant" if !m.content.is_empty() => {
                            e.push(Entry::Assistant(m.content.clone()));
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
        Self {
            entries,
            input,
            theme: Skin::Neural.theme(),
            busy: false,
            busy_since: None,
            turn_chars: 0,
            spinner_tick: 0,
            show_reasoning: false,
            show_help_modal: false,
            sidebar_override: None,
            auto_scroll: true,
            scroll: 0,
            max_scroll: 0,
            status_note: "idle".to_owned(),
            tool_list,
            turns_completed: 0,
            tool_ok: 0,
            tool_err: 0,
            chars_streamed: 0,
            last_turn_secs: 0.0,
            recent_tools: Vec::new(),
            tool_started_at: None,
            model,
            base_url,
            api_key,
            cwd,
            desktop_ready: info.desktop_ready,
            maze_ready: info.maze_ready,
            maze_client: info.maze_client,
            catalogue: info.catalogue,
            ledger,
            session_id,
            session_created,
            est_tokens: 0,
            read_only: info.read_only,
            confirm_mode,
            pending_approval: None,
            mcp_tools: info.mcp_tools,
            cron_jobs: info.cron_jobs,
            sessions_dir,
            cron_dir,
            gateway_dir,
            history_path,
        }
    }

    fn persist_transcript(&self, messages: Vec<Message>) {
        let session = Session {
            id: self.session_id.clone(),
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
            Entry::Assistant(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        })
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
                Entry::User(t) => out.push_str(&format!("## User\n\n{t}\n\n")),
                Entry::Assistant(t) => out.push_str(&format!("## Ariadne\n\n{t}\n\n")),
                Entry::Reasoning(t) => {
                    if self.show_reasoning {
                        out.push_str(&format!("> *Thinking:* {t}\n\n"));
                    }
                }
                Entry::ToolCall { name, args } => {
                    out.push_str(&format!("- **call `{name}`** `{args}`\n"));
                }
                Entry::ToolResult { name, ok, output } => {
                    let badge = if *ok { "ok" } else { "err" };
                    out.push_str(&format!("  - `{badge}` `{name}`: {output}\n\n"));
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
                self.status_note = format!("turn {iteration}");
            }
            AgentEvent::Content(chunk) => {
                let n = chunk.chars().count();
                self.turn_chars += n;
                self.chars_streamed += n;
                if let Some(Entry::Assistant(buf)) = self.entries.last_mut() {
                    buf.push_str(&chunk);
                } else {
                    self.entries.push(Entry::Assistant(chunk));
                }
            }
            AgentEvent::Reasoning(chunk) => {
                if let Some(Entry::Reasoning(buf)) = self.entries.last_mut() {
                    buf.push_str(&chunk);
                } else {
                    self.entries.push(Entry::Reasoning(chunk));
                }
            }
            AgentEvent::ToolCallStarted { name } => {
                self.status_note = format!("tool: {name}...");
            }
            AgentEvent::ToolCall { name, arguments, .. } => {
                self.tool_started_at = Some(Instant::now());
                let summary = summarize_tool_args(&name, &arguments);
                self.entries.push(Entry::ToolCall { name, args: summary });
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
                let summary = summarize_tool_result(&name, ok, &output);
                self.entries.push(Entry::ToolResult { name, ok, output: summary });
            }
            AgentEvent::Retry { attempt, wait_ms, reason } => {
                self.entries.push(Entry::Notice(format!(
                    "retry #{attempt} in {wait_ms}ms: {reason}"
                )));
            }
            AgentEvent::MemoryRecalled { chars } => {
                self.entries.push(Entry::Notice(format!(
                    "recalled {chars} chars from MazeMaker"
                )));
            }
            AgentEvent::WindowAdjusted { window } => {
                self.entries.push(Entry::Notice(format!(
                    "context tape adjusted to fit window={window}"
                )));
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
                self.entries.push(Entry::Error(msg));
                self.status_note = "error".to_owned();
            }
        }
    }

    fn scroll_up(&mut self, lines: u16) {
        self.auto_scroll = false;
        self.scroll = self.scroll.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: u16) {
        let next = self.scroll.saturating_add(lines);
        if next >= self.max_scroll {
            self.scroll = self.max_scroll;
            self.auto_scroll = true;
        } else {
            self.scroll = next;
        }
    }

    fn build_welcome(&self, lines: &mut Vec<Line<'static>>) {
        let th = &self.theme;
        let maze = if self.maze_ready {
            Span::styled("maze:ok", Style::default().fg(th.ok).add_modifier(Modifier::BOLD))
        } else {
            Span::styled("maze:off", Style::default().fg(th.muted))
        };
        let desktop = if self.desktop_ready {
            Span::styled("desktop:ready", Style::default().fg(th.ok).add_modifier(Modifier::BOLD))
        } else {
            Span::styled("desktop:off", Style::default().fg(th.muted))
        };
        lines.push(Line::from(vec![
            Span::styled(
                "◈ ARIADNE ",
                Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("v{VERSION}"), Style::default().fg(th.muted)),
            Span::styled(" — Rust · Windows & Linux", Style::default().fg(th.accent_alt)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  model  ", Style::default().fg(th.muted)),
            Span::styled(self.model.clone(), Style::default().fg(th.user)),
            Span::styled(format!(" @ {}", self.base_url), Style::default().fg(th.muted)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  cwd    ", Style::default().fg(th.muted)),
            Span::styled(self.cwd.clone(), Style::default().fg(th.text)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  pods   ", Style::default().fg(th.muted)),
            maze,
            Span::styled("  ", Style::default()),
            desktop,
            Span::styled(
                format!("  ({} tools active)", self.tool_list.len()),
                Style::default().fg(th.muted),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            "  Ctrl+L skin · Ctrl+B sidebar · Ctrl+R reasoning · /copy · /save · /maze",
            Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
        )));
        lines.push(Line::from(Span::styled(
            "────────────────────────────────────────────────────────────────",
            Style::default().fg(th.muted),
        )));
        lines.push(Line::raw(""));
    }

    fn build_lines(&self) -> Vec<Line<'static>> {
        let th = &self.theme;
        let mut lines = Vec::new();
        for entry in &self.entries {
            match entry {
                Entry::Welcome => self.build_welcome(&mut lines),
                Entry::User(text) => {
                    for (i, part) in text.split('\n').enumerate() {
                        let prefix = if i == 0 { "❯ " } else { "  " };
                        lines.push(Line::from(vec![
                            Span::styled(
                                prefix,
                                Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                part.to_owned(),
                                Style::default().fg(th.user).add_modifier(Modifier::BOLD),
                            ),
                        ]));
                    }
                    lines.push(Line::raw(""));
                }
                Entry::Assistant(text) => {
                    lines.extend(render_markdown(text, th));
                    lines.push(Line::raw(""));
                }
                Entry::Reasoning(text) => {
                    if !self.show_reasoning {
                        continue;
                    }
                    for (i, part) in text.split('\n').enumerate() {
                        let prefix = if i == 0 { "thinking: " } else { "          " };
                        lines.push(Line::from(Span::styled(
                            format!("{prefix}{part}"),
                            Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
                        )));
                    }
                }
                Entry::ToolCall { name, args } => {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  ▸ {name} "),
                            Style::default().fg(th.warn).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(args.clone(), Style::default().fg(th.muted)),
                    ]));
                }
                Entry::ToolResult { name, ok, output } => {
                    let (glyph, color) = if *ok { ("✓", th.ok) } else { ("✗", th.err) };
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {glyph} {name} "),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(output.clone(), Style::default().fg(th.muted)),
                    ]));
                    lines.push(Line::raw(""));
                }
                Entry::Notice(text) => {
                    for part in text.split('\n') {
                        lines.push(Line::from(Span::styled(
                            format!("• {part}"),
                            Style::default().fg(th.accent_alt),
                        )));
                    }
                }
                Entry::Error(text) => {
                    lines.push(Line::from(Span::styled(
                        format!("! {text}"),
                        Style::default().fg(th.err).add_modifier(Modifier::BOLD),
                    )));
                }
            }
        }
        lines
    }

    fn draw_sidebar(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let th = &self.theme;
        let secs = self
            .busy_since
            .map(|t| t.elapsed().as_secs_f32())
            .unwrap_or(self.last_turn_secs);
        let rate = if secs > 0.05 && self.turn_chars > 0 {
            self.turn_chars as f32 / secs
        } else {
            0.0
        };

        let mut lines = Vec::new();
        // Telemetry
        lines.push(Line::from(Span::styled(
            "TELEMETRY",
            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(vec![
            Span::styled("  turns   ", Style::default().fg(th.muted)),
            Span::styled(format!("{}", self.turns_completed), Style::default().fg(th.user)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  tools   ", Style::default().fg(th.muted)),
            Span::styled(format!("{} ok", self.tool_ok), Style::default().fg(th.ok)),
            Span::styled(" / ", Style::default().fg(th.muted)),
            Span::styled(format!("{} err", self.tool_err), Style::default().fg(th.err)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  stream  ", Style::default().fg(th.muted)),
            Span::styled(
                format!("{} ch ({rate:.0}/s)", self.chars_streamed),
                Style::default().fg(th.text),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  elapsed ", Style::default().fg(th.muted)),
            Span::styled(format!("{secs:.1}s"), Style::default().fg(th.text)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  skills  ", Style::default().fg(th.muted)),
            Span::styled(format!("{}", self.catalogue.len()), Style::default().fg(th.text)),
        ]));
        let short_sid = if self.session_id.len() > 8 {
            &self.session_id[self.session_id.len() - 8..]
        } else {
            &self.session_id
        };
        lines.push(Line::from(vec![
            Span::styled("  session ", Style::default().fg(th.muted)),
            Span::styled(short_sid.to_owned(), Style::default().fg(th.text)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  tokens  ", Style::default().fg(th.muted)),
            Span::styled(format!("~{}", self.est_tokens), Style::default().fg(th.text)),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  cron/mcp", Style::default().fg(th.muted)),
            Span::styled(
                format!(" {} / {}", self.cron_jobs, self.mcp_tools),
                Style::default().fg(th.text),
            ),
        ]));
        if self.read_only {
            lines.push(Line::from(vec![
                Span::styled("  mode    ", Style::default().fg(th.muted)),
                Span::styled("READ-ONLY", Style::default().fg(th.warn).add_modifier(Modifier::BOLD)),
            ]));
        }
        if let Some(ref ledger) = self.ledger {
            let st = ledger.stats();
            let pct = st
                .tool_success_pct()
                .map(|p| format!(" ({p}%)"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled("  learn   ", Style::default().fg(th.muted)),
                Span::styled(format!("{} rec{pct}", st.records), Style::default().fg(th.ok)),
            ]));
        }
        lines.push(Line::raw(""));

        // Pods
        lines.push(Line::from(Span::styled(
            "PODS",
            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(vec![
            Span::styled("  ● ", Style::default().fg(th.ok)),
            Span::styled("LLM  ", Style::default().fg(th.muted)),
            Span::styled(
                clip_chars(self.base_url.trim_start_matches("http://").trim_start_matches("https://"), 18),
                Style::default().fg(th.text),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled(
                "  ● ",
                Style::default().fg(if self.maze_ready { th.ok } else { th.muted }),
            ),
            Span::styled("Maze ", Style::default().fg(th.muted)),
            Span::styled(
                if self.maze_ready { "connected" } else { "offline" },
                Style::default().fg(if self.maze_ready { th.ok } else { th.muted }),
            ),
        ]));
        lines.push(Line::from(vec![
            Span::styled(
                "  ● ",
                Style::default().fg(if self.desktop_ready { th.ok } else { th.muted }),
            ),
            Span::styled("Desk ", Style::default().fg(th.muted)),
            Span::styled(
                if self.desktop_ready { "ready" } else { "offline" },
                Style::default().fg(if self.desktop_ready { th.ok } else { th.muted }),
            ),
        ]));
        lines.push(Line::raw(""));

        // Recent Tools
        lines.push(Line::from(Span::styled(
            "RECENT TOOLS",
            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
        )));
        if self.recent_tools.is_empty() {
            lines.push(Line::from(Span::styled(
                "  (none yet)",
                Style::default().fg(th.muted).add_modifier(Modifier::ITALIC),
            )));
        } else {
            for (name, ok, ms) in self.recent_tools.iter().rev().take(8) {
                let (glyph, col) = if *ok { ("✓", th.ok) } else { ("✗", th.err) };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {glyph} "), Style::default().fg(col)),
                    Span::styled(clip_chars(name, 16), Style::default().fg(th.text)),
                    Span::styled(format!(" {ms}ms"), Style::default().fg(th.muted)),
                ]));
            }
        }
        lines.push(Line::raw(""));

        // Keys
        lines.push(Line::from(Span::styled(
            "KEYS",
            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
        )));
        for (k, desc) in [
            ("Ctrl+L", "cycle skin"),
            ("Ctrl+B", "toggle sidebar"),
            ("Ctrl+R", "reasoning"),
            ("↑ / ↓ ", "prompt history"),
            ("Esc   ", "interrupt"),
        ] {
            lines.push(Line::from(vec![
                Span::styled(format!("  {k} "), Style::default().fg(th.warn)),
                Span::styled(desc, Style::default().fg(th.muted)),
            ]));
        }

        let panel = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(th.muted))
                    .title(Span::styled(
                        format!(" Inspector ({}) ", th.skin.name()),
                        Style::default().fg(th.accent),
                    )),
            )
            .wrap(Wrap { trim: true });
        frame.render_widget(panel, area);
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let th = self.theme;
        let area = frame.area();
        let input_height = (self.input.line_count() as u16 + 2).clamp(3, 6);
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(input_height),
        ])
        .split(area);

        // 1. Top status bar
        let maze_tag = if self.maze_ready { "maze:ok" } else { "maze:off" };
        let desktop_tag = if self.desktop_ready { "desk:ok" } else { "desk:off" };
        let state_tag = if self.busy {
            let spin = SPINNER[(self.spinner_tick / 3) % SPINNER.len()];
            let secs = self
                .busy_since
                .map(|t| format!(" {:.1}s", t.elapsed().as_secs_f32()))
                .unwrap_or_default();
            format!("{spin} {}{secs}", self.status_note)
        } else {
            self.status_note.clone()
        };
        let ro_tag = if self.read_only { " │ RO" } else { "" };
        let confirm_tag = if self.confirm_mode { " │ CONFIRM" } else { "" };
        let status_text = format!(
            " ◈ ariadne v{VERSION} │ {} │ {} tools{ro_tag}{confirm_tag} │ {maze_tag} {desktop_tag} │ {} │ {state_tag}",
            self.model,
            self.tool_list.len(),
            th.skin.name()
        );
        let status = Paragraph::new(status_text).style(
            Style::default()
                .bg(th.bar_bg)
                .fg(th.bar_fg)
                .add_modifier(Modifier::BOLD),
        );
        frame.render_widget(status, chunks[0]);

        // 2. Body: transcript (+ optional live sidebar)
        let (transcript_area, sidebar_area) = if self.sidebar_visible(area.width) {
            let body = Layout::horizontal([Constraint::Min(50), Constraint::Length(32)])
                .split(chunks[1]);
            (body[0], Some(body[1]))
        } else {
            (chunks[1], None)
        };

        let lines = self.build_lines();
        let inner_width = transcript_area.width.saturating_sub(2).max(1) as usize;
        let inner_height = transcript_area.height.saturating_sub(2);
        let visual_lines: usize = lines
            .iter()
            .map(|l| {
                let w = l.width();
                if w == 0 { 1 } else { w.div_ceil(inner_width) }
            })
            .sum();
        self.max_scroll = visual_lines.saturating_sub(inner_height as usize) as u16;
        if self.auto_scroll || self.scroll > self.max_scroll {
            self.scroll = self.max_scroll;
        }

        let transcript_title = if !self.auto_scroll {
            " Transcript (scrolled — PageDown to follow) "
        } else if self.show_reasoning {
            " Transcript (reasoning: on) "
        } else {
            " Transcript "
        };
        let transcript = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(th.muted))
                    .title(Span::styled(transcript_title, Style::default().fg(th.accent))),
            )
            .wrap(Wrap { trim: false })
            .scroll((self.scroll, 0));
        frame.render_widget(transcript, transcript_area);

        if let Some(sb) = sidebar_area {
            self.draw_sidebar(frame, sb);
        }

        // 3. Input box
        let (input_title, input_border) = if let Some(ref req) = self.pending_approval {
            (
                format!(
                    " Confirm mutating tool '{}' [y/N]: {} ",
                    req.name,
                    clip_chars(&req.args, 60)
                ),
                th.warn,
            )
        } else if self.busy {
            let spin = SPINNER[(self.spinner_tick / 3) % SPINNER.len()];
            (
                format!(" {spin} Working — Esc / Ctrl+C to interrupt "),
                th.warn,
            )
        } else {
            (
                " Prompt (Enter send · Shift+Enter newline · /compact · /help) ".to_owned(),
                th.accent,
            )
        };
        let input_inner_w = chunks[2].width.saturating_sub(2) as usize;
        let input_inner_h = chunks[2].height.saturating_sub(2) as usize;
        let (cursor_line, cursor_col) = self.input.cursor_line_col();
        let v_scroll = cursor_line.saturating_sub(input_inner_h.saturating_sub(1)) as u16;
        let h_scroll = cursor_col.saturating_sub(input_inner_w.saturating_sub(1)) as u16;
        let input = Paragraph::new(self.input.text.as_str())
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(input_border))
                    .title(Span::styled(input_title, Style::default().fg(input_border))),
            )
            .scroll((v_scroll, h_scroll));
        frame.render_widget(input, chunks[2]);

        let cursor_x = chunks[2].x + 1 + (cursor_col as u16).saturating_sub(h_scroll);
        let cursor_y = chunks[2].y + 1 + (cursor_line as u16).saturating_sub(v_scroll);
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));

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
                Line::from("  F1            Toggle this help overlay"),
                Line::from("  Ctrl+L        Cycle color skin (neural/ember/matrix/mono)"),
                Line::from("  Ctrl+B        Toggle live Inspector sidebar"),
                Line::from("  Ctrl+R        Toggle reasoning trace display"),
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
                Line::from("  /skills [q]  /cron [...]  /gateway [...]  /sessions  /resume <id>"),
                Line::from("  /learn  /pin <note>  /maze <q>  /copy  /save <path>  /clear  /quit"),
                Line::raw(""),
                Line::from(Span::styled(
                    "Press F1 or Esc to close",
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
    }
}

fn copy_to_clipboard(text: &str) -> Result<(), String> {
    #[cfg(windows)]
    let candidates: &[(&str, &[&str])] = &[("clip", &[])];
    #[cfg(not(windows))]
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return Ok(());
            }
        }
    }
    Err("no clipboard tool available (clip / wl-copy / xclip / xsel)".to_owned())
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
        "mazemaker_recall" => {
            let q = v.get("query").and_then(Value::as_str).unwrap_or("");
            format!("\"{}\"", clip_chars(q, 100))
        }
        "mazemaker_remember" => {
            let t = v.get("title").and_then(Value::as_str).unwrap_or("");
            clip_chars(t, 100)
        }
        "delegate_task" => {
            let g = v.get("goal").and_then(Value::as_str).unwrap_or("");
            clip_chars(g, 100)
        }
        _ => clip_chars(raw, 120),
    }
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
        _ => clip_chars(raw, 160),
    }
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

    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCmd>();
    let (ev_tx, ev_rx) = mpsc::channel::<WorkerMsg>();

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

    let worker = thread::spawn(move || {
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                UiCmd::Send(prompt) => {
                    let outcome = agent.run(&prompt, &mut |ev| {
                        let _ = ev_tx.send(WorkerMsg::Event(ev));
                    });
                    let snapshot = agent.transcript().to_vec();
                    let est = agent.est_tokens();
                    let _ = ev_tx.send(WorkerMsg::Done(outcome, snapshot, est));
                }
                UiCmd::Restore(messages) => {
                    agent.restore_transcript(messages);
                }
                UiCmd::SetModel(name) => {
                    agent.set_model(name);
                }
                UiCmd::Compact => {
                    let (before, after, changed) = agent.compact();
                    let _ = ev_tx.send(WorkerMsg::Compacted { before, after, changed });
                }
                UiCmd::Reset => {
                    agent.reset();
                }
                UiCmd::Quit => break,
            }
        }
    });

    let mut term = TerminalGuard::enter();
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
        resume_session.as_ref(),
        confirm,
    );
    let mut should_quit = false;

    while !should_quit {
        while let Ok(msg) = ev_rx.try_recv() {
            match msg {
                WorkerMsg::Event(ev) => state.apply_agent_event(ev),
                WorkerMsg::Done(outcome, snapshot, est) => {
                    state.busy = false;
                    state.busy_since = None;
                    state.est_tokens = est;
                    if outcome == RunOutcome::MaxIterations {
                        state.status_note = "max iterations".to_owned();
                    }
                    state.persist_transcript(snapshot);
                }
                WorkerMsg::Compacted { before, after, changed } => {
                    state.est_tokens = after;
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
                WorkerMsg::ApprovalRequest { name, args, reply } => {
                    state.pending_approval = Some(PendingApproval { name, args, reply });
                    state.status_note = "awaiting approval [y/N]".to_owned();
                }
            }
        }
        if state.busy {
            state.spinner_tick = state.spinner_tick.wrapping_add(1);
        }

        if term.terminal.draw(|f| state.draw(f)).is_err() {
            break;
        }

        if !event::poll(Duration::from_millis(33)).unwrap_or(false) {
            continue;
        }
        let Ok(ev) = event::read() else {
            break;
        };

        match ev {
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp => state.scroll_up(3),
                MouseEventKind::ScrollDown => state.scroll_down(3),
                _ => {}
            },
            Event::Key(key) => {
                // On Windows, crossterm emits both Press and Release; handle Press only.
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                let term_w = term.terminal.size().map(|s| s.width).unwrap_or(120);
                handle_key(
                    key,
                    &mut state,
                    term_w,
                    &cmd_tx,
                    &interrupt,
                    &confirm_flag,
                    &mut should_quit,
                );
            }
            _ => {}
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

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match key.code {
        KeyCode::Char('c') if ctrl => {
            if state.busy {
                interrupt.store(true, Ordering::SeqCst);
            } else {
                *should_quit = true;
            }
        }
        KeyCode::Char('d') if ctrl => {
            if state.input.text.is_empty() && !state.busy {
                *should_quit = true;
            }
        }
        KeyCode::Char('r') if ctrl => {
            state.show_reasoning = !state.show_reasoning;
        }
        KeyCode::Char('l') if ctrl => {
            let next = state.theme.skin.next();
            state.theme = next.theme();
            state.status_note = format!("skin: {}", next.name());
        }
        KeyCode::Char('b') if ctrl => {
            let cur = state.sidebar_visible(term_width);
            state.sidebar_override = Some(!cur);
        }
        KeyCode::Char('u') if ctrl => {
            state.input.clear();
        }
        KeyCode::F(1) => {
            state.show_help_modal = !state.show_help_modal;
        }
        KeyCode::Esc => {
            if state.show_help_modal {
                state.show_help_modal = false;
            } else if state.busy {
                interrupt.store(true, Ordering::SeqCst);
            }
        }
        KeyCode::PageUp => state.scroll_up(10),
        KeyCode::PageDown => state.scroll_down(10),
        KeyCode::Up if shift => state.scroll_up(3),
        KeyCode::Down if shift => state.scroll_down(3),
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
                        "Commands: /help (or F1), /doctor, /status, /tools, /model [name], /confirm, /compact, /skills [q], /cron [list|pause|resume|remove <id>], /gateway [devices|pair <name>|revoke <id>], /sessions, /resume <id>, /learn, /pin <note>, /sidebar (Ctrl+B), /skin [neural|ember|matrix|mono] (Ctrl+L), /maze <q>, /copy, /save <path>, /reasoning (Ctrl+R), /clear (/new), /quit"
                            .to_owned(),
                    )),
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
                    SlashCmd::Model(name) => match name {
                        None => state.entries.push(Entry::Notice(format!("model: {}", state.model))),
                        Some(m) => {
                            state.model = m.clone();
                            let _ = cmd_tx.send(UiCmd::SetModel(m.clone()));
                            state.entries.push(Entry::Notice(format!("switched model to {m}")));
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
                        match load_session(&state.sessions_dir, &id) {
                            Ok(s) => {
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
                                            state.entries.push(Entry::User(body.to_owned()));
                                        }
                                        "assistant" if !m.content.is_empty() => {
                                            state.entries.push(Entry::Assistant(m.content.clone()));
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
                    SlashCmd::Learn => match &state.ledger {
                        Some(l) => {
                            let _ = l.catch_up();
                            let st = l.stats();
                            let pct = st
                                .tool_success_pct()
                                .map(|p| format!("{p}%"))
                                .unwrap_or_else(|| "n/a".to_owned());
                            state.entries.push(Entry::Notice(format!(
                                "learn ledger: {} records | turns {}/{} ok | tools {}/{} ok ({pct}) | pins {} | torn {} B",
                                st.records, st.turns_ok, st.turns, st.tool_ok, st.tool_calls, st.pins, st.torn_bytes
                            )));
                        }
                        None => state.entries.push(Entry::Notice("learn ledger is disabled".to_owned())),
                    },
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
                    SlashCmd::Sidebar => {
                        let cur = state.sidebar_visible(term_width);
                        state.sidebar_override = Some(!cur);
                    }
                    SlashCmd::Copy => match state.last_assistant_text() {
                        Some(text) => match copy_to_clipboard(text) {
                            Ok(()) => state.entries.push(Entry::Notice(format!(
                                "copied last reply ({} bytes) to clipboard",
                                text.len()
                            ))),
                            Err(e) => state.entries.push(Entry::Error(e)),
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
                    SlashCmd::Tools => state.entries.push(Entry::Notice(format!(
                        "Active tools ({}): {}",
                        state.tool_list.len(),
                        state.tool_list.join(", ")
                    ))),
                    SlashCmd::ToggleReasoning => {
                        state.show_reasoning = !state.show_reasoning;
                        state.entries.push(Entry::Notice(format!(
                            "reasoning display: {}",
                            if state.show_reasoning { "on" } else { "off" }
                        )));
                    }
                    SlashCmd::Skin(name) => {
                        let next = match name.as_deref() {
                            None => Some(state.theme.skin.next()),
                            Some(n) => Skin::parse(n),
                        };
                        match next {
                            Some(skin) => {
                                state.theme = skin.theme();
                                state.entries.push(Entry::Notice(format!("skin: {}", skin.name())));
                            }
                            None => state.entries.push(Entry::Error(
                                "unknown skin (use: neural, ember, matrix, mono)".to_owned(),
                            )),
                        }
                    }
                    SlashCmd::Maze(query) => {
                        if let Some(ref client) = state.maze_client {
                            state.entries.push(Entry::ToolCall {
                                name: "mazemaker_recall".to_owned(),
                                args: format!("\"{}\"", clip_chars(&query, 100)),
                            });
                            match client.call_tool("mazemaker_recall", json!({ "query": query, "limit": 5 })) {
                                Ok(out) => state.entries.push(Entry::Assistant(out)),
                                Err(e) => state.entries.push(Entry::Error(e)),
                            }
                            state.auto_scroll = true;
                        } else {
                            state.entries.push(Entry::Error(
                                "MazeMaker is not connected (check memory.mazemaker_url)".to_owned(),
                            ));
                        }
                    }
                    SlashCmd::Quit => *should_quit = true,
                }
                return;
            }
            if state.busy {
                state.entries.push(Entry::Notice(
                    "Wait for the current turn to finish or press Esc to interrupt.".to_owned(),
                ));
                return;
            }
            state.entries.push(Entry::User(trimmed.to_owned()));
            state.auto_scroll = true;
            state.busy = true;
            state.busy_since = Some(Instant::now());
            state.turn_chars = 0;
            state.status_note = "sending...".to_owned();
            let _ = cmd_tx.send(UiCmd::Send(trimmed.to_owned()));
        }
        KeyCode::Char(c) if !ctrl => {
            state.input.insert_char(c);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(parse_slash("/status"), Some(SlashCmd::Status));
        assert_eq!(parse_slash("/sidebar"), Some(SlashCmd::Sidebar));
        assert_eq!(parse_slash("/learn"), Some(SlashCmd::Learn));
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
        assert_eq!(parse_slash("/clear"), Some(SlashCmd::Clear));
        assert_eq!(parse_slash("/compact"), Some(SlashCmd::Compact));
        assert_eq!(parse_slash("/confirm"), Some(SlashCmd::Confirm));
        assert_eq!(parse_slash("/new"), Some(SlashCmd::Clear));
        assert_eq!(parse_slash("/tools"), Some(SlashCmd::Tools));
        assert_eq!(parse_slash("/reasoning"), Some(SlashCmd::ToggleReasoning));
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
            desktop_ready: false,
            maze_ready: true,
            maze_client: None,
            catalogue: Arc::new(Catalogue::empty()),
            mcp_tools: 0,
            cron_jobs: 0,
            read_only: false,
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
            None,
            false,
        );
        st.entries.push(Entry::User("hi".to_owned()));
        st.entries.push(Entry::Assistant("hello!".to_owned()));
        let md = st.export_markdown();
        assert!(md.contains("## User\n\nhi"));
        assert!(md.contains("## Ariadne\n\nhello!"));
        assert_eq!(st.last_assistant_text(), Some("hello!"));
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
}
