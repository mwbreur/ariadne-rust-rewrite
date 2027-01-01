// crates/ariadne-know/src/deep.rs — the deep-recall orchestrator (issue #95).
//
// Parity port of upstream ITERFORM/Ariadne RC-0.3.0:
//   - `src/context/recall.cpp`  Recaller::run (one wide recall cut into layers; graph walks)
//   - `src/know/router.cpp`     wait_for / await_deep / patience_ms / note_latency / take_carry / late
//   - `src/context/engine.cpp`  before_final (deep_required wait, re-answer once), end_turn prefetch
//   - `src/know/trigger.cpp`    asks_about_the_past (the temporal wait cue list)
//
// The rewrite delegates memory to the Mazemaker pod over MCP, so every leg is a pod call behind the
// small `Pod` trait below; tests drive it with a fake. Documented implementation-level differences
// (docs/PARITY_MATRIX.md §95):
//   - upstream runs the three graph walks on parallel threads; here they run sequentially inside the
//     one deep job (same calls, same caps — only wall time differs).
//   - upstream gates delivery on remaining turn-token room (`left >= 100`); the rewrite delivers
//     whenever something landed (no per-turn token ledger yet), carry still caps at 3.
//   - the memory head's "router is sure" gate (catalogue offer/mass machinery) reduces here to the
//     upstream `open_score` floor on the top curated row: score >= 0.40, one primary-key read.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::recall::{
    Hit, RECALL_FLOOR, is_bookkeeping, layer_of, parse_hits, partition, recall_context, render_layers,
    render_memory_head,
};

/// One pod verb: tool name + arguments -> the tool's text answer. A call that fails is a warn, never
/// a crash: every leg degrades to "nothing to say".
// 'static so the deep job's thread can own an Arc<P> (std::thread::spawn requires it).
pub trait Pod: Send + Sync + 'static {
    fn call(&self, tool: &str, args: Value) -> Result<String, String>;
}

/// The deep leg's configuration. Defaults are the upstream ones (`default_config.cpp`, `policy.hpp`).
#[derive(Debug, Clone)]
pub struct DeepConfig {
    /// rows one recall brings back (Recaller limit).
    pub limit: usize,
    /// how much of each row ONE recall brings back (memory.recall_chars).
    pub max_chars: usize,
    /// a turn start waits UP TO this long for the pod's recall (knowledge.deep_ms).
    pub deep_ms: u64,
    /// ... and this long when the question is about the past; also the CEILING measured patience climbs
    /// to (knowledge.deep_recall_ms) and the before-final budget.
    pub deep_recall_ms: u64,
    /// the pod's recall block room, in tokens (knowledge.budget.deep_tokens).
    pub deep_tokens: usize,
    /// the turn's total room (knowledge.budget.max_turn_tokens).
    pub max_turn_tokens: usize,
    /// at most this many shift recalls per turn (knowledge.mid_turn.shift_deep_per_turn).
    pub shift_deep_per_turn: usize,
    /// ask the pod about the work in flight when a turn ends with an open ledger.
    pub proactive: bool,
    /// the memory is owed to the turn that asked: wait before finalizing.
    pub deep_required: bool,
}

impl Default for DeepConfig {
    fn default() -> Self {
        Self {
            limit: 24,
            max_chars: 2_400,
            deep_ms: 8_000,
            deep_recall_ms: 20_000,
            deep_tokens: 6_500,
            max_turn_tokens: 4_000,
            shift_deep_per_turn: 2,
            proactive: true,
            deep_required: true,
        }
    }
}

impl DeepConfig {
    /// The block's room is the deep leg's own (deep_tokens), bounded by what the turn can still take
    /// (upstream router.cpp: chars = clamp(min(deep_tokens, max(left, 600)) * 4, 2400, 20000)).
    pub fn budget_chars(&self, left_tokens: usize) -> usize {
        let n = self.deep_tokens.min(left_tokens.max(600)) * 4;
        n.clamp(2_400, 20_000)
    }
}

/// The note prefixes the harness itself attaches to a carried answer (upstream take_carry, verbatim).
pub const BETWEEN_TURNS_NOTE: &str =
    "[Recalled between turns, about the work this session has in flight -- background, not an answer to the question just asked.]\n";
pub const ANSWERED_LATE_NOTE: &str =
    "[Answered late: the recall for an earlier question in this session, which the pod could not answer in time. It is background about this work, not an answer to what was just asked.]\n";

/// The instruction appended when a held answer lands before the draft becomes final (engine.cpp).
pub const HELD_INSTRUCTION: &str = "[The memory's answer above landed after your reply: it was asked for this question and the turn waited for it. Read it. If it changes anything, answer again with it; if not, give the final answer again in full -- the reply after this note is the one the operator reads.]";
/// The instruction appended when a late answer is ready only after the draft (engine.cpp).
pub const LATE_INSTRUCTION: &str = "[The memory's answer above arrived after your reply. If it changes anything, answer again with it; if not, give the final answer again in full -- the reply after this note is the one the operator reads.]";

