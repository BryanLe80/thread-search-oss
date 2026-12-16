mod common;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Fx, NOW};
use rusqlite::Connection;
use serde_json::{Value, json};
use thread_search::folder::RealDirs;
use thread_search::update::{Sources, update};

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
        update(&sources, &self.fx.index, &self.fx.work, &RealDirs, NOW).unwrap()
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_threads"));
        cmd.env("THREADS_ROOT", &self.fx.root)
            .env("THREADS_AGY_ROOT", &self.agy_root)
            .env("THREADS_INDEX", &self.fx.index)
            .env("HOME", &self.fx.work);
        cmd
    }

    fn cli(&self, args: &[&str]) -> std::process::Output {
        self.command().args(args).output().unwrap()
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

    // Subagent by parent_conversation_id alone (depth 0) and by nesting_depth alone (empty parent).
    let child_by_parent = "de3e0554-9791-47e3-bcf2-054f334f010f";
    afx.summary(child_by_parent, "", &workspace_uri(&app_dir), agy_id, 0);
    afx.append_lines(child_by_parent, &[user_line("parentonly secret phrase", "2026-12-16T02:21:05Z")]);

    let child_by_depth = "5ca5bda9-40ab-4eaa-9a11-89ccc299faa3";
    afx.summary(child_by_depth, "", &workspace_uri(&app_dir), "", 1);
    afx.append_lines(child_by_depth, &[user_line("depthonly secret phrase", "2026-12-16T02:21:06Z")]);

    // Auxiliary and dot-prefixed brain directories are skipped.
    fs::create_dir_all(afx.agy_root.join("brain/tempmediaStorage")).unwrap();
    afx.append_lines(".hidden-session", &[user_line("dotdir secret phrase", "2026-12-16T02:21:07Z")]);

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

    let reply_res = afx.fx.search(&["indexed", "reply"]);
    assert_eq!(reply_res.results.len(), 1);
    assert_eq!(reply_res.results[0].session_id, agy_id);
    assert_eq!(reply_res.results[0].match_role, "assistant");

    assert!(afx.fx.search(&["internal", "thoughts"]).results.is_empty());
    assert!(afx.fx.search(&["zzzunique"]).results.is_empty());
    assert!(afx.fx.search(&["parentonly", "secret"]).results.is_empty());
    assert!(afx.fx.search(&["depthonly", "secret"]).results.is_empty());
    assert!(afx.fx.search(&["dotdir", "secret"]).results.is_empty());
}

