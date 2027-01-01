//! Call-rhythm guidance (port of the C++ reference `src/learn/guidance.cpp` at RC-0.3.0,
//! commits `94a8a95` and `890f301`). Pure over the fold: the ring is the recent past, the
//! thresholds are the noise floor, and every line answers "what does normal look like here,
//! and what is expensive about it". The rhythm carries a wait budget — expect ~p50, look
//! again at ~2*p90 (500ms floor) rather than sitting out the whole timeout — capped at the
//! foreground wait ceiling: a budget nobody can beat is not advice.

use crate::Stats;

/// Slots in the per-tool measured-duration ring (upstream `kDurRing`). A ring, not a
/// histogram: the fold stays bounded and deterministic, and guidance only ever asks for
/// percentiles of the recent ring.
pub const DUR_RING: usize = 64;

/// Tools speak from this many measured calls up (upstream `kMinMeasured`); below it, silence.
pub const MIN_MEASURED: u64 = 8;

/// Wait budget floor: a call that legitimately takes a moment should not be interrupted at
/// 500ms just because the median is small (upstream `kMinBudget`).
const MIN_BUDGET_MS: u64 = 500;

/// The default foreground bound a call can sit at (upstream `kWaitCeiling`): a budget at or
/// beyond it is no advice at all, so the line falls back to the median alone.
pub const WAIT_CEILING_MS: u64 = 120_000;

/// One rhythm line: the tool key and its fully rendered advice text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallAdvice {
    pub key: String,
    pub text: String,
}

/// Nearest-rank percentile of the ring's measured durations (upstream `percentile`). The ring
/// is unordered with respect to values (it is a write ring), so sort a copy.
fn percentile(durs: &[u64], pct: u64) -> u64 {
    if durs.is_empty() {
        return 0;
    }
    let mut v = durs.to_vec();
    v.sort_unstable();
    let n = v.len() as i64;
    let idx = (pct as i64 * n + 99) / 100 - 1;
    let idx = idx.clamp(0, n - 1) as usize;
    v[idx]
}

