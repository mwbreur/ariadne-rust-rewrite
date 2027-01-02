//! Verified-outcome ingestion for the learning pipeline (W17 Phase 4, issue #94).
//!
//! Upstream contract (`docs/PLAN-AUTONOMOUS-LOOP.md` §7): only VERIFIED task
//! outcomes enter the learn pipeline, and a record without a verification
//! reference (journal task id + graph digest) is rejected at ingestion —
//! unverified model claims never become experience. Detection stays
//! deterministic; drafts ride the existing safety path (`Reviewer`, probation
//! stamping, kill switch, daily caps).
//!
//! Deliberate deviation (documented in PARITY_MATRIX §7): the feed runs
//! #117: ingestion runs on a dedicated consumer thread behind a bounded queue
//! sink ([`VerifiedOutcomeSink`]) — drop-on-full, never blocking the agent
//! thread. The push-only invariant (I9) still holds: only the producer side
//! calls in, and the consumer never pulls from the agent.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::author::{DraftOutcome, DraftSkill, SkillSink, category_for};
use crate::{LearnError, Ledger};

/// One evaluated acceptance criterion as the round result carries it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriterionResult {
    pub criterion: String,
    pub ok: bool,
    pub evidence: String,
}

/// A verified task outcome from an execution-fabric round (upstream
/// `TaskTerminal` + `TaskCheckPassed`/`TaskCheckFailed` with evidence).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedTaskOutcome {
    /// Journal task id — half of the mandatory verification reference.
    pub task_id: String,
    /// Whole-graph digest anchoring the accepted revision — the other half.
    pub graph_digest: String,
    /// Terminal task state: succeeded / partial / failed / cancelled.
    pub task_state: String,
    /// Per-criterion evaluation entries with evidence.
    pub criteria: Vec<CriterionResult>,
    /// Tools the round used, for category derivation.
    pub tools: Vec<String>,
}

impl VerifiedTaskOutcome {
    /// Ingestion gate (upstream §7 constraint 6 / A21): without a verification
    /// reference the record is not experience and must be rejected.
    pub fn has_verification_reference(&self) -> bool {
        !self.task_id.trim().is_empty() && !self.graph_digest.trim().is_empty()
    }

    fn signature_material(&self) -> String {
        let mut crits: Vec<String> =
            self.criteria.iter().map(|c| c.criterion.trim().to_owned()).collect();
        crits.sort();
        let mut tools: Vec<String> =
            self.tools.iter().map(|t| t.trim().to_owned()).collect();
        tools.sort();
        format!("{}|{}|{}", self.task_state.trim(), crits.join(","), tools.join(","))
    }

    /// Deterministic 16-hex signature of the outcome pattern (A23: same
    /// detection → same draft, byte for byte).
    pub fn signature(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.signature_material().as_bytes());
        let digest = h.finalize();
        let mut out = String::new();
        for b in &digest[..8] {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }
}

