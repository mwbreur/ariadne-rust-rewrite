//! Local skills catalogue with BM25F ranking and strict path-contained viewing.
//!
//! Ported conceptually from `ITERFORM/Ariadne` (`src/know/bm25.cpp`,
//! `src/skills/registry.cpp`, `src/core/yaml.cpp`).

pub mod engineering;
pub mod deep;
pub mod recall;
pub mod standing;
pub mod trigger;
pub mod tripwire;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use engineering::{
    CallRecord, EngineeringQuery, EvidenceUse, TurnStarted, engineering_failure, engineering_task,
};
pub use recall::{
    Hit, Layer, Partitioned, Prefetch, RECALL_FLOOR, SYSTEM_NOTE_PREAMBLE, is_bookkeeping, layer_of,
    neutralize, parse_hits, partition, recall_context, render_layers, render_line, render_memory_head, squash,
};
pub use standing::{StandingHit, StandingIndex, StandingPin, parse_pinned_gists, standing_notice};
pub use trigger::{TriggerConfig, TriggerDecision, TriggerKind, TurnTriggerTracker};
pub use tripwire::{RuleAction, TripwireEngine, TripwireRule, load_rules_dir, parse_maze_rule_row};

const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".retired"];
const MAX_SKILL_BYTES: u64 = 512 * 1024;

// BM25F parameters and field weights.
const K1: f64 = 1.2;
const B: f64 = 0.75;
const W_NAME: f64 = 3.0;
const W_TAGS: f64 = 2.0;
const W_DESC: f64 = 1.5;
const W_BODY: f64 = 1.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCard {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub state: String,
    pub dir: PathBuf,
    pub skill_md: PathBuf,
    pub body: String,
}

impl SkillCard {
    pub fn is_learned(&self) -> bool {
        self.origin.eq_ignore_ascii_case("learned")
    }

    pub fn is_probation(&self) -> bool {
        self.is_learned() && self.state.eq_ignore_ascii_case("probation")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub score: f64,
}

/// Lowercase alphanumeric tokenization (ASCII + Unicode letters/digits).
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn unquote(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return s[1..s.len() - 1].to_owned();
    }
    s.to_owned()
}

/// Parse optional YAML frontmatter (`---` ... `---`) handling UTF-8 BOM,
/// `key: value`, and simple `- item` list blocks (skipping `#` comments).
pub fn parse_frontmatter(content: &str) -> (BTreeMap<String, String>, &str) {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut meta = BTreeMap::new();

    let Some(after_open) = content
        .strip_prefix("---\r\n")
        .or_else(|| content.strip_prefix("---\n"))
    else {
        return (meta, content);
    };

    let close_pos = after_open
        .find("\n---\r\n")
        .map(|i| (i, i + "\n---\r\n".len()))
        .or_else(|| after_open.find("\n---\n").map(|i| (i, i + "\n---\n".len())))
        .or_else(|| {
            if after_open.ends_with("\n---") {
                Some((after_open.len() - 4, after_open.len()))
            } else {
                None
            }
        });
    let Some((yaml_end, body_start)) = close_pos else {
        return (meta, content);
    };

    let lines: Vec<&str> = after_open[..yaml_end]
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        if line.is_empty() || line.starts_with('#') {
            i += 1;
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if val.is_empty() {
                let mut items = Vec::new();
                let mut j = i + 1;
                while j < lines.len() {
                    let sub = lines[j].trim();
                    if sub.is_empty() || sub.starts_with('#') {
                        j += 1;
                        continue;
                    }
                    if let Some(item) = sub.strip_prefix("- ").or_else(|| sub.strip_prefix('-').filter(|s| s.is_empty())) {
                        items.push(unquote(item));
                        j += 1;
                    } else {
                        break;
                    }
                }
                if !items.is_empty() {
                    meta.insert(key, items.join(", "));
                    i = j;
                    continue;
                }
            } else {
                meta.insert(key, unquote(val));
            }
        }
        i += 1;
    }

    (meta, &after_open[body_start..])
}

