//! Hypothesis derivation and publication from verified execution history (W17 Phase 5, #94, #118).
//!
//! Upstream contract (`docs/PLAN-AUTONOMOUS-LOOP.md` §8): hypotheses are derived
//! from journaled bottlenecks and MUST cite the bottleneck's event seq; derivation
//! is a pure fold over journal bytes — no cached summaries. [`derive_and_publish`]
//! journals each hypothesis as a durable, hash-chained `ExperimentProposed` event,
//! and [`load_proposed_experiments`] + [`proposed_to_candidate_seeds`] feed them
//! back into `ariadne lab run --from-journal`.

use std::collections::BTreeMap;
use std::path::Path;

use ariadne_exec::{Durability, Journal, JournalEntryKind, RecoveryStatus, scan_records};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::LabError;
use crate::corpus::Candidate;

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

/// A published `ExperimentProposed` journal event ready to seed a lab candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedExperiment {
    pub seq: u64,
    pub experiment_id: String,
    pub signature: String,
    pub pattern: String,
    pub cited_seqs: Vec<u64>,
    pub task_ids: Vec<String>,
    pub suggestion: String,
}

/// Deterministic, path-safe experiment identifier derived from a bottleneck signature.
pub fn deterministic_experiment_id(signature: &str) -> String {
    let digest = Sha256::digest(signature.as_bytes());
    let mut hex = String::with_capacity(12);
    for b in &digest[..6] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("exp-{hex}")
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

/// Derive bottleneck hypotheses from `source_journal_dir` and durably publish
/// each new `(signature, cited_seqs)` pair as an `ExperimentProposed` WAL event
/// in `target_journal_dir`. Refuses tampered/blocked source or target journals.
pub fn derive_and_publish(
    source_journal_dir: &Path,
    target_journal_dir: &Path,
) -> Result<Vec<ProposedExperiment>, LabError> {
    // Pure fold first: torn/tampered source bytes fail immediately without writing anything.
    let hypotheses = derive(source_journal_dir)?;
    let src_report = Journal::verify_and_recover(source_journal_dir).map_err(LabError::Journal)?;
    if let RecoveryStatus::BlockedForOperator { reason } = src_report.status {
        return Err(LabError::State(format!(
            "source journal blocked for operator: {reason} — publication refused"
        )));
    }
    if hypotheses.is_empty() {
        return Ok(Vec::new());
    }

    let mut existing: BTreeMap<(String, Vec<u64>), ProposedExperiment> = BTreeMap::new();
    if target_journal_dir.exists() {
        let tgt_report =
            Journal::verify_and_recover(target_journal_dir).map_err(LabError::Journal)?;
        if let RecoveryStatus::BlockedForOperator { reason } = tgt_report.status {
            return Err(LabError::State(format!(
                "target journal blocked for operator: {reason} — publication refused"
            )));
        }
        for rec in scan_records(target_journal_dir).map_err(LabError::Journal)? {
            if let JournalEntryKind::ExperimentProposed {
                experiment_id,
                signature,
                pattern,
                cited_seqs,
                task_ids,
                suggestion,
            } = rec.kind
            {
                existing.insert(
                    (signature.clone(), cited_seqs.clone()),
                    ProposedExperiment {
                        seq: rec.seq,
                        experiment_id,
                        signature,
                        pattern,
                        cited_seqs,
                        task_ids,
                        suggestion,
                    },
                );
            }
        }
    }

    let mut journal = Journal::open(target_journal_dir).map_err(LabError::Journal)?;
    let mut published = Vec::with_capacity(hypotheses.len());
    for h in hypotheses {
        let key = (h.signature.clone(), h.cites.clone());
        if let Some(prev) = existing.get(&key) {
            published.push(prev.clone());
            continue;
        }
        let experiment_id = deterministic_experiment_id(&h.signature);
        let rec = journal
            .append(
                &experiment_id,
                JournalEntryKind::ExperimentProposed {
                    experiment_id: experiment_id.clone(),
                    signature: h.signature.clone(),
                    pattern: h.pattern.clone(),
                    cited_seqs: h.cites.clone(),
                    task_ids: h.task_ids.clone(),
                    suggestion: h.suggestion.clone(),
                },
                Durability::Sync,
            )
            .map_err(LabError::Journal)?;
        let prop = ProposedExperiment {
            seq: rec.seq,
            experiment_id,
            signature: h.signature,
            pattern: h.pattern,
            cited_seqs: h.cites,
            task_ids: h.task_ids,
            suggestion: h.suggestion,
        };
        existing.insert(key, prop.clone());
        published.push(prop);
    }
    Ok(published)
}

/// Pure fold loading the latest `ExperimentProposed` record per signature in
/// deterministic signature order.
pub fn load_proposed_experiments(journal_dir: &Path) -> Result<Vec<ProposedExperiment>, LabError> {
    let records = scan_records(journal_dir).map_err(LabError::Journal)?;
    let mut latest: BTreeMap<String, ProposedExperiment> = BTreeMap::new();
    for rec in records {
        if let JournalEntryKind::ExperimentProposed {
            experiment_id,
            signature,
            pattern,
            cited_seqs,
            task_ids,
            suggestion,
        } = rec.kind
        {
            latest.insert(
                signature.clone(),
                ProposedExperiment {
                    seq: rec.seq,
                    experiment_id,
                    signature,
                    pattern,
                    cited_seqs,
                    task_ids,
                    suggestion,
                },
            );
        }
    }
    Ok(latest.into_values().collect())
}

/// Convert proposed experiments into corpus candidate seeds for `ariadne lab run`.
/// Metadata is passed via `LAB_EXPERIMENT_*` env vars (not `ARIADNE_*`/`LIMBO_*`,
/// which the scoped runner strips).
pub fn proposed_to_candidate_seeds(
    proposed: &[ProposedExperiment],
    command: &[String],
) -> Result<Vec<Candidate>, LabError> {
    if command.is_empty() || command[0].trim().is_empty() {
        return Err(LabError::Usage(
            "seed command must be non-empty when using --from-journal".to_owned(),
        ));
    }
    let mut candidates = Vec::with_capacity(proposed.len());
    for p in proposed {
        let mut env = BTreeMap::new();
        env.insert("LAB_EXPERIMENT_ID".to_owned(), p.experiment_id.clone());
        env.insert("LAB_EXPERIMENT_SIGNATURE".to_owned(), p.signature.clone());
        env.insert(
            "LAB_EXPERIMENT_CITED_SEQS".to_owned(),
            p.cited_seqs
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(","),
        );
        env.insert("LAB_EXPERIMENT_SUGGESTION".to_owned(), p.suggestion.clone());
        candidates.push(Candidate {
            id: p.experiment_id.clone(),
            name: p.signature.clone(),
            command: command.to_vec(),
            env,
        });
    }
    Ok(candidates)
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

    #[test]
    fn derive_and_publish_journals_experiment_proposed_with_intact_citations() {
        let (dir, jdir) = temp_journal("publish");
        let mut journal = Journal::open(&jdir).unwrap();
        let r1 = journal
            .append(
                "t-1",
                JournalEntryKind::TaskCheckFailed {
                    verification_id: "t-1:v".to_owned(),
                    criterion: "task:all_committed".to_owned(),
                    evidence: "1 uncommitted".to_owned(),
                    verifier: "task_criteria".to_owned(),
                },
                Durability::Sync,
            )
            .unwrap();
        drop(journal);

        let pub1 = derive_and_publish(&jdir, &jdir).unwrap();
        assert_eq!(pub1.len(), 1);
        assert_eq!(pub1[0].signature, "criterion:task:all_committed");
        assert_eq!(pub1[0].cited_seqs, vec![r1.seq]);
        assert!(crate::corpus::id_component_ok(&pub1[0].experiment_id));

        // Second call is idempotent — no duplicate ExperimentProposed event appended.
        let count_after_first = scan_records(&jdir).unwrap().len();
        let pub2 = derive_and_publish(&jdir, &jdir).unwrap();
        assert_eq!(pub2, pub1);
        assert_eq!(scan_records(&jdir).unwrap().len(), count_after_first);

        let loaded = load_proposed_experiments(&jdir).unwrap();
        assert_eq!(loaded, pub1);
        let seeds = proposed_to_candidate_seeds(&loaded, &["true".to_owned()]).unwrap();
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].id, pub1[0].experiment_id);
        assert_eq!(
            seeds[0].env.get("LAB_EXPERIMENT_CITED_SEQS").map(String::as_str),
            Some(r1.seq.to_string().as_str())
        );

        let report = Journal::verify_and_recover(&jdir).unwrap();
        assert_eq!(report.status, RecoveryStatus::Clean);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn derive_and_publish_refuses_tampered_journal() {
        let (dir, jdir) = temp_journal("tamper");
        let mut journal = Journal::open(&jdir).unwrap();
        journal
            .append(
                "t-1",
                JournalEntryKind::NodeCheckFailed {
                    node_id: "n1".to_owned(),
                    adapter: "test".to_owned(),
                    reason: "boom".to_owned(),
                },
                Durability::Sync,
            )
            .unwrap();
        drop(journal);

        // Corrupt a byte inside the segment so hash-chain verification fails.
        let seg = jdir.join("seg-00000001.jnl");
        let mut bytes = std::fs::read(&seg).unwrap();
        bytes[20] ^= 0xFF;
        std::fs::write(&seg, bytes).unwrap();

        let err = derive_and_publish(&jdir, &jdir).expect_err("tampered source must fail");
        assert!(matches!(err, LabError::Journal(_)));

        // Valid source + tampered target must also fail.
        let (dir2, src) = temp_journal("tamper-src-ok");
        let mut sj = Journal::open(&src).unwrap();
        sj.append(
            "t-2",
            JournalEntryKind::NodeCheckFailed {
                node_id: "n2".to_owned(),
                adapter: "build".to_owned(),
                reason: "failed".to_owned(),
            },
            Durability::Sync,
        )
        .unwrap();
        drop(sj);

        let err2 = derive_and_publish(&src, &jdir).expect_err("tampered target must fail");
        assert!(matches!(err2, LabError::Journal(_)));

        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }
}