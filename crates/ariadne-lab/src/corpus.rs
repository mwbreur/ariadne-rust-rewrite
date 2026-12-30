//! Corpus loading and validation for `ariadne lab run`. Strict JSON: unknown fields, empty
//! commands, duplicate or path-unsafe ids are refused at load time.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::LabError;

/// One experiment candidate: a command run inside its own detached worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    /// Path-component-safe identifier; becomes the worktree directory name.
    pub id: String,
    /// Human label; empty when absent from the corpus file.
    #[serde(default)]
    pub name: String,
    /// Program plus arguments, run with the worktree as cwd. Must be non-empty.
    pub command: Vec<String>,
    /// Environment overlay applied on top of the runner's allowlist.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// A parsed corpus file: `{"candidates": [...]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Corpus {
    pub candidates: Vec<Candidate>,
}

/// True when `id` is safe to use as a single path component (worktree directory name).
pub fn id_component_ok(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn load_corpus(path: &Path) -> Result<Corpus, LabError> {
    let text = fs::read_to_string(path).map_err(|source| LabError::Io {
        context: format!("corpus {}", path.display()),
        source,
    })?;
    let corpus: Corpus = serde_json::from_str(&text).map_err(|e| LabError::Corpus {
        path: path.display().to_string(),
        message: e.to_string(),
    })?;
    validate(&corpus, path)?;
    Ok(corpus)
}

fn validate(corpus: &Corpus, path: &Path) -> Result<(), LabError> {
    if corpus.candidates.is_empty() {
        return Err(bad(path, "corpus has no candidates"));
    }
    let mut seen = BTreeSet::new();
    for cand in &corpus.candidates {
        if !id_component_ok(&cand.id) {
            return Err(bad(
                path,
                &format!(
                    "candidate id '{}' is not path-safe (allowed: letters, digits, '.', '_', '-')",
                    cand.id
                ),
            ));
        }
        if !seen.insert(cand.id.clone()) {
            return Err(bad(path, &format!("duplicate candidate id '{}'", cand.id)));
        }
        if cand.command.is_empty() || cand.command[0].trim().is_empty() {
            return Err(bad(
                path,
                &format!("candidate '{}' has an empty command", cand.id),
            ));
        }
    }
    Ok(())
}

fn bad(path: &Path, message: &str) -> LabError {
    LabError::Corpus {
        path: path.display().to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn write_corpus(tag: &str, body: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "ariadne-lab-corpus-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("corpus.json");
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn parses_a_valid_corpus_with_defaults() {
        let path = write_corpus(
            "ok",
            r#"{"candidates":[{"id":"a","command":["git","status"]},{"id":"b","name":"Bee","command":["true"],"env":{"X":"1"}}]}"#,
        );
        let corpus = load_corpus(&path).unwrap();
        assert_eq!(corpus.candidates.len(), 2);
        assert_eq!(corpus.candidates[0].name, "");
        assert_eq!(
            corpus.candidates[1].env.get("X").map(String::as_str),
            Some("1")
        );
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn rejects_unknown_top_level_fields() {
        let path = write_corpus(
            "unknown",
            r#"{"candidates":[{"id":"a","command":["true"]}],"bogus":true}"#,
        );
        assert!(matches!(
            load_corpus(&path).unwrap_err(),
            LabError::Corpus { .. }
        ));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn rejects_empty_duplicate_and_unsafe_candidates() {
        let path = write_corpus("empty", r#"{"candidates":[]}"#);
        assert!(matches!(
            load_corpus(&path).unwrap_err(),
            LabError::Corpus { .. }
        ));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();

        let path = write_corpus(
            "dup",
            r#"{"candidates":[{"id":"a","command":["true"]},{"id":"a","command":["true"]}]}"#,
        );
        assert!(matches!(
            load_corpus(&path).unwrap_err(),
            LabError::Corpus { .. }
        ));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();

        let path = write_corpus(
            "unsafe",
            r#"{"candidates":[{"id":"../escape","command":["true"]}]}"#,
        );
        assert!(matches!(
            load_corpus(&path).unwrap_err(),
            LabError::Corpus { .. }
        ));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn rejects_empty_commands() {
        let path = write_corpus("nocmd", r#"{"candidates":[{"id":"a","command":[]}]}"#);
        assert!(matches!(
            load_corpus(&path).unwrap_err(),
            LabError::Corpus { .. }
        ));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn missing_file_is_an_io_error() {
        let err = load_corpus(Path::new("/nonexistent/ariadne-lab/corpus.json")).unwrap_err();
        assert!(matches!(err, LabError::Io { .. }));
    }

    #[test]
    fn id_component_rules() {
        assert!(id_component_ok("cand-1_x.y"));
        assert!(!id_component_ok(""));
        assert!(!id_component_ok("."));
        assert!(!id_component_ok(".."));
        assert!(!id_component_ok("a/b"));
        assert!(!id_component_ok("a\\b"));
        assert!(!id_component_ok("café"));
    }
}
