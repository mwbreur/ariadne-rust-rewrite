//! `ariadne lab` — the Evolution Laboratory (issue #32, Wave 8).
//!
//! The laboratory runs *candidate* commands inside detached `git worktree`s, journals every
//! effect into an `ariadne-exec` WAL, and folds the journal bytes back into a scorecard.
//! Promotion is gated on evidence only: a journal verdict of Clean plus a scorecard at or above
//! the requested threshold; rollback restores the previous promotion record. Nothing here trusts
//! cached summaries — `score`, `promote`, and `show` all recompute from
//! [`ariadne_exec::scan_records`] bytes.
//!
//! State layout under `--home`:
//!
//! - `lab/experiments/<exp>/experiment.json` — corpus snapshot (name, repo, rev, candidates)
//! - `lab/experiments/<exp>/journal/` — the experiment's hash-chained WAL
//! - `lab/worktrees/<exp>/<candidate>/` — detached worktrees (removed after each run)
//! - `lab/promotions.json` — per-experiment promotion records with a `previous` chain
//!
//! Exit codes: `0` success, `1` operational failure, `2` usage/refusal.

pub mod corpus;
pub mod derive;
pub mod runner;
pub mod scorecard;
pub mod store;
pub mod worktree;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ariadne_exec::{
    Durability, Journal, JournalEntryKind, RecoveryStatus, new_task_id, scan_records,
};

#[derive(Debug, thiserror::Error)]
pub enum LabError {
    #[error("usage: {0}")]
    Usage(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("corpus {path}: {message}")]
    Corpus { path: String, message: String },
    #[error("git: {0}")]
    Git(String),
    #[error("{0}")]
    State(String),
    #[error(transparent)]
    Journal(#[from] ariadne_exec::ExecError),
}

const DEFAULT_TIMEOUT_SECS: u64 = 300;
const DEFAULT_MIN_SCORE: f64 = 1.0;

/// Entry point behind `ariadne lab …`; returns the process exit code.
pub fn run_lab(args: &[String], home: &Path) -> i32 {
    match dispatch(args, home) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("ariadne lab: {err}");
            match err {
                LabError::Usage(_) => 2,
                _ => 1,
            }
        }
    }
}

pub fn help_text() -> String {
    "ariadne lab — the Evolution Laboratory (issue #32)\n\
     \n\
     Candidate commands run in detached git worktrees; every effect is journaled\n\
     into an ariadne-exec WAL and scorecards are folded from journal bytes only.\n\
     \n\
     USAGE:\n\
     \x20   ariadne lab list\n\
     \x20   ariadne lab run [flags] <corpus.json>\n\
     \x20   ariadne lab score <experiment>\n\
     \x20   ariadne lab promote <experiment> <candidate> [--min-score F]\n\
     \x20   ariadne lab rollback <experiment>\n\
     \x20   ariadne lab show <experiment>\n\
     \n\
     RUN FLAGS:\n\
     \x20   --repo PATH        git repository to experiment on (default: current directory)\n\
     \x20   --rev REF          revision each worktree checks out (default: HEAD)\n\
     \x20   --timeout SECS     per-candidate wall-clock cap (default: 300)\n\
     \x20   --name EXP         experiment name override (default: corpus file stem)\n\
     \n\
     GATES:\n\
     \x20   promote requires a journal verdict of Clean, the candidate's own\n\
     \x20   journal-backed scorecard quality at or above\n\
     \x20   --min-score (default 1.0), and no regression against the current promotion.\n\
     \x20   rollback restores the previous promotion record; it refuses when none exists.\n\
     \n\
     EXIT CODES: 0 success · 1 operational failure · 2 usage/refusal"
        .to_string()
}

