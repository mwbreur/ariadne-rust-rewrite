//! `TapeWindow`: one agent's transcript plus direct, in-place collapse when the
//! server refuses the prompt for its context window (ported from
//! `dd::agent::TapeWindow`, `ITERFORM/Ariadne@23b7bf6`).

use ariadne_core::Message;

const COLLAPSE_MARKER: &str =
    " — the tape window was adjusted directly; the steps above collapsed.";

/// Reasoning blocks smaller than this ride along instead of being spilled at an
/// epoch boundary (upstream `kReasoningSpillMin` in `dd/context/render.hpp`).
const REASONING_SPILL_MIN: usize = 1000;

/// Marker appended when an image payload is dropped at an epoch boundary.
const IMAGE_DROP_MARKER: &str = "\n(image payload dropped at epoch boundary: outside image_window)";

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
    /// Newest reasoning blocks kept whole at an epoch start (upstream `context.reasoning_window`).
    reasoning_window: usize,
    /// Newest image-bearing messages kept whole at an epoch start (< 0 keeps all;
    /// never dropped mid-epoch — upstream `context.image_window`, 68c3752).
    image_window: i64,
    /// Reasoning blocks dropped at the last epoch boundary, waiting to be soaked.
    trimmed_reasoning: Vec<String>,
}

impl Default for TapeWindow {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            prompt_seen: 0,
            window: 0,
            epoch: 0,
            watermark_pct: 85,
            reasoning_window: 3,
            image_window: 4,
            trimmed_reasoning: Vec::new(),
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

    /// Newest reasoning blocks kept whole at an epoch start; older ones are dropped
    /// (and surfaced through `drain_trimmed_reasoning` so the maze can soak them).
    pub fn set_reasoning_window(&mut self, n: usize) {
        self.reasoning_window = n;
    }

    /// Newest image-bearing messages kept whole at an epoch start; older payloads are
    /// dropped with a marker. `< 0` keeps all. Payloads are NEVER stripped mid-epoch:
    /// a sliding per-request dropper would mutate an earlier message on every new
    /// screenshot and reset the server's KV cache to 0% (upstream 68c3752).
    pub fn set_image_window(&mut self, n: i64) {
        self.image_window = n;
    }