fn fmt_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// Rhythm advice per tool with enough measured history, deterministic (BTreeMap order).
pub fn call_rhythm(stats: &Stats) -> Vec<CallAdvice> {
    let mut out = Vec::new();
    for (name, ts) in &stats.by_tool {
        let ring_len = ts.dur_ring.len() as u64;
        if ring_len < MIN_MEASURED {
            continue; // below the measured threshold: silence
        }
        let p50 = percentile(&ts.dur_ring, 50);
        let p90 = percentile(&ts.dur_ring, 90);
        let failed = ts.calls.saturating_sub(ts.ok);
        let fail_pct = if ts.calls > 0 {
            100.0 * failed as f64 / ts.calls as f64
        } else {
            0.0
        };
        let mut text = format!(
            "{name}  n={} measured={}  p50 {}  p90 {}  fail {:.0}%",
            ts.calls,
            ring_len,
            fmt_ms(p50),
            fmt_ms(p90),
            fail_pct
        );
        // Bimodal: the tail sits far above the median and long in absolute terms. That is what a
        // stuck call looks like; the median is what a normal one looks like.
        if p90 >= 4 * p50 && p90 >= 2000 {
            text.push_str("  bimodal: a stuck call looks like this");
        }
        // Fast-fail: failures dominate and are short. Retrying is cheap; the pattern is worth a look.
        if ts.calls > 0 && failed * 2 >= ts.calls && p50 <= 500 {
            text.push_str("  fast-fail: cheap to retry");
        }
        // Wait budget: the median is what a normal call costs and the tail is what a slow one
        // costs. Looking again at a few times the tail beats sitting out the whole timeout — a
        // command that answers in 11ms does not deserve 120s of patience.
        let mut budget = if p90 > WAIT_CEILING_MS / 2 {
            p90
        } else {
            (2 * p90).max(MIN_BUDGET_MS)
        };
        budget = budget.min(WAIT_CEILING_MS);
        text.push_str(&format!("  expect ~{}", fmt_ms(p50)));
        if budget < WAIT_CEILING_MS {
            text.push_str(&format!(
                ", look again at ~{} rather than waiting out the timeout",
                fmt_ms(budget)
            ));
        }
        out.push(CallAdvice {
            key: name.clone(),
            text,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RecordKind, Stats};

    fn stats_with(tool: &str, durs: &[u64], ok: u64) -> Stats {
        let mut s = Stats::default();
        for (i, d) in durs.iter().enumerate() {
            s.apply(&crate::Record {
                seq: i as u64,
                ts_unix: 1,
                kind: RecordKind::ToolOutcome {
                    name: tool.to_owned(),
                    ok: (i as u64) < ok,
                    duration_ms: *d,
                },
            });
        }
        s
    }

    #[test]
    fn ring_keeps_the_last_dur_ring_measured_durations() {
        let durs: Vec<u64> = (1..=70).collect();
        let s = stats_with("run_terminal", &durs, 70);
        let ts = s.by_tool["run_terminal"].clone();
        assert_eq!(ts.dur_ring.len(), DUR_RING);
        assert_eq!(ts.dur_ring.first(), Some(&7u64)); // the oldest two are evicted
        assert_eq!(ts.dur_ring.last(), Some(&70u64));
    }

    #[test]
    fn unmeasured_calls_do_not_feed_the_ring() {
        let s = stats_with("run_terminal", &[0, 0, 5], 2);
        assert_eq!(s.by_tool["run_terminal"].dur_ring, vec![5]);
    }

    #[test]
    fn rhythm_is_silent_below_the_measured_threshold() {
        let s = stats_with("run_terminal", &std::iter::repeat_n(10u64, 7).collect::<Vec<_>>(), 7);
        assert!(call_rhythm(&s).is_empty()); // 7 measured calls are noise
    }

    #[test]
    fn rhythm_speaks_at_the_threshold_and_a_fast_call_gets_a_short_wait_budget() {
        let s = stats_with("run_terminal", &std::iter::repeat_n(10u64, 8).collect::<Vec<_>>(), 8);
        let rhythm = call_rhythm(&s);
        assert_eq!(rhythm.len(), 1);
        assert_eq!(rhythm[0].key, "run_terminal");
        assert!(rhythm[0].text.contains("p50 10ms"), "{}", rhythm[0].text);
        // wait budget: a 10ms call is looked at again at the 500ms floor, not at the full timeout
        assert!(
            rhythm[0]
                .text
                .contains("expect ~10ms, look again at ~500ms"),
            "{}",
            rhythm[0].text
        );
    }

    #[test]
    fn fast_failures_are_flagged() {
        let s = stats_with("run_terminal", &std::iter::repeat_n(50u64, 8).collect::<Vec<_>>(), 0);
        let rhythm = call_rhythm(&s);
        assert_eq!(rhythm.len(), 1);
        assert!(rhythm[0].text.contains("fast-fail"), "{}", rhythm[0].text);
    }

    #[test]
    fn bimodal_tails_are_flagged_and_the_budget_scales_with_the_tail() {
        let mut durs = vec![100u64; 6];
        durs.extend([9000u64; 2]);
        let s = stats_with("run_terminal", &durs, 8);
        let rhythm = call_rhythm(&s);
        assert_eq!(rhythm.len(), 1);
        assert!(rhythm[0].text.contains("bimodal"), "{}", rhythm[0].text);
        // the budget follows the tail: 2*p90 = 18.0s, so a slow-but-normal call is not interrupted at the floor
        assert!(
            rhythm[0].text.contains("look again at ~18.0s"),
            "{}",
            rhythm[0].text
        );
    }

    #[test]
    fn no_wait_budget_once_the_tail_reaches_the_timeout_ceiling() {
        let mut durs = vec![50_000u64; 6];
        durs.extend([200_000u64; 2]);
        let s = stats_with("run_terminal", &durs, 8);
        let rhythm = call_rhythm(&s);
        assert_eq!(rhythm.len(), 1);
        assert!(rhythm[0].text.contains("expect ~50.0s"), "{}", rhythm[0].text);
        // a budget nobody can beat is not advice: the median alone is reported
        assert!(
            !rhythm[0].text.contains("look again"),
            "{}",
            rhythm[0].text
        );
    }

    #[test]
    fn percentile_matches_nearest_rank() {
        let durs = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(percentile(&durs, 50), 4); // (50*8+99)/100-1 = 3 -> v[3]... check: idx=3 => durs[3]=4
        assert_eq!(percentile(&durs, 90), 8);
        assert_eq!(percentile(&[], 50), 0);
    }
}