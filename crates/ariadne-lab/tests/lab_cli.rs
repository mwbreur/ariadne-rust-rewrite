//! End-to-end `ariadne lab` flows against real temp git repositories. Linux-only: the suite
//! drives coreutils (`true`/`false`) and real `git worktree`s, mirroring Wave 7's kernel-bound
//! adversarial gates. Everything asserts on disk state (journal bytes, promotions table), never
//! on stdout.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ariadne_exec::scan_records;
use ariadne_lab::{run_lab, store};

static COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ariadne-lab-it-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A git repository with exactly one commit, ready for worktree checkouts.
fn temp_repo(tag: &str) -> PathBuf {
    let repo = temp_dir(tag);
    fs::write(repo.join("hello.txt"), "hello\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "-c",
            "user.email=lab@test.invalid",
            "-c",
            "user.name=lab",
            "commit",
            "-qm",
            "init",
        ],
    );
    repo
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git available");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn corpus_file(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("corpus.json");
    fs::write(&path, body).unwrap();
    path
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

const MIXED_CORPUS: &str =
    r#"{"candidates":[{"id":"ok","command":["true"]},{"id":"bad","command":["false"]}]}"#;
const CLEAN_CORPUS: &str =
    r#"{"candidates":[{"id":"x","command":["true"]},{"id":"y","command":["true"]}]}"#;

