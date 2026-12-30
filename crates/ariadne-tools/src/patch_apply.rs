//! Multi-file V4A-style `apply_patch` tool with staged, rollback-safe commits.
//!
//! Validates and backs up every touched file in memory, stages all replacement
//! temp files first, commits writes before deletes, and rolls back in reverse
//! order on failure (reporting an explicit partial-rollback error if any restore
//! step itself fails).
//!
//! Supported format:
//! ```text
//! *** Begin Patch
//! *** Add File: path/to/new.rs
//! +line 1
//! *** Update File: path/to/existing.rs
//! @@
//!  context line
//! -removed line
//! +added line
//! *** Delete File: path/to/old.rs
//! *** End Patch
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::{DEFAULT_READ_CAP_BYTES, ToolEntry, validate_path_text, write_file_atomic};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Hunk {
    lines: Vec<(char, String)>, // (' ' | '-' | '+', text)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchOp {
    Add { path: String, body: String },
    Delete { path: String },
    Update { path: String, hunks: Vec<Hunk> },
}

fn parse_patch(text: &str) -> Result<Vec<PatchOp>, String> {
    let raw_lines: Vec<&str> = text.lines().map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let Some(start) = raw_lines.iter().position(|l| l.trim() == "*** Begin Patch") else {
        return Err("missing '*** Begin Patch' header".to_owned());
    };
    let Some(end) = raw_lines[start + 1..]
        .iter()
        .position(|l| l.trim() == "*** End Patch")
        .map(|i| start + 1 + i)
    else {
        return Err("missing '*** End Patch' footer".to_owned());
    };

    let mut ops = Vec::new();
    let mut i = start + 1;
    while i < end {
        let line = raw_lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some(p) = line.strip_prefix("*** Add File: ") {
            let path = p.trim().to_owned();
            validate_path_text(&path)?;
            i += 1;
            let mut body_lines = Vec::new();
            while i < end && !raw_lines[i].starts_with("*** ") {
                let l = raw_lines[i];
                let content = l.strip_prefix('+').ok_or_else(|| {
                    format!("Add File '{path}': expected '+' line, got '{l}'")
                })?;
                body_lines.push(content);
                i += 1;
            }
            if body_lines.is_empty() {
                return Err(format!("Add File '{path}' has no content"));
            }
            let mut body = body_lines.join("\n");
            body.push('\n');
            ops.push(PatchOp::Add { path, body });
        } else if let Some(p) = line.strip_prefix("*** Delete File: ") {
            let path = p.trim().to_owned();
            validate_path_text(&path)?;
            i += 1;
            ops.push(PatchOp::Delete { path });
        } else if let Some(p) = line.strip_prefix("*** Update File: ") {
            let path = p.trim().to_owned();
            validate_path_text(&path)?;
            i += 1;
            let mut hunks = Vec::new();
            let mut cur_lines: Vec<(char, String)> = Vec::new();
            while i < end && !raw_lines[i].starts_with("*** ") {
                let l = raw_lines[i];
                if l.starts_with("@@") {
                    if !cur_lines.is_empty() {
                        hunks.push(Hunk {
                            lines: std::mem::take(&mut cur_lines),
                        });
                    }
                    i += 1;
                    continue;
                }
                let mut chars = l.chars();
                let prefix = chars.next().unwrap_or(' ');
                if matches!(prefix, ' ' | '-' | '+') {
                    cur_lines.push((prefix, chars.as_str().to_owned()));
                } else {
                    return Err(format!(
                        "Update File '{path}': invalid hunk line '{l}' (expected ' ', '-', or '+')"
                    ));
                }
                i += 1;
            }
            if !cur_lines.is_empty() {
                hunks.push(Hunk { lines: cur_lines });
            }
            if hunks.is_empty() {
                return Err(format!("Update File '{path}' has no hunks"));
            }
            ops.push(PatchOp::Update { path, hunks });
        } else {
            return Err(format!("unexpected directive line: '{line}'"));
        }
    }

    if ops.is_empty() {
        return Err("patch contains no operations".to_owned());
    }
    Ok(ops)
}

