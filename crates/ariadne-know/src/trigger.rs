//! Mid-turn and between-turn knowledge recall trigger state machine.
//!
//! Ported conceptually from `ITERFORM/Ariadne` Wave W1/W2 trigger rules.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::engineering::{CallRecord, engineering_failure};
use crate::tokenize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerKind {
    TurnStart,
    Shift,
    FirstEngineeringFailure,
    RepeatedFailure,
    Stall,
    ProactiveBetweenTurns,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerDecision {
    pub kind: TriggerKind,
    pub deep: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TriggerConfig {
    pub shift: bool,
    pub shift_deep: bool,
    pub shift_deep_per_turn: usize,
    pub failure: bool,
    pub stall: bool,
    pub proactive: bool,
    pub dup_call_threshold: usize,
    pub blind_read_threshold: usize,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            shift: true,
            shift_deep: true,
            shift_deep_per_turn: 2,
            failure: true,
            stall: true,
            proactive: true,
            dup_call_threshold: 2,
            blind_read_threshold: 3,
        }
    }
}

/// Tracks one agent turn and emits bounded recall triggers on failures, stalls,
/// topic shifts, and turn boundaries.
#[derive(Debug, Clone)]
pub struct TurnTriggerTracker {
    cfg: TriggerConfig,
    topic_tokens: BTreeSet<String>,
    shift_deep_used: usize,
    eng_failures: usize,
    failed_tools: BTreeSet<String>,
    call_counts: BTreeMap<String, usize>,
    dup_alerted: BTreeSet<String>,
    blind_reads: usize,
    blind_alerted: bool,
    calls_this_turn: usize,
    proactive_fired: bool,
}

impl TurnTriggerTracker {
    pub fn new(cfg: TriggerConfig) -> Self {
        Self {
            cfg,
            topic_tokens: BTreeSet::new(),
            shift_deep_used: 0,
            eng_failures: 0,
            failed_tools: BTreeSet::new(),
            call_counts: BTreeMap::new(),
            dup_alerted: BTreeSet::new(),
            blind_reads: 0,
            blind_alerted: false,
            calls_this_turn: 0,
            proactive_fired: false,
        }
    }

    /// Reset per-turn counters and seed initial topic tokens from the prompt.
    pub fn on_turn_start(&mut self, prompt: &str) -> TriggerDecision {
        self.topic_tokens = meaningful_tokens(prompt);
        self.shift_deep_used = 0;
        self.eng_failures = 0;
        self.failed_tools.clear();
        self.call_counts.clear();
        self.dup_alerted.clear();
        self.blind_reads = 0;
        self.blind_alerted = false;
        self.calls_this_turn = 0;
        self.proactive_fired = false;
        TriggerDecision {
            kind: TriggerKind::TurnStart,
            deep: false,
            reason: "turn start preflight".to_owned(),
        }
    }

    /// Inspect a completed tool call and return a trigger decision when warranted.
    pub fn on_call(&mut self, call: &CallRecord) -> Option<TriggerDecision> {
        self.calls_this_turn += 1;

        // 1. Engineering failures take highest priority.
        if self.cfg.failure && engineering_failure(call) {
            self.blind_reads = 0;
            self.eng_failures += 1;
            let repeated = !self.failed_tools.insert(call.tool.clone()) || self.eng_failures > 1;
            return Some(TriggerDecision {
                kind: if repeated {
                    TriggerKind::RepeatedFailure
                } else {
                    TriggerKind::FirstEngineeringFailure
                },
                deep: true,
                reason: if repeated {
                    format!("repeated engineering failure in {}", call.tool)
                } else {
                    format!("first engineering failure in {}", call.tool)
                },
            });
        }

        // 2. Duplicate call stall.
        if self.cfg.stall {
            let sig = format!("{}:{}", call.tool, call.args_snippet.trim());
            let count = self.call_counts.entry(sig.clone()).or_insert(0);
            *count += 1;
            if *count >= self.cfg.dup_call_threshold.max(2) && self.dup_alerted.insert(sig) {
                return Some(TriggerDecision {
                    kind: TriggerKind::Stall,
                    deep: false,
                    reason: format!("duplicate call to {} ({}x)", call.tool, *count),
                });
            }

            // 3. Consecutive blind reads without recall/edit.
            if is_blind_read_tool(&call.tool) {
                self.blind_reads += 1;
                if self.blind_reads >= self.cfg.blind_read_threshold.max(2) && !self.blind_alerted {
                    self.blind_alerted = true;
                    return Some(TriggerDecision {
                        kind: TriggerKind::Stall,
                        deep: false,
                        reason: format!("{} consecutive blind read calls", self.blind_reads),
                    });
                }
            } else {
                self.blind_reads = 0;
                self.blind_alerted = false;
            }
        }

        // 4. Topic shift based on token overlap with the current turn focus.
        if self.cfg.shift {
            let combined = format!("{} {}", call.args_snippet, call.output_snippet);
            let next_tokens = meaningful_tokens(&combined);
            if next_tokens.len() >= 3 && !self.topic_tokens.is_empty() {
                let overlap = next_tokens.intersection(&self.topic_tokens).count();
                if overlap == 0 {
                    self.topic_tokens = next_tokens;
                    let deep = self.cfg.shift_deep
                        && self.shift_deep_used < self.cfg.shift_deep_per_turn;
                    if deep {
                        self.shift_deep_used += 1;
                    }
                    return Some(TriggerDecision {
                        kind: TriggerKind::Shift,
                        deep,
                        reason: format!("topic shift after {}", call.tool),
                    });
                }
            }
        }

        None
    }

