use super::{global_state::*, rollouts::*, state_threads::*, support::*};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{Duration as StdDuration, SystemTime},
};

fn unique_sessions_dir(name: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    env::temp_dir().join(format!("codex-switch-session-sync-{name}-{stamp}"))
}

fn write_rollout_file(path: &Path, provider: &str, cwd: &str) {
    write_rollout_file_with_timestamp(path, provider, cwd, "2026-05-07T00:00:00.000Z");
}

fn write_rollout_file_with_timestamp(path: &Path, provider: &str, cwd: &str, timestamp: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let session_meta = json!({
        "timestamp": timestamp,
        "type": "session_meta",
        "payload": {
            "id": "session-id",
            "cwd": cwd,
            "model_provider": provider
        }
    });
    fs::write(
        path,
        format!("{session_meta}\n{{\"type\":\"event_msg\",\"payload\":{{}}}}\n"),
    )
    .unwrap();
}

fn write_rollout_file_with_user_event(path: &Path, provider: &str, cwd: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let session_meta = json!({
        "timestamp": "2026-05-07T00:00:00.000Z",
        "type": "session_meta",
        "payload": {
            "id": "session-id",
            "cwd": cwd,
            "model_provider": provider
        }
    });
    fs::write(
        path,
        format!(
            "{session_meta}\n{}\n",
            json!({
                "type": "event_msg",
                "payload": {
                    "user_message": "hello"
                }
            })
        ),
    )
    .unwrap();
}

fn create_state_db(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let connection = Connection::open(path).unwrap();
    connection
        .execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                updated_at INTEGER
            )",
            [],
        )
        .unwrap();
    for (id, provider, cwd, rollout_path) in [
        (
            "thread-api",
            "api",
            "E:\\Project\\api",
            "E:\\Project\\api\\rollout-api.jsonl",
        ),
        (
            "thread-openai",
            "openai",
            "D:\\Workspace\\openai",
            "D:\\Workspace\\openai\\rollout-openai.jsonl",
        ),
        (
            "thread-custom",
            "custom-provider",
            "F:\\Work\\custom",
            "F:\\Work\\custom\\rollout-custom.jsonl",
        ),
    ] {
        connection
            .execute(
                "INSERT INTO threads (id, model_provider, cwd, rollout_path) VALUES (?1, ?2, ?3, ?4)",
                (id, provider, cwd, rollout_path),
            )
            .unwrap();
    }
}

#[test]
fn sync_session_provider_updates_rollout_meta_without_touching_cwd() {
    let sessions_dir = unique_sessions_dir("all");
    let api_file = sessions_dir
        .join("2026")
        .join("05")
        .join("07")
        .join("rollout-api.jsonl");
    let openai_file = sessions_dir
        .join("2026")
        .join("05")
        .join("06")
        .join("rollout-openai.jsonl");
    let ignored_file = sessions_dir
        .join("2026")
        .join("05")
        .join("07")
        .join("other.jsonl");
    write_rollout_file(&api_file, "api", "E:\\Project\\ai");
    write_rollout_file(&openai_file, "openai", "D:\\Workspace\\other");
    fs::write(&ignored_file, "{\"type\":\"session_meta\"}\n").unwrap();

    let updated = sync_codex_session_rollouts_to_provider(&sessions_dir, "openai").unwrap();

    let api_line = fs::read_to_string(&api_file)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let openai_line = fs::read_to_string(&openai_file)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let api_meta: Value = serde_json::from_str(&api_line).unwrap();
    let openai_meta: Value = serde_json::from_str(&openai_line).unwrap();

    fs::remove_dir_all(&sessions_dir).unwrap();

    assert_eq!(
        updated, 1,
        "only the rollout file with a different provider should be rewritten"
    );
    assert_eq!(api_meta["payload"]["model_provider"], "openai");
    assert_eq!(api_meta["payload"]["cwd"], "E:\\Project\\ai");
    assert_eq!(openai_meta["payload"]["model_provider"], "openai");
    assert_eq!(openai_meta["payload"]["cwd"], "D:\\Workspace\\other");
}

#[test]
fn sync_session_provider_updates_sessions_and_archived_sessions() {
    let root = unique_sessions_dir("sessions-and-archived");
    let sessions_dir = root.join("sessions");
    let archived_dir = root.join("archived_sessions");
    let sessions_file = sessions_dir.join("rollout-active.jsonl");
    let archived_file = archived_dir.join("rollout-archived.jsonl");
    write_rollout_file(&sessions_file, "openai", "E:\\Project\\active");
    write_rollout_file(&archived_file, "openai", "E:\\Project\\archived");

    let updated = sync_codex_session_rollout_dirs_to_provider(
        &[sessions_dir, archived_dir, root.join("missing_sessions")],
        "api",
        &[],
    )
    .unwrap();

    let sessions_line = fs::read_to_string(&sessions_file)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let archived_line = fs::read_to_string(&archived_file)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let sessions_meta: Value = serde_json::from_str(&sessions_line).unwrap();
    let archived_meta: Value = serde_json::from_str(&archived_line).unwrap();

    fs::remove_dir_all(&root).unwrap();

    assert_eq!(updated, 2);
    assert_eq!(sessions_meta["payload"]["model_provider"], "api");
    assert_eq!(sessions_meta["payload"]["cwd"], "E:\\Project\\active");
    assert_eq!(archived_meta["payload"]["model_provider"], "api");
    assert_eq!(archived_meta["payload"]["cwd"], "E:\\Project\\archived");
}

#[test]
fn preview_session_provider_counts_rollout_changes_without_writing() {
    let root = unique_sessions_dir("preview-rollouts");
    let sessions_dir = root.join("sessions");
    let archived_dir = root.join("archived_sessions");
    let sessions_file = sessions_dir.join("rollout-active.jsonl");
    let archived_file = archived_dir.join("rollout-archived.jsonl");
    write_rollout_file(&sessions_file, "openai", "E:\\Project\\active");
    write_rollout_file(&archived_file, "api", "E:\\Project\\archived");
    let before_sessions = fs::read_to_string(&sessions_file).unwrap();
    let before_archived = fs::read_to_string(&archived_file).unwrap();

    let updated = preview_codex_session_rollout_dirs_to_provider_with_diagnostics(
        &[sessions_dir, archived_dir],
        "api",
        &[],
        None,
    )
    .unwrap();

    let after_sessions = fs::read_to_string(&sessions_file).unwrap();
    let after_archived = fs::read_to_string(&archived_file).unwrap();

    fs::remove_dir_all(&root).unwrap();

    assert_eq!(updated, 1);
    assert_eq!(after_sessions, before_sessions);
    assert_eq!(after_archived, before_archived);
}

