//! Cross-platform bounded file tools (`read_file`, `write_file`, `edit_file`, `list_dir`, `grep_files`).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::ToolEntry;

pub const DEFAULT_READ_CAP_BYTES: usize = 256 * 1024;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];
static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

/// Reject paths containing NUL bytes or `..` traversal components.
pub fn validate_path_text(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("path is required".to_owned());
    }
    if raw.contains('\0') {
        return Err("path contains NUL byte".to_owned());
    }
    for comp in Path::new(raw).components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err(format!("path contains '..': {raw}"));
        }
    }
    Ok(())
}

/// Bounded read that checks regular file status and rejects binary (NUL) content.
pub fn read_file_bounded(path: &Path, cap: usize) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| format!("cannot stat '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("'{}' is not a regular file", path.display()));
    }
    if cap > 0 && meta.len() > cap as u64 {
        return Err(format!(
            "'{}' is {} bytes; exceeds cap of {cap} bytes",
            path.display(),
            meta.len()
        ));
    }

    let mut file = File::open(path).map_err(|e| format!("cannot open '{}': {e}", path.display()))?;
    let mut data = Vec::with_capacity((meta.len() as usize).min(cap));
    let mut buf = [0u8; 16 * 1024];
    let mut checked_binary = false;

    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("cannot read '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        if cap > 0 && n > cap.saturating_sub(data.len()) {
            return Err(format!(
                "'{}' exceeded cap of {cap} bytes while reading",
                path.display()
            ));
        }
        if !checked_binary {
            checked_binary = true;
            if buf[..n.min(8192)].contains(&0) {
                return Err(format!("'{}' appears to be a binary file", path.display()));
            }
        }
        data.extend_from_slice(&buf[..n]);
    }

    String::from_utf8(data).map_err(|_| format!("'{}' is not valid UTF-8", path.display()))
}

/// Atomic write using a PID-unique temporary file in the target's parent directory.
pub fn write_file_atomic(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(format!("parent directory missing: {}", parent.display()));
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid target filename: {}", path.display()))?;
    let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp-{}-{id}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed writing '{}': {e}", path.display()));
    }

    let mut rename_err = None;
    for attempt in 0..4 {
        match fs::rename(&tmp, path) {
            Ok(()) => {
                rename_err = None;
                break;
            }
            Err(e) => {
                let transient = e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(32);
                rename_err = Some(e);
                if transient && attempt < 3 {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                    continue;
                }
                break;
            }
        }
    }
    if let Some(e) = rename_err {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed placing '{}': {e}", path.display()));
    }
    Ok(())
}

/// Replace `old_text` with `new_text` atomically. When `replace_all` is false,
/// requires an exact unique match so edits never silently change the wrong spot.
pub fn edit_file_exact(
    path: &Path,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
) -> Result<usize, String> {
    if old_text.is_empty() {
        return Err("old_text must not be empty".to_owned());
    }
    let src = read_file_bounded(path, DEFAULT_READ_CAP_BYTES)?;
    let (eff_old, eff_new) = if src.matches(old_text).count() == 0
        && src.contains("\r\n")
        && !old_text.contains("\r\n")
    {
        (
            old_text.replace('\n', "\r\n"),
            new_text.replace('\n', "\r\n"),
        )
    } else {
        (old_text.to_owned(), new_text.to_owned())
    };
    let count = src.matches(&eff_old).count();
    if count == 0 {
        return Err(format!("old_text not found in '{}'", path.display()));
    }
    if !replace_all && count > 1 {
        return Err(format!(
            "old_text matched {count} times in '{}'; provide more context or set replace_all=true",
            path.display()
        ));
    }
    let updated = if replace_all {
        src.replace(&eff_old, &eff_new)
    } else {
        src.replacen(&eff_old, &eff_new, 1)
    };
    write_file_atomic(path, &updated)?;
    Ok(if replace_all { count } else { 1 })
}

