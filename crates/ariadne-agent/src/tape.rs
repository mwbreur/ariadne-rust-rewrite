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

/// Synthetic memory/router notes injected as `role == "user"` messages during
/// turns. They are background context, not operator prompts, so collapsing or
/// rebasing may drop them instead of pinning them forever.
fn is_injected_memory_note(m: &Message) -> bool {
    if m.role != "user" {
        return false;
    }
    let t = m.content.trim_start();
    t.starts_with("[System note: The following is recalled memory context")
        || t.starts_with("[Recalled between turns")
        || t.starts_with("[The memory's answer above")
}

/// Strip a leading `<memory-context>...</memory-context>` block (and any
/// whitespace after it) from a historical user message during collapse/rebase.
fn strip_memory_context_block(content: &str) -> String {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("<memory-context>") {
        return content.to_owned();
    }
    if let Some(end) = trimmed.find("</memory-context>") {
        let rest = &trimmed[end + "</memory-context>".len()..];
        return rest.trim_start().to_owned();
    }
    content.to_owned()
}

fn message_wire_chars(m: &Message) -> usize {
    let reasoning_len = m.reasoning.as_ref().map_or(0, String::len);
    let tc_len: usize = m
        .tool_calls
        .iter()
        .map(|tc| tc.name.len() + tc.arguments.len() + 24)
        .sum();
    m.content.len() + reasoning_len + tc_len + m.images.len() * 4096 + 16
}

