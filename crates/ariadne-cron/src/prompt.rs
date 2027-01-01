//! Cron prompt composition and `[SILENT]` handling (issue #59).
//!
//! Port of upstream `_build_job_prompt` / `is_silent`: the model sees the cron hint
//! first (delivering answers is the scheduler's job, and `[SILENT]` teaches the
//! suppression convention), then any pre-run script output, then each explicitly
//! configured skill body, then the operator's instruction verbatim. The composed
//! context is inspectable: which skills were injected (or missing) is reported
//! separately so execution stays auditable.

/// The cron prompt hint (parity with the upstream `[SYSTEM: ...]` banner).
pub const CRON_PROMPT_HINT: &str = "[SYSTEM: This is a scheduled background task executed by the Ariadne cron runner. \
Do not attempt to deliver your answer to any chat platform; the runner captures and stores it. \
If nothing requires attention or action, begin your reply with [SILENT] so user-facing delivery is suppressed while the full result is still recorded for audit.]";

/// A composed cron prompt plus its audit metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedPrompt {
    /// Full text sent to the model. The operator instruction appears verbatim at the end.
    pub text: String,
    /// Skills whose bodies were injected, in configured order.
    pub skills_used: Vec<String>,
    /// Configured skill names that could not be loaded (flagged, never silently dropped).
    pub skills_missing: Vec<String>,
}

/// Build the cron prompt from the job instruction, an optional pre-run script note,
/// and `(name, Option<body>)` skill pairs. `None` bodies mean the skill was
/// configured but not found; those names are reported in `skills_missing`.
pub fn build_job_prompt(
    instruction: &str,
    script_note: Option<&str>,
    skills: &[(String, Option<String>)],
) -> ComposedPrompt {
    let mut sections: Vec<String> = vec![CRON_PROMPT_HINT.to_owned()];

    if let Some(note) = script_note.map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!("[Pre-run script output]\n{note}"));
    }

    let mut skills_used = Vec::new();
    let mut skills_missing = Vec::new();
    let mut skill_blocks = Vec::new();
    for (name, body) in skills {
        match body {
            Some(b) => {
                skills_used.push(name.clone());
                skill_blocks.push(format!("[Skill: {name}]\n{}", b.trim()));
            }
            None => skills_missing.push(name.clone()),
        }
    }
    if !skill_blocks.is_empty() {
        sections.push(skill_blocks.join("\n\n"));
    }
    if !skills_missing.is_empty() {
        sections.push(format!(
            "[Skills not found: {}]",
            skills_missing.join(", ")
        ));
    }

    sections.push(instruction.trim().to_owned());
    ComposedPrompt {
        text: sections.join("\n\n"),
        skills_used,
        skills_missing,
    }
}

/// `"​[SILENT]"` anywhere in the trimmed, uppercased answer suppresses delivery
/// (the Python `SILENT_MARKER` rule) while the result stays auditable.
pub fn is_silent(final_response: &str) -> bool {
    final_response
        .trim()
        .to_uppercase()
        .contains("[SILENT]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composes_hint_script_skills_then_instruction_verbatim() {
        let composed = build_job_prompt(
            "  check the digest pipeline  ",
            Some("disk at 91%"),
            &[
                ("healthcheck".to_owned(), Some("Use the health tool.".to_owned())),
                ("ghost".to_owned(), None),
            ],
        );
        assert!(composed.text.starts_with(CRON_PROMPT_HINT));
        assert!(composed.text.contains("[Pre-run script output]\ndisk at 91%"));
        assert!(composed.text.contains("[Skill: healthcheck]\nUse the health tool."));
        assert!(composed.text.contains("[Skills not found: ghost]"));
        // Original instruction preserved verbatim (trimmed) as the final section.
        assert!(composed.text.ends_with("check the digest pipeline"));
        assert_eq!(composed.skills_used, vec!["healthcheck".to_owned()]);
        assert_eq!(composed.skills_missing, vec!["ghost".to_owned()]);
    }

    #[test]
    fn no_script_and_no_skills_yields_hint_plus_instruction() {
        let composed = build_job_prompt("do the thing", None, &[]);
        assert_eq!(
            composed.text,
            format!("{CRON_PROMPT_HINT}\n\ndo the thing")
        );
        assert!(composed.skills_used.is_empty());
        assert!(composed.skills_missing.is_empty());
    }

    #[test]
    fn silent_detection_matches_marker_case_insensitively() {
        assert!(is_silent("[SILENT]"));
        assert!(is_silent("  all clear [silent] done  "));
        assert!(!is_silent("all systems nominal"));
        assert!(!is_silent(""));
    }
}