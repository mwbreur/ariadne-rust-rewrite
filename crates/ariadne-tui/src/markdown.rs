//! Markdown renderer with lightweight syntax highlighting using `pulldown-cmark`.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Switchable TUI color palettes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skin {
    Neural,
    Ember,
    Matrix,
    Mono,
}

impl Skin {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "neural" => Some(Self::Neural),
            "ember" | "daemon" | "red" => Some(Self::Ember),
            "matrix" | "cyber" | "green" => Some(Self::Matrix),
            "mono" | "plain" => Some(Self::Mono),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Neural => Self::Ember,
            Self::Ember => Self::Matrix,
            Self::Matrix => Self::Mono,
            Self::Mono => Self::Neural,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Neural => "neural",
            Self::Ember => "ember",
            Self::Matrix => "matrix",
            Self::Mono => "mono",
        }
    }

    pub fn theme(self) -> Theme {
        match self {
            Self::Neural => Theme {
                skin: self,
                // Exact upstream ITERFORM/Ariadne (ui.hpp) default neural palette
                border: Color::Rgb(0xB0, 0x26, 0xFF),
                title: Color::Rgb(0xF0, 0x00, 0xFF),
                dim: Color::Rgb(0x72, 0x00, 0xA8),
                hot: Color::Rgb(0xFF, 0x4D, 0xFF),
                label: Color::Rgb(0xC8, 0x00, 0xFF),
                gold: Color::Rgb(0xFF, 0xBF, 0x00),
                response: Color::Rgb(0xD0, 0x00, 0xFF),
                session_label: Color::Rgb(0xFF, 0x66, 0xE8),
                session_border: Color::Rgb(0x72, 0x00, 0xA8),
                accent: Color::Rgb(0xDA, 0x70, 0xD6),
                accent_alt: Color::Rgb(0xC8, 0x00, 0xFF),
                heading: Color::Rgb(0xF0, 0x00, 0xFF),
                bar_bg: Color::Rgb(0x10, 0x05, 0x1C),
                bar_fg: Color::Rgb(0xF2, 0xE9, 0xFF),
                code_fg: Color::Rgb(0xF2, 0xE9, 0xFF),
                code_bg: Color::Rgb(0x18, 0x0A, 0x28),
                kw: Color::Rgb(0xFF, 0x5F, 0xD8),
                ty: Color::Rgb(0x7F, 0xE3, 0xFF),
                str_col: Color::Rgb(0xFF, 0xBF, 0x00),
                num: Color::Rgb(0xFF, 0x9A, 0x57),
                comment: Color::Rgb(0x72, 0x00, 0xA8),
                ok: Color::Rgb(0x39, 0xFF, 0xB6),
                err: Color::Rgb(0xFF, 0x4F, 0x81),
                warn: Color::Rgb(0xFF, 0xE6, 0x6D),
                muted: Color::Rgb(0x8A, 0x7A, 0xA8),
                text: Color::Rgb(0xF2, 0xE9, 0xFF),
                user: Color::Rgb(0xF2, 0xE9, 0xFF),
            },
            Self::Ember => Theme {
                skin: self,
                border: Color::Rgb(229, 83, 75),
                title: Color::Rgb(255, 130, 100),
                dim: Color::Rgb(120, 45, 45),
                hot: Color::Rgb(255, 110, 80),
                label: Color::Rgb(240, 120, 90),
                gold: Color::Rgb(255, 195, 80),
                response: Color::Rgb(229, 83, 75),
                session_label: Color::Rgb(255, 150, 110),
                session_border: Color::Rgb(120, 45, 45),
                accent: Color::Rgb(229, 83, 75),
                accent_alt: Color::Rgb(240, 165, 80),
                heading: Color::Rgb(255, 130, 100),
                bar_bg: Color::Rgb(54, 20, 20),
                bar_fg: Color::Rgb(255, 232, 224),
                code_fg: Color::Rgb(245, 222, 210),
                code_bg: Color::Rgb(38, 22, 22),
                kw: Color::Rgb(255, 110, 95),
                ty: Color::Rgb(255, 200, 110),
                str_col: Color::Rgb(185, 215, 130),
                num: Color::Rgb(255, 160, 90),
                comment: Color::Rgb(135, 100, 95),
                ok: Color::Rgb(120, 215, 140),
                err: Color::Rgb(255, 95, 95),
                warn: Color::Rgb(250, 190, 80),
                muted: Color::Rgb(140, 115, 110),
                text: Color::Reset,
                user: Color::White,
            },
            Self::Matrix => Theme {
                skin: self,
                border: Color::Rgb(40, 190, 95),
                title: Color::Rgb(120, 255, 165),
                dim: Color::Rgb(25, 105, 55),
                hot: Color::Rgb(80, 255, 150),
                label: Color::Rgb(60, 230, 120),
                gold: Color::Rgb(230, 240, 110),
                response: Color::Rgb(40, 190, 95),
                session_label: Color::Rgb(120, 255, 165),
                session_border: Color::Rgb(25, 105, 55),
                accent: Color::Rgb(60, 230, 120),
                accent_alt: Color::Rgb(40, 175, 95),
                heading: Color::Rgb(120, 255, 165),
                bar_bg: Color::Rgb(12, 38, 22),
                bar_fg: Color::Rgb(185, 255, 205),
                code_fg: Color::Rgb(170, 240, 185),
                code_bg: Color::Rgb(12, 24, 16),
                kw: Color::Rgb(110, 255, 150),
                ty: Color::Rgb(210, 255, 140),
                str_col: Color::Rgb(120, 220, 200),
                num: Color::Rgb(240, 220, 110),
                comment: Color::Rgb(70, 125, 85),
                ok: Color::Rgb(95, 255, 140),
                err: Color::Rgb(255, 95, 95),
                warn: Color::Rgb(240, 220, 95),
                muted: Color::Rgb(65, 115, 80),
                text: Color::Reset,
                user: Color::Rgb(215, 255, 225),
            },
            Self::Mono => Theme {
                skin: self,
                border: Color::Gray,
                title: Color::White,
                dim: Color::DarkGray,
                hot: Color::White,
                label: Color::Gray,
                gold: Color::White,
                response: Color::Gray,
                session_label: Color::White,
                session_border: Color::DarkGray,
                accent: Color::White,
                accent_alt: Color::Gray,
                heading: Color::White,
                bar_bg: Color::DarkGray,
                bar_fg: Color::White,
                code_fg: Color::White,
                code_bg: Color::Black,
                kw: Color::White,
                ty: Color::Gray,
                str_col: Color::Gray,
                num: Color::White,
                comment: Color::DarkGray,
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
    pub border: Color,
    pub title: Color,
    pub dim: Color,
    pub hot: Color,
    pub label: Color,
    pub gold: Color,
    pub response: Color,
    pub session_label: Color,
    pub session_border: Color,
    pub accent: Color,
    pub accent_alt: Color,
    pub heading: Color,
    pub bar_bg: Color,
    pub bar_fg: Color,
    pub code_fg: Color,
    pub code_bg: Color,
    pub kw: Color,
    pub ty: Color,
    pub str_col: Color,
    pub num: Color,
    pub comment: Color,
    pub ok: Color,
    pub err: Color,
    pub warn: Color,
    pub muted: Color,
    pub text: Color,
    pub user: Color,
}

fn lerp_rgb(a: Color, b: Color, t: f32) -> Color {
    match (a, b) {
        (Color::Rgb(r0, g0, b0), Color::Rgb(r1, g1, b1)) => {
            let mix = |x: u8, y: u8| -> u8 {
                (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8
            };
            Color::Rgb(mix(r0, r1), mix(g0, g1), mix(b0, b1))
        }
        _ => a,
    }
}

/// 3-stop horizontal RGB gradient spans (matching upstream `Canvas::gradient` / `tri()`).
pub fn tri_gradient_spans(
    text: &str,
    c0: Color,
    c1: Color,
    c2: Color,
    bold: bool,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let last = chars.len().saturating_sub(1).max(1) as f32;
    chars
        .into_iter()
        .enumerate()
        .map(|(i, ch)| {
            let t = i as f32 / last;
            let fg = if t < 0.5 {
                lerp_rgb(c0, c1, t * 2.0)
            } else {
                lerp_rgb(c1, c2, (t - 0.5) * 2.0)
            };
            let mut st = Style::default().fg(fg);
            if bold {
                st = st.add_modifier(Modifier::BOLD);
            }
            Span::styled(ch.to_string(), st)
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Lang {
    Slash, // rust, cpp, c, js, ts
    Hash,  // python, sh, bash, ps1, yaml, toml
    Json,
    Plain,
}

fn classify_lang(raw: &str) -> (Lang, &'static [&'static str]) {
    let l = raw.trim().to_ascii_lowercase();
    let l = l.split_whitespace().next().unwrap_or("");
    match l {
        "rust" | "rs" => (
            Lang::Slash,
            &[
                "fn", "let", "mut", "pub", "use", "mod", "struct", "enum", "impl", "trait", "for",
                "while", "loop", "if", "else", "match", "return", "async", "await", "where", "const",
                "static", "type", "true", "false", "Some", "None", "Ok", "Err", "self", "Self",
            ],
        ),
        "cpp" | "c" | "cc" | "cxx" | "hpp" | "h" => (
            Lang::Slash,
            &[
                "int", "long", "char", "void", "bool", "auto", "const", "constexpr", "struct",
                "class", "enum", "namespace", "template", "typename", "if", "else", "for", "while",
                "switch", "case", "return", "true", "false", "nullptr", "public", "private",
                "static", "inline", "try", "catch",
            ],
        ),
        "js" | "jsx" | "ts" | "tsx" | "javascript" | "typescript" => (
            Lang::Slash,
            &[
                "function", "const", "let", "var", "return", "if", "else", "for", "while", "switch",
                "case", "class", "interface", "type", "export", "import", "from", "async", "await",
                "true", "false", "null", "undefined", "new", "try", "catch",
            ],
        ),
        "python" | "py" => (
            Lang::Hash,
            &[
                "def", "class", "return", "if", "elif", "else", "for", "while", "in", "import",
                "from", "as", "with", "try", "except", "finally", "raise", "async", "await", "None",
                "True", "False", "and", "or", "not", "lambda", "yield", "pass",
            ],
        ),
        "sh" | "bash" | "zsh" | "ps1" | "powershell" | "pwsh" => (
            Lang::Hash,
            &[
                "if", "then", "else", "elif", "fi", "for", "do", "done", "while", "case", "esac",
                "function", "export", "local", "return", "exit", "echo", "cd", "set", "true",
                "false", "param", "foreach",
            ],
        ),
        "yaml" | "yml" | "toml" => (Lang::Hash, &["true", "false", "null"]),
        "json" | "jsonc" => (Lang::Json, &["true", "false", "null"]),
        _ => (Lang::Plain, &[]),
    }
}

/// Highlight a single line of fenced code into styled `Span`s.
pub fn highlight_code_line(lang_raw: &str, line: &str, theme: &Theme) -> Vec<Span<'static>> {
    let base = Style::default().fg(theme.code_fg).bg(theme.code_bg);
    let (kind, keywords) = classify_lang(lang_raw);
    if matches!(kind, Lang::Plain) {
        return vec![Span::styled(line.to_owned(), base)];
    }

    let comment_st = Style::default()
        .fg(theme.comment)
        .bg(theme.code_bg)
        .add_modifier(Modifier::ITALIC);
    let str_st = Style::default().fg(theme.str_col).bg(theme.code_bg);
    let num_st = Style::default().fg(theme.num).bg(theme.code_bg);
    let kw_st = Style::default()
        .fg(theme.kw)
        .bg(theme.code_bg)
        .add_modifier(Modifier::BOLD);
    let ty_st = Style::default().fg(theme.ty).bg(theme.code_bg);

    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Line comments
        if (matches!(kind, Lang::Slash) && line[i..].starts_with("//"))
            || (matches!(kind, Lang::Hash) && bytes[i] == b'#')
        {
            spans.push(Span::styled(line[i..].to_owned(), comment_st));
            break;
        }

        // Strings ("..." or '...')
        if bytes[i] == b'"' || (bytes[i] == b'\'' && !matches!(kind, Lang::Json)) {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                let ch = bytes[i];
                i += 1;
                if ch == quote {
                    break;
                }
            }
            spans.push(Span::styled(line[start..i].to_owned(), str_st));
            continue;
        }

        // Numbers
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            spans.push(Span::styled(line[start..i].to_owned(), num_st));
            continue;
        }

        // Identifiers / keywords / capitalized types
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let st = if keywords.contains(&word) {
                kw_st
            } else if !matches!(kind, Lang::Json)
                && word.len() > 1
                && word.as_bytes()[0].is_ascii_uppercase()
            {
                ty_st
            } else {
                base
            };
            spans.push(Span::styled(word.to_owned(), st));
            continue;
        }

        // Other UTF-8 char
        let ch = line[i..].chars().next().unwrap_or(' ');
        let next = i + ch.len_utf8();
        spans.push(Span::styled(line[i..next].to_owned(), base));
        i = next;
    }

    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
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
    let mut code_lang: Option<String> = None;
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
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.trim().to_owned(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    let header = if lang.is_empty() {
                        "┌─── code ────────────────────".to_owned()
                    } else {
                        format!("┌─── {lang} ────────────────────")
                    };
                    code_lang = Some(lang);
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
                        out.push(Line::from(std::mem::take(&mut cur)));
                    }
                    code_lang = None;
                    out.push(Line::from(Span::styled(
                        "└─────────────────────────────",
                        Style::default().fg(theme.accent_alt),
                    )));
                    out.push(Line::raw(""));
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some(ref lang) = code_lang {
                    let border = Span::styled("│ ", Style::default().fg(theme.accent_alt));
                    let parts: Vec<&str> = text.split('\n').collect();
                    for (idx, part) in parts.iter().enumerate() {
                        if idx == parts.len() - 1 && part.is_empty() {
                            break;
                        }
                        let mut spans = vec![border.clone()];
                        spans.extend(highlight_code_line(lang, part, theme));
                        out.push(Line::from(spans));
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
                    Style::default().fg(theme.ty).bg(theme.code_bg),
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
    fn highlights_rust_python_and_json_tokens() {
        let th = Skin::Neural.theme();

        let rust_spans = highlight_code_line("rust", "fn run() -> Result<u32, String> { // hi", &th);
        assert!(rust_spans.iter().any(|s| s.content == "fn" && s.style.fg == Some(th.kw)));
        assert!(rust_spans.iter().any(|s| s.content == "Result" && s.style.fg == Some(th.ty)));
        assert!(rust_spans.iter().any(|s| s.content == "// hi" && s.style.fg == Some(th.comment)));

        let py_spans = highlight_code_line("py", "def f(): return \"ok\" # note", &th);
        assert!(py_spans.iter().any(|s| s.content == "def" && s.style.fg == Some(th.kw)));
        assert!(py_spans.iter().any(|s| s.content == "\"ok\"" && s.style.fg == Some(th.str_col)));
        assert!(py_spans.iter().any(|s| s.content == "# note" && s.style.fg == Some(th.comment)));

        let json_spans = highlight_code_line("json", r#"{"ok": true, "n": 42}"#, &th);
        assert!(json_spans.iter().any(|s| s.content == "true" && s.style.fg == Some(th.kw)));
        assert!(json_spans.iter().any(|s| s.content == "42" && s.style.fg == Some(th.num)));
    }

    #[test]
    fn skin_parse_and_cycle_includes_matrix() {
        assert_eq!(Skin::parse("neural"), Some(Skin::Neural));
        assert_eq!(Skin::parse("ember"), Some(Skin::Ember));
        assert_eq!(Skin::parse("matrix"), Some(Skin::Matrix));
        assert_eq!(Skin::parse("mono"), Some(Skin::Mono));
        assert_eq!(Skin::parse("unknown"), None);
        assert_eq!(Skin::Neural.next(), Skin::Ember);
        assert_eq!(Skin::Ember.next(), Skin::Matrix);
        assert_eq!(Skin::Matrix.next(), Skin::Mono);
        assert_eq!(Skin::Mono.next(), Skin::Neural);
    }
}