/// Author a candidate skill draft from a verified outcome. Returns `None`
/// when the record carries no verification reference — callers must use
/// [`ingest_verified_outcome`], which turns that into an ingestion error.
pub fn author_task_outcome(o: &VerifiedTaskOutcome) -> Option<DraftSkill> {
    if !o.has_verification_reference() {
        return None;
    }
    let failed: Vec<&CriterionResult> = o.criteria.iter().filter(|c| !c.ok).collect();
    let kind = if o.task_state == "succeeded" && failed.is_empty() {
        "strategy"
    } else {
        "failure-cause"
    };
    let sig = o.signature();
    // NOTE: the prefix must not contain the literal sequence "sk-" — the
    // reviewer's secret-like heuristic (prefix "sk-" + >=8 token chars) would
    // otherwise reject every draft ("ta-sk-strategy..." trips it).
    let name = format!("taskout-{kind}-{sig}");
    let category = category_for(&o.tools);

    let description = if kind == "strategy" {
        format!(
            "Verified workflow strategy for a completed execution-fabric task ({})",
            short(&o.task_id)
        )
    } else {
        let first = failed.first().map(|c| c.criterion.as_str()).unwrap_or("task criteria");
        format!("Recovery pattern for verified task failure on '{first}'")
    };

    let mut tags: Vec<String> = vec!["learned".to_owned(), kind.to_owned()];
    for t in &o.tools {
        let clean: String = t
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !clean.is_empty() && clean.len() <= 24 && !tags.contains(&clean) {
            tags.push(clean);
        }
        if tags.len() >= 6 {
            break;
        }
    }

    let mut triggers: Vec<String> = Vec::new();
    for c in failed.iter().take(3) {
        let t = c.criterion.trim().to_owned();
        if !t.is_empty() && !triggers.contains(&t) {
            triggers.push(t);
        }
    }
    if triggers.is_empty() {
        triggers.push(format!("task:{}", o.task_state.trim()));
    }

    let mut body = String::new();
    body.push_str(&format!("# {name}\n\n{description}.\n\n"));
    body.push_str("## Prerequisites\n- An enabled execution fabric with a durable journal and the tools used below granted.\n\n");
    body.push_str("## Observed Criteria\n");
    for c in &o.criteria {
        let status = if c.ok { "pass" } else { "fail" };
        body.push_str(&format!(
            "- [{status}] `{}` — {}\n",
            c.criterion.trim(),
            c.evidence.trim()
        ));
    }
    if o.criteria.is_empty() {
        body.push_str("- (no acceptance criteria were evaluated)\n");
    }
    body.push_str("\n## Decision Rules\n");
    if kind == "strategy" {
        body.push_str("- Re-propose this graph shape for the same requested outcome; committed nodes replay from the journal and are never re-executed.\n");
    } else {
        body.push_str("- Before re-proposing, address every failed criterion above; a replacement node may target the failed node via `replaces`.\n");
    }
    body.push_str("\n## Counterexamples\n- Unverified model claims are never stored: this draft exists only because the journal carries the verification reference below.\n\n");
    body.push_str("## Recovery\n");
    body.push_str(&format!(
        "- Resume the task with `resume_task_id` pointing at `{}`; committed nodes are immutable and replay without side effects.\n",
        o.task_id.trim()
    ));
    body.push_str("\n## Regression Tests\n- Re-run the proposal and confirm the terminal state matches the recorded criteria outcomes before crediting this skill.\n\n");
    body.push_str("## Journal Reference\n");
    body.push_str(&format!(
        "- task: `{}`\n- graph digest: `{}`\n",
        o.task_id.trim(),
        o.graph_digest.trim()
    ));

    Some(DraftSkill {
        name,
        category,
        description,
        tags,
        triggers,
        body,
        source_kind: kind.to_owned(),
    })
}

fn short(s: &str) -> String {
    s.trim().chars().take(8).collect()
}

/// Ingest a verified outcome into the probation pipeline (A19–A22). The
/// ingestion gate rejects records without a verification reference; policy
/// skips (disabled authoring, kill switch, daily cap, review rejection) are
/// reported as [`DraftOutcome::Skipped`].
pub fn ingest_verified_outcome(
    o: &VerifiedTaskOutcome,
    skills_root: &Path,
    learn_dir: &Path,
    author_enabled: bool,
    max_drafts_per_day: usize,
    now_unix: u64,
) -> Result<DraftOutcome, LearnError> {
    if !o.has_verification_reference() {
        return Err(LearnError::IngestionRejected(format!(
            "verified outcome for task '{}' lacks a graph digest reference",
            o.task_id.trim()
        )));
    }
    if !author_enabled {
        return Ok(DraftOutcome::Skipped("learn.author is disabled".to_owned()));
    }
    let Some(draft) = author_task_outcome(o) else {
        return Ok(DraftOutcome::Skipped("outcome carries no authorable content".to_owned()));
    };
    std::fs::create_dir_all(learn_dir).map_err(|source| LearnError::Io {
        path: learn_dir.display().to_string(),
        source,
    })?;
    let ledger = Ledger::open_shared(learn_dir)?;
    SkillSink::write_draft(
        skills_root,
        learn_dir,
        &ledger,
        &draft,
        author_enabled,
        max_drafts_per_day,
        now_unix,
    )
}

/// #117 — bounded queue sink. Upstream RC-0.3.0 pushes verified outcomes into
/// an async queue sink consumed by the learn thread; ingesting on the producer
/// (agent) thread put ledger IO latency into every tool round. The push-only
/// invariant (I9) still holds here: only the producer side calls in, and the
/// consumer never pulls from the agent.
pub const SINK_CAPACITY: usize = 64;