fn dispatch(args: &[String], home: &Path) -> Result<i32, LabError> {
    let (sub, rest) = args
        .split_first()
        .ok_or_else(|| LabError::Usage("expected a subcommand; try `ariadne lab --help`".into()))?;
    match sub.as_str() {
        "list" => cmd_list(home),
        "run" => cmd_run(rest, home),
        "score" => cmd_score(rest, home),
        "promote" => cmd_promote(rest, home),
        "derive" => cmd_derive(rest, home),
        "rollback" => cmd_rollback(rest, home),
        "show" => cmd_show(rest, home),
        "--help" | "-h" | "help" => {
            println!("{}", help_text());
            Ok(0)
        }
        other => Err(LabError::Usage(format!(
            "unknown subcommand '{other}'; try `ariadne lab --help`"
        ))),
    }
}

/// `ariadne lab derive` — fold verified journaled bottlenecks into seq-cited
/// hypotheses (W17 #94 Phase 5). Pure fold over journal bytes; nothing cached.
fn cmd_derive(rest: &[String], _home: &Path) -> Result<i32, LabError> {
    let mut journal: Option<PathBuf> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--journal" => {
                journal = Some(PathBuf::from(
                    rest
                        .get(i + 1)
                        .ok_or_else(|| LabError::Usage("--journal needs a directory".to_owned()))?,
                ));
                i += 2;
            }
            other => return Err(LabError::Usage(format!("unknown derive argument '{other}'"))),
        }
    }
    let journal =
        journal.ok_or_else(|| LabError::Usage("derive needs --journal <dir>".to_owned()))?;
    let hypotheses = crate::derive::derive(&journal)?;
    if hypotheses.is_empty() {
        println!("no journaled bottlenecks found in {}", journal.display());
        return Ok(0);
    }
    for h in &hypotheses {
        let cites: Vec<String> = h.cites.iter().map(u64::to_string).collect();
        println!("- [{}] {}", h.signature, h.pattern);
        println!("  tasks: {} | cited seqs: {}", h.task_ids.join(", "), cites.join(", "));
        println!("  suggestion: {}", h.suggestion);
    }
    Ok(0)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn require_id(kind: &str, id: &str) -> Result<(), LabError> {
    if corpus::id_component_ok(id) {
        Ok(())
    } else {
        Err(LabError::Usage(format!(
            "invalid {kind} '{id}' (allowed: letters, digits, '.', '_', '-')"
        )))
    }
}

fn positionals(rest: &[String], what: &str) -> Result<Vec<String>, LabError> {
    let mut out = Vec::new();
    for arg in rest {
        if arg.starts_with('-') {
            return Err(LabError::Usage(format!(
                "{what} takes no flags; got '{arg}'"
            )));
        }
        out.push(arg.clone());
    }
    Ok(out)
}

fn cmd_list(home: &Path) -> Result<i32, LabError> {
    let exps = store::list_experiments(home)?;
    if exps.is_empty() {
        println!("no experiments yet — `ariadne lab run <corpus.json>`");
        return Ok(0);
    }
    let promos = store::load_promotions(home)?;
    for exp in &exps {
        match promos.get(exp) {
            Some(p) => println!("{exp}  [promoted: {}]", p.candidate),
            None => println!("{exp}"),
        }
    }
    Ok(0)
}

struct RunFlags {
    corpus: PathBuf,
    repo: PathBuf,
    rev: String,
    timeout: Duration,
    name: Option<String>,
}

fn next_value<'a>(rest: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, LabError> {
    *i += 1;
    rest.get(*i)
        .map(|s| s.as_str())
        .ok_or_else(|| LabError::Usage(format!("{flag} expects a value")))
}

