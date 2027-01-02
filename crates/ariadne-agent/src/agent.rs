//! The one agent loop: ask the model, run the tools it calls, append results,
//! repeat until a final answer, an interrupt, or the iteration limit.
//! The TUI, headless mode, and future delegate children all run this.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ariadne_core::{
    ImageRef, Message, collapse_system_messages, drop_image_parts, extract_tool_images,
};
use ariadne_exec::{PROPOSAL_TOOL_NAME, ExecutionCoordinator};
use ariadne_tools::{desktop_contract, ToolRegistry};

use crate::llm::{LlmClient, LlmError, LlmEvent};
use crate::sse::CallMetrics;
use crate::tape::{TapeSnapshot, TapeWindow};

/// Tool output text kept in the transcript per call (images are lifted out first).
pub const TOOL_OUTPUT_CAP_BYTES: usize = 48 * 1024;

/// How many times an empty reply (e.g. only thinking, no answer/tool call) is retried.
const BLANK_REPLY_RETRIES: usize = 2;
/// How many times a reply cut off mid-sentence (`length` / `wire_cut`) is continued.
const CUT_REPLY_CONTINUATIONS: usize = 3;

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    TurnStarted { iteration: usize },
    Content(String),
    Reasoning(String),
    ToolCallStarted { name: String },
    ToolCall { id: String, name: String, arguments: String },
    ToolResult { id: String, name: String, ok: bool, output: String },
    Retry { attempt: usize, wait_ms: u64, reason: String },
    Metrics(CallMetrics),
    MemoryRecalled { chars: usize, summary: String },
    Steered(Vec<String>),
    WindowAdjusted { window: i64 },
    TapeUpdated(TapeSnapshot),
    Finished { iterations: usize },
    Interrupted,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Finished,
    Interrupted,
    MaxIterations,
    Failed,
}

#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub max_iterations: usize,
    /// When false, image parts are stripped from the payload (digests stay in text).
    pub vision: bool,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self { max_iterations: 64, vision: true }
    }
}

pub type RecallHook = Box<dyn Fn(&str) -> Option<String> + Send>;
/// Turn-start desktop perception (W20). Given the raw prompt and whether a vision
/// model is active, returns the `<desktop-live>` block to append plus any live
/// screenshot frames to attach. `None` skips perception for this turn.
pub type TurnPerceptionHook = Box<dyn Fn(&str, bool) -> Option<(String, Vec<ImageRef>)> + Send>;
pub type SteerHook = Box<dyn Fn() -> Vec<String> + Send>;
pub type SoakHook = Box<dyn Fn(&str, &str) + Send>;
pub type ApprovalHook = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// #95 (upstream `before_final`): asked when a reply with no tool calls would become the final
/// answer. Some(note) rides the note onto the tape and the model answers again — once per turn.
pub type BeforeFinalHook = Box<dyn Fn() -> Option<String> + Send>;
/// #95: every executed tool call reported `(tool, arguments_json, ok)` — feeds the trigger
/// tracker that decides mid-turn shift recalls.
pub type CallObserverHook = Box<dyn Fn(&str, &str, bool) + Send>;
/// #95: at each round boundary after tools ran, Some(note) rides a deep-recall answer that landed
/// while the turn was working (upstream AfterTools placement).
pub type DeepDeliveryHook = Box<dyn Fn() -> Option<String> + Send>;
/// W17 (#94) Phase 4: producer-side verified-outcome learning hook (upstream
/// push-only invariant I9 — only the agent thread calls in; never blocking).
pub type VerifiedOutcomeHook = Arc<dyn Fn(&ariadne_exec::ProposalResult) + Send + Sync>;

pub struct Agent {
    llm: Box<dyn LlmClient>,
    tools: Arc<ToolRegistry>,
    tape: TapeWindow,
    opts: AgentOptions,
    tools_unsupported: bool,
    interrupt: Arc<AtomicBool>,
    recall_hook: Option<RecallHook>,
    turn_perception: Option<TurnPerceptionHook>,
    steer_hook: Option<SteerHook>,
    soak_hook: Option<SoakHook>,
    approval_hook: Option<ApprovalHook>,
    before_final_hook: Option<BeforeFinalHook>,
    call_observer_hook: Option<CallObserverHook>,
    deep_delivery_hook: Option<DeepDeliveryHook>,
    coordinator: Option<Arc<ExecutionCoordinator>>,
    verified_outcome_hook: Option<VerifiedOutcomeHook>,
}

fn is_tools_unsupported_error(status: u16, body: &str) -> bool {
    if status != 400 && status != 422 {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("tool")
        && (lower.contains("not supported")
            || lower.contains("unsupported_parameter")
            || lower.contains("does not support")
            || lower.contains("not support"))
}

fn is_secret_tok_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
}

