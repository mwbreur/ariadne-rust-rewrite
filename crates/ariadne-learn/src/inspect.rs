//! Read-only inspection views over `<home>/learn/` plus reversible `forget`.
//!
//! Ported conceptually from `ITERFORM/Ariadne` (`include/dd/learn/inspect.hpp`).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde_json::json;

use crate::author::{
    Curator, KILL_SWITCH_FILE, REPORT_FILE, SkillLifecycleState, is_safe_skill_name,
    move_to_retired, scan_learned_skills,
};
use crate::{Ledger, RecordKind};

#[derive(Debug, Clone)]
pub struct InspectPaths {
    pub learn_dir: PathBuf,
    pub skills_root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectResult {
    pub ok: bool,
    pub text: String,
}

impl InspectResult {
    fn ok(text: impl Into<String>) -> Self {
        Self {
            ok: true,
            text: text.into(),
        }
    }

    fn err(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: text.into(),
        }
    }
}

/// Read-only summary of the learn ledger, kill switch, and learned skills by state.
pub fn status(p: &InspectPaths) -> InspectResult {
    let st = match Ledger::load_readonly(&p.learn_dir) {
        Ok(s) => s,
        Err(e) => return InspectResult::err(format!("cannot read ledger: {e}")),
    };
    let learned = scan_learned_skills(&p.skills_root);
    let mut by_state: BTreeMap<&str, usize> = BTreeMap::new();
    for sk in &learned {
        *by_state.entry(sk.state.as_str()).or_insert(0) += 1;
    }
    let off = p.learn_dir.join(KILL_SWITCH_FILE).exists();
    let pct = st
        .tool_success_pct()
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "n/a".to_owned());

    let mut out = format!(
        "learn dir:   {}\n\
         kill switch: {}\n\
         records:     {} (torn {} B)\n\
         turns:       {}/{} ok\n\
         tool calls:  {}/{} ok ({pct})\n\
         pins:        {}\n\
         forgotten:   {}\n\
         learned:     {} (probation={} active={} dormant={} retired={})\n",
        p.learn_dir.display(),
        if off { "OFF" } else { "on" },
        st.records,
        st.torn_bytes,
        st.turns_ok,
        st.turns,
        st.tool_ok,
        st.tool_calls,
        st.pins,
        st.forgotten.len(),
        learned.len(),
        by_state.get("probation").copied().unwrap_or(0),
        by_state.get("active").copied().unwrap_or(0),
        by_state.get("dormant").copied().unwrap_or(0),
        by_state.get("retired").copied().unwrap_or(0),
    );
    if !st.by_tool.is_empty() {
        out.push_str("by tool:\n");
        for (name, ts) in &st.by_tool {
            let avg = ts.total_ms.checked_div(ts.calls).unwrap_or(0);
            out.push_str(&format!("  {:<22} {}/{} ok (avg {avg}ms)\n", name, ts.ok, ts.calls));
        }
    }
    if !st.by_skill.is_empty() {
        out.push_str("by skill:\n");
        for (name, cs) in &st.by_skill {
            let flag = if st.forgotten.contains(name) {
                " [forgotten]"
            } else {
                ""
            };
            out.push_str(&format!(
                "  {:<22} offers={} opens={} helped={} failed={} prior={:+.2}{flag}\n",
                name,
                cs.offers,
                cs.opens,
                cs.helped,
                cs.failed,
                st.skill_prior(name),
            ));
        }
    }
    InspectResult::ok(out)
}

