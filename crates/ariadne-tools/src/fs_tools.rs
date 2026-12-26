//! Cross-platform bounded file tools (`fs_read`, `fs_write`).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::ToolEntry;

pub const DEFAULT_READ_CAP_BYTES: usize = 256 * 1024;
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
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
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

    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed placing '{}': {e}", path.display()));
    }
    Ok(())
}

pub fn fs_tool_entries() -> Vec<ToolEntry> {
    vec![
        ToolEntry {
            name: "read_file".to_owned(),
            toolset: "fs".to_owned(),
            description: "Read a UTF-8 text file (size-capped, binary files refused)".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path (absolute or relative to the working directory)"}
                },
                "required": ["path"]
            }),
            handler: Some(Arc::new(|args: &Value| {
                let raw = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing string 'path'".to_owned())?;
                validate_path_text(raw)?;
                let content = read_file_bounded(Path::new(raw), DEFAULT_READ_CAP_BYTES)?;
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
}
