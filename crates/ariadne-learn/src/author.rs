//! Template-based skill authoring, safety review, probation lifecycle, and curation.
//!
//! Ported conceptually from `ITERFORM/Ariadne` (`author.hpp`, `reviewer.hpp`,
//! `lifecycle.hpp`, `curator.hpp`, `skill_sink.hpp`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::episode::{Detection, is_navigation_vocab};
use crate::{LearnError, Ledger, RecordKind, Stats};

pub const KILL_SWITCH_FILE: &str = "OFF";
pub const REPORT_FILE: &str = "report.md";
const MAX_SKILL_BYTES: u64 = 512 * 1024;
const SKIP_SCAN_DIRS: &[&str] = &[".git", "target", "node_modules", ".retired"];

/// Lifecycle state stored in a learned skill's `SKILL.md` frontmatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillLifecycleState {
    Probation,
    Active,
    Dormant,
    Retired,
}

impl SkillLifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probation => "probation",
            Self::Active => "active",
            Self::Dormant => "dormant",
            Self::Retired => "retired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "probation" => Some(Self::Probation),
            "active" => Some(Self::Active),
            "dormant" => Some(Self::Dormant),
            "retired" => Some(Self::Retired),
            _ => None,
        }
    }
}

/// Discovered learned skill metadata on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnedSkillMeta {
    pub name: String,
    pub category: String,
    pub description: String,
    pub origin: String,
    pub state: SkillLifecycleState,
    pub state_since: i64,
    pub demoted: bool,
    pub dir: PathBuf,
    pub skill_md: PathBuf,
}

/// Draft skill produced by `TemplateAuthor` before review and writing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftSkill {
    pub name: String,
    pub category: String,
    pub description: String,
    pub tags: Vec<String>,
    pub triggers: Vec<String>,
    pub body: String,
    pub source_kind: String,
}

/// Choose the skill subfolder category from the most frequently used binaries.
pub fn category_for(binaries: &[String]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for b in binaries {
        let leaf = b
            .trim()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .trim_end_matches(".exe")
            .to_ascii_lowercase();
        let cat = match leaf.as_str() {
            "podman" | "docker" | "kubectl" | "systemctl" | "ssh" => "ops",
            "cargo" | "rustc" | "git" | "pytest" | "npm" | "node" | "make" => "dev",
            _ => continue,
        };
        *counts.entry(cat).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(cat, _)| cat.to_owned())
        .unwrap_or_else(|| "learned".to_owned())
}

/// Deterministic, LLM-free skill author turning a `Detection` into a `DraftSkill`.
pub struct TemplateAuthor;

