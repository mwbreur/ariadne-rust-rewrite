//! `TapeWindow`: one agent's transcript plus direct, in-place collapse when the
//! server refuses the prompt for its context window (ported from
//! `dd::agent::TapeWindow`, `ITERFORM/Ariadne@23b7bf6`).

use ariadne_core::Message;

const COLLAPSE_MARKER: &str =
    " — the tape window was adjusted directly; the steps above collapsed.";

fn is_collapse_note(m: &Message) -> bool {
    m.role == "user" && m.content.contains(COLLAPSE_MARKER)
}

fn parse_pos_after(text: &str, key: &str) -> Option<i64> {
    let idx = text.find(key)?;
    let rest = &text[idx + key.len()..];
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    rest[..digits_len].parse::<i64>().ok()
}

/// Parse server window-refusal messages.
///
/// Recognizes three shapes:
/// - limbo K/V pool: `"the prompt needs N positions ... k/v pool holds M"`
/// - limbo window: `"the prompt has N tokens, the context holds M"`
/// - provider: `"exceeds the context window ... prompt (N ...) ... in the context (M)"`
pub fn parse_window_refusal(what: &str) -> Option<(i64, i64)> {
    let t = what.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }

    if t.contains("the prompt needs ") && t.contains("positions") && t.contains("holds ") {
        let p = parse_pos_after(&t, "the prompt needs ")?;
        let w = parse_pos_after(&t, "k/v pool holds ").or_else(|| parse_pos_after(&t, "holds "))?;
        if p > 0 && w > 0 {
            return Some((p, w));
        }
    }

    if let (Some(p), Some(w)) = (
        parse_pos_after(&t, "the prompt has "),
        parse_pos_after(&t, "context holds "),
    ) && p > 0
        && w > 0
    {
        return Some((p, w));
    }

    if t.contains("exceeds the context window")
        || t.contains("maximum context length")
        || t.contains("too long")
        || t.contains("too large")
        || (t.contains("context window") && t.contains("token"))
    {
        let p = parse_pos_after(&t, "prompt (")
            .or_else(|| parse_pos_after(&t, "request ("))
            .or_else(|| parse_pos_after(&t, "prompt is "))?;
        let w = parse_pos_after(&t, "in the context (")
            .or_else(|| parse_pos_after(&t, "context size ("))
            .or_else(|| parse_pos_after(&t, "context is "))?;
        if p >= 0 && w > 0 {
            return Some((p, w));
        }
    }

    None
}

/// Owns a transcript and collapses older non-user steps directly when a
/// server window refusal is hit (ported from `dd::agent::TapeWindow`).
#[derive(Debug, Clone)]
pub struct TapeWindow {
    items: Vec<Message>,
    prompt_seen: i64,
    window: i64,
    epoch: u64,
    watermark_pct: u8,
}

impl Default for TapeWindow {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            prompt_seen: 0,
            window: 0,
            epoch: 0,
            watermark_pct: 85,
        }
    }
}

impl TapeWindow {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn set_watermark_pct(&mut self, pct: u8) {
        self.watermark_pct = pct.clamp(50, 98);
    }

    pub fn watermark_pct(&self) -> u8 {
        self.watermark_pct
    }

    pub fn set_window(&mut self, w: i64) {
        self.window = w.max(0);
    }

    pub fn push(&mut self, m: Message) {
        self.items.push(m);
    }

    /// Drop everything except the leading system message (new conversation).
    /// The learned server window is kept: the server did not change.
    pub fn reset_to_head(&mut self) {
        let keep = usize::from(self.items.first().is_some_and(|m| m.role == "system"));
        self.items.truncate(keep);
        self.prompt_seen = 0;
        self.epoch += 1;
    }

    /// Replace the full transcript (used when resuming a saved session).
    pub fn replace(&mut self, items: Vec<Message>) {
        self.items = items;
        self.prompt_seen = 0;
        self.epoch += 1;
    }

    pub fn payload(&self) -> &[Message] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn window(&self) -> i64 {
        self.window
    }