#[test]
fn missing_workspace_uri_falls_back_to_home_and_missing_db_still_indexes() {
    let afx = AgyFx::new();
    fs::remove_file(afx.agy_root.join("conversation_summaries.db")).unwrap();
    let agy_id = "42612b90-6355-4e7c-913a-3859b6fd0f44";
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
fn external_meta_syncs_title_keys_and_workspace_and_retains_stored_cwd() {
    let afx = AgyFx::new();
    let dir_a = afx.fx.work.join("proj-a");
    let dir_b = afx.fx.work.join("proj-b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();

    let agy_id = "bef6c269-2244-40de-b47b-191de4328341";
    afx.summary(agy_id, "Original Agy Title", &workspace_uri(&dir_a), "", 0);
    afx.append_lines(agy_id, &[user_line("initial prompt", "2026-12-16T02:20:44Z")]);
    afx.update();
    assert_eq!(afx.fx.search(&["original"]).results[0].folder, dir_a.to_str().unwrap());

    // Update annotation title (with ticket/PR keys) and workspace without touching transcript.jsonl.
    afx.annotation(agy_id, "Renamed DEMO-77 PR #12");
    afx.summary(agy_id, "Original Agy Title", &workspace_uri(&dir_b), "", 0);
    let report = afx.update();
    assert_eq!(report.unchanged, 1);
    assert_eq!(report.reindexed, 0);
    let renamed = afx.fx.search(&["DEMO-77"]);
    assert_eq!(renamed.results.len(), 1);
    assert_eq!(renamed.results[0].title, "Renamed DEMO-77 PR #12");
    assert_eq!(renamed.results[0].folder, dir_b.to_str().unwrap());
    assert_eq!(renamed.results[0].keys, vec!["DEMO-77", "#12"]);

    // Clearing workspace_uris retains the stored non-home cwd on unchanged and appended updates.
    afx.summary(agy_id, "Original Agy Title", "", "", 0);
    assert_eq!(afx.update().unchanged, 1);
    assert_eq!(afx.fx.search(&["renamed"]).results[0].folder, dir_b.to_str().unwrap());

    afx.append_lines(agy_id, &[user_line("second turn payload", "2026-12-16T02:25:00Z")]);
    let report = afx.update();
    assert_eq!(report.appended, 1);
    assert_eq!(report.reindexed, 0);
    let hit = &afx.fx.search(&["payload"]).results[0];
    assert_eq!(hit.prompts, 2);
    assert_eq!(hit.folder, dir_b.to_str().unwrap());
}

#[test]
fn unreadable_brain_and_corrupt_summaries_retain_indexed_threads_and_skip_subagents() {
    let afx = AgyFx::new();
    let agy_id = "ebfdc95c-af2c-4ae5-bfe4-2f840b5db8fb";
    let child_id = "8064c6cd-d876-413c-8059-94ce1d745d4e";
    afx.summary(agy_id, "Kept Thread", &workspace_uri(&afx.fx.work), "", 0);
    afx.summary(child_id, "", &workspace_uri(&afx.fx.work), agy_id, 1);
    afx.append_lines(agy_id, &[user_line("kept payload", "2026-12-16T02:20:44Z")]);
    afx.append_lines(child_id, &[user_line("subagent payload", "2026-12-16T02:20:45Z")]);
    afx.update();
    assert_eq!(afx.fx.search(&["kept"]).results.len(), 1);

    // Unreadable brain directory retains existing threads while the DB is valid.
    let brain = afx.agy_root.join("brain");
    fs::set_permissions(&brain, fs::Permissions::from_mode(0o000)).unwrap();
    let report = afx.update();
    fs::set_permissions(&brain, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(report.removed, 0);
    assert_eq!(report.scanned, 0);
    assert_eq!(afx.fx.search(&["kept"]).results.len(), 1);

    // Corrupting conversation_summaries.db keeps existing threads and skips subagents.
    let db_path = afx.agy_root.join("conversation_summaries.db");
    fs::write(&db_path, b"corrupt").unwrap();
    let report = afx.update();
    assert_eq!(report.removed, 0);
    assert_eq!(afx.fx.search(&["kept"]).results.len(), 1);
    assert!(afx.fx.search(&["subagent"]).results.is_empty());
}

#[test]
fn cli_defaults_to_home_agy_root_outputs_agy_resume_and_honors_override_and_disable() {
    let afx = AgyFx::new();
    let agy_id = "04013efc-7337-4661-8db1-1092d6cd0a22";
    afx.summary(agy_id, "Send Keybind", &workspace_uri(&afx.fx.work), "", 0);
    afx.append_lines(agy_id, &[user_line("remap send keybind", "2026-12-16T02:20:44Z")]);

    let upd = afx.command().env_remove("THREADS_AGY_ROOT").args(["update"]).output().unwrap();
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

    // Custom non-empty THREADS_AGY_ROOT overrides the default $HOME/.gemini/antigravity-cli path.
    let alt_root = afx.fx.work.join("custom-agy");
    let alt_id = "1edfbb95-7f91-44cc-988c-0054ae81991e";
    let alt_transcript = alt_root.join("brain").join(alt_id).join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(alt_transcript.parent().unwrap()).unwrap();
    fs::write(&alt_transcript, format!("{}\n", user_line("custom root override hit", "2026-12-16T02:20:44Z"))).unwrap();
    let custom_upd = afx.command().env("THREADS_AGY_ROOT", &alt_root).args(["rebuild"]).output().unwrap();
    assert_eq!(custom_upd.status.code(), Some(0));
    let custom_json: Value = serde_json::from_slice(&afx.cli(&["search", "--json", "override"]).stdout).unwrap();
    assert_eq!(custom_json["results"][0]["session_id"], alt_id);

    // Run from agy_root so a relative "" path would find `./brain` if not disabled.
    let disabled = afx
        .command()
        .current_dir(&afx.agy_root)
        .env("THREADS_AGY_ROOT", "")
        .args(["rebuild"])
        .output()
        .unwrap();
    assert_eq!(disabled.status.code(), Some(0));
    let after = afx.cli(&["search", "--json", "keybind"]);
    let v_after: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(v_after["results"].as_array().unwrap().len(), 0);
}
