mod common;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Fx, NOW};
use rusqlite::Connection;
use serde_json::{Value, json};
use thread_search::folder::RealDirs;
use thread_search::update::{Sources, update_sources};

struct AgyFx {
    fx: Fx,
    agy_root: PathBuf,
}

impl AgyFx {
    fn new() -> Self {
        let fx = Fx::new();
        let agy_root = fx.work.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_root.join("brain")).unwrap();
        fs::create_dir_all(agy_root.join("annotations")).unwrap();
        let db = Connection::open(agy_root.join("conversation_summaries.db")).unwrap();
        db.execute_batch(
            "create table conversation_summaries (
                conversation_id text primary key,
                title text not null default '',
                workspace_uris text not null default '',
                parent_conversation_id text not null default '',
                nesting_depth integer not null default 0
            );",
        )
        .unwrap();
        Self { fx, agy_root }
    }

    fn summary(&self, id: &str, title: &str, workspace_uris: &str, parent: &str, depth: i64) {
        let db = Connection::open(self.agy_root.join("conversation_summaries.db")).unwrap();
        db.execute(
            "insert into conversation_summaries(conversation_id, title, workspace_uris, parent_conversation_id, nesting_depth)
             values(?1, ?2, ?3, ?4, ?5)
             on conflict(conversation_id) do update set
               title = excluded.title,
               workspace_uris = excluded.workspace_uris,
               parent_conversation_id = excluded.parent_conversation_id,
               nesting_depth = excluded.nesting_depth",
            rusqlite::params![id, title, workspace_uris, parent, depth],
        )
        .unwrap();
    }

    fn annotation(&self, id: &str, title: &str) {
        let path = self.agy_root.join("annotations").join(format!("{id}.pbtxt"));
        fs::write(path, format!("title:\"{title}\"\n")).unwrap();
    }

    fn transcript_path(&self, id: &str) -> PathBuf {
        self.agy_root.join("brain").join(id).join(".system_generated/logs/transcript.jsonl")
    }

    fn append_lines(&self, id: &str, lines: &[Value]) -> PathBuf {
        let path = self.transcript_path(id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = OpenOptions::new().create(true).append(true).open(&path).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        path
    }

    fn update(&self) -> thread_search::update::UpdateReport {
        let sources = Sources { claude: &self.fx.root, agy: Some(&self.agy_root) };
        update_sources(&sources, &self.fx.index, &self.fx.work, &RealDirs, NOW).unwrap()
    }

    fn cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_threads"))
            .env("THREADS_ROOT", &self.fx.root)
            .env("THREADS_AGY_ROOT", &self.agy_root)
            .env("THREADS_INDEX", &self.fx.index)
            .env("HOME", &self.fx.work)
            .args(args)
            .output()
            .unwrap()
    }
}

fn user_line(text: &str, ts: &str) -> Value {
    json!({
        "step_index": 0,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "created_at": ts,
        "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal\n</ADDITIONAL_METADATA>")
    })
}

fn assistant_line(text: &str, ts: &str) -> Value {
    json!({
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "created_at": ts,
        "thinking": "internal thoughts must not be indexed",
        "content": text,
    })
}

fn generic_line(text: &str, ts: &str) -> Value {
    json!({
        "step_index": 2,
        "source": "MODEL",
        "type": "GENERIC",
        "created_at": ts,
        "content": text,
    })
}

fn workspace_uri(dir: &Path) -> String {
    json!([format!("file://{}", dir.to_str().unwrap().replace(' ', "%20"))]).to_string()
}

#[test]
fn indexes_agy_threads_alongside_claude_and_skips_subagents() {
    let afx = AgyFx::new();
    let app_dir = afx.fx.work.join("my app");
    fs::create_dir_all(&app_dir).unwrap();

    // One Claude thread and one top-level Antigravity thread, plus an Antigravity child subagent.
    afx.fx.thread("widgets", "claude-1").user("shared keyword alpha").assistant("claude ok").write();

    let agy_id = "7c997f08-ecd2-43bb-be6b-f10b8828b5be";
    afx.summary(agy_id, "Search Agy Threads", &workspace_uri(&app_dir), "", 0);
    afx.append_lines(
        agy_id,
        &[
            user_line("shared keyword alpha for DEMO-42", "2026-12-16T02:20:44Z"),
            generic_line("noisy tool output zzzunique", "2026-12-16T02:20:45Z"),
            assistant_line("indexed reply from antigravity", "2026-12-16T02:21:00Z"),
        ],
    );

    let child_id = "de3e0554-9791-47e3-bcf2-054f334f010f";
    afx.summary(child_id, "", &workspace_uri(&app_dir), agy_id, 1);
    afx.append_lines(child_id, &[user_line("subagent secret phrase", "2026-12-16T02:21:05Z")]);

    // Auxiliary brain directory without a transcript is ignored.
    fs::create_dir_all(afx.agy_root.join("brain/tempmediaStorage")).unwrap();

    let report = afx.update();
    assert_eq!(report.scanned, 2);
    assert_eq!(report.appended, 2);

    let res = afx.fx.search(&["alpha"]);
    assert_eq!(res.results.len(), 2);
    let agy_hit = res.results.iter().find(|h| h.session_id == agy_id).unwrap();
    assert_eq!(agy_hit.agent, "antigravity");
    assert_eq!(agy_hit.title, "Search Agy Threads");
    assert_eq!(agy_hit.folder, app_dir.to_str().unwrap());
    assert!(!agy_hit.folder_gone);
    assert_eq!(agy_hit.folder_name, "my app");
    assert_eq!(agy_hit.keys, vec!["DEMO-42"]);
    assert_eq!(agy_hit.prompts, 1);

    // Thinking, tool output, and subagents are never indexed.
    assert!(afx.fx.search(&["internal", "thoughts"]).results.is_empty());
    assert!(afx.fx.search(&["zzzunique"]).results.is_empty());
    assert!(afx.fx.search(&["subagent", "secret"]).results.is_empty());
}

