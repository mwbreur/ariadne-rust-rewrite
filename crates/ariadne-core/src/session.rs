//! Persistent JSON session storage (`<home>/state/sessions/<id>.json`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::Message;

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub created_unix: u64,
    pub updated_unix: u64,
    pub model: String,
    pub title: String,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub updated_unix: u64,
    pub model: String,
    pub title: String,
    pub message_count: usize,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn new_session_id() -> String {
    let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("s-{}-{}-{seq}", now_unix(), std::process::id())
}

/// Reject empty IDs, traversal, separators, and NUL bytes.
pub fn validate_session_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('\0')
    {
        return Err(format!("invalid session id '{id}'"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("invalid characters in session id '{id}'"));
    }
    Ok(())
}

/// Derive a short single-line title from the first user message.
pub fn derive_title(messages: &[Message]) -> String {
    let raw = messages
        .iter()
        .find(|m| m.role == "user")
        .map(|m| m.content.as_str())
        .unwrap_or("Untitled session");
    // Skip any prepended <memory-context>...</memory-context> block.
    let body = if let Some(after) = raw.find("</memory-context>") {
        raw[after + "</memory-context>".len()..].trim()
    } else {
        raw.trim()
    };
    let line = body.lines().next().unwrap_or("Untitled session").trim();
    let mut out = String::new();
    for (i, ch) in line.chars().enumerate() {
        if i >= 60 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "Untitled session".to_owned()
    } else {
        out
    }
}

/// Atomically persist a session JSON file into `sessions_dir`.
pub fn save_session(sessions_dir: &Path, session: &Session) -> Result<PathBuf, String> {
    validate_session_id(&session.id)?;
    fs::create_dir_all(sessions_dir)
        .map_err(|e| format!("cannot create sessions dir '{}': {e}", sessions_dir.display()))?;
    let target = sessions_dir.join(format!("{}.json", session.id));
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = sessions_dir.join(format!(".{}.tmp-{}-{seq}", session.id, std::process::id()));
    let data = serde_json::to_vec_pretty(session)
        .map_err(|e| format!("cannot serialize session '{}': {e}", session.id))?;

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write session '{}': {e}", session.id));
    }
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot commit session '{}': {e}", session.id));
    }
    Ok(target)
}

pub fn load_session(sessions_dir: &Path, id: &str) -> Result<Session, String> {
    validate_session_id(id)?;
    let path = sessions_dir.join(format!("{id}.json"));
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("cannot load session '{id}': {e}"))?;
    serde_json::from_str(&text)
        .map_err(|e| format!("corrupt session '{id}': {e}"))
}

/// List saved sessions sorted newest-first by `updated_unix`.
pub fn list_sessions(sessions_dir: &Path) -> Vec<SessionSummary> {
    let Ok(rd) = fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in rd.flatten() {
        let path = item.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(s) = serde_json::from_str::<Session>(&text) else {
            continue;
        };
        out.push(SessionSummary {
            id: s.id,
            updated_unix: s.updated_unix,
            model: s.model,
            title: s.title,
            message_count: s.messages.len(),
        });
    }
    out.sort_by(|a, b| b.updated_unix.cmp(&a.updated_unix).then_with(|| b.id.cmp(&a.id)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(1);
        let d = std::env::temp_dir().join(format!(
            "ariadne-session-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn roundtrip_save_load_and_list_newest_first() {
        let dir = temp_dir("rt");
        let s1 = Session {
            id: "s-100".to_owned(),
            created_unix: 100,
            updated_unix: 100,
            model: "m1".to_owned(),
            title: "first".to_owned(),
            messages: vec![Message::user("hello")],
        };
        let s2 = Session {
            id: "s-200".to_owned(),
            created_unix: 200,
            updated_unix: 200,
            model: "m2".to_owned(),
            title: "second".to_owned(),
            messages: vec![Message::user("world"), Message::assistant("hi")],
        };
        save_session(&dir, &s1).unwrap();
        save_session(&dir, &s2).unwrap();

        let loaded = load_session(&dir, "s-200").unwrap();
        assert_eq!(loaded, s2);

        let list = list_sessions(&dir);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "s-200");
        assert_eq!(list[0].message_count, 2);
        assert_eq!(list[1].id, "s-100");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_session_ids() {
        assert!(validate_session_id("../evil").is_err());
        assert!(validate_session_id("a/b").is_err());
        assert!(validate_session_id("a\\b").is_err());
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id("bad\0id").is_err());
        assert!(validate_session_id("s-123_abc").is_ok());
    }

    #[test]
    fn derive_title_skips_memory_context_block() {
        let msgs = vec![Message::user(
            "<memory-context>\nfact: ports\n</memory-context>\n\nExplain the repo",
        )];
        assert_eq!(derive_title(&msgs), "Explain the repo");
    }
}