/// Explain a skill's provenance, state, credit statistics, learned terms, and triggers.
pub fn why(p: &InspectPaths, skill: &str) -> InspectResult {
    let name = skill.trim();
    if name.is_empty() {
        return InspectResult::err("skill name is required");
    }
    let st = match Ledger::load_readonly(&p.learn_dir) {
        Ok(s) => s,
        Err(e) => return InspectResult::err(format!("cannot read ledger: {e}")),
    };
    let disk = scan_learned_skills(&p.skills_root)
        .into_iter()
        .find(|s| s.name == name);
    let stats = st.by_skill.get(name);
    let forgotten = st.forgotten.contains(name);

    let mut out = format!("skill:     {name}\n");
    if let Some(sk) = &disk {
        out.push_str(&format!(
            "origin:    {}\ncategory:  {}\nstate:     {} (demoted={})\npath:      {}\n",
            sk.origin,
            sk.category,
            sk.state.as_str(),
            sk.demoted,
            sk.skill_md.display()
        ));
    } else {
        out.push_str("origin:    not a learned skill on disk\n");
    }
    out.push_str(&format!("forgotten: {forgotten}\n"));
    if let Some(cs) = stats {
        out.push_str(&format!(
            "offers:    {}\nopens:     {}\nhelped:    {}\nfailed:    {}\nignored:   {}\nprior:     {:+.3}\n",
            cs.offers,
            cs.opens,
            cs.helped,
            cs.failed,
            cs.ignored,
            st.skill_prior(name),
        ));
        if !cs.terms.is_empty() {
            let terms: Vec<String> = cs
                .terms
                .iter()
                .map(|(t, n)| format!("{t}({n})"))
                .collect();
            out.push_str(&format!("terms:     {}\n", terms.join(", ")));
        }
        if !cs.triggers.is_empty() {
            out.push_str(&format!("triggers:  {}\n", cs.triggers.join(", ")));
        }
    } else {
        out.push_str("credit:    no recorded credit events\n");
    }
    InspectResult::ok(out)
}

/// Read `<learn>/report.md` if present, otherwise render a fresh report read-only.
pub fn report(p: &InspectPaths) -> InspectResult {
    let path = p.learn_dir.join(REPORT_FILE);
    if let Ok(text) = fs::read_to_string(&path)
        && !text.trim().is_empty()
    {
        return InspectResult::ok(text);
    }
    let st = match Ledger::load_readonly(&p.learn_dir) {
        Ok(s) => s,
        Err(e) => return InspectResult::err(format!("cannot read ledger: {e}")),
    };
    InspectResult::ok(Curator::render_report(&st, &p.skills_root, &p.learn_dir))
}

/// Export deterministic sorted JSONL covering tools, skills, and learned skills on disk.
pub fn export_jsonl(p: &InspectPaths) -> InspectResult {
    let st = match Ledger::load_readonly(&p.learn_dir) {
        Ok(s) => s,
        Err(e) => return InspectResult::err(format!("cannot read ledger: {e}")),
    };
    let mut lines = Vec::new();
    for (name, ts) in &st.by_tool {
        lines.push(
            json!({
                "kind": "tool",
                "name": name,
                "calls": ts.calls,
                "ok": ts.ok,
                "total_ms": ts.total_ms,
            })
            .to_string(),
        );
    }
    for (name, cs) in &st.by_skill {
        lines.push(
            json!({
                "kind": "skill_credit",
                "name": name,
                "offers": cs.offers,
                "opens": cs.opens,
                "helped": cs.helped,
                "failed": cs.failed,
                "ignored": cs.ignored,
                "prior": st.skill_prior(name),
                "forgotten": st.forgotten.contains(name),
                "terms": cs.terms,
                "triggers": cs.triggers,
            })
            .to_string(),
        );
    }
    for sk in scan_learned_skills(&p.skills_root) {
        lines.push(
            json!({
                "kind": "learned_skill",
                "name": sk.name,
                "category": sk.category,
                "state": sk.state.as_str(),
                "demoted": sk.demoted,
                "state_since": sk.state_since,
                "path": sk.skill_md.display().to_string(),
            })
            .to_string(),
        );
    }
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    InspectResult::ok(text)
}