#[test]
fn missing_workspace_uri_falls_back_to_home() {
    let afx = AgyFx::new();
    let agy_id = "42612b90-6355-4e7c-913a-3859b6fd0f44";
    afx.summary(agy_id, "Home Fallback Thread", "", "", 0);
    afx.append_lines(agy_id, &[user_line("fallback tilde check", "2026-12-16T02:20:44Z")]);

    afx.update();
    let res = afx.fx.search(&["tilde"]);
    assert_eq!(res.results.len(), 1);
    let hit = &res.results[0];
    assert_eq!(hit.agent, "antigravity");
    assert_eq!(hit.folder, afx.fx.work.to_str().unwrap());
    assert!(!hit.folder_gone);
}

#[test]
fn title_updates_sync_without_transcript_change_and_appends_stay_incremental() {
    let afx = AgyFx::new();
    let agy_id = "bef6c269-2244-40de-b47b-191de4328341";
    afx.summary(agy_id, "Original Agy Title", "", "", 0);
    afx.append_lines(agy_id, &[user_line("initial prompt", "2026-12-16T02:20:44Z")]);
    afx.update();
    assert_eq!(afx.fx.search(&["original"]).results.len(), 1);

    // Rename via annotation file without modifying transcript.jsonl.
    afx.annotation(agy_id, "Renamed Push Option");
    let report = afx.update();
    assert_eq!(report.unchanged, 1);
    assert_eq!(report.reindexed, 0);
    let renamed = afx.fx.search(&["renamed"]);
    assert_eq!(renamed.results.len(), 1);
    assert_eq!(renamed.results[0].title, "Renamed Push Option");

    // Append a new turn to the same transcript.
    afx.append_lines(agy_id, &[user_line("second turn payload", "2026-12-16T02:25:00Z")]);
    let report = afx.update();
    assert_eq!(report.appended, 1);
    assert_eq!(report.reindexed, 0);
    assert_eq!(afx.fx.search(&["payload"]).results[0].prompts, 2);
}

#[test]
fn cli_outputs_antigravity_agent_and_agy_resume_line() {
    let afx = AgyFx::new();
    let agy_id = "04013efc-7337-4661-8db1-1092d6cd0a22";
    afx.summary(agy_id, "Send Keybind", &workspace_uri(&afx.fx.work), "", 0);
    afx.append_lines(agy_id, &[user_line("remap send keybind", "2026-12-16T02:20:44Z")]);

    let upd = afx.cli(&["update"]);
    assert_eq!(upd.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&upd.stderr));

    let json_out = afx.cli(&["search", "--json", "keybind"]);
    assert_eq!(json_out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(v["results"][0]["agent"], "antigravity");
    assert_eq!(v["results"][0]["session_id"], agy_id);

    let human_out = afx.cli(&["search", "keybind"]);
    assert_eq!(human_out.status.code(), Some(0));
    let text = String::from_utf8(human_out.stdout).unwrap();
    assert!(text.contains(&format!("agy --resume {agy_id}")), "{text}");

    // Empty THREADS_AGY_ROOT disables Antigravity scanning.
    let disabled = Command::new(env!("CARGO_BIN_EXE_threads"))
        .env("THREADS_ROOT", &afx.fx.root)
        .env("THREADS_AGY_ROOT", "")
        .env("THREADS_INDEX", &afx.fx.index)
        .env("HOME", &afx.fx.work)
        .args(["rebuild"])
        .output()
        .unwrap();
    assert_eq!(disabled.status.code(), Some(0));
    let after = afx.cli(&["search", "--json", "keybind"]);
    let v_after: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(v_after["results"].as_array().unwrap().len(), 0);
}
