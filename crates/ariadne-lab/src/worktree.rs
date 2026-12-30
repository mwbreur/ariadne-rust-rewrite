//! Detached-worktree lifecycle: candidates run outside the repository proper, in
//! `<home>/lab/worktrees/<experiment>/<candidate>` checkouts of a candidate revision.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{LabError, corpus::id_component_ok};

/// Run `git -C <repo> <args>` and return trimmed stdout; a non-zero exit becomes
/// [`LabError::Git`] carrying stderr. Used for repository checks and revision resolution too.
pub fn git_in(repo: &Path, args: &[&str]) -> Result<String, LabError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|source| LabError::Io {
            context: "git".to_string(),
            source,
        })?;
    if !out.status.success() {
        return Err(LabError::Git(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Adds and removes detached worktrees under `<home>/lab/worktrees`.
pub struct WorktreeRunner {
    root: PathBuf,
    repo: PathBuf,
}

impl WorktreeRunner {
    pub fn new(home: &Path, repo: &Path) -> Self {
        Self {
            root: home.join("lab").join("worktrees"),
            repo: repo.to_path_buf(),
        }
    }

    /// The worktree path for one candidate of one experiment.
    pub fn path(&self, experiment: &str, candidate: &str) -> PathBuf {
        self.root.join(experiment).join(candidate)
    }

    fn check_ids(&self, experiment: &str, candidate: &str) -> Result<(), LabError> {
        for (kind, id) in [("experiment", experiment), ("candidate", candidate)] {
            if !id_component_ok(id) {
                return Err(LabError::Usage(format!(
                    "invalid {kind} '{id}' (path-unsafe)"
                )));
            }
        }
        Ok(())
    }

    /// `git worktree add --detach <path> <rev>`; the caller owns removal.
    pub fn add(&self, experiment: &str, candidate: &str, rev: &str) -> Result<PathBuf, LabError> {
        self.check_ids(experiment, candidate)?;
        let path = self.path(experiment, candidate);
        if path.exists() {
            return Err(LabError::State(format!(
                "worktree path already exists: {} — clean it up before re-running",
                path.display()
            )));
        }
        fs::create_dir_all(self.root.join(experiment)).map_err(|source| LabError::Io {
            context: format!("worktree root {}", self.root.display()),
            source,
        })?;
        git_in(
            &self.repo,
            &[
                "worktree",
                "add",
                "--detach",
                &path.display().to_string(),
                rev,
            ],
        )?;
        Ok(path)
    }

    /// `git worktree remove --force` plus a prune; tolerant of an absent path.
    pub fn remove(&self, experiment: &str, candidate: &str) -> Result<(), LabError> {
        self.check_ids(experiment, candidate)?;
        let path = self.path(experiment, candidate);
        if path.exists() {
            git_in(
                &self.repo,
                &["worktree", "remove", "--force", &path.display().to_string()],
            )?;
        }
        git_in(&self.repo, &["worktree", "prune"])?;
        Ok(())
    }
}
