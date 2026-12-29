//! Markdown renderer with lightweight syntax highlighting using `pulldown-cmark`.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// Switchable TUI color palettes matching upstream `ITERFORM/Ariadne` (`ui.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skin {
    Neural,
    Sable,
    Slate,
    Amber,
    Mint,
    Graphite,
    Paper,
}

impl Skin {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "neural" => Some(Self::Neural),
            "sable" => Some(Self::Sable),
            "slate" => Some(Self::Slate),
            "amber" | "ember" | "daemon" | "red" => Some(Self::Amber),
            "mint" | "matrix" | "cyber" | "green" => Some(Self::Mint),
            "graphite" | "mono" | "plain" => Some(Self::Graphite),
            "paper" | "light" => Some(Self::Paper),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Neural => Self::Sable,
            Self::Sable => Self::Slate,
            Self::Slate => Self::Amber,
            Self::Amber => Self::Mint,
            Self::Mint => Self::Graphite,
            Self::Graphite => Self::Paper,
            Self::Paper => Self::Neural,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Neural => Self::Paper,
            Self::Sable => Self::Neural,
            Self::Slate => Self::Sable,
            Self::Amber => Self::Slate,
            Self::Mint => Self::Amber,
            Self::Graphite => Self::Mint,
            Self::Paper => Self::Graphite,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Neural => "neural",
            Self::Sable => "sable",
            Self::Slate => "slate",
            Self::Amber => "amber",
            Self::Mint => "mint",
            Self::Graphite => "graphite",
            Self::Paper => "paper",
        }
    }

    pub fn theme(self) -> Theme {
        match self {
            Self::Neural => Theme {
                skin: self,
                // Exact upstream ITERFORM/Ariadne (ui.hpp) default neural palette
                bg: Color::Reset,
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
            Self::Sable => Theme {
                skin: self,
                bg: Color::Rgb(0x0D, 0x09, 0x06),
                border: Color::Rgb(0x6E, 0x56, 0x36),
                title: Color::Rgb(0xC9, 0xAE, 0x7E),
                dim: Color::Rgb(0x6A, 0x5B, 0x48),
                hot: Color::Rgb(0xF7, 0xF1, 0xE3),
                label: Color::Rgb(0xC9, 0xAE, 0x7E),
                gold: Color::Rgb(0xC9, 0xAE, 0x7E),
                response: Color::Rgb(0xEF, 0xE6, 0xD2),
                session_label: Color::Rgb(0xE8, 0xDC, 0xC2),
                session_border: Color::Rgb(0x3A, 0x2C, 0x1A),
                accent: Color::Rgb(0xE8, 0xDC, 0xC2),
                accent_alt: Color::Rgb(0xC9, 0xAE, 0x7E),
                heading: Color::Rgb(0xC9, 0xAE, 0x7E),
                bar_bg: Color::Rgb(0x0D, 0x09, 0x06),
                bar_fg: Color::Rgb(0xE3, 0xD9, 0xC6),
                code_fg: Color::Rgb(0xE3, 0xD9, 0xC6),
                code_bg: Color::Rgb(0x1A, 0x13, 0x0C),
                kw: Color::Rgb(0xE8, 0xDC, 0xC2),
                ty: Color::Rgb(0x8F, 0xB0, 0x7E),
                str_col: Color::Rgb(0xC9, 0xAE, 0x7E),
                num: Color::Rgb(0xD9, 0xA4, 0x5A),
                comment: Color::Rgb(0x6A, 0x5B, 0x48),
                ok: Color::Rgb(0x8F, 0xB0, 0x7E),
                err: Color::Rgb(0xC9, 0x7E, 0x6A),
                warn: Color::Rgb(0xD9, 0xA4, 0x5A),
                muted: Color::Rgb(0x9C, 0x8C, 0x74),
                text: Color::Rgb(0xE3, 0xD9, 0xC6),
                user: Color::Rgb(0xE3, 0xD9, 0xC6),
            },
            Self::Slate => Theme {
                skin: self,
                bg: Color::Rgb(0x0B, 0x0E, 0x12),
                border: Color::Rgb(0x3E, 0x4E, 0x60),
                title: Color::Rgb(0x7F, 0xA6, 0xC9),
                dim: Color::Rgb(0x5A, 0x66, 0x72),
                hot: Color::Rgb(0xE8, 0xF1, 0xFA),
                label: Color::Rgb(0x7F, 0xA6, 0xC9),
                gold: Color::Rgb(0xC9, 0xB3, 0x7F),
                response: Color::Rgb(0xB8, 0xD4, 0xEC),
                session_label: Color::Rgb(0x9C, 0xC3, 0xE5),
                session_border: Color::Rgb(0x24, 0x30, 0x3E),
                accent: Color::Rgb(0x9C, 0xC3, 0xE5),
                accent_alt: Color::Rgb(0x7F, 0xA6, 0xC9),
                heading: Color::Rgb(0x7F, 0xA6, 0xC9),
                bar_bg: Color::Rgb(0x0B, 0x0E, 0x12),
                bar_fg: Color::Rgb(0xD8, 0xDE, 0xE6),
                code_fg: Color::Rgb(0xD8, 0xDE, 0xE6),
                code_bg: Color::Rgb(0x14, 0x1A, 0x22),
                kw: Color::Rgb(0x9C, 0xC3, 0xE5),
                ty: Color::Rgb(0x7F, 0xBF, 0x8F),
                str_col: Color::Rgb(0xC9, 0xB3, 0x7F),
                num: Color::Rgb(0xD9, 0xA6, 0x5A),
                comment: Color::Rgb(0x5A, 0x66, 0x72),
                ok: Color::Rgb(0x7F, 0xBF, 0x8F),
                err: Color::Rgb(0xC9, 0x7A, 0x7A),
                warn: Color::Rgb(0xD9, 0xA6, 0x5A),
                muted: Color::Rgb(0x8A, 0x94, 0xA0),
                text: Color::Rgb(0xD8, 0xDE, 0xE6),
                user: Color::Rgb(0xD8, 0xDE, 0xE6),
            },
            Self::Amber => Theme {
                skin: self,
                bg: Color::Rgb(0x0C, 0x08, 0x00),
                border: Color::Rgb(0x7A, 0x5A, 0x1E),
                title: Color::Rgb(0xE8, 0xA3, 0x3D),
                dim: Color::Rgb(0x7A, 0x62, 0x38),
                hot: Color::Rgb(0xFF, 0xE3, 0xB0),
                label: Color::Rgb(0xE8, 0xA3, 0x3D),
                gold: Color::Rgb(0xFF, 0xD0, 0x8A),
                response: Color::Rgb(0xFF, 0xD0, 0x8A),
                session_label: Color::Rgb(0xFF, 0xB8, 0x4D),
                session_border: Color::Rgb(0x3A, 0x2A, 0x0C),
                accent: Color::Rgb(0xFF, 0xB8, 0x4D),
                accent_alt: Color::Rgb(0xE8, 0xA3, 0x3D),
                heading: Color::Rgb(0xE8, 0xA3, 0x3D),
                bar_bg: Color::Rgb(0x0C, 0x08, 0x00),
                bar_fg: Color::Rgb(0xEF, 0xD9, 0xB8),
                code_fg: Color::Rgb(0xEF, 0xD9, 0xB8),
                code_bg: Color::Rgb(0x1A, 0x12, 0x04),
                kw: Color::Rgb(0xFF, 0xB8, 0x4D),
                ty: Color::Rgb(0xBF, 0xC9, 0x7A),
                str_col: Color::Rgb(0xFF, 0xD0, 0x8A),
                num: Color::Rgb(0xFF, 0x9A, 0x3D),
                comment: Color::Rgb(0x7A, 0x62, 0x38),
                ok: Color::Rgb(0xBF, 0xC9, 0x7A),
                err: Color::Rgb(0xE8, 0x6A, 0x4D),
                warn: Color::Rgb(0xFF, 0x9A, 0x3D),
                muted: Color::Rgb(0xA8, 0x8C, 0x5C),
                text: Color::Rgb(0xEF, 0xD9, 0xB8),
                user: Color::Rgb(0xEF, 0xD9, 0xB8),
            },
            Self::Mint => Theme {
                skin: self,
                bg: Color::Rgb(0x07, 0x0B, 0x08),
                border: Color::Rgb(0x2E, 0x5A, 0x3E),
                title: Color::Rgb(0x6F, 0xCF, 0x97),
                dim: Color::Rgb(0x4E, 0x62, 0x56),
                hot: Color::Rgb(0xC8, 0xF5, 0xDC),
                label: Color::Rgb(0x6F, 0xCF, 0x97),
                gold: Color::Rgb(0xC9, 0xC9, 0x8A),
                response: Color::Rgb(0xA8, 0xEF, 0xC6),
                session_label: Color::Rgb(0x8F, 0xE6, 0xB4),
                session_border: Color::Rgb(0x1A, 0x33, 0x24),
                accent: Color::Rgb(0x8F, 0xE6, 0xB4),
                accent_alt: Color::Rgb(0x6F, 0xCF, 0x97),
                heading: Color::Rgb(0x6F, 0xCF, 0x97),
                bar_bg: Color::Rgb(0x07, 0x0B, 0x08),
                bar_fg: Color::Rgb(0xD6, 0xE4, 0xDA),
                code_fg: Color::Rgb(0xD6, 0xE4, 0xDA),
                code_bg: Color::Rgb(0x0E, 0x18, 0x12),
                kw: Color::Rgb(0x8F, 0xE6, 0xB4),
                ty: Color::Rgb(0x7F, 0xC9, 0xE6),
                str_col: Color::Rgb(0xC9, 0xC9, 0x8A),
                num: Color::Rgb(0xD9, 0xC9, 0x6A),
                comment: Color::Rgb(0x4E, 0x62, 0x56),
                ok: Color::Rgb(0x8F, 0xE6, 0xB4),
                err: Color::Rgb(0xE0, 0x8A, 0x7A),
                warn: Color::Rgb(0xD9, 0xC9, 0x6A),
                muted: Color::Rgb(0x86, 0xA0, 0x92),
                text: Color::Rgb(0xD6, 0xE4, 0xDA),
                user: Color::Rgb(0xD6, 0xE4, 0xDA),
            },
            Self::Graphite => Theme {
                skin: self,
                bg: Color::Rgb(0x0A, 0x0A, 0x0A),
                border: Color::Rgb(0x4A, 0x4A, 0x4A),
                title: Color::Rgb(0xCF, 0xCF, 0xCF),
                dim: Color::Rgb(0x5C, 0x5C, 0x5C),
                hot: Color::Rgb(0xFF, 0xFF, 0xFF),
                label: Color::Rgb(0xB8, 0xB8, 0xB8),
                gold: Color::Rgb(0xB8, 0xB8, 0xB8),
                response: Color::Rgb(0xE4, 0xE4, 0xE4),
                session_label: Color::Rgb(0xF0, 0xF0, 0xF0),
                session_border: Color::Rgb(0x2A, 0x2A, 0x2A),
                accent: Color::Rgb(0xF0, 0xF0, 0xF0),
                accent_alt: Color::Rgb(0xCF, 0xCF, 0xCF),
                heading: Color::Rgb(0xCF, 0xCF, 0xCF),
                bar_bg: Color::Rgb(0x0A, 0x0A, 0x0A),
                bar_fg: Color::Rgb(0xD4, 0xD4, 0xD4),
                code_fg: Color::Rgb(0xD4, 0xD4, 0xD4),
                code_bg: Color::Rgb(0x16, 0x16, 0x16),
                kw: Color::Rgb(0xF0, 0xF0, 0xF0),
                ty: Color::Rgb(0xCF, 0xCF, 0xCF),
                str_col: Color::Rgb(0xB8, 0xB8, 0xB8),
                num: Color::Rgb(0xA8, 0xA8, 0xA8),
                comment: Color::Rgb(0x5C, 0x5C, 0x5C),
                ok: Color::Rgb(0xE8, 0xE8, 0xE8),
                err: Color::Rgb(0xFF, 0xFF, 0xFF),
                warn: Color::Rgb(0xA8, 0xA8, 0xA8),
                muted: Color::Rgb(0x8C, 0x8C, 0x8C),
                text: Color::Rgb(0xD4, 0xD4, 0xD4),
                user: Color::Rgb(0xD4, 0xD4, 0xD4),
            },
            Self::Paper => Theme {
                skin: self,
                bg: Color::Rgb(0xEF, 0xEA, 0xE0),
                border: Color::Rgb(0x8A, 0x82, 0x72),
                title: Color::Rgb(0x4A, 0x42, 0x38),
                dim: Color::Rgb(0x8A, 0x82, 0x72),
                hot: Color::Rgb(0x1A, 0x17, 0x12),
                label: Color::Rgb(0x4A, 0x42, 0x38),
                gold: Color::Rgb(0x7A, 0x62, 0x32),
                response: Color::Rgb(0x3A, 0x34, 0x2C),
                session_label: Color::Rgb(0x2E, 0x5A, 0x7A),
                session_border: Color::Rgb(0xB8, 0xB0, 0xA0),
                accent: Color::Rgb(0x2E, 0x5A, 0x7A),
                accent_alt: Color::Rgb(0x4A, 0x42, 0x38),
                heading: Color::Rgb(0x4A, 0x42, 0x38),
                bar_bg: Color::Rgb(0xEF, 0xEA, 0xE0),
                bar_fg: Color::Rgb(0x2A, 0x26, 0x22),
                code_fg: Color::Rgb(0x2A, 0x26, 0x22),
                code_bg: Color::Rgb(0xE4, 0xDD, 0xD0),
                kw: Color::Rgb(0x2E, 0x5A, 0x7A),
                ty: Color::Rgb(0x3A, 0x6A, 0x42),
                str_col: Color::Rgb(0x7A, 0x62, 0x32),
                num: Color::Rgb(0x8A, 0x5A, 0x2A),
                comment: Color::Rgb(0x8A, 0x82, 0x72),
                ok: Color::Rgb(0x3A, 0x6A, 0x42),
                err: Color::Rgb(0x8A, 0x3A, 0x32),
                warn: Color::Rgb(0x8A, 0x5A, 0x2A),
                muted: Color::Rgb(0x5C, 0x56, 0x4C),
                text: Color::Rgb(0x2A, 0x26, 0x22),
                user: Color::Rgb(0x2A, 0x26, 0x22),
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub skin: Skin,
    pub bg: Color,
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

pub fn lerp_rgb(a: Color, b: Color, t: f32) -> Color {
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
    Slash,  // rust, cpp, c, js, ts, go
    Hash,   // python, sh, bash, ps1
    Config, // yaml, yml, toml
    Json,
    Sql,
    Markup, // html, xml, svg, css, scss
    Diff,   // diff, patch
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
        "go" | "golang" => (
            Lang::Slash,
            &[
                "func", "package", "import", "type", "struct", "interface", "map", "chan", "go",
                "defer", "select", "case", "default", "switch", "if", "else", "for", "range",
                "return", "var", "const", "nil", "true", "false", "make", "len", "append", "err",
            ],
        ),
        "yaml" | "yml" | "toml" => (Lang::Config, &["true", "false", "null"]),
        "json" | "jsonc" => (Lang::Json, &["true", "false", "null"]),
        "sql" | "postgres" | "postgresql" | "sqlite" | "mysql" => (
            Lang::Sql,
            &[
                "select", "from", "where", "insert", "into", "values", "update", "set", "delete",
                "create", "table", "drop", "alter", "index", "join", "left", "right", "inner",
                "outer", "on", "group", "by", "order", "limit", "offset", "as", "and", "or", "not",
                "null", "is", "in", "like", "distinct", "having", "union", "with", "case", "when",
                "then", "else", "end", "primary", "key", "foreign", "references", "true", "false",
            ],
        ),
        "html" | "xml" | "svg" | "css" | "scss" => (Lang::Markup, &[]),
        "diff" | "patch" => (Lang::Diff, &[]),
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

    if matches!(kind, Lang::Diff) {
        let st = if line.starts_with("@@") {
            Style::default()
                .fg(theme.accent)
                .bg(theme.code_bg)
                .add_modifier(Modifier::BOLD)
        } else if line.starts_with("+++") || line.starts_with("---") {
            Style::default()
                .fg(theme.muted)
                .bg(theme.code_bg)
                .add_modifier(Modifier::BOLD)
        } else if line.starts_with('+') {
            Style::default().fg(theme.ok).bg(theme.code_bg)
        } else if line.starts_with('-') {
            Style::default().fg(theme.err).bg(theme.code_bg)
        } else {
            base
        };
        return vec![Span::styled(line.to_owned(), st)];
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
    let mut saw_config_key = false;

    while i < bytes.len() {
        // Line comments
        if (matches!(kind, Lang::Slash) && line[i..].starts_with("//"))
            || (matches!(kind, Lang::Hash | Lang::Config) && bytes[i] == b'#')
            || (matches!(kind, Lang::Sql) && line[i..].starts_with("--"))
        {
            spans.push(Span::styled(line[i..].to_owned(), comment_st));
            break;
        }

        // HTML/XML tag names (`<tag` / `</tag`)
        if matches!(kind, Lang::Markup) && bytes[i] == b'<' {
            let start = i;
            i += 1;
            if i < bytes.len() && bytes[i] == b'/' {
                i += 1;
            }
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
            {
                i += 1;
            }
            spans.push(Span::styled(line[start..i].to_owned(), kw_st));
            continue;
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

        // Identifiers / keywords / keys / capitalized types
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
            {
                i += 1;
            }
            let word = &line[start..i];
            let next_non_ws = line[i..].trim_start().as_bytes().first().copied();
            let is_config_key = matches!(kind, Lang::Config)
                && !saw_config_key
                && matches!(next_non_ws, Some(b':') | Some(b'='));
            if is_config_key {
                saw_config_key = true;
            }
            let is_kw = if matches!(kind, Lang::Sql) {
                let lower = word.to_ascii_lowercase();
                keywords.contains(&lower.as_str())
            } else {
                keywords.contains(&word)
            };
            let st = if is_kw {
                kw_st
            } else if is_config_key
                || (matches!(kind, Lang::Markup)
                    && matches!(next_non_ws, Some(b'=') | Some(b':')))
                || (!matches!(kind, Lang::Json | Lang::Config | Lang::Sql)
                    && word.len() > 1
                    && word.as_bytes()[0].is_ascii_uppercase())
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

fn wrap_cell_text(text: &str, max_w: usize) -> Vec<String> {
    let limit = max_w.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;

    for word in text.split_whitespace() {
        let word_w = UnicodeWidthStr::width(word);
        if word_w <= limit {
            if cur.is_empty() {
                cur.push_str(word);
                cur_w = word_w;
            } else if cur_w + 1 + word_w <= limit {
                cur.push(' ');
                cur.push_str(word);
                cur_w += 1 + word_w;
            } else {
                lines.push(std::mem::take(&mut cur));
                cur.push_str(word);
                cur_w = word_w;
            }
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        for ch in word.chars() {
            let cw = UnicodeWidthStr::width(ch.encode_utf8(&mut [0u8; 4]));
            if !cur.is_empty() && cur_w + cw > limit {
                lines.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            cur.push(ch);
            cur_w += cw;
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Convert Markdown text into styled terminal lines plus `(header_line_idx, raw_code)` metadata
/// for each fenced code block so callers can attach clickable copy badges.
#[cfg(test)]
pub fn render_markdown_with_blocks(
    md: &str,
    theme: &Theme,
) -> (Vec<Line<'static>>, Vec<(usize, String)>) {
    render_markdown_with_blocks_width(md, theme, usize::MAX)
}

/// Same as [`render_markdown_with_blocks`], but shrinks and wraps Markdown tables so every
/// emitted table row fits within `max_width` display columns.
pub fn render_markdown_with_blocks_width(
    md: &str,
    theme: &Theme,
    max_width: usize,
) -> (Vec<Line<'static>>, Vec<(usize, String)>) {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);

    let parser = Parser::new_ext(md, opts);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut code_blocks: Vec<(usize, String)> = Vec::new();
    let mut active_block: Option<(usize, String)> = None;

    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    let mut in_heading: Option<HeadingLevel> = None;
    let mut code_lang: Option<String> = None;
    let mut blockquote_depth = 0usize;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut pending_item_prefix: Option<String> = None;
    let mut in_table = false;
    let mut in_table_head = false;
    let mut in_table_cell = false;
    let mut table_head: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell = String::new();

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
                    let hdr_idx = out.len();
                    active_block = Some((hdr_idx, String::new()));
                    code_lang = Some(lang);
                    out.push(Line::from(Span::styled(
                        header,
                        Style::default().fg(theme.accent_alt),
                    )));
                }
                Tag::Link { .. } => {}
                Tag::Table(_) => {
                    if !cur.is_empty() {
                        flush_line(&mut cur, &mut out, blockquote_depth, &mut pending_item_prefix);
                    }
                    in_table = true;
                    table_head.clear();
                    table_rows.clear();
                }
                Tag::TableHead => {
                    in_table_head = true;
                    cur_row.clear();
                }
                Tag::TableRow => {
                    cur_row.clear();
                }
                Tag::TableCell => {
                    in_table_cell = true;
                    cur_cell.clear();
                }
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
                    if let Some((hdr_idx, raw)) = active_block.take() {
                        code_blocks.push((hdr_idx, raw.trim_end_matches(['\r', '\n']).to_owned()));
                    }
                    code_lang = None;
                    out.push(Line::from(Span::styled(
                        "└─────────────────────────────",
                        Style::default().fg(theme.accent_alt),
                    )));
                    out.push(Line::raw(""));
                }
                TagEnd::TableCell => {
                    in_table_cell = false;
                    cur_row.push(cur_cell.trim().to_owned());
                    cur_cell.clear();
                }
                TagEnd::TableHead => {
                    in_table_head = false;
                    table_head = std::mem::take(&mut cur_row);
                }
                TagEnd::TableRow => {
                    if !in_table_head && !cur_row.is_empty() {
                        table_rows.push(std::mem::take(&mut cur_row));
                    }
                }
                TagEnd::Table => {
                    in_table = false;
                    let cols = std::iter::once(table_head.len())
                        .chain(table_rows.iter().map(Vec::len))
                        .max()
                        .unwrap_or(0);
                    if cols > 0 {
                        let mut widths = vec![1usize; cols];
                        for (i, h) in table_head.iter().enumerate() {
                            widths[i] = widths[i].max(UnicodeWidthStr::width(h.as_str()));
                        }
                        for r in &table_rows {
                            for (i, c) in r.iter().enumerate() {
                                widths[i] = widths[i].max(UnicodeWidthStr::width(c.as_str()));
                            }
                        }
                        let overhead = 3 * cols + 1;
                        if max_width < usize::MAX
                            && widths.iter().sum::<usize>() + overhead > max_width
                        {
                            let budget = max_width.saturating_sub(overhead).max(cols);
                            while widths.iter().sum::<usize>() > budget {
                                let target = widths
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, w)| **w > 3)
                                    .max_by_key(|(_, w)| **w)
                                    .or_else(|| {
                                        widths
                                            .iter()
                                            .enumerate()
                                            .filter(|(_, w)| **w > 1)
                                            .max_by_key(|(_, w)| **w)
                                    })
                                    .map(|(i, _)| i);
                                let Some(idx) = target else {
                                    break;
                                };
                                widths[idx] -= 1;
                            }
                        }
                        let border_st = Style::default().fg(theme.border);
                        let make_rule = |l: &str, m: &str, r: &str| {
                            let segs: Vec<String> =
                                widths.iter().map(|w| "─".repeat(w + 2)).collect();
                            Line::from(Span::styled(format!("{l}{}{r}", segs.join(m)), border_st))
                        };
                        let make_data_rows = |cells: &[String], cell_st: Style| {
                            let wrapped: Vec<Vec<String>> = widths
                                .iter()
                                .enumerate()
                                .map(|(i, w)| {
                                    let txt = cells.get(i).map(String::as_str).unwrap_or("");
                                    wrap_cell_text(txt, *w)
                                })
                                .collect();
                            let row_h = wrapped.iter().map(Vec::len).max().unwrap_or(1);
                            let mut rows_out = Vec::with_capacity(row_h);
                            for sub_idx in 0..row_h {
                                let mut spans = vec![Span::styled("│", border_st)];
                                for (i, w) in widths.iter().enumerate() {
                                    let txt = wrapped[i]
                                        .get(sub_idx)
                                        .map(String::as_str)
                                        .unwrap_or("");
                                    let pad = w.saturating_sub(UnicodeWidthStr::width(txt));
                                    spans.push(Span::raw(" "));
                                    spans.push(Span::styled(txt.to_owned(), cell_st));
                                    if pad > 0 {
                                        spans.push(Span::raw(" ".repeat(pad)));
                                    }
                                    spans.push(Span::raw(" "));
                                    spans.push(Span::styled("│", border_st));
                                }
                                rows_out.push(Line::from(spans));
                            }
                            rows_out
                        };
                        out.push(make_rule("┌", "┬", "┐"));
                        if !table_head.is_empty() {
                            out.extend(make_data_rows(
                                &table_head,
                                Style::default()
                                    .fg(theme.accent)
                                    .add_modifier(Modifier::BOLD),
                            ));
                            out.push(make_rule("├", "┼", "┤"));
                        }
                        for r in &table_rows {
                            out.extend(make_data_rows(r, Style::default().fg(theme.text)));
                        }
                        out.push(make_rule("└", "┴", "┘"));
                        out.push(Line::raw(""));
                    }
                    table_head.clear();
                    table_rows.clear();
                }
                _ => {}
            },
            Event::Text(text) => {
                if in_table && in_table_cell {
                    cur_cell.push_str(&text);
                } else if let Some(ref lang) = code_lang {
                    if let Some((_, ref mut raw)) = active_block {
                        raw.push_str(&text);
                    }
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
                if in_table && in_table_cell {
                    cur_cell.push_str(&code);
                } else {
                    cur.push(Span::styled(
                        format!(" {code} "),
                        Style::default().fg(theme.ty).bg(theme.code_bg),
                    ));
                }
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
    (out, code_blocks)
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
        let (lines, blocks) = render_markdown_with_blocks(md, &Skin::Neural.theme());
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].1, "fn main() {}");
        let plain: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(plain[blocks[0].0].starts_with("┌─── rust"));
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
        assert_eq!(Skin::parse("sable"), Some(Skin::Sable));
        assert_eq!(Skin::parse("slate"), Some(Skin::Slate));
        assert_eq!(Skin::parse("amber"), Some(Skin::Amber));
        assert_eq!(Skin::parse("ember"), Some(Skin::Amber));
        assert_eq!(Skin::parse("mint"), Some(Skin::Mint));
        assert_eq!(Skin::parse("matrix"), Some(Skin::Mint));
        assert_eq!(Skin::parse("graphite"), Some(Skin::Graphite));
        assert_eq!(Skin::parse("mono"), Some(Skin::Graphite));
        assert_eq!(Skin::parse("paper"), Some(Skin::Paper));
        assert_eq!(Skin::parse("unknown"), None);
        assert_eq!(Skin::Neural.next(), Skin::Sable);
        assert_eq!(Skin::Sable.next(), Skin::Slate);
        assert_eq!(Skin::Slate.next(), Skin::Amber);
        assert_eq!(Skin::Amber.next(), Skin::Mint);
        assert_eq!(Skin::Mint.next(), Skin::Graphite);
        assert_eq!(Skin::Graphite.next(), Skin::Paper);
        assert_eq!(Skin::Paper.next(), Skin::Neural);
        assert_eq!(Skin::Neural.prev(), Skin::Paper);
        assert_eq!(Skin::Paper.prev(), Skin::Graphite);
        assert_eq!(Skin::Neural.theme().bg, Color::Reset);
        assert_eq!(Skin::Paper.theme().bg, Color::Rgb(0xEF, 0xEA, 0xE0));
    }

    #[test]
    fn renders_aligned_markdown_tables() {
        let md = "| Tool | Status |\n|---|---|\n| llm | ok |\n| desktopd | READY |\n";
        let (lines, _) = render_markdown_with_blocks(md, &Skin::Neural.theme());
        let plain: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(plain.iter().any(|l| l.starts_with('┌') && l.contains('┬') && l.ends_with('┐')));
        assert!(plain.iter().any(|l| l.contains("│ Tool") && l.contains("Status │")));
        assert!(plain.iter().any(|l| l.starts_with('├') && l.contains('┼') && l.ends_with('┤')));
        assert!(plain.iter().any(|l| l.contains("│ desktopd │ READY")));
        assert!(plain.iter().any(|l| l.starts_with('└') && l.contains('┴') && l.ends_with('┘')));
    }

    #[test]
    fn markdown_table_wraps_cleanly_within_narrow_width() {
        let md = "| Field | Last time (#74592) | This run |\n|---|---|---|\n| status | completed after retry | completed |\n| result | PASS immediately EXIT=0 zero diagnostics | PASS immediately |\n| friction | npx missing from batch PATH recovered via bash -lc | none |\n";
        let (lines, _) = render_markdown_with_blocks_width(md, &Skin::Neural.theme(), 48);
        let plain: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(plain.iter().any(|l| l.starts_with('┌') && l.ends_with('┐')));
        assert!(plain.iter().any(|l| l.starts_with('└') && l.ends_with('┘')));
        for line in &plain {
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= 48,
                "table line exceeded width 48: width={} line={line:?}",
                UnicodeWidthStr::width(line.as_str())
            );
            if line.starts_with('│') {
                assert!(line.ends_with('│'), "broken right border: {line:?}");
            }
        }
    }

    #[test]
    fn highlights_go_sql_yaml_and_diff_grammars() {
        let th = Skin::Neural.theme();

        let go_spans = highlight_code_line("go", "func main() { return nil }", &th);
        assert!(go_spans.iter().any(|s| s.content == "func" && s.style.fg == Some(th.kw)));
        assert!(go_spans.iter().any(|s| s.content == "nil" && s.style.fg == Some(th.kw)));

        let sql_spans = highlight_code_line("sql", "SELECT id FROM users -- note", &th);
        assert!(sql_spans.iter().any(|s| s.content == "SELECT" && s.style.fg == Some(th.kw)));
        assert!(sql_spans.iter().any(|s| s.content == "-- note" && s.style.fg == Some(th.comment)));

        let yaml_spans = highlight_code_line("yaml", "model_name: true # ok", &th);
        assert!(yaml_spans.iter().any(|s| s.content == "model_name" && s.style.fg == Some(th.ty)));
        assert!(yaml_spans.iter().any(|s| s.content == "true" && s.style.fg == Some(th.kw)));

        let diff_add = highlight_code_line("diff", "+added line", &th);
        assert_eq!(diff_add[0].style.fg, Some(th.ok));
        let diff_del = highlight_code_line("diff", "-removed line", &th);
        assert_eq!(diff_del[0].style.fg, Some(th.err));
        let diff_hunk = highlight_code_line("diff", "@@ -1,2 +1,2 @@", &th);
        assert_eq!(diff_hunk[0].style.fg, Some(th.accent));
    }
}