/// Scrub high-confidence secret tokens and private key blocks from tool outputs
/// before sending them to the model or writing them to the transcript.
pub fn redact_secrets(text: &str) -> String {
    // 1. Redact PEM private key blocks.
    let mut stage1 = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN ") {
        let after = &rest[start..];
        let Some(hdr_end_rel) = after[11..].find("-----") else {
            break;
        };
        let hdr_end = 11 + hdr_end_rel;
        let header = &after[..hdr_end + 5];
        if header.contains("PRIVATE KEY")
            && let Some(end_idx) = after[hdr_end + 5..].find("-----END ")
        {
            let tail = &after[hdr_end + 5 + end_idx..];
            if let Some(end_dash) = tail[9..].find("-----") {
                stage1.push_str(&rest[..start]);
                stage1.push_str("[REDACTED_PRIVATE_KEY]");
                rest = &tail[9 + end_dash + 5..];
                continue;
            }
        }
        stage1.push_str(&rest[..start + hdr_end + 5]);
        rest = &after[hdr_end + 5..];
    }
    stage1.push_str(rest);

    // 2. Redact Bearer tokens and prefixed API keys.
    const PREFIXES: &[(&str, usize)] = &[
        ("github_pat_", 16),
        ("sk-", 16),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghu_", 16),
        ("ghs_", 16),
        ("ghr_", 16),
        ("AKIA", 16),
        ("xoxb-", 16),
        ("xoxp-", 16),
        ("xoxa-", 16),
        ("xoxr-", 16),
        ("xoxs-", 16),
        ("AIza", 16),
    ];
    let bytes = stage1.as_bytes();
    let mut out = String::with_capacity(stage1.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let mut matched = false;
        let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary {
            for label in ["Bearer ", "bearer "] {
                if bytes[i..].starts_with(label.as_bytes()) {
                    let j0 = i + label.len();
                    let mut j = j0;
                    while j < bytes.len() && is_secret_tok_char(bytes[j]) {
                        j += 1;
                    }
                    if j - j0 >= 20 {
                        out.push_str(label);
                        out.push_str("[REDACTED]");
                        i = j;
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                for &(pfx, min_tail) in PREFIXES {
                    if bytes[i..].starts_with(pfx.as_bytes()) {
                        let j0 = i + pfx.len();
                        let mut j = j0;
                        while j < bytes.len() && is_secret_tok_char(bytes[j]) {
                            j += 1;
                        }
                        if j - j0 >= min_tail {
                            out.push_str("[REDACTED]");
                            i = j;
                            matched = true;
                            break;
                        }
                    }
                }
            }
        }
        if !matched {
            let ch = stage1[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn cap_text(s: &mut String, cap: usize) {
    if s.len() <= cap {
        return;
    }
    let total = s.len();
    let mut cut = cap;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    s.push_str(&format!("\n[output truncated: {total} bytes, showing the first {cut}]"));
}

fn map_llm(ev: LlmEvent) -> AgentEvent {
    match ev {
        LlmEvent::Content(s) => AgentEvent::Content(s),
        LlmEvent::Reasoning(s) => AgentEvent::Reasoning(s),
        LlmEvent::ToolCallStarted { name, .. } => AgentEvent::ToolCallStarted { name },
        LlmEvent::Retry { attempt, wait_ms, reason } => AgentEvent::Retry { attempt, wait_ms, reason },
        LlmEvent::Metrics(m) => AgentEvent::Metrics(m),
    }
}

impl Agent {
    pub fn new(
        llm: Box<dyn LlmClient>,
        tools: Arc<ToolRegistry>,
        system_prompt: impl Into<String>,
        opts: AgentOptions,
    ) -> Self {
        let mut tape = TapeWindow::new();
        tape.push(Message::system(system_prompt));
        Self {
            llm,
            tools,
            tape,
            opts,
            tools_unsupported: false,
            interrupt: Arc::new(AtomicBool::new(false)),
            recall_hook: None,
            turn_perception: None,
            steer_hook: None,
            soak_hook: None,
            approval_hook: None,
            before_final_hook: None,
            call_observer_hook: None,
            deep_delivery_hook: None,
            coordinator: None,
            verified_outcome_hook: None,
        }
    }

    /// Attach an optional turn-start memory recall hook (e.g. MazeMaker).
    pub fn set_recall_hook(&mut self, hook: RecallHook) {
        self.recall_hook = Some(hook);
    }

    /// Attach an optional turn-start desktop perception hook (W20): a compact
    /// `<desktop-live>` state block plus one fresh screenshot frame when the
    /// screen changed since the previous turn.
    pub fn set_turn_perception(&mut self, hook: TurnPerceptionHook) {
        self.turn_perception = Some(hook);
    }

    /// Attach an optional mid-turn steering hook pulled at tool-round boundaries.
    pub fn set_steer_hook(&mut self, hook: SteerHook) {
        self.steer_hook = Some(hook);
    }

    /// Attach an optional post-turn background memory soak hook `(prompt, reply)`.
    pub fn set_soak_hook(&mut self, hook: SoakHook) {
        self.soak_hook = Some(hook);
    }

    /// Attach an optional pre-execution approval hook `(tool_name, args_json) -> allow`.
    pub fn set_approval_hook(&mut self, hook: ApprovalHook) {
        self.approval_hook = Some(hook);
    }
    /// Attach the #95 before-final hook: deep-recall answers owed to this turn ride here (upstream
    /// `Engine::before_final` — wait, note, answer again; the hook owns the once-per-turn guard).
    pub fn set_before_final_hook(&mut self, hook: BeforeFinalHook) {
        self.before_final_hook = Some(hook);
    }
    /// Attach the #95 call observer: every executed tool `(name, args_json, ok)` feeds the trigger
    /// tracker (shift / failure / stall decisions) that issues bounded mid-turn recalls.
    pub fn set_call_observer_hook(&mut self, hook: CallObserverHook) {
        self.call_observer_hook = Some(hook);
    }
    /// Attach the #95 round-boundary delivery hook: a deep answer that landed while tools ran is
    /// handed over here, before the next model call (upstream AfterTools placement).
    pub fn set_deep_delivery_hook(&mut self, hook: DeepDeliveryHook) {
        self.deep_delivery_hook = Some(hook);
    }

    /// Attach an optional `ExecutionCoordinator` for validated/journaled batch dispatch.
    pub fn set_execution_coordinator(&mut self, coordinator: Arc<ExecutionCoordinator>) {
        self.coordinator = Some(coordinator);
    }

    /// W17 (#94) Phase 4: producer-side hook for verified-outcome learning.
    /// Called on the agent thread after a NON-refused proposal round result —
    /// only verified outcomes may feed the learn pipeline (upstream push-only, I9).
    pub fn set_verified_outcome_hook(
        &mut self,
        hook: VerifiedOutcomeHook,
    ) {
        self.verified_outcome_hook = Some(hook);
    }

    /// Share an external interrupt flag (e.g. parent agent's `Esc` / `Ctrl+C` flag).
    pub fn with_interrupt(mut self, flag: Arc<AtomicBool>) -> Self {
        self.interrupt = flag;
        self
    }

    /// Replace the conversation transcript (used when resuming a saved session).
    /// Keeps the current system prompt if `messages` does not begin with one.
    pub fn restore_transcript(&mut self, messages: Vec<Message>) {
        if messages.first().is_some_and(|m| m.role == "system") {
            self.tape.replace(messages);
        } else {
            let mut next = Vec::with_capacity(messages.len() + 1);
            if let Some(head) = self.tape.payload().first()
                && head.role == "system"
            {
                next.push(head.clone());
            }
            next.extend(messages);
            self.tape.replace(next);
        }
        self.soak_trimmed_reasoning();
    }

    /// Shared flag: set it from any thread (Esc, Ctrl+C) to stop the current run.
    pub fn interrupt_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.interrupt)
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    pub fn transcript(&self) -> &[Message] {
        self.tape.payload()
    }

    pub fn model(&self) -> &str {
        self.llm.model()
    }

    /// Hot-switch the active model name without resetting the conversation.
    pub fn set_model(&mut self, model: String) {
        self.llm.set_model(model);
    }

    /// Hot-swap the active LLM client (provider/endpoint/model/key) without clearing history.
    pub fn set_llm(&mut self, llm: Box<dyn LlmClient>, vision: bool) {
        self.llm = llm;
        self.opts.vision = vision;
        self.tools_unsupported = false;
    }

    /// Update the outgoing `reasoning_effort` ladder level.
    pub fn set_reasoning_effort(&mut self, effort: String) {
        self.llm.set_reasoning_effort(effort);
    }

    /// Update the maximum tool-call iterations per user turn (clamped 1..=256).
    pub fn set_max_iterations(&mut self, max: usize) {
        self.opts.max_iterations = max.clamp(1, 100_000);
    }

    pub fn max_iterations(&self) -> usize {
        self.opts.max_iterations
    }

    /// Best known token count for the current tape window (calibrated server total
    /// plus pending bytes once a call has answered).
    pub fn est_tokens(&self) -> i64 {
        self.tape.tracked_tokens()
    }

    /// Live snapshot of the tape window's token usage, bounds, and epoch.
    pub fn tape_snapshot(&self) -> TapeSnapshot {
        self.tape.snapshot()
    }

    /// Prefix stability epoch (increments on reset, resume, or collapse).
    pub fn epoch(&self) -> u64 {
        self.tape.epoch()
    }

    /// Start a new conversation, keeping the system prompt.
    pub fn reset(&mut self) {
        self.tape.reset_to_head();
    }

    /// Manually compact older non-user steps in the tape window.
    /// Returns `(before_estimate, after_estimate, changed)`.
    pub fn compact(&mut self) -> (i64, i64, bool) {
        let before = self.tape.estimate();
        let changed = self.tape.force_compact();
        let after = self.tape.estimate();
        self.soak_trimmed_reasoning();
        (before, after, changed)
    }

    /// Configure the known server KV context window size.
    pub fn set_window(&mut self, window: i64) {
        self.tape.set_window(window);
    }

    /// Wire `config.yaml`'s `compression` watermarks, fast-layer budget, and protected tail.
    pub fn set_compression(
        &mut self,
        fast_layer_tokens: i64,
        low: f64,
        high: f64,
        hard: f64,
        protect_last_n: usize,
    ) {
        self.tape
            .set_compression(fast_layer_tokens, low, high, hard, protect_last_n);
    }

    /// Epoch-boundary context policies (issue #62): newest `reasoning_window`
    /// reasoning blocks and newest `image_window` image payloads stay whole when
    /// the tape rebases; older ones are dropped so the wire prefix stays stable.
    pub fn set_context_policies(&mut self, reasoning_window: usize, image_window: i64) {
        self.tape.set_reasoning_window(reasoning_window);
        self.tape.set_image_window(image_window);
    }

    /// Soak reasoning blocks the tape dropped at its last epoch boundary into the
    /// memory hook, so old <think> content lives in MazeMaker instead of the prompt
    /// (upstream: "Reasoning past its window: dropped — the maze has it").
    fn soak_trimmed_reasoning(&mut self) {
        let drained = self.tape.drain_trimmed_reasoning();
        if drained.is_empty() {
            return;
        }
        if let Some(hook) = &self.soak_hook {
            for block in &drained {
                hook("reasoning", block);
            }
        }
    }

    /// Known server KV context window size (0 if unknown).
    pub fn window(&self) -> i64 {
        self.tape.window()
    }

    /// Configured watermark percentage before proactive compaction.
    pub fn watermark_pct(&self) -> u8 {
        self.tape.watermark_pct()
    }

    /// Rebase the transcript into a fresh epoch with an optional context/plan note.
    pub fn rebase(&mut self, note: Option<String>) -> (i64, i64, u64) {
        let out = self.tape.rebase(note);
        self.soak_trimmed_reasoning();
        out
    }

    fn interrupted(&self) -> bool {
        self.interrupt.load(Ordering::SeqCst)
    }

    /// Run one user turn to completion, resetting the interrupt flag first.
    pub fn run(&mut self, prompt: &str, sink: &mut dyn FnMut(AgentEvent)) -> RunOutcome {
        self.run_with_images(prompt, Vec::new(), sink)
    }

    /// Run one user turn with optional attached images (multimodal vision).
    pub fn run_with_images(
        &mut self,
        prompt: &str,
        images: Vec<ImageRef>,
        sink: &mut dyn FnMut(AgentEvent),
    ) -> RunOutcome {
        self.interrupt.store(false, Ordering::SeqCst);
        self.run_inner(prompt, images, sink)
    }

    /// Run a delegated child turn without clearing a shared parent interrupt flag.
    pub fn run_subagent(&mut self, prompt: &str, sink: &mut dyn FnMut(AgentEvent)) -> RunOutcome {
        self.run_inner(prompt, Vec::new(), sink)
    }

    fn run_inner(
        &mut self,
        prompt: &str,
        images: Vec<ImageRef>,
        sink: &mut dyn FnMut(AgentEvent),
    ) -> RunOutcome {
        // #88 (upstream f213e3e): the lookup query is anchored — a short "continue"-style prompt
        // recalls the substantive question underneath it; trivial prior turns are skipped.
        let recall_query = crate::anchoring::anchor_query(self.tape.payload(), prompt);
        let mut user_content = if let Some(hook) = &self.recall_hook
            && let Some(ctx) = hook(&recall_query)
            && !ctx.trim().is_empty()
        {
            sink(AgentEvent::MemoryRecalled {
                chars: ctx.len(),
                summary: ctx.clone(),
            });
            format!("<memory-context>\n{ctx}\n</memory-context>\n\n{prompt}")
        } else {
            prompt.to_owned()
        };
        let mut images = images;
        if let Some(hook) = &self.turn_perception
            && let Some((block, imgs)) = hook(&user_content, self.opts.vision)
        {
            user_content.push_str(&block);
            images.extend(imgs);
        }
        let mut user_msg = Message::user(user_content);
        user_msg.images = images;
        self.tape.push(user_msg);
        sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
        let tools = self.tools.openai_tools();
        let tools_json_bytes = serde_json::to_string(&tools).map_or(0, |s| s.len());
        let max = self.opts.max_iterations.max(1);
        // #95: the memory is owed once per turn — after a held answer rides, the model answers again.
        let mut deep_reasked = false;
        let mut blank_replies = 0usize;
        let mut cut_replies = 0usize;

        for iteration in 1..=max {
            if self.interrupted() {
                sink(AgentEvent::Interrupted);
                return RunOutcome::Interrupted;
            }
            if iteration > 1
                && let Some(hook) = &self.steer_hook
            {
                let folded = hook();
                if !folded.is_empty() {
                    for p in &folded {
                        self.tape.push(Message::user(p.clone()));
                    }
                    sink(AgentEvent::Steered(folded));
                }
            }
            // #95: a deep-recall answer that landed while the turn was working rides here, ahead of
            // the next model call (upstream AfterTools placement — bounded, once delivered).
            if iteration > 1
                && let Some(hook) = &self.deep_delivery_hook
                && let Some(note) = hook()
                && !note.trim().is_empty()
            {
                self.tape.push(Message::user(note.clone()));
                sink(AgentEvent::MemoryRecalled {
                    chars: note.len(),
                    summary: note.clone(),
                });
            }
            if self.tape.keep_within() {
                self.soak_trimmed_reasoning();
                sink(AgentEvent::WindowAdjusted { window: self.tape.window() });
                sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
            }
            self.soak_trimmed_reasoning();
            sink(AgentEvent::TurnStarted { iteration });

            let mut call_metrics;
            let reply = loop {
                let mut payload = self.tape.payload().to_vec();
                collapse_system_messages(&mut payload);
                if !self.opts.vision {
                    drop_image_parts(&mut payload);
                }
                let req_tools: &[serde_json::Value] = if self.tools_unsupported { &[] } else { &tools };
                call_metrics = None;
                let res = {
                    let mut on_event = |ev: LlmEvent| {
                        if let LlmEvent::Metrics(ref m) = ev {
                            call_metrics = Some(m.clone());
                        }
                        sink(map_llm(ev));
                    };
                    self.llm.chat(&payload, req_tools, &self.interrupt, &mut on_event)
                };
                match res {
                    Ok(m) => break m,
                    Err(LlmError::Http { status, body }) => {
                        if !self.tools_unsupported
                            && !tools.is_empty()
                            && is_tools_unsupported_error(status, &body)
                        {
                            self.tools_unsupported = true;
                            continue;
                        }
                        if self.tape.on_refusal(&body) {
                            if self.tape.adjust() {
                                self.soak_trimmed_reasoning();
                                sink(AgentEvent::WindowAdjusted { window: self.tape.window() });
                                sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
                                continue;
                            }
                            sink(AgentEvent::Error(format!(
                                "the prompt ({} tokens) does not fit the server window ({}) and nothing is left to collapse",
                                self.tape.prompt_seen(),
                                self.tape.window()
                            )));
                        } else {
                            sink(AgentEvent::Error(format!("HTTP {status}: {body}")));
                        }
                        return RunOutcome::Failed;
                    }
                    Err(LlmError::Interrupted { partial }) => {
                        if !partial.content.is_empty() {
                            // Unexecuted tool calls would break call/result pairing.
                            let mut p = *partial;
                            p.tool_calls.clear();
                            p.finish_reason = Some("interrupted".to_owned());
                            self.tape.push(p);
                        }
                        sink(AgentEvent::Interrupted);
                        return RunOutcome::Interrupted;
                    }
                    Err(e) => {
                        sink(AgentEvent::Error(e.to_string()));
                        return RunOutcome::Failed;
                    }
                }
            };

            let calls = reply.tool_calls.clone();
            let answered = !calls.is_empty() || !reply.content.is_empty();
            let finish_reason = reply.finish_reason.clone();
            let had_reasoning = reply.reasoning.as_deref().is_some_and(|r| !r.is_empty());
            let final_reply = if calls.is_empty() && answered {
                Some(reply.content.clone())
            } else {
                None
            };
            // A blank message never reaches the tape (upstream agent.cpp:665-674).
            if answered {
                self.tape.push(reply);
            }
            if let Some(m) = call_metrics {
                let schema_chars = if self.tools_unsupported {
                    0
                } else {
                    tools_json_bytes
                };
                self.tape
                    .on_call(m.prompt_tokens, m.completion_tokens, schema_chars);
            }
            sink(AgentEvent::TapeUpdated(self.tape.snapshot()));

            if calls.is_empty() {
                if let Some(ans) = final_reply {
                    if matches!(finish_reason.as_deref(), Some("length" | "wire_cut")) {
                        cut_replies += 1;
                        if cut_replies <= CUT_REPLY_CONTINUATIONS && !self.interrupted() {
                            let near_ceiling = finish_reason.as_deref() == Some("length")
                                && self.tape.window() > 0
                                && self.tape.tracked_tokens() >= self.tape.rebase_at();
                            if self.tape.keep_within()
                                || (near_ceiling && self.tape.force_compact())
                            {
                                self.soak_trimmed_reasoning();
                                sink(AgentEvent::WindowAdjusted {
                                    window: self.tape.window(),
                                });
                                sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
                            }
                            continue;
                        }
                        let by_what = if finish_reason.as_deref() == Some("wire_cut") {
                            "the wire dying mid-reply"
                        } else {
                            "the token budget"
                        };
                        sink(AgentEvent::Content(format!(
                            "\n\n(The reply was cut off by {by_what} {cut_replies} time(s) and could not be continued, so the turn ends here.)"
                        )));
                        sink(AgentEvent::Finished {
                            iterations: iteration,
                        });
                        return RunOutcome::Finished;
                    }
                    // #95 (upstream `before_final`): before the draft becomes the answer, a held or late
                    // deep-recall answer rides onto the tape and the model answers again — once per turn.
                    let held = if !deep_reasked {
                        self.before_final_hook.as_ref().and_then(|h| h())
                    } else {
                        None
                    };
                    if let Some(note) = held.filter(|n| !n.trim().is_empty()) {
                        deep_reasked = true;
                        self.tape.push(Message::user(note.clone()));
                        sink(AgentEvent::MemoryRecalled {
                            chars: note.len(),
                            summary: note.clone(),
                        });
                        continue;
                    }
                    if let Some(hook) = &self.soak_hook
                        && ans.trim().len() >= 40
                    {
                        hook(prompt, &ans);
                    }
                    sink(AgentEvent::Finished {
                        iterations: iteration,
                    });
                    return RunOutcome::Finished;
                }

                // Blank reply (no text and no tool calls, e.g. only <think> cut by token budget).
                blank_replies += 1;
                if blank_replies <= BLANK_REPLY_RETRIES && !self.interrupted() {
                    if finish_reason.as_deref() == Some("length") {
                        let compacted = self.tape.keep_within() || self.tape.force_compact();
                        if compacted {
                            self.soak_trimmed_reasoning();
                            sink(AgentEvent::WindowAdjusted {
                                window: self.tape.window(),
                            });
                            sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
                        }
                    }
                    continue;
                }
                let cut = match finish_reason.as_deref() {
                    Some("length") => " (the reply was cut off by the token budget)",
                    Some("wire_cut") => " (the reply was cut off when the wire died mid-reply)",
                    _ => "",
                };
                let why_empty = if had_reasoning {
                    " -- only thinking, no answer"
                } else {
                    " and no tool call"
                };
                sink(AgentEvent::Content(format!(
                    "The model answered this turn with nothing{cut}{why_empty}. It was retried {blank_replies} time(s) and stayed empty, so the turn ends here."
                )));
                sink(AgentEvent::Finished {
                    iterations: iteration,
                });
                return RunOutcome::Finished;
            }

            if self.approval_hook.is_none()
                && let Some(ref coord) = self.coordinator
            {
                // W17 (#94): a proposal submission is intercepted before batch
                // dispatch — it is never executed as an ordinary tool call, and
                // the structured round result rides back on the ORIGINAL call id.
                if calls.len() > 1 && calls.iter().any(|tc| tc.name == PROPOSAL_TOOL_NAME) {
                    for tc in calls {
                        sink(AgentEvent::ToolCall {
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            arguments: tc.arguments,
                        });
                        let err = if tc.name == PROPOSAL_TOOL_NAME {
                            r#"{"error":"propose_execution_graph must be submitted alone, not mixed with other tool calls in the same batch"}"#
                        } else {
                            r#"{"error":"skipped because batch mixed propose_execution_graph with other tool calls"}"#
                        };
                        sink(AgentEvent::ToolResult {
                            id: tc.id.clone(),
                            name: tc.name,
                            ok: false,
                            output: err.to_owned(),
                        });
                        self.tape.push(Message::tool(tc.id, err));
                    }
                    sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
                    continue;
                }
                if let [tc] = calls.as_slice()
                    && tc.name == PROPOSAL_TOOL_NAME
                {
                    let pr = coord.run_proposal(&tc.arguments);
                    sink(AgentEvent::ToolCall {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        arguments: tc.arguments.clone(),
                    });
                    let mut content = redact_secrets(&pr.payload.to_string());
                    cap_text(&mut content, TOOL_OUTPUT_CAP_BYTES);
                    sink(AgentEvent::ToolResult {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        ok: !pr.refused,
                        output: content.clone(),
                    });
                    self.tape.push(Message::tool(tc.id.clone(), content));
                    sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
                    // W17 (#94) Phase 4: only VERIFIED outcomes feed the learn pipeline;
                    // refused proposals were never executed and carry no verification reference.
                    if !pr.refused && let Some(hook) = &self.verified_outcome_hook {
                        hook(&pr);
                    }
                    continue;
                }
                let cr = coord.run(&calls);
                if cr.handled {
                    for (tc, outcome) in calls.into_iter().zip(cr.results) {
                        sink(AgentEvent::ToolCall {
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            arguments: tc.arguments,
                        });
                        let mut msg = Message::tool(tc.id.clone(), outcome.output);
                        extract_tool_images(&mut msg);
                        msg.content = redact_secrets(&msg.content);
                        cap_text(&mut msg.content, TOOL_OUTPUT_CAP_BYTES);
                        sink(AgentEvent::ToolResult {
                            id: tc.id,
                            name: tc.name,
                            ok: outcome.ok,
                            output: msg.content.clone(),
                        });
                        self.tape.push(msg);
                    }
                    sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
                    continue;
                }
            }

            for tc in calls {
                if self.interrupted() {
                    // Every call must still be answered for the next request to be valid.
                    self.tape.push(Message::tool(tc.id, r#"{"error":"interrupted before execution"}"#));
                    continue;
                }
                sink(AgentEvent::ToolCall {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    arguments: tc.arguments.clone(),
                });
                if let Some(hook) = &self.approval_hook
                    && !hook(&tc.name, &tc.arguments)
                {
                    let denied = r#"{"error":"denied by user"}"#.to_owned();
                    sink(AgentEvent::ToolResult {
                        id: tc.id.clone(),
                        name: tc.name,
                        ok: false,
                        output: denied.clone(),
                    });
                    self.tape.push(Message::tool(tc.id, denied));
                    continue;
                }
                let outcome = self.tools.execute(&tc.name, &tc.arguments);
                // #95: the trigger tracker sees every call — shift / failure / stall decisions issue
                // bounded mid-turn recalls through the observer closure (app-owned state).
                if let Some(hook) = &self.call_observer_hook {
                    hook(&tc.name, &tc.arguments, outcome.ok);
                }
                let mut msg = Message::tool(tc.id.clone(), outcome.output);
                extract_tool_images(&mut msg);
                msg.content = redact_secrets(&msg.content);
                cap_text(&mut msg.content, TOOL_OUTPUT_CAP_BYTES);
                sink(AgentEvent::ToolResult {
                    id: tc.id,
                    name: tc.name,
                    ok: outcome.ok,
                    output: msg.content.clone(),
                });
                self.tape.push(msg);
            }
            sink(AgentEvent::TapeUpdated(self.tape.snapshot()));
        }

        sink(AgentEvent::Error(format!("stopped after {max} iterations without a final answer")));
        RunOutcome::MaxIterations
    }
}

/// Built-in system prompt used when `agent.system_prompt` is empty.
pub fn default_system_prompt(desktop_enabled: bool, maze_enabled: bool) -> String {
    let os = std::env::consts::OS;
    let shell = if cfg!(windows) { "cmd.exe" } else { "POSIX sh" };
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "unknown".to_owned());
    let mut s = format!(
        "You are Ariadne, a precise engineering agent running on {os}. \
         Working directory: {cwd}. Shell for run_terminal: {shell}.\n\
         - Prioritize the operator's goal and preserve existing contracts and invariants.\n\
         - Establish live facts from the checkout and tests before guessing; read files before editing them.\n\
         - Plan the next three steps, including how to verify the result; continue through verification while the work is authorized.\n\
         - Consult Ariadne skills and MazeMaker before rediscovering already-solved problems.\n\
         - Use list_dir and grep_files to explore, edit_file for the smallest complete change, and run_terminal to verify.\n\
         - Verify changes independently and report only facts supported by tool evidence.\n\
         - Keep answers concise; use Markdown code blocks for code and commands."
    );
    if maze_enabled {
        s.push_str(
            "\n- You have persistent memory through mazemaker_recall and mazemaker_remember. \
             <memory-context> is the automatic Mazemaker recall: for history, use a matching hit and cite \
             its ID and similarity; open cut rows with read_file(\"mem://id\"); call mazemaker_recall only \
             if no lookup ran — a pending lookup is already running. Follow matching standing_memory \
             instructions attached from the operator's pinned cards. Record durable findings before the turn \
             ends, one mazemaker_remember per fact, with the path, number or command that proves it.",
        );
    }
    if desktop_enabled {
        s.push_str(
            "\n- You control an isolated Linux desktop through desktop_* tools. Coordinates are \
             auto-grounded against the freshest snapshot — pass capture_id/revision only when \
             targeting a specific frame; a stale_session error means take a new snapshot. Every \
             mutating action returns one post-action observation (changed verdict plus a fresh \
             PNG); tune it with observe_ms/grid. DISPATCHED means injected but not verified.",
        );
        s.push_str(desktop_contract());
    }
    s
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use ariadne_core::ToolCall;
    use ariadne_tools::ToolEntry;
    use serde_json::{Value, json};

    use super::*;

    struct FakeLlm {
        script: Mutex<VecDeque<Result<Message, LlmError>>>,
    }

    impl FakeLlm {
        fn boxed(script: Vec<Result<Message, LlmError>>) -> Box<Self> {
            Box::new(Self { script: Mutex::new(script.into()) })
        }
    }

    impl LlmClient for FakeLlm {
        fn chat(
            &self,
            _messages: &[Message],
            _tools: &[Value],
            _interrupt: &AtomicBool,
            on_event: &mut dyn FnMut(LlmEvent),
        ) -> Result<Message, LlmError> {
            let next = self.script.lock().unwrap().pop_front().expect("script exhausted");
            if let Ok(m) = &next
                && !m.content.is_empty()
            {
                on_event(LlmEvent::Content(m.content.clone()));
            }
            next
        }

        fn model(&self) -> &str {
            "fake"
        }
    }

    fn echo_registry() -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "echo".to_owned(),
            toolset: "test".to_owned(),
            description: "echo text".to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(Arc::new(|args: &Value| {
                Ok(args.get("text").and_then(Value::as_str).unwrap_or("").to_owned())
            })),
        });
        Arc::new(reg)
    }

    fn call(name: &str, args: &str) -> Message {
        let mut m = Message::assistant("");
        m.tool_calls.push(ToolCall { id: "c1".to_owned(), name: name.to_owned(), arguments: args.to_owned() });
        m
    }

    #[test]
    fn runs_tool_round_trip_to_final_answer() {
        let llm = FakeLlm::boxed(vec![Ok(call("echo", r#"{"text":"hi there"}"#)), Ok(Message::assistant("done"))]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        let mut events = Vec::new();
        let outcome = agent.run("go", &mut |e| events.push(e));

        assert_eq!(outcome, RunOutcome::Finished);
        let roles: Vec<&str> = agent.transcript().iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool", "assistant"]);
        assert_eq!(agent.transcript()[3].content, "hi there");
        assert_eq!(agent.transcript()[3].tool_call_id.as_deref(), Some("c1"));
        assert!(events.contains(&AgentEvent::ToolResult {
            id: "c1".to_owned(),
            name: "echo".to_owned(),
            ok: true,
            output: "hi there".to_owned()
        }));
        assert_eq!(events.last(), Some(&AgentEvent::Finished { iterations: 2 }));

        agent.reset();
        assert_eq!(agent.transcript().len(), 1);
    }

    #[test]
    fn unknown_tool_is_reported_and_loop_continues() {
        let llm = FakeLlm::boxed(vec![Ok(call("nope", "{}")), Ok(Message::assistant("ok"))]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        let mut failed = false;
        let outcome = agent.run("go", &mut |e| {
            if let AgentEvent::ToolResult { ok: false, .. } = e {
                failed = true;
            }
        });
        assert_eq!(outcome, RunOutcome::Finished);
        assert!(failed);
    }

    #[test]
    fn window_refusal_with_nothing_to_collapse_fails_cleanly() {
        let llm = FakeLlm::boxed(vec![Err(LlmError::Http {
            status: 400,
            body: "the prompt has 9000 tokens, the context holds 8192".to_owned(),
        })]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        let mut errors = Vec::new();
        let outcome = agent.run("go", &mut |e| {
            if let AgentEvent::Error(s) = e {
                errors.push(s);
            }
        });
        assert_eq!(outcome, RunOutcome::Failed);
        assert!(errors[0].contains("8192"));
    }

    #[test]
    fn stops_at_max_iterations() {
        let llm = FakeLlm::boxed(vec![Ok(call("echo", "{}")), Ok(call("echo", "{}"))]);
        let opts = AgentOptions { max_iterations: 2, vision: true };
        let mut agent = Agent::new(llm, echo_registry(), "sys", opts);
        assert_eq!(agent.run("loop", &mut |_| {}), RunOutcome::MaxIterations);
    }

    #[test]
    fn interrupted_partial_keeps_words_but_drops_calls() {
        let mut partial = call("echo", "{}");
        partial.content = "half an ans".to_owned();
        let llm = FakeLlm::boxed(vec![Err(LlmError::Interrupted { partial: Box::new(partial) })]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        assert_eq!(agent.run("go", &mut |_| {}), RunOutcome::Interrupted);
        let last = agent.transcript().last().unwrap();
        assert_eq!(last.content, "half an ans");
        assert!(last.tool_calls.is_empty());
    }

    #[test]
    fn caps_long_tool_output_on_char_boundary() {
        let mut s = "é".repeat(10);
        cap_text(&mut s, 5);
        assert!(s.starts_with("éé"));
        assert!(s.contains("output truncated: 20 bytes"));
    }

    #[test]
    fn restore_transcript_preserves_system_head() {
        let llm = FakeLlm::boxed(vec![]);
        let mut agent = Agent::new(llm, echo_registry(), "sys-head", AgentOptions::default());
        agent.restore_transcript(vec![Message::user("prev"), Message::assistant("ans")]);
        assert_eq!(agent.transcript().len(), 3);
        assert_eq!(agent.transcript()[0].content, "sys-head");
        assert_eq!(agent.transcript()[1].content, "prev");
    }

    #[test]
    fn recall_hook_prepends_memory_context_and_emits_event() {
        let llm = FakeLlm::boxed(vec![Ok(Message::assistant("ok"))]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_recall_hook(Box::new(|_| Some("fact: port 8080".to_owned())));
        let mut recalled = None;
        let outcome = agent.run("which port?", &mut |ev| {
            if let AgentEvent::MemoryRecalled { chars, .. } = ev {
                recalled = Some(chars);
            }
        });
        assert_eq!(outcome, RunOutcome::Finished);
        assert_eq!(recalled, Some("fact: port 8080".len()));
        assert!(agent.transcript()[1].content.contains("<memory-context>"));
        assert!(agent.transcript()[1].content.contains("fact: port 8080"));
        assert!(agent.transcript()[1].content.ends_with("which port?"));
    }

    #[test]
    fn recall_hook_receives_continuation_anchored_query() {
        let llm = FakeLlm::boxed(vec![Ok(Message::assistant("first")), Ok(Message::assistant("second"))]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        let seen = Arc::new(Mutex::new(None));
        let s = Arc::clone(&seen);
        agent.set_recall_hook(Box::new(move |p: &str| {
            *s.lock().unwrap() = Some(p.to_owned());
            None
        }));
        agent.run("the recall floor must not drop score-zero rows from the catalogue", &mut |_| {});
        agent.run("continue", &mut |_| {});
        assert_eq!(
            seen.lock().unwrap().as_deref(),
            Some("the recall floor must not drop score-zero rows from the catalogue\ncontinue")
        );
    }

    #[test]
    fn system_prompt_carries_the_f213e3e_recall_contract() {
        let s = default_system_prompt(false, true);
        assert!(s.contains("automatic Mazemaker recall"));
        assert!(s.contains("standing_memory"));
        assert!(s.contains("Plan the next three steps"));
        assert!(!default_system_prompt(false, false).contains("standing_memory"));
    }

    #[test]
    fn turn_perception_hook_appends_block_and_attaches_image() {
        let llm = FakeLlm::boxed(vec![Ok(Message::assistant("ok"))]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_turn_perception(Box::new(|_prompt: &str, has_vision: bool| {
            if !has_vision {
                return None;
            }
            Some((
                "\n\n<desktop-live screen=\"1920x1080\"/>".to_owned(),
                vec![ImageRef {
                    digest: "d1".to_owned(),
                    mime: "image/png".to_owned(),
                    b64: "AA==".to_owned(),
                }],
            ))
        }));
        let outcome = agent.run("look at the screen", &mut |_| {});
        assert_eq!(outcome, RunOutcome::Finished);
        let msg = &agent.transcript()[1];
        assert!(msg.content.contains("<desktop-live"));
        assert!(msg.content.ends_with("/>"), "block lands after the prompt");
        assert_eq!(msg.images.len(), 1);
        assert_eq!(msg.images[0].digest, "d1");
    }

    #[test]
    fn desktop_discipline_present_iff_desktop_active() {
        let on = default_system_prompt(true, false);
        assert!(on.contains("Calibrate ONCE"));
        assert!(on.contains("Act, don't larp"));
        assert!(on.contains("Never repeat a dead coordinate"));
        assert!(on.contains("execute in batches"));
        let off = default_system_prompt(false, false);
        assert!(!off.contains("Calibrate ONCE"));
        assert!(!off.contains("Act, don't larp"));
        assert!(!off.contains("desktop_act"));
    }

    #[test]
    fn shared_interrupt_stops_subagent_without_clearing_flag() {
        let flag = Arc::new(AtomicBool::new(true));
        let llm = FakeLlm::boxed(vec![]);
        let mut child = Agent::new(llm, echo_registry(), "sys", AgentOptions::default())
            .with_interrupt(Arc::clone(&flag));
        assert_eq!(child.run_subagent("task", &mut |_| {}), RunOutcome::Interrupted);
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn execution_coordinator_runs_granted_reads_and_refuses_ungranted_writes() {
        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read".to_owned(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            handler: Some(Arc::new(|a| Ok(format!("content:{}", a["path"].as_str().unwrap_or(""))))),
        });
        reg.register(ToolEntry {
            name: "write_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "write".to_owned(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]}),
            handler: Some(Arc::new(|_| panic!("ungranted write_file must not run"))),
        });
        let reg = Arc::new(reg);
        let ws = std::env::temp_dir().join(format!("ariadne-agent-exec-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&ws);
        let p = ws.join("a.txt").display().to_string();

        let coord = Arc::new(ExecutionCoordinator::new(
            Arc::clone(&reg),
            ariadne_exec::CoordinatorOptions {
                enabled: true,
                workspace: ws.clone(),
                max_parallel: 2,
                grants: vec![ariadne_exec::CapabilityGrant {
                    capability: "fs.read".to_owned(),
                    scope: ws.display().to_string(),
                    issuer: "operator".to_owned(),
                    budget: 4,
                    expires_unix: 0,
                }],
                ..Default::default()
            },
        ));

        let mut call_read = Message::assistant("");
        call_read.tool_calls = vec![ToolCall {
            id: "c1".to_owned(),
            name: "read_file".to_owned(),
            arguments: json!({"path": p}).to_string(),
        }];
        let mut call_write = Message::assistant("");
        call_write.tool_calls = vec![ToolCall {
            id: "c2".to_owned(),
            name: "write_file".to_owned(),
            arguments: json!({"path": p, "content": "x"}).to_string(),
        }];

        let llm = FakeLlm::boxed(vec![
            Ok(call_read),
            Ok(call_write),
            Ok(Message::assistant("done")),
        ]);
        let mut agent = Agent::new(llm, reg, "sys", AgentOptions::default());
        agent.set_execution_coordinator(coord);

        let mut results = Vec::new();
        let out = agent.run("test fabric", &mut |ev| {
            if let AgentEvent::ToolResult { name, ok, output, .. } = ev {
                results.push((name, ok, output));
            }
        });
        assert_eq!(out, RunOutcome::Finished);
        assert_eq!(results.len(), 2);
        assert!(results[0].1 && results[0].2.contains("content:"));
        assert!(!results[1].1 && results[1].2.contains("execution fabric refused"));

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn proposal_tool_is_intercepted_and_answered_on_the_original_call_id() {
        let base =
            std::env::temp_dir().join(format!("ariadne-agent-proposal-{}", std::process::id()));
        let ws = base.join("ws");
        let jdir = base.join("jnl");
        let _ = std::fs::create_dir_all(&ws);
        let _ = std::fs::create_dir_all(&jdir);

        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: ariadne_exec::PROPOSAL_TOOL_NAME.to_owned(),
            toolset: "exec".to_owned(),
            description: "submit an execution graph proposal".to_owned(),
            parameters: json!({"type": "object"}),
            // If this ever reaches registry dispatch the test fails loudly.
            handler: Some(Arc::new(|_| panic!("proposal must be intercepted before dispatch"))),
        });
        let reg = Arc::new(reg);

        let coord = Arc::new(ariadne_exec::ExecutionCoordinator::new(
            Arc::clone(&reg),
            ariadne_exec::CoordinatorOptions {
                enabled: true,
                workspace: ws.clone(),
                journal_dir: Some(jdir.clone()),
                ..Default::default()
            },
        ));

        let mut call_p = Message::assistant("");
        call_p.tool_calls = vec![ToolCall {
            id: "p1".to_owned(),
            name: ariadne_exec::PROPOSAL_TOOL_NAME.to_owned(),
            arguments: "{not json}".to_owned(),
        }];
        let llm = FakeLlm::boxed(vec![Ok(call_p), Ok(Message::assistant("done"))]);
        let mut agent = Agent::new(llm, reg, "sys", AgentOptions::default());
        agent.set_execution_coordinator(coord);

        let mut result_ids = Vec::new();
        let out = agent.run("test proposal intercept", &mut |ev| {
            if let AgentEvent::ToolResult { id, ok, output, .. } = ev {
                result_ids.push(id);
                assert!(!ok, "refused proposal reports failure");
                assert!(
                    output.contains("invalid proposal JSON"),
                    "refusal must explain itself: {output}"
                );
            }
        });
        assert_eq!(out, RunOutcome::Finished);
        assert_eq!(
            result_ids,
            vec!["p1".to_owned()],
            "the round result rides back on the original call id"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn verified_outcome_hook_fires_only_for_executed_rounds() {
        // W17 (#94) Phase 4: refused proposals carry no verified outcome and must
        // not feed the learn pipeline; executed rounds fire the hook with journal refs.
        let base = std::env::temp_dir().join(format!("ariadne-agent-feed-{}", std::process::id()));
        let ws = base.join("ws");
        let jdir = base.join("jnl");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&jdir).unwrap();

        let mut reg = ToolRegistry::new();
        reg.register(ToolEntry {
            name: ariadne_exec::PROPOSAL_TOOL_NAME.to_owned(),
            toolset: "exec".to_owned(),
            description: "submit an execution graph proposal".to_owned(),
            parameters: json!({"type": "object"}),
            handler: Some(Arc::new(|_| panic!("proposal must be intercepted before dispatch"))),
        });
        reg.register(ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "read a file".to_owned(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            handler: Some(Arc::new(|a| Ok(format!("content-of-{}", a["path"].as_str().unwrap_or(""))))),
        });
        let reg = Arc::new(reg);

        let coord = Arc::new(ariadne_exec::ExecutionCoordinator::new(
            Arc::clone(&reg),
            ariadne_exec::CoordinatorOptions {
                enabled: true,
                workspace: ws.clone(),
                journal_dir: Some(jdir.clone()),
                grants: vec![ariadne_exec::CapabilityGrant {
                    capability: "fs.read".to_owned(),
                    scope: ws.display().to_string(),
                    issuer: "local_policy".to_owned(),
                    budget: 5,
                    expires_unix: 0,
                }],
                ..Default::default()
            },
        ));

        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let s = Arc::clone(&seen);
        let hook: VerifiedOutcomeHook = Arc::new(move |pr| {
            s.lock()
                .unwrap()
                .push(format!("{}:{}", pr.task_id, pr.task_state));
        });

        // Round 1: malformed proposal -> refused -> never executed -> no feed.
        let mut call_bad = Message::assistant("");
        call_bad.tool_calls = vec![ToolCall {
            id: "b1".to_owned(),
            name: ariadne_exec::PROPOSAL_TOOL_NAME.to_owned(),
            arguments: "{bad}".to_owned(),
        }];
        let llm1 = FakeLlm::boxed(vec![Ok(call_bad), Ok(Message::assistant("done"))]);
        let mut agent1 = Agent::new(llm1, Arc::clone(&reg), "sys", AgentOptions::default());
        agent1.set_execution_coordinator(Arc::clone(&coord));
        agent1.set_verified_outcome_hook(Arc::clone(&hook));
        assert_eq!(agent1.run("feed refused", &mut |_| {}), RunOutcome::Finished);
        assert!(
            seen.lock().unwrap().is_empty(),
            "refused proposals carry no verified outcome"
        );

        // Round 2: valid proposal -> executed + verified -> feed fires with journal refs.
        let good = json!({
            "task": {"requested_outcome": "read", "acceptance_criteria": ["task:all_committed"]},
            "nodes": [{"id": "n1", "tool": "read_file", "arguments": {"path": ws.join("a.txt")}}],
        });
        let mut call_ok = Message::assistant("");
        call_ok.tool_calls = vec![ToolCall {
            id: "g1".to_owned(),
            name: ariadne_exec::PROPOSAL_TOOL_NAME.to_owned(),
            arguments: good.to_string(),
        }];
        let llm2 = FakeLlm::boxed(vec![Ok(call_ok), Ok(Message::assistant("done"))]);
        let mut agent2 = Agent::new(llm2, reg, "sys", AgentOptions::default());
        agent2.set_execution_coordinator(coord);
        agent2.set_verified_outcome_hook(hook);
        assert_eq!(agent2.run("feed accepted", &mut |_| {}), RunOutcome::Finished);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one verified feed: {seen:?}");
        assert!(seen[0].ends_with(":succeeded"), "terminal state must ride along: {}", seen[0]);
        assert!(!seen[0].starts_with(":") && !seen[0].contains(": "), "journal task id present");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn compact_collapses_older_steps_and_reports_estimates() {
        let llm = FakeLlm::boxed(vec![
            Ok(call("echo", r#"{"text":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#)),
            Ok(Message::assistant("done")),
        ]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        assert_eq!(agent.run("go", &mut |_| {}), RunOutcome::Finished);

        let (before, after, changed) = agent.compact();
        assert!(changed);
        assert!(before > 0);
        assert!(after <= before);
        assert_eq!(agent.transcript()[0].role, "system");
        assert_eq!(agent.transcript().last().unwrap().content, "done");
    }

    #[test]
    fn approval_hook_can_deny_tool_execution() {
        let llm = FakeLlm::boxed(vec![
            Ok(call("echo", r#"{"text":"secret"}"#)),
            Ok(Message::assistant("ok")),
        ]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_approval_hook(Arc::new(|name, _| name != "echo"));

        let mut results = Vec::new();
        let outcome = agent.run("go", &mut |ev| {
            if let AgentEvent::ToolResult { ok, output, .. } = ev {
                results.push((ok, output));
            }
        });
        assert_eq!(outcome, RunOutcome::Finished);
        assert_eq!(results.len(), 1);
        assert!(!results[0].0);
        assert!(results[0].1.contains("denied by user"));
    }

    #[test]
    fn run_with_images_attaches_images_to_user_message() {
        let llm = FakeLlm::boxed(vec![Ok(Message::assistant("nice screenshot"))]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        let img = ImageRef {
            digest: "abc123".to_owned(),
            mime: "image/png".to_owned(),
            b64: "iVBORw0KGgo=".to_owned(),
        };
        let outcome = agent.run_with_images("what is this?", vec![img], &mut |_| {});
        assert_eq!(outcome, RunOutcome::Finished);
        assert_eq!(agent.transcript()[1].images.len(), 1);
        assert_eq!(agent.transcript()[1].images[0].digest, "abc123");
    }

    #[test]
    fn redacts_secrets_and_pem_blocks_without_touching_normal_text() {
        let raw = "key=sk-1234567890abcdefghijklmnop gh=ghp_1234567890abcdefghijklmnop aws=AKIAIOSFODNN7EXAMPLE auth: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc\n-----BEGIN RSA PRIVATE KEY-----\nSECRET\n-----END RSA PRIVATE KEY-----\nfn main() {}";
        let out = redact_secrets(raw);
        assert!(!out.contains("sk-1234567890"));
        assert!(!out.contains("ghp_1234567890"));
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!out.contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"));
        assert!(!out.contains("SECRET"));
        assert!(out.contains("[REDACTED]"));
        assert!(out.contains("[REDACTED_PRIVATE_KEY]"));
        assert!(out.contains("Bearer [REDACTED]"));
        assert!(out.contains("fn main() {}"));
    }

    #[test]
    fn soak_hook_fires_only_for_substantive_finished_replies() {
        let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_c = Arc::clone(&seen);
        let long_reply = "This is a substantive completed engineering answer with details.";
        let llm = FakeLlm::boxed(vec![
            Ok(Message::assistant("ok")),
            Ok(Message::assistant(long_reply)),
        ]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_soak_hook(Box::new(move |p, r| {
            seen_c.lock().unwrap().push((p.to_owned(), r.to_owned()));
        }));

        assert_eq!(agent.run("hi", &mut |_| {}), RunOutcome::Finished);
        assert!(seen.lock().unwrap().is_empty());

        assert_eq!(agent.run("explain", &mut |_| {}), RunOutcome::Finished);
        let got = seen.lock().unwrap().clone();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "explain");
        assert_eq!(got[0].1, long_reply);
    }

    #[test]
    fn agent_rebase_updates_epoch_and_preserves_window() {
        let llm = FakeLlm::boxed(vec![
            Ok(Message::assistant("first reply")),
            Ok(Message::assistant("second reply")),
        ]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_window(16_384);
        assert_eq!(agent.window(), 16_384);
        assert_eq!(agent.watermark_pct(), 85);
        assert_eq!(agent.run("q1", &mut |_| {}), RunOutcome::Finished);
        assert_eq!(agent.run("q2", &mut |_| {}), RunOutcome::Finished);
        let (_, _, epoch) = agent.rebase(Some("plan: ship it".to_owned()));
        assert_eq!(epoch, 1);
        assert_eq!(agent.epoch(), 1);
        assert_eq!(agent.transcript()[0].content, "sys");
        assert!(agent.transcript()[1].content.contains("plan: ship it"));
        assert_eq!(agent.transcript().last().unwrap().content, "second reply");
    }

    #[test]
    fn steer_hook_injects_user_prompts_between_tool_rounds() {
        let queued = Arc::new(Mutex::new(vec!["focus on tests only".to_owned()]));
        let q_hook = Arc::clone(&queued);
        let llm = FakeLlm::boxed(vec![
            Ok(call("echo", r#"{"text":"step1"}"#)),
            Ok(Message::assistant("steered reply")),
        ]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_steer_hook(Box::new(move || {
            let mut g = q_hook.lock().unwrap();
            std::mem::take(&mut *g)
        }));

        let mut steered_ev = None;
        let outcome = agent.run("initial task", &mut |ev| {
            if let AgentEvent::Steered(v) = ev {
                steered_ev = Some(v);
            }
        });
        assert_eq!(outcome, RunOutcome::Finished);
        assert_eq!(steered_ev, Some(vec!["focus on tests only".to_owned()]));
        let roles: Vec<&str> = agent.transcript().iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool", "user", "assistant"]);
        assert_eq!(agent.transcript()[4].content, "focus on tests only");
    }
    #[test]
    fn before_final_hook_rides_the_memory_and_asks_once() {
        let llm = FakeLlm::boxed(vec![
            Ok(Message::assistant("draft without memory")),
            Ok(Message::assistant("reply informed by memory")),
        ]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_before_final_hook(Box::new(|| Some("[memory]\nhold this".to_owned())));
        assert_eq!(agent.run("q", &mut |_| {}), RunOutcome::Finished);
        let transcript = agent.transcript();
        let roles: Vec<&str> = transcript.iter().map(|m| m.role.as_str()).collect();
        // the held answer rides, then the model answers again — exactly once
        assert_eq!(roles, ["system", "user", "assistant", "user", "assistant"]);
        assert_eq!(transcript[3].content, "[memory]\nhold this");
        assert_eq!(transcript.last().unwrap().content, "reply informed by memory");
    }
    #[test]
    fn call_observer_sees_every_executed_tool() {
        let seen = Arc::new(Mutex::new(vec![]));
        let s = Arc::clone(&seen);
        let llm = FakeLlm::boxed(vec![
            Ok(call("echo", r#"{"text":"x"}"#)),
            Ok(Message::assistant("done")),
        ]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_call_observer_hook(Box::new(move |name: &str, args: &str, ok: bool| {
            s.lock().unwrap().push((name.to_owned(), args.to_owned(), ok));
        }));
        assert_eq!(agent.run("q", &mut |_| {}), RunOutcome::Finished);
        let got = seen.lock().unwrap().clone();
        assert_eq!(got, vec![("echo".to_owned(), r#"{"text":"x"}"#.to_owned(), true)]);
    }
    #[test]
    fn deep_delivery_hook_rides_between_tool_rounds() {
        let llm = FakeLlm::boxed(vec![
            Ok(call("echo", r#"{"text":"step1"}"#)),
            Ok(Message::assistant("after the note")),
        ]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_deep_delivery_hook(Box::new(|| Some("[memory]\nlanded".to_owned())));
        assert_eq!(agent.run("q", &mut |_| {}), RunOutcome::Finished);
        let transcript = agent.transcript();
        // system, user, assistant(call), tool result, note, final — ahead of the next model call
        assert_eq!(transcript.len(), 6);
        assert_eq!(transcript[4].content, "[memory]\nlanded");
    }
    #[test]
    fn set_llm_hot_swaps_client_while_preserving_transcript() {
        let llm1 = FakeLlm::boxed(vec![Ok(Message::assistant("from first provider"))]);
        let mut agent = Agent::new(llm1, echo_registry(), "sys", AgentOptions::default());
        assert_eq!(agent.run("hi", &mut |_| {}), RunOutcome::Finished);
        assert_eq!(agent.transcript().len(), 3);

        let llm2 = FakeLlm::boxed(vec![Ok(Message::assistant("from second provider"))]);
        agent.set_llm(llm2, false);
        assert_eq!(agent.run("follow up", &mut |_| {}), RunOutcome::Finished);
        assert_eq!(agent.transcript().len(), 5);
        assert_eq!(agent.transcript()[2].content, "from first provider");
        assert_eq!(agent.transcript()[4].content, "from second provider");
    }

    #[test]
    fn falls_back_without_tools_when_server_rejects_tools_param() {
        struct RejectToolsLlm {
            seen_tool_counts: Arc<Mutex<Vec<usize>>>,
        }
        impl LlmClient for RejectToolsLlm {
            fn chat(
                &self,
                _messages: &[Message],
                tools: &[Value],
                _interrupt: &AtomicBool,
                on_event: &mut dyn FnMut(LlmEvent),
            ) -> Result<Message, LlmError> {
                self.seen_tool_counts.lock().unwrap().push(tools.len());
                if !tools.is_empty() {
                    return Err(LlmError::Http {
                        status: 400,
                        body: r#"{"error":{"message":"tools is not supported","type":"invalid_request_error","code":"unsupported_parameter"}}"#.to_owned(),
                    });
                }
                let text = "hello without tools".to_owned();
                on_event(LlmEvent::Content(text.clone()));
                Ok(Message::assistant(text))
            }
            fn model(&self) -> &str {
                "pocketpal"
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let llm = Box::new(RejectToolsLlm {
            seen_tool_counts: Arc::clone(&seen),
        });
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());

        // Turn 1: tries with 1 tool, hits HTTP 400 unsupported_parameter, retries with 0 tools.
        assert_eq!(agent.run("hi", &mut |_| {}), RunOutcome::Finished);
        assert_eq!(*seen.lock().unwrap(), vec![1, 0]);
        assert_eq!(agent.transcript().last().unwrap().content, "hello without tools");

        // Turn 2: remembers tools are unsupported and goes straight to 0 tools.
        assert_eq!(agent.run("again", &mut |_| {}), RunOutcome::Finished);
        assert_eq!(*seen.lock().unwrap(), vec![1, 0, 0]);

        // Switching provider via set_llm resets tools_unsupported so tools are retried.
        let seen2 = Arc::new(Mutex::new(Vec::new()));
        let llm2 = Box::new(RejectToolsLlm {
            seen_tool_counts: Arc::clone(&seen2),
        });
        agent.set_llm(llm2, false);
        assert_eq!(agent.run("new provider", &mut |_| {}), RunOutcome::Finished);
        assert_eq!(*seen2.lock().unwrap(), vec![1, 0]);
    }

    #[test]
    fn blank_length_reply_compacts_and_retries_instead_of_stopping() {
        let mut blank = Message::assistant("");
        blank.reasoning = Some("thinking until window filled...".to_owned());
        blank.finish_reason = Some("length".to_owned());

        let mut ok = Message::assistant("recovered answer");
        ok.finish_reason = Some("stop".to_owned());

        let llm = FakeLlm::boxed(vec![Ok(blank), Ok(ok)]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_window(102_400);
        // Seed prior step so compaction has something to collapse.
        agent.restore_transcript(vec![
            Message::system("sys"),
            Message::user("earlier"),
            Message::assistant("earlier reply"),
        ]);

        let mut events = Vec::new();
        let outcome = agent.run("current question", &mut |ev| events.push(ev));
        assert_eq!(outcome, RunOutcome::Finished);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::WindowAdjusted { .. })));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Content(s) if s == "recovered answer")));
        assert_eq!(agent.transcript().last().unwrap().content, "recovered answer");
        // Blank reply must never be pushed onto the tape.
        assert!(
            agent
                .transcript()
                .iter()
                .all(|m| !(m.role == "assistant" && m.content.is_empty() && m.tool_calls.is_empty()))
        );
    }

    #[test]
    fn cut_reply_with_finish_reason_length_continues() {
        let mut cut = Message::assistant("part one ");
        cut.finish_reason = Some("length".to_owned());
        let mut rest = Message::assistant("part two");
        rest.finish_reason = Some("stop".to_owned());

        let llm = FakeLlm::boxed(vec![Ok(cut), Ok(rest)]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        let mut events = Vec::new();
        assert_eq!(agent.run("write", &mut |ev| events.push(ev)), RunOutcome::Finished);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Content(s) if s == "part one ")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Content(s) if s == "part two")));
    }

    #[test]
    fn emits_live_tape_updated_during_multi_step_turn() {
        struct MetricToolLlm(Mutex<VecDeque<(Message, CallMetrics)>>);
        impl LlmClient for MetricToolLlm {
            fn chat(
                &self,
                _messages: &[Message],
                _tools: &[Value],
                _interrupt: &AtomicBool,
                on_event: &mut dyn FnMut(LlmEvent),
            ) -> Result<Message, LlmError> {
                let (m, metrics) = self.0.lock().unwrap().pop_front().unwrap();
                on_event(LlmEvent::Metrics(metrics));
                if !m.content.is_empty() {
                    on_event(LlmEvent::Content(m.content.clone()));
                }
                Ok(m)
            }
            fn model(&self) -> &str {
                "fake"
            }
        }

        let mut tc = Message::assistant("");
        tc.tool_calls.push(ToolCall {
            id: "c1".to_owned(),
            name: "echo".to_owned(),
            arguments: r#"{"text":"hi"}"#.to_owned(),
        });
        let llm = Box::new(MetricToolLlm(Mutex::new(VecDeque::from([
            (
                tc,
                CallMetrics {
                    prompt_tokens: 42_000,
                    completion_tokens: 500,
                    ..CallMetrics::default()
                },
            ),
            (
                Message::assistant("done"),
                CallMetrics {
                    prompt_tokens: 43_000,
                    completion_tokens: 100,
                    ..CallMetrics::default()
                },
            ),
        ]))));
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_window(102_400);

        let mut snapshots = Vec::new();
        assert_eq!(
            agent.run("go", &mut |ev| {
                if let AgentEvent::TapeUpdated(s) = ev {
                    snapshots.push(s);
                }
            }),
            RunOutcome::Finished
        );
        assert!(snapshots.len() >= 3);
        assert!(snapshots.iter().any(|s| s.tokens >= 42_500 && s.tokens < 43_100));
        assert_eq!(snapshots.last().unwrap().tokens, 43_100);
    }

    #[test]
    fn set_max_iterations_allows_values_above_256() {
        let llm = FakeLlm::boxed(vec![]);
        let mut agent = Agent::new(llm, echo_registry(), "sys", AgentOptions::default());
        agent.set_max_iterations(6_400);
        assert_eq!(agent.max_iterations(), 6_400);
        agent.set_max_iterations(0);
        assert_eq!(agent.max_iterations(), 1);
    }
}