/// Does the question ask about the past (trigger.cpp cue list)? A temporal question gets the longer
/// wait: "what did we decide ..." deserves the pod's full room.
pub fn asks_about_the_past(text: &str) -> bool {
    const CUES: &[&str] = &[
        "remember", "recall", "earlier", "last time", "previous", "we did", "we decided", "we talked",
        "what was", "what did", "why did", "how did we", "did we", "had we", "erinner", "frueher",
        "früher", "letzte", "damals", "was war", "wie war", "haben wir", "hatten wir", "wann war",
        "bisher", "yesterday", "gestern", "last week",
    ];
    let t = text.to_lowercase();
    CUES.iter().any(|c| t.contains(c))
}

/// What one deep job produced: the rendered context block (preamble + layers, neutralized), the ids
/// injected, the wall time in ms and the row counts for the "◈" summary line.
#[derive(Debug, Clone, Default)]
pub struct DeepResult {
    pub block: String,
    pub ids: Vec<u64>,
    pub ms: f64,
    pub hits: usize,
    pub linked: usize,
    pub facts: usize,
}

impl DeepResult {
    pub fn is_empty(&self) -> bool {
        self.block.trim().is_empty()
    }
    /// The status line's shape (upstream late(): "N recalled · L linked · F facts · ... · X.Xs").
    pub fn summary(&self, tail: &str) -> String {
        format!("{} recalled · {} linked · {} facts · {} · {:.1}s", self.hits, self.linked, self.facts, tail, self.ms / 1000.0)
    }
}

/// A finished job ready to be handed to the model.
#[derive(Debug, Clone)]
pub struct Delivery {
    /// The note as it rides onto the tape: carried answers keep their harness prefix; a held same-turn
    /// answer rides bare (upstream late()).
    pub note: String,
    pub summary: String,
    pub kind: DeliveryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryKind {
    /// Held: the turn waited for it before finalizing.
    Held,
    /// Late: a job that landed and is handed over as the answer completes.
    Late,
    Carried,
}

struct Inflight {
    done: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<DeepResult>>>,
    handle: JoinHandle<()>,
    proactive: bool,
    delivered: bool,
}

/// The per-turn deep-recall state machine. One turn at a time; a job that does not land in time rides
/// the carry queue to the next turn (cap 3, oldest dropped).
pub struct DeepRecall<P: Pod> {
    pod: Arc<P>,
    cfg: DeepConfig,
    /// smoothed pod latency (3/4 EMA): one outlier must not set the deadline for the session.
    last_ms: i64,
    /// what this turn already waited at its start counts against the before-final budget.
    waited_ms: u64,
    answered_again: bool,
    shift_deeps: usize,
    inflight: Option<Inflight>,
    carry: Vec<(DeepResult, bool)>, // (result, proactive)
}

impl<P: Pod> DeepRecall<P> {
    pub fn new(pod: Arc<P>, cfg: DeepConfig) -> Self {
        Self { pod, cfg, last_ms: 0, waited_ms: 0, answered_again: false, shift_deeps: 0, inflight: None, carry: Vec::new() }
    }

    pub fn cfg(&self) -> &DeepConfig {
        &self.cfg
    }

    /// Per-turn reset (upstream TurnStarted signal): the shift budget, the waited clock and the
    /// once-per-turn re-answer all start fresh; a finished job from an earlier turn joins the carry.
    pub fn new_turn(&mut self) {
        self.shift_deeps = 0;
        self.waited_ms = 0;
        self.answered_again = false;
        self.harvest_inflight(false);
    }

    /// Run the whole pipeline synchronously (tests use this directly).
    pub fn run_pipeline(&self, query: &str, in_window: &HashSet<u64>, earlier: &[u64], budget_chars: usize) -> DeepResult {
        pipeline(self.pod.as_ref(), self.cfg(), query, in_window, earlier, budget_chars)
    }

    /// Issue one deep job on its own thread (upstream: the deep leg's own thread, so this is the pod's
    /// room, not the turn's). A finished job from before joins the carry first.
    pub fn issue(&mut self, query: &str, in_window: &HashSet<u64>, earlier: &[u64], budget_chars: usize, proactive: bool) {
        self.harvest_inflight(false);
        let pod = Arc::clone(&self.pod);
        let cfg = self.cfg.clone();
        let done = Arc::new(AtomicBool::new(false));
        let slot: Arc<Mutex<Option<DeepResult>>> = Arc::new(Mutex::new(None));
        let q = query.to_owned();
        let iw = in_window.clone();
        let e = earlier.to_owned();
        let done_c = Arc::clone(&done);
        let slot_c = Arc::clone(&slot);
        let handle = std::thread::spawn(move || {
            let result = pipeline(pod.as_ref(), &cfg, &q, &iw, &e, budget_chars);
            *slot_c.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
            done_c.store(true, Ordering::Release);
        });
        self.inflight = Some(Inflight { done, slot, handle, proactive, delivered: false });
    }

