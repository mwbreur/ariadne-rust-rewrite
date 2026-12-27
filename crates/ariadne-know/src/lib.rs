//! Local skills catalogue with BM25F ranking and strict path-contained viewing.
//!
//! Ported conceptually from `ITERFORM/Ariadne` (`src/know/bm25.cpp`,
//! `src/skills/registry.cpp`, `src/core/yaml.cpp`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];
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
    pub dir: PathBuf,
    pub skill_md: PathBuf,
    pub body: String,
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

#[derive(Default)]
pub struct Catalogue {
    cards: Vec<SkillCard>,
    docs: Vec<DocIndex>,
    df: BTreeMap<String, usize>,
    avg_len: f64,
}

impl Catalogue {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Recursively scan `root` for `SKILL.md` files (skipping symlinks and noisy dirs).
    pub fn load_dir(root: &Path) -> Self {
        let mut cards = Vec::new();
        if !root.is_dir() {
            return Self::default();
        }
        let mut stack = vec![root.to_path_buf()];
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
                        && SKIP_DIRS.contains(&name)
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
                    let tags: Vec<String> = fm
                        .get("tags")
                        .map(|s| {
                            s.split(',')
                                .map(str::trim)
                                .filter(|t| !t.is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let triggers: Vec<String> = fm
                        .get("triggers")
                        .map(|s| {
                            s.split(',')
                                .map(str::trim)
                                .filter(|t| !t.is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    cards.push(SkillCard {
                        name,
                        description,
                        tags,
                        triggers,
                        dir: dir.clone(),
                        skill_md: path,
                        body: body.trim().to_owned(),
                    });
                }
            }
        }
        cards.sort_by(|a, b| a.name.cmp(&b.name));
        Self::from_cards(cards)
    }

    pub fn from_cards(cards: Vec<SkillCard>) -> Self {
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
                for tok in tokenize(text) {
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
        let q_terms: BTreeSet<String> = tokenize(query).into_iter().collect();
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
                    score *= 1.0 + prior.clamp(-0.5, 2.0);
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
                let scale = priors
                    .get(&card.name)
                    .map_or(1.0, |&p| 1.0 + p.clamp(-0.5, 2.0));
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
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "mentions docker once in body".to_owned(),
            },
            SkillCard {
                name: "docker-deploy".to_owned(),
                description: "Deploy containers".to_owned(),
                tags: vec!["docker".to_owned(), "podman".to_owned()],
                triggers: vec![],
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
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "rust tips".to_owned(),
            },
            SkillCard {
                name: "beta".to_owned(),
                description: "rust helper".to_owned(),
                tags: vec![],
                triggers: vec![],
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
                dir: PathBuf::from("."),
                skill_md: PathBuf::from("SKILL.md"),
                body: "podman guide".to_owned(),
            },
            SkillCard {
                name: "desktop-ops".to_owned(),
                description: "Control isolated GUI".to_owned(),
                tags: vec![],
                triggers: vec!["restart desktopd".to_owned()],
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
}