/// Replace `old_text` with `new_text` atomically, falling back to a unique
/// whitespace/indentation-insensitive line-window match when exact matching fails
/// and `replace_all` is false. Returns `(replacements, used_fuzzy)`.
pub fn edit_file_with_fuzzy(
    path: &Path,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
) -> Result<(usize, bool), String> {
    if old_text.is_empty() {
        return Err("old_text must not be empty".to_owned());
    }
    let src = read_file_bounded(path, DEFAULT_READ_CAP_BYTES)?;
    let is_crlf = src.contains("\r\n");
    let nl = if is_crlf { "\r\n" } else { "\n" };
    let (eff_old, eff_new) = if src.matches(old_text).count() == 0
        && is_crlf
        && !old_text.contains("\r\n")
    {
        (
            old_text.replace('\n', "\r\n"),
            new_text.replace('\n', "\r\n"),
        )
    } else {
        (old_text.to_owned(), new_text.to_owned())
    };
    let count = src.matches(&eff_old).count();
    if count > 0 {
        if !replace_all && count > 1 {
            return Err(format!(
                "old_text matched {count} times in '{}'; provide more context or set replace_all=true",
                path.display()
            ));
        }
        let updated = if replace_all {
            src.replace(&eff_old, &eff_new)
        } else {
            src.replacen(&eff_old, &eff_new, 1)
        };
        write_file_atomic(path, &updated)?;
        return Ok((if replace_all { count } else { 1 }, false));
    }

    if replace_all {
        return Err(format!("old_text not found in '{}'", path.display()));
    }

    // Fuzzy line-window match comparing trimmed lines.
    let mut old_lines: Vec<&str> = old_text
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if old_text.ends_with('\n') && old_lines.last() == Some(&"") {
        old_lines.pop();
    }
    if old_lines.is_empty() || old_lines.iter().all(|l| l.trim().is_empty()) {
        return Err(format!("old_text not found in '{}'", path.display()));
    }

    let mut src_lines: Vec<(usize, usize, &str)> = Vec::new(); // (start_byte, content_end_byte, line_no_nl)
    let mut offset = 0usize;
    for chunk in src.split_inclusive('\n') {
        let len = chunk.len();
        let no_nl = chunk
            .strip_suffix("\r\n")
            .or_else(|| chunk.strip_suffix('\n'))
            .unwrap_or(chunk);
        src_lines.push((offset, offset + no_nl.len(), no_nl));
        offset += len;
    }
    if offset < src.len() {
        let tail = &src[offset..];
        let no_nl = tail.strip_suffix('\r').unwrap_or(tail);
        src_lines.push((offset, offset + no_nl.len(), no_nl));
    }

    if src_lines.len() < old_lines.len() {
        return Err(format!("old_text not found in '{}'", path.display()));
    }

    let mut hits = Vec::new();
    for i in 0..=(src_lines.len() - old_lines.len()) {
        let all_match = old_lines
            .iter()
            .enumerate()
            .all(|(j, ol)| src_lines[i + j].2.trim() == ol.trim());
        if all_match {
            hits.push(i);
        }
    }

    if hits.is_empty() {
        return Err(format!("old_text not found in '{}'", path.display()));
    }
    if hits.len() > 1 {
        return Err(format!(
            "old_text fuzzy-matched {} locations in '{}'; provide more context",
            hits.len(),
            path.display()
        ));
    }

    let start_idx = hits[0];
    let end_idx = start_idx + old_lines.len() - 1;
    let span_start = src_lines[start_idx].0;
    let span_end = src_lines[end_idx].1;

    fn lead_ws(s: &str) -> &str {
        let idx = s.find(|c: char| !c.is_whitespace()).unwrap_or(s.len());
        &s[..idx]
    }
    let src_indent = lead_ws(src_lines[start_idx].2);
    let old_indent = lead_ws(old_lines[0]);

    let new_lines: Vec<&str> = new_text
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let adjusted: Vec<String> = new_lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else if let Some(rest) = l.strip_prefix(old_indent) {
                format!("{src_indent}{rest}")
            } else {
                format!("{src_indent}{}", l.trim_start())
            }
        })
        .collect();
    let replacement = adjusted.join(nl);
    let mut updated = String::with_capacity(src.len() + replacement.len());
    updated.push_str(&src[..span_start]);
    updated.push_str(&replacement);
    updated.push_str(&src[span_end..]);
    write_file_atomic(path, &updated)?;
    Ok((1, true))
}