#[test]
fn sync_updates_all_rollouts_across_sessions_and_archived_beyond_old_50_cap() {
    let root = unique_sessions_dir("all-rollouts-beyond-50");
    let sessions_dir = root.join("sessions");
    let archived_dir = root.join("archived_sessions");
    let mut paths = Vec::new();
    let count = 54usize;
    let base_time = 1_700_000_000u64;

    for index in 0..count {
        let dir = if index % 2 == 0 {
            &sessions_dir
        } else {
            &archived_dir
        };
        let path = dir.join(format!("rollout-{index:03}.jsonl"));
        let timestamp = format!("2026-05-07T00:{:02}:{:02}.000Z", index / 60, index % 60);
        write_rollout_file_with_timestamp(&path, "openai", "E:\\Project\\ai", &timestamp);
        let modified = SystemTime::UNIX_EPOCH
            + StdDuration::from_secs(base_time + count as u64 - index as u64);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        paths.push(path);
    }

    let updated =
        sync_codex_session_rollout_dirs_to_provider(&[sessions_dir, archived_dir], "api", &[])
            .unwrap();

    assert_eq!(updated, count);
    for path in paths {
        let line = fs::read_to_string(path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string();
        let meta: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(meta["payload"]["model_provider"], "api");
    }

    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn sync_always_updates_pinned_rollouts() {
    let root = unique_sessions_dir("pinned-rollouts");
    let sessions_dir = root.join("sessions");
    let archived_dir = root.join("archived_sessions");
    let extra_dir = root.join("custom_pinned");
    let pinned_path = extra_dir.join("rollout-pinned.jsonl");
    let state_db = root.join("state_5.sqlite");
    let global_state = root.join(GLOBAL_STATE_FILE_NAME);
    let count = 54usize;

    write_rollout_file_with_timestamp(
        &pinned_path,
        "openai",
        "E:\\Project\\pinned",
        "2026-05-01T00:00:00.000Z",
    );
    for index in 0..count {
        let dir = if index % 2 == 0 {
            &sessions_dir
        } else {
            &archived_dir
        };
        let path = dir.join(format!("rollout-{index:03}.jsonl"));
        let timestamp = format!("2026-05-07T00:{:02}:{:02}.000Z", index / 60, index % 60);
        write_rollout_file_with_timestamp(&path, "openai", "E:\\Project\\ai", &timestamp);
    }

    fs::create_dir_all(state_db.parent().unwrap()).unwrap();
    let connection = Connection::open(&state_db).unwrap();
    connection
        .execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL
            )",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO threads (id, rollout_path) VALUES (?1, ?2)",
            ("pinned-thread", pinned_path.to_string_lossy().to_string()),
        )
        .unwrap();
    drop(connection);
    fs::write(
        &global_state,
        json!({ "pinned-thread-ids": ["pinned-thread"] }).to_string(),
    )
    .unwrap();

    let pinned_rollouts = pinned_thread_rollout_paths(&global_state, &state_db, &root).unwrap();
    let updated = sync_codex_session_rollout_dirs_to_provider(
        &[sessions_dir, archived_dir],
        "api",
        &pinned_rollouts,
    )
    .unwrap();

    let pinned_line = fs::read_to_string(&pinned_path)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let pinned_meta: Value = serde_json::from_str(&pinned_line).unwrap();

    fs::remove_dir_all(&root).unwrap();

    assert_eq!(pinned_rollouts, vec![pinned_path]);
    assert_eq!(updated, count + 1);
    assert_eq!(pinned_meta["payload"]["model_provider"], "api");
}

#[test]
fn sync_session_provider_adds_missing_rollout_provider() {
    let sessions_dir = unique_sessions_dir("missing");
    let path = sessions_dir.join("rollout-missing-provider.jsonl");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::write(
        &path,
        r#"{"type":"session_meta","payload":{"id":"session-id","cwd":"E:\\Project\\ai"}}"#,
    )
    .unwrap();

    let updated = sync_codex_session_rollouts_to_provider(&sessions_dir, "api").unwrap();
    let line = fs::read_to_string(&path).unwrap();
    let meta: Value = serde_json::from_str(&line).unwrap();

    fs::remove_dir_all(&sessions_dir).unwrap();

    assert_eq!(updated, 1);
    assert_eq!(meta["payload"]["model_provider"], "api");
    assert_eq!(meta["payload"]["cwd"], "E:\\Project\\ai");
}

#[test]
fn sync_rollout_provider_preserves_final_line_without_newline() {
    let sessions_dir = unique_sessions_dir("no-newline");
    let path = sessions_dir.join("rollout-no-newline.jsonl");
    fs::create_dir_all(&sessions_dir).unwrap();
    fs::write(
        &path,
        r#"{"type":"session_meta","payload":{"model_provider":"openai"}}"#,
    )
    .unwrap();

    let updated = sync_codex_session_rollouts_to_provider(&sessions_dir, "api").unwrap();
    let content = fs::read_to_string(&path).unwrap();
    let meta: Value = serde_json::from_str(&content).unwrap();

    fs::remove_dir_all(&sessions_dir).unwrap();

    assert_eq!(updated, 1);
    assert_eq!(meta["payload"]["model_provider"], "api");
    assert!(!content.ends_with('\n'));
}

#[test]
fn sync_rollout_provider_preserves_modified_time() {
    let sessions_dir = unique_sessions_dir("mtime");
    let path = sessions_dir.join("rollout-mtime.jsonl");
    write_rollout_file(&path, "api", "E:\\Project\\ai");
    let original_modified = SystemTime::UNIX_EPOCH + StdDuration::from_secs(1_700_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(original_modified)
        .unwrap();

    let updated = sync_codex_session_rollouts_to_provider(&sessions_dir, "openai").unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let line = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let meta: Value = serde_json::from_str(&line).unwrap();

    fs::remove_dir_all(&sessions_dir).unwrap();

    let modified_delta = modified
        .duration_since(original_modified)
        .or_else(|_| original_modified.duration_since(modified))
        .unwrap();
    assert_eq!(updated, 1);
    assert_eq!(meta["payload"]["model_provider"], "openai");
    assert!(
        modified_delta < StdDuration::from_secs(1),
        "modified time should be preserved, delta was {modified_delta:?}"
    );
}

#[test]
fn sync_writer_does_not_recreate_missing_rollout_file() {
    let sessions_dir = unique_sessions_dir("missing-before-write");
    let path = sessions_dir.join("rollout-missing-before-write.jsonl");
    fs::create_dir_all(&sessions_dir).unwrap();

    let updated =
        sync_codex_session_rollout_dirs_to_provider(&[], "api", std::slice::from_ref(&path))
            .unwrap();

    assert_eq!(updated, 0);
    assert!(!path.exists());

    fs::remove_dir_all(&sessions_dir).unwrap();
}

#[test]
fn sync_rollout_provider_updates_every_file_in_sessions_dir() {
    let sessions_dir = unique_sessions_dir("all-in-dir");
    let mut paths = Vec::new();
    let count = 52usize;
    for index in 0..count {
        let path = sessions_dir.join(format!("rollout-{index:03}.jsonl"));
        let timestamp = format!("2026-05-07T00:{:02}:{:02}.000Z", index / 60, index % 60);
        write_rollout_file_with_timestamp(&path, "openai", "E:\\Project\\ai", &timestamp);
        paths.push(path);
    }

    let updated = sync_codex_session_rollouts_to_provider(&sessions_dir, "api").unwrap();

    assert_eq!(updated, count);
    for path in &paths {
        let line = fs::read_to_string(path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string();
        let meta: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(meta["payload"]["model_provider"], "api");
    }

    fs::remove_dir_all(&sessions_dir).unwrap();
}

#[test]
fn sync_state_provider_updates_all_threads_without_touching_cwd() {
    let temp_dir = unique_sessions_dir("state-db");
    let state_db = temp_dir.join("state_5.sqlite");
    create_state_db(&state_db);

    let updated = sync_codex_state_threads_to_provider(&state_db, "api").unwrap();
    let connection = Connection::open(&state_db).unwrap();
    let mut rows = connection
        .prepare("SELECT id, model_provider, cwd FROM threads ORDER BY id")
        .unwrap();
    let threads = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    drop(rows);
    drop(connection);
    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(updated, 2);
    assert_eq!(
        threads,
        vec![
            (
                "thread-api".to_string(),
                "api".to_string(),
                "E:\\Project\\api".to_string()
            ),
            (
                "thread-custom".to_string(),
                "api".to_string(),
                "F:\\Work\\custom".to_string()
            ),
            (
                "thread-openai".to_string(),
                "api".to_string(),
                "D:\\Workspace\\openai".to_string()
            ),
        ]
    );
}

#[test]
fn sync_state_provider_updates_cwd_and_user_event_from_rollouts() {
    let temp_dir = unique_sessions_dir("state-db-metadata");
    let state_db = temp_dir.join("state_5.sqlite");
    let rollout_with_user = temp_dir.join("sessions").join("rollout-user.jsonl");
    let rollout_without_user = temp_dir.join("sessions").join("rollout-no-user.jsonl");
    write_rollout_file_with_user_event(&rollout_with_user, "openai", r"\\?\C:\work");
    write_rollout_file(&rollout_without_user, "openai", "D:\\stable");

    fs::create_dir_all(state_db.parent().unwrap()).unwrap();
    let connection = Connection::open(&state_db).unwrap();
    connection
        .execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                has_user_event INTEGER NOT NULL
            )",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO threads (id, rollout_path, model_provider, cwd, has_user_event)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                "thread-user",
                rollout_with_user.to_string_lossy().to_string(),
                "api",
                "old-cwd",
                0,
            ),
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO threads (id, rollout_path, model_provider, cwd, has_user_event)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                "thread-no-user",
                rollout_without_user.to_string_lossy().to_string(),
                "openai",
                "D:\\stable",
                0,
            ),
        )
        .unwrap();
    drop(connection);

    let updated = sync_codex_state_threads_to_provider(&state_db, "api").unwrap();
    let connection = Connection::open(&state_db).unwrap();
    let mut rows = connection
        .prepare("SELECT id, model_provider, cwd, has_user_event FROM threads ORDER BY id")
        .unwrap();
    let threads = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    drop(rows);
    drop(connection);
    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(updated, 3);
    assert_eq!(
        threads,
        vec![
            (
                "thread-no-user".to_string(),
                "api".to_string(),
                "D:\\stable".to_string(),
                0
            ),
            (
                "thread-user".to_string(),
                "api".to_string(),
                "C:/work".to_string(),
                1
            ),
        ]
    );
}

