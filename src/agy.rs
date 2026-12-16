use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use memchr::memmem;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use crate::transcript::{Item, Parsed, Role, parse_timestamp, strip_reminders, strip_tag_blocks};

pub const AGENT: &str = "antigravity";

const WANTED_TYPES: [&[u8]; 2] = [br#""USER_INPUT""#, br#""PLANNER_RESPONSE""#];
const USER_REQ_OPEN: &str = "<USER_REQUEST>";
const USER_REQ_CLOSE: &str = "</USER_REQUEST>";
const META_TAGS: [(&str, &str); 2] = [
    ("<ADDITIONAL_METADATA>", "</ADDITIONAL_METADATA>"),
    ("<USER_SETTINGS_CHANGE>", "</USER_SETTINGS_CHANGE>"),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SummaryMeta {
    pub title: Option<String>,
    pub workspace: Option<String>,
    pub is_child: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Summaries {
    Missing,
    Loaded(HashMap<String, SummaryMeta>),
    Unreadable,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Raw {
    #[serde(rename = "type")]
    kind: String,
    source: String,
    created_at: Option<String>,
    content: Option<String>,
}

fn wanted(line: &[u8]) -> bool {
    WANTED_TYPES.iter().any(|needle| memmem::find(line, needle).is_some())
}

/// Parses one line of an Antigravity CLI `transcript.jsonl`; follows `transcript::parse_line`.
pub fn parse_line(line: &[u8]) -> Option<Parsed> {
    if !wanted(line) {
        return None;
    }
    let text = String::from_utf8_lossy(line);
    let raw: Raw = serde_json::from_str(&text).ok()?;
    let item = match raw.kind.as_str() {
        "USER_INPUT" if raw.source == "USER_EXPLICIT" => raw.content.as_deref().and_then(|c| {
            let cleaned = clean_prompt(c);
            (!cleaned.is_empty()).then_some(Item::Message { role: Role::User, text: cleaned })
        }),
        "PLANNER_RESPONSE" => raw
            .content
            .as_deref()
            .and_then(non_empty_trimmed)
            .map(|text| Item::Message { role: Role::Assistant, text }),
        _ => None,
    };
    Some(Parsed {
        item,
        ts: raw.created_at.as_deref().and_then(parse_timestamp),
        ..Default::default()
    })
}

/// Extracts the typed prompt from an Antigravity `USER_INPUT` envelope, dropping injected metadata
/// blocks so snippets and FTS terms match what the user wrote.
fn clean_prompt(raw: &str) -> String {
    let body: Cow<'_, str> = if let Some(inner) = extract_between(raw, USER_REQ_OPEN, USER_REQ_CLOSE) {
        Cow::Borrowed(inner)
    } else {
        let mut s = Cow::Borrowed(raw);
        for (open, close) in META_TAGS {
            if let Cow::Owned(next) = strip_tag_blocks(&s, open, close) {
                s = Cow::Owned(next);
            }
        }
        s
    };
    strip_reminders(&body).trim().to_string()
}

fn extract_between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)?;
    Some(&text[start..start + end])
}

/// Loads conversation titles, workspace paths, and parent/child relationships from Antigravity's
/// local SQLite database. Returns `Summaries::Unreadable` if the database exists but is locked,
/// corrupt, or unreadable so callers keep existing threads without failing open on subagents.
pub fn load_summaries(agy_root: &Path) -> Summaries {
    let db_path = agy_root.join("conversation_summaries.db");
    match fs::metadata(&db_path) {
        Ok(m) if m.is_file() => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Summaries::Missing,
        _ => return Summaries::Unreadable,
    }
    let err = match open_readonly(&db_path).and_then(|conn| query_summaries(&conn)) {
        Ok(map) => return Summaries::Loaded(map),
        Err(e) => e,
    };
    // SQLite defers WAL/-shm access until `prepare()`, so a WAL DB in a read-only dir without
    // `-shm` fails at query time; only retry with `immutable=1` for read-only/cantopen errors
    // when no uncheckpointed `-wal` file is present (never on a busy lock, where `immutable=1`
    // would bypass locking and miss uncheckpointed subagent rows).
    if can_retry_immutable(&err, &db_path)
        && let Ok(map) = open_immutable(&db_path).and_then(|conn| query_summaries(&conn))
    {
        return Summaries::Loaded(map);
    }
    Summaries::Unreadable
}

fn can_retry_immutable(err: &rusqlite::Error, db_path: &Path) -> bool {
    let readonly_shm = matches!(
        err,
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(
                f.code,
                rusqlite::ErrorCode::CannotOpen
                    | rusqlite::ErrorCode::ReadOnly
                    | rusqlite::ErrorCode::SystemIoFailure
            )
    );
    if !readonly_shm {
        return false;
    }
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    fs::metadata(&wal).map_or(true, |m| m.len() == 0)
}

fn query_summaries(conn: &Connection) -> rusqlite::Result<HashMap<String, SummaryMeta>> {
    let _ = conn.busy_timeout(Duration::from_millis(200));
    let mut stmt = conn.prepare(
        "select conversation_id, coalesce(title, ''), coalesce(workspace_uris, ''),
                coalesce(parent_conversation_id, ''), coalesce(nesting_depth, 0)
         from conversation_summaries",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, title, workspace_uris, parent_id, depth) = row?;
        let title = non_empty_trimmed(&title);
        let workspace = first_workspace_path(&workspace_uris);
        let is_child = !parent_id.trim().is_empty() || depth > 0;
        out.insert(id, SummaryMeta { title, workspace, is_child });
    }
    Ok(out)
}

fn open_readonly(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(path, flags)
}

fn open_immutable(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Some(s) = path.to_str() else {
        return Err(rusqlite::Error::InvalidPath(path.to_path_buf()));
    };
    let uri = format!("file:{}?mode=ro&immutable=1", encode_sqlite_uri_path(s));
    Connection::open_with_flags(uri, flags)
}

fn encode_sqlite_uri_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out
}

