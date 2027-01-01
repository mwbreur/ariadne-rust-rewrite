//! Episode recording and deterministic skill-worthy episode detection.
//!
//! Ported conceptually from `ITERFORM/Ariadne` (`include/dd/learn/detector.hpp`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// One tool execution step captured in an episode window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeStep {
    pub turn: u32,
    pub round: u32,
    pub tool: String,
    pub binary: String,
    pub args_summary: String,
    pub ok: bool,
    pub error_sig: String,
}

/// Bounded sliding window of steps for a topic or turn sequence.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    pub topic: String,
    pub steps: Vec<EpisodeStep>,
}

impl Episode {
    pub fn new(topic: impl Into<String>) -> Self {
        Self {
            topic: topic.into(),
            steps: Vec::new(),
        }
    }

    /// Append a step while keeping at most `max_steps` most recent entries.
    pub fn push_bounded(&mut self, step: EpisodeStep, max_steps: usize) {
        if max_steps == 0 {
            self.steps.clear();
            return;
        }
        self.steps.push(step);
        if self.steps.len() > max_steps {
            let drop_n = self.steps.len() - max_steps;
            self.steps.drain(0..drop_n);
        }
    }
}

/// Navigation / shell-utility vocabulary that must never name a learned flow.
///
/// Mirrors the upstream `dd/learn/vocab.hpp` blocklist (issue #62): a long
/// run of `cd`/`grep`/`echo`-style steps is navigation, not a reusable
/// workflow, so detectors, `TemplateAuthor`, and `Reviewer` all refuse
/// drafts whose flow name is exactly one of these utilities.
pub const NAVIGATION_VOCAB: &[&str] = &[
    "cd", "ls", "pwd", "echo", "cat", "grep", "find", "head", "tail", "which", "where", "dir",
    "type", "more", "less", "clear", "cls", "history", "env", "set", "export", "alias", "whoami",
    "hostname", "date", "true", "false", "test", "printf", "touch", "mkdir", "rmdir", "cp", "mv",
    "rm", "chmod", "chown", "ln", "stat", "file", "wc", "sort", "uniq", "cut", "tr", "xargs",
    "tee", "diff", "tar", "zip", "unzip", "curl", "wget", "ping", "ps", "kill", "jobs", "fg",
    "bg", "sleep", "open", "start", "explorer", "xdg-open",
];

/// True when `name` is exactly a navigation/utility word, ignoring any
/// directory prefix, a trailing `.exe`, surrounding whitespace, and case.
pub fn is_navigation_vocab(name: &str) -> bool {
    let leaf = name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let leaf = leaf.strip_suffix(".exe").unwrap_or(&leaf);
    NAVIGATION_VOCAB.contains(&leaf)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectionKind {
    FixedAfterFailure,
    LongSuccess,
    Pinned,
}

impl DetectionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FixedAfterFailure => "fixed",
            Self::LongSuccess => "long",
            Self::Pinned => "pinned",
        }
    }
}

/// Candidate episode slice scored for skill authoring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Detection {
    pub kind: DetectionKind,
    pub signature: String,
    pub score: f64,
    pub slice: Episode,
    pub end_turn: u32,
    pub end_round: u32,
}

/// Detects an error signature seen `>= min_seen` times followed by `>= quiet_rounds`
/// steps without that signature that contain at least one succeeding step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedAfterFailure {
    pub min_seen: usize,
    pub quiet_rounds: usize,
}

impl Default for FixedAfterFailure {
    fn default() -> Self {
        Self {
            min_seen: 2,
            quiet_rounds: 3,
        }
    }
}

impl FixedAfterFailure {
    pub fn new(min_seen: usize, quiet_rounds: usize) -> Self {
        Self {
            min_seen: min_seen.max(1),
            quiet_rounds: quiet_rounds.max(1),
        }
    }