#[test]
fn sync_root_state_db_resolves_relative_rollouts_from_codex_home() {
    let temp_dir = unique_sessions_dir("root-state-db-metadata");
    let state_db = temp_dir.join("state_5.sqlite");
    let rollout = temp_dir.join("sessions").join("rollout-user.jsonl");
    write_rollout_file_with_user_event(&rollout, "openai", "E:\\Project\\current");

    fs::create_dir_all(state_db.parent().unwrap()).unwrap();
    let connection = Connection::open(&state_db).unwrap();
    connection
        .execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                has_user_event INTEGER NOT NULL
            )",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO threads (id, rollout_path, model_provider, cwd, has_user_event)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                "thread-user",
                "sessions/rollout-user.jsonl",
                "openai",
                "old-cwd",
                0,
            ),
        )
        .unwrap();
    drop(connection);

    let updated = sync_codex_state_threads_to_provider(&state_db, "api").unwrap();
    let connection = Connection::open(&state_db).unwrap();
    let row: (String, String, i64) = connection
        .query_row(
            "SELECT model_provider, cwd, has_user_event FROM threads WHERE id = 'thread-user'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    drop(connection);
    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(updated, 3);
    assert_eq!(
        row,
        ("api".to_string(), "E:\\Project\\current".to_string(), 1)
    );
}

/// The pre-streaming implementation: read the whole file, substring-check it, parse lines until
/// the first session_meta with an object payload.
fn full_read_rollout_metadata(path: &Path) -> (Option<String>, bool) {
    let content = fs::read_to_string(path).unwrap();
    let has_user_event = content.contains("\"user_message\"") || content.contains("\"user_input\"");
    let mut cwd = None;
    for line in content.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let Some(payload) = event.get("payload").and_then(Value::as_object) else {
            continue;
        };
        cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .and_then(to_desktop_workspace_path);
        break;
    }
    (cwd, has_user_event)
}

#[test]
fn streamed_rollout_metadata_matches_full_read() {
    let dir = unique_sessions_dir("rollout-metadata-stream");
    fs::create_dir_all(&dir).unwrap();
    let meta = |cwd: &str| {
        json!({"timestamp": "2026-05-07T00:00:00Z", "type": "session_meta",
            "payload": {"id": "s", "cwd": cwd, "model_provider": "openai"}})
        .to_string()
    };
    let user = json!({"type": "event_msg", "payload": {"type": "user_message", "message": "hi"}})
        .to_string();
    let agent = json!({"type": "event_msg", "payload": {"type": "agent_message", "message": "yo"}})
        .to_string();
    let fixtures = [
        ("meta-first-user-late", format!("{}\n{agent}\n{agent}\n{user}\n", meta("E:\\work"))),
        ("no-meta-user-input", "{\"type\":\"response_item\",\"payload\":{\"user_input\":1}}\n".to_string()),
        (
            "meta-without-payload-first",
            format!(
                "{agent}\n{{\"type\":\"session_meta\",\"payload\":\"text\"}}\n{}\n",
                meta(r"\\?\C:\work")
            ),
        ),
        (
            "meta-without-cwd",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s\"}}\n{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"D:\\\\late\"}}\n".to_string(),
        ),
        ("crlf", format!("{}\r\n{user}\r\n", meta("D:\\crlf"))),
        ("no-trailing-newline", format!("{}\n{user}", meta("D:\\tail"))),
        ("user-before-meta", format!("{user}\n{}\n", meta("D:\\after"))),
        ("nothing", format!("{agent}\nnot json\n")),
        ("empty", String::new()),
    ];
    for (name, content) in fixtures {
        let path = dir.join(format!("rollout-{name}.jsonl"));
        fs::write(&path, &content).unwrap();
        let expected = full_read_rollout_metadata(&path);
        let streamed = read_rollout_thread_metadata(&path, true, true).unwrap();
        assert_eq!(
            streamed,
            RolloutMetadataRead::Read(RolloutThreadMetadata {
                cwd: expected.0,
                has_user_event: expected.1,
            }),
            "{name}"
        );
    }
    let missing = read_rollout_thread_metadata(&dir.join("rollout-missing.jsonl"), true, true);
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!(missing, Ok(RolloutMetadataRead::Missing));
}

#[test]
fn state_sync_reads_only_what_the_row_still_needs() {
    let temp_dir = unique_sessions_dir("state-db-partial-read");
    let state_db = temp_dir.join("state_5.sqlite");
    let recorded = temp_dir.join("sessions").join("rollout-recorded.jsonl");
    let pending = temp_dir.join("sessions").join("rollout-pending.jsonl");
    let compressed = temp_dir.join("archived_sessions/rollout-compressed.jsonl.zst");
    fs::create_dir_all(recorded.parent().unwrap()).unwrap();
    fs::create_dir_all(compressed.parent().unwrap()).unwrap();
    // Everything after line 1 is not UTF-8. The old whole-file read_to_string failed the whole
    // sync on it; a row whose user event is already recorded now only needs line 1.
    let mut bytes = format!(
        "{}\n",
        json!({"type": "session_meta", "payload": {"id": "a", "cwd": r"\\?\C:\recorded"}})
    )
    .into_bytes();
    bytes.extend_from_slice(b"{\"type\":\"event_msg\",\"payload\":\"\xff\xfe\"}\n");
    fs::write(&recorded, bytes).unwrap();
    write_rollout_file_with_user_event(&pending, "openai", "D:\\pending");
    // This short, valid frame stores the marker literally. The old raw scan mistakes it for
    // an event rather than compressed history.
    let marker = b"\"user_message\"";
    let encoded = zstd::encode_all(marker.as_slice(), 0).unwrap();
    assert!(encoded.windows(marker.len()).any(|bytes| bytes == marker));
    fs::write(&compressed, &encoded).unwrap();

    let connection = Connection::open(&state_db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                has_user_event INTEGER
            )",
        )
        .unwrap();
    for (id, path, has_user_event) in [
        ("thread-recorded", &recorded, Some(1)),
        ("thread-pending", &pending, None),
    ] {
        connection
            .execute(
                "INSERT INTO threads (id, rollout_path, model_provider, cwd, has_user_event)
                 VALUES (?1, ?2, 'api', 'old', ?3)",
                (id, path.to_string_lossy().to_string(), has_user_event),
            )
            .unwrap();
    }
    connection
        .execute(
            "INSERT INTO threads (id, rollout_path, model_provider, cwd, has_user_event)
             VALUES ('thread-compressed', ?1, 'openai', 'keep', 0)",
            [compressed.to_string_lossy().to_string()],
        )
        .unwrap();
    drop(connection);

    let updated = sync_codex_state_threads_to_provider(&state_db, "api").unwrap();
    let connection = Connection::open(&state_db).unwrap();
    let rows = connection
        .prepare("SELECT id, cwd, has_user_event, model_provider FROM threads ORDER BY id")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    drop(connection);
    assert_eq!(fs::read(compressed).unwrap(), encoded);
    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(updated, 4);
    assert_eq!(
        rows,
        vec![
            (
                "thread-compressed".to_string(),
                "keep".to_string(),
                Some(0),
                "api".to_string()
            ),
            (
                "thread-pending".to_string(),
                "D:\\pending".to_string(),
                Some(1),
                "api".to_string()
            ),
            (
                "thread-recorded".to_string(),
                "C:/recorded".to_string(),
                Some(1),
                "api".to_string()
            ),
        ]
    );
}