/// Producer handle plus a dedicated consumer thread running
/// [`ingest_verified_outcome`]. `try_send` is O(1) and non-blocking (bounded
/// channel, drop-on-full), so the agent thread never waits on ledger IO. The
/// consumer thread ends when every sender drops; [`VerifiedOutcomeSink::completed`]
/// reports that exit so callers/tests can prove no thread leak.
pub struct VerifiedOutcomeSink {
    tx: std::sync::mpsc::SyncSender<VerifiedTaskOutcome>,
    dropped: Arc<std::sync::atomic::AtomicUsize>,
    consumed: Arc<std::sync::atomic::AtomicUsize>,
    done: Arc<std::sync::atomic::AtomicBool>,
}

impl VerifiedOutcomeSink {
    /// Spawn the consumer thread. `capacity` bounds the queue; excess outcomes
    /// are dropped by [`VerifiedOutcomeSink::try_send`], never queued behind it.
    pub fn spawn(
        skills_root: std::path::PathBuf,
        learn_dir: std::path::PathBuf,
        author_enabled: bool,
        max_drafts_per_day: usize,
        capacity: usize,
    ) -> Self {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (tx, rx) = std::sync::mpsc::sync_channel(capacity.max(1));
        let dropped = Arc::new(AtomicUsize::new(0));
        let consumed = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let (c_consumed, c_done) = (consumed.clone(), done.clone());
        std::thread::Builder::new()
            .name("ariadne-learn-sink".to_owned())
            .spawn(move || {
                // Blocks only this consumer thread; `iter` ends when every sender drops.
                for o in rx.iter() {
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    match ingest_verified_outcome(
                        &o,
                        &skills_root,
                        &learn_dir,
                        author_enabled,
                        max_drafts_per_day,
                        now_unix,
                    ) {
                        Ok(_) => {
                            c_consumed.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => eprintln!("ariadne: verified-outcome sink ingest rejected: {e}"),
                    }
                }
                c_done.store(true, Ordering::SeqCst);
            })
            .expect("spawn ariadne-learn-sink consumer thread");
        Self { tx, dropped, consumed, done }
    }

    /// Non-blocking producer-side push. Returns false when the bounded queue is
    /// full or the consumer exited — outcomes are dropped, never queued behind
    /// agent-thread IO. Safe to call from any thread, including the agent loop.
    pub fn try_send(&self, o: VerifiedTaskOutcome) -> bool {
        match self.tx.try_send(o) {
            Ok(()) => true,
            Err(_) => {
                self.dropped.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            }
        }
    }

    /// `(consumed, dropped)` counters for observability and tests.
    pub fn counters(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering;
        (
            self.consumed.load(Ordering::SeqCst),
            self.dropped.load(Ordering::SeqCst),
        )
    }

    /// True once the consumer thread drained and exited (all senders dropped).
    pub fn completed(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Shared exit flag — survives `drop(self)`, so callers can wait for the
    /// consumer to finish after releasing their sender.
    pub fn exit_signal(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.done.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "ariadne-learn-task-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sink_consumes_verified_outcomes_off_the_producer_thread() {
        // #117 — the producer push returns immediately; ingestion happens on
        // the consumer thread, proven by the consumed counter appearing later.
        let root = temp_root("sink");
        let skills = root.join("skills");
        let learn = root.join("learn");
        let sink = VerifiedOutcomeSink::spawn(skills, learn, true, 10, 8);
        let o = outcome("succeeded", &[("task:all_committed", true)]);
        let started = std::time::Instant::now();
        assert!(sink.try_send(o), "first push must queue");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(250),
            "producer push must not wait on ledger IO"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sink.counters().0 == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(sink.counters().0, 1, "consumer must ingest the outcome");
    }

    #[test]
    fn sink_push_never_blocks_when_the_consumer_is_busy() {
        // #117 — bounded queue with drop-on-full: a burst of pushes against a
        // consumer doing real ledger writes stays O(1) per push on the producer.
        let root = temp_root("sinkbusy");
        let skills = root.join("skills");
        let learn = root.join("learn");
        let sink = VerifiedOutcomeSink::spawn(skills, learn, true, 10_000, 4);
        let started = std::time::Instant::now();
        let mut accepted = 0;
        for i in 0..200usize {
            let mut o = outcome("succeeded", &[("task:all_committed", true)]);
            o.task_id = format!("t-{i}");
            if sink.try_send(o) {
                accepted += 1;
            }
        }
        let elapsed = started.elapsed();
        assert!(
            (1..=200).contains(&accepted),
            "some pushes must queue, got {accepted}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "200 non-blocking pushes took {elapsed:?} — the producer waited on ingest"
        );
    }

    #[test]
    fn sink_consumer_exits_when_all_senders_drop() {
        // No thread leak: releasing every sender ends the consumer cleanly.
        let root = temp_root("sinkexit");
        let sink = VerifiedOutcomeSink::spawn(root.join("skills"), root.join("learn"), false, 1, 2);
        let done = sink.exit_signal();
        assert!(!done.load(Ordering::SeqCst), "consumer starts alive");
        drop(sink);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(done.load(Ordering::SeqCst), "consumer must exit when senders drop");
    }

    fn outcome(state: &str, criteria: &[(&str, bool)]) -> VerifiedTaskOutcome {
        VerifiedTaskOutcome {
            task_id: "t-1234".to_owned(),
            graph_digest: "ab12cd34ef56aa77".to_owned(),
            task_state: state.to_owned(),
            criteria: criteria
                .iter()
                .map(|(c, ok)| CriterionResult {
                    criterion: c.to_string(),
                    ok: *ok,
                    evidence: "evidence".to_owned(),
                })
                .collect(),
            tools: vec!["read_file".to_owned()],
        }
    }

    #[test]
    fn ingestion_gate_rejects_records_without_verification_reference() {
        // A21 — unverified claims never enter the pipeline.
        let root = temp_root("gate");
        let mut o = outcome("succeeded", &[("task:all_committed", true)]);
        o.graph_digest.clear();
        let err = ingest_verified_outcome(
            &o,
            &root.join("skills"),
            &root.join("learn"),
            true,
            3,
            1_000,
        )
        .unwrap_err();
        assert!(
            matches!(err, LearnError::IngestionRejected(_)),
            "gate must reject missing verification reference: {err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verified_success_produces_strategy_candidate_in_probation() {
        // A20 + A22 — success → strategy candidate, stamped probation.
        let root = temp_root("succ");
        let skills = root.join("skills");
        let learn = root.join("learn");
        let o = outcome("succeeded", &[("task:all_committed", true)]);
        match ingest_verified_outcome(&o, &skills, &learn, true, 3, 1_000).unwrap() {
            DraftOutcome::Written(path) => {
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(text.contains("state: probation"), "A22: probation stamping");
                assert!(text.contains("origin: learned"));
                assert!(
                    text.contains("taskout-strategy-"),
                    "strategy candidate name expected, got {path:?}"
                );
                assert!(
                    text.contains("t-1234") && text.contains("ab12cd34ef56aa77"),
                    "journal reference must be cited in the draft"
                );
            }
            DraftOutcome::Skipped(reason) => {
                panic!("expected a written draft, skipped: {reason}");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verified_failure_produces_failure_cause_candidate() {
        // A19 — failed task → failure-cause candidate carrying the criteria.
        let root = temp_root("fail");
        let skills = root.join("skills");
        let learn = root.join("learn");
        let o = outcome(
            "partial",
            &[("task:all_committed", false), ("invariant:file_exists:out.txt", false)],
        );
        match ingest_verified_outcome(&o, &skills, &learn, true, 3, 2_000).unwrap() {
            DraftOutcome::Written(path) => {
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(
                    text.contains("taskout-failure-cause-"),
                    "failure-cause candidate name expected, got {path:?}"
                );
                assert!(text.contains("state: probation"));
                assert!(text.contains("invariant:file_exists:out.txt"));
            }
            DraftOutcome::Skipped(reason) => {
                panic!("expected a written draft, skipped: {reason}");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn authoring_is_deterministic_byte_for_byte() {
        // A23 — same detection → same draft, wherever it lands.
        let r1 = temp_root("det1");
        let r2 = temp_root("det2");
        let o = outcome("succeeded", &[("result:n1:ok", true)]);
        let p1 = ingest_verified_outcome(&o, &r1.join("skills"), &r1.join("learn"), true, 3, 5_000)
            .unwrap();
        let p2 = ingest_verified_outcome(&o, &r2.join("skills"), &r2.join("learn"), true, 3, 5_000)
            .unwrap();
        match (p1, p2) {
            (DraftOutcome::Written(a), DraftOutcome::Written(b)) => {
                assert_eq!(
                    std::fs::read_to_string(&a).unwrap(),
                    std::fs::read_to_string(&b).unwrap(),
                    "identical detection must produce byte-identical drafts"
                );
            }
            _ => panic!("both runs must write a draft"),
        }
        let _ = std::fs::remove_dir_all(&r1);
        let _ = std::fs::remove_dir_all(&r2);
    }
}