#[derive(Default)]
struct DocIndex {
    tf: BTreeMap<String, f64>,
    len: f64,
}

/// Return a combined stopword set for the requested ISO language codes
/// (`en`, `de`, `nl`, `fr`, `es`). Short technical tokens (`os`, `ci`, `var`,
/// `id`, `io`, `fs`, `db`) are intentionally excluded.
pub fn stopwords_for_languages(langs: &[String]) -> BTreeSet<&'static str> {
    const EN: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "are", "was", "were", "been",
        "have", "has", "had", "not", "but", "you", "your", "can", "will", "into", "about",
        "what", "when", "where", "which", "who", "how", "why", "all", "any", "our", "out",
        "use", "used", "using", "just", "more", "some", "than", "then", "them", "they", "their",
        "there", "here", "does", "did", "done", "also", "very", "too", "its", "one", "two",
        "may", "might", "should", "would", "could", "over", "under", "again", "each", "both",
    ];
    const DE: &[&str] = &[
        "der", "die", "das", "und", "für", "mit", "eine", "einen", "einem", "einer", "nicht",
        "ist", "sind", "war", "werden", "wird", "auch", "noch", "nur", "schon", "wie", "was",
        "oder", "aber", "bei", "nach", "über", "unter", "durch", "zum", "zur", "vom", "auf",
        "aus", "dem", "den", "des", "sich", "ich", "wir", "ihr", "sie", "kann", "soll", "muss",
    ];
    const NL: &[&str] = &[
        "het", "een", "van", "voor", "met", "dat", "die", "dit", "zijn", "was", "waren", "niet",
        "maar", "ook", "nog", "wel", "als", "wat", "wie", "hoe", "waar", "aan", "bij", "uit",
        "door", "over", "onder", "naar", "kan", "zal", "moet", "zou", "ons", "onze", "hun",
        "heb", "heeft", "hebben", "wordt", "worden", "deze", "meer", "geen", "dan", "toch",
    ];
    const FR: &[&str] = &[
        "les", "des", "une", "pour", "par", "avec", "dans", "sur", "sous", "que", "qui", "quoi",
        "est", "sont", "était", "pas", "plus", "mais", "donc", "car", "nous", "vous", "ils",
        "elles", "son", "ses", "leur", "leurs", "tout", "tous", "cette", "ces", "aux", "peut",
        "faire", "comme", "même", "aussi", "très", "être", "avoir", "sans", "vers", "chez",
    ];
    const ES: &[&str] = &[
        "los", "las", "una", "uno", "para", "por", "con", "sin", "que", "como", "pero", "mas",
        "más", "del", "sus", "este", "esta", "estos", "estas", "ese", "esa", "son", "era",
        "fue", "ser", "estar", "hay", "muy", "también", "todo", "todos", "donde", "cuando",
        "sobre", "entre", "hasta", "desde", "puede", "hacer", "aquí", "alli", "allí", "solo",
    ];

    let mut set = BTreeSet::new();
    for lang in langs {
        let words: &[&str] = match lang.trim().to_ascii_lowercase().as_str() {
            "en" | "english" => EN,
            "de" | "german" => DE,
            "nl" | "dutch" => NL,
            "fr" | "french" => FR,
            "es" | "spanish" => ES,
            _ => continue,
        };
        set.extend(words.iter().copied());
    }
    set
}

/// Tokenize `text` and drop any token present in `stopwords`.
pub fn tokenize_with_stopwords(text: &str, stopwords: &BTreeSet<&'static str>) -> Vec<String> {
    tokenize(text)
        .into_iter()
        .filter(|t| !stopwords.contains(t.as_str()))
        .collect()
}

/// Configuration for automatic suppression of repeatedly ignored skills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RefusalConfig {
    pub enabled: bool,
    pub offers: usize,
    pub floor: f64,
    pub probe_turns: usize,
}

impl Default for RefusalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            offers: 8,
            floor: 0.15,
            probe_turns: 12,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct RefusalStat {
    offers: usize,
    opens: usize,
    turns_since_probe: usize,
}

