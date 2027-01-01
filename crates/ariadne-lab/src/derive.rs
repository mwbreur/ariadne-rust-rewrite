//! Hypothesis derivation from verified execution history (W17 Phase 5, issue #94).
//!
//! Upstream contract (`docs/PLAN-AUTONOMOUS-LOOP.md` §8): hypotheses are derived
//! from journaled bottlenecks and MUST cite the bottleneck's event seq; derivation
//! is a pure fold over journal bytes — no cached summaries. This is the minimal
//! `ariadne lab derive`: it folds `TaskCheckFailed` / `NodeCheckFailed` records
//! into deterministic, seq-cited hypotheses. Publishing them as journaled
//! experiment events is tracked as a follow-up issue (deviation documented in
//! PARITY_MATRIX §7).

use std::collections::BTreeMap;
use std::path::Path;

use ariadne_exec::{JournalEntryKind, scan_records};

use crate::LabError;

/// One derived hypothesis: a recurring verified bottleneck with its evidence trail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BottleneckHypothesis {
    /// Normalized bottleneck signature (deterministic grouping key).
    pub signature: String,
    /// Human-readable pattern description.
    pub pattern: String,
    /// Journal event seqs citing the bottleneck (A25 — evidence trail).
    pub cites: Vec<u64>,
    /// Tasks whose rounds produced this bottleneck, in first-seen order.
    pub task_ids: Vec<String>,
    /// Suggested improvement direction for a lab candidate.
    pub suggestion: String,
}

/// Pure fold over journal bytes (A25/A29 determinism): every failed acceptance
/// criterion and every failed node check becomes one seq-cited hypothesis.
/// Output order is the deterministic signature order (BTreeMap).
pub fn derive(journal_dir: &Path) -> Result<Vec<BottleneckHypothesis>, LabError> {
    let records = scan_records(journal_dir).map_err(LabError::Journal)?;
    let mut groups: BTreeMap<String, BottleneckHypothesis> = BTreeMap::new();
    for rec in &records {
        let (signature, pattern, suggestion) = match &rec.kind {
            JournalEntryKind::TaskCheckFailed { criterion, .. } => (
                format!("criterion:{}", criterion.trim()),
                format!("recurring failed acceptance criterion '{}'", criterion.trim()),
                "Add a prerequisite or recovery step addressing this criterion before re-proposing the task graph.".to_owned(),
            ),
            JournalEntryKind::NodeCheckFailed { node_id, adapter, reason } => (
                format!("node-check:{node_id}:{adapter}"),
                format!("node '{node_id}' failed its check via {adapter}: {reason}"),
                "Fix or replace the failing node before the graph can commit; journaled committed nodes replay without side effects.".to_owned(),
            ),
            _ => continue,
        };
        let entry = groups.entry(signature.clone()).or_insert_with(|| BottleneckHypothesis {
            signature: signature.clone(),
            pattern,
            cites: Vec::new(),
            task_ids: Vec::new(),
            suggestion,
        });
        entry.cites.push(rec.seq);
        if !entry.task_ids.contains(&rec.task_id) {
            entry.task_ids.push(rec.task_id.clone());
        }
    }
    Ok(groups.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ariadne_exec::{Durability, Journal};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_journal(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "ariadne-lab-derive-{tag}-{}-{n}",
            std::process::id()
        ));
        let jdir = dir.join("journal");
        std::fs::create_dir_all(&jdir).unwrap();
        (dir, jdir)
    }

    #[test]
    fn hypotheses_cite_journaled_bottleneck_seqs() {
        // A25 — two rounds failing the same criterion fold into one hypothesis
        // that cites both event seqs.
        let (_dir, jdir) = temp_journal("cites");
        let mut journal = Journal::open(&jdir).unwrap();
        for task in ["t-a", "t-b"] {
            journal
                .append(
                    task,
                    JournalEntryKind::TaskCheckFailed {
                        verification_id: format!("{task}:task-v"),
                        criterion: "invariant:file_exists:out.txt".to_owned(),
                        evidence: "missing file".to_owned(),
                        verifier: "task_criteria".to_owned(),
                    },
                    Durability::Buffered,
                )
                .unwrap();
        }
        drop(journal);

        let hyps = derive(&jdir).unwrap();
        assert_eq!(hyps.len(), 1, "same criterion folds into one hypothesis");
        let h = &hyps[0];
        assert_eq!(h.cites.len(), 2, "A25: both bottleneck seqs must be cited");
        assert_eq!(h.task_ids, vec!["t-a".to_owned(), "t-b".to_owned()]);
        assert!(h.pattern.contains("invariant:file_exists:out.txt"));
        // A29 — the fold is deterministic over identical bytes.
        assert_eq!(derive(&jdir).unwrap(), hyps);
        let _ = std::fs::remove_dir_all(_dir);
    }

    #[test]
    fn node_check_failures_become_hypotheses_too() {
        let (_dir, jdir) = temp_journal("node");
        let mut journal = Journal::open(&jdir).unwrap();
        journal
            .append(
                "t-n",
                JournalEntryKind::NodeCheckFailed {
                    node_id: "n1".to_owned(),
                    adapter: "shell".to_owned(),
                    reason: "exit code 2".to_owned(),
                },
                Durability::Buffered,
            )
            .unwrap();
        drop(journal);

        let hyps = derive(&jdir).unwrap();
        assert_eq!(hyps.len(), 1);
        let h = &hyps[0];
        assert_eq!(h.signature, "node-check:n1:shell");
        assert_eq!(h.cites.len(), 1);
        assert_eq!(h.task_ids, vec!["t-n".to_owned()]);
        let _ = std::fs::remove_dir_all(_dir);
    }

    #[test]
    fn clean_journals_derive_nothing() {
        let (_dir, jdir) = temp_journal("clean");
        // Empty journal dir: no records, no hypotheses, no error.
        let hyps = derive(&jdir).unwrap();
        assert!(hyps.is_empty());
        let _ = std::fs::remove_dir_all(_dir);
    }
}