    /// Take the reasoning blocks dropped at the last epoch boundary (for soaking).
    pub fn drain_trimmed_reasoning(&mut self) -> Vec<String> {
        std::mem::take(&mut self.trimmed_reasoning)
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
        self.apply_epoch_policies();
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
            // An image costs ~1024 vision tokens on the wire, not a token blip
            // (upstream `est_tokens` in dd/context/engine.cpp).
            n += (m.images.len() as i64) * 1024;
        }
        n
    }

    /// Epoch-boundary windowing, ported from upstream `Renderer::epoch()`
    /// (68c3752 + the f213e3e end state of the reasoning policy). Runs only when
    /// the tape rebases/collapses/resumes — never per request — so the append-only
    /// prefix inside an epoch stays byte-identical and the server's KV cache hits.
    fn apply_epoch_policies(&mut self) {
        // Reasoning past its window: dropped at the boundary; the newest
        // `reasoning_window` blocks stay whole and tiny blocks (< spill minimum)
        // ride along instead of paying for a spill handle.
        let mut fresh = 0usize;
        for i in (0..self.items.len()).rev() {
            let m = &mut self.items[i];
            if m.role != "assistant" || m.reasoning.as_deref().unwrap_or("").is_empty() || m.reasoning_cut {
                continue;
            }
            if fresh < self.reasoning_window {
                fresh += 1;
                continue;
            }
            if m.reasoning.as_ref().is_some_and(|r| r.len() < REASONING_SPILL_MIN) {
                continue;
            }
            if let Some(r) = m.reasoning.take() {
                self.trimmed_reasoning.push(r);
            }
            // Servers that remember prior thinking (limbo) receive an empty
            // reasoning_content instead of the block (upstream `reasoning_cut`).
            m.reasoning_cut = true;
        }
        // Images past their window: dropped ONLY at the epoch boundary.
        if self.image_window >= 0 {
            let mut kept = 0usize;
            for i in (0..self.items.len()).rev() {
                let m = &mut self.items[i];
                if m.images.is_empty() {
                    continue;
                }
                if kept < self.image_window as usize {
                    kept += 1;
                    continue;
                }
                m.images.clear();
                m.content.push_str(IMAGE_DROP_MARKER);
            }
        }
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
        self.apply_epoch_policies();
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
        self.apply_epoch_policies();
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

    fn assistant_with_reasoning(text: &str, reasoning: &str) -> Message {
        let mut m = Message::assistant(text);
        m.reasoning = Some(reasoning.to_owned());
        m
    }

    /// Upstream `Renderer::epoch()` reasoning policy (660c59a superseded by f213e3e):
    /// the newest `reasoning_window` blocks stay whole, older big ones are dropped
    /// with a cut marker and surfaced for soaking; tiny blocks ride along.
    #[test]
    fn epoch_boundary_drops_reasoning_beyond_window() {
        let mut tw = TapeWindow::new();
        let long = "r".repeat(REASONING_SPILL_MIN);
        let small = "s".repeat(REASONING_SPILL_MIN - 1);
        tw.replace(vec![
            Message::system("sys"),
            Message::user("goal"),
            assistant_with_reasoning("a1", &long),
            assistant_with_reasoning("a2", &long),
            assistant_with_reasoning("a3", &long),
            assistant_with_reasoning("a4", &small),
            assistant_with_reasoning("a5", &long),
        ]);
        // Newest three big blocks (a5, a3, a2... window counts from the tail: a5, a4(small,
        // still inside the window slot), a3) stay; a2 and a1 are beyond it.
        assert!(tw.payload()[6].reasoning.is_some());
        assert!(tw.payload()[5].reasoning.is_some());
        assert!(tw.payload()[4].reasoning.is_some());
        assert!(tw.payload()[3].reasoning.is_none() && tw.payload()[3].reasoning_cut);
        assert!(tw.payload()[2].reasoning.is_none() && tw.payload()[2].reasoning_cut);
        // The cut wire form tells thinking-remembering servers to forget the block.
        let wire = tw.payload()[2].to_wire_json();
        assert_eq!(wire["reasoning_content"].as_str(), Some(""));
        // Dropped blocks are handed out once, for soaking into the maze.
        let drained = tw.drain_trimmed_reasoning();
        assert_eq!(drained.len(), 2);
        assert!(drained.iter().all(|b| b.len() == REASONING_SPILL_MIN));
        assert!(tw.drain_trimmed_reasoning().is_empty());
    }

    /// Upstream 68c3752: image payloads are windowed ONLY at the epoch boundary —
    /// the newest `image_window` image-bearing messages stay whole, older ones keep
    /// their text plus a drop marker (the digest stays recoverable from tool text).
    #[test]
    fn epoch_boundary_windows_image_payloads() {
        let img = |d: &str| ariadne_core::ImageRef {
            digest: d.to_owned(),
            mime: "image/png".to_owned(),
            b64: format!("QUID{d}"),
        };
        let user_img = |d: &str| {
            let mut m = Message::user(format!("look at {d}"));
            m.images.push(img(d));
            m
        };
        let mut tw = TapeWindow::new();
        tw.replace(vec![
            Message::system("sys"),
            user_img("1"),
            user_img("2"),
            user_img("3"),
            user_img("4"),
            user_img("5"),
            user_img("6"),
        ]);
        // Default image_window = 4: the two oldest payloads are gone, newest four ride.
        assert!(tw.payload()[1].images.is_empty());
        assert!(tw.payload()[1].content.contains("image payload dropped at epoch boundary"));
        assert!(tw.payload()[2].images.is_empty());
        for i in 3..7 {
            assert_eq!(tw.payload()[i].images.len(), 1, "message {i} lost its image");
        }
    }

    /// The KV-prefix invariant (upstream 68c3752): within an epoch nothing mutates —
    /// a newly attached image never rewrites an earlier message on the wire.
    #[test]
    fn images_are_never_stripped_mid_epoch() {
        let mut tw = TapeWindow::new();
        let mut old = Message::user("old screenshot");
        old.images.push(ariadne_core::ImageRef {
            digest: "old".to_owned(),
            mime: "image/png".to_owned(),
            b64: "QUIDOLD".to_owned(),
        });
        tw.replace(vec![Message::system("sys"), old]);
        let before = tw.payload()[1].to_wire_json();
        // text part + image_url part riding together on the wire
        assert!(before["content"].as_array().is_some_and(|a| a.len() == 2));

        let mut fresh = Message::user("new screenshot");
        fresh.images.push(ariadne_core::ImageRef {
            digest: "new".to_owned(),
            mime: "image/png".to_owned(),
            b64: "QUIDNEW".to_owned(),
        });
        tw.push(fresh);
        // No epoch boundary crossed: the old message serializes byte-identically.
        assert_eq!(tw.payload()[1].to_wire_json(), before);
        // An image costs ~1024 vision tokens in the estimate, not a token blip:
        // an empty text message adds only the per-message overhead, an empty
        // image-bearing message adds that overhead plus one image's worth.
        let e0 = tw.estimate();
        tw.push(Message::user(""));
        assert_eq!(tw.estimate() - e0, 4);
        let mut img_msg = Message::user("");
        img_msg.images.push(ariadne_core::ImageRef {
            digest: "e".to_owned(),
            mime: "image/png".to_owned(),
            b64: String::new(),
        });
        let e1 = tw.estimate();
        tw.push(img_msg);
        assert_eq!(tw.estimate() - e1, 4 + 1024);
    }
}