    pub fn detect(&self, window: &Episode) -> Option<Detection> {
        if window.steps.len() < self.min_seen + self.quiet_rounds {
            return None;
        }
        let mut counts: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();
        for (idx, step) in window.steps.iter().enumerate() {
            let sig = step.error_sig.trim();
            if sig.is_empty() {
                continue;
            }
            let entry = counts.entry(sig).or_insert((0, idx, idx));
            entry.0 += 1;
            entry.2 = idx;
        }

        let mut best: Option<Detection> = None;
        for (sig, (seen, first_idx, last_idx)) in counts {
            if seen < self.min_seen {
                continue;
            }
            let tail = &window.steps[last_idx + 1..];
            if tail.len() < self.quiet_rounds {
                continue;
            }
            let has_ok = tail.iter().any(|s| s.ok);
            if !has_ok {
                continue;
            }
            let score = (0.55 + 0.08 * seen.min(5) as f64).min(0.95);
            let last_step = window.steps.last().unwrap();
            let cand = Detection {
                kind: DetectionKind::FixedAfterFailure,
                signature: sig.to_owned(),
                score,
                slice: Episode {
                    topic: window.topic.clone(),
                    steps: window.steps[first_idx..].to_vec(),
                },
                end_turn: last_step.turn,
                end_round: last_step.round,
            };
            if best.as_ref().is_none_or(|b| cand.score > b.score) {
                best = Some(cand);
            }
        }
        best
    }
}

/// Detects at least `min_rounds` consecutive steps ending cleanly with no trailing failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LongSuccess {
    pub min_rounds: usize,
}

impl Default for LongSuccess {
    fn default() -> Self {
        Self { min_rounds: 8 }
    }
}

impl LongSuccess {
    pub fn new(min_rounds: usize) -> Self {
        Self {
            min_rounds: min_rounds.max(1),
        }
    }

    pub fn detect(&self, window: &Episode) -> Option<Detection> {
        let n = window.steps.len();
        if n < self.min_rounds {
            return None;
        }
        let last = window.steps.last()?;
        if !last.ok {
            return None;
        }
        let mut ok_run = 0usize;
        for step in window.steps.iter().rev() {
            if step.ok {
                ok_run += 1;
            } else {
                break;
            }
        }
        if ok_run < self.min_rounds {
            return None;
        }
        let start = n - ok_run;
        let score = (0.45 + 0.04 * (ok_run - self.min_rounds).min(8) as f64).min(0.8);
        let sig = if window.topic.trim().is_empty() {
            last.binary.clone()
        } else {
            window.topic.trim().to_owned()
        };
        // Issue #62: a utility-named flow (e.g. a long `cd`/`grep` run with
        // no topic) is navigation, not a learnable workflow.
        if is_navigation_vocab(&sig) {
            return None;
        }
        Some(Detection {
            kind: DetectionKind::LongSuccess,
            signature: sig,
            score,
            slice: Episode {
                topic: window.topic.clone(),
                steps: window.steps[start..].to_vec(),
            },
            end_turn: last.turn,
            end_round: last.round,
        })
    }
}

/// One-shot user-armed detector (e.g. from `/learn`).
#[derive(Debug, Default)]
pub struct PinnedDetector {
    armed: AtomicBool,
}

impl PinnedDetector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::SeqCst)
    }

    pub fn detect(&self, window: &Episode) -> Option<Detection> {
        if !self.armed.swap(false, Ordering::SeqCst) || window.steps.is_empty() {
            return None;
        }
        let last = window.steps.last()?;
        let sig = if window.topic.trim().is_empty() {
            "pinned-episode".to_owned()
        } else {
            window.topic.trim().to_owned()
        };
        Some(Detection {
            kind: DetectionKind::Pinned,
            signature: sig,
            score: 1.0,
            slice: window.clone(),
            end_turn: last.turn,
            end_round: last.round,
        })
    }
}

