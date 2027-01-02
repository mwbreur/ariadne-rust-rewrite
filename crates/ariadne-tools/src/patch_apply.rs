//! Multi-file V4A-style `apply_patch` tool with staged, rollback-safe commits.
//!
//! Validates and backs up every touched file in memory, stages all replacement
//! temp files first (without creating missing parent directories), verifies
//! Update/Delete targets still match the bytes read during planning, commits
//! writes before deletes, and rolls back in reverse order on failure
//! (reporting an explicit partial-rollback error if any restore step or Windows
//! backup restoration itself fails).
//!
//! Note on concurrency: Update and Delete verify exact original bytes right
//! before the commit syscall, aborting and rolling back earlier commits on any
//! mismatch. Because POSIX and standard Win32 do not offer an atomic
//! content-conditional rename/unlink syscall, a very narrow TOCTOU window
//! remains between the final read-compare check and the OS rename/remove call.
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

use crate::{DEFAULT_READ_CAP_BYTES, ToolEntry, validate_path_text};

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
    let raw_lines: Vec<&str> = text
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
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
                let content = l
                    .strip_prefix('+')
                    .ok_or_else(|| format!("Add File '{path}': expected '+' line, got '{l}'"))?;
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
    let nl = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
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

enum CommitPrecondition<'a> {
    MustNotExist,
    MustMatchBytes(&'a [u8]),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReplaceFailure {
    /// Destination is intact (either untouched or restored from backup).
    Clean(String),
    /// Windows two-step replacement moved `dest` to `backup_path`, failed to
    /// install `staged`, AND failed to move `backup_path` back to `dest`.
    /// `backup_path` is left on disk as recovery material.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    BackupRestoreFailed {
        dest: PathBuf,
        backup_path: PathBuf,
        replace_err: String,
        restore_err: String,
    },
}

trait PatchFs {
    fn exists(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, String>;
    fn stage_write(&self, dest: &Path, bytes: &[u8]) -> Result<PathBuf, String>;
    fn commit_staged(
        &self,
        staged: &Path,
        dest: &Path,
        precondition: CommitPrecondition<'_>,
    ) -> Result<(), ReplaceFailure>;
    fn delete_target(&self, path: &Path, expected_bytes: &[u8]) -> Result<(), String>;
    fn remove_file(&self, path: &Path) -> Result<(), String>;
    fn restore_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), String>;
}

struct RealPatchFs;

fn unique_tmp_path(dest: &Path, tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = dest.file_name().and_then(|s| s.to_str()).unwrap_or("patch");
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{name}.{tag}.{}.{seq}.tmp", std::process::id()))
}

#[cfg(any(windows, test))]
fn replace_via_backup_with<FExists, FRename, FRemove>(
    staged: &Path,
    dest: &Path,
    bak: &Path,
    exists_fn: FExists,
    mut rename_fn: FRename,
    mut remove_fn: FRemove,
) -> Result<(), ReplaceFailure>
where
    FExists: FnOnce(&Path) -> bool,
    FRename: FnMut(&Path, &Path) -> std::io::Result<()>,
    FRemove: FnMut(&Path) -> std::io::Result<()>,
{
    if !exists_fn(dest) {
        return rename_fn(staged, dest).map_err(|e| {
            ReplaceFailure::Clean(format!("rename failed for '{}': {e}", dest.display()))
        });
    }
    rename_fn(dest, bak).map_err(|e| {
        ReplaceFailure::Clean(format!(
            "backup rename failed for '{}': {e}",
            dest.display()
        ))
    })?;
    match rename_fn(staged, dest) {
        Ok(()) => {
            let _ = remove_fn(bak);
            Ok(())
        }
        Err(replace_err) => match rename_fn(bak, dest) {
            Ok(()) => Err(ReplaceFailure::Clean(format!(
                "replace rename failed for '{}': {replace_err} (original restored from backup)",
                dest.display()
            ))),
            Err(restore_err) => Err(ReplaceFailure::BackupRestoreFailed {
                dest: dest.to_path_buf(),
                backup_path: bak.to_path_buf(),
                replace_err: replace_err.to_string(),
                restore_err: restore_err.to_string(),
            }),
        },
    }
}