fn apply_hunks(path: &str, original: &str, hunks: &[Hunk]) -> Result<String, String> {
    let nl = if original.contains("\r\n") { "\r\n" } else { "\n" };
    let had_trailing_nl = original.ends_with('\n');
    let mut file_lines: Vec<String> = original
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
        .collect();
    let mut search_from = 0usize;

    for (h_idx, hunk) in hunks.iter().enumerate() {
        let old_seq: Vec<&str> = hunk
            .lines
            .iter()
            .filter(|(k, _)| *k == ' ' || *k == '-')
            .map(|(_, s)| s.as_str())
            .collect();
        let new_seq: Vec<String> = hunk
            .lines
            .iter()
            .filter(|(k, _)| *k == ' ' || *k == '+')
            .map(|(_, s)| s.clone())
            .collect();
        if old_seq.is_empty() {
            return Err(format!(
                "Update File '{path}' hunk {}: must contain context or removed lines",
                h_idx + 1
            ));
        }

        let pos = find_subslice(&file_lines, &old_seq, search_from)
            .or_else(|| find_subslice(&file_lines, &old_seq, 0))
            .ok_or_else(|| {
                format!(
                    "Update File '{path}' hunk {}: context did not match",
                    h_idx + 1
                )
            })?;
        let end = pos + old_seq.len();
        let new_len = new_seq.len();
        file_lines.splice(pos..end, new_seq);
        search_from = pos + new_len;
    }

    let mut out = file_lines.join(nl);
    if had_trailing_nl || !out.is_empty() {
        out.push_str(nl);
    }
    Ok(out)
}

fn find_subslice(haystack: &[String], needle: &[&str], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from > haystack.len() - needle.len() {
        return None;
    }
    for i in from..=(haystack.len() - needle.len()) {
        if haystack[i..i + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a == b)
        {
            return Some(i);
        }
    }
    None
}

trait PatchFs {
    fn exists(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, String>;
    fn stage_write(&self, dest: &Path, bytes: &[u8]) -> Result<PathBuf, String>;
    fn commit_staged(&self, staged: &Path, dest: &Path, must_not_exist: bool) -> Result<(), String>;
    fn remove_file(&self, path: &Path) -> Result<(), String>;
    fn restore_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), String>;
}

struct RealPatchFs;

fn unique_tmp_path(dest: &Path, tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("patch");
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{name}.{tag}.{}.{seq}.tmp", std::process::id()))
}

fn replace_file_atomic(staged: &Path, dest: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        fs::rename(staged, dest).map_err(|e| format!("rename failed for '{}': {e}", dest.display()))
    }
    #[cfg(windows)]
    {
        if !dest.exists() {
            return fs::rename(staged, dest)
                .map_err(|e| format!("rename failed for '{}': {e}", dest.display()));
        }
        let bak = unique_tmp_path(dest, "ariadne-bak");
        fs::rename(dest, &bak)
            .map_err(|e| format!("backup rename failed for '{}': {e}", dest.display()))?;
        match fs::rename(staged, dest) {
            Ok(()) => {
                let _ = fs::remove_file(&bak);
                Ok(())
            }
            Err(e) => {
                let _ = fs::rename(&bak, dest);
                Err(format!("replace rename failed for '{}': {e}", dest.display()))
            }
        }
    }
}

impl PatchFs for RealPatchFs {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, String> {
        let meta = fs::metadata(path).map_err(|e| format!("stat '{}': {e}", path.display()))?;
        if meta.len() > DEFAULT_READ_CAP_BYTES as u64 {
            return Err(format!(
                "file '{}' exceeds {} byte cap",
                path.display(),
                DEFAULT_READ_CAP_BYTES
            ));
        }
        fs::read(path).map_err(|e| format!("read '{}': {e}", path.display()))
    }

    fn stage_write(&self, dest: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if !parent.is_dir() {
            return Err(format!("parent directory missing: {}", parent.display()));
        }
        let tmp = unique_tmp_path(dest, "ariadne-stage");
        let write_res = (|| -> std::io::Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(bytes)?;
            f.flush()?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(format!("stage write failed for '{}': {e}", dest.display()));
        }
        Ok(tmp)
    }