    /// Turn start: issue the job and wait UP TO the patience for it. The wait stretches to what this
    /// pod has shown it needs (last answer's clock + a quarter of margin), never below the configured
    /// base, never above deep_recall_ms. Returns the result when it landed in time; otherwise the job
    /// stays in flight and rides late().
    pub fn turn_start(&mut self, query: &str, in_window: &HashSet<u64>, earlier: &[u64], cancelled: Option<Arc<AtomicBool>>) -> Option<DeepResult> {
        self.new_turn();
        let budget = self.cfg.budget_chars(self.cfg.max_turn_tokens);
        self.issue(query, in_window, earlier, budget, false);
        let base = if asks_about_the_past(query) { self.cfg.deep_recall_ms } else { self.cfg.deep_ms };
        let wait = base.max(self.patience_ms().max(0) as u64).min(self.cfg.deep_recall_ms);
        let t0 = Instant::now();
        if let Some(job) = &self.inflight
            && !job.done.load(Ordering::Acquire)
        {
            self.wait_for(job, wait, cancelled.as_ref());
            self.waited_ms = t0.elapsed().as_millis() as u64;
        }
        self.harvest_inflight(true)
    }

    fn harvest_inflight(&mut self, this_turn: bool) -> Option<DeepResult> {
        let job = self.inflight.take()?;
        if !job.done.load(Ordering::Acquire) {
            // still running: keep the handle parked so it is joined when the process winds down
            self.inflight = Some(Inflight { done: job.done, slot: job.slot, handle: job.handle, proactive: job.proactive, delivered: false });
            return None;
        }
        let result = job.slot.lock().unwrap_or_else(|p| p.into_inner()).take();
        match result {
            Some(r) if !r.is_empty() => {
                self.note_latency(r.ms as i64);
                if this_turn {
                    Some(r)
                } else {
                    self.push_carry((r, job.proactive));
                    None
                }
            }
            _ => None, // it answered, and the maze had nothing to say: spent
        }
    }

    fn push_carry(&mut self, entry: (DeepResult, bool)) {
        self.carry.push(entry);
        if self.carry.len() > 3 {
            self.carry.remove(0); // oldest dropped
        }
    }