fn replace_file_atomic(staged: &Path, dest: &Path) -> Result<(), ReplaceFailure> {
    #[cfg(unix)]
    {
        fs::rename(staged, dest).map_err(|e| {
            ReplaceFailure::Clean(format!("rename failed for '{}': {e}", dest.display()))
        })
    }
    #[cfg(windows)]
    {
        let bak = unique_tmp_path(dest, "ariadne-bak");
        replace_via_backup_with(
            staged,
            dest,
            &bak,
            |p| p.exists(),
            |a, b| fs::rename(a, b),
            |p| fs::remove_file(p),
        )
    }
}

fn finish_restore_replace(tmp: &Path, res: Result<(), ReplaceFailure>) -> Result<(), String> {
    match res {
        Ok(()) => Ok(()),
        Err(ReplaceFailure::Clean(e)) => {
            let _ = fs::remove_file(tmp);
            Err(e)
        }
        Err(ReplaceFailure::BackupRestoreFailed {
            dest,
            backup_path,
            replace_err,
            restore_err,
        }) => Err(format!(
            "replace rename failed for '{}': {replace_err}; backup restore failed: {restore_err}; surviving backup at '{}', staged restore bytes at '{}'",
            dest.display(),
            backup_path.display(),
            tmp.display()
        )),
    }
}

