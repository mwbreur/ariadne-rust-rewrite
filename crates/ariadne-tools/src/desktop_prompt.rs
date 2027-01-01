//! Desktop operating discipline injected into the system prompt when the
//! desktop toolset is live (issue #64, Wave 11 / W20).
//!
//! The contract encodes hard-won precision rules so the model does not burn
//! turns re-screenshotting, repeating dead coordinates, or narrating actions
//! it never executed.

/// The desktop precision contract appended to the built-in system prompt.
///
/// Kept as one static string so prompt snapshots and tests can compare it
/// byte-for-byte.
pub fn desktop_contract() -> &'static str {
    "\n- Desktop precision protocol:\n\
     - Calibrate ONCE per session with a gridded screenshot \
      (desktop_screenshot with grid=true), then track only deltas between \
      captures; do not re-capture the full screen repeatedly.\n\
     - Use desktop_detect_change and its bbox to see what actually moved \
      instead of guessing from stale pixels.\n\
     - Act, don't larp: every desktop_* call must advance the task; never \
      simulate, rehearse, or narrate an action you have not executed.\n\
     - Never repeat a dead coordinate: if an action produced changed=false, \
      do not retry the same pixel — re-calibrate or relocate the target.\n\
     - Prefer screen-absolute coordinates (x/y) over window-relative ones \
      whenever the window may move or resize.\n\
     - Plan ahead and execute in batches with desktop_act rather than firing \
      single actions round-trip by round-trip."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_encodes_every_discipline_rule() {
        let c = desktop_contract();
        for marker in [
            "Calibrate ONCE",
            "gridded screenshot",
            "track only deltas",
            "Act, don't larp",
            "Never repeat a dead coordinate",
            "screen-absolute",
            "desktop_act",
            "execute in batches",
            "changed=false",
        ] {
            assert!(c.contains(marker), "contract missing '{marker}'");
        }
    }
}