/// Live context-tape telemetry snapshot surfaced to the TUI/caller during turns.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TapeSnapshot {
    pub tokens: i64,
    pub rebase_at: i64,
    pub high_at: i64,
    pub fast_layer: i64,
    pub window: i64,
    pub epoch: u64,
    pub msg_count: usize,
    pub rebases: u64,
    pub level: &'static str,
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
        || t.contains("exceeds the available context")
        || t.contains("available context size")
        || t.contains("maximum context length")
        || t.contains("too long")
        || t.contains("too large")
        || (t.contains("context window") && t.contains("token"))
    {
        let p = parse_pos_after(&t, "prompt (")
            .or_else(|| parse_pos_after(&t, "request ("))
            .or_else(|| parse_pos_after(&t, "prompt is "))?;
        let w = parse_pos_after(&t, "in the context (")
            .or_else(|| parse_pos_after(&t, "available context size ("))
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
    compression_configured: bool,
    fast_layer_tokens: i64,
    low_watermark: f64,
    high_watermark: f64,
    hard_watermark: f64,
    protect_last_n: usize,
    server_tokens: i64,
    pending_chars: usize,
    tool_schema_chars: usize,
    token_ratio: f64,
    rebases: u64,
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
            compression_configured: false,
            fast_layer_tokens: 0,
            low_watermark: 0.60,
            high_watermark: 0.80,
            hard_watermark: 0.90,
            protect_last_n: 0,
            server_tokens: 0,
            pending_chars: 0,
            tool_schema_chars: 0,
            token_ratio: 1.0,
            rebases: 0,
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

    /// Wire `config.yaml`'s `compression` watermarks and fast-layer budget
    /// (matching upstream `TapeEngine::fast_layer` / `rebase_at` / `high_at`).
    pub fn set_compression(
        &mut self,
        fast_layer_tokens: i64,
        low: f64,
        high: f64,
        hard: f64,
        protect_last_n: usize,
    ) {
        let low = low.clamp(0.10, 0.95);
        let high = high.clamp(low, 0.97);
        let hard = hard.clamp(high, 0.98);
        self.compression_configured = true;
        self.fast_layer_tokens = fast_layer_tokens.max(0);
        self.low_watermark = low;
        self.high_watermark = high;
        self.hard_watermark = hard;
        self.protect_last_n = protect_last_n;
        self.watermark_pct = (hard * 100.0).round().clamp(50.0, 98.0) as u8;
    }

    /// Upstream `TapeEngine::fast_layer()`: budget inside the server window,
    /// keeping a sixteenth free for the reply.
    pub fn fast_layer(&self) -> i64 {
        let mut f = if self.fast_layer_tokens > 0 {
            self.fast_layer_tokens
        } else {
            self.window
        };
        if f <= 0 {
            return 0;
        }
        if self.window > 0 {
            f = f.min(self.window - self.window / 16);
        }
        f
    }

    /// Token threshold at which proactive compaction/rebase triggers.
    pub fn rebase_at(&self) -> i64 {
        if self.compression_configured {
            let f = self.fast_layer();
            let mut lim = if f > 0 {
                ((f as f64) * self.hard_watermark) as i64
            } else if self.window > 0 {
                (self.window * self.watermark_pct as i64) / 100
            } else {
                0
            };
            if self.window > 0 && lim > 0 {
                lim = lim.min((self.window - 1024).max(0));
            }
            lim
        } else if self.window > 0 {
            ((self.window * self.watermark_pct as i64) / 100)
                .min((self.window - 1024).max(0))
        } else {
            0
        }
    }

    /// High watermark (prewarm / warning threshold).
    pub fn high_at(&self) -> i64 {
        if self.compression_configured && self.fast_layer() > 0 {
            ((self.fast_layer() as f64) * self.high_watermark) as i64
        } else {
            let at = self.rebase_at();
            if at > 0 {
                ((at as f64) * (self.high_watermark / self.hard_watermark.max(0.01))) as i64
            } else {
                0
            }
        }
    }

    /// Watermark level (`"ok"`, `"low"`, `"high"`, or `"hard"`) for current tracked tokens.
    pub fn level(&self) -> &'static str {
        let tokens = self.tracked_tokens();
        let f = self.fast_layer();
        if self.compression_configured && f > 0 {
            let fill = (tokens as f64) / (f as f64);
            if fill >= self.hard_watermark {
                return "hard";
            }
            if fill >= self.high_watermark {
                return "high";
            }
            if fill >= self.low_watermark {
                return "low";
            }
            return "ok";
        }
        let at = self.rebase_at();
        if at <= 0 {
            return "ok";
        }
        if tokens >= at {
            "hard"
        } else if tokens >= self.high_at() {
            "high"
        } else {
            "ok"
        }
    }

    /// Feed real server token counts after an LLM call (upstream `TapeEngine::on_call`).
    /// Calibrates `token_ratio` so pending tool outputs are estimated at the server's
    /// real density rather than a flat `chars / 4`.
    pub fn on_call(&mut self, prompt_tokens: u64, completion_tokens: u64, tool_schema_chars: usize) {
        self.tool_schema_chars = tool_schema_chars;
        if prompt_tokens > 0 {
            self.server_tokens = (prompt_tokens + completion_tokens) as i64;
            self.pending_chars = 0;
            let est = self.estimate() + (tool_schema_chars / 4) as i64;
            if est > 1000 {
                self.token_ratio = ((prompt_tokens as f64) / (est as f64)).clamp(0.8, 2.5);
            }
        }
    }

    /// Current best token count: last server total plus ratio-calibrated pending bytes,
    /// or ratio-calibrated `estimate() + tool_schema_chars/4` before the first call.
    pub fn tracked_tokens(&self) -> i64 {
        if self.server_tokens > 0 {
            self.server_tokens
                + ((self.pending_chars as f64) / 4.0 * self.token_ratio.max(1.0)) as i64
        } else {
            (((self.estimate() + (self.tool_schema_chars / 4) as i64) as f64)
                * self.token_ratio.max(1.0)) as i64
        }
    }

    /// Live snapshot for TUI/event telemetry.
    pub fn snapshot(&self) -> TapeSnapshot {
        TapeSnapshot {
            tokens: self.tracked_tokens(),
            rebase_at: self.rebase_at(),
            high_at: self.high_at(),
            fast_layer: self.fast_layer(),
            window: self.window,
            epoch: self.epoch,
            msg_count: self.items.len(),
            rebases: self.rebases,
            level: self.level(),
        }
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
        self.pending_chars += message_wire_chars(&m);
        self.items.push(m);
    }

    /// Drop everything except the leading system message (new conversation).
    /// The learned server window is kept: the server did not change.
    pub fn reset_to_head(&mut self) {
        let keep = usize::from(self.items.first().is_some_and(|m| m.role == "system"));
        self.items.truncate(keep);
        self.prompt_seen = 0;
        self.server_tokens = 0;
        self.pending_chars = 0;
        self.epoch += 1;
    }

    /// Replace the full transcript (used when resuming a saved session).
    pub fn replace(&mut self, items: Vec<Message>) {
        self.items = items;
        self.prompt_seen = 0;
        self.server_tokens = 0;
        self.pending_chars = 0;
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
        self.rebase_at()
    }

    /// Minimal live tail start index: keeps the trailing tool group intact (or the
    /// final message when it is not a tool result).
    fn minimal_tail_start(&self) -> usize {
        let n = self.items.len();
        if n <= 1 {
            return n;
        }
        let mut tail = n - 1;
        while tail > 1 && self.items[tail].role == "tool" {
            tail -= 1;
        }
        tail
    }

    /// Compute a protected tail keeping up to `protect_last_n` trailing messages,
    /// snapped backward so a `tool` message is never orphaned from its `assistant`
    /// `tool_calls` message.
    fn protected_tail_start(&self, protect_last_n: usize) -> usize {
        let n = self.items.len();
        let mut tail = n.saturating_sub(protect_last_n).max(1);
        while tail > 1 && self.items[tail].role == "tool" {
            tail -= 1;
        }
        tail
    }

    /// Collapse past non-user steps and injected memory notes before `tail`,
    /// stripping `<memory-context>...</memory-context>` blocks from kept user messages.
    fn adjust_with_tail_start(&mut self, tail: usize) -> bool {
        let n = self.items.len();
        if n < 3 || tail <= 1 {
            return false;
        }

        let mut gone_names: Vec<String> = Vec::new();
        let mut steps = 0usize;
        let mut prior_steps = 0usize;
        let mut stripped_any = false;
        let mut kept_users: Vec<Message> = Vec::new();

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
            if is_injected_memory_note(m) {
                steps += 1;
                continue;
            }
            if m.role == "user" {
                let cleaned = strip_memory_context_block(&m.content);
                if cleaned.len() < m.content.len() {
                    stripped_any = true;
                }
                if !cleaned.is_empty() || !m.images.is_empty() {
                    let mut kept = m.clone();
                    kept.content = cleaned;
                    kept_users.push(kept);
                } else {
                    steps += 1;
                }
                continue;
            }
            if m.role == "assistant" {
                for tc in &m.tool_calls {
                    gone_names.push(tc.name.clone());
                }
            }
            steps += 1;
        }
        if steps == 0 && !stripped_any {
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

        let mut next = Vec::with_capacity(kept_users.len() + (n - tail) + 2);
        next.push(self.items[0].clone());
        next.push(Message::user(line));
        next.extend(kept_users);
        for m in &self.items[tail..n] {
            next.push(m.clone());
        }
        self.items = next;
        self.server_tokens = 0;
        self.pending_chars = 0;
        self.epoch += 1;
        self.rebases += 1;
        self.apply_epoch_policies();
        true
    }

    /// Collapse past non-user steps and injected memory notes before the live tail
    /// into a single summary line.
    pub fn adjust(&mut self) -> bool {
        let tail = self.minimal_tail_start();
        self.adjust_with_tail_start(tail)
    }

    pub fn keep_within(&mut self) -> bool {
        let lim = self.limit();
        if lim == 0 || self.tracked_tokens() <= lim {
            return false;
        }
        let mut changed = false;
        if self.protect_last_n > 0 {
            let mut candidate = self.clone();
            let ptail = candidate.protected_tail_start(self.protect_last_n);
            if candidate.adjust_with_tail_start(ptail) && candidate.tracked_tokens() <= lim {
                *self = candidate;
                return true;
            }
        }
        if self.adjust() {
            changed = true;
        }
        if self.tracked_tokens() > lim && self.items.len() > 3 {
            self.rebase(None);
            changed = true;
        }
        changed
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

        // Find the last real user message (skipping collapse notes and synthetic
        // memory injections) and keep it (and its trailing assistant reply if present).
        let tail_start = body
            .iter()
            .rposition(|m| {
                m.role == "user" && !is_collapse_note(m) && !is_injected_memory_note(m)
            })
            .unwrap_or(body.len());
        let tail: Vec<Message> = body[tail_start..]
            .iter()
            .filter(|m| {
                (m.role == "user" && !is_injected_memory_note(m))
                    || (m.role == "assistant" && m.tool_calls.is_empty())
            })
            .map(|m| {
                if m.role == "user" {
                    let mut cloned = m.clone();
                    cloned.content = strip_memory_context_block(&cloned.content);
                    cloned
                } else {
                    m.clone()
                }
            })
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
        self.server_tokens = 0;
        self.pending_chars = 0;
        self.epoch += 1;
        self.rebases += 1;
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

    #[test]
    fn calibrated_on_call_tracks_server_tokens_and_triggers_keep_within() {
        let mut tw = TapeWindow::new();
        tw.set_window(102_400);
        tw.set_compression(128_000, 0.70, 0.88, 0.95, 0);
        // fast_layer = min(128_000, 102_400 - 102_400/16) = 96_000
        // rebase_at  = 96_000 * 0.95 = 91_200
        assert_eq!(tw.fast_layer(), 96_000);
        assert_eq!(tw.rebase_at(), 91_200);
        assert_eq!(tw.high_at(), 84_480);

        tw.push(Message::system("sys"));
        tw.push(Message::user("goal"));
        tw.push(Message::assistant("step 1 ".repeat(1000)));
        tw.push(Message::assistant("step 2 ".repeat(1000)));
        let naive = tw.estimate();
        assert!(naive < tw.rebase_at());

        // Real server count exceeds rebase_at even though naive chars/4 did not.
        tw.on_call(91_800, 200, 20_000);
        assert_eq!(tw.tracked_tokens(), 92_000);
        assert_eq!(tw.level(), "hard");
        assert!(tw.keep_within());
        assert_eq!(tw.epoch(), 1);
        assert_eq!(tw.snapshot().rebases, 1);
    }

    #[test]
    fn adjust_drops_injected_memory_notes_and_strips_memory_context() {
        let mut tw = TapeWindow::new();
        tw.push(Message::system("sys"));
        tw.push(Message::user(
            "<memory-context>\nold recalled facts\n</memory-context>\n\nreal operator question",
        ));
        tw.push(Message::user(
            "[System note: The following is recalled memory context, NOT new user input.]\nnoise 1",
        ));
        tw.push(Message::user(
            "[Recalled between turns, about the work this session has in flight]\nnoise 2",
        ));
        tw.push(Message::user(
            "[The memory's answer above landed after your reply]\nnoise 3",
        ));
        tw.push(Message::assistant("final answer"));

        assert!(tw.adjust());
        let joined: Vec<&str> = tw.payload().iter().map(|m| m.content.as_str()).collect();
        assert!(joined.iter().any(|c| c.contains("real operator question")));
        assert!(joined.iter().all(|c| !c.contains("<memory-context>")));
        assert!(joined.iter().all(|c| !c.contains("noise 1")));
        assert!(joined.iter().all(|c| !c.contains("noise 2")));
        assert!(joined.iter().all(|c| !c.contains("noise 3")));
    }

    #[test]
    fn parse_window_refusal_matches_llama_cpp_available_context_size() {
        assert_eq!(
            parse_window_refusal(
                "request (103000 tokens) exceeds the available context size (102400 tokens), try increasing it"
            ),
            Some((103_000, 102_400))
        );
    }

    #[test]
    fn protect_last_n_preserves_tool_pairs_and_falls_back_when_still_over_limit() {
        let mut tw = TapeWindow::new();
        tw.set_window(10_000);
        tw.set_compression(0, 0.70, 0.85, 0.90, 2);
        tw.push(Message::system("sys"));
        tw.push(Message::user("old prompt 1 ".repeat(100)));
        let mut tc_msg = Message::assistant("");
        tc_msg.tool_calls.push(ToolCall {
            id: "t1".to_owned(),
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
        });
        tw.push(tc_msg);
        tw.push(Message::tool("t1", "old tool output ".repeat(500)));
        let mut tc_msg2 = Message::assistant("");
        tc_msg2.tool_calls.push(ToolCall {
            id: "t2".to_owned(),
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
        });
        tw.push(tc_msg2);
        tw.push(Message::tool("t2", "tiny"));

        tw.on_call(9_500, 100, 0);
        assert!(tw.keep_within());
        // Never orphan the trailing tool result from its assistant tool_calls message.
        let n = tw.payload().len();
        assert_eq!(tw.payload()[n - 1].role, "tool");
        assert_eq!(tw.payload()[n - 2].role, "assistant");
        assert!(!tw.payload()[n - 2].tool_calls.is_empty());
    }
}
