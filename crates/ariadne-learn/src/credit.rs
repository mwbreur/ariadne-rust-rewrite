//! Implicit credit attribution rules for offered/opened skills.
//!
//! Ported conceptually from `ITERFORM/Ariadne` (`include/dd/learn/credit.hpp`).

use serde::{Deserialize, Serialize};

/// Outcome assigned to one skill exposure once its observation window closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditOutcome {
    Helped,
    Failed,
    Ignored,
    Neutral,
}

impl CreditOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Helped => "helped",
            Self::Failed => "failed",
            Self::Ignored => "ignored",
            Self::Neutral => "neutral",
        }
    }
}

/// One offered or model-opened skill exposure and what happened in its window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exposure {
    pub skill: String,
    pub trigger: String,
    pub key: String,
    #[serde(default)]
    pub terms: Vec<String>,
    pub rank: usize,
    pub opened: bool,
    pub by_model: bool,
    pub error_recurred: bool,
    pub stalled: bool,
    pub vetoed: bool,
    pub turn_ended: bool,
    pub trailing_failures: usize,
    pub ts_unix: u64,
}

impl Exposure {
    /// Position-debiased weight in milli-units (`1000` for rank 0, `500` otherwise).
    pub fn weight_milli(&self) -> u32 {
        if self.rank == 0 { 1000 } else { 500 }
    }
}

/// Deterministic rule-based credit judge matching `docs/LEARN.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleCredit {
    pub failed_run: usize,
}

impl Default for RuleCredit {
    fn default() -> Self {
        Self { failed_run: 2 }
    }
}

impl RuleCredit {
    pub fn new(failed_run: usize) -> Self {
        Self { failed_run }
    }

    pub fn judge(&self, x: &Exposure) -> CreditOutcome {
        if x.vetoed {
            return CreditOutcome::Helped;
        }
        if !x.opened {
            return CreditOutcome::Ignored;
        }
        if x.error_recurred || x.stalled || x.trailing_failures >= self.failed_run {
            return CreditOutcome::Failed;
        }
        if x.turn_ended && x.trailing_failures == 0 {
            return CreditOutcome::Helped;
        }
        CreditOutcome::Neutral
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_exposure() -> Exposure {
        Exposure {
            skill: "rust-build".to_owned(),
            trigger: "failure".to_owned(),
            key: "E0308".to_owned(),
            terms: vec!["cargo".to_owned(), "mismatch".to_owned()],
            rank: 0,
            opened: true,
            by_model: false,
            error_recurred: false,
            stalled: false,
            vetoed: false,
            turn_ended: true,
            trailing_failures: 0,
            ts_unix: 1_700_000_000,
        }
    }

    #[test]
    fn rule_credit_covers_all_branches_and_position_weights() {
        let judge = RuleCredit::default();

        let mut x = base_exposure();
        assert_eq!(x.weight_milli(), 1000);
        assert_eq!(judge.judge(&x), CreditOutcome::Helped);

        x.rank = 2;
        assert_eq!(x.weight_milli(), 500);

        x.vetoed = true;
        x.opened = false;
        assert_eq!(judge.judge(&x), CreditOutcome::Helped);

        x.vetoed = false;
        assert_eq!(judge.judge(&x), CreditOutcome::Ignored);

        x.opened = true;
        x.error_recurred = true;
        assert_eq!(judge.judge(&x), CreditOutcome::Failed);

        x.error_recurred = false;
        x.stalled = true;
        assert_eq!(judge.judge(&x), CreditOutcome::Failed);

        x.stalled = false;
        x.trailing_failures = 2;
        assert_eq!(judge.judge(&x), CreditOutcome::Failed);

        x.trailing_failures = 1;
        x.turn_ended = false;
        assert_eq!(judge.judge(&x), CreditOutcome::Neutral);

        x.trailing_failures = 0;
        x.turn_ended = false;
        assert_eq!(judge.judge(&x), CreditOutcome::Neutral);
    }
}