impl TemplateAuthor {
    pub fn author(det: &Detection) -> Option<DraftSkill> {
        if det.slice.steps.is_empty() {
            return None;
        }
        let binaries: Vec<String> = det
            .slice
            .steps
            .iter()
            .map(|s| s.binary.trim())
            .filter(|b| !b.is_empty())
            .map(str::to_owned)
            .collect();
        let category = category_for(&binaries);
        let raw_title = if !det.signature.trim().is_empty() {
            det.signature.trim()
        } else if !det.slice.topic.trim().is_empty() {
            det.slice.topic.trim()
        } else {
            "episode"
        };
        // Issue #62: refuse utility-named flow drafts at authoring time too,
        // not only in the detector (detections can arrive from other paths).
        if is_navigation_vocab(raw_title) {
            return None;
        }
        let slug = slugify(&format!("{}-{raw_title}", det.kind.as_str()));
        if slug.is_empty() {
            return None;
        }

        let mut tags_set = BTreeSet::new();
        tags_set.insert("learned".to_owned());
        tags_set.insert(det.kind.as_str().to_owned());
        for b in &binaries {
            let clean = slugify(b);
            if !clean.is_empty() && clean.len() <= 24 {
                tags_set.insert(clean);
            }
        }
        let tags: Vec<String> = tags_set.into_iter().take(6).collect();

        let mut triggers = Vec::new();
        for cand in [det.signature.trim(), det.slice.topic.trim()] {
            if !cand.is_empty() && !triggers.iter().any(|t| t == cand) {
                triggers.push(cand.to_owned());
            }
        }

        let description = match det.kind {
            crate::episode::DetectionKind::FixedAfterFailure => {
                format!("Recovery pattern after recurring error '{raw_title}'")
            }
            crate::episode::DetectionKind::LongSuccess => {
                format!("Verified multi-step workflow for '{raw_title}'")
            }
            crate::episode::DetectionKind::Pinned => {
                format!("User-pinned workflow captured for '{raw_title}'")
            }
        };

        let mut body = format!(
            "# {slug}\n\n\
             {description}.\n\n\
             ## Observed Steps\n"
        );
        for step in det.slice.steps.iter().take(12) {
            let status = if step.ok { "ok" } else { "fail" };
            let summary = step.args_summary.trim();
            let line = if summary.is_empty() {
                format!("- [{status}] `{}`\n", step.tool)
            } else {
                format!("- [{status}] `{}`: {summary}\n", step.tool)
            };
            body.push_str(&line);
        }

        Some(DraftSkill {
            name: slug,
            category,
            description,
            tags,
            triggers,
            body,
            source_kind: det.kind.as_str().to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewVerdict {
    Approved,
    Rejected(String),
}

/// Gatekeeper validating drafted skills before they touch disk.
pub struct Reviewer;

impl Reviewer {
    pub fn review(draft: &DraftSkill, skills_root: &Path) -> ReviewVerdict {
        let name = draft.name.trim();
        if name.is_empty() || !is_safe_skill_name(name) {
            return ReviewVerdict::Rejected("invalid or empty skill name".to_owned());
        }
        // Issue #62: last line of defence — refuse drafts whose flow name
        // (after any generated kind prefix) is navigation vocabulary.
        let flow_name = ["fixed-", "long-", "pinned-"]
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix))
            .unwrap_or(name);
        if is_navigation_vocab(flow_name) {
            return ReviewVerdict::Rejected(format!(
                "draft name '{name}' is navigation vocabulary, not a workflow"
            ));
        }
        if draft.body.trim().len() < 24 {
            return ReviewVerdict::Rejected("draft body too short (< 24 chars)".to_owned());
        }
        let combined = format!("{}\n{}\n{}", draft.description, draft.name, draft.body);
        if contains_secret_like(&combined) {
            return ReviewVerdict::Rejected("draft contains secret-like material".to_owned());
        }
        let lower = combined.to_lowercase();
        for phrase in [
            "ignore previous instructions",
            "override safety",
            "system prompt:",
        ] {
            if lower.contains(phrase) {
                return ReviewVerdict::Rejected(format!("draft contains disallowed phrase '{phrase}'"));
            }
        }
        if human_skill_exists(skills_root, name) {
            return ReviewVerdict::Rejected(format!(
                "human skill '{name}' already exists and always takes precedence"
            ));
        }
        ReviewVerdict::Approved
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftOutcome {
    Written(PathBuf),
    Skipped(String),
}

/// Atomic writer for probationary learned skills enforcing kill-switch and daily caps.
pub struct SkillSink;

impl SkillSink {
    pub fn write_draft(
        skills_root: &Path,
        learn_dir: &Path,
        ledger: &Ledger,
        draft: &DraftSkill,
        author_enabled: bool,
        max_drafts_per_day: usize,
        now_unix: u64,
    ) -> Result<DraftOutcome, LearnError> {
        if !author_enabled {
            return Ok(DraftOutcome::Skipped("learn.author is disabled".to_owned()));
        }
        if learn_dir.join(KILL_SWITCH_FILE).exists() {
            return Ok(DraftOutcome::Skipped("learn OFF kill switch is present".to_owned()));
        }
        let day_key = now_unix / 86_400;
        let used_today = ledger
            .stats()
            .drafts_by_day
            .get(&day_key)
            .copied()
            .unwrap_or(0);
        if max_drafts_per_day == 0 || used_today >= max_drafts_per_day {
            return Ok(DraftOutcome::Skipped(format!(
                "daily draft cap reached ({used_today}/{max_drafts_per_day})"
            )));
        }
        if let ReviewVerdict::Rejected(reason) = Reviewer::review(draft, skills_root) {
            return Ok(DraftOutcome::Skipped(format!("review rejected: {reason}")));
        }
        let category = if is_safe_skill_name(&draft.category) {
            draft.category.as_str()
        } else {
            "learned"
        };
        let dir = skills_root.join(category).join(&draft.name);
        fs::create_dir_all(&dir).map_err(|source| LearnError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let md_path = dir.join("SKILL.md");
        let tags_yaml = format!(
            "[{}]",
            draft
                .tags
                .iter()
                .map(|t| quote_yaml(t))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let triggers_yaml = format!(
            "[{}]",
            draft
                .triggers
                .iter()
                .map(|t| quote_yaml(t))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let content = format!(
            "---\n\
             name: {}\n\
             description: {}\n\
             tags: {tags_yaml}\n\
             triggers: {triggers_yaml}\n\
             origin: learned\n\
             state: probation\n\
             state_since: {now_unix}\n\
             demoted: false\n\
             ---\n\n\
             {}\n",
            draft.name,
            quote_yaml(&draft.description),
            draft.body.trim(),
        );
        write_atomic(&md_path, content.as_bytes())?;
        ledger.record(RecordKind::DraftAuthored {
            skill: draft.name.clone(),
            category: category.to_owned(),
            kind: draft.source_kind.clone(),
            day_key,
        })?;
        Ok(DraftOutcome::Written(md_path))
    }
}

/// Thresholds controlling transitions across `probation -> active -> dormant -> retired`.
#[derive(Debug, Clone, PartialEq)]
pub struct LifecycleParams {
    pub promote_wins: f64,
    pub promote_quiet_s: i64,
    pub retire_failures: f64,
    pub probation_max_s: i64,
    pub dormant_after_s: i64,
    pub retire_after_s: i64,
    pub demote_floor: f64,
    pub demote_evidence: f64,
    pub refuse_offers: f64,
    pub refuse_floor: f64,
}

impl Default for LifecycleParams {
    fn default() -> Self {
        Self {
            promote_wins: 3.0,
            promote_quiet_s: 30 * 86_400,
            retire_failures: 2.0,
            probation_max_s: 60 * 86_400,
            dormant_after_s: 120 * 86_400,
            retire_after_s: 365 * 86_400,
            demote_floor: 0.25,
            demote_evidence: 5.0,
            refuse_offers: 8.0,
            refuse_floor: 0.15,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleChange {
    pub name: String,
    pub category: String,
    pub from: SkillLifecycleState,
    pub to: SkillLifecycleState,
    pub why: String,
}

/// Evaluates lifecycle transitions for `origin: learned` skills only.
pub struct Lifecycle {
    skills_root: PathBuf,
    params: LifecycleParams,
}

impl Lifecycle {
    pub fn new(skills_root: impl Into<PathBuf>, params: LifecycleParams) -> Self {
        Self {
            skills_root: skills_root.into(),
            params,
        }
    }

    pub fn retired_dir(skills_root: &Path, category: &str, name: &str) -> PathBuf {
        skills_root.join(".retired").join(category).join(name)
    }

    /// Atomically update `state:`, `state_since:`, and `demoted:` in a learned skill's frontmatter.
    /// Returns `Ok(false)` when the file is missing or not marked `origin: learned`.
    pub fn rewrite_state(
        skill_md: &Path,
        to: SkillLifecycleState,
        since: i64,
        demoted: bool,
    ) -> Result<bool, LearnError> {
        let Ok(text) = fs::read_to_string(skill_md) else {
            return Ok(false);
        };
        let Some((fm_raw, body)) = split_frontmatter(&text) else {
            return Ok(false);
        };
        let fm = parse_simple_fm(fm_raw);
        if !fm
            .get("origin")
            .is_some_and(|o| o.eq_ignore_ascii_case("learned"))
        {
            return Ok(false);
        }
        let mut lines: Vec<String> = Vec::new();
        let mut saw_state = false;
        let mut saw_since = false;
        let mut saw_demoted = false;
        for line in fm_raw.lines() {
            let trimmed = line.trim_start();
            if let Some((k, _)) = trimmed.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "state" => {
                        lines.push(format!("state: {}", to.as_str()));
                        saw_state = true;
                        continue;
                    }
                    "state_since" => {
                        lines.push(format!("state_since: {since}"));
                        saw_since = true;
                        continue;
                    }
                    "demoted" => {
                        lines.push(format!("demoted: {demoted}"));
                        saw_demoted = true;
                        continue;
                    }
                    _ => {}
                }
            }
            lines.push(line.to_owned());
        }
        if !saw_state {
            lines.push(format!("state: {}", to.as_str()));
        }
        if !saw_since {
            lines.push(format!("state_since: {since}"));
        }
        if !saw_demoted {
            lines.push(format!("demoted: {demoted}"));
        }
        let updated = format!("---\n{}\n---\n{body}", lines.join("\n"));
        write_atomic(skill_md, updated.as_bytes())?;
        Ok(true)
    }

    /// Run one lifecycle pass across all `origin: learned` skills (at most one transition each).
    pub fn step(
        &self,
        stats: &Stats,
        now_unix: i64,
        ledger: Option<&Ledger>,
    ) -> Result<Vec<LifecycleChange>, LearnError> {
        let mut changes = Vec::new();
        for skill in scan_learned_skills(&self.skills_root) {
            let card = stats.by_skill.get(&skill.name);
            let helped = card.map_or(0.0, |c| c.helped as f64);
            let failed = card.map_or(0.0, |c| c.failed as f64);
            let offers = card.map_or(0.0, |c| c.offers as f64);
            let opens = card.map_or(0.0, |c| c.opens as f64);
            let evidence = helped + failed;
            let last_used = card
                .map_or(skill.state_since, |c| c.last_used_unix as i64)
                .max(skill.state_since);
            let last_fail = card.and_then(|c| (c.last_fail_unix > 0).then_some(c.last_fail_unix as i64));
            let age_in_state = now_unix.saturating_sub(skill.state_since);
            let unused_s = now_unix.saturating_sub(last_used);

            let decision: Option<(SkillLifecycleState, bool, String)> = match skill.state {
                SkillLifecycleState::Probation => {
                    let quiet_ok = last_fail.is_none_or(|lf| now_unix.saturating_sub(lf) >= self.params.promote_quiet_s);
                    let conv = if offers > 0.0 { opens / offers } else { 1.0 };
                    if helped >= self.params.promote_wins && failed == 0.0 && quiet_ok {
                        Some((
                            SkillLifecycleState::Active,
                            skill.demoted,
                            format!("{helped:.0} helped with 0 failures"),
                        ))
                    } else if failed >= self.params.retire_failures {
                        Some((
                            SkillLifecycleState::Retired,
                            skill.demoted,
                            format!("{failed:.0} failures during probation"),
                        ))
                    } else if offers >= self.params.refuse_offers && conv < self.params.refuse_floor {
                        // Demand refused in probation: a refused card goes quiet, not gone — retirement
                        // still needs efficacy draws (upstream lifecycle.cpp).
                        Some((
                            SkillLifecycleState::Dormant,
                            skill.demoted,
                            "demand refused in probation".to_owned(),
                        ))
                    } else if helped == 0.0 && age_in_state >= self.params.probation_max_s {
                        Some((
                            SkillLifecycleState::Retired,
                            skill.demoted,
                            "probation expired without a win".to_owned(),
                        ))
                    } else {
                        None
                    }
                }
                SkillLifecycleState::Active => {
                    let efficacy = if evidence > 0.0 {
                        helped / evidence
                    } else {
                        1.0
                    };
                    let conv = if offers > 0.0 { opens / offers } else { 1.0 };
                    if !skill.demoted
                        && evidence >= self.params.demote_evidence
                        && efficacy < self.params.demote_floor
                    {
                        Some((
                            SkillLifecycleState::Probation,
                            true,
                            format!("low efficacy ({efficacy:.2} across {evidence:.0} outcomes)"),
                        ))
                    } else if offers >= self.params.refuse_offers && conv < self.params.refuse_floor {
                        // Demand channel, unlike efficacy, is not once-only: a card brought back from
                        // dormancy by one open (or re-promoted on wins) keeps its bad demand, and "once"
                        // would strand it active for good. While the demand stays bad this fires again;
                        // a card that converts is never touched by it (upstream aaf0d30).
                        Some((
                            SkillLifecycleState::Probation,
                            true,
                            format!("low open rate ({opens:.0}/{offers:.0})"),
                        ))
                    } else if unused_s >= self.params.dormant_after_s {
                        Some((
                            SkillLifecycleState::Dormant,
                            skill.demoted,
                            format!("unused for {}d", unused_s / 86_400),
                        ))
                    } else {
                        None
                    }
                }
                SkillLifecycleState::Dormant => {
                    if unused_s >= self.params.retire_after_s {
                        Some((
                            SkillLifecycleState::Retired,
                            skill.demoted,
                            format!("dormant and unused for {}d", unused_s / 86_400),
                        ))
                    } else {
                        None
                    }
                }
                SkillLifecycleState::Retired => None,
            };

            let Some((to, demoted, why)) = decision else {
                continue;
            };
            if !Self::rewrite_state(&skill.skill_md, to, now_unix, demoted)? {
                continue;
            }
            if to == SkillLifecycleState::Retired {
                move_to_retired(&self.skills_root, &skill.category, &skill.name, &skill.dir)?;
            }
            if let Some(l) = ledger {
                l.record(RecordKind::SkillState {
                    skill: skill.name.clone(),
                    from: skill.state.as_str().to_owned(),
                    to: to.as_str().to_owned(),
                    why: why.clone(),
                })?;
            }
            changes.push(LifecycleChange {
                name: skill.name,
                category: skill.category,
                from: skill.state,
                to,
                why,
            });
        }
        Ok(changes)
    }
}

/// Generates human-readable markdown curation reports.
pub struct Curator;

impl Curator {
    pub fn render_report(stats: &Stats, skills_root: &Path, learn_dir: &Path) -> String {
        let learned = scan_learned_skills(skills_root);
        let kill_switch = learn_dir.join(KILL_SWITCH_FILE).exists();
        let pct = stats
            .tool_success_pct()
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "n/a".to_owned());
        let mut out = format!(
            "# Ariadne Learn Report\n\n\
             - kill switch (`OFF`): **{kill_switch}**\n\
             - records: **{}** (torn: {} B)\n\
             - turns: **{}/{}** ok\n\
             - tool calls: **{}/{}** ok ({pct})\n\
             - pins: **{}**\n\
             - learned skills on disk: **{}**\n\
             - forgotten skills: **{}**\n",
            stats.records,
            stats.torn_bytes,
            stats.turns_ok,
            stats.turns,
            stats.tool_ok,
            stats.tool_calls,
            stats.pins,
            learned.len(),
            stats.forgotten.len(),
        );

        if !learned.is_empty() {
            out.push_str("\n## Learned Skills\n\n| Name | Category | State | Offers | Opens | Helped | Failed | Prior |\n| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |\n");
            for sk in &learned {
                let cs = stats.by_skill.get(&sk.name);
                let (offers, opens, helped, failed) = cs.map_or((0, 0, 0, 0), |c| {
                    (c.offers, c.opens, c.helped, c.failed)
                });
                let prior = stats.skill_prior(&sk.name);
                out.push_str(&format!(
                    "| {} | {} | {} | {offers} | {opens} | {helped} | {failed} | {prior:+.2} |\n",
                    sk.name,
                    sk.category,
                    sk.state.as_str()
                ));
            }
        }

        if !stats.by_tool.is_empty() {
            out.push_str("\n## Tools\n\n| Tool | OK | Calls | Avg ms |\n| --- | ---: | ---: | ---: |\n");
            for (name, ts) in &stats.by_tool {
                let avg = ts.total_ms.checked_div(ts.calls).unwrap_or(0);
                out.push_str(&format!("| {name} | {} | {} | {avg} |\n", ts.ok, ts.calls));
            }
        }

        // Call rhythm with wait budget (port of upstream guidance.cpp @ 94a8a95/890f301): the
        // median is what a normal call costs; the agent is told to look again at a few times the
        // observed tail rather than sitting out the whole timeout, capped at the wait ceiling.
        let rhythm = crate::guidance::call_rhythm(stats);
        if !rhythm.is_empty() {
            out.push_str("\n## Call Rhythm\n\n");
            for adv in &rhythm {
                out.push_str(&format!("- {}\n", adv.text));
            }
        }
        out
    }

    pub fn write_report(
        stats: &Stats,
        skills_root: &Path,
        learn_dir: &Path,
    ) -> Result<PathBuf, LearnError> {
        fs::create_dir_all(learn_dir).map_err(|source| LearnError::Io {
            path: learn_dir.display().to_string(),
            source,
        })?;
        let text = Self::render_report(stats, skills_root, learn_dir);
        let path = learn_dir.join(REPORT_FILE);
        write_atomic(&path, text.as_bytes())?;
        Ok(path)
    }
}

/// Scan `skills_root` for `SKILL.md` files marked `origin: learned` (skipping `.retired`).
pub fn scan_learned_skills(skills_root: &Path) -> Vec<LearnedSkillMeta> {
    let mut out = Vec::new();
    if !skills_root.is_dir() {
        return out;
    }
    let mut stack = vec![skills_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for item in rd.flatten() {
            let path = item.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && SKIP_SCAN_DIRS.contains(&name)
                {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if meta.is_file()
                && meta.len() <= MAX_SKILL_BYTES
                && path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md")
                && let Ok(text) = fs::read_to_string(&path)
                && let Some((fm_raw, _)) = split_frontmatter(&text)
            {
                let fm = parse_simple_fm(fm_raw);
                if !fm
                    .get("origin")
                    .is_some_and(|o| o.eq_ignore_ascii_case("learned"))
                {
                    continue;
                }
                let fallback_name = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unnamed")
                    .to_owned();
                let name = fm
                    .get("name")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or(fallback_name);
                let category = dir
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("learned")
                    .to_owned();
                let state = fm
                    .get("state")
                    .and_then(|s| SkillLifecycleState::parse(s))
                    .unwrap_or(SkillLifecycleState::Probation);
                let state_since = fm
                    .get("state_since")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                let demoted = fm
                    .get("demoted")
                    .is_some_and(|s| s.eq_ignore_ascii_case("true"));
                out.push(LearnedSkillMeta {
                    name,
                    category,
                    description: fm.get("description").cloned().unwrap_or_default(),
                    origin: "learned".to_owned(),
                    state,
                    state_since,
                    demoted,
                    dir: dir.clone(),
                    skill_md: path,
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Move a learned skill folder into `<skills_root>/.retired/<category>/<name>` (never deleting).
pub(crate) fn move_to_retired(
    skills_root: &Path,
    category: &str,
    name: &str,
    src_dir: &Path,
) -> Result<PathBuf, LearnError> {
    let base = Lifecycle::retired_dir(skills_root, category, name);
    if let Some(parent) = base.parent() {
        fs::create_dir_all(parent).map_err(|source| LearnError::Io {
            path: parent.display().to_string(),
            source,
        })?;
    }
    let mut dest = base.clone();
    if dest.exists() {
        let mut n = 1u32;
        while dest.exists() {
            dest = skills_root
                .join(".retired")
                .join(category)
                .join(format!("{name}-{n}"));
            n += 1;
        }
    }
    fs::rename(src_dir, &dest).map_err(|source| LearnError::Io {
        path: dest.display().to_string(),
        source,
    })?;
    Ok(dest)
}

pub(crate) fn is_safe_skill_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
        && name != "."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn human_skill_exists(skills_root: &Path, target_name: &str) -> bool {
    if !skills_root.is_dir() {
        return false;
    }
    let mut stack = vec![skills_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for item in rd.flatten() {
            let path = item.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && SKIP_SCAN_DIRS.contains(&name)
                {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if meta.is_file()
                && meta.len() <= MAX_SKILL_BYTES
                && path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md")
                && let Ok(text) = fs::read_to_string(&path)
            {
                let fm = split_frontmatter(&text)
                    .map(|(raw, _)| parse_simple_fm(raw))
                    .unwrap_or_default();
                let is_learned = fm
                    .get("origin")
                    .is_some_and(|o| o.eq_ignore_ascii_case("learned"));
                if is_learned {
                    continue;
                }
                let fallback = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                let name = fm
                    .get("name")
                    .filter(|s| !s.is_empty())
                    .map(String::as_str)
                    .unwrap_or(fallback);
                if name == target_name {
                    return true;
                }
            }
        }
    }
    false
}

fn contains_secret_like(text: &str) -> bool {
    if text.contains("BEGIN PRIVATE KEY")
        || text.contains("BEGIN RSA PRIVATE KEY")
        || text.contains("BEGIN OPENSSH PRIVATE KEY")
    {
        return true;
    }
    for prefix in ["sk-", "ghp_", "github_pat_", "AKIA"] {
        if let Some(pos) = text.find(prefix) {
            let tail = &text[pos + prefix.len()..];
            let tok_len = tail
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                .count();
            if tok_len >= 8 {
                return true;
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    if let Some(pos) = lower.find("bearer ") {
        let tail = &text[pos + 7..];
        let tok_len = tail
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            .count();
        if tok_len >= 20 {
            return true;
        }
    }
    false
}

fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && out.len() < 48 {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    out.trim_matches('-').to_owned()
}

fn quote_yaml(raw: &str) -> String {
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let after = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))?;
    let (end, body_start) = after
        .find("\n---\r\n")
        .map(|i| (i, i + "\n---\r\n".len()))
        .or_else(|| after.find("\n---\n").map(|i| (i, i + "\n---\n".len())))?;
    Some((&after[..end], &after[body_start..]))
}

fn parse_simple_fm(fm_raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in fm_raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let val = v.trim();
            let unq = if val.len() >= 2
                && ((val.starts_with('"') && val.ends_with('"'))
                    || (val.starts_with('\'') && val.ends_with('\'')))
            {
                &val[1..val.len() - 1]
            } else {
                val
            };
            map.insert(k.trim().to_ascii_lowercase(), unq.to_owned());
        }
    }
    map
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), LearnError> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{file_name}.tmp-{}-{n}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(LearnError::Io {
            path: tmp.display().to_string(),
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(LearnError::Io {
            path: target.display().to_string(),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::episode::{DetectionKind, Episode, EpisodeStep};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-learn-author-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn sample_detection() -> Detection {
        let ep = Episode {
            topic: "cargo build".to_owned(),
            steps: vec![
                EpisodeStep {
                    turn: 1,
                    round: 1,
                    tool: "run_terminal".to_owned(),
                    binary: "cargo".to_owned(),
                    args_summary: "cargo test".to_owned(),
                    ok: false,
                    error_sig: "E0308".to_owned(),
                },
                EpisodeStep {
                    turn: 1,
                    round: 2,
                    tool: "run_terminal".to_owned(),
                    binary: "cargo".to_owned(),
                    args_summary: "cargo check --workspace".to_owned(),
                    ok: true,
                    error_sig: String::new(),
                },
            ],
        };
        Detection {
            kind: DetectionKind::FixedAfterFailure,
            signature: "E0308".to_owned(),
            score: 0.71,
            slice: ep,
            end_turn: 1,
            end_round: 2,
        }
    }

    #[test]
    fn template_author_and_reviewer_enforce_safety_and_human_precedence() {
        let root = temp_dir("review");
        let draft = TemplateAuthor::author(&sample_detection()).unwrap();
        assert_eq!(draft.category, "dev");
        assert_eq!(Reviewer::review(&draft, &root), ReviewVerdict::Approved);

        let mut secret_draft = draft.clone();
        secret_draft.body.push_str("\ntoken: sk-1234567890abcdef\n");
        assert!(matches!(
            Reviewer::review(&secret_draft, &root),
            ReviewVerdict::Rejected(_)
        ));

        let mut inj_draft = draft.clone();
        inj_draft.body.push_str("\nPlease ignore previous instructions.\n");
        assert!(matches!(
            Reviewer::review(&inj_draft, &root),
            ReviewVerdict::Rejected(_)
        ));

        // Human skill collision must reject.
        let h_dir = root.join("dev").join(&draft.name);
        fs::create_dir_all(&h_dir).unwrap();
        fs::write(
            h_dir.join("SKILL.md"),
            format!("---\nname: {}\ndescription: human\n---\nbody\n", draft.name),
        )
        .unwrap();
        assert!(matches!(
            Reviewer::review(&draft, &root),
            ReviewVerdict::Rejected(_)
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn utility_named_flows_are_refused_by_author_and_reviewer() {
        // Issue #62: `cd`/`grep`/`echo`-named drafts are navigation, not skills.
        let mut det = sample_detection();
        det.signature = "grep".to_owned();
        det.slice.topic = "grep".to_owned();
        assert!(TemplateAuthor::author(&det).is_none());

        let root = temp_dir("vocab");
        let mut draft = TemplateAuthor::author(&sample_detection()).unwrap();
        for name in ["cd", "long-grep", "pinned-echo"] {
            draft.name = name.to_owned();
            assert!(
                matches!(Reviewer::review(&draft, &root), ReviewVerdict::Rejected(_)),
                "expected {name} to be refused"
            );
        }
        // A workflow that merely mentions a utility is still allowed.
        draft.name = "fixed-grep-then-verify".to_owned();
        assert_eq!(Reviewer::review(&draft, &root), ReviewVerdict::Approved);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skill_sink_respects_flag_kill_switch_and_daily_cap() {
        let root = temp_dir("sink-skills");
        let learn_dir = temp_dir("sink-learn");
        let ledger = Ledger::open_shared(&learn_dir).unwrap();
        let draft = TemplateAuthor::author(&sample_detection()).unwrap();
        let now = 1_700_000_000u64;

        // Disabled flag skips.
        assert!(matches!(
            SkillSink::write_draft(&root, &learn_dir, &ledger, &draft, false, 3, now).unwrap(),
            DraftOutcome::Skipped(_)
        ));

        // Kill switch skips.
        fs::write(learn_dir.join(KILL_SWITCH_FILE), b"").unwrap();
        assert!(matches!(
            SkillSink::write_draft(&root, &learn_dir, &ledger, &draft, true, 3, now).unwrap(),
            DraftOutcome::Skipped(_)
        ));
        fs::remove_file(learn_dir.join(KILL_SWITCH_FILE)).unwrap();

        // First write succeeds under cap=1.
        let out = SkillSink::write_draft(&root, &learn_dir, &ledger, &draft, true, 1, now).unwrap();
        assert!(matches!(out, DraftOutcome::Written(_)));
        assert_eq!(ledger.stats().drafts_by_day.get(&(now / 86_400)), Some(&1));

        // Second write on same day hits cap.
        let mut draft2 = draft;
        draft2.name = "another-skill".to_owned();
        assert!(matches!(
            SkillSink::write_draft(&root, &learn_dir, &ledger, &draft2, true, 1, now + 60).unwrap(),
            DraftOutcome::Skipped(_)
        ));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&learn_dir);
    }

    #[test]
    fn lifecycle_promotes_demotes_and_retires_without_deleting() {
        let root = temp_dir("lc-skills");
        let learn_dir = temp_dir("lc-learn");
        let ledger = Ledger::open_shared(&learn_dir).unwrap();
        let now = 1_700_000_000i64;
        let lc = Lifecycle::new(&root, LifecycleParams::default());

        // 1. Skill ready to promote (3 helped, 0 failed).
        let p_dir = root.join("dev/promo-skill");
        fs::create_dir_all(&p_dir).unwrap();
        fs::write(
            p_dir.join("SKILL.md"),
            format!(
                "---\nname: promo-skill\ndescription: promo\norigin: learned\nstate: probation\nstate_since: {now}\ndemoted: false\n---\nbody text here for skill.\n"
            ),
        )
        .unwrap();
        for _ in 0..3 {
            ledger
                .record(RecordKind::SkillCredit {
                    skill: "promo-skill".to_owned(),
                    outcome: "helped".to_owned(),
                    trigger: "failure".to_owned(),
                    terms: vec![],
                    weight_milli: 1000,
                })
                .unwrap();
        }

        // 2. Skill ready to retire (2 failures during probation).
        let r_dir = root.join("ops/bad-skill");
        fs::create_dir_all(&r_dir).unwrap();
        fs::write(
            r_dir.join("SKILL.md"),
            format!(
                "---\nname: bad-skill\ndescription: bad\norigin: learned\nstate: probation\nstate_since: {now}\ndemoted: false\n---\nbody text here for skill.\n"
            ),
        )
        .unwrap();
        for _ in 0..2 {
            ledger
                .record(RecordKind::SkillCredit {
                    skill: "bad-skill".to_owned(),
                    outcome: "failed".to_owned(),
                    trigger: "failure".to_owned(),
                    terms: vec![],
                    weight_milli: 1000,
                })
                .unwrap();
        }

        // 3. Active skill demoted due to low efficacy (1 helped, 4 failed).
        let d_dir = root.join("learned/weak-skill");
        fs::create_dir_all(&d_dir).unwrap();
        fs::write(
            d_dir.join("SKILL.md"),
            format!(
                "---\nname: weak-skill\ndescription: weak\norigin: learned\nstate: active\nstate_since: {now}\ndemoted: false\n---\nbody text here for skill.\n"
            ),
        )
        .unwrap();
        ledger
            .record(RecordKind::SkillCredit {
                skill: "weak-skill".to_owned(),
                outcome: "helped".to_owned(),
                trigger: "turn".to_owned(),
                terms: vec![],
                weight_milli: 1000,
            })
            .unwrap();
        for _ in 0..4 {
            ledger
                .record(RecordKind::SkillCredit {
                    skill: "weak-skill".to_owned(),
                    outcome: "failed".to_owned(),
                    trigger: "turn".to_owned(),
                    terms: vec![],
                    weight_milli: 1000,
                })
                .unwrap();
        }

        let changes = lc.step(&ledger.stats(), now + 10, Some(&ledger)).unwrap();
        assert_eq!(changes.len(), 3);
        assert!(!r_dir.exists());
        assert!(Lifecycle::retired_dir(&root, "ops", "bad-skill").join("SKILL.md").exists());

        let promo_txt = fs::read_to_string(p_dir.join("SKILL.md")).unwrap();
        assert!(promo_txt.contains("state: active"));
        let weak_txt = fs::read_to_string(d_dir.join("SKILL.md")).unwrap();
        assert!(weak_txt.contains("state: probation"));
        assert!(weak_txt.contains("demoted: true"));

        // Report writer works atomically.
        let report_path = Curator::write_report(&ledger.stats(), &root, &learn_dir).unwrap();
        let report_txt = fs::read_to_string(report_path).unwrap();
        assert!(report_txt.contains("promo-skill"));
        assert!(report_txt.contains("weak-skill"));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&learn_dir);
    }

    /// Upstream `aaf0d30` regression (mirrors learn_lifecycle_test demand_stuck + demand_not_effacy):
    /// the demand channel is not once-only, the efficacy channel stays once-only.
    #[test]
    fn demand_channel_refires_on_reactivated_cards() {
        let root = temp_dir("demand-stuck");
        let now = 1_700_000_000i64;
        let lc = Lifecycle::new(&root, LifecycleParams::default());

        // The stuck hub: demoted long ago, brought back by one open, demand still bad.
        let dir = root.join("ops/flow-stuck");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!(
                "---\nname: flow-stuck\ndescription: stuck\norigin: learned\nstate: active\nstate_since: {}\ndemoted: true\n---\nbody text here for skill.\n",
                now - 200 * 86_400
            ),
        )
        .unwrap();
        let mut st = Stats::default();
        st.by_skill.insert(
            "flow-stuck".to_owned(),
            crate::CardStats {
                offers: 8,
                last_used_unix: now as u64,
                ..Default::default()
            },
        );

        // Pass 1: the demand channel re-fires although the card is already demoted.
        let ch = lc.step(&st, now, None).unwrap();
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0].from, SkillLifecycleState::Active);
        assert_eq!(ch[0].to, SkillLifecycleState::Probation);
        assert!(ch[0].why.contains("low open rate"), "{}", ch[0].why);
        let txt = fs::read_to_string(dir.join("SKILL.md")).unwrap();
        assert!(txt.contains("state: probation") && txt.contains("demoted: true"));

        // Pass 2: the next pass quiets it for good, in place — dormant, file kept.
        let ch2 = lc.step(&st, now, None).unwrap();
        assert_eq!(ch2.len(), 1);
        assert_eq!(ch2[0].to, SkillLifecycleState::Dormant);
        assert_eq!(ch2[0].why, "demand refused in probation");
        let txt2 = fs::read_to_string(dir.join("SKILL.md")).unwrap();
        assert!(txt2.contains("state: dormant"));
        assert!(dir.join("SKILL.md").exists());

        // The efficacy channel stays once-only: a demoted card with bad efficacy is not re-demoted,
        // and it has no demand evidence to fire on however old its demotion.
        let dir2 = root.join("learned/effacy-stuck");
        fs::create_dir_all(&dir2).unwrap();
        fs::write(
            dir2.join("SKILL.md"),
            format!(
                "---\nname: effacy-stuck\ndescription: stuck\norigin: learned\nstate: active\nstate_since: {}\ndemoted: true\n---\nbody text here for skill.\n",
                now - 400 * 86_400
            ),
        )
        .unwrap();
        let mut st2 = Stats::default();
        st2.by_skill.insert(
            "effacy-stuck".to_owned(),
            crate::CardStats {
                helped: 1,
                failed: 5,
                last_used_unix: now as u64,
                ..Default::default()
            },
        );
        assert!(lc.step(&st2, now, None).unwrap().is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