#[cfg(windows)]
#[test]
fn state_sync_reports_rollouts_locked_by_another_process() {
    use std::{collections::HashSet, os::windows::fs::OpenOptionsExt};

    let temp_dir = unique_sessions_dir("state-db-locked-rollout");
    let state_db = temp_dir.join("state_5.sqlite");
    let locked = temp_dir.join("sessions").join("rollout-locked.jsonl");
    write_rollout_file_with_user_event(&locked, "openai", "D:\\locked");
    let connection = Connection::open(&state_db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL,
                model_provider TEXT NOT NULL, cwd TEXT NOT NULL, has_user_event INTEGER);",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO threads (id, rollout_path, model_provider, cwd, has_user_event)
             VALUES ('thread-locked', ?1, 'api', 'old', 0)",
            [locked.to_string_lossy().to_string()],
        )
        .unwrap();
    // share_mode(0): any other open fails with ERROR_SHARING_VIOLATION (32), like a rollout
    // Codex keeps open exclusively.
    let holder = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&locked)
        .unwrap();
    let columns = [
        "id",
        "rollout_path",
        "model_provider",
        "cwd",
        "has_user_event",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<HashSet<_>>();

    let metadata = collect_state_thread_sync_metadata(&connection, &state_db, &columns).unwrap();
    drop(connection);
    let updated = sync_codex_state_threads_to_provider(&state_db, "api").unwrap();
    drop(holder);
    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(
        metadata.locked_rollouts,
        vec![locked.to_string_lossy().to_string()]
    );
    assert!(metadata.user_event_thread_ids.is_empty());
    assert!(metadata.cwd_by_thread_id.is_empty());
    assert_eq!(updated, 0);
}

#[test]
fn preview_state_provider_counts_changes_without_writing() {
    let temp_dir = unique_sessions_dir("preview-state-db");
    let state_db = temp_dir.join("state_5.sqlite");
    create_state_db(&state_db);

    let updated =
        preview_codex_state_threads_to_provider_with_diagnostics(&state_db, "api", None, true)
            .unwrap();
    let connection = Connection::open(&state_db).unwrap();
    let mut rows = connection
        .prepare("SELECT id, model_provider FROM threads ORDER BY id")
        .unwrap();
    let threads = rows
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    drop(rows);
    drop(connection);
    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(updated, 2);
    assert_eq!(
        threads,
        vec![
            ("thread-api".to_string(), "api".to_string()),
            ("thread-custom".to_string(), "custom-provider".to_string()),
            ("thread-openai".to_string(), "openai".to_string()),
        ]
    );
}

#[test]
fn preview_state_provider_ignores_metadata_for_relaunch_gate() {
    let temp_dir = unique_sessions_dir("preview-state-db-relaunch");
    let state_db = temp_dir.join("state_5.sqlite");
    let rollout = temp_dir.join("sessions").join("rollout-user.jsonl");
    write_rollout_file_with_user_event(&rollout, "api", "E:\\Project\\current");

    fs::create_dir_all(state_db.parent().unwrap()).unwrap();
    let connection = Connection::open(&state_db).unwrap();
    connection
        .execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT NOT NULL,
                model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL,
                has_user_event INTEGER NOT NULL
            )",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO threads (id, rollout_path, model_provider, cwd, has_user_event)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                "thread-user",
                rollout.to_string_lossy().to_string(),
                "api",
                "old-cwd",
                0,
            ),
        )
        .unwrap();
    drop(connection);

    let all_updates =
        preview_codex_state_threads_to_provider_with_diagnostics(&state_db, "api", None, true)
            .unwrap();
    let relaunch_updates =
        preview_codex_state_threads_to_provider_with_diagnostics(&state_db, "api", None, false)
            .unwrap();

    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(all_updates, 2);
    assert_eq!(relaunch_updates, 0);
}

#[test]
fn state_db_summary_reports_provider_change_groups() {
    let temp_dir = unique_sessions_dir("state-db-summary");
    let state_db = temp_dir.join("state_5.sqlite");
    create_state_db(&state_db);

    let connection = Connection::open(&state_db).unwrap();
    let summary = query_state_db_summary(&connection, "openai").unwrap();

    drop(connection);
    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(summary["totalThreads"], 3);
    assert_eq!(summary["targetProviderThreads"], 1);
    assert_eq!(summary["wouldUpdateThreads"], 2);
    assert_eq!(
        summary["providerChanges"],
        json!([
            {"fromProvider": "api", "toProvider": "openai", "threads": 1},
            {"fromProvider": "custom-provider", "toProvider": "openai", "threads": 1}
        ])
    );
}

#[test]
fn missing_state_db_is_ignored() {
    let temp_dir = unique_sessions_dir("missing-state-db");
    let state_db = temp_dir.join("state_5.sqlite");

    let updated = sync_codex_state_threads_to_provider(&state_db, "api").unwrap();

    assert_eq!(updated, 0);
}

#[test]
fn sync_global_state_normalizes_workspace_roots() {
    let temp_dir = unique_sessions_dir("global-state");
    let global_state = temp_dir.join(GLOBAL_STATE_FILE_NAME);
    fs::create_dir_all(&temp_dir).unwrap();
    fs::write(
        &global_state,
        serde_json::to_string_pretty(&json!({
            "electron-saved-workspace-roots": [r"\\?\C:\work", "C:/work"],
            "project-order": [r"\\?\C:\work"],
            "active-workspace-roots": r"\\?\C:\work",
            "electron-workspace-root-labels": {
                r"\\?\C:\work": "Work"
            },
            "open-in-target-preferences": {
                "default": "current",
                "perPath": {
                    r"\\?\C:\work": "new-window"
                }
            },
            "other": true
        }))
        .unwrap(),
    )
    .unwrap();

    let preview = preview_global_state_workspace_roots(&global_state).unwrap();
    let updated = sync_global_state_workspace_roots(&global_state).unwrap();
    let value: Value = serde_json::from_str(&fs::read_to_string(&global_state).unwrap()).unwrap();

    fs::remove_dir_all(&temp_dir).unwrap();

    assert_eq!(preview, 5);
    assert_eq!(updated, 5);
    assert_eq!(value["electron-saved-workspace-roots"], json!(["C:/work"]));
    assert_eq!(value["project-order"], json!(["C:/work"]));
    assert_eq!(value["active-workspace-roots"], json!("C:/work"));
    assert_eq!(value["electron-workspace-root-labels"]["C:/work"], "Work");
    assert_eq!(
        value["open-in-target-preferences"]["perPath"]["C:/work"],
        "new-window"
    );
    assert_eq!(value["other"], true);
}

#[test]
fn global_state_rewrite_backs_up_only_changes_and_never_recreates() {
    let dir = unique_sessions_dir("global-state-rewrite");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(GLOBAL_STATE_FILE_NAME);
    let backup = dir.join("backup.json");
    let no_backup = || -> Result<PathBuf, String> { panic!("backup requested without a change") };

    let missing = rewrite_global_state_file(&path, no_backup, |_| 1).unwrap();
    let original = "{\"b\":1,\"a\":[\"x\"]}";
    fs::write(&path, original).unwrap();
    let unchanged = rewrite_global_state_file(&path, no_backup, |_| 0).unwrap();
    let unchanged_content = fs::read_to_string(&path).unwrap();
    let changed = rewrite_global_state_file(
        &path,
        || Ok(backup.clone()),
        |value| {
            value["c"] = json!(true);
            1
        },
    )
    .unwrap();
    let rewritten: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let backup_content = fs::read_to_string(&backup).unwrap();
    // Removed by someone else between the read and the write: reported, not recreated.
    let vanished = rewrite_global_state_file(
        &path,
        || Ok(dir.join("backup-2.json")),
        |value| {
            fs::remove_file(&path).unwrap();
            value["d"] = json!(1);
            1
        },
    )
    .unwrap_err();
    let recreated = path.exists();
    fs::remove_dir_all(&dir).unwrap();

    assert_eq!(missing, 0);
    assert_eq!(unchanged, 0);
    assert_eq!(unchanged_content, original);
    assert_eq!(changed, 1);
    assert_eq!(rewritten, json!({"a": ["x"], "b": 1, "c": true}));
    assert_eq!(backup_content, original);
    assert!(vanished.contains("未重新创建"), "{vanished}");
    assert!(!recreated);
}