/// Suppresses skills whose open rate falls below `floor` after `offers`, while
/// periodically re-probing them every `probe_turns`.
#[derive(Debug, Clone)]
pub struct RefusalTracker {
    cfg: RefusalConfig,
    stats: BTreeMap<String, RefusalStat>,
}

impl RefusalTracker {
    pub fn new(cfg: RefusalConfig) -> Self {
        Self {
            cfg,
            stats: BTreeMap::new(),
        }
    }

    pub fn record_offer(&mut self, skill: &str) {
        let st = self.stats.entry(skill.to_owned()).or_default();
        st.offers += 1;
    }

    pub fn record_open(&mut self, skill: &str) {
        let st = self.stats.entry(skill.to_owned()).or_default();
        st.opens += 1;
        st.turns_since_probe = 0;
    }

    /// Return `true` if `skill` should be skipped on this turn.
    pub fn is_refused(&mut self, skill: &str) -> bool {
        if !self.cfg.enabled {
            return false;
        }
        let Some(st) = self.stats.get_mut(skill) else {
            return false;
        };
        if st.offers < self.cfg.offers {
            return false;
        }
        let rate = st.opens as f64 / st.offers.max(1) as f64;
        if rate >= self.cfg.floor {
            return false;
        }
        st.turns_since_probe += 1;
        if self.cfg.probe_turns > 0 && st.turns_since_probe >= self.cfg.probe_turns {
            st.turns_since_probe = 0;
            return false;
        }
        true
    }
}

/// Aggregate accuracy metrics from `replay_catalogue`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySummary {
    pub total: usize,
    pub hit_at_1: usize,
    pub hit_at_k: usize,
    pub misses: Vec<String>,
}

impl ReplaySummary {
    pub fn prec_at_1(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.hit_at_1 as f64 / self.total as f64
        }
    }

    pub fn hit_rate(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.hit_at_k as f64 / self.total as f64
        }
    }
}

/// Replay a fixture of routing cases against `cat`.
///
/// Each non-empty, non-comment line may be either JSON
/// (`{"query":"...","expected":"..."}` or `{"prompt":"...","skill":"..."}`)
/// or tab-separated `query<TAB>expected`.
pub fn replay_catalogue(
    cat: &Catalogue,
    content: &str,
    k: usize,
    priors: &BTreeMap<String, f64>,
) -> ReplaySummary {
    let limit = k.max(1);
    let mut summary = ReplaySummary::default();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parsed = if line.starts_with('{') {
            serde_json::from_str::<serde_json::Value>(line).ok().and_then(|v| {
                let q = v
                    .get("query")
                    .or_else(|| v.get("prompt"))
                    .and_then(|x| x.as_str())?;
                let exp = v
                    .get("expected")
                    .or_else(|| v.get("skill"))
                    .and_then(|x| x.as_str())?;
                Some((q.trim().to_owned(), exp.trim().to_owned()))
            })
        } else {
            line.split_once('\t')
                .map(|(q, exp)| (q.trim().to_owned(), exp.trim().to_owned()))
        };
        let Some((query, expected)) = parsed else {
            continue;
        };
        if query.is_empty() || expected.is_empty() {
            continue;
        }
        summary.total += 1;
        let hits = cat.route(&query, limit, priors);
        if hits.first().is_some_and(|h| h.name == expected) {
            summary.hit_at_1 += 1;
            summary.hit_at_k += 1;
        } else if hits.iter().any(|h| h.name == expected) {
            summary.hit_at_k += 1;
        } else {
            summary.misses.push(format!("{expected} <- {query}"));
        }
    }
    summary
}

#[derive(Default)]
pub struct Catalogue {
    cards: Vec<SkillCard>,
    docs: Vec<DocIndex>,
    df: BTreeMap<String, usize>,
    avg_len: f64,
    stopwords: BTreeSet<&'static str>,
}

impl Catalogue {
    pub fn empty() -> Self {
        Self::default()
    }