fn parse_run_flags(rest: &[String]) -> Result<RunFlags, LabError> {
    let mut corpus = None;
    let mut repo = std::env::current_dir().map_err(|source| LabError::Io {
        context: "current directory".to_string(),
        source,
    })?;
    let mut rev = String::from("HEAD");
    let mut timeout = Duration::from_secs(DEFAULT_TIMEOUT_SECS);
    let mut name = None;

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--repo" => repo = PathBuf::from(next_value(rest, &mut i, "--repo")?),
            "--rev" => rev = next_value(rest, &mut i, "--rev")?.to_string(),
            "--timeout" => {
                let raw = next_value(rest, &mut i, "--timeout")?;
                let secs: u64 = raw.parse().map_err(|_| {
                    LabError::Usage(format!("--timeout expects seconds, got '{raw}'"))
                })?;
                if secs == 0 {
                    return Err(LabError::Usage("--timeout must be positive".into()));
                }
                timeout = Duration::from_secs(secs);
            }
            "--name" => name = Some(next_value(rest, &mut i, "--name")?.to_string()),
            other => {
                if other.starts_with('-') {
                    return Err(LabError::Usage(format!("unknown flag '{other}'")));
                }
                if corpus.is_none() {
                    corpus = Some(PathBuf::from(other));
                } else {
                    return Err(LabError::Usage("only one corpus file".into()));
                }
            }
        }
        i += 1;
    }

    let corpus = corpus.ok_or_else(|| LabError::Usage("run needs a corpus JSON file".into()))?;
    Ok(RunFlags {
        corpus,
        repo,
        rev,
        timeout,
        name,
    })
}

fn cmd_run(rest: &[String], home: &Path) -> Result<i32, LabError> {
    let flags = parse_run_flags(rest)?;
    let corpus = corpus::load_corpus(&flags.corpus)?;
    let exp = match flags.name {
        Some(n) => n,
        None => flags
            .corpus
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
            .ok_or_else(|| {
                LabError::Usage("corpus file name is not valid UTF-8; pass --name".into())
            })?,
    };
    require_id("experiment name", &exp)?;

    // The repo must be a git repository and the revision must resolve to a commit.
    worktree::git_in(&flags.repo, &["rev-parse", "--git-dir"])?;
    let sha = worktree::git_in(
        &flags.repo,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{commit}}", flags.rev),
        ],
    )?;

    // Corpus snapshot; re-runs keep the original creation time.
    let mut rec = store::load_experiment(home, &exp)?.unwrap_or_else(|| store::ExperimentRecord {
        name: exp.clone(),
        repo: String::new(),
        rev: String::new(),
        created_unix: now_unix(),
        candidates: Vec::new(),
    });
    rec.name = exp.clone();
    rec.repo = flags.repo.display().to_string();
    rec.rev = flags.rev.clone();
    rec.candidates = corpus.candidates.clone();
    store::save_experiment(home, &rec)?;

    let jdir = store::journal_dir(home, &exp);
    let task_id = new_task_id();
    let mut journal = Journal::open(&jdir)?;
    journal.append(
        &task_id,
        JournalEntryKind::BatchStarted {
            node_count: corpus.candidates.len(),
            source_revision: sha.clone(),
        },
        Durability::Sync,
    )?;

    let runner = worktree::WorktreeRunner::new(home, &flags.repo);
    let started = Instant::now();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    for cand in &corpus.candidates {
        journal.append(
            &task_id,
            JournalEntryKind::PreEffectBarrier {
                node_ids: vec![cand.id.clone()],
            },
            Durability::Sync,
        )?;
        let wt = runner.add(&exp, &cand.id, &flags.rev)?;
        let outcome = runner::run_scoped(
            &cand.command[0],
            &cand.command[1..],
            &wt,
            &cand.env,
            flags.timeout,
        );
        let ok = outcome.succeeded();
        journal.append(
            &task_id,
            JournalEntryKind::NodeCompleted {
                node_id: cand.id.clone(),
                tool: "lab".into(),
                status: if ok { "succeeded" } else { "failed" }.into(),
                duration_ms: outcome.duration_ms,
                artifact_hash: None,
            },
            Durability::Sync,
        )?;
        if ok {
            succeeded += 1;
            println!("lab run: {} → ok ({} ms)", cand.id, outcome.duration_ms);
        } else {
            failed += 1;
            println!(
                "lab run: {} → FAILED ({}): {}",
                cand.id,
                outcome.duration_ms,
                outcome.describe()
            );
        }
        if let Err(e) = runner.remove(&exp, &cand.id) {
            eprintln!(
                "lab run: warning: could not remove worktree for {}: {e}",
                cand.id
            );
        }
    }
    journal.append(
        &task_id,
        JournalEntryKind::BatchFinished {
            succeeded,
            failed,
            cancelled: 0,
            total_ms: started.elapsed().as_millis() as u64,
        },
        Durability::Sync,
    )?;

    // The scorecard is folded from journal bytes only — no cached summaries.
    let records = scan_records(&jdir)?;
    let card = scorecard::score(&records);
    println!(
        "lab run: journal-backed score over {} records — {} ok / {} failed, mean {:.1} ms",
        card.records, card.completed_ok, card.completed_failed, card.mean_duration_ms
    );
    Ok(0)
}