#[test]
fn nested_model_provider_json_lines_are_rewritten() {
    let line = r#"{"type":"response_item","payload":{"model_provider":"openai"}}"#;

    let updated = update_rollout_provider_line(line, "api").unwrap();
    let line = updated.unwrap();
    let value: Value = serde_json::from_str(&line).unwrap();

    assert_eq!(value["payload"]["model_provider"], "api");
}

#[test]
fn json_lines_without_model_provider_are_not_rewritten() {
    let line = r#"{"type":"response_item","payload":{"text":"ok"}}"#;

    let updated = update_rollout_provider_line(line, "api").unwrap();

    assert_eq!(updated, None);
}

/// The rewrite rule without the literal prefilter: parse every line.
fn reference_provider_line_update(line: &str, target: &str) -> Option<String> {
    fn replace(value: &mut Value, target: &str) -> bool {
        match value {
            Value::Object(map) => {
                let mut changed = false;
                if map.contains_key("model_provider")
                    && map.get("model_provider").and_then(Value::as_str) != Some(target)
                {
                    map.insert("model_provider".to_string(), json!(target));
                    changed = true;
                }
                for item in map.values_mut() {
                    changed |= replace(item, target);
                }
                changed
            }
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| replace(item, target) | changed),
            _ => false,
        }
    }
    if line.trim().is_empty() {
        return None;
    }
    let mut event: Value = serde_json::from_str(line).ok()?;
    let mut changed = replace(&mut event, target);
    if event.get("type").and_then(Value::as_str) == Some("session_meta") {
        if let Some(payload) = event.get_mut("payload").and_then(Value::as_object_mut) {
            if !payload.contains_key("model_provider") {
                payload.insert("model_provider".to_string(), json!(target));
                changed = true;
            }
        }
    }
    changed.then(|| serde_json::to_string(&event).unwrap())
}

#[test]
fn provider_line_prefilter_matches_full_parse() {
    let lines = [
        r#"{"type":"session_meta","payload":{"id":"s","model_provider":"openai"}}"#,
        r#"{"type":"session_meta","payload":{"id":"s","model_provider":"api"}}"#,
        r#"{"type":"session_meta","payload":{"id":"s"}}"#,
        r#"{"type":"session_meta","payload":"not an object"}"#,
        r#"{"type":"session_meta"}"#,
        r#"{"type":"turn_context","payload":{"model":"gpt","model_provider":"openai"}}"#,
        r#"{"type":"response_item","payload":{"items":[{"model_provider":"openai"},{"x":1}]}}"#,
        r#"{"type":"response_item","payload":{"model_provider":null}}"#,
        r#"{"type":"event_msg","payload":{"type":"agent_message","message":"hello"}}"#,
        r#"{"type":"event_msg","payload":{"message":"set \"model_provider\" to openai"}}"#,
        r#"{"type":"event_msg","payload":{"message":"mentions session_meta"}}"#,
        r#"["model_provider","session_meta"]"#,
        r#"{"type":"session_meta","payload":{"id":"s"}"#,
        "not json at all",
        "   ",
        "",
    ];
    for line in lines {
        for target in ["api", "openai"] {
            assert_eq!(
                update_rollout_provider_line(line, target).unwrap(),
                reference_provider_line_update(line, target),
                "{target}: {line}"
            );
        }
    }
}

#[test]
fn malformed_json_lines_are_ignored() {
    let updated = update_rollout_provider_line("{", "api").unwrap();

    assert_eq!(updated, None);
}

fn preview_rollouts(sessions_dir: &Path, target_provider: &str) -> usize {
    preview_codex_session_rollout_dirs_to_provider_with_diagnostics(
        &[sessions_dir.to_path_buf()],
        target_provider,
        &[],
        None,
    )
    .unwrap()
}