    fn commit_staged(&self, staged: &Path, dest: &Path, must_not_exist: bool) -> Result<(), String> {
        if must_not_exist {
            #[cfg(unix)]
            {
                fs::hard_link(staged, dest).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        format!(
                            "destination '{}' appeared before Add commit (refusing to overwrite)",
                            dest.display()
                        )
                    } else {
                        format!("commit link failed for '{}': {e}", dest.display())
                    }
                })?;
                let _ = fs::remove_file(staged);
                return Ok(());
            }
            #[cfg(windows)]
            {
                if dest.exists() {
                    return Err(format!(
                        "destination '{}' appeared before Add commit (refusing to overwrite)",
                        dest.display()
                    ));
                }
                return fs::rename(staged, dest).map_err(|e| {
                    format!("commit rename failed for '{}': {e}", dest.display())
                });
            }
        }
        replace_file_atomic(staged, dest)
    }

    fn remove_file(&self, path: &Path) -> Result<(), String> {
        fs::remove_file(path).map_err(|e| format!("failed deleting '{}': {e}", path.display()))
    }

    fn restore_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        let text = std::str::from_utf8(bytes);
        match text {
            Ok(s) => write_file_atomic(path, s),
            Err(_) => {
                let tmp = self.stage_write(path, bytes)?;
                if let Err(e) = replace_file_atomic(&tmp, path) {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                Ok(())
            }
        }
    }
}

struct StagedWrite {
    path: String,
    dest: PathBuf,
    staged: PathBuf,
    must_not_exist: bool,
}

fn rollback_changes(
    fs_impl: &dyn PatchFs,
    backups: &BTreeMap<String, Vec<u8>>,
    applied_adds: &[String],
    applied_updates: &[String],
    applied_deletes: &[String],
) -> Vec<(String, String)> {
    let mut failures = Vec::new();
    for path in applied_deletes.iter().rev() {
        if let Some(orig) = backups.get(path)
            && let Err(e) = fs_impl.restore_bytes(Path::new(path), orig)
        {
            failures.push((path.clone(), e));
        }
    }
    for path in applied_updates.iter().rev() {
        if let Some(orig) = backups.get(path)
            && let Err(e) = fs_impl.restore_bytes(Path::new(path), orig)
        {
            failures.push((path.clone(), e));
        }
    }
    for path in applied_adds.iter().rev() {
        if let Err(e) = fs_impl.remove_file(Path::new(path)) {
            failures.push((path.clone(), e));
        }
    }
    failures
}

