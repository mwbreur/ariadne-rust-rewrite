//! Persistent JSON session storage (`<home>/state/sessions/<id>.json`).
//!
//! Every session additionally carries a stable `dd-...` session key. A persisted
//! keyed index (`<sessions>/session-keys.json`, dd-key -> session id/file) makes
//! lookups by key survive process restarts; id-based paths remain the fallback.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::Message;

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_KEY_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    /// Stable `dd-...` session key. Empty for sessions saved before this feature
    /// existed; `#[serde(default)]` keeps old session files loadable.
    #[serde(default)]
    pub session_key: String,
    pub created_unix: u64,
    pub updated_unix: u64,
    pub model: String,
    pub title: String,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub session_key: String,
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

/// Generate a stable `dd-...` session key: `dd-` followed by 16 lowercase hex
/// characters mixed from wall-clock nanoseconds, the process id, and an atomic
/// sequence. Unique within a process; effectively unique across processes.
pub fn new_session_key() -> String {
    let seq = NEXT_KEY_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut h: u64 = nanos ^ ((std::process::id() as u64) << 32);
    h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= seq.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    format!("dd-{h:016x}")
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
    // Sessions saved before keyed persistence existed (or built without a key) get a
    // stable dd-... key backfilled here, so every persisted session is resolvable by key.
    let mut stored = session.clone();
    if stored.session_key.is_empty() {
        stored.session_key = new_session_key();
    }
    fs::create_dir_all(sessions_dir)
        .map_err(|e| format!("cannot create sessions dir '{}': {e}", sessions_dir.display()))?;
    let target = sessions_dir.join(format!("{}.json", session.id));
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = sessions_dir.join(format!(".{}.tmp-{}-{seq}", session.id, std::process::id()));
    let data = serde_json::to_vec_pretty(&stored)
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
    // Best-effort keyed-index registration so `/resume <dd-key>` survives restarts.
    // A failure here never loses the session file itself.
    if let Err(e) = register_key_entry(
        sessions_dir,
        &stored.session_key,
        &SessionKeyEntry {
            id: stored.id.clone(),
            file: format!("{}.json", stored.id),
            updated_unix: stored.updated_unix,
        },
    ) {
        // Cleartext-logging guard (CodeQL rust/cleartext-logging): never echo the
        // session id/key into logs; the io error already carries the path context.
        eprintln!("warning: session persisted but keyed index not updated: {e}");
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

/// One dd-key -> session mapping row of the persisted keyed index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionKeyEntry {
    pub id: String,
    /// Session file name relative to the sessions dir (e.g. `s-...-.json`).
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub updated_unix: u64,
}

/// Persisted keyed index: dd-key -> [`SessionKeyEntry`]. Stored as
/// `<sessions_dir>/session-keys.json`; unknown JSON fields are ignored so newer
/// versions can extend it without breaking older readers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionKeyIndex {
    #[serde(default)]
    pub entries: BTreeMap<String, SessionKeyEntry>,
}

const KEY_INDEX_FILE: &str = "session-keys.json";

fn key_index_path(sessions_dir: &Path) -> PathBuf {
    sessions_dir.join(KEY_INDEX_FILE)
}