fn append_to(path: &Path, text: &str) {
    use std::io::Write as _;
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

#[test]
fn preflight_checks_header_only_and_reuses_unchanged_results() {
    let sessions_dir = unique_sessions_dir("preflight-header");
    let path = sessions_dir.join("rollout-header.jsonl");
    write_rollout_file(&path, "openai", r"D:\Workspace\preflight");
    assert_eq!(preview_rollouts(&sessions_dir, "openai"), 0);
    assert_eq!(preview_rollouts(&sessions_dir, "openai"), 0);

    // Body lines appended after the leading session_meta block are not scanned or treated as
    // provider changes, keeping preflight O(header) on multi-hundred-MB rollouts.
    append_to(
        &path,
        "{\"type\":\"event_msg\",\"payload\":{\"model_provider\":\"api\"}}\n",
    );
    assert_eq!(preview_rollouts(&sessions_dir, "openai"), 0);
    // Another target provider is checked on its own against the session_meta header.
    assert_eq!(preview_rollouts(&sessions_dir, "api"), 1);

    fs::remove_dir_all(&sessions_dir).unwrap();
}

#[test]
fn preflight_notices_a_sync_rewrite_that_keeps_size_and_modified_time() {
    let sessions_dir = unique_sessions_dir("preflight-sync");
    let path = sessions_dir.join("rollout-sync.jsonl");
    write_rollout_file(&path, "aaaa", r"D:\Workspace\preflight");
    assert_eq!(preview_rollouts(&sessions_dir, "bbbb"), 1);
    let before = fs::metadata(&path).unwrap();

    assert_eq!(
        sync_codex_session_rollouts_to_provider(&sessions_dir, "bbbb").unwrap(),
        1
    );
    let after = fs::metadata(&path).unwrap();
    assert_eq!(after.len(), before.len());
    assert!(
        after
            .modified()
            .unwrap()
            .duration_since(before.modified().unwrap())
            .unwrap_or_default()
            < StdDuration::from_secs(1)
    );
    assert_eq!(preview_rollouts(&sessions_dir, "bbbb"), 0);

    fs::remove_dir_all(&sessions_dir).unwrap();
}

#[test]
fn preflight_checks_a_file_rewritten_by_someone_else_from_the_start() {
    let sessions_dir = unique_sessions_dir("preflight-rewrite");
    let path = sessions_dir.join("rollout-rewrite.jsonl");
    write_rollout_file(&path, "openai", r"D:\Workspace\preflight");
    assert_eq!(preview_rollouts(&sessions_dir, "openai"), 0);

    let rewritten = fs::read_to_string(&path)
        .unwrap()
        .replace("\"openai\"", "\"api\"");
    fs::write(
        &path,
        format!("{rewritten}{{\"type\":\"event_msg\",\"payload\":{{}}}}\n"),
    )
    .unwrap();
    assert_eq!(preview_rollouts(&sessions_dir, "openai"), 1);

    fs::remove_dir_all(&sessions_dir).unwrap();
}

fn create_global_state_sqlite(path: &Path, user_version: i64, rows: &[(&str, &str, &str)]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(&format!(
            "PRAGMA journal_mode = DELETE;
             PRAGMA user_version = {user_version};
             CREATE TABLE settings (
                 scope TEXT NOT NULL,
                 key TEXT NOT NULL,
                 value TEXT NOT NULL,
                 PRIMARY KEY (scope, key)
             ) WITHOUT ROWID;"
        ))
        .unwrap();
    for (scope, key, value) in rows {
        connection
            .execute(
                "INSERT INTO settings (scope, key, value) VALUES (?1, ?2, ?3)",
                (scope, key, value),
            )
            .unwrap();
    }
}

fn read_global_state_sqlite_row(path: &Path, scope: &str, key: &str) -> Option<String> {
    let connection = Connection::open(path).unwrap();
    let mut statement = connection
        .prepare("SELECT value FROM settings WHERE scope = ?1 AND key = ?2")
        .unwrap();
    let mut rows = statement.query((scope, key)).unwrap();
    rows.next()
        .unwrap()
        .map(|row| row.get::<_, String>(0).unwrap())
}

#[test]
fn sync_global_state_sqlite_normalizes_workspace_roots_overwrites_backup_and_preserves_invariants()
{
    let temp_dir = unique_sessions_dir("global-state-sqlite-workspace-roots");
    let sqlite_path = temp_dir.join(GLOBAL_STATE_SQLITE_FILE_NAME);
    let sqlite_backup = temp_dir.join(format!("{GLOBAL_STATE_SQLITE_FILE_NAME}.bak"));
    let legacy_json_backup = temp_dir.join(format!("{GLOBAL_STATE_FILE_NAME}.bak"));
    let owner = "owner-hash-1";
    let owner_atoms_key = format!("electron-owner-atoms:{owner}");
    let owner_open_targets_key = format!("electron-owner-value:open-in-target-preferences:{owner}");

    create_global_state_sqlite(
        &sqlite_path,
        1,
        &[
            ("global", "electron-persisted-atom-state", "{}"),
            ("global", owner_atoms_key.as_str(), "{}"),
            (
                "global",
                "electron-saved-workspace-roots",
                r#"["\\\\?\\C:\\work","C:/work"]"#,
            ),
            ("global", "project-order", r#"["\\\\?\\C:\\work"]"#),
            ("global", "active-workspace-roots", r#""\\\\?\\C:\\work""#),
            (
                "global",
                "electron-workspace-root-labels",
                r#"{"\\\\?\\C:\\work":"Work"}"#,
            ),
            (
                "global",
                "open-in-target-preferences",
                r#"{"default":"current","perPath":{"\\\\?\\C:\\work":"new-window"}}"#,
            ),
            (
                "global",
                owner_open_targets_key.as_str(),
                r#"{"global":"vscode","perPath":{"\\\\?\\D:\\Workspace\\demo":"vscode"}}"#,
            ),
            ("global", "other-setting", "true"),
        ],
    );

    // Preflight preview must not write the DB or create any backup.
    let preview = preview_global_state_workspace_roots(&sqlite_path).unwrap();
    assert_eq!(preview, 6);
    assert!(!sqlite_backup.exists());
    assert!(!legacy_json_backup.exists());

    // First sync creates `.codex-global-state.sqlite.bak` (never `.codex-global-state.json.bak`).
    let updated = sync_global_state_workspace_roots(&sqlite_path).unwrap();
    assert_eq!(updated, 6);
    assert!(sqlite_backup.exists());
    assert!(!legacy_json_backup.exists());
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "electron-saved-workspace-roots")
            .as_deref(),
        Some(r#"["C:/work"]"#)
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "project-order").as_deref(),
        Some(r#"["C:/work"]"#)
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "active-workspace-roots").as_deref(),
        Some(r#""C:/work""#)
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "electron-workspace-root-labels")
            .as_deref(),
        Some(r#"{"C:/work":"Work"}"#)
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "open-in-target-preferences")
            .as_deref(),
        Some(r#"{"default":"current","perPath":{"C:/work":"new-window"}}"#)
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", &owner_open_targets_key).as_deref(),
        Some(r#"{"global":"vscode","perPath":{"D:/Workspace/demo":"vscode"}}"#)
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "electron-persisted-atom-state")
            .as_deref(),
        Some("{}")
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", &owner_atoms_key).as_deref(),
        Some("{}")
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "other-setting").as_deref(),
        Some("true")
    );
    // Backup is a valid SQLite DB with pre-sync values.
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_backup, "global", "project-order").as_deref(),
        Some(r#"["\\\\?\\C:\\work"]"#)
    );
    // Journal mode remains `delete`.
    let journal_mode: String = Connection::open(&sqlite_path)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "delete");

    // Re-syncing without changes is a no-op and does not recreate a removed backup.
    fs::remove_file(&sqlite_backup).unwrap();
    assert_eq!(
        preview_global_state_workspace_roots(&sqlite_path).unwrap(),
        0
    );
    assert_eq!(sync_global_state_workspace_roots(&sqlite_path).unwrap(), 0);
    assert!(!sqlite_backup.exists());

    // Pre-populate an existing non-empty `.bak` and mutate a row: second sync must overwrite `.bak`
    // cleanly via VACUUM INTO + atomic rename and leave no `.vacuum-tmp` files behind.
    fs::write(&sqlite_backup, b"stale non-empty backup").unwrap();
    {
        let connection = Connection::open(&sqlite_path).unwrap();
        connection
            .execute(
                "UPDATE settings SET value = ?1 WHERE scope = 'global' AND key = 'project-order'",
                [r#"["\\\\?\\D:\\Workspace\\second"]"#],
            )
            .unwrap();
    }
    assert_eq!(sync_global_state_workspace_roots(&sqlite_path).unwrap(), 1);
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "project-order").as_deref(),
        Some(r#"["D:/Workspace/second"]"#)
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_backup, "global", "project-order").as_deref(),
        Some(r#"["\\\\?\\D:\\Workspace\\second"]"#)
    );
    let leftover_tmp = fs::read_dir(&temp_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".vacuum-tmp"));
    assert!(!leftover_tmp, "vacuum temp file must be cleaned up");

    fs::remove_dir_all(&temp_dir).unwrap();
}

