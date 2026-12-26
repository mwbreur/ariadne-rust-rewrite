//! Interactive `ratatui` TUI sharing the same `Agent` and `ToolRegistry` as headless mode.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ariadne_agent::{AgentEvent, RunOutcome};
use ariadne_core::Config;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::app::build_agent;

const VERSION: &str = env!("CARGO_PKG_VERSION");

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
    User(String),
    Assistant(String),
    Reasoning(String),
    ToolCall { name: String, args: String },
    ToolResult { name: String, ok: bool, output: String },
    Notice(String),
    Error(String),
}

/// UTF-8 safe single-line input buffer with byte-aligned cursor.
#[derive(Debug, Default)]
struct InputState {
    text: String,
    cursor: usize,
}

impl InputState {
    fn insert_char(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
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
    }

    fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    fn display_cursor_col(&self) -> usize {
        UnicodeWidthStr::width(&self.text[..self.cursor])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlashCmd {
    Help,
    Clear,
    Tools,
    ToggleReasoning,
    Quit,
}

fn parse_slash(raw: &str) -> Option<SlashCmd> {
    let cmd = raw.trim();
    match cmd {
        "/help" => Some(SlashCmd::Help),
        "/clear" | "/new" => Some(SlashCmd::Clear),
        "/tools" => Some(SlashCmd::Tools),
        "/reasoning" => Some(SlashCmd::ToggleReasoning),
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
    busy: bool,
    show_reasoning: bool,
    auto_scroll: bool,
    scroll: u16,
    max_scroll: u16,
    status_note: String,
    tool_list: Vec<String>,
    model: String,
    base_url: String,
    desktop_ready: bool,
}

impl TuiState {
    fn new(model: String, base_url: String, desktop_ready: bool, tool_list: Vec<String>) -> Self {
        let entries = vec![Entry::Notice(
            "Welcome to Ariadne. Type a prompt or /help for commands.".to_owned(),
        )];
        Self {
            entries,
            input: InputState::default(),
            busy: false,
            show_reasoning: false,
            auto_scroll: true,
            scroll: 0,
            max_scroll: 0,
            status_note: "idle".to_owned(),
            tool_list,
            model,
            base_url,
            desktop_ready,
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
                let preview = clip_chars(&arguments, 240);
                self.entries.push(Entry::ToolCall { name, args: preview });
            }
            AgentEvent::ToolResult { name, ok, output, .. } => {
                let preview = clip_chars(&output, 400);
                self.entries.push(Entry::ToolResult { name, ok, output: preview });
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
                self.status_note = format!("done ({iterations} turn{})", if iterations == 1 { "" } else { "s" });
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

    fn build_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for entry in &self.entries {
            match entry {
                Entry::User(text) => {
                    for (i, part) in text.split('\n').enumerate() {
                        let prefix = if i == 0 { "> " } else { "  " };
                        lines.push(Line::from(vec![
                            Span::styled(
                                prefix,
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                part.to_owned(),
                                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                            ),
                        ]));
                    }
                    lines.push(Line::raw(""));
                }
                Entry::Assistant(text) => {
                    for part in text.split('\n') {
                        lines.push(Line::from(Span::raw(part.to_owned())));
                    }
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
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        )));
                    }
                }
                Entry::ToolCall { name, args } => {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("[call {name}] "),
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(args.clone(), Style::default().fg(Color::DarkGray)),
                    ]));
                }
                Entry::ToolResult { name, ok, output } => {
                    let (tag, color) = if *ok {
                        ("ok", Color::Green)
                    } else {
                        ("err", Color::Red)
                    };
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("[{tag} {name}] "),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(output.clone(), Style::default().fg(Color::Gray)),
                    ]));
                    lines.push(Line::raw(""));
                }
                Entry::Notice(text) => {
                    lines.push(Line::from(Span::styled(
                        format!("• {text}"),
                        Style::default().fg(Color::Blue),
                    )));
                }
                Entry::Error(text) => {
                    lines.push(Line::from(Span::styled(
                        format!("! {text}"),
                        Style::default()
                            .fg(Color::Red)
                            .add_modifier(Modifier::BOLD),
                    )));
                }
            }
        }
        lines
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .split(frame.area());

        // 1. Top status bar
        let desktop_tag = if self.desktop_ready {
            "desktop:ready"
        } else {
            "desktop:off"
        };
        let state_tag = if self.busy {
            format!("thinking ({})", self.status_note)
        } else {
            self.status_note.clone()
        };
        let status_text = format!(
            " ariadne v{VERSION} | {} @ {} | {} tools | {desktop_tag} | {state_tag}",
            self.model,
            self.base_url,
            self.tool_list.len()
        );
        let status = Paragraph::new(status_text).style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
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
                if w == 0 {
                    1
                } else {
                    w.div_ceil(inner_width)
                }
            })
            .sum();
        self.max_scroll = visual_lines.saturating_sub(inner_height as usize) as u16;
        if self.auto_scroll {
            self.scroll = self.max_scroll;
        } else if self.scroll > self.max_scroll {
            self.scroll = self.max_scroll;
        }

        let transcript = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(if self.show_reasoning {
                        " Transcript (reasoning: on) "
                    } else {
                        " Transcript "
                    }),
            )
            .wrap(Wrap { trim: false })
            .scroll((self.scroll, 0));
        frame.render_widget(transcript, chunks[1]);

        // 3. Input box
        let input_title = if self.busy {
            " Busy — Esc / Ctrl+C to interrupt "
        } else {
            " Prompt (Enter send, /help commands, Ctrl+C quit) "
        };
        let input_inner_w = chunks[2].width.saturating_sub(2) as usize;
        let cursor_col = self.input.display_cursor_col();
        let h_scroll = cursor_col.saturating_sub(input_inner_w.saturating_sub(1)) as u16;
        let input = Paragraph::new(self.input.text.as_str())
            .block(Block::default().borders(Borders::ALL).title(input_title))
            .scroll((0, h_scroll));
        frame.render_widget(input, chunks[2]);

        let cursor_x = chunks[2].x + 1 + (cursor_col as u16).saturating_sub(h_scroll);
        let cursor_y = chunks[2].y + 1;
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));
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
    let (mut agent, desktop_ready) = match build_agent(cfg) {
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
    let mut state = TuiState::new(model, cfg.model.base_url.clone(), desktop_ready, tool_list);
    let mut should_quit = false;

    while !should_quit {
        while let Ok(msg) = ev_rx.try_recv() {
            match msg {
                WorkerMsg::Event(ev) => state.apply_agent_event(ev),
                WorkerMsg::Done(outcome) => {
                    state.busy = false;
                    if outcome == RunOutcome::MaxIterations {
                        state.status_note = "max iterations".to_owned();
                    }
                }
            }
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
                handle_key(
                    key,
                    &mut state,
                    &cmd_tx,
                    &interrupt,
                    &mut should_quit,
                );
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
                        "Commands: /help, /clear (or /new), /tools, /reasoning (Ctrl+R), /quit"
                            .to_owned(),
                    )),
                    SlashCmd::Clear => {
                        if state.busy {
                            interrupt.store(true, Ordering::SeqCst);
                        }
                        state.entries.clear();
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
        assert_eq!(input.display_cursor_col(), 5); // a(1)+é(1)+中(2)+b(1)

        input.move_left(); // before 'b'
        input.backspace(); // delete '中'
        assert_eq!(input.text, "aéb");

        input.move_home();
        input.delete(); // delete 'a'
        assert_eq!(input.text, "éb");

        input.move_end();
        input.insert_char('!');
        assert_eq!(input.take(), "éb!");
        assert!(input.text.is_empty());
        assert_eq!(input.cursor, 0);
    }

    #[test]
    fn parses_known_slash_commands() {
        assert_eq!(parse_slash("/help"), Some(SlashCmd::Help));
        assert_eq!(parse_slash("/clear"), Some(SlashCmd::Clear));
        assert_eq!(parse_slash("/new"), Some(SlashCmd::Clear));
        assert_eq!(parse_slash("/tools"), Some(SlashCmd::Tools));
        assert_eq!(parse_slash("/reasoning"), Some(SlashCmd::ToggleReasoning));
        assert_eq!(parse_slash("/quit"), Some(SlashCmd::Quit));
        assert_eq!(parse_slash("/exit"), Some(SlashCmd::Quit));
        assert_eq!(parse_slash("/unknown"), None);
        assert_eq!(parse_slash("hello"), None);
    }
}