fn format_rollback_error(
    phase: &str,
    path: &str,
    err: &str,
    rollback_failures: &[(String, String)],
) -> String {
    if rollback_failures.is_empty() {
        format!("apply_patch failed during {phase} for '{path}': {err} (all prior changes rolled back)")
    } else {
        let details = rollback_failures
            .iter()
            .map(|(p, e)| format!("{p} ({e})"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "apply_patch failed during {phase} for '{path}': {err}; PARTIAL ROLLBACK — could not restore: {details}"
        )
    }
}

fn apply_patch_with_fs(patch_text: &str, fs_impl: &dyn PatchFs) -> Result<Value, String> {
    // Phase 1: Validate and capture exact original bytes for all Update/Delete targets.
    let ops = parse_patch(patch_text)?;
    let mut writes: BTreeMap<String, (Vec<u8>, bool)> = BTreeMap::new(); // (bytes, is_add)
    let mut deletes: BTreeSet<String> = BTreeSet::new();
    let mut backups: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut summary = Vec::new();

    for op in ops {
        match op {
            PatchOp::Add { path, body } => {
                if writes.contains_key(&path) || deletes.contains(&path) {
                    return Err(format!("patch touches '{path}' more than once"));
                }
                if fs_impl.exists(Path::new(&path)) {
                    return Err(format!("Add File: '{path}' already exists (use Update File)"));
                }
                summary.push(format!("A {path}"));
                writes.insert(path, (body.into_bytes(), true));
            }
            PatchOp::Delete { path } => {
                if writes.contains_key(&path) || deletes.contains(&path) {
                    return Err(format!("patch touches '{path}' more than once"));
                }
                let p = Path::new(&path);
                if !fs_impl.is_file(p) {
                    return Err(format!("Delete File: '{path}' not found or not a regular file"));
                }
                let orig = fs_impl.read_bytes(p)?;
                backups.insert(path.clone(), orig);
                summary.push(format!("D {path}"));
                deletes.insert(path);
            }
            PatchOp::Update { path, hunks } => {
                if writes.contains_key(&path) || deletes.contains(&path) {
                    return Err(format!("patch touches '{path}' more than once"));
                }
                let orig = fs_impl.read_bytes(Path::new(&path))?;
                let src = std::str::from_utf8(&orig)
                    .map_err(|e| format!("Update File '{path}' is not valid UTF-8: {e}"))?;
                let updated = apply_hunks(&path, src, &hunks)?;
                backups.insert(path.clone(), orig);
                summary.push(format!("M {path}"));
                writes.insert(path, (updated.into_bytes(), false));
            }
        }
    }

    // Phase 2: Stage every replacement into a unique temp file before touching any destination.
    let mut staged: Vec<StagedWrite> = Vec::with_capacity(writes.len());
    for (path, (bytes, is_add)) in &writes {
        let dest = PathBuf::from(path);
        match fs_impl.stage_write(&dest, bytes) {
            Ok(tmp) => staged.push(StagedWrite {
                path: path.clone(),
                dest,
                staged: tmp,
                must_not_exist: *is_add,
            }),
            Err(err) => {
                for s in &staged {
                    let _ = fs_impl.remove_file(&s.staged);
                }
                return Err(format!(
                    "apply_patch failed during stage for '{path}': {err} (no destinations modified)"
                ));
            }
        }
    }

    // Phase 3: Commit writes first, rolling back in reverse order on any error.
    let mut applied_adds: Vec<String> = Vec::new();
    let mut applied_updates: Vec<String> = Vec::new();
    for (idx, sw) in staged.iter().enumerate() {
        if let Err(err) = fs_impl.commit_staged(&sw.staged, &sw.dest, sw.must_not_exist) {
            for rem in &staged[idx..] {
                let _ = fs_impl.remove_file(&rem.staged);
            }
            let rb_fail = rollback_changes(fs_impl, &backups, &applied_adds, &applied_updates, &[]);
            return Err(format_rollback_error("write-commit", &sw.path, &err, &rb_fail));
        }
        if sw.must_not_exist {
            applied_adds.push(sw.path.clone());
        } else {
            applied_updates.push(sw.path.clone());
        }
    }

    // Phase 4: Commit deletes only after all writes succeeded.
    let mut applied_deletes: Vec<String> = Vec::new();
    for path in &deletes {
        if let Err(err) = fs_impl.remove_file(Path::new(path)) {
            let rb_fail = rollback_changes(
                fs_impl,
                &backups,
                &applied_adds,
                &applied_updates,
                &applied_deletes,
            );
            return Err(format_rollback_error("delete", path, &err, &rb_fail));
        }
        applied_deletes.push(path.clone());
    }

    Ok(json!({
        "ok": true,
        "changed": summary.len(),
        "files": summary,
    }))
}

/// Validate and stage every operation in memory and on disk first, then commit
/// writes before deletes with reverse-order rollback on failure.
pub fn apply_patch_text(patch_text: &str) -> Result<Value, String> {
    apply_patch_with_fs(patch_text, &RealPatchFs)
}

pub fn patch_tool_entries() -> Vec<ToolEntry> {
    vec![ToolEntry {
        name: "apply_patch".to_owned(),
        toolset: "fs".to_owned(),
        description: "Apply a multi-file V4A patch (Add/Update/Delete) with staged rollback-safe commit and explicit partial-rollback reporting".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "patch": {
                    "type": "string",
                    "description": "Patch text framed by '*** Begin Patch' and '*** End Patch'"
                }
            },
            "required": ["patch"]
        }),
        handler: Some(Arc::new(|args: &Value| {
            let patch = args
                .get("patch")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string 'patch'".to_owned())?;
            Ok(apply_patch_text(patch)?.to_string())
        })),
    }]
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-patch-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn applies_add_update_and_delete_together() {
        let dir = temp_dir("combo");
        let existing = dir.join("a.txt");
        let doomed = dir.join("old.txt");
        let fresh = dir.join("new.txt");
        fs::write(&existing, "line1\nline2\nline3\n").unwrap();
        fs::write(&doomed, "bye\n").unwrap();

        let patch = format!(
            "*** Begin Patch\n\
             *** Add File: {}\n\
             +created\n\
             *** Update File: {}\n\
             @@\n line1\n-line2\n+LINE_TWO\n line3\n\
             *** Delete File: {}\n\
             *** End Patch\n",
            fresh.display(),
            existing.display(),
            doomed.display()
        );
        let res = apply_patch_text(&patch).unwrap();
        assert_eq!(res["changed"], 3);
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "created\n");
        assert_eq!(fs::read_to_string(&existing).unwrap(), "line1\nLINE_TWO\nline3\n");
        assert!(!doomed.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaves_disk_untouched_when_any_hunk_fails() {
        let dir = temp_dir("atomic");
        let fresh = dir.join("should_not_exist.txt");
        let existing = dir.join("a.txt");
        fs::write(&existing, "alpha\nbeta\n").unwrap();

        let patch = format!(
            "*** Begin Patch\n\
             *** Add File: {}\n\
             +nope\n\
             *** Update File: {}\n\
             @@\n-missing_line\n+new\n\
             *** End Patch\n",
            fresh.display(),
            existing.display()
        );
        assert!(apply_patch_text(&patch).is_err());
        assert!(!fresh.exists());
        assert_eq!(fs::read_to_string(&existing).unwrap(), "alpha\nbeta\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_crlf_line_endings_on_update() {
        let dir = temp_dir("crlf");
        let existing = dir.join("win.txt");
        fs::write(&existing, "line1\r\nline2\r\nline3\r\n").unwrap();

        let patch = format!(
            "*** Begin Patch\n\
             *** Update File: {}\n\
             @@\n line1\n-line2\n+LINE_TWO\n line3\n\
             *** End Patch\n",
            existing.display()
        );
        apply_patch_text(&patch).unwrap();
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "line1\r\nLINE_TWO\r\nline3\r\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct FaultConfig {
        fail_stage_on: Option<usize>,
        fail_commit_on: Option<usize>,
        fail_remove_on: Option<usize>,
        fail_restore_path: Option<PathBuf>,
        appear_before_add: Option<(PathBuf, Vec<u8>)>,
    }

    struct FailingPatchFs {
        inner: RealPatchFs,
        cfg: FaultConfig,
        stage_calls: AtomicU64,
        commit_calls: AtomicU64,
        remove_calls: AtomicU64,
    }

    impl FailingPatchFs {
        fn new(cfg: FaultConfig) -> Self {
            Self {
                inner: RealPatchFs,
                cfg,
                stage_calls: AtomicU64::new(0),
                commit_calls: AtomicU64::new(0),
                remove_calls: AtomicU64::new(0),
            }
        }
    }

    impl PatchFs for FailingPatchFs {
        fn exists(&self, path: &Path) -> bool {
            self.inner.exists(path)
        }
        fn is_file(&self, path: &Path) -> bool {
            self.inner.is_file(path)
        }
        fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, String> {
            self.inner.read_bytes(path)
        }
        fn stage_write(&self, dest: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
            let n = self.stage_calls.fetch_add(1, Ordering::SeqCst) as usize + 1;
            if self.cfg.fail_stage_on == Some(n) {
                return Err(format!("injected stage failure #{n}"));
            }
            self.inner.stage_write(dest, bytes)
        }
        fn commit_staged(
            &self,
            staged: &Path,
            dest: &Path,
            must_not_exist: bool,
        ) -> Result<(), String> {
            let n = self.commit_calls.fetch_add(1, Ordering::SeqCst) as usize + 1;
            if must_not_exist
                && let Some((ref target, ref bytes)) = self.cfg.appear_before_add
                && dest == target.as_path()
            {
                fs::write(target, bytes).unwrap();
            }
            if self.cfg.fail_commit_on == Some(n) {
                return Err(format!("injected commit failure #{n}"));
            }
            self.inner.commit_staged(staged, dest, must_not_exist)
        }
        fn remove_file(&self, path: &Path) -> Result<(), String> {
            // Do not count cleanup of `.tmp` staging files toward injected delete failures.
            let is_tmp = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "tmp");
            if !is_tmp {
                let n = self.remove_calls.fetch_add(1, Ordering::SeqCst) as usize + 1;
                if self.cfg.fail_remove_on == Some(n) {
                    return Err(format!("injected delete failure #{n}"));
                }
            }
            self.inner.remove_file(path)
        }
        fn restore_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
            if self.cfg.fail_restore_path.as_deref() == Some(path) {
                return Err("injected restore failure".to_owned());
            }
            self.inner.restore_bytes(path, bytes)
        }
    }

    fn no_tmp_leftovers(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().all(|entry| {
            let name = entry.unwrap().file_name();
            !name.to_string_lossy().ends_with(".tmp")
        })
    }

    fn mixed_fixture(tag: &str) -> (std::path::PathBuf, PathBuf, PathBuf, PathBuf, PathBuf, String) {
        let dir = temp_dir(tag);
        let add = dir.join("add.txt");
        let upd = dir.join("upd.txt");
        let del1 = dir.join("del1.txt");
        let del2 = dir.join("del2.txt");
        fs::write(&upd, b"line1\r\nline2\r\nline3\r\n").unwrap();
        fs::write(&del1, b"delete-one\r\n").unwrap();
        fs::write(&del2, b"delete-two\n").unwrap();
        let patch = format!(
            "*** Begin Patch\n\
             *** Add File: {}\n\
             +brand new\n\
             *** Update File: {}\n\
             @@\n line1\n-line2\n+CHANGED\n line3\n\
             *** Delete File: {}\n\
             *** Delete File: {}\n\
             *** End Patch\n",
            add.display(),
            upd.display(),
            del1.display(),
            del2.display(),
        );
        (dir, add, upd, del1, del2, patch)
    }

    #[test]
    fn fault_1_first_write_commit_fails_leaves_tree_untouched() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f1");
        let f = FailingPatchFs::new(FaultConfig {
            fail_commit_on: Some(1),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("write-commit"), "got: {err}");
        assert!(err.contains("rolled back"), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&upd).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_2_later_write_commit_fails_rolls_back_earlier_write() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f2");
        let f = FailingPatchFs::new(FaultConfig {
            fail_commit_on: Some(2),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("write-commit"), "got: {err}");
        assert!(err.contains("rolled back"), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&upd).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_3_delete_fails_after_writes_rolls_back_all_writes() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f3");
        let f = FailingPatchFs::new(FaultConfig {
            fail_remove_on: Some(1),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("delete"), "got: {err}");
        assert!(err.contains("rolled back"), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&upd).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_4_later_delete_fails_restores_earlier_delete_and_writes() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f4");
        let f = FailingPatchFs::new(FaultConfig {
            fail_remove_on: Some(2),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("delete"), "got: {err}");
        assert!(err.contains("rolled back"), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&upd).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_5_rollback_failure_reports_partial_rollback_explicitly() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f5");
        let f = FailingPatchFs::new(FaultConfig {
            fail_remove_on: Some(1),
            fail_restore_path: Some(upd.clone()),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("PARTIAL ROLLBACK"), "got: {err}");
        assert!(err.contains(&upd.display().to_string()), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_6_staging_failure_cleans_temps_and_touches_no_destinations() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f6");
        let f = FailingPatchFs::new(FaultConfig {
            fail_stage_on: Some(2),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("stage"), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&upd).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_7_add_destination_race_refuses_overwrite_and_rolls_back() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f7");
        let racer_bytes = b"racer-owned\n".to_vec();
        let f = FailingPatchFs::new(FaultConfig {
            appear_before_add: Some((add.clone(), racer_bytes.clone())),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("appeared before Add commit"), "got: {err}");
        assert_eq!(fs::read(&add).unwrap(), racer_bytes);
        assert_eq!(fs::read(&upd).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }
} 
    #[test]
    fn fault_8_missing_add_parent_does_not_create_directories() {
        let dir = temp_dir("f8");
        let nested = dir.join("not-created").join("new.txt");
        let patch = format!(
            "*** Begin Patch\\n\\
             *** Add File: {}\\n\\
             +new content\\n\\
             *** End Patch\\n",
            nested.display()
        );
        let err = apply_patch_text(&patch).unwrap_err();
        assert!(err.contains("parent directory missing"), "got: {err}");
        assert!(!nested.parent().unwrap().exists());
        assert!(!nested.exists());
        let _ = fs::remove_dir_all(&dir);
    }

