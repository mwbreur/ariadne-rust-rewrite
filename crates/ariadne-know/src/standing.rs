//! Standing-memory pins: local term triggers keyed by curated memory ids.
//!
//! Ported from `ITERFORM/Ariadne` (`src/know/memory_catalogue.cpp` standing_terms +
//! `src/know/router.cpp` QuestionNote attachment, commit `f213e3e`, issue #88 / wave 12).
//! Upstream indexes the pinned cards tag-only (BM25 with name/group/gist weights zeroed) and
//! offers the top hits when the turn's topic matches. With a handful of operator-pinned ids the
//! idf term degenerates, so this port scores whole-phrase term presence in the turn context —
//! same observable behavior: a pinned card is attached when its terms surface in the topic.

use std::collections::BTreeMap;

/// One operator pin: curated memory id -> trigger term (+ cached gist for the notice).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingPin {
    pub id: String,
    pub term: String,
    pub gist: String,
}

/// A pin whose terms surfaced in the turn context.
#[derive(Debug, Clone, PartialEq)]
pub struct StandingHit {
    pub id: String,
    pub score: f32,
    pub gist: String,
}

#[derive(Debug, Clone)]
pub struct StandingIndex {
    pins: Vec<StandingPin>,
}

/// True when `needle` occurs in `hay` on word boundaries (no mid-word false positives).
fn contains_whole(hay: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0;
    let mut start = 0;
    while let Some(rel) = hay[start..].find(needle) {
        let at = start + rel;
        let before_ok = at == 0 || !hay[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric());
        let end = at + needle.len();
        let after_ok =
            end >= hay.len() || !hay[end..].chars().next().is_some_and(|c| c.is_alphanumeric());
        if before_ok && after_ok {
            count += 1;
        }
        start = at + needle.len().max(1);
    }
    count
}

impl StandingIndex {
    pub fn new(pins: Vec<StandingPin>) -> Self {
        Self { pins }
    }

    pub fn is_empty(&self) -> bool {
        self.pins.is_empty()
    }

    /// Top-`k` pins whose whole term occurs in the (squashed, lowercased) context, most
    /// frequent first. Upstream asks the tag-only index for 3 (`standing()` → search(q, 3)).
    pub fn matches(&self, context: &str, k: usize) -> Vec<StandingHit> {
        let hay = context.to_lowercase();
        let mut hits: Vec<StandingHit> = self
            .pins
            .iter()
            .filter_map(|pin| {
                let term = pin.term.trim().to_lowercase();
                let score = contains_whole(&hay, &term);
                (score > 0).then(|| StandingHit {
                    id: pin.id.clone(),
                    score: score as f32,
                    gist: pin.gist.clone(),
                })
            })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        hits.truncate(k);
        hits
    }
}

/// The notice line the router attaches upstream (`Deliverer::notice("standing_memory", uri + " " + gist)`).
pub fn standing_notice(hit: &StandingHit) -> String {
    let gist = hit.gist.lines().next().unwrap_or("").trim();
    if gist.is_empty() {
        format!("standing_memory #{}", hit.id)
    } else {
        format!("standing_memory #{} {}", hit.id, gist)
    }
}

/// Gist cache from a batch `mazemaker_get` response (`{"count":N,"results":[{"id":..,
/// "memory":{"content":..}}]}`): memory id -> first content line, capped at 160 chars.
/// Anything the pod did not answer cleanly degrades to an empty map (notices then carry just the id).
pub fn parse_pinned_gists(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return out;
    };
    let Some(rows) = value.get("results").and_then(serde_json::Value::as_array) else {
        return out;
    };
    for row in rows {
        let memory = row.get("memory");
        let id = row
            .get("id")
            .or_else(|| memory.and_then(|m| m.get("id")))
            .and_then(serde_json::Value::as_u64);
        let Some(id) = id else { continue };
        let content = memory
            .and_then(|m| m.get("content"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let gist: String = content.lines().next().unwrap_or("").trim().chars().take(160).collect();
        if !gist.is_empty() {
            out.insert(id.to_string(), gist);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(id: &str, term: &str, gist: &str) -> StandingPin {
        StandingPin {
            id: id.to_owned(),
            term: term.to_owned(),
            gist: gist.to_owned(),
        }
    }

    #[test]
    fn pinned_term_in_context_is_a_hit() {
        let idx = StandingIndex::new(vec![pin("103443", "issue sweep", "the ariadne issue sweep state")]);
        let hits = idx.matches("keeping the ariadne issue sweep green before the release", 3);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "103443");
        assert!(hits[0].score >= 1.0);
    }

    #[test]
    fn no_mid_word_false_positives() {
        let idx = StandingIndex::new(vec![pin("1", "port", "the pod port")]);
        assert!(idx.matches("the export report is ready", 3).is_empty());
        assert!(!idx.matches("the port 8080 config", 3).is_empty());
    }

    #[test]
    fn multi_word_terms_and_case_do_not_matter() {
        let idx = StandingIndex::new(vec![pin("7", "standing memories", "operator-pinned cards")]);
        assert!(!idx.matches("document STANDING MEMORIES in the config template", 3).is_empty());
    }

    #[test]
    fn top_k_cap_and_frequency_order() {
        let idx = StandingIndex::new(vec![
            pin("1", "alpha", "a"),
            pin("2", "beta", "b"),
            pin("3", "gamma", "c"),
        ]);
        let ctx = "alpha alpha alpha beta gamma";
        let hits = idx.matches(ctx, 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, "1"); // most frequent first
        assert_eq!(hits[1].id, "2"); // score tie broken by id
    }

    #[test]
    fn empty_index_and_empty_term_never_hit() {
        assert!(StandingIndex::new(vec![]).matches("anything", 3).is_empty());
        let idx = StandingIndex::new(vec![pin("9", "  ", "x")]);
        assert!(idx.matches("anything", 3).is_empty());
    }

    #[test]
    fn notice_renders_id_and_first_gist_line() {
        let hit = StandingHit {
            id: "42".to_owned(),
            score: 1.0,
            gist: "first line\nsecond line".to_owned(),
        };
        assert_eq!(standing_notice(&hit), "standing_memory #42 first line");
        let bare = StandingHit {
            id: "43".to_owned(),
            score: 1.0,
            gist: String::new(),
        };
        assert_eq!(standing_notice(&bare), "standing_memory #43");
    }

    #[test]
    fn gists_parse_from_the_batch_get_response() {
        let text = r#"{"count": 2, "results": [
            {"id": 103443, "found": true, "memory": {"id": 103443, "label": "status:x", "content": "first line\nsecond line"}},
            {"id": 7, "found": false}
        ]}"#;
        let gists = parse_pinned_gists(text);
        assert_eq!(gists.get("103443").map(String::as_str), Some("first line"));
        assert!(!gists.contains_key("7"));
    }

    #[test]
    fn gists_degrade_cleanly_on_unusable_responses() {
        assert!(parse_pinned_gists("not json at all").is_empty());
        assert!(parse_pinned_gists(r#"{"count": 0, "results": []}"#).is_empty());
        assert!(parse_pinned_gists(r#"{"ok": true}"#).is_empty());
    }
}