/// Reads the top-level user-edited or synced `title:"..."` from `annotations/<session_id>.pbtxt`, if present.
pub fn annotation_title(agy_root: &Path, session_id: &str) -> Option<String> {
    let text = fs::read_to_string(agy_root.join("annotations").join(format!("{session_id}.pbtxt"))).ok()?;
    parse_pbtxt_title(&text)
}

/// Walks protobuf text tokens at brace depth 0, skipping `#` comments, quoted strings, and nested
/// `{ ... }` messages so only a top-level `title:` string field matches.
fn parse_pbtxt_title(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => i = skip_ws_and_comments(bytes, i),
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                let (_, consumed) = parse_pbtxt_string(&text[i..], quote)?;
                i += consumed;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if depth == 0 && &text[start..i] == "title" {
                    let mut c = skip_ws_and_comments(bytes, i);
                    if c < bytes.len() && bytes[c] == b':' {
                        c = skip_ws_and_comments(bytes, c + 1);
                        if c < bytes.len() && (bytes[c] == b'"' || bytes[c] == b'\'') {
                            let quote = bytes[c];
                            let (val, consumed) = parse_pbtxt_string(&text[c + 1..], quote)?;
                            i = c + 1 + consumed;
                            if let Some(title) = non_empty_trimmed(&val) {
                                return Some(title);
                            }
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else {
            return i;
        }
    }
}

/// Decodes a protobuf text string literal (including `\NNN` octal and `\xHH` hex UTF-8 byte
/// escapes) and returns the decoded string plus bytes consumed through the closing quote.
fn parse_pbtxt_string(rest: &str, quote: u8) -> Option<(String, usize)> {
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == quote {
            return Some((String::from_utf8_lossy(&out).into_owned(), i + 1));
        }
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 1;
                }
                b't' => {
                    out.push(b'\t');
                    i += 1;
                }
                b'0'..=b'7' => {
                    let mut val = (esc - b'0') as u32;
                    i += 1;
                    for _ in 0..2 {
                        if let Some(&d @ b'0'..=b'7') = bytes.get(i) {
                            val = (val << 3) | (d - b'0') as u32;
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    out.push(val as u8);
                }
                b'x' | b'X' => {
                    i += 1;
                    let h1 = hex_val(*bytes.get(i)?)?;
                    i += 1;
                    let byte = if let Some(h2) = bytes.get(i).and_then(|&c| hex_val(c)) {
                        i += 1;
                        (h1 << 4) | h2
                    } else {
                        h1
                    };
                    out.push(byte);
                }
                other => {
                    out.push(other);
                    i += 1;
                }
            }
        } else {
            out.push(b);
            i += 1;
        }
    }
    None
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Parses `workspace_uris` (JSON array of `file://` URIs) and returns the first local absolute path.
fn first_workspace_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let uris: Vec<String> = serde_json::from_str(trimmed).ok()?;
    for uri in uris {
        if let Some(path) = file_uri_to_path(&uri) {
            return Some(path);
        }
    }
    None
}