/// Record a forget tombstone and move any matching `origin: learned` skill to `.retired/`.
/// Human skills are never touched or deleted.
pub fn forget(p: &InspectPaths, skill: &str, now_unix: u64) -> InspectResult {
    let name = skill.trim();
    if !is_safe_skill_name(name) {
        return InspectResult::err(format!("invalid skill name '{name}'"));
    }
    let ledger = match Ledger::open_shared(&p.learn_dir) {
        Ok(l) => l,
        Err(e) => return InspectResult::err(format!("cannot open ledger: {e}")),
    };
    let disk = scan_learned_skills(&p.skills_root)
        .into_iter()
        .find(|s| s.name == name);
    let mut retired_to: Option<PathBuf> = None;
    if let Some(sk) = disk {
        let _ = crate::author::Lifecycle::rewrite_state(
            &sk.skill_md,
            SkillLifecycleState::Retired,
            now_unix as i64,
            sk.demoted,
        );
        match move_to_retired(&p.skills_root, &sk.category, &sk.name, &sk.dir) {
            Ok(dest) => retired_to = Some(dest),
            Err(e) => return InspectResult::err(format!("cannot retire '{name}': {e}")),
        }
    }
    if let Err(e) = ledger.record(RecordKind::SkillForget {
        skill: name.to_owned(),
        ts_unix: now_unix,
    }) {
        return InspectResult::err(format!("cannot record forget tombstone: {e}"));
    }
    match retired_to {
        Some(dest) => InspectResult::ok(format!("forgot '{name}' (retired to {})", dest.display())),
        None => InspectResult::ok(format!(
            "forgot '{name}' (tombstone recorded; no learned skill moved)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_paths(tag: &str) -> InspectPaths {
        static N: AtomicU64 = AtomicU64::new(1);
        let id = N.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "ariadne-learn-inspect-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let learn_dir = base.join("learn");
        let skills_root = base.join("skills");
        fs::create_dir_all(&learn_dir).unwrap();
        fs::create_dir_all(&skills_root).unwrap();
        InspectPaths {
            learn_dir,
            skills_root,
        }
    }

    #[test]
    fn inspect_status_why_report_export_and_forget_roundtrip() {
        let p = temp_paths("rt");
        let ledger = Ledger::open_shared(&p.learn_dir).unwrap();
        ledger
            .record(RecordKind::SkillCredit {
                skill: "auto-cargo".to_owned(),
                outcome: "helped".to_owned(),
                trigger: "failure".to_owned(),
                terms: vec!["cargo".to_owned()],
                weight_milli: 1000,
            })
            .unwrap();

        let learned_dir = p.skills_root.join("dev/auto-cargo");
        fs::create_dir_all(&learned_dir).unwrap();
        fs::write(
            learned_dir.join("SKILL.md"),
            "---\nname: auto-cargo\ndescription: cargo fix\norigin: learned\nstate: probation\nstate_since: 10\ndemoted: false\n---\nbody text here for auto-cargo.\n",
        )
        .unwrap();

        let human_dir = p.skills_root.join("dev/human-tool");
        fs::create_dir_all(&human_dir).unwrap();
        fs::write(
            human_dir.join("SKILL.md"),
            "---\nname: human-tool\ndescription: human skill\n---\nnever touch me.\n",
        )
        .unwrap();

        let st = status(&p);
        assert!(st.ok);
        assert!(st.text.contains("auto-cargo"));
        assert!(st.text.contains("probation=1"));

        let w = why(&p, "auto-cargo");
        assert!(w.ok);
        assert!(w.text.contains("origin:    learned"));
        assert!(w.text.contains("helped:    1"));
        assert!(w.text.contains("cargo(1)"));

        let rep = report(&p);
        assert!(rep.ok);
        assert!(rep.text.contains("# Ariadne Learn Report"));

        let exp = export_jsonl(&p);
        assert!(exp.ok);
        assert!(exp.text.contains("\"kind\":\"skill_credit\""));
        assert!(exp.text.contains("\"kind\":\"learned_skill\""));

        // Forget rejects traversal.
        assert!(!forget(&p, "../evil", 100).ok);

        // Forget retires learned skill without deleting it.
        let fg = forget(&p, "auto-cargo", 100);
        assert!(fg.ok);
        assert!(!learned_dir.exists());
        assert!(p.skills_root.join(".retired/dev/auto-cargo/SKILL.md").exists());

        // Forget never moves or deletes a human skill.
        let fgh = forget(&p, "human-tool", 101);
        assert!(fgh.ok);
        assert!(human_dir.join("SKILL.md").exists());

        let base = p.learn_dir.parent().unwrap().to_path_buf();
        let _ = fs::remove_dir_all(base);
    }
}
