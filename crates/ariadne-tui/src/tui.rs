//! Interactive `ratatui` TUI sharing the same `Agent` and `ToolRegistry` as headless mode.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use ariadne_agent::{AgentEvent, RunOutcome};
use ariadne_core::Config;
use ariadne_tools::MazeClient;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

use crate::app::{RuntimeInfo, build_agent};
use crate::markdown::{Skin, Theme, render_markdown};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

enum UiCmd {
    Send(String),
    Reset,
    Quit,
}

enum WorkerMsg {
    Event(AgentEvent),
    Done(RunOutcome),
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

    fn display_cursor_col(&self) -> usize {
        UnicodeWidthStr::width(&self.text[..self.cursor])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SlashCmd {
    Help,
    Clear,
    Tools,
    Status,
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
        "/tools" => Some(SlashCmd::Tools),
        "/status" => Some(SlashCmd::Status),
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
    spinner_tick: usize,
    show_reasoning: bool,
    auto_scroll: bool,
    scroll: u16,
    max_scroll: u16,
    status_note: String,
    tool_list: Vec<String>,
    model: String,
    base_url: String,
    cwd: String,
    desktop_ready: bool,
    maze_ready: bool,
    maze_client: Option<Arc<MazeClient>>,
}

impl TuiState {
    fn new(model: String, base_url: String, info: RuntimeInfo, tool_list: Vec<String>) -> Self {
        let cwd = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "unknown".to_owned());
        Self {
            entries: vec![Entry::Welcome],
            input: InputState::default(),
            theme: Skin::Neural.theme(),
            busy: false,
            busy_since: None,
            spinner_tick: 0,
            show_reasoning: false,
            auto_scroll: true,
            scroll: 0,
            max_scroll: 0,
            status_note: "idle".to_owned(),
            tool_list,
            model,
            base_url,
            cwd,
            desktop_ready: info.desktop_ready,
            maze_ready: info.maze_ready,
            maze_client: info.maze_client,
        }
    }

    fn apply_agent_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::TurnStarted { iteration } => {
                self.status_note = format!("turn {iteration}");
            }
            AgentEvent::Content(chunk) => {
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
                let summary = summarize_tool_args(&name, &arguments);
                self.entries.push(Entry::ToolCall { name, args: summary });
            }
            AgentEvent::ToolResult { name, ok, output, .. } => {
                let summary = summarize_tool_result(&name, ok, &output);
                self.entries.push(Entry::ToolResult { name, ok, output: summary });
            }
            AgentEvent::Retry { attempt, wait_ms, reason } => {
                self.entries.push(Entry::Notice(format!(
                    "retry #{attempt} in {wait_ms}ms: {reason}"
                )));
            }
            AgentEvent::WindowAdjusted { window } => {
                self.entries.push(Entry::Notice(format!(
                    "context tape adjusted to fit window={window}"
                )));
            }
            AgentEvent::Finished { iterations } => {
                let elapsed = self
                    .busy_since
                    .map(|t| format!(" · {:.1}s", t.elapsed().as_secs_f32()))
                    .unwrap_or_default();
                self.status_note = format!(
                    "done ({iterations} turn{}{elapsed})",
                    if iterations == 1 { "" } else { "s" }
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
            "  /help commands · /skin neural|ember|mono · /maze <query> · Ctrl+R reasoning",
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

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let th = self.theme;
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .split(frame.area());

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
        let status_text = format!(
            " ◈ ariadne v{VERSION} │ {} │ {} tools │ {maze_tag} {desktop_tag} │ {} │ {state_tag}",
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

        // 2. Scrollable transcript
        let lines = self.build_lines();
        let inner_width = chunks[1].width.saturating_sub(2).max(1) as usize;
        let inner_height = chunks[1].height.saturating_sub(2);
        let visual_lines: usize = lines
            .iter()
            .map(|l| {
                let w = l.width();
                if w == 0 { 1 } else { w.div_ceil(inner_width) }
            })
            .sum();
        self.max_scroll = visual_lines.saturating_sub(inner_height as usize) as u16;
        if self.auto_scroll {
            self.scroll = self.max_scroll;
        } else if self.scroll > self.max_scroll {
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
        frame.render_widget(transcript, chunks[1]);

        // 3. Input box
        let input_title = if self.busy {
            let spin = SPINNER[(self.spinner_tick / 3) % SPINNER.len()];
            format!(" {spin} Working — Esc / Ctrl+C to interrupt ")
        } else {
            " Prompt (Enter send · ↑↓ history · /help · Ctrl+C quit) ".to_owned()
        };
        let input_border = if self.busy { th.warn } else { th.accent };
        let input_inner_w = chunks[2].width.saturating_sub(2) as usize;
        let cursor_col = self.input.display_cursor_col();
        let h_scroll = cursor_col.saturating_sub(input_inner_w.saturating_sub(1)) as u16;
        let input = Paragraph::new(self.input.text.as_str())
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(input_border))
                    .title(Span::styled(input_title, Style::default().fg(input_border))),
            )
            .scroll((0, h_scroll));
        frame.render_widget(input, chunks[2]);

        let cursor_x = chunks[2].x + 1 + (cursor_col as u16).saturating_sub(h_scroll);
        let cursor_y = chunks[2].y + 1;
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));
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
        "run_terminal" => {
            let code = v.get("exit_code").and_then(Value::as_i64).unwrap_or(-1);
            let ms = v.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
            format!("exit {code} ({ms}ms)")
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

pub fn run_tui(cfg: &Config) -> i32 {
    let (mut agent, info) = match build_agent(cfg) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ariadne: {e}");
            return 1;
        }
    };

    let interrupt: Arc<AtomicBool> = agent.interrupt_handle();
    let model = agent.model().to_owned();
    let tool_list: Vec<String> = agent
        .tools()
        .names()
        .into_iter()
        .map(str::to_owned)
        .collect();

    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCmd>();
    let (ev_tx, ev_rx) = mpsc::channel::<WorkerMsg>();

    let worker = thread::spawn(move || {
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                UiCmd::Send(prompt) => {
                    let outcome = agent.run(&prompt, &mut |ev| {
                        let _ = ev_tx.send(WorkerMsg::Event(ev));
                    });
                    let _ = ev_tx.send(WorkerMsg::Done(outcome));
                }
                UiCmd::Reset => {
                    agent.reset();
                }
                UiCmd::Quit => break,
            }
        }
    });

    let mut term = TerminalGuard::enter();
    let mut state = TuiState::new(model, cfg.model.base_url.clone(), info, tool_list);
    let mut should_quit = false;

    while !should_quit {
        while let Ok(msg) = ev_rx.try_recv() {
            match msg {
                WorkerMsg::Event(ev) => state.apply_agent_event(ev),
                WorkerMsg::Done(outcome) => {
                    state.busy = false;
                    state.busy_since = None;
                    if outcome == RunOutcome::MaxIterations {
                        state.status_note = "max iterations".to_owned();
                    }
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
                handle_key(key, &mut state, &cmd_tx, &interrupt, &mut should_quit);
            }
            _ => {}
        }
    }

    interrupt.store(true, Ordering::SeqCst);
    let _ = cmd_tx.send(UiCmd::Quit);
    drop(term);
    let _ = worker.join();
    0
}