    /// Emit a between-turn proactive recall suggestion when a turn executed tools
    /// without consulting recalled knowledge.
    pub fn on_turn_end(&mut self, had_evidence: bool) -> Option<TriggerDecision> {
        if self.cfg.proactive && !had_evidence && self.calls_this_turn > 0 && !self.proactive_fired {
            self.proactive_fired = true;
            return Some(TriggerDecision {
                kind: TriggerKind::ProactiveBetweenTurns,
                deep: false,
                reason: "turn completed with tools but no recalled evidence".to_owned(),
            });
        }
        None
    }
}

fn is_blind_read_tool(name: &str) -> bool {
    matches!(name, "read_file" | "list_dir" | "grep_files" | "glob")
}

fn meaningful_tokens(text: &str) -> BTreeSet<String> {
    tokenize(text)
        .into_iter()
        .filter(|t| t.len() >= 4)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, args: &str, ok: bool, out: &str) -> CallRecord {
        CallRecord {
            tool: tool.to_owned(),
            args_snippet: args.to_owned(),
            ok,
            output_snippet: out.to_owned(),
        }
    }

    #[test]
    fn first_and_repeated_failures_trigger_deep_recall() {
        let mut tr = TurnTriggerTracker::new(TriggerConfig::default());
        assert_eq!(tr.on_turn_start("fix cargo build").kind, TriggerKind::TurnStart);

        let d1 = tr
            .on_call(&call("run_terminal", "cargo build", false, "error: missing"))
            .unwrap();
        assert_eq!(d1.kind, TriggerKind::FirstEngineeringFailure);
        assert!(d1.deep);

        let d2 = tr
            .on_call(&call("run_terminal", "cargo build", false, "error: still missing"))
            .unwrap();
        assert_eq!(d2.kind, TriggerKind::RepeatedFailure);
        assert!(d2.deep);
    }

    #[test]
    fn duplicate_call_and_blind_read_stalls_fire() {
        let mut tr = TurnTriggerTracker::new(TriggerConfig::default());
        tr.on_turn_start("inspect repo");

        assert!(tr.on_call(&call("read_file", "a.rs", true, "fn alpha() {}")).is_none());
        let dup = tr
            .on_call(&call("read_file", "a.rs", true, "fn alpha() {}"))
            .unwrap();
        assert_eq!(dup.kind, TriggerKind::Stall);
        assert!(dup.reason.contains("duplicate"));

        // Fresh read calls hit 3 consecutive blind reads.
        let mut tr2 = TurnTriggerTracker::new(TriggerConfig::default());
        tr2.on_turn_start("inspect alpha beta gamma delta");
        assert!(tr2.on_call(&call("read_file", "alpha.rs", true, "alpha")).is_none());
        assert!(tr2.on_call(&call("read_file", "beta.rs", true, "beta")).is_none());
        let blind = tr2
            .on_call(&call("grep_files", "gamma", true, "gamma"))
            .unwrap();
        assert_eq!(blind.kind, TriggerKind::Stall);
        assert!(blind.reason.contains("blind read"));
    }

    #[test]
    fn topic_shift_deep_is_capped_per_turn() {
        let cfg = TriggerConfig {
            shift_deep_per_turn: 1,
            blind_read_threshold: 10,
            ..TriggerConfig::default()
        };
        let mut tr = TurnTriggerTracker::new(cfg);
        tr.on_turn_start("debug database postgres migration");

        let s1 = tr
            .on_call(&call("run_terminal", "kubectl rollout restart", true, "deployment ingress"))
            .unwrap();
        assert_eq!(s1.kind, TriggerKind::Shift);
        assert!(s1.deep);

        let s2 = tr
            .on_call(&call("run_terminal", "frontend webpack bundle", true, "stylesheet shader"))
            .unwrap();
        assert_eq!(s2.kind, TriggerKind::Shift);
        assert!(!s2.deep);
    }

    #[test]
    fn proactive_between_turns_only_fires_without_evidence() {
        let mut tr = TurnTriggerTracker::new(TriggerConfig::default());
        tr.on_turn_start("check status");
        assert!(tr.on_turn_end(false).is_none());

        tr.on_call(&call("run_terminal", "uptime", true, "up 2 days"));
        assert!(tr.on_turn_end(true).is_none());
        let p = tr.on_turn_end(false).unwrap();
        assert_eq!(p.kind, TriggerKind::ProactiveBetweenTurns);
        assert!(tr.on_turn_end(false).is_none());
    }
}