    pub fn prompt_seen(&self) -> i64 {
        self.prompt_seen
    }

    pub fn on_refusal(&mut self, what: &str) -> bool {
        let Some((p, w)) = parse_window_refusal(what) else {
            return false;
        };
        self.prompt_seen = p;
        self.window = w;
        true
    }

    pub fn estimate(&self) -> i64 {
        let mut n = 0i64;
        for m in &self.items {
            let reasoning_len = m.reasoning.as_ref().map_or(0, String::len);
            n += ((m.content.len() + reasoning_len) / 4) as i64 + 4;
            for tc in &m.tool_calls {
                n += ((tc.name.len() + tc.arguments.len()) / 4) as i64 + 8;
            }
            n += (m.images.len() as i64) * 256;
        }
        n
    }

    fn limit(&self) -> i64 {
        if self.window > 0 {
            ((self.window * self.watermark_pct as i64) / 100)
                .min((self.window - 1024).max(0))
        } else {
            0
        }
    }

    /// Collapse past non-user steps before the live tail into a single summary line.
    pub fn adjust(&mut self) -> bool {
        let n = self.items.len();
        if n < 3 {
            return false;
        }
        // Keep the last assistant/tool group (or final user message) as the live tail.
        let mut tail = n - 1;
        while tail > 1 && self.items[tail].role == "tool" {
            tail -= 1;
        }
        if tail <= 1 {
            return false;
        }

        let mut gone_names: Vec<String> = Vec::new();
        let mut steps = 0usize;
        let mut prior_steps = 0usize;

        for m in &self.items[1..tail] {
            if is_collapse_note(m) {
                if let Some(prev) = parse_pos_after(&m.content, "the session ran ")
                    .or_else(|| parse_pos_after(&m.content, "The session ran "))
                    && prev > 0
                {
                    prior_steps += prev as usize;
                }
                continue;
            }
            if m.role == "user" {
                continue;
            }
            if m.role == "assistant" {
                for tc in &m.tool_calls {
                    gone_names.push(tc.name.clone());
                }
            }
            steps += 1;
        }
        if steps == 0 {
            return false;
        }

        let total_steps = prior_steps + steps;
        let mut line = format!(
            "The session ran {total_steps} step{}",
            if total_steps == 1 { "" } else { "s" }
        );
        if !gone_names.is_empty() {
            line.push_str(" (tools: ");
            line.push_str(&gone_names.join(", "));
            line.push(')');
        }
        line.push_str(COLLAPSE_MARKER);

        let mut next = Vec::with_capacity(n - steps + 1);
        next.push(self.items[0].clone());
        next.push(Message::user(line));
        for m in &self.items[1..tail] {
            if m.role == "user" && !is_collapse_note(m) {
                next.push(m.clone());
            }
        }
        for m in &self.items[tail..n] {
            next.push(m.clone());
        }
        self.items = next;
        self.epoch += 1;
        true
    }

    pub fn keep_within(&mut self) -> bool {
        let lim = self.limit();
        if lim == 0 || self.estimate() <= lim {
            return false;
        }
        self.adjust()
    }

    /// Manually collapse older non-user steps regardless of server window limit.
    pub fn force_compact(&mut self) -> bool {
        self.adjust()
    }