fn cmd_score(rest: &[String], home: &Path) -> Result<i32, LabError> {
    let pos = positionals(rest, "score")?;
    let exp = pos
        .first()
        .ok_or_else(|| LabError::Usage("score needs an experiment name".into()))?;
    print_score(home, exp)?;
    Ok(0)
}

fn print_score(home: &Path, exp: &str) -> Result<(), LabError> {
    let jdir = store::journal_dir(home, exp);
    if !jdir.exists() {
        return Err(LabError::State(format!(
            "experiment '{exp}' has no journal — run it first"
        )));
    }
    let records = scan_records(&jdir)?;
    let report = Journal::verify_and_recover(&jdir)?;
    println!(
        "journal: {} records, verdict {:?}",
        report.records, report.status
    );
    print_card("experiment-wide", &scorecard::score(&records));
    if let Some(rec) = store::load_experiment(home, exp)? {
        for cand in &rec.candidates {
            print_card(
                &format!("candidate {}", cand.id),
                &scorecard::score_candidate(&records, &cand.id),
            );
        }
    }
    Ok(())
}

fn print_card(label: &str, card: &scorecard::ScoreCard) {
    println!(
        "{label}: records={} ok={} failed={} mean={:.1}ms stability={:.2} verifier_pass={}",
        card.records,
        card.completed_ok,
        card.completed_failed,
        card.mean_duration_ms,
        card.artifact_stability,
        card.verifier_pass_rate()
            .map(|r| format!("{r:.2}"))
            .unwrap_or_else(|| "n/a".into()),
    );
}

fn cmd_promote(rest: &[String], home: &Path) -> Result<i32, LabError> {
    let mut min_score = DEFAULT_MIN_SCORE;
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--min-score" {
            let raw = next_value(rest, &mut i, "--min-score")?;
            min_score = raw.parse().map_err(|_| {
                LabError::Usage(format!("--min-score expects a number, got '{raw}'"))
            })?;
        } else if rest[i].starts_with('-') {
            return Err(LabError::Usage(format!(
                "unknown flag '{}' for promote",
                rest[i]
            )));
        } else {
            pos.push(rest[i].clone());
        }
        i += 1;
    }
    if pos.len() != 2 {
        return Err(LabError::Usage(
            "promote needs <experiment> <candidate>".into(),
        ));
    }
    let (exp, cand) = (pos[0].clone(), pos[1].clone());
    require_id("experiment name", &exp)?;
    require_id("candidate id", &cand)?;

    let rec = store::load_experiment(home, &exp)?
        .ok_or_else(|| LabError::State(format!("unknown experiment '{exp}'")))?;
    if !rec.candidates.iter().any(|c| c.id == cand) {
        return Err(LabError::State(format!(
            "candidate '{cand}' is not part of experiment '{exp}'"
        )));
    }
    let jdir = store::journal_dir(home, &exp);
    if !jdir.exists() {
        return Err(LabError::State(format!(
            "experiment '{exp}' has no journal — run it first"
        )));
    }

    // Gate 1+2: the ledger must decode and the verdict must be Clean.
    let records = scan_records(&jdir)?;
    let report = Journal::verify_and_recover(&jdir)?;
    if !matches!(report.status, RecoveryStatus::Clean) {
        return Err(LabError::State(format!(
            "journal verdict {:?} — promotion refused (needs Clean)",
            report.status
        )));
    }

    // Gate 3: scorecard quality at or above the threshold, folded from journal bytes.
    let card = scorecard::score_candidate(&records, &cand);
    let quality = card.quality();
    if quality < min_score {
        return Err(LabError::State(format!(
            "scorecard quality {quality:.2} below threshold {min_score:.2} — promotion refused"
        )));
    }

    // Gate 4: no regression against the current promotion, if any.
    let mut promotions = store::load_promotions(home)?;
    if let Some(prev) = promotions.get(&exp)
        && quality < prev.score.quality()
    {
        return Err(LabError::State(format!(
            "quality {quality:.2} does not beat the current promotion of '{}' \
             (quality {:.2}) — promotion refused",
            prev.candidate,
            prev.score.quality()
        )));
    }
    let record = store::PromotionRecord {
        candidate: cand.clone(),
        promoted_unix: now_unix(),
        score: card,
        previous: promotions.get(&exp).cloned().map(Box::new),
    };
    promotions.insert(exp.clone(), record);
    store::save_promotions(home, &promotions)?;
    println!("promoted {cand} for {exp} (quality {quality:.2}, threshold {min_score:.2})");
    Ok(0)
}

