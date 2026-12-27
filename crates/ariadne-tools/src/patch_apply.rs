//! Multi-file V4A-style `apply_patch` tool with all-or-nothing in-memory planning.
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
use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::{DEFAULT_READ_CAP_BYTES, ToolEntry, read_file_bounded, validate_path_text, write_file_atomic};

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

/// Validate and stage every operation in memory first, then commit atomically.
pub fn apply_patch_text(patch_text: &str) -> Result<Value, String> {
    let ops = parse_patch(patch_text)?;
    let mut writes: BTreeMap<String, String> = BTreeMap::new();
    let mut deletes: BTreeSet<String> = BTreeSet::new();
    let mut summary = Vec::new();

    for op in ops {
        match op {
            PatchOp::Add { path, body } => {
                if writes.contains_key(&path) || deletes.contains(&path) {
                    return Err(format!("patch touches '{path}' more than once"));
                }
                if Path::new(&path).exists() {
                    return Err(format!("Add File: '{path}' already exists (use Update File)"));
                }
                summary.push(format!("A {path}"));
                writes.insert(path, body);
            }
            PatchOp::Delete { path } => {
                if writes.contains_key(&path) || deletes.contains(&path) {
                    return Err(format!("patch touches '{path}' more than once"));
                }
                if !Path::new(&path).is_file() {
                    return Err(format!("Delete File: '{path}' not found or not a regular file"));
                }
                summary.push(format!("D {path}"));
                deletes.insert(path);
            }
            PatchOp::Update { path, hunks } => {
                if writes.contains_key(&path) || deletes.contains(&path) {
                    return Err(format!("patch touches '{path}' more than once"));
                }
                let src = read_file_bounded(Path::new(&path), DEFAULT_READ_CAP_BYTES)?;
                let updated = apply_hunks(&path, &src, &hunks)?;
                summary.push(format!("M {path}"));
                writes.insert(path, updated);
            }
        }
    }

    // Commit phase (all validation and hunk matching already passed).
    for (path, body) in &writes {
        write_file_atomic(Path::new(path), body)?;
    }
    for path in &deletes {
        fs::remove_file(path).map_err(|e| format!("failed deleting '{path}': {e}"))?;
    }

    Ok(json!({
        "ok": true,
        "changed": summary.len(),
        "files": summary,
    }))
}

pub fn patch_tool_entries() -> Vec<ToolEntry> {
    vec![ToolEntry {
        name: "apply_patch".to_owned(),
        toolset: "fs".to_owned(),
        description: "Apply a multi-file V4A patch (Add/Update/Delete) with all-or-nothing validation".to_owned(),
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
}