#[test]
fn run_journals_every_effect_and_cleans_worktrees() {
    let home = temp_dir("life-home");
    let repo = temp_repo("life-repo");
    let corpus = corpus_file(&repo, MIXED_CORPUS);

    let code = run_lab(
        &args(&[
            "run",
            corpus.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
            "--name",
            "exp1",
        ]),
        &home,
    );
    assert_eq!(code, 0);

    // The journal holds the full batch: started, two barrier+completion pairs, finished.
    let jdir = store::journal_dir(&home, "exp1");
    let recs = scan_records(&jdir).unwrap();
    assert_eq!(recs.len(), 6);
    let kinds: Vec<&str> = recs
        .iter()
        .map(|r| match &r.kind {
            ariadne_exec::JournalEntryKind::BatchStarted { .. } => "started",
            ariadne_exec::JournalEntryKind::PreEffectBarrier { .. } => "barrier",
            ariadne_exec::JournalEntryKind::NodeCompleted { status, .. } => {
                if status == "succeeded" {
                    "ok"
                } else {
                    "failed"
                }
            }
            ariadne_exec::JournalEntryKind::BatchFinished { .. } => "finished",
            _ => "other",
        })
        .collect();
    assert_eq!(
        kinds,
        vec!["started", "barrier", "ok", "barrier", "failed", "finished"]
    );

    // Experiment record persisted; score/list/show commands all succeed.
    let rec = store::load_experiment(&home, "exp1")
        .unwrap()
        .expect("record");
    assert_eq!(rec.candidates.len(), 2);
    assert_eq!(run_lab(&args(&["score", "exp1"]), &home), 0);
    assert_eq!(run_lab(&args(&["list"]), &home), 0);
    assert_eq!(run_lab(&args(&["show", "exp1"]), &home), 0);

    // Worktrees for both candidates are gone after the run.
    let wtdir = home.join("lab").join("worktrees").join("exp1");
    if wtdir.exists() {
        assert!(
            fs::read_dir(&wtdir).unwrap().next().is_none(),
            "worktree dirs left behind"
        );
    }

    fs::remove_dir_all(&home).unwrap();
    fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn promote_gates_on_quality_and_rollback_restores() {
    let home = temp_dir("promo-home");
    let repo = temp_repo("promo-repo");
    let corpus = corpus_file(&repo, MIXED_CORPUS);
    assert_eq!(
        run_lab(
            &args(&[
                "run",
                corpus.to_str().unwrap(),
                "--repo",
                repo.to_str().unwrap(),
                "--name",
                "exp1",
            ]),
            &home,
        ),
        0
    );

    // Per-candidate evidence: "ok" earned its promotion (its own card is 1/1 quality), while
    // the failed sibling is refused — quality 0.0 at any threshold above zero — even though
    // the journal verdict itself is Clean.
    assert_eq!(run_lab(&args(&["promote", "exp1", "ok"]), &home), 0);
    assert_eq!(run_lab(&args(&["promote", "exp1", "bad"]), &home), 1);

    // A clean corpus promotes both candidates; equal quality does not count as regression,
    // and rollback restores the earlier record.
    let home2 = temp_dir("promo2-home");
    let repo2 = temp_repo("promo2-repo");
    let corpus2 = corpus_file(&repo2, CLEAN_CORPUS);
    assert_eq!(
        run_lab(
            &args(&[
                "run",
                corpus2.to_str().unwrap(),
                "--repo",
                repo2.to_str().unwrap(),
                "--name",
                "exp2",
            ]),
            &home2,
        ),
        0
    );
    assert_eq!(run_lab(&args(&["promote", "exp2", "x"]), &home2), 0);
    assert_eq!(run_lab(&args(&["promote", "exp2", "y"]), &home2), 0);

    let table = store::load_promotions(&home2).unwrap();
    let top = table.get("exp2").unwrap();
    assert_eq!(top.candidate, "y");
    assert_eq!(
        top.previous.as_deref().map(|p| p.candidate.as_str()),
        Some("x")
    );

    // A candidate outside the corpus is refused.
    assert_eq!(run_lab(&args(&["promote", "exp2", "nobody"]), &home2), 1);

    assert_eq!(run_lab(&args(&["rollback", "exp2"]), &home2), 0);
    let table = store::load_promotions(&home2).unwrap();
    assert_eq!(table.get("exp2").unwrap().candidate, "x");
    assert!(table.get("exp2").unwrap().previous.is_none());

    // Nothing earlier to restore: refusal.
    assert_eq!(run_lab(&args(&["rollback", "exp2"]), &home2), 1);

    fs::remove_dir_all(&home).unwrap();
    fs::remove_dir_all(&repo).unwrap();
    fs::remove_dir_all(&home2).unwrap();
    fs::remove_dir_all(&repo2).unwrap();
}

#[test]
fn tampered_journal_refuses_score_and_promote() {
    let home = temp_dir("tamper-home");
    let repo = temp_repo("tamper-repo");
    let corpus = corpus_file(&repo, CLEAN_CORPUS);
    assert_eq!(
        run_lab(
            &args(&[
                "run",
                corpus.to_str().unwrap(),
                "--repo",
                repo.to_str().unwrap(),
                "--name",
                "exp1",
            ]),
            &home,
        ),
        0
    );

    let seg = store::journal_dir(&home, "exp1").join("seg-00000001.jnl");
    let mut data = fs::read(&seg).unwrap();
    data[20] ^= 0xFF;
    fs::write(&seg, data).unwrap();

    assert_eq!(run_lab(&args(&["score", "exp1"]), &home), 1);
    assert_eq!(run_lab(&args(&["promote", "exp1", "x"]), &home), 1);

    fs::remove_dir_all(&home).unwrap();
    fs::remove_dir_all(&repo).unwrap();
}

#[test]
fn usage_errors_and_missing_corpus_exit_cleanly() {
    let home = temp_dir("usage-home");
    assert_eq!(run_lab(&args(&[]), &home), 2);
    assert_eq!(run_lab(&args(&["bogus"]), &home), 2);
    assert_eq!(run_lab(&args(&["score"]), &home), 2);
    assert_eq!(run_lab(&args(&["promote", "only-one"]), &home), 2);

    let missing = home.join("no-such-corpus.json");
    assert_eq!(
        run_lab(&args(&["run", missing.to_str().unwrap()]), &home),
        1
    );

    // An unknown experiment is an operational refusal, not a usage error.
    assert_eq!(run_lab(&args(&["score", "ghost"]), &home), 1);

    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn derive_publish_seeds_run_from_journal_end_to_end() {
    let home = temp_dir("derive-home");
    let repo = temp_repo("derive-repo");
    let src_jdir = home.join("source-journal");
    fs::create_dir_all(&src_jdir).unwrap();
    let mut journal = ariadne_exec::Journal::open(&src_jdir).unwrap();
    let fail = journal
        .append(
            "t-seed",
            ariadne_exec::JournalEntryKind::TaskCheckFailed {
                verification_id: "t-seed:v".to_owned(),
                criterion: "task:all_committed".to_owned(),
                evidence: "node failed".to_owned(),
                verifier: "task_criteria".to_owned(),
            },
            ariadne_exec::Durability::Sync,
        )
        .unwrap();
    drop(journal);

    assert_eq!(
        run_lab(&args(&["derive", "--journal", src_jdir.to_str().unwrap(), "--publish"]), &home),
        0
    );

    let proposed = ariadne_lab::derive::load_proposed_experiments(&src_jdir).unwrap();
    assert_eq!(proposed.len(), 1);
    assert_eq!(proposed[0].cited_seqs, vec![fail.seq]);

    assert_eq!(
        run_lab(
            &args(&[
                "run",
                "--from-journal",
                src_jdir.to_str().unwrap(),
                "--seed-cmd",
                "true",
                "--repo",
                repo.to_str().unwrap(),
                "--name",
                "derived-exp",
            ]),
            &home,
        ),
        0
    );
    assert_eq!(run_lab(&args(&["score", "derived-exp"]), &home), 0);

    fs::remove_dir_all(&home).unwrap();
    fs::remove_dir_all(&repo).unwrap();
}
