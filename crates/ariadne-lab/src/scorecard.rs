//! Pure scorecard folding over journal records — the lab's only source of truth. No I/O here:
//! records arrive from [`ariadne_exec::scan_records`], and everything downstream is arithmetic.

use std::collections::BTreeMap;

use ariadne_exec::{JournalEntryKind, JournalRecord};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScoreCard {
    /// Records folded (all kinds).
    pub records: usize,
    /// NodeCompleted entries with status "succeeded".
    pub completed_ok: usize,
    /// NodeCompleted entries with any other status.
    pub completed_failed: usize,
    /// NodeVerified entries.
    pub verified: usize,
    /// NodeCheckFailed entries.
    pub check_failed: usize,
    /// Mean duration_ms across NodeCompleted entries; 0.0 when there are none.
    pub mean_duration_ms: f64,
    /// Fraction of repeated node_ids whose artifact hashes agree (None counts as agreement);
    /// 1.0 when no node ran more than once.
    pub artifact_stability: f64,
}

impl ScoreCard {
    /// Share of completions that succeeded; 0.0 with no completions.
    pub fn quality(&self) -> f64 {
        let total = self.completed_ok + self.completed_failed;
        if total == 0 {
            0.0
        } else {
            self.completed_ok as f64 / total as f64
        }
    }

    /// Verified / (verified + check-failed); `None` when no verifier evidence exists.
    pub fn verifier_pass_rate(&self) -> Option<f64> {
        let total = self.verified + self.check_failed;
        if total == 0 {
            None
        } else {
            Some(self.verified as f64 / total as f64)
        }
    }
}

/// Fold every record into one card (the experiment-wide view). Pure.
pub fn score(records: &[JournalRecord]) -> ScoreCard {
    let mut card = ScoreCard {
        records: records.len(),
        ..ScoreCard::default()
    };
    let mut durations: Vec<u64> = Vec::new();
    // node_id → the artifact hashes seen across its completions, for the stability check.
    let mut by_node: BTreeMap<&str, Vec<Option<&str>>> = BTreeMap::new();
    for rec in records {
        match &rec.kind {
            JournalEntryKind::NodeCompleted {
                node_id,
                status,
                duration_ms,
                artifact_hash,
                ..
            } => {
                if status == "succeeded" {
                    card.completed_ok += 1;
                } else {
                    card.completed_failed += 1;
                }
                durations.push(*duration_ms);
                by_node
                    .entry(node_id.as_str())
                    .or_default()
                    .push(artifact_hash.as_deref());
            }
            JournalEntryKind::NodeVerified { .. } => card.verified += 1,
            JournalEntryKind::NodeCheckFailed { .. } => card.check_failed += 1,
            _ => {}
        }
    }
    if !durations.is_empty() {
        let sum: u64 = durations.iter().sum();
        card.mean_duration_ms = sum as f64 / durations.len() as f64;
    }
    let mut multi = 0usize;
    let mut consistent = 0usize;
    for hashes in by_node.values() {
        if hashes.len() < 2 {
            continue;
        }
        multi += 1;
        let first = hashes[0];
        if hashes.iter().all(|h| *h == first) {
            consistent += 1;
        }
    }
    card.artifact_stability = if multi == 0 {
        1.0
    } else {
        consistent as f64 / multi as f64
    };
    card
}

/// Fold only `candidate`'s own records (its completions and verifier verdicts). Barriers carry
/// no single node id and stay out of the per-candidate view. Pure.
pub fn score_candidate(records: &[JournalRecord], candidate: &str) -> ScoreCard {
    let mine: Vec<JournalRecord> = records
        .iter()
        .filter(|rec| match &rec.kind {
            JournalEntryKind::NodeCompleted { node_id, .. } => node_id == candidate,
            JournalEntryKind::NodeVerified { node_id, .. } => node_id == candidate,
            JournalEntryKind::NodeCheckFailed { node_id, .. } => node_id == candidate,
            _ => false,
        })
        .cloned()
        .collect();
    score(&mine)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(kind: JournalEntryKind) -> JournalRecord {
        JournalRecord {
            seq: 1,
            ts_unix: 0,
            task_id: "t".into(),
            prev_hash: String::new(),
            hash: String::new(),
            kind,
        }
    }

    fn completed(id: &str, status: &str, ms: u64, artifact: Option<&str>) -> JournalRecord {
        rec(JournalEntryKind::NodeCompleted {
            node_id: id.into(),
            tool: "lab".into(),
            status: status.into(),
            duration_ms: ms,
            artifact_hash: artifact.map(str::to_owned),
        })
    }

    #[test]
    fn folds_counts_rates_and_mean() {
        let records = vec![
            rec(JournalEntryKind::BatchStarted {
                node_count: 2,
                source_revision: "x".into(),
            }),
            completed("a", "succeeded", 100, None),
            completed("b", "failed", 300, None),
            rec(JournalEntryKind::NodeVerified {
                node_id: "a".into(),
                adapters_passed: 2,
                duration_ms: 5,
            }),
            rec(JournalEntryKind::NodeCheckFailed {
                node_id: "b".into(),
                adapter: "build".into(),
                reason: "nope".into(),
            }),
        ];
        let card = score(&records);
        assert_eq!(card.records, 5);
        assert_eq!((card.completed_ok, card.completed_failed), (1, 1));
        assert_eq!((card.verified, card.check_failed), (1, 1));
        assert!((card.mean_duration_ms - 200.0).abs() < 1e-9);
        assert!((card.quality() - 0.5).abs() < 1e-9);
        assert!((card.verifier_pass_rate().unwrap() - 0.5).abs() < 1e-9);
        assert!((card.artifact_stability - 1.0).abs() < 1e-9);
    }

    #[test]
    fn empty_ledger_defaults() {
        let card = score(&[]);
        assert_eq!(card.records, 0);
        assert_eq!(card.quality(), 0.0);
        assert_eq!(card.verifier_pass_rate(), None);
        assert!((card.artifact_stability - 1.0).abs() < 1e-9);
    }

    #[test]
    fn artifact_stability_flags_conflicting_reruns() {
        let same = vec![
            completed("a", "succeeded", 1, Some("h1")),
            completed("a", "succeeded", 2, Some("h1")),
        ];
        assert!((score(&same).artifact_stability - 1.0).abs() < 1e-9);

        let conflicting = vec![
            completed("a", "succeeded", 1, Some("h1")),
            completed("a", "succeeded", 2, Some("h2")),
        ];
        assert!((score(&conflicting).artifact_stability - 0.0).abs() < 1e-9);

        let none_agrees = vec![
            completed("a", "succeeded", 1, None),
            completed("a", "succeeded", 2, None),
        ];
        assert!((score(&none_agrees).artifact_stability - 1.0).abs() < 1e-9);
    }

    #[test]
    fn candidate_view_filters_foreign_records() {
        let records = vec![
            completed("a", "succeeded", 10, None),
            completed("b", "failed", 20, None),
        ];
        let card = score_candidate(&records, "a");
        assert_eq!(card.records, 1);
        assert_eq!(card.completed_ok, 1);
        assert_eq!(card.completed_failed, 0);
    }
}