fn cmd_rollback(rest: &[String], home: &Path) -> Result<i32, LabError> {
    let pos = positionals(rest, "rollback")?;
    let exp = pos
        .first()
        .ok_or_else(|| LabError::Usage("rollback needs an experiment name".into()))?;
    require_id("experiment name", exp)?;

    let mut promotions = store::load_promotions(home)?;
    let current = promotions
        .get(exp)
        .ok_or_else(|| LabError::State(format!("no promotion recorded for '{exp}'")))?
        .clone();
    match current.previous {
        None => Err(LabError::State(
            "no earlier promotion to restore — rollback refused".into(),
        )),
        Some(prev) => {
            let restored = *prev;
            let name = restored.candidate.clone();
            promotions.insert(exp.clone(), restored);
            store::save_promotions(home, &promotions)?;
            println!("restored promotion of '{name}' for '{exp}'");
            Ok(0)
        }
    }
}

fn cmd_show(rest: &[String], home: &Path) -> Result<i32, LabError> {
    let pos = positionals(rest, "show")?;
    let exp = pos
        .first()
        .ok_or_else(|| LabError::Usage("show needs an experiment name".into()))?;
    require_id("experiment name", exp)?;

    let rec = store::load_experiment(home, exp)?
        .ok_or_else(|| LabError::State(format!("unknown experiment '{exp}'")))?;
    println!("experiment: {}", rec.name);
    println!("repo:       {}", rec.repo);
    println!("rev:        {}", rec.rev);
    println!("created:    unix {}", rec.created_unix);
    println!("candidates:");
    for c in &rec.candidates {
        let name = if c.name.is_empty() {
            "-".to_string()
        } else {
            c.name.clone()
        };
        println!("  {} ({name}): {}", c.id, c.command.join(" "));
    }
    if store::journal_dir(home, exp).exists() {
        print_score(home, exp)?;
    } else {
        println!("journal:    (not run yet)");
    }
    let promotions = store::load_promotions(home)?;
    match promotions.get(exp) {
        None => println!("promotion: none recorded"),
        Some(p) => {
            let mut cur = p.clone();
            let mut first = true;
            loop {
                println!(
                    "promotion: {} (unix {}, quality {:.2}){}",
                    cur.candidate,
                    cur.promoted_unix,
                    cur.score.quality(),
                    if first { "" } else { " (previous)" },
                );
                first = false;
                match cur.previous {
                    Some(prev) => cur = *prev,
                    None => break,
                }
            }
        }
    }
    Ok(0)
}
