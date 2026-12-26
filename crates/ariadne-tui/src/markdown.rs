//! Markdown renderer producing styled `ratatui::text::Line`s using `pulldown-cmark`.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Switchable TUI color palettes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skin {
    Neural,
    Ember,
    Mono,
}

impl Skin {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "neural" => Some(Self::Neural),
            "ember" | "daemon" | "red" => Some(Self::Ember),
            "mono" | "plain" => Some(Self::Mono),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Neural => Self::Ember,
            Self::Ember => Self::Mono,
            Self::Mono => Self::Neural,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Neural => "neural",
            Self::Ember => "ember",
            Self::Mono => "mono",
        }
    }

    pub fn theme(self) -> Theme {
        match self {
            Self::Neural => Theme {
                skin: self,
                accent: Color::Cyan,
                accent_alt: Color::LightBlue,
                heading: Color::LightCyan,
                bar_bg: Color::Rgb(24, 38, 56),
                bar_fg: Color::Rgb(225, 240, 255),
                code_fg: Color::Rgb(230, 219, 116),
                code_bg: Color::Rgb(30, 34, 42),
                ok: Color::LightGreen,
                err: Color::LightRed,
                warn: Color::Yellow,
                muted: Color::DarkGray,
                text: Color::Reset,
                user: Color::White,
            },
            Self::Ember => Theme {
                skin: self,
                accent: Color::Rgb(229, 83, 75),
                accent_alt: Color::Rgb(240, 165, 80),
                heading: Color::Rgb(255, 130, 100),
                bar_bg: Color::Rgb(54, 20, 20),
                bar_fg: Color::Rgb(255, 232, 224),
                code_fg: Color::Rgb(255, 210, 128),
                code_bg: Color::Rgb(40, 26, 26),
                ok: Color::Rgb(120, 215, 140),
                err: Color::Rgb(255, 95, 95),
                warn: Color::Rgb(250, 190, 80),
                muted: Color::Rgb(140, 115, 110),
                text: Color::Reset,
                user: Color::White,
            },
            Self::Mono => Theme {
                skin: self,
                accent: Color::White,
                accent_alt: Color::Gray,
                heading: Color::White,
                bar_bg: Color::DarkGray,
                bar_fg: Color::White,
                code_fg: Color::White,
                code_bg: Color::Black,
                ok: Color::White,
                err: Color::White,
                warn: Color::Gray,
                muted: Color::DarkGray,
                text: Color::Reset,
                user: Color::White,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub skin: Skin,
    pub accent: Color,
    pub accent_alt: Color,
    pub heading: Color,
    pub bar_bg: Color,
    pub bar_fg: Color,
    pub code_fg: Color,
    pub code_bg: Color,
    pub ok: Color,
    pub err: Color,
    pub warn: Color,
    pub muted: Color,
    pub text: Color,
    pub user: Color,
}

/// Convert Markdown text into styled terminal lines suitable for `ratatui::widgets::Paragraph`.
pub fn render_markdown(md: &str, theme: &Theme) -> Vec<Line<'static>> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);

    let parser = Parser::new_ext(md, opts);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();

    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    let mut in_heading: Option<HeadingLevel> = None;
    let mut in_code_block = false;
    let mut blockquote_depth = 0usize;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut pending_item_prefix: Option<String> = None;

    let style_for = |bold: bool,
                     italic: bool,
                     strike: bool,
                     in_heading: Option<HeadingLevel>,
                     blockquote_depth: usize| {
        let mut st = Style::default().fg(theme.text);
        if blockquote_depth > 0 {
            st = st.fg(theme.muted).add_modifier(Modifier::ITALIC);
        }
        if in_heading.is_some() {
            st = st.fg(theme.heading).add_modifier(Modifier::BOLD);
        }
        if bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        if italic {
            st = st.add_modifier(Modifier::ITALIC);
        }
        if strike {
            st = st.add_modifier(Modifier::CROSSED_OUT);
        }
        st
    };

    let flush_line = |cur: &mut Vec<Span<'static>>,
                      out: &mut Vec<Line<'static>>,
                      bq: usize,
                      prefix: &mut Option<String>| {
        let mut spans = Vec::new();
        if bq > 0 {
            spans.push(Span::styled(
                "│ ".repeat(bq),
                Style::default().fg(theme.muted),
            ));
        }
        if let Some(p) = prefix.take() {
            spans.push(Span::styled(p, Style::default().fg(theme.accent)));
        }
        spans.append(cur);
        out.push(Line::from(spans));
    };

    for ev in parser {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    if !cur.is_empty() {
                        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    }
                    in_heading = Some(level);
                    let marker = match level {
                        HeadingLevel::H1 => "# ",
                        HeadingLevel::H2 => "## ",
                        _ => "### ",
                    };
                    cur.push(Span::styled(
                        marker.to_owned(),
                        Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD),
                    ));
                }
                Tag::Paragraph => {}
                Tag::Strong => bold = true,
                Tag::Emphasis => italic = true,
                Tag::Strikethrough => strike = true,
                Tag::BlockQuote(_) => {
                    if !cur.is_empty() {
                        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    }
                    blockquote_depth += 1;
                }
                Tag::List(start) => {
                    if !cur.is_empty() {
                        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    }
                    list_stack.push(start);
                }
                Tag::Item => {
                    let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                    let marker = match list_stack.last_mut() {
                        Some(Some(n)) => {
                            let s = format!("{indent}{n}. ");
                            *n += 1;
                            s
                        }
                        _ => format!("{indent}• "),
                    };
                    pending_item_prefix = Some(marker);
                }
                Tag::CodeBlock(kind) => {
                    if !cur.is_empty() {
                        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    }
                    in_code_block = true;
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.trim().to_owned(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    let header = if lang.is_empty() {
                        "┌─── code ────────────────────".to_owned()
                    } else {
                        format!("┌─── {lang} ────────────────────")
                    };
                    out.push(Line::from(Span::styled(
                        header,
                        Style::default().fg(theme.accent_alt),
                    )));
                }
                Tag::Link { .. } => {}
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    in_heading = None;
                    flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    out.push(Line::raw(""));
                }
                TagEnd::Paragraph => {
                    if !cur.is_empty() || pending_item_prefix.is_some() {
                        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    }
                    if list_stack.is_empty() {
                        out.push(Line::raw(""));
                    }
                }
                TagEnd::Strong => bold = false,
                TagEnd::Emphasis => italic = false,
                TagEnd::Strikethrough => strike = false,
                TagEnd::BlockQuote(_) => {
                    if !cur.is_empty() {
                        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    }
                    blockquote_depth = blockquote_depth.saturating_sub(1);
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    if list_stack.is_empty() {
                        out.push(Line::raw(""));
                    }
                }
                TagEnd::Item => {
                    if !cur.is_empty() || pending_item_prefix.is_some() {
                        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    }
                }
                TagEnd::CodeBlock => {
                    if !cur.is_empty() {
                        out.push(Line::from(cur.drain(..).collect::<Vec<_>>()));
                    }
                    in_code_block = false;
                    out.push(Line::from(Span::styled(
                        "└─────────────────────────────",
                        Style::default().fg(theme.accent_alt),
                    )));
                    out.push(Line::raw(""));
                }
                _ => {}
            },
            Event::Text(text) => {
                if in_code_block {
                    let st = Style::default().fg(theme.code_fg).bg(theme.code_bg);
                    let border = Span::styled("│ ", Style::default().fg(theme.accent_alt));
                    let parts: Vec<&str> = text.split('\n').collect();
                    for (idx, part) in parts.iter().enumerate() {
                        if idx == parts.len() - 1 && part.is_empty() {
                            break;
                        }
                        out.push(Line::from(vec![
                            border.clone(),
                            Span::styled((*part).to_owned(), st),
                        ]));
                    }
                } else {
                    let st = style_for(bold, italic, strike, in_heading, blockquote_depth);
                    let parts: Vec<&str> = text.split('\n').collect();
                    for (idx, part) in parts.iter().enumerate() {
                        if !part.is_empty() {
                            cur.push(Span::styled((*part).to_owned(), st));
                        }
                        if idx + 1 < parts.len() {
                            flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                        }
                    }
                }
            }
            Event::Code(code) => {
                cur.push(Span::styled(
                    format!(" {code} "),
                    Style::default().fg(theme.code_fg).bg(theme.code_bg),
                ));
            }
            Event::SoftBreak | Event::HardBreak => {
                flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
            }
            Event::Rule => {
                if !cur.is_empty() {
                    flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                }
                out.push(Line::from(Span::styled(
                    "────────────────────────────────",
                    Style::default().fg(theme.muted),
                )));
                out.push(Line::raw(""));
            }
            _ => {}
        }
    }

    if !cur.is_empty() {
        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
    }
    while out.last().is_some_and(|l| l.spans.is_empty()) {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_inline_code_lists_and_fenced_blocks() {
        let md = "\
# Title

Hello **bold** and `code`.

- one
- two

```rust
fn main() {}
```
";
        let lines = render_markdown(md, &Skin::Neural.theme());
        let plain: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(plain.iter().any(|l| l.contains("# Title")));
        assert!(plain.iter().any(|l| l.contains("bold") && l.contains("code")));
        assert!(plain.iter().any(|l| l.contains("• one")));
        assert!(plain.iter().any(|l| l.contains("rust")));
        assert!(plain.iter().any(|l| l.contains("fn main() {}")));
    }

    #[test]
    fn skin_parse_and_cycle() {
        assert_eq!(Skin::parse("neural"), Some(Skin::Neural));
        assert_eq!(Skin::parse("ember"), Some(Skin::Ember));
        assert_eq!(Skin::parse("mono"), Some(Skin::Mono));
        assert_eq!(Skin::parse("unknown"), None);
        assert_eq!(Skin::Neural.next().next().next(), Skin::Neural);
    }
}