    /// Parked until the job lands, the deadline passes or the turn is cancelled; 20 ms slices are how
    /// often a cancel is looked for (upstream wait_for).
    fn wait_for(&self, job: &Inflight, wait_ms: u64, cancelled: Option<&Arc<AtomicBool>>) -> u64 {
        let t0 = Instant::now();
        loop {
            if job.done.load(Ordering::Acquire) || cancelled.is_some_and(|c| c.load(Ordering::Acquire)) {
                break;
            }
            if t0.elapsed().as_millis() as u64 >= wait_ms {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        t0.elapsed().as_millis() as u64
    }

    /// The measured patience: last answer's own clock + a quarter of margin, clamped to the ceiling.
    pub fn patience_ms(&self) -> i64 {
        if self.last_ms <= 0 {
            return 0;
        }
        let need = self.last_ms + self.last_ms / 4;
        need.clamp(0, self.cfg.deep_recall_ms as i64)
    }

    fn note_latency(&mut self, ms: i64) {
        if ms <= 0 {
            return;
        }
        // smoothed: one outlier must not set the deadline for the rest of the session
        self.last_ms = if self.last_ms > 0 { (3 * self.last_ms + ms) / 4 } else { ms };
    }

    /// The memory is owed to this turn, not to the next one (deep_required). A turn that ends without
    /// a tool call never reaches the round where a late answer would be handed over, so the engine asks
    /// here before the model's draft becomes the answer: wait out the rest of the past-question budget
    /// (what the turn start already waited counts), then deliver what landed. Once per turn; nothing
    /// for a turn whose recall was delivered, found nothing, or was never asked.
    pub fn await_deep(&mut self, cancelled: Option<Arc<AtomicBool>>) -> Option<Delivery> {
        if !self.cfg.deep_required || self.answered_again {
            return None;
        }
        let pending = self.inflight.as_ref().is_some_and(|j| !j.done.load(Ordering::Acquire) || !j.delivered);
        if !pending {
            // nothing in flight for this turn: an answer may still be lying ready
            let d = self.late();
            if d.is_some() {
                self.answered_again = true;
            }
            return d;
        }
        let left = self.cfg.deep_recall_ms.saturating_sub(self.waited_ms);
        if left > 0 && self.inflight.as_ref().is_some_and(|j| !j.done.load(Ordering::Acquire)) {
            // borrow dance: wait_for takes &Inflight, wait_for is a &self method — fine on the take()d copy below
            let job = self.inflight.take().unwrap();
            let waited = self.wait_for(&job, left, cancelled.as_ref());
            self.waited_ms += waited;
            self.inflight = Some(job);
        }
        if self.inflight.as_ref().is_some_and(|j| !j.done.load(Ordering::Acquire)) {
            return None; // still not here: it rides the next turn
        }
        // waited for it this turn and it landed: Held (the engine's re-answer instruction), not Late
        let mut d = self.late();
        if let Some(ref mut x) = d
            && x.kind == DeliveryKind::Late
        {
            x.kind = DeliveryKind::Held;
        }
        if d.is_some() {
            self.answered_again = true;
        }
        d
    }

    /// What is ready to be handed over now: a job that landed for THIS turn (bare note — upstream
    /// late()), else the carry queue (prefixed notes). An earlier turn's unclaimed job joins the carry
    /// instead of being spent on this turn as somebody else's number.
    pub fn late(&mut self) -> Option<Delivery> {
        if let Some(job) = &self.inflight
            && job.done.load(Ordering::Acquire)
            && !job.delivered
        {
            let result = job.slot.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(r) = result {
                if r.is_empty() {
                    self.inflight = None; // answered, nothing there: spent
                    return self.take_carry();
                }
                self.note_latency(r.ms as i64);
                self.inflight.as_mut().unwrap().delivered = true;
                return Some(Delivery { note: r.block.clone(), summary: r.summary("late"), kind: DeliveryKind::Late });
            }
        }
        self.take_carry()
    }

    fn take_carry(&mut self) -> Option<Delivery> {
        while let Some((r, proactive)) = self.carry.first().cloned() {
            self.carry.remove(0);
            if r.block.trim().is_empty() {
                continue; // it answered, and the maze had nothing to say: spent
            }
            self.note_latency(r.ms as i64);
            let note = format!("{}{}", if proactive { BETWEEN_TURNS_NOTE } else { ANSWERED_LATE_NOTE }, r.block);
            return Some(Delivery { note, summary: r.summary("carried"), kind: DeliveryKind::Carried });
        }
        None
    }

    /// End of turn: the answer for the NEXT question, asked while nothing is waiting on it. The open
    /// ledger is the most concrete statement of what this session is working on, and the question just
    /// answered is the best guess at the one coming; a pod two machines away needs the head start.
    pub fn end_turn_prefetch(&mut self, question: &str, open_ledger: &str) {
        if !self.cfg.proactive || open_ledger.trim().is_empty() {
            return;
        }
        let mut q = question.to_owned();
        let working: String = open_ledger.trim().chars().take(300).collect();
        if !working.is_empty() {
            if !q.is_empty() {
                q.push('\n');
            }
            q.push_str(&format!("working on: {working}"));
        }
        let budget = self.cfg.budget_chars(self.cfg.max_turn_tokens);
        self.issue(&q, &HashSet::new(), &[], budget, true);
    }

    /// A mid-turn shift: ask the pod about the new terms WITHOUT a wait — the answer lands with a later
    /// round (upstream ShiftTrigger: wait_ms = 0), bounded per turn. Only called while this turn's own
    /// recall is not pending (the caller guards through deep_pending()).
    pub fn maybe_shift(&mut self, fresh: &str, anchor_question: &str) -> bool {
        if self.shift_deeps >= self.cfg.shift_deep_per_turn || fresh.trim().is_empty() {
            return false;
        }
        self.shift_deeps += 1;
        let mut q = fresh.to_owned();
        if !anchor_question.is_empty() {
            let anchor: String = anchor_question.trim().chars().take(300).collect();
            q.push_str(&format!("\nwhile working on: {anchor}"));
        }
        // the hint room, not the turn's whole room
        let budget = self.cfg.budget_chars(self.cfg.max_turn_tokens / 4);
        self.issue(&q, &HashSet::new(), &[], budget, false);
        true
    }

    /// Is this turn's own recall still in flight and unanswered? (the shift guard)
    pub fn deep_pending(&self) -> bool {
        self.inflight.as_ref().is_some_and(|j| !j.done.load(Ordering::Acquire) || !j.delivered)
    }

    pub fn carry_len(&self) -> usize {
        self.carry.len()
    }
}

/// The whole pipeline, as one function over any pod: ONE wide recall cut into layers here (the pod's
/// order inside a layer is its rank), the graph walks out from what was written on purpose, and the
/// render under budget. Every pod failure degrades to "nothing to say" — recall went with the turn.
pub fn pipeline<P: Pod>(pod: &P, cfg: &DeepConfig, query: &str, in_window: &HashSet<u64>, earlier: &[u64], budget_chars: usize) -> DeepResult {
    let t0 = Instant::now();
    let mut out = DeepResult::default();
    if query.trim().is_empty() {
        return out;
    }
    // ONE wide recall, cut into layers here.
    let args = json!({ "query": query, "limit": cfg.limit, "max_chars": cfg.max_chars, "rerank": false });
    let rows = match pod.call("mazemaker_recall", args) {
        Ok(text) => parse_hits(&text),
        Err(_) => Vec::new(),
    };
    // the intent gates the earlier-session layer (temporal questions only).
    let intent = pod
        .call("mazemaker_classify_intent", json!({ "query": query }))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .map(|v| {
            if v.is_string() {
                v.as_str().unwrap_or("").to_owned()
            } else {
                v.get("intent").and_then(Value::as_str).unwrap_or("").to_owned()
            }
        })
        .unwrap_or_default();

    let p = partition(&rows, in_window);
    // the graph walks out from what was written on purpose; failing that, from the best row of any kind
    let mut roots: Vec<u64> = Vec::new();
    for h in &p.knowledge {
        if roots.len() < 2 {
            roots.push(h.id);
        }
    }
    if roots.is_empty() {
        for v in [&p.skills, &p.chains, &p.episodes] {
            if roots.is_empty() && !v.is_empty() {
                roots.push(v[0].id);
            }
        }
    }
    // the graph around it: neighbours of the roots (up to 4), extracted facts per root, and — for a
    // temporal question — the session's own earlier turns. Sequential here; upstream parallel.
    let mut seen_ids: BTreeSet<u64> = in_window.iter().copied().collect();
    for h in p.knowledge.iter().chain(p.skills.iter()).chain(p.chains.iter()).chain(p.episodes.iter()) {
        seen_ids.insert(h.id);
    }
    let mut linked_ids: Vec<u64> = Vec::new();
    for root in &roots {
        if linked_ids.len() >= 4 {
            break;
        }
        let Ok(text) = pod.call("mazemaker_think", json!({ "memory_id": root, "depth": 2 })) else {
            continue;
        };
        for a in parse_hits(&text) {
            if seen_ids.contains(&a.id) || layer_of(&a.label) == crate::recall::Layer::Skill || is_bookkeeping(&a.label) {
                continue;
            }
            if linked_ids.contains(&a.id) {
                continue;
            }
            linked_ids.push(a.id);
            if linked_ids.len() == 4 {
                break;
            }
        }
    }
    let linked = get_rows(pod, &linked_ids);
    let mut facts: Vec<Hit> = p.podfacts.clone();
    for root in &roots {
        if let Ok(text) = pod.call("mazemaker_afe_facts", json!({ "source_id": root, "limit": 3 })) {
            facts.extend(parse_hits(&text));
        }
    }
    let mut before: Vec<Hit> = Vec::new();
    if intent == "temporal" && !earlier.is_empty() {
        let n = earlier.len().min(3);
        before = get_rows(pod, &earlier[earlier.len() - n..]);
    }

    let mut rendered = render_layers(&p, &linked, &facts, &before, budget_chars);
    // the memory head: a curated row the recall is sure of is READ to the model, not pointed at —
    // the one piece of the maze's knowledge that is in the FIRST call of a turn whatever the pod's latency.
    if let Some(top) = p.knowledge.first()
        && top.score >= RECALL_FLOOR
        && let Some(body) = get_rows(pod, &[top.id]).into_iter().next()
        && !body.content.is_empty()
    {
        let head = render_memory_head(top, &body.content);
        rendered.block = format!("{head}{}", rendered.block);
    }
    out.block = recall_context(&rendered.block);
    out.ids = rendered.ids;
    out.hits = rendered.hits;
    out.linked = rendered.linked;
    out.facts = rendered.facts;
    out.ms = t0.elapsed().as_secs_f64() * 1000.0;
    out
}

fn get_rows<P: Pod>(pod: &P, ids: &[u64]) -> Vec<Hit> {
    let mut out = Vec::new();
    for chunk in ids.chunks(25) {
        // the tool takes 25 per call
        if let Ok(text) = pod.call("mazemaker_get", json!({ "memory_ids": chunk })) {
            out.extend(parse_hits(&text));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// A fake pod: scripted answers per tool, recorded calls.
    struct FakePod {
        replies: StdMutex<Vec<(String, Value)>>,
        script: StdMutex<std::collections::BTreeMap<String, String>>,
        fail: StdMutex<BTreeSet<String>>,
    }

    impl FakePod {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                replies: StdMutex::new(Vec::new()),
                script: StdMutex::new(std::collections::BTreeMap::new()),
                fail: StdMutex::new(BTreeSet::new()),
            })
        }
        fn set(&self, tool: &str, reply: &str) {
            self.script.lock().unwrap().insert(tool.to_owned(), reply.to_owned());
        }
        fn make_fails(&self, tool: &str) {
            self.fail.lock().unwrap().insert(tool.to_owned());
        }
        fn calls(&self) -> Vec<(String, Value)> {
            self.replies.lock().unwrap().clone()
        }
    }

    impl Pod for FakePod {
        fn call(&self, tool: &str, args: Value) -> Result<String, String> {
            self.replies.lock().unwrap().push((tool.to_owned(), args.clone()));
            if self.fail.lock().unwrap().contains(tool) {
                return Err(format!("pod: {tool} failed"));
            }
            if tool == "mazemaker_get" {
                // the real pod answers per requested id; synthesize so layers and heads are distinguishable
                let ids: Vec<u64> = args["memory_ids"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_default();
                let known: std::collections::BTreeMap<u64, (String, String)> = [
                    (10u64, ("decision:keep".to_owned(), "the decision body in full".to_owned())),
                    (20, ("fact:linked".to_owned(), "neighbour".to_owned())),
                    (30, ("afe:atomic".to_owned(), "extracted fact".to_owned())),
                ]
                .into_iter()
                .collect();
                let rows: Vec<Value> = ids
                    .iter()
                    .map(|id| {
                        let (label, content) = known.get(id).cloned().unwrap_or_else(|| (format!("note:{id}"), format!("content of row {id}")));
                        json!({"found": true, "memory": {"id": id, "label": label, "content": content}})
                    })
                    .collect();
                return Ok(json!({"count": rows.len(), "results": rows}).to_string());
            }
            Ok(self.script.lock().unwrap().get(tool).cloned().unwrap_or_else(|| "{\"count\":0,\"results\":[]}".to_owned()))
        }
    }

    fn recall_rows() -> String {
        r#"{"count":4,"results":[
            {"id": 10, "label": "decision:keep", "content": "the decision body", "similarity": 0.66},
            {"id": 11, "label": "fact:port", "content": "port 8080 is the pod", "similarity": 0.55},
            {"id": 12, "label": "auto:reasoning:s:1", "content": "we reasoned thus", "similarity": 0.5},
            {"id": 13, "label": "auto:turn:s:2", "content": "what was said", "similarity": 0.45}
        ]}"#.to_owned()
    }