/// Evaluate all built-in detectors and return the highest-scoring candidate.
pub fn best_detection(episode: &Episode, pinned: Option<&PinnedDetector>) -> Option<Detection> {
    let mut best: Option<Detection> = None;
    for cand in [
        pinned.and_then(|p| p.detect(episode)),
        FixedAfterFailure::default().detect(episode),
        LongSuccess::default().detect(episode),
    ]
    .into_iter()
    .flatten()
    {
        if best.as_ref().is_none_or(|b| cand.score > b.score) {
            best = Some(cand);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(round: u32, tool: &str, binary: &str, ok: bool, sig: &str) -> EpisodeStep {
        EpisodeStep {
            turn: 1,
            round,
            tool: tool.to_owned(),
            binary: binary.to_owned(),
            args_summary: format!("{binary} step {round}"),
            ok,
            error_sig: sig.to_owned(),
        }
    }

    #[test]
    fn episode_push_bounded_drops_oldest() {
        let mut ep = Episode::new("cargo");
        for r in 1..=5 {
            ep.push_bounded(step(r, "run_terminal", "cargo", true, ""), 3);
        }
        assert_eq!(ep.steps.len(), 3);
        assert_eq!(ep.steps[0].round, 3);
        assert_eq!(ep.steps[2].round, 5);
    }

    #[test]
    fn fixed_after_failure_detects_recovery() {
        let mut ep = Episode::new("rust build");
        ep.push_bounded(step(1, "run_terminal", "cargo", false, "E0308"), 16);
        ep.push_bounded(step(2, "run_terminal", "cargo", false, "E0308"), 16);
        ep.push_bounded(step(3, "edit_file", "", true, ""), 16);
        ep.push_bounded(step(4, "run_terminal", "cargo", true, ""), 16);
        ep.push_bounded(step(5, "run_terminal", "cargo", true, ""), 16);

        let d = FixedAfterFailure::default().detect(&ep).unwrap();
        assert_eq!(d.kind, DetectionKind::FixedAfterFailure);
        assert_eq!(d.signature, "E0308");
        assert_eq!(d.end_round, 5);
    }

    #[test]
    fn long_success_requires_clean_trailing_run() {
        let mut ep = Episode::new("deploy");
        for r in 1..=8 {
            ep.push_bounded(step(r, "run_terminal", "podman", true, ""), 16);
        }
        let d = LongSuccess::default().detect(&ep).unwrap();
        assert_eq!(d.kind, DetectionKind::LongSuccess);
        assert_eq!(d.slice.steps.len(), 8);

        ep.push_bounded(step(9, "run_terminal", "podman", false, "timeout"), 16);
        assert!(LongSuccess::default().detect(&ep).is_none());
    }

    #[test]
    fn pinned_detector_consumes_arm_and_wins_best_detection() {
        let mut ep = Episode::new("manual-fix");
        for r in 1..=4 {
            ep.push_bounded(step(r, "run_terminal", "git", true, ""), 16);
        }
        let pinned = PinnedDetector::new();
        assert!(best_detection(&ep, Some(&pinned)).is_none());

        pinned.arm();
        let d = best_detection(&ep, Some(&pinned)).unwrap();
        assert_eq!(d.kind, DetectionKind::Pinned);
        assert!((d.score - 1.0).abs() < 1e-9);
        assert!(!pinned.is_armed());
        assert!(pinned.detect(&ep).is_none());
    }

    #[test]
    fn navigation_vocab_is_refused_as_flow_name() {
        assert!(is_navigation_vocab("cd"));
        assert!(is_navigation_vocab("  GREP "));
        assert!(is_navigation_vocab("/usr/bin/echo"));
        assert!(is_navigation_vocab(r"C:\Windows\System32\find.exe"));
        assert!(!is_navigation_vocab("cargo"));
        assert!(!is_navigation_vocab("grep-then-fix"));
        assert!(!is_navigation_vocab(""));

        // A long clean run of a utility binary with no topic must not be
        // detected as a learnable flow, while a named topic still can be.
        let mut ep = Episode::new("");
        for r in 1..=8 {
            ep.push_bounded(step(r, "run_terminal", "grep", true, ""), 16);
        }
        assert!(LongSuccess::default().detect(&ep).is_none());
        ep.topic = "triage-logs".to_owned();
        assert!(LongSuccess::default().detect(&ep).is_some());
    }
}