/// Sorted directory listing skipping noisy build/VCS dirs unless explicitly targeted.
pub fn list_dir_entries(path: &Path, max_entries: usize) -> Result<Vec<String>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("cannot stat '{}': {e}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!("'{}' is not a directory", path.display()));
    }
    let rd = fs::read_dir(path).map_err(|e| format!("cannot read dir '{}': {e}", path.display()))?;
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let Ok(ft) = item.file_type() else { continue };
        if ft.is_dir() {
            dirs.push(format!("{name}/"));
        } else if ft.is_file() {
            let sz = item.metadata().map(|m| m.len()).unwrap_or(0);
            files.push(format!("{name} ({sz} B)"));
        } else if ft.is_symlink() {
            files.push(format!("{name}@"));
        }
    }
    dirs.sort();
    files.sort();
    dirs.extend(files);
    dirs.truncate(max_entries.max(1));
    Ok(dirs)
}

/// Bounded recursive substring search skipping VCS/build/binary/oversized files.
pub fn grep_files_bounded(
    root: &Path,
    pattern: &str,
    max_matches: usize,
    case_insensitive: bool,
) -> Result<Vec<String>, String> {
    if pattern.is_empty() {
        return Err("pattern must not be empty".to_owned());
    }
    let needle = if case_insensitive {
        pattern.to_lowercase()
    } else {
        pattern.to_owned()
    };
    let mut matches = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let cap = max_matches.clamp(1, 200);

    while let Some(cur) = stack.pop() {
        if matches.len() >= cap {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let Ok(rd) = fs::read_dir(&cur) else {
                continue;
            };
            let mut kids = Vec::new();
            for item in rd.flatten() {
                let name = item.file_name();
                if let Some(s) = name.to_str()
                    && SKIP_DIRS.contains(&s)
                {
                    continue;
                }
                kids.push(item.path());
            }
            kids.sort();
            for k in kids.into_iter().rev() {
                stack.push(k);
            }
            continue;
        }
        if !meta.is_file() || meta.len() > DEFAULT_READ_CAP_BYTES as u64 {
            continue;
        }
        let Ok(text) = read_file_bounded(&cur, DEFAULT_READ_CAP_BYTES) else {
            continue;
        };
        let display = cur.strip_prefix(root).unwrap_or(&cur).display().to_string();
        for (idx, line) in text.lines().enumerate() {
            let hit = if case_insensitive {
                line.to_lowercase().contains(&needle)
            } else {
                line.contains(&needle)
            };
            if hit {
                let preview: String = line.trim().chars().take(160).collect();
                matches.push(format!("{display}:{}: {preview}", idx + 1));
                if matches.len() >= cap {
                    break;
                }
            }
        }
    }
    Ok(matches)
}