impl RealPatchFs {
    /// Verifies that `path` is still a regular file with exact `expected_bytes`
    /// right before an Update overwrite or Delete unlink. Note: standard POSIX
    /// and Win32 filesystems do not provide an atomic content-conditional
    /// rename/unlink, so a narrow TOCTOU window remains between this check and
    /// the subsequent OS operation.
    fn verify_unchanged(
        &self,
        path: &Path,
        expected_bytes: &[u8],
        action: &str,
    ) -> Result<(), String> {
        if !self.is_file(path) {
            return Err(format!(
                "target '{}' disappeared or is no longer a regular file before {action}",
                path.display()
            ));
        }
        let current = self.read_bytes(path)?;
        if current.as_slice() != expected_bytes {
            return Err(format!(
                "target '{}' changed concurrently since planning (refusing to {action})",
                path.display()
            ));
        }
        Ok(())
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

    fn commit_staged(
        &self,
        staged: &Path,
        dest: &Path,
        precondition: CommitPrecondition<'_>,
    ) -> Result<(), ReplaceFailure> {
        match precondition {
            CommitPrecondition::MustNotExist => {
                #[cfg(unix)]
                {
                    fs::hard_link(staged, dest).map_err(|e| {
                        let msg = if e.kind() == std::io::ErrorKind::AlreadyExists {
                            format!(
                                "destination '{}' appeared before Add commit (refusing to overwrite)",
                                dest.display()
                            )
                        } else {
                            format!("commit link failed for '{}': {e}", dest.display())
                        };
                        ReplaceFailure::Clean(msg)
                    })?;
                    let _ = fs::remove_file(staged);
                    Ok(())
                }
                #[cfg(windows)]
                {
                    if dest.exists() {
                        return Err(ReplaceFailure::Clean(format!(
                            "destination '{}' appeared before Add commit (refusing to overwrite)",
                            dest.display()
                        )));
                    }
                    fs::rename(staged, dest).map_err(|e| {
                        ReplaceFailure::Clean(format!(
                            "commit rename failed for '{}': {e}",
                            dest.display()
                        ))
                    })
                }
            }
            CommitPrecondition::MustMatchBytes(expected) => {
                self.verify_unchanged(dest, expected, "overwrite")
                    .map_err(ReplaceFailure::Clean)?;
                replace_file_atomic(staged, dest)
            }
        }
    }

    fn delete_target(&self, path: &Path, expected_bytes: &[u8]) -> Result<(), String> {
        self.verify_unchanged(path, expected_bytes, "delete")?;
        self.remove_file(path)
    }

    fn remove_file(&self, path: &Path) -> Result<(), String> {
        fs::remove_file(path).map_err(|e| format!("failed deleting '{}': {e}", path.display()))
    }

    fn restore_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
        // Use the platform-aware replacement path for both text and binary data.
        // On Windows, write_file_atomic()'s plain rename cannot replace an
        // existing destination, which is exactly what rollback must do.
        let tmp = self.stage_write(path, bytes)?;
        finish_restore_replace(&tmp, replace_file_atomic(&tmp, path))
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
        format!(
            "apply_patch failed during {phase} for '{path}': {err} (all prior changes rolled back)"
        )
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

#[cfg(test)]
fn apply_patch_with_fs(patch_text: &str, fs_impl: &dyn PatchFs) -> Result<Value, String> {
    apply_patch_with_fs_opts(patch_text, fs_impl, true)
}

fn apply_patch_with_fs_opts(
    patch_text: &str,
    fs_impl: &dyn PatchFs,
    allow_delete: bool,
) -> Result<Value, String> {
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
                    return Err(format!(
                        "Add File: '{path}' already exists (use Update File)"
                    ));
                }
                summary.push(format!("A {path}"));
                writes.insert(path, (body.into_bytes(), true));
            }
            PatchOp::Delete { path } => {
                if !allow_delete {
                    return Err(format!(
                        "Delete File: removing '{path}' requires allow_delete=true"
                    ));
                }
                if writes.contains_key(&path) || deletes.contains(&path) {
                    return Err(format!("patch touches '{path}' more than once"));
                }
                let p = Path::new(&path);
                if !fs_impl.is_file(p) {
                    return Err(format!(
                        "Delete File: '{path}' not found or not a regular file"
                    ));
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
        let precondition = if sw.must_not_exist {
            CommitPrecondition::MustNotExist
        } else {
            let expected = backups.get(&sw.path).map(Vec::as_slice).unwrap_or(&[]);
            CommitPrecondition::MustMatchBytes(expected)
        };
        if let Err(err) = fs_impl.commit_staged(&sw.staged, &sw.dest, precondition) {
            for rem in &staged[idx..] {
                let _ = fs_impl.remove_file(&rem.staged);
            }
            let (primary_err, mut extra_rb_fail) = match err {
                ReplaceFailure::Clean(msg) => (msg, Vec::new()),
                ReplaceFailure::BackupRestoreFailed {
                    dest,
                    backup_path,
                    replace_err,
                    restore_err,
                } => (
                    format!(
                        "replace rename failed for '{}': {replace_err}",
                        dest.display()
                    ),
                    vec![(
                        sw.path.clone(),
                        format!(
                            "backup restore failed for '{}': {restore_err}; surviving backup at '{}'",
                            dest.display(),
                            backup_path.display()
                        ),
                    )],
                ),
            };
            let rb_fail = rollback_changes(fs_impl, &backups, &applied_adds, &applied_updates, &[]);
            extra_rb_fail.extend(rb_fail);
            return Err(format_rollback_error(
                "write-commit",
                &sw.path,
                &primary_err,
                &extra_rb_fail,
            ));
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
        let expected = backups.get(path).map(Vec::as_slice).unwrap_or(&[]);
        if let Err(err) = fs_impl.delete_target(Path::new(path), expected) {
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

/// Validate and stage every operation in memory and on disk first (without
/// creating missing parent directories), verify Update/Delete targets still
/// match the bytes read during planning, then commit writes before deletes
/// with reverse-order rollback on failure.
///
/// Note: Because standard POSIX and Win32 lack an atomic content-conditional
/// rename/unlink syscall, a narrow TOCTOU window remains between the final
/// read-compare check and the OS rename/remove operation.
pub fn apply_patch_text(patch_text: &str) -> Result<Value, String> {
    apply_patch_with_fs_opts(patch_text, &RealPatchFs, true)
}

pub fn apply_patch_text_with_options(
    patch_text: &str,
    allow_delete: bool,
) -> Result<Value, String> {
    apply_patch_with_fs_opts(patch_text, &RealPatchFs, allow_delete)
}

pub fn patch_tool_entries() -> Vec<ToolEntry> {
    vec![ToolEntry {
        name: "apply_patch".to_owned(),
        toolset: "fs".to_owned(),
        description: "Apply a multi-file V4A patch (Add/Update/Delete) with staged rollback-safe commit and explicit partial-rollback reporting. Deletes require allow_delete=true.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "patch": {
                    "type": "string",
                    "description": "Patch text framed by '*** Begin Patch' and '*** End Patch'"
                },
                "allow_delete": {
                    "type": "boolean",
                    "description": "Must be true to delete files (default false)"
                }
            },
            "required": ["patch"]
        }),
        handler: Some(Arc::new(|args: &Value| {
            let patch = args
                .get("patch")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string 'patch'".to_owned())?;
            let allow_delete = match args.get("allow_delete") {
                Some(Value::Bool(b)) => *b,
                Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("true"),
                _ => false,
            };
            Ok(apply_patch_text_with_options(patch, allow_delete)?.to_string())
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
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "line1\nLINE_TWO\nline3\n"
        );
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
        mutate_before_update: Option<(PathBuf, Vec<u8>)>,
        mutate_before_delete: Option<(PathBuf, Vec<u8>)>,
        /// `(target, fail_backup_restore)` — simulates Windows two-step rename
        /// where installing `staged` fails and optionally restoring `bak` also fails.
        windows_backup_commit_fault: Option<(PathBuf, bool)>,
        /// Simulates Windows double-rename failure during `restore_bytes()`.
        windows_backup_restore_fault: Option<PathBuf>,
    }

    struct FailingPatchFs {
        inner: RealPatchFs,
        cfg: FaultConfig,
        stage_calls: AtomicU64,
        commit_calls: AtomicU64,
        delete_calls: AtomicU64,
        recorded_backup: std::sync::Mutex<Option<PathBuf>>,
        recorded_staged_restore: std::sync::Mutex<Option<PathBuf>>,
    }

    impl FailingPatchFs {
        fn new(cfg: FaultConfig) -> Self {
            Self {
                inner: RealPatchFs,
                cfg,
                stage_calls: AtomicU64::new(0),
                commit_calls: AtomicU64::new(0),
                delete_calls: AtomicU64::new(0),
                recorded_backup: std::sync::Mutex::new(None),
                recorded_staged_restore: std::sync::Mutex::new(None),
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
            precondition: CommitPrecondition<'_>,
        ) -> Result<(), ReplaceFailure> {
            let n = self.commit_calls.fetch_add(1, Ordering::SeqCst) as usize + 1;
            match precondition {
                CommitPrecondition::MustNotExist => {
                    if let Some((ref target, ref bytes)) = self.cfg.appear_before_add
                        && dest == target.as_path()
                    {
                        fs::write(target, bytes).unwrap();
                    }
                }
                CommitPrecondition::MustMatchBytes(_) => {
                    if let Some((ref target, ref bytes)) = self.cfg.mutate_before_update
                        && dest == target.as_path()
                    {
                        fs::write(target, bytes).unwrap();
                    }
                }
            }
            if self.cfg.fail_commit_on == Some(n) {
                return Err(ReplaceFailure::Clean(format!(
                    "injected commit failure #{n}"
                )));
            }
            if let CommitPrecondition::MustMatchBytes(expected) = precondition
                && let Some((ref target, fail_backup_restore)) =
                    self.cfg.windows_backup_commit_fault
                && dest == target.as_path()
            {
                self.inner
                    .verify_unchanged(dest, expected, "overwrite")
                    .map_err(ReplaceFailure::Clean)?;
                let bak = unique_tmp_path(dest, "ariadne-bak");
                *self.recorded_backup.lock().unwrap() = Some(bak.clone());
                let mut rename_step = 0usize;
                return replace_via_backup_with(
                    staged,
                    dest,
                    &bak,
                    |p| p.exists(),
                    |a, b| {
                        rename_step += 1;
                        match rename_step {
                            1 => fs::rename(a, b),
                            2 => Err(std::io::Error::other("injected install rename failure")),
                            3 if fail_backup_restore => Err(std::io::Error::other(
                                "injected backup restore rename failure",
                            )),
                            _ => fs::rename(a, b),
                        }
                    },
                    |p| fs::remove_file(p),
                );
            }
            self.inner.commit_staged(staged, dest, precondition)
        }
        fn delete_target(&self, path: &Path, expected_bytes: &[u8]) -> Result<(), String> {
            let n = self.delete_calls.fetch_add(1, Ordering::SeqCst) as usize + 1;
            if let Some((ref target, ref bytes)) = self.cfg.mutate_before_delete
                && path == target.as_path()
            {
                fs::write(target, bytes).unwrap();
            }
            if self.cfg.fail_remove_on == Some(n) {
                return Err(format!("injected delete failure #{n}"));
            }
            self.inner.delete_target(path, expected_bytes)
        }
        fn remove_file(&self, path: &Path) -> Result<(), String> {
            self.inner.remove_file(path)
        }
        fn restore_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), String> {
            if self.cfg.fail_restore_path.as_deref() == Some(path) {
                return Err("injected restore failure".to_owned());
            }
            if self.cfg.windows_backup_restore_fault.as_deref() == Some(path) {
                let tmp = self.inner.stage_write(path, bytes)?;
                let bak = unique_tmp_path(path, "ariadne-bak");
                *self.recorded_backup.lock().unwrap() = Some(bak.clone());
                *self.recorded_staged_restore.lock().unwrap() = Some(tmp.clone());
                let mut rename_step = 0usize;
                let res = replace_via_backup_with(
                    &tmp,
                    path,
                    &bak,
                    |p| p.exists(),
                    |a, b| {
                        rename_step += 1;
                        match rename_step {
                            1 => fs::rename(a, b),
                            2 => Err(std::io::Error::other("injected install rename failure")),
                            3 => Err(std::io::Error::other(
                                "injected backup restore rename failure",
                            )),
                            _ => fs::rename(a, b),
                        }
                    },
                    |p| fs::remove_file(p),
                );
                return finish_restore_replace(&tmp, res);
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

    fn mixed_fixture(
        tag: &str,
    ) -> (
        std::path::PathBuf,
        PathBuf,
        PathBuf,
        PathBuf,
        PathBuf,
        String,
    ) {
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

    #[test]
    fn fault_8_missing_add_parent_does_not_create_directories() {
        let dir = temp_dir("f8");
        let nested = dir.join("not-created").join("new.txt");
        let patch = format!(
            "*** Begin Patch\n*** Add File: {}\n+new content\n*** End Patch\n",
            nested.display()
        );
        let err = apply_patch_text(&patch).unwrap_err();
        assert!(err.contains("parent directory missing"), "got: {err}");
        assert!(!nested.parent().unwrap().exists());
        assert!(!nested.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_9_restore_bytes_replaces_existing_utf8_and_binary_files() {
        let dir = temp_dir("f9");
        let utf8 = dir.join("text.txt");
        let bin = dir.join("data.bin");
        fs::write(&utf8, "updated text\n").unwrap();
        fs::write(&bin, [0xffu8, 0x00, 0x01]).unwrap();

        let real = RealPatchFs;
        let orig_utf8 = b"original utf8\r\n";
        let orig_bin = [0x80u8, 0xff, 0xfe, 0x00, 0x42];
        real.restore_bytes(&utf8, orig_utf8).unwrap();
        real.restore_bytes(&bin, &orig_bin).unwrap();

        assert_eq!(fs::read(&utf8).unwrap(), orig_utf8);
        assert_eq!(fs::read(&bin).unwrap(), orig_bin);
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_10_windows_backup_install_fail_restores_backup_cleanly() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f10");
        let f = FailingPatchFs::new(FaultConfig {
            windows_backup_commit_fault: Some((upd.clone(), false)),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(
            err.contains("injected install rename failure"),
            "got: {err}"
        );
        assert!(err.contains("original restored from backup"), "got: {err}");
        assert!(err.contains("rolled back"), "got: {err}");
        assert!(!err.contains("PARTIAL ROLLBACK"), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&upd).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_11_windows_double_rename_commit_reports_partial_rollback_and_preserves_backup() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f11");
        let f = FailingPatchFs::new(FaultConfig {
            windows_backup_commit_fault: Some((upd.clone(), true)),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        let bak = f.recorded_backup.lock().unwrap().clone().unwrap();
        assert!(err.contains("PARTIAL ROLLBACK"), "got: {err}");
        assert!(
            err.contains("injected install rename failure"),
            "got: {err}"
        );
        assert!(
            err.contains("injected backup restore rename failure"),
            "got: {err}"
        );
        assert!(err.contains(&upd.display().to_string()), "got: {err}");
        assert!(err.contains(&bak.display().to_string()), "got: {err}");
        assert!(!add.exists());
        assert!(!upd.exists());
        assert!(bak.exists());
        assert_eq!(fs::read(&bak).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_12_windows_double_rename_restore_reports_partial_rollback_and_preserves_recovery() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f12");
        let f = FailingPatchFs::new(FaultConfig {
            fail_remove_on: Some(1),
            windows_backup_restore_fault: Some(upd.clone()),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        let bak = f.recorded_backup.lock().unwrap().clone().unwrap();
        let staged_restore = f.recorded_staged_restore.lock().unwrap().clone().unwrap();
        assert!(err.contains("PARTIAL ROLLBACK"), "got: {err}");
        assert!(err.contains(&upd.display().to_string()), "got: {err}");
        assert!(err.contains(&bak.display().to_string()), "got: {err}");
        assert!(
            err.contains(&staged_restore.display().to_string()),
            "got: {err}"
        );
        assert!(!add.exists());
        assert!(bak.exists());
        assert_eq!(fs::read(&bak).unwrap(), b"line1\r\nCHANGED\r\nline3\r\n");
        assert!(staged_restore.exists());
        assert_eq!(
            fs::read(&staged_restore).unwrap(),
            b"line1\r\nline2\r\nline3\r\n"
        );
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_13_stale_update_target_aborts_without_overwriting_and_rolls_back_earlier_writes() {
        let dir = temp_dir("f13");
        let add = dir.join("a_add.txt");
        let upd1 = dir.join("b_upd1.txt");
        let upd2 = dir.join("c_upd2.txt");
        fs::write(&upd1, b"orig-one\n").unwrap();
        fs::write(&upd2, b"orig-two\n").unwrap();
        let concurrent = b"concurrent-edit-two\n".to_vec();

        let patch = format!(
            "*** Begin Patch\n\
             *** Add File: {}\n\
             +brand new\n\
             *** Update File: {}\n\
             @@\n-orig-one\n+patched-one\n\
             *** Update File: {}\n\
             @@\n-orig-two\n+patched-two\n\
             *** End Patch\n",
            add.display(),
            upd1.display(),
            upd2.display(),
        );
        let f = FailingPatchFs::new(FaultConfig {
            mutate_before_update: Some((upd2.clone(), concurrent.clone())),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("changed concurrently"), "got: {err}");
        assert!(err.contains("rolled back"), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&upd1).unwrap(), b"orig-one\n");
        assert_eq!(fs::read(&upd2).unwrap(), concurrent);
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_14_stale_delete_target_aborts_without_deleting_and_rolls_back_all_prior_ops() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f14");
        let concurrent = b"concurrent-keep-me\n".to_vec();
        let f = FailingPatchFs::new(FaultConfig {
            mutate_before_delete: Some((del2.clone(), concurrent.clone())),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("changed concurrently"), "got: {err}");
        assert!(err.contains("rolled back"), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&upd).unwrap(), b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(fs::read(&del1).unwrap(), b"delete-one\r\n");
        assert_eq!(fs::read(&del2).unwrap(), concurrent);
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_15_stale_target_with_rollback_failure_reports_partial_rollback() {
        let (dir, add, upd, del1, del2, patch) = mixed_fixture("f15");
        let concurrent = b"concurrent-del1\n".to_vec();
        let f = FailingPatchFs::new(FaultConfig {
            mutate_before_delete: Some((del1.clone(), concurrent.clone())),
            fail_restore_path: Some(upd.clone()),
            ..Default::default()
        });
        let err = apply_patch_with_fs(&patch, &f).unwrap_err();
        assert!(err.contains("changed concurrently"), "got: {err}");
        assert!(err.contains("PARTIAL ROLLBACK"), "got: {err}");
        assert!(err.contains(&upd.display().to_string()), "got: {err}");
        assert!(!add.exists());
        assert_eq!(fs::read(&del1).unwrap(), concurrent);
        assert_eq!(fs::read(&del2).unwrap(), b"delete-two\n");
        assert!(no_tmp_leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_requires_allow_delete_true() {
        let dir = temp_dir("allow-del");
        let target = dir.join("bye.txt");
        fs::write(&target, "goodbye\n").unwrap();
        let patch = format!(
            "*** Begin Patch\n*** Delete File: {}\n*** End Patch\n",
            target.display()
        );
        let err = apply_patch_text_with_options(&patch, false).unwrap_err();
        assert!(err.contains("allow_delete=true"), "got: {err}");
        assert!(target.exists());
        assert!(apply_patch_text_with_options(&patch, true).is_ok());
        assert!(!target.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