fn handle_key(
    key: KeyEvent,
    state: &mut TuiState,
    cmd_tx: &mpsc::Sender<UiCmd>,
    interrupt: &AtomicBool,
    should_quit: &mut bool,
) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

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
        KeyCode::Char('u') if ctrl => {
            state.input.clear();
        }
        KeyCode::Esc => {
            if state.busy {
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
        KeyCode::Home => state.input.move_home(),
        KeyCode::End => state.input.move_end(),
        KeyCode::Backspace => state.input.backspace(),
        KeyCode::Delete => state.input.delete(),
        KeyCode::Enter => {
            let text = state.input.take();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return;
            }
            if let Some(sc) = parse_slash(trimmed) {
                match sc {
                    SlashCmd::Help => state.entries.push(Entry::Notice(
                        "Commands: /help, /status, /tools, /skin [neural|ember|mono], /maze <query>, /reasoning (Ctrl+R), /clear (/new), /quit"
                            .to_owned(),
                    )),
                    SlashCmd::Status => state.entries.push(Entry::Notice(format!(
                        "model={} @ {} | tools={} | skin={} | maze={} | desktop={}",
                        state.model,
                        state.base_url,
                        state.tool_list.len(),
                        state.theme.skin.name(),
                        if state.maze_ready { "ok" } else { "off" },
                        if state.desktop_ready { "ready" } else { "off" },
                    ))),
                    SlashCmd::Clear => {
                        if state.busy {
                            interrupt.store(true, Ordering::SeqCst);
                        }
                        state.entries.clear();
                        state.entries.push(Entry::Welcome);
                        state.auto_scroll = true;
                        state.scroll = 0;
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
                                "unknown skin (use: neural, ember, mono)".to_owned(),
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
        assert_eq!(parse_slash("/clear"), Some(SlashCmd::Clear));
        assert_eq!(parse_slash("/new"), Some(SlashCmd::Clear));
        assert_eq!(parse_slash("/tools"), Some(SlashCmd::Tools));
        assert_eq!(parse_slash("/reasoning"), Some(SlashCmd::ToggleReasoning));
        assert_eq!(parse_slash("/skin"), Some(SlashCmd::Skin(None)));
        assert_eq!(parse_slash("/skin ember"), Some(SlashCmd::Skin(Some("ember".to_owned()))));
        assert_eq!(parse_slash("/maze ports"), Some(SlashCmd::Maze("ports".to_owned())));
        assert_eq!(parse_slash("/maze"), None);
        assert_eq!(parse_slash("/quit"), Some(SlashCmd::Quit));
        assert_eq!(parse_slash("/exit"), Some(SlashCmd::Quit));
        assert_eq!(parse_slash("/unknown"), None);
        assert_eq!(parse_slash("hello"), None);
    }
}