/// Simple wildcard match supporting `*` (any sequence) and `?` (any char).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Bounded recursive file-name / relative-path wildcard search skipping VCS/build dirs.
pub fn find_files_bounded(
    root: &Path,
    pattern: &str,
    max_results: usize,
    case_insensitive: bool,
) -> Result<Vec<String>, String> {
    let pat = pattern.trim();
    let pat_cmp = if case_insensitive {
        pat.to_lowercase()
    } else {
        pat.to_owned()
    };
    let cap = max_results.clamp(1, 500);
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(cur) = stack.pop() {
        if found.len() >= cap {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let Ok(rd) = fs::read_dir(&cur) else {
                continue;
            };
            let mut kids = Vec::new();
            for item in rd.flatten() {
                let name = item.file_name();
                if let Some(s) = name.to_str()
                    && SKIP_DIRS.contains(&s)
                {
                    continue;
                }
                kids.push(item.path());
            }
            kids.sort();
            for k in kids.into_iter().rev() {
                stack.push(k);
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let rel = cur
            .strip_prefix(root)
            .unwrap_or(&cur)
            .to_string_lossy()
            .replace('\\', "/");
        let file_name = cur
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let matched = if pat_cmp.is_empty() || pat_cmp == "*" {
            true
        } else if case_insensitive {
            glob_match(&pat_cmp, &file_name.to_lowercase())
                || glob_match(&pat_cmp, &rel.to_lowercase())
        } else {
            glob_match(&pat_cmp, &file_name) || glob_match(&pat_cmp, &rel)
        };
        if matched {
            found.push(rel);
        }
    }
    found.sort();
    found.truncate(cap);
    Ok(found)
}

pub type ReadUriResolver =
    Arc<dyn Fn(&str) -> Option<Result<String, String>> + Send + Sync>;

pub fn fs_tool_entries() -> Vec<ToolEntry> {
    fs_tool_entries_with_uri_resolver(None)
}

pub fn fs_tool_entries_with_uri_resolver(resolver: Option<ReadUriResolver>) -> Vec<ToolEntry> {
    vec![
        ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "Read a UTF-8 text file (size-capped, binary refused; supports optional line offset/limit and mem:// or skill:// URIs)".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path (or mem://<id> / skill://<name> URI)"},
                    "offset": {"type": "integer", "minimum": 1, "description": "Optional 1-based starting line number"},
                    "limit": {"type": "integer", "minimum": 1, "description": "Optional max lines to return"}
                },
                "required": ["path"]
            }),
            handler: Some(Arc::new(move |args: &Value| {
                let raw = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'path'".to_owned())?;
                if (raw.starts_with("mem://") || raw.starts_with("skill://"))
                    && let Some(res) = resolver.as_ref().and_then(|r| r(raw))
                {
                    let content = res?;
                    return Ok(json!({ "path": raw, "bytes": content.len(), "content": content }).to_string());
                }
                if raw.starts_with("mem://") || raw.starts_with("skill://") {
                    return Err(format!("URI resolver not available for '{raw}'"));
                }
                validate_path_text(raw)?;
                let full = read_file_bounded(Path::new(raw), DEFAULT_READ_CAP_BYTES)?;
                let offset = args.get("offset").and_then(Value::as_u64).map(|n| n as usize);
                let limit = args.get("limit").and_then(Value::as_u64).map(|n| n as usize);
                let content = if offset.is_some() || limit.is_some() {
                    let start = offset.unwrap_or(1).saturating_sub(1);
                    let iter = full.lines().skip(start);
                    let sliced: Vec<&str> = match limit {
                        Some(lim) => iter.take(lim).collect(),
                        None => iter.collect(),
                    };
                    sliced.join("\n")
                } else {
                    full
                };
                Ok(json!({ "path": raw, "bytes": content.len(), "content": content }).to_string())
            })),
        },
        ToolEntry {
            name: "write_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "Create or replace a UTF-8 text file atomically (temp file + rename)".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path; the parent directory must exist"},
                    "content": {"type": "string", "description": "Full new file content"}
                },
                "required": ["path", "content"]
            }),
            handler: Some(Arc::new(|args: &Value| {
                let raw = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'path'".to_owned())?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'content'".to_owned())?;
                validate_path_text(raw)?;
                write_file_atomic(Path::new(raw), content)?;
                Ok(json!({ "path": raw, "bytes": content.len(), "ok": true }).to_string())
            })),
        },
        ToolEntry {
            name: "edit_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "Replace exact text inside a UTF-8 file atomically (unique match by default)".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path"},
                    "old_text": {"type": "string", "description": "Exact text to replace"},
                    "new_text": {"type": "string", "description": "Replacement text"},
                    "replace_all": {"type": "boolean", "description": "Replace all occurrences (default false)"}
                },
                "required": ["path", "old_text", "new_text"]
            }),
            handler: Some(Arc::new(|args: &Value| {
                let raw = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'path'".to_owned())?;
                let old_text = args
                    .get("old_text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'old_text'".to_owned())?;
                let new_text = args
                    .get("new_text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'new_text'".to_owned())?;
                let replace_all = args
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                validate_path_text(raw)?;
                let (count, fuzzy) = edit_file_with_fuzzy(Path::new(raw), old_text, new_text, replace_all)?;
                let bytes = fs::metadata(raw).map(|m| m.len()).unwrap_or(0);
                Ok(json!({ "path": raw, "replacements": count, "fuzzy": fuzzy, "bytes": bytes }).to_string())
            })),
        },
        ToolEntry {
            name: "list_dir".to_owned(),
            toolset: "fs".to_owned(),
            description: "List files and directories sorted (skips .git, target, node_modules)".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory path (default '.')"},
                    "max_entries": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Max entries to return (default 200)"}
                }
            }),
            handler: Some(Arc::new(|args: &Value| {
                let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
                validate_path_text(raw)?;
                let max = args
                    .get("max_entries")
                    .and_then(Value::as_u64)
                    .unwrap_or(200) as usize;
                let entries = list_dir_entries(Path::new(raw), max)?;
                Ok(json!({ "path": raw, "count": entries.len(), "entries": entries }).to_string())
            })),
        },
        ToolEntry {
            name: "grep_files".to_owned(),
            toolset: "fs".to_owned(),
            description: "Search text files recursively for a substring (bounded, skips binary/build dirs)".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Substring to search for"},
                    "path": {"type": "string", "description": "Root directory or file (default '.')"},
                    "max_matches": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Max matches (default 50)"},
                    "case_insensitive": {"type": "boolean", "description": "Case-insensitive search (default false)"}
                },
                "required": ["pattern"]
            }),
            handler: Some(Arc::new(|args: &Value| {
                let pattern = args
                    .get("pattern")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'pattern'".to_owned())?;
                let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
                validate_path_text(raw)?;
                let max = args
                    .get("max_matches")
                    .and_then(Value::as_u64)
                    .unwrap_or(50) as usize;
                let ci = args
                    .get("case_insensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let matches = grep_files_bounded(Path::new(raw), pattern, max, ci)?;
                Ok(json!({ "pattern": pattern, "count": matches.len(), "matches": matches }).to_string())
            })),
        },
        ToolEntry {
            name: "find".to_owned(),
            toolset: "fs".to_owned(),
            description: "Find files recursively by glob pattern (* and ?), skipping VCS/build dirs".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Filename or relative-path glob pattern (default '*')"},
                    "path": {"type": "string", "description": "Root directory (default '.')"},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Max results (default 100)"},
                    "case_insensitive": {"type": "boolean", "description": "Case-insensitive match (default false)"}
                }
            }),
            handler: Some(Arc::new(|args: &Value| {
                let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("*");
                let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
                validate_path_text(raw)?;
                let max = args
                    .get("max_results")
                    .and_then(Value::as_u64)
                    .unwrap_or(100) as usize;
                let ci = args
                    .get("case_insensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let files = find_files_bounded(Path::new(raw), pattern, max, ci)?;
                Ok(json!({ "pattern": pattern, "count": files.len(), "files": files }).to_string())
            })),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_nul() {
        assert!(validate_path_text("../secret").is_err());
        assert!(validate_path_text("foo\0bar").is_err());
        assert!(validate_path_text("src/main.rs").is_ok());
    }

    #[test]
    fn atomic_write_and_bounded_read_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ariadne-fs-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let target = dir.join("note.txt");

        write_file_atomic(&target, "hello rust").unwrap();
        assert_eq!(read_file_bounded(&target, 1024).unwrap(), "hello rust");
        assert!(read_file_bounded(&target, 4).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_file_enforces_unique_match_and_supports_replace_all() {
        let dir = std::env::temp_dir().join(format!("ariadne-edit-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let target = dir.join("code.rs");

        write_file_atomic(&target, "foo\nbar\nfoo\n").unwrap();
        assert!(edit_file_exact(&target, "foo", "baz", false).is_err());
        assert!(edit_file_exact(&target, "missing", "x", false).is_err());
        assert_eq!(edit_file_exact(&target, "bar", "qux", false).unwrap(), 1);
        assert_eq!(read_file_bounded(&target, 1024).unwrap(), "foo\nqux\nfoo\n");
        assert_eq!(edit_file_exact(&target, "foo", "zed", true).unwrap(), 2);
        assert_eq!(read_file_bounded(&target, 1024).unwrap(), "zed\nqux\nzed\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_dir_and_grep_skip_noisy_dirs() {
        let dir = std::env::temp_dir().join(format!("ariadne-grep-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("a.txt"), "needle one\n").unwrap();
        fs::write(dir.join("sub/b.txt"), "NEEDLE two\n").unwrap();
        fs::write(dir.join("target/ignored.txt"), "needle skip\n").unwrap();

        let listed = list_dir_entries(&dir, 50).unwrap();
        assert_eq!(listed[0], "sub/");
        assert!(listed.iter().any(|e| e.starts_with("a.txt")));
        assert!(!listed.iter().any(|e| e.starts_with("target")));

        let hits = grep_files_bounded(&dir, "needle", 10, true).unwrap();
        assert_eq!(hits.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_file_matches_lf_against_crlf_and_preserves_crlf() {
        let dir = std::env::temp_dir().join(format!("ariadne-crlf-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("win.txt");
        write_file_atomic(&target, "alpha\r\nbeta\r\ngamma\r\n").unwrap();
        assert_eq!(
            edit_file_exact(&target, "alpha\nbeta", "alpha\nBETA", false).unwrap(),
            1
        );
        assert_eq!(
            read_file_bounded(&target, 1024).unwrap(),
            "alpha\r\nBETA\r\ngamma\r\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_file_fuzzy_matches_indentation_and_rejects_ambiguity() {
        let dir = std::env::temp_dir().join(format!("ariadne-fuzzy-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("indent.rs");
        write_file_atomic(&target, "fn main() {\r\n    let x = 1;\r\n    let y = 2;\r\n}\r\n")
            .unwrap();

        let (count, fuzzy) =
            edit_file_with_fuzzy(&target, "let x = 1;\nlet y = 2;", "let x = 10;\nlet y = 20;", false)
                .unwrap();
        assert_eq!(count, 1);
        assert!(fuzzy);
        assert_eq!(
            read_file_bounded(&target, 1024).unwrap(),
            "fn main() {\r\n    let x = 10;\r\n    let y = 20;\r\n}\r\n"
        );

        let amb = dir.join("amb.rs");
        write_file_atomic(&amb, "  a()\n    b()\n    a()\n      b()\n").unwrap();
        let err = edit_file_with_fuzzy(&amb, "a()\nb()", "x()\ny()", false).unwrap_err();
        assert!(err.contains("fuzzy-matched 2"), "got: {err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_files_matches_globs_and_skips_noisy_dirs() {
        let dir = std::env::temp_dir().join(format!("ariadne-find-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.join("sub/note.txt"), "hi\n").unwrap();
        fs::write(dir.join("target/skip.rs"), "skip\n").unwrap();

        let rs = find_files_bounded(&dir, "*.rs", 10, false).unwrap();
        assert_eq!(rs, vec!["main.rs".to_owned()]);

        let sub = find_files_bounded(&dir, "sub/*.txt", 10, false).unwrap();
        assert_eq!(sub, vec!["sub/note.txt".to_owned()]);

        let ci = find_files_bounded(&dir, "SUB/NOTE.TXT", 10, true).unwrap();
        assert_eq!(ci, vec!["sub/note.txt".to_owned()]);

        let tools = fs_tool_entries();
        let find_tool = tools.iter().find(|t| t.name == "find").expect("find tool");
        let h = find_tool.handler.as_ref().unwrap();
        assert!(h(&json!({"path": "../secret"})).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