#[test]
fn global_state_sqlite_rejects_unsupported_schema_and_never_recreates_missing_db() {
    let temp_dir = unique_sessions_dir("global-state-sqlite-schema-guards");
    let missing_sqlite = temp_dir.join(GLOBAL_STATE_SQLITE_FILE_NAME);
    fs::create_dir_all(&temp_dir).unwrap();

    // Missing sqlite file must return Ok(0)/empty and never create an empty DB.
    assert_eq!(
        preview_global_state_workspace_roots(&missing_sqlite).unwrap(),
        0
    );
    assert_eq!(
        sync_global_state_workspace_roots(&missing_sqlite).unwrap(),
        0
    );
    assert!(read_pinned_thread_ids(&missing_sqlite).unwrap().is_empty());
    let no_backup = |_: &Path| -> Result<PathBuf, String> {
        panic!("backup requested when global state is missing")
    };
    assert_eq!(
        remove_thread_ids_from_global_state(&temp_dir, &["tid-1".to_string()], no_backup).unwrap(),
        0
    );
    assert!(!missing_sqlite.exists());

    // Unsupported user_version > 1 must be rejected across all read/write paths.
    let v2_sqlite = temp_dir.join("v2.sqlite");
    create_global_state_sqlite(
        &v2_sqlite,
        2,
        &[("global", "project-order", r#"["\\\\?\\C:\\work"]"#)],
    );
    let preview_err = preview_global_state_workspace_roots(&v2_sqlite).unwrap_err();
    let sync_err = sync_global_state_workspace_roots(&v2_sqlite).unwrap_err();
    let pinned_err = read_pinned_thread_ids(&v2_sqlite).unwrap_err();
    assert!(preview_err.contains("user_version=2"), "{preview_err}");
    assert!(sync_err.contains("user_version=2"), "{sync_err}");
    assert!(pinned_err.contains("user_version=2"), "{pinned_err}");

    // Missing `settings` table must be rejected.
    let no_table_sqlite = temp_dir.join("no-table.sqlite");
    Connection::open(&no_table_sqlite)
        .unwrap()
        .execute_batch("PRAGMA user_version = 1; CREATE TABLE other (id TEXT PRIMARY KEY);")
        .unwrap();
    let table_err = preview_global_state_workspace_roots(&no_table_sqlite).unwrap_err();
    assert!(table_err.contains("settings"), "{table_err}");

    // Missing required column in `settings` must be rejected.
    let bad_columns_sqlite = temp_dir.join("bad-columns.sqlite");
    Connection::open(&bad_columns_sqlite)
        .unwrap()
        .execute_batch("PRAGMA user_version = 1; CREATE TABLE settings (scope TEXT, key TEXT);")
        .unwrap();
    let col_err = preview_global_state_workspace_roots(&bad_columns_sqlite).unwrap_err();
    assert!(col_err.contains("value"), "{col_err}");

    // Direct sentinel row guard inside rewrite_sqlite_global_state must reject mutations and roll back.
    let sentinel_sqlite = temp_dir.join("sentinel.sqlite");
    create_global_state_sqlite(
        &sentinel_sqlite,
        1,
        &[
            ("global", "electron-persisted-atom-state", "{}"),
            ("global", "electron-owner-atoms:owner-1", "{}"),
        ],
    );
    let update_sentinel_err = rewrite_sqlite_global_state(
        &sentinel_sqlite,
        || Ok(temp_dir.join("sentinel-1.bak")),
        |_| {
            Ok(SqliteMutationPlan {
                changes: 1,
                mutations: vec![SqliteRowMutation::Update {
                    scope: "global".to_string(),
                    key: "electron-persisted-atom-state".to_string(),
                    value: json!({"bad": true}),
                }],
            })
        },
    )
    .unwrap_err();
    let delete_sentinel_err = rewrite_sqlite_global_state(
        &sentinel_sqlite,
        || Ok(temp_dir.join("sentinel-2.bak")),
        |_| {
            Ok(SqliteMutationPlan {
                changes: 1,
                mutations: vec![SqliteRowMutation::Delete {
                    scope: "global".to_string(),
                    key: "electron-owner-atoms:owner-1".to_string(),
                }],
            })
        },
    )
    .unwrap_err();
    assert!(
        update_sentinel_err.contains("哨兵行"),
        "{update_sentinel_err}"
    );
    assert!(
        delete_sentinel_err.contains("哨兵行"),
        "{delete_sentinel_err}"
    );
    assert_eq!(
        read_global_state_sqlite_row(&sentinel_sqlite, "global", "electron-persisted-atom-state")
            .as_deref(),
        Some("{}")
    );
    assert_eq!(
        read_global_state_sqlite_row(&sentinel_sqlite, "global", "electron-owner-atoms:owner-1")
            .as_deref(),
        Some("{}")
    );

    fs::remove_dir_all(&temp_dir).unwrap();
}

#[test]
fn pinned_thread_rollout_paths_reads_sqlite_global_and_owner_atom_orders() {
    let root = unique_sessions_dir("pinned-rollouts-sqlite");
    let state_db = root.join("state_5.sqlite");
    let global_state = root.join(GLOBAL_STATE_SQLITE_FILE_NAME);
    let p1 = root.join("custom/rollout-1.jsonl");
    let p2 = root.join("custom/rollout-2.jsonl");
    let p3 = root.join("custom/rollout-3.jsonl");
    write_rollout_file(&p1, "openai", r"C:\work");
    write_rollout_file(&p2, "openai", r"C:\work");
    write_rollout_file(&p3, "openai", r"C:\work");

    let connection = Connection::open(&state_db).unwrap();
    connection
        .execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL);")
        .unwrap();
    for (id, path) in [("tid-1", &p1), ("tid-2", &p2), ("tid-3", &p3)] {
        connection
            .execute(
                "INSERT INTO threads (id, rollout_path) VALUES (?1, ?2)",
                (id, path.to_string_lossy().to_string()),
            )
            .unwrap();
    }
    drop(connection);

    create_global_state_sqlite(
        &global_state,
        1,
        &[
            ("global", "pinned-thread-ids", r#"["tid-1","tid-2"]"#),
            (
                "electron-owner-atoms:owner-a",
                "app-server-pinned-thread-order-v1",
                r#"["tid-2","tid-3"]"#,
            ),
            (
                "electron-owner-atoms:owner-b",
                "app-server-pinned-thread-order-v1",
                r#"["tid-1"]"#,
            ),
            (
                "atom",
                "app-server-pinned-thread-order-v1",
                r#"["tid-ignored"]"#,
            ),
        ],
    );

    let paths = pinned_thread_rollout_paths(&global_state, &state_db, &root).unwrap();
    fs::remove_dir_all(&root).unwrap();

    assert_eq!(paths, vec![p1, p2, p3]);
}

#[test]
fn remove_thread_ids_from_global_state_sqlite_cleans_all_scopes_and_preserves_prose_and_legacy_json(
) {
    let root = unique_sessions_dir("remove-thread-ids-sqlite");
    let sqlite_path = root.join(GLOBAL_STATE_SQLITE_FILE_NAME);
    let legacy_json = root.join(GLOBAL_STATE_FILE_NAME);
    let backup_path = root.join("backup.sqlite");
    let del_id = "019f0000-0000-7000-8000-0000000000aa";
    let keep_id = "019f0000-0000-7000-8000-0000000000bb";
    let owner_scope = "electron-owner-atoms:owner-1";

    let prompt_history_value = json!({
        del_id: [{"markdown": "deleted prompt"}],
        keep_id: [{"markdown": format!("do not modify prose mentioning {del_id} or local:{del_id}")}]
    })
    .to_string();
    let descriptions_value = json!({
        del_id: "to remove",
        keep_id: format!("follows up on {del_id}")
    })
    .to_string();
    let assignments_value = json!({
        del_id: {"projectKind": "local", "projectId": "proj-1"}
    })
    .to_string();
    let read_state_value = json!({
        "version": 1,
        "unreadByIdentity": {
            "id-1": {
                "local:host-1": [del_id, keep_id]
            }
        }
    })
    .to_string();
    let heartbeat_value = json!({
        del_id: {"approvalPolicy": "never"},
        keep_id: {"approvalPolicy": "on-request"}
    })
    .to_string();
    let activity_times_value = json!({
        format!(r#"["local","{del_id}"]"#): 1000,
        format!(r#"["local","{keep_id}"]"#): 2000
    })
    .to_string();
    let recent_files_value = json!({
        format!(r#"["local","local:{del_id}","win32:/mnt/c/work"]"#): ["a.rs"],
        format!(r#"["local","local:{keep_id}","win32:/mnt/c/work"]"#): ["b.rs"]
    })
    .to_string();
    let migrated_pins_value = json!({
        r"local:C:\work": [del_id, format!("local:{del_id}"), keep_id]
    })
    .to_string();
    let bindings_value = json!({
        "client-new-thread:1": del_id
    })
    .to_string();

    let sentinel_owner_key = format!("electron-owner-atoms:{del_id}");
    let tab_routes_del = format!("thread-tab-routes-v1:{del_id}");
    let tab_routes_keep = format!("thread-tab-routes-v1:{keep_id}");
    let client_id_upper = format!("thread-client-id-v1:local%3A{del_id}");
    let client_id_lower = format!("thread-client-id-v1:local%3a{del_id}");
    let ref_cap_del = format!("thread-reference-capability:{del_id}");
    let search_mcp_del = format!(r#"search-mcp-context:["local","{del_id}"]"#);
    let search_mcp_keep = format!(r#"search-mcp-context:["local","{keep_id}"]"#);
    let viz_del = format!(r#"visualization-state-v3:["local","local:{del_id}","extra"]"#);

    create_global_state_sqlite(
        &sqlite_path,
        1,
        &[
            ("global", "electron-persisted-atom-state", "{}"),
            ("global", sentinel_owner_key.as_str(), "{}"),
            ("global", del_id, r#"{"legacyTopLevel":true}"#),
            (
                "global",
                "pinned-thread-ids",
                &json!([format!("local:{del_id}"), keep_id]).to_string(),
            ),
            (
                "global",
                "pinnedThreadIds",
                &json!([del_id, keep_id]).to_string(),
            ),
            (
                "global",
                "projectless-thread-ids",
                &json!([del_id]).to_string(),
            ),
            (
                "global",
                "electron-owner-value:app-server-migrated-pinned-thread-ids-by-host:owner-1",
                &migrated_pins_value,
            ),
            ("global", "thread-project-assignments", &assignments_value),
            ("global", "electron-thread-read-state-v1", &read_state_value),
            ("atom", "prompt-history", &prompt_history_value),
            ("atom", tab_routes_del.as_str(), r#"{"routes":[]}"#),
            ("atom", tab_routes_keep.as_str(), r#"{"routes":[]}"#),
            (
                owner_scope,
                "app-server-pinned-thread-order-v1",
                &json!([del_id, keep_id]).to_string(),
            ),
            (owner_scope, client_id_upper.as_str(), r#""client-1""#),
            (owner_scope, client_id_lower.as_str(), r#""client-2""#),
            (owner_scope, ref_cap_del.as_str(), "true"),
            (owner_scope, search_mcp_del.as_str(), "null"),
            (owner_scope, search_mcp_keep.as_str(), "null"),
            (owner_scope, viz_del.as_str(), r#"{"state":1}"#),
            (
                owner_scope,
                "heartbeat-thread-permissions-by-id",
                &heartbeat_value,
            ),
            (owner_scope, "thread-descriptions-v1", &descriptions_value),
            (
                owner_scope,
                "thread-user-activity-times-v1",
                &activity_times_value,
            ),
            (
                owner_scope,
                "recent-workspace-files-v3",
                &recent_files_value,
            ),
            (owner_scope, "client-thread-bindings-v1", &bindings_value),
        ],
    );

    // Sibling legacy JSON (even invalid JSON) must be completely ignored when `.sqlite` exists.
    let legacy_json_bytes = format!(r#"not valid json containing {del_id}"#);
    fs::write(&legacy_json, &legacy_json_bytes).unwrap();

    // Pass `local:` prefixed ID to prove variant expansion covers bare, local:, local%3A, local%3a.
    let removed =
        remove_thread_ids_from_global_state(&root, &[format!("local:{del_id}")], |resolved_path| {
            assert_eq!(resolved_path, sqlite_path.as_path());
            Ok(backup_path.clone())
        })
        .unwrap();

    assert!(removed > 0);
    // Legacy `.json` untouched.
    assert_eq!(fs::read_to_string(&legacy_json).unwrap(), legacy_json_bytes);
    // Backup is a valid SQLite snapshot containing pre-delete rows.
    assert!(read_global_state_sqlite_row(&backup_path, "atom", &tab_routes_del).is_some());

    // Sentinels preserved untouched.
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "electron-persisted-atom-state")
            .as_deref(),
        Some("{}")
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", &sentinel_owner_key).as_deref(),
        Some("{}")
    );

    // Row-level deletes applied; kept sibling rows preserved.
    assert!(read_global_state_sqlite_row(&sqlite_path, "global", del_id).is_none());
    assert!(read_global_state_sqlite_row(&sqlite_path, "atom", &tab_routes_del).is_none());
    assert!(read_global_state_sqlite_row(&sqlite_path, "atom", &tab_routes_keep).is_some());
    assert!(read_global_state_sqlite_row(&sqlite_path, owner_scope, &client_id_upper).is_none());
    assert!(read_global_state_sqlite_row(&sqlite_path, owner_scope, &client_id_lower).is_none());
    assert!(read_global_state_sqlite_row(&sqlite_path, owner_scope, &ref_cap_del).is_none());
    assert!(read_global_state_sqlite_row(&sqlite_path, owner_scope, &search_mcp_del).is_none());
    assert!(read_global_state_sqlite_row(&sqlite_path, owner_scope, &search_mcp_keep).is_some());
    assert!(read_global_state_sqlite_row(&sqlite_path, owner_scope, &viz_del).is_none());

    // Array rows updated (including emptied row staying as `[]`).
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "pinned-thread-ids").as_deref(),
        Some(json!([keep_id]).to_string().as_str())
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "pinnedThreadIds").as_deref(),
        Some(json!([keep_id]).to_string().as_str())
    );
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "projectless-thread-ids").as_deref(),
        Some("[]")
    );
    assert_eq!(
        read_global_state_sqlite_row(
            &sqlite_path,
            owner_scope,
            "app-server-pinned-thread-order-v1"
        )
        .as_deref(),
        Some(json!([keep_id]).to_string().as_str())
    );
    assert_eq!(
        read_global_state_sqlite_row(
            &sqlite_path,
            "global",
            "electron-owner-value:app-server-migrated-pinned-thread-ids-by-host:owner-1"
        )
        .as_deref(),
        Some(json!({ r"local:C:\work": [keep_id] }).to_string().as_str())
    );

    // Container rows updated (emptied row stays as `{}`; non-key prose values untouched).
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, "global", "thread-project-assignments")
            .as_deref(),
        Some("{}")
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &read_global_state_sqlite_row(&sqlite_path, "global", "electron-thread-read-state-v1")
                .unwrap()
        )
        .unwrap(),
        json!({
            "version": 1,
            "unreadByIdentity": { "id-1": { "local:host-1": [keep_id] } }
        })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &read_global_state_sqlite_row(&sqlite_path, "atom", "prompt-history").unwrap()
        )
        .unwrap(),
        json!({
            keep_id: [{"markdown": format!("do not modify prose mentioning {del_id} or local:{del_id}")}]
        })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &read_global_state_sqlite_row(&sqlite_path, owner_scope, "thread-descriptions-v1")
                .unwrap()
        )
        .unwrap(),
        json!({ keep_id: format!("follows up on {del_id}") })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &read_global_state_sqlite_row(
                &sqlite_path,
                owner_scope,
                "heartbeat-thread-permissions-by-id"
            )
            .unwrap()
        )
        .unwrap(),
        json!({ keep_id: {"approvalPolicy": "on-request"} })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &read_global_state_sqlite_row(
                &sqlite_path,
                owner_scope,
                "thread-user-activity-times-v1"
            )
            .unwrap()
        )
        .unwrap(),
        json!({ format!(r#"["local","{keep_id}"]"#): 2000 })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            &read_global_state_sqlite_row(&sqlite_path, owner_scope, "recent-workspace-files-v3")
                .unwrap()
        )
        .unwrap(),
        json!({ format!(r#"["local","local:{keep_id}","win32:/mnt/c/work"]"#): ["b.rs"] })
    );
    // Non-key string value in `client-thread-bindings-v1` must not be modified.
    assert_eq!(
        read_global_state_sqlite_row(&sqlite_path, owner_scope, "client-thread-bindings-v1")
            .as_deref(),
        Some(bindings_value.as_str())
    );

    // Calling again with same ID is a no-op and does not invoke backup_path.
    let second = remove_thread_ids_from_global_state(
        &root,
        &[del_id.to_string()],
        |_| -> Result<PathBuf, String> { panic!("backup must not run on no-op") },
    )
    .unwrap();
    assert_eq!(second, 0);

    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn remove_thread_ids_from_global_state_falls_back_to_json_when_sqlite_absent() {
    let root = unique_sessions_dir("remove-thread-ids-json-fallback");
    fs::create_dir_all(&root).unwrap();
    let json_path = root.join(GLOBAL_STATE_FILE_NAME);
    let backup_path = root.join("backup.json");
    let original = json!({
        "pinned-thread-ids": ["local:del-1", "keep-1"],
        "prompt-history": {
            "del-1": [{"markdown": "gone"}],
            "keep-1": [{"markdown": "mentions del-1 in text"}]
        }
    })
    .to_string();
    fs::write(&json_path, &original).unwrap();

    let removed =
        remove_thread_ids_from_global_state(&root, &["del-1".to_string()], |resolved_path| {
            assert_eq!(resolved_path, json_path.as_path());
            Ok(backup_path.clone())
        })
        .unwrap();
    let updated: Value = serde_json::from_str(&fs::read_to_string(&json_path).unwrap()).unwrap();
    let backed_up = fs::read_to_string(&backup_path).unwrap();

    fs::remove_dir_all(&root).unwrap();

    assert_eq!(removed, 2);
    assert_eq!(backed_up, original);
    assert_eq!(
        updated,
        json!({
            "pinned-thread-ids": ["keep-1"],
            "prompt-history": {
                "keep-1": [{"markdown": "mentions del-1 in text"}]
            }
        })
    );
}
