use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use memchr::memmem;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use crate::transcript::{Item, Parsed, Role, parse_timestamp, strip_reminders};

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

/// Parses one line of an Antigravity CLI `transcript.jsonl`.
/// `None` means the line is not wanted or not valid JSON.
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
        "PLANNER_RESPONSE" => raw.content.as_deref().and_then(|c| {
            let text = c.trim();
            (!text.is_empty()).then(|| Item::Message { role: Role::Assistant, text: text.to_string() })
        }),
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
pub fn clean_prompt(raw: &str) -> String {
    let body = if let Some(inner) = extract_between(raw, USER_REQ_OPEN, USER_REQ_CLOSE) {
        inner.to_string()
    } else {
        let mut s = raw.to_string();
        for (open, close) in META_TAGS {
            s = strip_tag_blocks(&s, open, close);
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

fn strip_tag_blocks(text: &str, open: &str, close: &str) -> String {
    if !text.contains(open) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        match rest[start + open.len()..].find(close) {
            Some(end) => rest = &rest[start + open.len() + end + close.len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Loads conversation titles, workspace paths, and parent/child relationships from Antigravity's
/// local SQLite database. Returns an empty map if the database is absent or temporarily unreadable,
/// so indexing still proceeds from the transcripts on disk.
pub fn load_summaries(agy_root: &Path) -> HashMap<String, SummaryMeta> {
    let db_path = agy_root.join("conversation_summaries.db");
    let Some(conn) = open_readonly(&db_path) else {
        return HashMap::new();
    };
    let _ = conn.busy_timeout(Duration::from_millis(200));
    let Ok(mut stmt) = conn.prepare(
        "select conversation_id, title, workspace_uris, parent_conversation_id, nesting_depth
         from conversation_summaries",
    ) else {
        return HashMap::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
        ))
    }) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for row in rows.flatten() {
        let (id, title, workspace_uris, parent_id, depth) = row;
        let title = non_empty_trimmed(&title);
        let workspace = first_workspace_path(&workspace_uris);
        let is_child = !parent_id.trim().is_empty() || depth > 0;
        out.insert(id, SummaryMeta { title, workspace, is_child });
    }
    out
}

/// Opens SQLite read-only without creating files or touching WAL headers; falls back to
/// `immutable=1` when a WAL database has no active `-shm` file.
fn open_readonly(path: &Path) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Ok(conn) = Connection::open_with_flags(path, flags) {
        return Some(conn);
    }
    let uri = format!("file:{}?mode=ro&immutable=1", encode_sqlite_uri_path(path.to_str()?));
    Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI).ok()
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

/// Reads the user-edited or synced `title:"..."` from `annotations/<session_id>.pbtxt`, if present.
pub fn annotation_title(agy_root: &Path, session_id: &str) -> Option<String> {
    let text = fs::read_to_string(agy_root.join("annotations").join(format!("{session_id}.pbtxt"))).ok()?;
    parse_pbtxt_title(&text)
}

fn parse_pbtxt_title(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(pos) = text[i..].find("title") else {
            return None;
        };
        let key_start = i + pos;
        let before_ok = key_start == 0 || !bytes[key_start - 1].is_ascii_alphanumeric() && bytes[key_start - 1] != b'_';
        let mut cursor = key_start + "title".len();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if before_ok && cursor < bytes.len() && bytes[cursor] == b':' {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'"' {
                return parse_pbtxt_string(&text[cursor + 1..]).and_then(|s| non_empty_trimmed(&s));
            }
        }
        i = key_start + "title".len();
    }
    None
}

fn parse_pbtxt_string(rest: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

fn non_empty_trimmed(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Parses `workspace_uris` (JSON array of `file://` URIs) and returns the first local absolute path.
pub fn first_workspace_path(raw: &str) -> Option<String> {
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
    let decoded = percent_decode(raw)?;
    (decoded.starts_with('/') && decoded.len() > 1 || decoded == "/").then_some(decoded)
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
    use super::*;

    #[test]
    fn cleans_user_request_envelope_and_metadata_blocks() {
        let wrapped = "<USER_REQUEST>\nfix the search\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime: now\n</ADDITIONAL_METADATA>";
        assert_eq!(clean_prompt(wrapped), "fix the search");

        let bare = "plain prompt\n<ADDITIONAL_METADATA>\nx\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\ny\n</USER_SETTINGS_CHANGE>";
        assert_eq!(clean_prompt(bare), "plain prompt");
    }

    #[test]
    fn parses_user_and_planner_lines_and_skips_generic() {
        let user = br#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-16T02:20:44Z","content":"<USER_REQUEST>\nhello world\n</USER_REQUEST>"}"#;
        let p = parse_line(user).unwrap();
        assert_eq!(p.item, Some(Item::Message { role: Role::User, text: "hello world".into() }));
        assert!(p.ts.is_some());

        let implicit = br#"{"step_index":0,"source":"SYSTEM","type":"USER_INPUT","content":"auto"}"#;
        assert_eq!(parse_line(implicit).unwrap().item, None);

        let reply = br#"{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-16T02:21:00Z","thinking":"secret","content":"all set"}"#;
        assert_eq!(
            parse_line(reply).unwrap().item,
            Some(Item::Message { role: Role::Assistant, text: "all set".into() })
        );

        let tool_only = br#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","thinking":"hmm","tool_calls":[{"name":"read_file"}]}"#;
        assert_eq!(parse_line(tool_only).unwrap().item, None);

        let generic = br#"{"step_index":2,"source":"MODEL","type":"GENERIC","content":"command output"}"#;
        assert!(parse_line(generic).is_none());
    }

    #[test]
    fn parses_file_workspace_uris_with_percent_encoding() {
        assert_eq!(first_workspace_path(r#"["file:///Users/Demo/My%20Project"]"#).as_deref(), Some("/Users/Demo/My Project"));
        assert_eq!(first_workspace_path(r#"["file://localhost/Users/Demo/app"]"#).as_deref(), Some("/Users/Demo/app"));
        assert_eq!(first_workspace_path(""), None);
        assert_eq!(first_workspace_path("[]"), None);
    }

    #[test]
    fn parses_pbtxt_title_with_escapes() {
        let raw = r#"title:"Fix \"quote\" & \\slash"  last_user_view_time:{seconds:123}"#;
        assert_eq!(parse_pbtxt_title(raw).as_deref(), Some(r#"Fix "quote" & \slash"#));
        assert_eq!(parse_pbtxt_title(r#"subtitle:"nope" title:"Real Title""#).as_deref(), Some("Real Title"));
        assert_eq!(parse_pbtxt_title(r#"title:"""#), None);
    }
}