    fn scan_dir_cards(root: &Path) -> Vec<SkillCard> {
        let mut cards = Vec::new();
        if !root.is_dir() {
            return cards;
        }
        let mut visited = std::collections::HashSet::new();
        if let Ok(canon) = fs::canonicalize(root) {
            visited.insert(canon);
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for item in rd.flatten() {
                let path = item.path();
                // Follow symlinks safely using canonical directory tracking to avoid cycles.
                let Ok(meta) = fs::metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str())
                        && SKIP_DIRS.contains(&name)
                    {
                        continue;
                    }
                    if let Ok(canon) = fs::canonicalize(&path)
                        && !visited.insert(canon)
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
                    let (fm, body) = parse_frontmatter(&text);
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
                    let description = fm.get("description").cloned().unwrap_or_default();
                    let parse_list = |key: &str| -> Vec<String> {
                        fm.get(key)
                            .map(|s| {
                                s.trim()
                                    .trim_start_matches('[')
                                    .trim_end_matches(']')
                                    .split(',')
                                    .map(|t| unquote(t.trim()))
                                    .filter(|t| !t.is_empty())
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                    let tags = parse_list("tags");
                    let triggers = parse_list("triggers");
                    let origin = fm.get("origin").cloned().unwrap_or_default();
                    let state = fm.get("state").cloned().unwrap_or_default();
                    cards.push(SkillCard {
                        name,
                        description,
                        tags,
                        triggers,
                        origin,
                        state,
                        dir: dir.clone(),
                        skill_md: path,
                        body: body.trim().to_owned(),
                    });
                }
            }
        }
        // Human skills always override learned skills on name collision.
        let mut by_name: BTreeMap<String, SkillCard> = BTreeMap::new();
        for card in cards {
            match by_name.get(&card.name) {
                Some(existing) if !existing.is_learned() => {}
                Some(existing) if existing.is_learned() && card.is_learned() => {}
                _ => {
                    by_name.insert(card.name.clone(), card);
                }
            }
        }
        by_name.into_values().collect()
    }

    /// Recursively scan `root` for `SKILL.md` files (skipping symlinks and noisy dirs).
    pub fn load_dir(root: &Path) -> Self {
        Self::from_cards(Self::scan_dir_cards(root))
    }

    /// Load skills across multiple roots with first-root-wins deduplication,
    /// `disabled` filtering, and multilingual stopword removal.
    pub fn load_dirs(
        roots: &[PathBuf],
        disabled: &[String],
        stopword_languages: &[String],
    ) -> Self {
        let disabled_set: BTreeSet<&str> = disabled.iter().map(|s| s.trim()).collect();
        let mut by_name: BTreeMap<String, SkillCard> = BTreeMap::new();
        for root in roots {
            for card in Self::scan_dir_cards(root) {
                if disabled_set.contains(card.name.as_str()) {
                    continue;
                }
                match by_name.get(&card.name) {
                    // Human skills always override learned skills regardless of root order.
                    Some(existing) if existing.is_learned() && !card.is_learned() => {
                        by_name.insert(card.name.clone(), card);
                    }
                    Some(_) => {}
                    None => {
                        by_name.insert(card.name.clone(), card);
                    }
                }
            }
        }
        let cards: Vec<SkillCard> = by_name.into_values().collect();
        let stopwords = stopwords_for_languages(stopword_languages);
        Self::from_cards_with_stopwords(cards, stopwords)
    }

    pub fn from_cards(cards: Vec<SkillCard>) -> Self {
        Self::from_cards_with_stopwords(cards, BTreeSet::new())
    }

    fn from_cards_with_stopwords(
        cards: Vec<SkillCard>,
        stopwords: BTreeSet<&'static str>,
    ) -> Self {
        let mut docs = Vec::with_capacity(cards.len());
        let mut df: BTreeMap<String, usize> = BTreeMap::new();
        let mut total_len = 0.0;

        for card in &cards {
            let mut tf: BTreeMap<String, f64> = BTreeMap::new();
            let mut len = 0.0;
            for (text, weight) in [
                (card.name.as_str(), W_NAME),
                (card.tags.join(" ").as_str(), W_TAGS),
                (card.description.as_str(), W_DESC),
                (card.body.as_str(), W_BODY),
            ] {
                for tok in tokenize_with_stopwords(text, &stopwords) {
                    *tf.entry(tok).or_insert(0.0) += weight;
                    len += weight;
                }
            }
            for term in tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }
            total_len += len;
            docs.push(DocIndex { tf, len });
        }

        let avg_len = if docs.is_empty() {
            1.0
        } else {
            (total_len / docs.len() as f64).max(1.0)
        };
        Self {
            cards,
            docs,
            df,
            avg_len,
            stopwords,
        }
    }