    fn default_pod() -> Arc<FakePod> {
        let pod = FakePod::new();
        pod.set("mazemaker_recall", &recall_rows());
        pod.set("mazemaker_classify_intent", "\"factual\"");
        pod.set("mazemaker_think", r#"{"count":1,"results":[{"id": 20, "label": "fact:linked", "content": "neighbour", "activation": 0.5}]}"#);
        pod.set("mazemaker_afe_facts", r#"{"count":1,"results":[{"id": 30, "label": "afe:atomic", "content": "extracted fact", "salience": 0.6}]}"#);
        pod.set("mazemaker_get", r#"{"count":1,"results":[{"id": 10, "memory": {"id": 10, "label": "decision:keep", "content": "the decision body in full"}}]}"#);
        pod
    }

    fn window(ids: &[u64]) -> HashSet<u64> {
        ids.iter().copied().collect()
    }

    #[test]
    fn pipeline_layers_a_wide_recall_into_the_block() {
        let pod = default_pod();
        let dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        let out = dr.run_pipeline("what is the pod port", &window(&[]), &[], 10_000);
        // the inner body: recall_context's preamble, then the layers
        assert!(out.block.contains("[System note:"));
        assert!(out.block.contains("Knowledge (written down on purpose"));
        assert!(out.block.contains("#10 [decision:keep]"));
        assert!(out.block.contains("How this was reasoned through before"));
        assert!(out.block.contains("#12")); // the reasoning row rides its own layer
        assert!(out.block.contains("Connected in the graph"));
        assert!(out.block.contains("#20 [fact:linked]"));
        assert!(out.block.contains("Extracted facts"));
        assert!(out.block.contains("#30 [afe:atomic]"));
        // the recall asked for the upstream breadth: 24 rows, 2400 chars, no rerank
        let calls = pod.calls();
        let recall = calls.iter().find(|(t, _)| t == "mazemaker_recall").unwrap();
        assert_eq!(recall.1["limit"], 24);
        assert_eq!(recall.1["max_chars"], 2400);
        assert_eq!(recall.1["rerank"], false);
    }

    #[test]
    fn memory_head_is_read_not_pointed_at() {
        let pod = default_pod();
        let dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        let out = dr.run_pipeline("what did we decide about the pod", &window(&[]), &[], 10_000);
        assert!(out.block.contains("memory opened for you — #10 [decision:keep]"));
        assert!(out.block.contains("<memory id=\"10\""));
        assert!(pod.calls().iter().any(|(t, a)| t == "mazemaker_get" && a["memory_ids"][0].as_u64() == Some(10)));
    }

    #[test]
    fn temporal_question_pulls_earlier_session_rows() {
        let pod = default_pod();
        pod.set("mazemaker_classify_intent", "\"temporal\"");
        let dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        let out = dr.run_pipeline("what did we do earlier", &window(&[]), &[100, 101, 102, 103], 10_000);
        assert!(out.block.contains("Earlier in this session"));
        // the last three ids only (cap 3) — the get calls include the head read for #10 first
        let gets: Vec<Vec<u64>> = pod
            .calls()
            .iter()
            .filter(|(t, _)| t == "mazemaker_get")
            .map(|(_, a)| a["memory_ids"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect())
            .collect();
        assert!(gets.contains(&vec![101u64, 102, 103]));
    }

    #[test]
    fn non_temporal_question_does_not_pull_history() {
        let pod = default_pod(); // intent "factual"
        let dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        let out = dr.run_pipeline("what is the port", &window(&[]), &[100], 10_000);
        assert!(!out.block.contains("Earlier in this session"));
    }

    #[test]
    fn window_rows_and_floor_are_dropped() {
        let pod = default_pod();
        let dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        let out = dr.run_pipeline("x", &window(&[10, 12]), &[], 10_000);
        assert!(!out.block.contains("#10 [decision:keep]")); // on the tape already
        assert!(!out.block.contains("#12")); // reasoning row also in window
        assert!(out.block.contains("#11"));
    }

    #[test]
    fn pod_failures_degrade_to_nothing_said() {
        let pod = default_pod();
        pod.make_fails("mazemaker_recall");
        let dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        let out = dr.run_pipeline("x", &window(&[]), &[], 10_000);
        assert!(out.is_empty());
        // enrich failures do not kill the block when recall answers
        let pod2 = default_pod();
        pod2.make_fails("mazemaker_think");
        pod2.make_fails("mazemaker_afe_facts");
        let dr2 = DeepRecall::new(pod2, DeepConfig::default());
        let out2 = dr2.run_pipeline("x", &window(&[]), &[], 10_000);
        assert!(out2.block.contains("#10")); // knowledge still rides
        assert!(!out2.block.contains("Connected in the graph"));
    }

    #[test]
    fn empty_query_asks_nothing() {
        let pod = default_pod();
        let dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        let out = dr.run_pipeline("   ", &window(&[]), &[], 10_000);
        assert!(out.is_empty());
        assert!(pod.calls().is_empty());
    }

    #[test]
    fn turn_start_waits_and_lands() {
        let pod = default_pod();
        let mut dr = DeepRecall::new(pod.clone(), DeepConfig { deep_ms: 5_000, ..Default::default() });
        let got = dr.turn_start("what is the pod port", &window(&[]), &[], None);
        assert!(got.is_some());
        assert!(got.unwrap().block.contains("#10"));
    }

    /// A pod whose every call takes `delay`: exercises patience, carry and cancellation for real.
    struct SlowPod {
        delay: Duration,
    }
    impl Pod for SlowPod {
        fn call(&self, tool: &str, _args: Value) -> Result<String, String> {
            std::thread::sleep(self.delay);
            match tool {
                "mazemaker_recall" => Ok(recall_rows()),
                "mazemaker_classify_intent" => Ok("\"factual\"".to_owned()),
                _ => Ok("{\"count\":0,\"results\":[]}".to_owned()),
            }
        }
    }

    #[test]
    fn a_slow_pod_rides_the_carry_to_the_next_turn() {
        // "what is the pod port" carries no temporal cue: the base wait is deep_ms.
        let slow = Arc::new(SlowPod { delay: Duration::from_millis(100) });
        let mut dr = DeepRecall::new(slow, DeepConfig { deep_ms: 20, deep_recall_ms: 40, ..Default::default() });
        let got = dr.turn_start("what is the pod port", &window(&[]), &[], None);
        assert!(got.is_none()); // patience (20 ms) exhausted: nothing attached this turn
        assert!(dr.deep_pending());
        std::thread::sleep(Duration::from_millis(1_500)); // the job lands while no turn waits on it
        dr.new_turn();
        let d = dr.late().expect("carried answer");
        assert_eq!(d.kind, DeliveryKind::Carried);
        assert!(d.note.starts_with(ANSWERED_LATE_NOTE));
    }

    #[test]
    fn await_deep_waits_out_the_budget_and_holds_the_answer() {
        let slow = Arc::new(SlowPod { delay: Duration::from_millis(120) });
        let mut dr = DeepRecall::new(slow, DeepConfig { deep_ms: 10, deep_recall_ms: 2_000, ..Default::default() });
        // no temporal cue ("we decided" would set the base wait to the full past-question budget)
        dr.turn_start("the pod port number", &window(&[]), &[], None);
        assert!(dr.deep_pending());
        let d = dr.await_deep(None).expect("held answer");
        assert_eq!(d.kind, DeliveryKind::Held); // waited for it this turn: bare note, re-answer instruction
        // once per turn: nothing owed a second time
        assert!(dr.await_deep(None).is_none());
    }

    #[test]
    fn cancellation_ends_the_wait() {
        let slow = Arc::new(SlowPod { delay: Duration::from_secs(30) });
        let mut dr = DeepRecall::new(slow, DeepConfig { deep_ms: 10, deep_recall_ms: 30_000, ..Default::default() });
        dr.turn_start("what is it", &window(&[]), &[], None);
        let cancel = Arc::new(AtomicBool::new(false));
        let c = Arc::clone(&cancel);
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            c.store(true, Ordering::Release);
        });
        let t0 = Instant::now();
        dr.await_deep(Some(Arc::clone(&cancel)));
        assert!(t0.elapsed() < Duration::from_secs(5)); // the cancel cut the wait short
        h.join().unwrap();
    }

    #[test]
    fn deep_required_false_never_holds_the_answer() {
        let slow = Arc::new(SlowPod { delay: Duration::from_millis(120) });
        let mut dr = DeepRecall::new(slow, DeepConfig { deep_ms: 10, deep_recall_ms: 2_000, deep_required: false, ..Default::default() });
        dr.turn_start("what is it", &window(&[]), &[], None);
        assert!(dr.await_deep(None).is_none());
    }

    #[test]
    fn end_turn_prefetch_carries_the_between_turns_note() {
        let pod = default_pod();
        let mut dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        dr.end_turn_prefetch("the question just answered", "- [>] fix the parser");
        // no wait at turn end: the job rides; next turn it is delivered as background
        std::thread::sleep(Duration::from_millis(50));
        dr.new_turn();
        let d = dr.late().expect("prefetch carried");
        assert_eq!(d.kind, DeliveryKind::Carried);
        assert!(d.note.starts_with(BETWEEN_TURNS_NOTE), "the between-turns prefix, not the answered-late one");
        // the query carries the open ledger as "working on: ..."
        let calls = pod.calls();
        let issued = calls.iter().find(|(t, _)| t == "mazemaker_recall").unwrap();
        assert!(issued.1["query"].as_str().unwrap().contains("working on: - [>] fix the parser"));
    }

    #[test]
    fn end_turn_prefetch_is_off_without_an_open_ledger() {
        let pod = default_pod();
        let mut dr = DeepRecall::new(pod.clone(), DeepConfig::default());
        dr.end_turn_prefetch("question", "");
        assert!(pod.calls().is_empty()); // nothing to be proactive about
    }

    #[test]
    fn shift_recalls_are_bounded_per_turn() {
        let pod = default_pod();
        let mut dr = DeepRecall::new(pod, DeepConfig { shift_deep_per_turn: 2, ..Default::default() });
        assert!(dr.maybe_shift("now the quadlet files", "working on the parser"));
        assert!(dr.maybe_shift("and the systemd units", "working on the parser"));
        assert!(!dr.maybe_shift("a third one", "working on the parser")); // bounded
        dr.new_turn();
        assert!(dr.maybe_shift("fresh again", "")); // the budget is per turn
    }

    #[test]
    fn patience_smooths_toward_what_the_pod_shows() {
        let pod = default_pod();
        let mut dr = DeepRecall::new(pod, DeepConfig { deep_recall_ms: 20_000, ..Default::default() });
        assert_eq!(dr.patience_ms(), 0); // nothing measured yet
        dr.note_latency(4_000);
        assert_eq!(dr.patience_ms(), 5_000); // last clock + a quarter
        dr.note_latency(100_000); // an outlier: smoothed, and clamped to the ceiling
        assert!(dr.patience_ms() <= 20_000);
    }

    #[test]
    fn asks_about_the_past_reads_the_cue_list() {
        assert!(asks_about_the_past("what did WE decide yesterday"));
        assert!(asks_about_the_past("wann war das"));
        assert!(!asks_about_the_past("fix the parser now"));
    }

    #[test]
    fn budget_chars_follows_the_upstream_formula() {
        let cfg = DeepConfig::default();
        // min(6500, max(4000, 600)) * 4 = 16000
        assert_eq!(cfg.budget_chars(4_000), 16_000);
        // a small room floors at 2400
        assert_eq!(cfg.budget_chars(0), 2_400);
        // deep_tokens is the cap, and the clamp ceiling holds
        assert_eq!(cfg.budget_chars(100_000), 20_000);
    }

    #[test]
    fn carry_caps_at_three_oldest_dropped() {
        let mut dr: DeepRecall<FakePod> = DeepRecall::new(FakePod::new(), DeepConfig::default());
        for i in 0..5 {
            dr.carry.push((DeepResult { block: format!("row {i}"), ..Default::default() }, false));
            if dr.carry.len() > 3 {
                dr.carry.remove(0);
            }
        }
        assert_eq!(dr.carry_len(), 3);
    }
}