fn file_uri_to_path(uri: &str) -> Option<String> {
    let raw = uri
        .strip_prefix("file://localhost")
        .or_else(|| uri.strip_prefix("file://"))?;
    let raw = raw.split(['?', '#']).next().unwrap_or(raw);
    if !raw.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(raw)?;
    let trimmed = decoded.trim_end_matches('/');
    Some(if trimmed.is_empty() { "/".to_string() } else { trimmed.to_string() })
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1]);
            let lo = hex_val(bytes[i + 2]);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn cleans_user_request_envelope_and_metadata_blocks() {
        let wrapped = "<USER_REQUEST>\nfix the search\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime: now\n</ADDITIONAL_METADATA>";
        assert_eq!(clean_prompt(wrapped), "fix the search");

        let bare = "plain prompt\n<ADDITIONAL_METADATA>\nx\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\ny\n</USER_SETTINGS_CHANGE>";
        assert_eq!(clean_prompt(bare), "plain prompt");

        let reminded = "<USER_REQUEST>\n<system-reminder>injected</system-reminder>real ask\n</USER_REQUEST>";
        assert_eq!(clean_prompt(reminded), "real ask");

        let unclosed = "before meta<ADDITIONAL_METADATA>\nnever closed";
        assert_eq!(clean_prompt(unclosed), "before meta");
    }

    #[test]
    fn parses_user_and_planner_lines_and_skips_generic() {
        let user = br#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-16T02:20:44Z","content":"<USER_REQUEST>\nhello world\n</USER_REQUEST>"}"#;
        let p = parse_line(user).unwrap();
        assert_eq!(p.item, Some(Item::Message { role: Role::User, text: "hello world".into() }));
        assert!(p.ts.is_some());

        let implicit = br#"{"step_index":0,"source":"SYSTEM","type":"USER_INPUT","content":"auto"}"#;
        assert_eq!(parse_line(implicit).unwrap().item, None);

        let meta_only = br#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"}"#;
        assert_eq!(parse_line(meta_only).unwrap().item, None);

        let reply = br#"{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-16T02:21:00Z","thinking":"secret","content":"all set"}"#;
        assert_eq!(
            parse_line(reply).unwrap().item,
            Some(Item::Message { role: Role::Assistant, text: "all set".into() })
        );

        let blank_reply = br#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","content":"   \n\t  "}"#;
        assert_eq!(parse_line(blank_reply).unwrap().item, None);

        let tool_only = br#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","thinking":"hmm","tool_calls":[{"name":"read_file"}]}"#;
        assert_eq!(parse_line(tool_only).unwrap().item, None);

        let generic = br#"{"step_index":2,"source":"MODEL","type":"GENERIC","content":"command output"}"#;
        assert!(parse_line(generic).is_none());

        assert!(parse_line(br#"{"type":"USER_INPUT", not json"#).is_none());
    }

    #[test]
    fn parses_file_workspace_uris_with_percent_encoding() {
        assert_eq!(
            first_workspace_path(r#"["file:///Users/Demo/My%20Project/"]"#).as_deref(),
            Some("/Users/Demo/My Project")
        );
        assert_eq!(
            first_workspace_path(r#"["file://localhost/Users/Demo/app?x=1#top"]"#).as_deref(),
            Some("/Users/Demo/app")
        );
        assert_eq!(first_workspace_path(r#"["file:///Users/Demo/app#section"]"#).as_deref(), Some("/Users/Demo/app"));
        assert_eq!(
            first_workspace_path(r#"["https://example.com/a","file:///Users/Demo/%61%4F%ZZ"]"#).as_deref(),
            Some("/Users/Demo/aO%ZZ")
        );
        assert_eq!(first_workspace_path(r#"["file://%2Fetc%2Fpasswd"]"#), None);
        assert_eq!(first_workspace_path(r#"["file://relative/path"]"#), None);
        assert_eq!(first_workspace_path(r#"["file:///Users/Demo/%FF"]"#), None);
        assert_eq!(first_workspace_path(r#"["file:///"]"#).as_deref(), Some("/"));
        assert_eq!(first_workspace_path(""), None);
        assert_eq!(first_workspace_path("[]"), None);
        assert_eq!(first_workspace_path("{not json"), None);
    }

    #[test]
    fn parses_pbtxt_title_with_escapes_comments_and_nested_blocks() {
        let raw = r#"
            # title:"commented out"
            nested { title:"inner" }
            note:"title:\"inside string\""
            title:""
            title : # spaced comment
              'Fix \'quote\' \342\200\224 \X41\x7\7\r\n\t\\slash'
            last_user_view_time:{seconds:123}
        "#;
        assert_eq!(parse_pbtxt_title(raw).as_deref(), Some("Fix 'quote' \u{2014} A\x07\x07\r\n\t\\slash"));
        assert_eq!(parse_pbtxt_title(r#"subtitle:"nope" title:"Real Title""#).as_deref(), Some("Real Title"));
        assert_eq!(parse_pbtxt_title(r#"title:"""#), None);
        assert_eq!(parse_pbtxt_title(r#"title:"unclosed"#), None);
        assert_eq!(parse_pbtxt_title(r#"title:"bad \xZZ""#), None);
        assert_eq!(parse_pbtxt_title(r#"title:"trailing \"#), None);
    }

    #[test]
    fn load_summaries_handles_missing_corrupt_locked_nulls_and_readonly_wal() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_summaries(dir.path()), Summaries::Missing);

        let db_path = dir.path().join("conversation_summaries.db");
        fs::write(&db_path, b"not a sqlite file").unwrap();
        assert_eq!(load_summaries(dir.path()), Summaries::Unreadable);
        fs::remove_file(&db_path).unwrap();

        // Row-decoding failure (NULL conversation_id) and exclusive lock both return Unreadable.
        let bad_dir = dir.path().join("bad-row");
        fs::create_dir_all(&bad_dir).unwrap();
        let bad_db = bad_dir.join("conversation_summaries.db");
        {
            let conn = Connection::open(&bad_db).unwrap();
            conn.execute_batch(
                "create table conversation_summaries (
                    conversation_id text, title text, workspace_uris text,
                    parent_conversation_id text, nesting_depth integer
                );
                insert into conversation_summaries values (null, 'x', '', '', 0);",
            )
            .unwrap();
        }
        assert_eq!(load_summaries(&bad_dir), Summaries::Unreadable);

        let lock_dir = dir.path().join("locked");
        fs::create_dir_all(&lock_dir).unwrap();
        let lock_db = lock_dir.join("conversation_summaries.db");
        let holder = Connection::open(&lock_db).unwrap();
        holder
            .execute_batch(
                "create table conversation_summaries (
                    conversation_id text primary key, title text, workspace_uris text,
                    parent_conversation_id text, nesting_depth integer
                );
                begin exclusive;",
            )
            .unwrap();
        assert_eq!(load_summaries(&lock_dir), Summaries::Unreadable);
        drop(holder);

        // WAL DB with nullable columns in a read-only directory (no `-shm`, no `-wal`) loads via immutable=1.
        let ro_dir = dir.path().join("ro#?%dir");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_db = ro_dir.join("conversation_summaries.db");
        {
            let conn = Connection::open(&ro_db).unwrap();
            conn.pragma_update(None, "journal_mode", "wal").unwrap();
            conn.execute_batch(
                "create table conversation_summaries (
                    conversation_id text primary key,
                    title text,
                    workspace_uris text,
                    parent_conversation_id text,
                    nesting_depth integer
                );
                insert into conversation_summaries values ('t1', 'Title One', null, null, null);
                insert into conversation_summaries values ('c1', null, null, 't1', null);",
            )
            .unwrap();
        }
        let _ = fs::remove_file(ro_dir.join("conversation_summaries.db-shm"));
        let _ = fs::remove_file(ro_dir.join("conversation_summaries.db-wal"));
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let loaded = load_summaries(&ro_dir);
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
        match loaded {
            Summaries::Loaded(map) => {
                assert_eq!(map["t1"].title.as_deref(), Some("Title One"));
                assert!(!map["t1"].is_child);
                assert!(map["c1"].is_child);
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
    }
}