    pub fn len(&self) -> usize {
        self.cards.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    pub fn cards(&self) -> &[SkillCard] {
        &self.cards
    }

    pub fn find(&self, name: &str) -> Option<&SkillCard> {
        self.cards.iter().find(|c| c.name == name)
    }

    /// Rank skills using BM25F over `name`, `tags`, `description`, and `body`.
    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        self.search_with_priors(query, limit, &BTreeMap::new())
    }

    /// Rank skills using BM25F boosted by optional per-skill learned priors
    /// (clamped to `[-0.5, 2.0]` so a prior scales scores by `0.5x..3.0x`).
    pub fn search_with_priors(
        &self,
        query: &str,
        limit: usize,
        priors: &BTreeMap<String, f64>,
    ) -> Vec<SearchHit> {
        let q_terms: BTreeSet<String> = tokenize_with_stopwords(query, &self.stopwords)
            .into_iter()
            .collect();
        if q_terms.is_empty() || self.cards.is_empty() || limit == 0 {
            return Vec::new();
        }
        let n_docs = self.cards.len() as f64;
        let mut hits = Vec::new();

        for (i, doc) in self.docs.iter().enumerate() {
            let mut score = 0.0;
            for term in &q_terms {
                let Some(&tf) = doc.tf.get(term) else {
                    continue;
                };
                let doc_freq = self.df.get(term).copied().unwrap_or(0) as f64;
                let idf = ((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln();
                let denom = tf + K1 * (1.0 - B + B * (doc.len / self.avg_len));
                score += idf * (tf * (K1 + 1.0)) / denom.max(1e-9);
            }
            if score > 0.0 {
                let c = &self.cards[i];
                if let Some(&prior) = priors.get(&c.name) {
                    let max_prior = if c.is_probation() { 0.0 } else { 2.0 };
                    score *= 1.0 + prior.clamp(-0.5, max_prior);
                }
                hits.push(SearchHit {
                    name: c.name.clone(),
                    description: c.description.clone(),
                    tags: c.tags.clone(),
                    score,
                });
            }
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
        hits.truncate(limit);
        hits
    }

    /// Route skills for a prompt combining BM25F, case-insensitive trigger
    /// substring matches (`+5.0` per matched trigger), and learned priors.
    pub fn route(
        &self,
        prompt: &str,
        limit: usize,
        priors: &BTreeMap<String, f64>,
    ) -> Vec<SearchHit> {
        if self.cards.is_empty() || limit == 0 {
            return Vec::new();
        }
        let lower_prompt = prompt.to_lowercase();
        let mut scores: BTreeMap<String, f64> = self
            .search_with_priors(prompt, self.cards.len(), priors)
            .into_iter()
            .map(|h| (h.name, h.score))
            .collect();

        for card in &self.cards {
            let mut bonus = 0.0;
            for trig in &card.triggers {
                let needle = trig.trim().to_lowercase();
                if !needle.is_empty() && lower_prompt.contains(&needle) {
                    bonus += 5.0;
                }
            }
            if bonus > 0.0 {
                let max_prior = if card.is_probation() { 0.0 } else { 2.0 };
                let scale = priors
                    .get(&card.name)
                    .map_or(1.0, |&p| 1.0 + p.clamp(-0.5, max_prior));
                *scores.entry(card.name.clone()).or_insert(0.0) += bonus * scale;
            }
        }

        let mut hits: Vec<SearchHit> = scores
            .into_iter()
            .filter_map(|(name, score)| {
                let c = self.find(&name)?;
                Some(SearchHit {
                    name: c.name.clone(),
                    description: c.description.clone(),
                    tags: c.tags.clone(),
                    score,
                })
            })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
        hits.truncate(limit);
        hits
    }

    /// Read a skill's `SKILL.md` or a strictly contained nested file inside `skill.dir`.
    pub fn view(&self, name: &str, rel_file: Option<&str>) -> Result<String, String> {
        let card = self
            .find(name)
            .ok_or_else(|| format!("unknown skill '{name}'"))?;
        let Some(rel) = rel_file.filter(|s| !s.is_empty()) else {
            return fs::read_to_string(&card.skill_md)
                .map_err(|e| format!("cannot read '{}': {e}", card.skill_md.display()));
        };
        if rel.contains('\0') {
            return Err("invalid file path (contains NUL byte)".to_owned());
        }
        let rel_path = Path::new(rel);
        if rel_path.is_absolute() {
            return Err("skill file path must be relative".to_owned());
        }
        let base = fs::canonicalize(&card.dir)
            .map_err(|e| format!("cannot canonicalize skill dir: {e}"))?;
        let target = fs::canonicalize(card.dir.join(rel_path))
            .map_err(|e| format!("cannot resolve '{rel}': {e}"))?;
        if !target.starts_with(&base) {
            return Err(format!("refused path outside skill directory: '{rel}'"));
        }
        let meta = fs::metadata(&target).map_err(|e| format!("cannot stat '{rel}': {e}"))?;
        if !meta.is_file() {
            return Err(format!("'{rel}' is not a regular file"));
        }
        if meta.len() > MAX_SKILL_BYTES {
            return Err(format!("'{rel}' exceeds {MAX_SKILL_BYTES} bytes"));
        }
        fs::read_to_string(&target).map_err(|e| format!("cannot read '{rel}': {e}"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-know-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parses_frontmatter_with_bom_and_list_tags() {
        let doc = "\u{feff}---\nname: rust-debug\n# comment\ndescription: \"Debug Rust builds\"\ntags:\n  - cargo\n  # inline comment\n  - rust\n---\nBody text.\n";
        let (fm, body) = parse_frontmatter(doc);
        assert_eq!(fm["name"], "rust-debug");
        assert_eq!(fm["description"], "Debug Rust builds");
        assert_eq!(fm["tags"], "cargo, rust");
        assert_eq!(body.trim(), "Body text.");
    }

    #[test]
    fn bm25f_ranks_name_and_tag_matches_above_body() {
        let cards = vec![
            SkillCard {
                name: "general".to_owned(),
                description: "notes".to_owned(),
                tags: vec![],
                triggers: vec![],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "mentions docker once in body".to_owned(),
            },
            SkillCard {
                name: "docker-deploy".to_owned(),
                description: "Deploy containers".to_owned(),
                tags: vec!["docker".to_owned(), "podman".to_owned()],
                triggers: vec![],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "Steps for containers.".to_owned(),
            },
        ];
        let cat = Catalogue::from_cards(cards);
        let hits = cat.search("docker", 5);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].name, "docker-deploy");
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn priors_boost_bm25f_ranking() {
        let cards = vec![
            SkillCard {
                name: "alpha".to_owned(),
                description: "rust helper".to_owned(),
                tags: vec![],
                triggers: vec![],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "rust tips".to_owned(),
            },
            SkillCard {
                name: "beta".to_owned(),
                description: "rust helper".to_owned(),
                tags: vec![],
                triggers: vec![],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "rust tips".to_owned(),
            },
        ];
        let cat = Catalogue::from_cards(cards);
        let mut priors = BTreeMap::new();
        priors.insert("beta".to_owned(), 1.0);
        let hits = cat.search_with_priors("rust", 5, &priors);
        assert_eq!(hits[0].name, "beta");
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn view_blocks_path_traversal_and_reads_valid_nested_file() {
        let root = temp_dir("view");
        let skill_dir = root.join("demo-skill");
        fs::create_dir_all(skill_dir.join("refs")).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: A demo\ntags: [demo]\n---\nHello skill!\n",
        )
        .unwrap();
        fs::write(skill_dir.join("refs/note.txt"), "nested content").unwrap();
        fs::write(root.join("secret.txt"), "top secret").unwrap();

        let cat = Catalogue::load_dir(&root);
        assert_eq!(cat.len(), 1);
        assert!(cat.view("demo-skill", None).unwrap().contains("Hello skill!"));
        assert_eq!(cat.view("demo-skill", Some("refs/note.txt")).unwrap(), "nested content");
        assert!(cat.view("demo-skill", Some("../secret.txt")).is_err());
        assert!(cat.view("demo-skill", Some("refs/../../secret.txt")).is_err());
        assert!(cat.view("demo-skill", Some("bad\0.txt")).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn route_matches_triggers_and_ranks_above_plain_bm25f() {
        let cards = vec![
            SkillCard {
                name: "plain-podman".to_owned(),
                description: "podman podman notes".to_owned(),
                tags: vec!["podman".to_owned()],
                triggers: vec![],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "podman guide".to_owned(),
            },
            SkillCard {
                name: "desktop-ops".to_owned(),
                description: "Control isolated GUI".to_owned(),
                tags: vec![],
                triggers: vec!["restart desktopd".to_owned()],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "Use podman to restart.".to_owned(),
            },
        ];
        let cat = Catalogue::from_cards(cards);
        let hits = cat.route("please restart desktopd podman", 5, &BTreeMap::new());
        assert_eq!(hits[0].name, "desktop-ops");
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn stopwords_filter_noise_while_keeping_short_tech_tokens() {
        let sw = stopwords_for_languages(&["en".to_owned(), "nl".to_owned()]);
        assert!(sw.contains("the"));
        assert!(sw.contains("het"));
        for tech in ["os", "ci", "var", "id", "io", "fs", "db"] {
            assert!(!sw.contains(tech), "must not strip tech token {tech}");
        }
        let toks = tokenize_with_stopwords("the os ci db var id io fs het", &sw);
        assert_eq!(toks, vec!["os", "ci", "db", "var", "id", "io", "fs"]);
    }

    #[test]
    fn load_dirs_dedups_first_root_and_skips_disabled() {
        let primary = temp_dir("primary");
        let extra = temp_dir("extra");
        for (root, name, desc) in [
            (&primary, "shared-skill", "primary copy"),
            (&extra, "shared-skill", "extra copy"),
            (&extra, "extra-skill", "only in extra"),
            (&extra, "muted-skill", "should be skipped"),
        ] {
            let d = root.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {desc}\n---\nbody\n"),
            )
            .unwrap();
        }
        let cat = Catalogue::load_dirs(
            &[primary.clone(), extra.clone()],
            &["muted-skill".to_owned()],
            &["en".to_owned()],
        );
        assert_eq!(cat.len(), 2);
        assert_eq!(cat.find("shared-skill").unwrap().description, "primary copy");
        assert!(cat.find("extra-skill").is_some());
        assert!(cat.find("muted-skill").is_none());
        let _ = fs::remove_dir_all(&primary);
        let _ = fs::remove_dir_all(&extra);
    }

    #[test]
    fn refusal_tracker_suppresses_ignored_skills_and_probes_periodically() {
        let mut tr = RefusalTracker::new(RefusalConfig {
            enabled: true,
            offers: 4,
            floor: 0.25,
            probe_turns: 3,
        });
        for _ in 0..4 {
            tr.record_offer("noisy");
        }
        assert!(tr.is_refused("noisy"));
        assert!(tr.is_refused("noisy"));
        // 3rd check probes again.
        assert!(!tr.is_refused("noisy"));
        // Opening resets refusal.
        tr.record_open("noisy");
        assert!(!tr.is_refused("noisy"));
    }

    #[test]
    fn replay_catalogue_scores_jsonl_and_tsv_fixtures() {
        let cards = vec![
            SkillCard {
                name: "rust-build".to_owned(),
                description: "Compile and test cargo crates".to_owned(),
                tags: vec!["cargo".to_owned(), "clippy".to_owned()],
                triggers: vec![],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "cargo test".to_owned(),
            },
            SkillCard {
                name: "desktop-ops".to_owned(),
                description: "Isolated GUI automation".to_owned(),
                tags: vec!["desktopd".to_owned()],
                triggers: vec!["click button".to_owned()],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "desktop_snapshot".to_owned(),
            },
        ];
        let cat = Catalogue::from_cards(cards);
        let fixture = "\
# comment
{\"query\":\"run cargo clippy\",\"expected\":\"rust-build\"}
click button now\tdesktop-ops
{\"query\":\"something unknown\",\"expected\":\"missing-skill\"}
";
        let sum = replay_catalogue(&cat, fixture, 3, &BTreeMap::new());
        assert_eq!(sum.total, 3);
        assert_eq!(sum.hit_at_1, 2);
        assert_eq!(sum.hit_at_k, 2);
        assert_eq!(sum.misses.len(), 1);
        assert!((sum.prec_at_1() - 2.0 / 3.0).abs() < 1e-6);
        assert!((sum.hit_rate() - 2.0 / 3.0).abs() < 1e-6);
    }

    #[test]
    fn skips_retired_dir_and_human_overrides_learned_regardless_of_order() {
        let learned_root = temp_dir("learned-root");
        let human_root = temp_dir("human-root");

        // Learned copy in first root.
        let l_dir = learned_root.join("ops/deploy");
        fs::create_dir_all(&l_dir).unwrap();
        fs::write(
            l_dir.join("SKILL.md"),
            "---\nname: deploy\ndescription: learned copy\norigin: learned\nstate: probation\n---\nbody\n",
        )
        .unwrap();

        // Retired copy should be skipped entirely.
        let r_dir = learned_root.join(".retired/ops/old-skill");
        fs::create_dir_all(&r_dir).unwrap();
        fs::write(
            r_dir.join("SKILL.md"),
            "---\nname: old-skill\ndescription: retired\norigin: learned\nstate: retired\n---\nbody\n",
        )
        .unwrap();

        // Human copy in second root must override learned copy in first root.
        let h_dir = human_root.join("deploy");
        fs::create_dir_all(&h_dir).unwrap();
        fs::write(
            h_dir.join("SKILL.md"),
            "---\nname: deploy\ndescription: human copy\n---\nbody\n",
        )
        .unwrap();

        let cat = Catalogue::load_dirs(&[learned_root.clone(), human_root.clone()], &[], &[]);
        assert_eq!(cat.len(), 1);
        let card = cat.find("deploy").unwrap();
        assert_eq!(card.description, "human copy");
        assert!(!card.is_learned());
        assert!(cat.find("old-skill").is_none());

        let _ = fs::remove_dir_all(&learned_root);
        let _ = fs::remove_dir_all(&human_root);
    }

    #[test]
    fn probation_skill_caps_positive_prior_at_baseline() {
        let cards = vec![
            SkillCard {
                name: "human-s".to_owned(),
                description: "podman helper".to_owned(),
                tags: vec![],
                triggers: vec!["deploy podman".to_owned()],
                origin: String::new(),
                state: String::new(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "podman".to_owned(),
            },
            SkillCard {
                name: "probation-s".to_owned(),
                description: "podman helper".to_owned(),
                tags: vec![],
                triggers: vec!["deploy podman".to_owned()],
                origin: "learned".to_owned(),
                state: "probation".to_owned(),
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "podman".to_owned(),
            },
        ];
        let cat = Catalogue::from_cards(cards);
        let mut priors = BTreeMap::new();
        priors.insert("probation-s".to_owned(), 1.5);
        priors.insert("human-s".to_owned(), 1.0);
        let hits = cat.route("deploy podman", 5, &priors);
        assert_eq!(hits[0].name, "human-s");
        assert!(hits[0].score > hits[1].score);
    }
}