/// Read the keyed index; a missing or unreadable index yields an empty one.
pub fn load_key_index(sessions_dir: &Path) -> SessionKeyIndex {
    let Ok(text) = fs::read_to_string(key_index_path(sessions_dir)) else {
        return SessionKeyIndex::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn register_key_entry(
    sessions_dir: &Path,
    key: &str,
    entry: &SessionKeyEntry,
) -> Result<(), String> {
    if key.contains('/') || key.contains('\\') || key.contains("..") || key.contains('\0') {
        // Never embed the raw key: callers may surface this error (CodeQL
        // rust/cleartext-logging tracks session_key -> Err -> eprintln).
        return Err("invalid session key".to_owned());
    }
    let mut index = load_key_index(sessions_dir);
    index.entries.insert(key.to_owned(), entry.clone());
    let data = serde_json::to_vec_pretty(&index)
        .map_err(|e| format!("cannot serialize key index: {e}"))?;
    let tmp = sessions_dir.join(format!(
        ".{KEY_INDEX_FILE}.tmp-{}-{}",
        std::process::id(),
        NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, &data).map_err(|e| format!("cannot write key index: {e}"))?;
    fs::rename(&tmp, key_index_path(sessions_dir))
        .map_err(|e| format!("cannot commit key index: {e}"))?;
    Ok(())
}

/// Resolve a user-supplied session reference — exact `dd-...` key, unique key
/// prefix, legacy session id, or unique filename prefix — against the persisted
/// keyed index and the local session files. Returns `(canonical key, session)`.
/// Never requires network or in-process state: everything comes from disk, so
/// resolution works identically after a process restart.
pub fn find_session_by_key(sessions_dir: &Path, input: &str) -> Result<(String, Session), String> {
    if input.is_empty() {
        return Err("empty session key".to_owned());
    }
    let index = load_key_index(sessions_dir);

    // 1. Exact key in the persisted index.
    if let Some(entry) = index.entries.get(input) {
        let session = load_session(sessions_dir, &entry.id)?;
        return Ok((canonical_key(&session, input), session));
    }

    // 2. Unique prefix among indexed keys (mirrors upstream resume semantics).
    let pref: Vec<&str> = index
        .entries
        .keys()
        .map(String::as_str)
        .filter(|k| k.starts_with(input))
        .collect();
    if pref.len() == 1 {
        let entry = &index.entries[pref[0]];
        let session = load_session(sessions_dir, &entry.id)?;
        return Ok((canonical_key(&session, pref[0]), session));
    }
    if pref.len() > 1 {
        return Err(ambiguous_key_error(input, &pref));
    }

    // 3. Direct legacy/id file fallback (`<sessions>/<input>.json`).
    if validate_session_id(input).is_ok() && sessions_dir.join(format!("{input}.json")).is_file() {
        let session = load_session(sessions_dir, input)?;
        return Ok((canonical_key(&session, input), session));
    }

    // 4. Filename-prefix scan of local session files.
    let Ok(rd) = fs::read_dir(sessions_dir) else {
        return Err(not_found_error(input));
    };
    let mut hits: Vec<String> = Vec::new();
    for item in rd.flatten() {
        let path = item.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name == KEY_INDEX_FILE {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if stem.starts_with(input) {
            hits.push(stem.to_owned());
        }
    }
    hits.sort();
    if hits.len() == 1 {
        let session = load_session(sessions_dir, &hits[0])?;
        return Ok((canonical_key(&session, &hits[0]), session));
    }
    if hits.len() > 1 {
        return Err(ambiguous_key_error(input, &hits.iter().map(String::as_str).collect::<Vec<_>>()));
    }
    Err(not_found_error(input))
}

fn canonical_key(session: &Session, fallback: &str) -> String {
    if session.session_key.is_empty() {
        fallback.to_owned()
    } else {
        session.session_key.clone()
    }
}

fn ambiguous_key_error(input: &str, candidates: &[&str]) -> String {
    let shown: Vec<&str> = candidates.iter().copied().take(5).collect();
    format!(
        "ambiguous session key '{input}' — matches {} session(s): {}",
        candidates.len(),
        shown.join(", ")
    )
}

fn not_found_error(input: &str) -> String {
    format!("no session found for '{input}' (checked the keyed index and local session files)")
}

/// List saved sessions sorted newest-first by `updated_unix`.
pub fn list_sessions(sessions_dir: &Path) -> Vec<SessionSummary> {
    let Ok(rd) = fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in rd.flatten() {
        let path = item.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name == KEY_INDEX_FILE {
            continue;
        }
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
            session_key: s.session_key,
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
            session_key: String::new(),
            created_unix: 100,
            updated_unix: 100,
            model: "m1".to_owned(),
            title: "first".to_owned(),
            messages: vec![Message::user("hello")],
        };
        let s2 = Session {
            id: "s-200".to_owned(),
            session_key: String::new(),
            created_unix: 200,
            updated_unix: 200,
            model: "m2".to_owned(),
            title: "second".to_owned(),
            messages: vec![Message::user("world"), Message::assistant("hi")],
        };
        save_session(&dir, &s1).unwrap();
        save_session(&dir, &s2).unwrap();

        let loaded = load_session(&dir, "s-200").unwrap();
        // save_session backfills a dd-... key on write (#63 persistence), so the
        // loaded session differs from the in-memory one only by that key.
        assert_ne!(loaded.session_key, String::new());
        assert!(loaded.session_key.starts_with("dd-"));
        let mut expected = s2.clone();
        expected.session_key = loaded.session_key.clone();
        assert_eq!(loaded, expected);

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

    // ---- #63: dd-... session-key-first persistence/resume --------------------

    #[test]
    fn save_by_key_then_reload_by_key_across_simulated_restart() {
        // Phase A ("process 1"): build + save a keyed session into a fresh dir.
        let dir = temp_dir("ddkey");
        let key = new_session_key();
        assert!(key.starts_with("dd-"), "keys carry the dd- prefix");
        let transcript = vec![
            Message::system("sys"),
            Message::user("play chess"),
            Message::assistant("1. e4"),
            Message::user("reply"),
        ];
        let session = Session {
            id: new_session_id(),
            session_key: key.clone(),
            created_unix: 100,
            updated_unix: 200,
            model: "m1".to_owned(),
            title: "chess".to_owned(),
            messages: transcript.clone(),
        };
        save_session(&dir, &session).unwrap();

        // Phase B ("process 2"): nothing is carried in memory — only the dir
        // path survives. The on-disk keyed index is the sole carrier.
        drop(session);
        let (resolved_key, loaded) = find_session_by_key(&dir, &key).unwrap();
        assert_eq!(resolved_key, key);
        assert_eq!(loaded.session_key, key);
        assert_eq!(loaded.messages, transcript, "transcript equality after restart");
        assert_eq!(loaded.title, "chess");

        // Unique-prefix resume also works, exactly like upstream.
        let short = &key[..key.len() - 4];
        let (_, by_prefix) = find_session_by_key(&dir, short).unwrap();
        assert_eq!(by_prefix.messages, transcript);

        // The keyed index file exists and lists the key.
        let index = load_key_index(&dir);
        assert!(index.entries.contains_key(&key));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_session_files_without_keys_still_load_and_list() {
        // Backward-compatible serde: hand-write an old-format session JSON with
        // no session_key field at all.
        let dir = temp_dir("legacy");
        fs::create_dir_all(&dir).unwrap();
        let legacy_json = r#"{
            "id": "s-old-1",
            "created_unix": 5,
            "updated_unix": 6,
            "model": "legacy-model",
            "title": "old run",
            "messages": [{"role": "user", "content": "hi"}]
        }"#;
        fs::write(dir.join("s-old-1.json"), legacy_json).unwrap();

        let loaded = load_session(&dir, "s-old-1").unwrap();
        assert_eq!(loaded.session_key, "", "legacy sessions deserialize with an empty key");
        assert_eq!(loaded.messages.len(), 1);

        // id-based resolution still finds it (fallback path).
        let (canonical, by_id) = find_session_by_key(&dir, "s-old-1").unwrap();
        assert_eq!(canonical, "s-old-1");
        assert_eq!(by_id.id, "s-old-1");

        // list_sessions surfaces the (empty) key without choking.
        let summaries = list_sessions(&dir);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "s-old-1");
        assert_eq!(summaries[0].session_key, "");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_index_tolerates_unknown_fields() {
        let dir = temp_dir("tolerant");
        fs::create_dir_all(&dir).unwrap();
        // A future-version index carrying unknown top-level and entry fields.
        let index_json = r#"{
            "version": 99,
            "future_field": {"anything": [1, 2, 3]},
            "entries": {
                "dd-deadbeefcafe1234": {
                    "id": "s-x",
                    "file": "s-x.json",
                    "updated_unix": 10,
                    "extra_note": "ignore me"
                }
            }
        }"#;
        fs::write(dir.join("session-keys.json"), index_json).unwrap();
        fs::write(
            dir.join("s-x.json"),
            r#"{"id":"s-x","session_key":"dd-deadbeefcafe1234","created_unix":1,"updated_unix":10,"model":"m","title":"t","messages":[{"role":"user","content":"q"}]}"#,
        )
        .unwrap();

        let index = load_key_index(&dir);
        assert_eq!(index.entries.len(), 1);
        let (key, session) = find_session_by_key(&dir, "dd-deadbeefcafe1234").unwrap();
        assert_eq!(key, "dd-deadbeefcafe1234");
        assert_eq!(session.id, "s-x");

        // Corrupt index degrades to empty rather than failing resolution via files.
        fs::write(dir.join("session-keys.json"), "{not json").unwrap();
        let degraded = load_key_index(&dir);
        assert!(degraded.entries.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ambiguous_prefix_is_reported_not_guessed() {
        let dir = temp_dir("ambig");
        let k1 = "dd-aaaaaaaaaaaaaaaa";
        let k2 = "dd-aaaaaaaaaaaaaaab";
        for (i, key) in [k1, k2].iter().enumerate() {
            let session = Session {
                id: format!("s-amb-{i}"),
                session_key: (*key).to_owned(),
                created_unix: 1,
                updated_unix: 1,
                model: "m".to_owned(),
                title: "t".to_owned(),
                messages: vec![Message::user("x")],
            };
            save_session(&dir, &session).unwrap();
        }
        // Exact keys resolve unambiguously even when siblings share prefixes.
        let (_, exact) = find_session_by_key(&dir, k1).unwrap();
        assert_eq!(exact.id, "s-amb-0");
        // The shared prefix matches both sessions: report, never guess.
        let err = find_session_by_key(&dir, &k1[..14]).unwrap_err();
        assert!(err.contains("ambiguous"), "shared prefix must not guess: {err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_key_reports_not_found() {
        let dir = temp_dir("missing");
        fs::create_dir_all(&dir).unwrap();
        let err = find_session_by_key(&dir, "dd-nope").unwrap_err();
        assert!(err.contains("no session found"), "{err}");
        assert!(find_session_by_key(&dir, "").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_session_keys_are_unique_and_dd_prefixed() {
        let a = new_session_key();
        let b = new_session_key();
        assert_ne!(a, b);
        assert!(a.starts_with("dd-"));
        assert!(validate_session_id(&a).is_ok(), "keys are valid session ids/filenames");
    }
}
