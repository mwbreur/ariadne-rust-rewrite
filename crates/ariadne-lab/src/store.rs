//! Durable lab state under `<home>/lab`: experiment records, the promotions table, and the
//! directory layout shared by run/score/promote/rollback/show.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{LabError, corpus::Candidate};

pub fn lab_root(home: &Path) -> PathBuf {
    home.join("lab")
}

pub fn experiments_dir(home: &Path) -> PathBuf {
    lab_root(home).join("experiments")
}

pub fn experiment_dir(home: &Path, exp: &str) -> PathBuf {
    experiments_dir(home).join(exp)
}

pub fn journal_dir(home: &Path, exp: &str) -> PathBuf {
    experiment_dir(home, exp).join("journal")
}

fn record_path(home: &Path, exp: &str) -> PathBuf {
    experiment_dir(home, exp).join("experiment.json")
}

pub fn promotions_path(home: &Path) -> PathBuf {
    lab_root(home).join("promotions.json")
}

/// The corpus snapshot an experiment runs against; rewritten on each run, creation time kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentRecord {
    pub name: String,
    pub repo: String,
    pub rev: String,
    pub created_unix: u64,
    pub candidates: Vec<Candidate>,
}

pub fn load_experiment(home: &Path, exp: &str) -> Result<Option<ExperimentRecord>, LabError> {
    let path = record_path(home, exp);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|source| LabError::Io {
        context: format!("experiment record {}", path.display()),
        source,
    })?;
    serde_json::from_str(&text).map_err(|e| {
        LabError::State(format!(
            "experiment record {} is corrupt: {e}",
            path.display()
        ))
    })
}

pub fn save_experiment(home: &Path, rec: &ExperimentRecord) -> Result<(), LabError> {
    let path = record_path(home, &rec.name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| LabError::Io {
            context: format!("experiment dir {}", parent.display()),
            source,
        })?;
    }
    let text = serde_json::to_string_pretty(rec)
        .map_err(|e| LabError::State(format!("serialize experiment record: {e}")))?;
    fs::write(&path, text).map_err(|source| LabError::Io {
        context: format!("experiment record {}", path.display()),
        source,
    })?;
    Ok(())
}

/// Experiment names with a stored record, sorted. A missing experiments dir is empty, not an
/// error — `lab list` on a fresh home must work.
pub fn list_experiments(home: &Path) -> Result<Vec<String>, LabError> {
    let dir = experiments_dir(home);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|source| LabError::Io {
        context: format!("experiments dir {}", dir.display()),
        source,
    })? {
        let entry = entry.map_err(|source| LabError::Io {
            context: format!("experiments dir {}", dir.display()),
            source,
        })?;
        if !entry.path().is_dir() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && record_path(home, name).exists()
        {
            out.push(name.to_string());
        }
    }
    out.sort();
    Ok(out)
}

/// One promotion; `previous` chains the replaced records so `rollback` can restore them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionRecord {
    pub candidate: String,
    pub promoted_unix: u64,
    pub score: crate::scorecard::ScoreCard,
    #[serde(default)]
    pub previous: Option<Box<PromotionRecord>>,
}

pub fn load_promotions(home: &Path) -> Result<BTreeMap<String, PromotionRecord>, LabError> {
    let path = promotions_path(home);
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let text = fs::read_to_string(&path).map_err(|source| LabError::Io {
        context: format!("promotions table {}", path.display()),
        source,
    })?;
    serde_json::from_str(&text).map_err(|e| {
        LabError::State(format!(
            "promotions table {} is corrupt: {e}",
            path.display()
        ))
    })
}

pub fn save_promotions(
    home: &Path,
    promotions: &BTreeMap<String, PromotionRecord>,
) -> Result<(), LabError> {
    let path = promotions_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| LabError::Io {
            context: format!("lab root {}", parent.display()),
            source,
        })?;
    }
    let text = serde_json::to_string_pretty(promotions)
        .map_err(|e| LabError::State(format!("serialize promotions table: {e}")))?;
    fs::write(&path, text).map_err(|source| LabError::Io {
        context: format!("promotions table {}", path.display()),
        source,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_home(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "ariadne-lab-store-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn experiment_record_round_trips() {
        let home = temp_home("rec");
        let rec = ExperimentRecord {
            name: "e1".into(),
            repo: "/r".into(),
            rev: "HEAD".into(),
            created_unix: 7,
            candidates: vec![Candidate {
                id: "a".into(),
                name: String::new(),
                command: vec!["true".into()],
                env: BTreeMap::new(),
            }],
        };
        save_experiment(&home, &rec).unwrap();
        assert_eq!(load_experiment(&home, "e1").unwrap(), Some(rec));
        assert_eq!(list_experiments(&home).unwrap(), vec!["e1".to_string()]);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn promotions_chain_round_trips_and_missing_file_is_empty() {
        let home = temp_home("promo");
        assert!(load_promotions(&home).unwrap().is_empty());
        let mut table = BTreeMap::new();
        let old = PromotionRecord {
            candidate: "a".into(),
            promoted_unix: 1,
            score: Default::default(),
            previous: None,
        };
        let new = PromotionRecord {
            candidate: "b".into(),
            promoted_unix: 2,
            score: Default::default(),
            previous: Some(Box::new(old.clone())),
        };
        table.insert("e1".to_string(), new);
        save_promotions(&home, &table).unwrap();
        let loaded = load_promotions(&home).unwrap();
        assert_eq!(loaded.get("e1").unwrap().candidate, "b");
        assert_eq!(
            loaded
                .get("e1")
                .unwrap()
                .previous
                .as_deref()
                .map(|p| p.candidate.as_str()),
            Some("a")
        );
        fs::remove_dir_all(&home).unwrap();
    }
}