    /// Rebase the conversation into a fresh prefix epoch, preserving the leading
    /// system message, an optional rebase summary/plan note, and the latest
    /// user+assistant exchange as the live tail.
    pub fn rebase(&mut self, note: Option<String>) -> (i64, i64, u64) {
        let before = self.estimate();
        let has_sys = self.items.first().is_some_and(|m| m.role == "system");
        let head = if has_sys {
            Some(self.items[0].clone())
        } else {
            None
        };
        let body_start = usize::from(has_sys);
        let body = &self.items[body_start..];

        // Find the last user message and keep it (and its trailing assistant reply if present).
        let tail_start = body
            .iter()
            .rposition(|m| m.role == "user" && !is_collapse_note(m))
            .unwrap_or(body.len());
        let tail: Vec<Message> = body[tail_start..]
            .iter()
            .filter(|m| m.role == "user" || (m.role == "assistant" && m.tool_calls.is_empty()))
            .cloned()
            .collect();
        let collapsed = tail_start;

        let mut next = Vec::with_capacity(tail.len() + 2);
        if let Some(sys) = head {
            next.push(sys);
        }
        let extra = note
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if collapsed > 0 || extra.is_some() {
            let mut summary = format!(
                "[rebased context] Collapsed {collapsed} earlier message{}.",
                if collapsed == 1 { "" } else { "s" }
            );
            if let Some(n) = extra {
                summary.push('\n');
                summary.push_str(&n);
            }
            next.push(Message::user(summary));
        }
        next.extend(tail);
        self.items = next;
        self.prompt_seen = 0;
        self.epoch += 1;
        (before, self.estimate(), self.epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ariadne_core::ToolCall;

    #[test]
    fn parses_all_refusal_shapes() {
        assert_eq!(
            parse_window_refusal(
                "the prompt needs 5888 positions, the K/V pool holds 4096 positions in all"
            ),
            Some((5888, 4096))
        );
        assert_eq!(
            parse_window_refusal("the prompt has 16384 tokens, the context holds 8192"),
            Some((16384, 8192))
        );
        assert_eq!(
            parse_window_refusal(
                "request exceeds the context window: prompt (9000 tokens) in the context (8192)"
            ),
            Some((9000, 8192))
        );
    }

    #[test]
    fn adjust_collapses_old_steps_and_preserves_head_and_tail() {
        let mut tw = TapeWindow::new();
        tw.push(Message::system("sys"));
        tw.push(Message::user("goal"));
        let mut a = Message::assistant("");
        a.tool_calls.push(ToolCall {
            id: "1".to_owned(),
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
        });
        tw.push(a);
        tw.push(Message::tool("1", "contents"));
        tw.push(Message::assistant("final"));

        assert!(tw.adjust());
        assert_eq!(tw.payload()[0].role, "system");
        assert!(tw.payload()[1].content.contains("The session ran 2 steps (tools: read_file)"));
        assert_eq!(tw.payload().last().unwrap().content, "final");
    }

    #[test]
    fn epoch_increments_on_collapse_and_watermark_limits_window() {
        let mut tw = TapeWindow::new();
        assert_eq!(tw.epoch(), 0);
        tw.push(Message::system("sys"));
        tw.push(Message::user("goal"));
        tw.push(Message::assistant("a1"));
        tw.push(Message::assistant("a2"));
        assert!(tw.adjust());
        assert_eq!(tw.epoch(), 1);
        tw.reset_to_head();
        assert_eq!(tw.epoch(), 2);

        tw.on_refusal("the prompt has 10000 tokens, the context holds 10000");
        tw.set_watermark_pct(75);
        assert_eq!(tw.limit(), 7500);
        tw.set_watermark_pct(95);
        assert_eq!(tw.limit(), 8976);
    }

    #[test]
    fn rebase_preserves_system_note_and_latest_exchange() {
        let mut tw = TapeWindow::new();
        tw.set_window(32_768);
        assert_eq!(tw.window(), 32_768);
        assert_eq!(tw.watermark_pct(), 85);

        tw.push(Message::system("sys"));
        tw.push(Message::user("old question 1 with lots of detail"));
        tw.push(Message::assistant("old answer 1 with lots of detail"));
        tw.push(Message::user("latest question"));
        tw.push(Message::assistant("latest answer"));

        let (before, after, epoch) = tw.rebase(Some("active plan: finish v1.2.0".to_owned()));
        assert_eq!(epoch, 1);
        assert!(before > 0 && after > 0);
        assert_eq!(tw.payload()[0].role, "system");
        assert!(tw.payload()[1].content.contains("[rebased context] Collapsed 2 earlier messages."));
        assert!(tw.payload()[1].content.contains("active plan: finish v1.2.0"));
        assert_eq!(tw.payload()[2].content, "latest question");
        assert_eq!(tw.payload()[3].content, "latest answer");
    }
}
