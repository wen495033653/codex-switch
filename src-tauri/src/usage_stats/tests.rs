use super::*;
use super::{bills::*, db::*, model::*, pricing::*, records::*, sources::*};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write as _,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const T0: &str = "2026-06-15T00:00:00Z";

fn temp_root(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    env::temp_dir().join(format!("codex-switch-usage-stats-{name}-{stamp}"))
}

fn write_rollout(codex_home: &Path, name: &str, lines: &[String]) -> PathBuf {
    let dir = codex_home
        .join("sessions")
        .join("2026")
        .join("06")
        .join("15");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-{name}.jsonl"));
    fs::write(
        &path,
        lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>(),
    )
    .unwrap();
    path
}

fn append_lines(path: &Path, lines: &[String]) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
}

fn session_meta_line(timestamp: &str, thread_id: &str, provider: &str) -> String {
    json!({
        "timestamp": timestamp,
        "type": "session_meta",
        "payload": { "id": thread_id, "model_provider": provider, "timestamp": timestamp }
    })
    .to_string()
}

fn turn_context_line(timestamp: &str, turn_id: &str, model: &str) -> String {
    json!({
        "timestamp": timestamp,
        "type": "turn_context",
        "payload": { "turn_id": turn_id, "model": model }
    })
    .to_string()
}

fn thread_settings_line(timestamp: &str, model: &str, provider: &str, tier: Value) -> String {
    json!({
        "timestamp": timestamp,
        "type": "event_msg",
        "payload": {
            "type": "thread_settings_applied",
            "thread_settings": {
                "model": model,
                "model_provider_id": provider,
                "service_tier": tier
            }
        }
    })
    .to_string()
}

fn record_line(
    timestamp: &str,
    response_id: &str,
    thread_id: &str,
    input: u64,
    cached: u64,
    output: u64,
) -> String {
    json!({
        "timestamp": timestamp,
        "type": "token_usage_record",
        "payload": {
            "thread_id": thread_id,
            "turn_id": "turn",
            "session_id": thread_id,
            "response_id": response_id,
            "usage": {
                "input_tokens": input,
                "cached_input_tokens": cached,
                "cache_write_input_tokens": 0,
                "output_tokens": output,
                "reasoning_output_tokens": output / 2,
                "total_tokens": input + output
            }
        }
    })
    .to_string()
}

fn subscription_session(timestamp: &str, thread_id: &str, model: &str) -> Vec<String> {
    vec![
        session_meta_line(timestamp, thread_id, PROVIDER_SUBSCRIPTION),
        turn_context_line(timestamp, "turn-1", model),
    ]
}

fn stats(db_path: &Path, codex_home: &Path, now: &str) -> Value {
    usage_stats_get_for_scan_sources(db_path, &[main_usage_scan_source(codex_home)], now).unwrap()
}

fn attribute(db_path: &Path, owner_type: &str, owner_id: &str, provider: &str, at: &str) {
    record_attribution_at(db_path, owner_type, owner_id, provider, at).unwrap();
}

fn window<'a>(response: &'a Value, owner_map: &str, owner_id: &str, name: &str) -> &'a Value {
    response
        .get(owner_map)
        .and_then(|map| map.get(owner_id))
        .and_then(|owner| owner.get(name))
        .unwrap_or_else(|| panic!("missing {owner_map}.{owner_id}.{name} in {response}"))
}

fn total_tokens(response: &Value, owner_map: &str, owner_id: &str, name: &str) -> u64 {
    window(response, owner_map, owner_id, name)["total_tokens"]
        .as_u64()
        .unwrap()
}

fn record_count(db_path: &Path) -> i64 {
    Connection::open(db_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM usage_records", [], |row| row.get(0))
        .unwrap()
}

fn usage(input: u64, cached: u64, cache_write: u64, output: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        cached_input_tokens: cached,
        cache_write_input_tokens: cache_write,
        output_tokens: output,
        reasoning_output_tokens: 0,
        total_tokens: input + output,
    }
}

fn assert_cost(cost: &EstimatedCost, expected_usd: f64, label: &str) {
    assert_eq!(cost.price_label, label);
    let actual = cost.cost_usd.expect("priced");
    assert!(
        (actual - expected_usd).abs() < 1e-9,
        "expected {expected_usd}, got {actual}"
    );
}

#[test]
fn flattened_fork_and_original_bill_the_same_owner_once_in_either_order() {
    // The producer test compares the actual archive import against these exact events.
    let fork = include_str!("../session_manager/fixtures/flattened-usage.jsonl");
    let original = [
        session_meta_line("2026-06-15T01:00:00Z", "parent", "openai"),
        turn_context_line("2026-06-15T01:00:01Z", "turn-parent", "gpt-6.2-sol"),
        record_line(
            "2026-06-15T01:00:02Z",
            "response-parent",
            "parent",
            300_000,
            0,
            0,
        ),
    ];
    for fork_first in [false, true] {
        let root = temp_root("fork-billing");
        let db = root.join("usage.sqlite");
        let home = root.join("codex");
        attribute(
            &db,
            OWNER_TYPE_SUBSCRIPTION,
            "sub-a",
            PROVIDER_SUBSCRIPTION,
            T0,
        );
        attribute(&db, OWNER_TYPE_API_PROFILE, "api-b", PROVIDER_API, T0);
        for is_fork in [fork_first, !fork_first] {
            if is_fork {
                fs::create_dir_all(home.join("sessions")).unwrap();
                fs::write(home.join("sessions/rollout-child.JSONL"), fork).unwrap();
            } else {
                write_rollout(&home, "parent", &original);
            }
            let totals = stats(&db, &home, "2026-06-15T02:00:00Z");
            assert_eq!(
                total_tokens(&totals, "subscriptions", "sub-a", "all"),
                300_000
            );
        }
        assert_eq!(record_count(&db), 2);
        let connection = Connection::open(&db).unwrap();
        for (id, owner, price) in [("parent", "sub-a", 0.60), ("child", "api-b", 1.20)] {
            let (thread, account, cost): (String,String,f64) = connection.query_row(
                "SELECT thread_id,owner_id,estimated_cost_usd FROM usage_records WHERE response_id=?1",
                [format!("response-{id}")], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
            assert_eq!(thread, id);
            assert_eq!(account, owner);
            assert_close(cost, price);
        }
        drop(connection);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn records_carry_the_settings_in_effect_and_leave_an_unfinished_line() {
    let root = temp_root("reader");
    let codex_home = root.join("codex");
    let path = write_rollout(
        &codex_home,
        "reader",
        &[
            session_meta_line("2026-06-15T01:00:00Z", "thread-a", "openai"),
            thread_settings_line(
                "2026-06-15T01:00:01Z",
                "gpt-6-astra",
                "openai",
                json!("priority"),
            ),
            // A compaction request is recorded before its turn's turn_context.
            record_line(
                "2026-06-15T01:00:02Z",
                "resp-compact",
                "thread-a",
                300,
                0,
                10,
            ),
            turn_context_line("2026-06-15T01:00:03Z", "turn-2", "gpt-5.6-sol"),
            record_line("2026-06-15T01:00:04Z", "resp-1", "thread-a", 100, 40, 20),
        ],
    );
    let unfinished = record_line("2026-06-15T01:00:05Z", "resp-2", "thread-a", 50, 0, 5);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&unfinished.as_bytes()[..30])
        .unwrap();

    let first = read_new_records(&path, None).unwrap();
    let summary = first
        .records
        .iter()
        .map(|record| {
            (
                record.response_id.as_str(),
                record.model.as_str(),
                record.provider.as_str(),
                record.service_tier.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        vec![
            ("resp-compact", "gpt-6-astra", "openai", "priority"),
            ("resp-1", "gpt-5.6-sol", "openai", "priority"),
        ]
    );
    assert_eq!(
        first.records[1].usage,
        TokenUsage {
            input_tokens: 100,
            cached_input_tokens: 40,
            cache_write_input_tokens: 0,
            output_tokens: 20,
            reasoning_output_tokens: 10,
            total_tokens: 120,
        }
    );
    assert!(first.skipped.is_empty());
    let complete_len = fs::metadata(&path).unwrap().len() - 30;
    assert_eq!(first.cursor.offset, complete_len);

    // The rest of the line arrives, then the tier goes back to the default (null).
    append_lines(
        &path,
        &[
            unfinished[30..].to_string(),
            thread_settings_line("2026-06-15T01:00:06Z", "gpt-5.6-sol", "openai", Value::Null),
            record_line("2026-06-15T01:00:07Z", "resp-3", "thread-a", 10, 0, 1),
        ],
    );
    let second = read_new_records(&path, Some(&first.cursor)).unwrap();
    assert!(!second.restarted);
    let tiers = second
        .records
        .iter()
        .map(|record| (record.response_id.as_str(), record.service_tier.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(tiers, vec![("resp-2", "priority"), ("resp-3", "")]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unreadable_record_line_is_reported_and_reading_continues() {
    let root = temp_root("bad-line");
    let codex_home = root.join("codex");
    let path = write_rollout(
        &codex_home,
        "bad",
        &[
            session_meta_line("2026-06-15T01:00:00Z", "thread-a", "openai"),
            json!({ "timestamp": "2026-06-15T01:00:01Z", "type": "token_usage_record", "payload": {} })
                .to_string(),
            record_line("2026-06-15T01:00:02Z", "resp-1", "thread-a", 10, 0, 1),
        ],
    );
    let read = read_new_records(&path, None).unwrap();
    assert_eq!(read.records.len(), 1);
    assert_eq!(read.skipped.len(), 1);
    assert!(
        read.skipped[0].reason.contains("response_id"),
        "{:?}",
        read.skipped
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn appended_records_are_read_once_and_a_rewritten_file_is_not_counted_twice() {
    let root = temp_root("incremental");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let mut lines = subscription_session("2026-06-15T01:00:00Z", "thread-a", "gpt-5.6-sol");
    lines.push(record_line(
        "2026-06-15T01:01:00Z",
        "resp-1",
        "thread-a",
        100,
        0,
        20,
    ));
    let path = write_rollout(&codex_home, "a", &lines);

    let first = stats(&db_path, &codex_home, "2026-06-15T02:00:00Z");
    assert_eq!(total_tokens(&first, "subscriptions", "sub-a", "all"), 120);

    append_lines(
        &path,
        &[record_line(
            "2026-06-15T01:02:00Z",
            "resp-2",
            "thread-a",
            200,
            0,
            40,
        )],
    );
    let second = stats(&db_path, &codex_home, "2026-06-15T02:01:00Z");
    assert_eq!(total_tokens(&second, "subscriptions", "sub-a", "all"), 360);

    // Rewritten in place (the provider line changes length): read again from the start, and
    // the records already stored are not added a second time.
    let rewritten = fs::read_to_string(&path)
        .unwrap()
        .replace("\"openai\"", "\"openai-renamed\"");
    fs::write(&path, rewritten).unwrap();
    append_lines(
        &path,
        &[record_line(
            "2026-06-15T01:03:00Z",
            "resp-3",
            "thread-a",
            1,
            0,
            1,
        )],
    );
    let third = stats(&db_path, &codex_home, "2026-06-15T02:02:00Z");
    assert_eq!(total_tokens(&third, "subscriptions", "sub-a", "all"), 360);
    assert_eq!(record_count(&db_path), 3);
    // resp-3 came after the rename, so no attribution matches its provider.
    assert_eq!(
        third["warnings"],
        json!(["1 个 session 缺少 Codex Switch 归属记录，未计入卡片"])
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_response_copied_into_another_rollout_counts_once() {
    let root = temp_root("dedupe");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let mut parent = subscription_session("2026-06-15T01:00:00Z", "thread-parent", "gpt-5.6-sol");
    parent.push(record_line(
        "2026-06-15T01:01:00Z",
        "resp-shared",
        "thread-parent",
        100,
        0,
        10,
    ));
    write_rollout(&codex_home, "parent", &parent);
    // A fork carries the parent's history, then its own responses.
    let mut fork = parent.clone();
    fork.push(record_line(
        "2026-06-15T01:05:00Z",
        "resp-fork",
        "thread-fork",
        50,
        0,
        5,
    ));
    write_rollout(&codex_home, "parent_fork", &fork);

    let response = stats(&db_path, &codex_home, "2026-06-15T02:00:00Z");
    assert_eq!(
        total_tokens(&response, "subscriptions", "sub-a", "all"),
        165
    );
    assert_eq!(
        window(&response, "subscriptions", "sub-a", "all")["session_count"],
        json!(2)
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn compressed_rollouts_are_scanned_on_change_and_deduplicated_against_plain_rollouts() {
    let root = temp_root("compressed");
    let codex_home = root.join("codex");
    let db_path = root.join("usage.sqlite");
    let now = "2026-06-15T02:00:00Z";
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "owner",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let thread_id = "thread-a";
    let mut lines = vec![
        session_meta_line("2026-06-15T01:00:00Z", thread_id, PROVIDER_SUBSCRIPTION),
        thread_settings_line(
            "2026-06-15T01:00:01Z",
            "gpt-6-astra",
            PROVIDER_SUBSCRIPTION,
            json!("priority"),
        ),
        record_line("2026-06-15T01:00:02Z", "resp-1", thread_id, 100, 40, 10),
    ];
    write_rollout(&codex_home, "plain", &lines);
    stats(&db_path, &codex_home, now);
    assert_eq!(record_count(&db_path), 1);

    // An archived compressed copy may contain some responses already read from a plain
    // rollout and some we never saw before.
    lines.push(record_line(
        "2026-06-15T01:00:03Z",
        "resp-2",
        thread_id,
        80,
        30,
        5,
    ));
    let archived = codex_home.join("archived_sessions");
    fs::create_dir_all(&archived).unwrap();
    let path = archived.join("rollout-compressed.jsonl.zst");
    let content = lines.join("\n") + "\n";
    fs::write(
        &path,
        zstd::stream::encode_all(content.as_bytes(), 0).unwrap(),
    )
    .unwrap();
    let second = stats(&db_path, &codex_home, now);
    assert_eq!(record_count(&db_path), 2);
    assert_eq!(total_tokens(&second, "subscriptions", "owner", "all"), 195);

    let connection = Connection::open(&db_path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER compressed_cursor_unchanged BEFORE UPDATE ON rollout_cursors
               WHEN OLD.source_path LIKE '%.jsonl.zst'
               BEGIN SELECT RAISE(ABORT, 'unchanged compressed file was read again'); END;",
        )
        .unwrap();
    assert_eq!(stats(&db_path, &codex_home, now), second);
    connection
        .execute_batch("DROP TRIGGER compressed_cursor_unchanged;")
        .unwrap();

    // If the compressed file changes, streaming from the start recovers the inherited tier
    // for a new response in a later frame while response_id still prevents double-counting.
    let extra = record_line("2026-06-15T01:00:04Z", "resp-3", thread_id, 20, 10, 1) + "\n";
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&zstd::stream::encode_all(extra.as_bytes(), 0).unwrap())
        .unwrap();
    let updated = stats(&db_path, &codex_home, now);
    assert_eq!(record_count(&db_path), 3);
    assert_eq!(total_tokens(&updated, "subscriptions", "owner", "all"), 216);
    let label: String = connection
        .query_row(
            "SELECT price_label FROM usage_records WHERE response_id = 'resp-3'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(label, PRICE_LABEL_FAST_SHORT);
    drop(connection);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn nothing_at_or_before_the_start_is_counted_and_untouched_old_files_stay_unopened() {
    let root = temp_root("counted-after");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let mut lines = subscription_session("2026-06-14T23:00:00Z", "thread-a", "gpt-5.6-sol");
    lines.push(record_line(
        "2026-06-14T23:30:00Z",
        "resp-before",
        "thread-a",
        100,
        0,
        10,
    ));
    lines.push(record_line(T0, "resp-at-start", "thread-a", 100, 0, 10));
    lines.push(record_line(
        "2026-06-15T00:00:01Z",
        "resp-after",
        "thread-a",
        7,
        0,
        3,
    ));
    write_rollout(&codex_home, "active", &lines);
    let old = write_rollout(
        &codex_home,
        "old",
        &[record_line(
            "2026-06-14T10:00:00Z",
            "resp-old",
            "thread-old",
            5,
            0,
            5,
        )],
    );
    let before_start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_781_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(before_start)
        .unwrap();

    let response = stats(&db_path, &codex_home, "2026-06-15T02:00:00Z");
    assert_eq!(total_tokens(&response, "subscriptions", "sub-a", "all"), 10);
    let cursors: i64 = Connection::open(&db_path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM rollout_cursors WHERE source_path = ?1",
            [old.to_string_lossy().to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cursors, 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn each_response_goes_to_the_owner_selected_when_it_ran() {
    let root = temp_root("attribution");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-b",
        PROVIDER_SUBSCRIPTION,
        "2026-06-15T01:30:00Z",
    );
    attribute(&db_path, OWNER_TYPE_API_PROFILE, "api-x", PROVIDER_API, T0);
    // One session spans the account switch; the second switches to API mode midway.
    let mut switching = subscription_session("2026-06-15T01:00:00Z", "thread-a", "gpt-5.6-sol");
    switching.push(record_line(
        "2026-06-15T01:10:00Z",
        "resp-a",
        "thread-a",
        100,
        0,
        0,
    ));
    switching.push(record_line(
        "2026-06-15T01:40:00Z",
        "resp-b",
        "thread-a",
        30,
        0,
        0,
    ));
    write_rollout(&codex_home, "switching", &switching);
    let mut api = subscription_session("2026-06-15T01:00:00Z", "thread-api", "gpt-5.5");
    api.push(thread_settings_line(
        "2026-06-15T01:05:00Z",
        "gpt-5.5",
        PROVIDER_API,
        json!("default"),
    ));
    api.push(record_line(
        "2026-06-15T01:06:00Z",
        "resp-api",
        "thread-api",
        7,
        0,
        0,
    ));
    write_rollout(&codex_home, "api", &api);

    let response = stats(&db_path, &codex_home, "2026-06-15T02:00:00Z");
    assert_eq!(
        total_tokens(&response, "subscriptions", "sub-a", "all"),
        100
    );
    assert_eq!(total_tokens(&response, "subscriptions", "sub-b", "all"), 30);
    assert_eq!(total_tokens(&response, "api_profiles", "api-x", "all"), 7);
    assert_eq!(response["warnings"], json!([]));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn managed_instance_records_use_the_instance_owner() {
    let root = temp_root("instance");
    let db_path = root.join("usage.sqlite");
    let instances = root.join("instances");
    let instance_root = instances.join("account-sub-z");
    fs::create_dir_all(&instance_root).unwrap();
    fs::write(
        instance_root.join(CODEX_APP_INSTANCE_MARKER_FILE),
        json!({ "managedBy": "codex-switch", "kind": "account", "targetId": "sub-z" }).to_string(),
    )
    .unwrap();
    let codex_home = instance_root.join("codex-home");
    let mut lines = subscription_session("2026-06-15T01:00:00Z", "thread-i", "gpt-5.6-sol");
    lines.push(record_line(
        "2026-06-15T01:01:00Z",
        "resp-i",
        "thread-i",
        40,
        0,
        2,
    ));
    write_rollout(&codex_home, "instance", &lines);

    // No attribution rows at all: the marker alone decides the owner.
    open_usage_connection(&db_path, T0).unwrap();
    let sources = managed_instance_usage_scan_sources(&instances).unwrap();
    let response =
        usage_stats_get_for_scan_sources(&db_path, &sources, "2026-06-15T02:00:00Z").unwrap();
    assert_eq!(total_tokens(&response, "subscriptions", "sub-z", "all"), 42);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn windows_are_exact_to_the_second_around_their_starts() {
    let root = temp_root("windows");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    let start = "2026-05-01T00:00:00Z";
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        start,
    );
    let now = "2026-06-15T10:37:21Z";
    let now_seconds = parse_rfc3339_seconds(now).unwrap();
    let starts = UsageWindowStarts::at(now_seconds);
    // Records one second before, at, and after every window start, plus some in whole hours.
    let mut seconds = Vec::new();
    for window_start in [starts.today, starts.days_7, starts.days_30] {
        seconds.extend([
            window_start - 1,
            window_start,
            window_start + 1,
            window_start + 7_200,
        ]);
    }
    seconds.push(now_seconds - 5);
    let mut lines = subscription_session("2026-05-10T00:00:00Z", "thread-a", "gpt-5.6-sol");
    for (index, second) in seconds.iter().enumerate() {
        let timestamp = time::OffsetDateTime::from_unix_timestamp(*second)
            .unwrap()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        lines.push(record_line(
            &timestamp,
            &format!("resp-{index}"),
            "thread-a",
            1 << index,
            0,
            0,
        ));
    }
    write_rollout(&codex_home, "windows", &lines);

    let response = stats(&db_path, &codex_home, now);
    let expected = |from: i64| -> u64 {
        seconds
            .iter()
            .enumerate()
            .filter(|(_, second)| **second >= from)
            .map(|(index, _)| 1u64 << index)
            .sum()
    };
    assert_eq!(
        total_tokens(&response, "subscriptions", "sub-a", "today"),
        expected(starts.today)
    );
    assert_eq!(
        total_tokens(&response, "subscriptions", "sub-a", "days_7"),
        expected(starts.days_7)
    );
    assert_eq!(
        total_tokens(&response, "subscriptions", "sub-a", "days_30"),
        expected(starts.days_30)
    );
    assert_eq!(
        total_tokens(&response, "subscriptions", "sub-a", "all"),
        expected(i64::MIN)
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cards_keep_session_count_last_use_and_per_model_totals() {
    let root = temp_root("shape");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let mut first = subscription_session("2026-06-15T01:00:00Z", "thread-a", "gpt-5.6-sol");
    first.push(record_line(
        "2026-06-15T01:01:00Z",
        "resp-1",
        "thread-a",
        100,
        60,
        10,
    ));
    first.push(turn_context_line(
        "2026-06-15T01:02:00Z",
        "turn-2",
        "gpt-6-astra",
    ));
    first.push(record_line(
        "2026-06-15T01:03:00Z",
        "resp-2",
        "thread-a",
        50,
        0,
        5,
    ));
    write_rollout(&codex_home, "first", &first);
    let mut second = subscription_session("2026-06-15T01:10:00Z", "thread-b", "gpt-5.6-sol");
    second.push(record_line(
        "2026-06-15T01:11:00Z",
        "resp-3",
        "thread-b",
        10,
        0,
        1,
    ));
    write_rollout(&codex_home, "second", &second);

    let response = stats(&db_path, &codex_home, "2026-06-15T02:00:00Z");
    let all = window(&response, "subscriptions", "sub-a", "all");
    assert_eq!(all["session_count"], json!(2));
    assert_eq!(all["last_used"], json!("2026-06-15T01:11:00Z"));
    assert_eq!(all["input_tokens"], json!(160));
    assert_eq!(all["cached_input_tokens"], json!(60));
    assert_eq!(all["output_tokens"], json!(16));
    assert_eq!(
        all["pricing_contexts"],
        json!({ "standard_short_context": 3 })
    );
    let sol = &all["by_model"]["gpt-5.6-sol"];
    assert_eq!(sol["total_tokens"], json!(121));
    assert_eq!(sol["session_count"], json!(2));
    // (40 × $4 + 60 × $0.40 + 10 × $20 + 10 × $4 + 1 × $20) / 1M
    let sol_cost = sol["estimated_cost_usd"].as_f64().unwrap();
    assert!((sol_cost - 0.000_444).abs() < 1e-12, "{sol_cost}");
    assert_eq!(all["by_model"]["gpt-6-astra"]["total_tokens"], json!(55));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_write_rolls_back_the_whole_refresh() {
    let root = temp_root("rollback");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let mut a = subscription_session("2026-06-15T01:00:00Z", "thread-a", "gpt-5.6-sol");
    a.push(record_line(
        "2026-06-15T01:01:00Z",
        "resp-a",
        "thread-a",
        100,
        0,
        20,
    ));
    write_rollout(&codex_home, "a", &a);
    let mut b = subscription_session("2026-06-15T01:00:00Z", "thread-b", "gpt-5.6-sol");
    b.push(record_line(
        "2026-06-15T01:02:00Z",
        "resp-b",
        "thread-b",
        80,
        0,
        20,
    ));
    write_rollout(&codex_home, "b", &b);
    Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            r#"
            CREATE TRIGGER fail_rollout_b BEFORE INSERT ON rollout_cursors
            WHEN NEW.source_path LIKE '%rollout-b%'
            BEGIN SELECT RAISE(ABORT, 'forced failure'); END;
            "#,
        )
        .unwrap();
    let error = usage_stats_get_for_scan_sources(
        &db_path,
        &[main_usage_scan_source(&codex_home)],
        "2026-06-15T02:00:00Z",
    )
    .unwrap_err();
    assert!(error.contains("forced failure"), "{error}");
    assert_eq!(record_count(&db_path), 0);

    Connection::open(&db_path)
        .unwrap()
        .execute_batch("DROP TRIGGER fail_rollout_b")
        .unwrap();
    let recovered = stats(&db_path, &codex_home, "2026-06-15T02:01:00Z");
    assert_eq!(
        total_tokens(&recovered, "subscriptions", "sub-a", "all"),
        220
    );
    fs::remove_dir_all(root).unwrap();
}

fn create_legacy_database(db_path: &Path) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    Connection::open(db_path)
        .unwrap()
        .execute_batch(
            r#"
            CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO meta VALUES ('stats_started_at', '2026-05-01T00:00:00Z');
            CREATE TABLE attribution (
                id INTEGER PRIMARY KEY AUTOINCREMENT, owner_type TEXT NOT NULL,
                owner_id TEXT NOT NULL, provider TEXT NOT NULL, started_at TEXT NOT NULL,
                started_at_seconds INTEGER NOT NULL
            );
            INSERT INTO attribution(owner_type, owner_id, provider, started_at, started_at_seconds)
            VALUES ('subscription', 'sub-a', 'openai', '2026-05-01T00:00:00Z', 1777593600);
            CREATE TABLE session_usage (
                session_id TEXT PRIMARY KEY, source_path TEXT NOT NULL, owner_type TEXT NOT NULL,
                owner_id TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,
                started_at TEXT NOT NULL, started_at_seconds INTEGER NOT NULL,
                updated_at TEXT NOT NULL, updated_at_seconds INTEGER NOT NULL,
                input_tokens INTEGER NOT NULL, cached_input_tokens INTEGER NOT NULL,
                output_tokens INTEGER NOT NULL, reasoning_output_tokens INTEGER NOT NULL,
                total_tokens INTEGER NOT NULL, model_context_window INTEGER,
                estimated_cost_usd REAL, priced INTEGER NOT NULL, pricing_context TEXT,
                unpriced_reason TEXT, last_scanned_at TEXT NOT NULL
            );
            -- An old session (no events any more) and a recent one with events.
            INSERT INTO session_usage VALUES
                ('s-old', '/old.jsonl', 'subscription', 'sub-a', 'openai', 'gpt-5.5',
                 '2026-05-02T00:00:00Z', 1777680000, '2026-05-02T01:00:00Z', 1777683600,
                 1000000, 0, 100000, 0, 1100000, 258400, 8.0, 1, 'standard_short_context', NULL,
                 '2026-06-14T12:00:00Z'),
                ('s-new', '/new.jsonl', 'subscription', 'sub-a', 'openai', 'gpt-6-astra',
                 '2026-06-10T00:00:00Z', 1781049600, '2026-06-14T11:00:00Z', 1781434800,
                 3000, 1000, 300, 0, 3300, 486400, NULL, 0, NULL, 'missing_model_price',
                 '2026-06-14T12:00:00Z');
            CREATE TABLE session_token_events (
                source_path TEXT NOT NULL, event_index INTEGER NOT NULL,
                timestamp_seconds INTEGER NOT NULL, input_tokens INTEGER NOT NULL,
                cached_input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
                reasoning_output_tokens INTEGER NOT NULL, total_tokens INTEGER NOT NULL,
                PRIMARY KEY(source_path, event_index)
            ) WITHOUT ROWID;
            -- 2026-06-10T00:00Z and 2026-06-14T11:00Z; an event of an unindexed file is ignored.
            INSERT INTO session_token_events VALUES
                ('/new.jsonl', 0, 1781049600, 1000, 0, 100, 0, 1100),
                ('/new.jsonl', 1, 1781434800, 2000, 1000, 200, 0, 2200),
                ('/unindexed.jsonl', 0, 1781434800, 9, 0, 9, 0, 18);
            CREATE TABLE session_scan_state (
                source_path TEXT PRIMARY KEY, modified_nanos INTEGER NOT NULL,
                file_size INTEGER NOT NULL, scan_scope TEXT NOT NULL, session_id TEXT NOT NULL,
                outcome TEXT NOT NULL, last_scanned_at TEXT NOT NULL
            );
            INSERT INTO session_scan_state VALUES
                ('/new.jsonl', 0, 0, '', 's-new', 'indexed', '2026-06-14T12:00:00Z'),
                ('/old.jsonl', 0, 0, '', 's-old', 'indexed', '2026-06-01T00:00:00Z');
            "#,
        )
        .unwrap();
}

#[test]
fn per_session_statistics_are_carried_over_once() {
    let root = temp_root("migration");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    create_legacy_database(&db_path);
    // A response the old statistics already covered (before their last scan) and a new one.
    let mut lines = subscription_session("2026-06-14T10:00:00Z", "s-new", "gpt-6-astra");
    lines.push(record_line(
        "2026-06-14T11:00:00Z",
        "resp-covered",
        "s-new",
        2000,
        1000,
        200,
    ));
    lines.push(record_line(
        "2026-06-14T13:00:00Z",
        "resp-new",
        "s-new",
        500,
        0,
        50,
    ));
    write_rollout(&codex_home, "new", &lines);

    let now = "2026-06-14T14:00:00Z";
    let first = stats(&db_path, &codex_home, now);
    let connection = Connection::open(&db_path).unwrap();
    let counted_after: String = connection
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_RECORDS_COUNTED_AFTER],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(counted_after, "2026-06-14T12:00:00Z");
    // All: both old sessions plus the new response.
    assert_eq!(
        total_tokens(&first, "subscriptions", "sub-a", "all"),
        1_100_000 + 3300 + 550
    );
    // 30 days: the old events of the indexed session plus the new response.
    assert_eq!(
        total_tokens(&first, "subscriptions", "sub-a", "days_30"),
        1100 + 2200 + 550
    );
    let all = window(&first, "subscriptions", "sub-a", "all");
    assert_eq!(all["session_count"], json!(2));
    // gpt-6-astra now has a price, so nothing is unpriced any more.
    assert_eq!(all["priced"], json!(true));
    // Standard short-context prices of the current table: gpt-5.5 1M × $5 + 0.1M × $30, and
    // gpt-6-astra (2000 × $10 + 1000 × $1 + 300 × $50) + the new response (500 × $10 + 50 × $50).
    let expected = 5.0 + 3.0 + (20_000.0 + 1_000.0 + 15_000.0 + 5_000.0 + 2_500.0) / 1e6;
    let cost = all["estimated_cost_usd"].as_f64().unwrap();
    assert!((cost - expected).abs() < 1e-9, "{cost} vs {expected}");
    // The old tables are left as they are.
    let old_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM session_usage", [], |row| row.get(0))
        .unwrap();
    assert_eq!(old_rows, 2);
    drop(connection);

    // Opening again does not carry anything over a second time.
    let again = stats(&db_path, &codex_home, "2026-06-14T14:01:00Z");
    assert_eq!(
        total_tokens(&again, "subscriptions", "sub-a", "all"),
        1_100_000 + 3300 + 550
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn request_cost_uses_the_tier_and_this_requests_context_length() {
    let short = usage(LONG_CONTEXT_THRESHOLD_TOKENS, 72_000, 0, 1_000);
    // 200K × $4 + 72K × $0.40 + 1K × $20
    assert_cost(
        &estimate_request_cost(
            "gpt-5.6-sol",
            &short,
            ServiceTier::Standard,
            OWNER_TYPE_API_PROFILE,
            0,
        ),
        0.8 + 0.0288 + 0.02,
        PRICE_LABEL_STANDARD_SHORT,
    );
    let long = usage(LONG_CONTEXT_THRESHOLD_TOKENS + 1, 0, 0, 0);
    assert_cost(
        &estimate_request_cost(
            "gpt-5.6-sol",
            &long,
            ServiceTier::Standard,
            OWNER_TYPE_API_PROFILE,
            0,
        ),
        272_001.0 * 8.0 / 1e6,
        PRICE_LABEL_STANDARD_LONG,
    );
    // A subscription has only the standard and Fast rates, whatever the length; a response no
    // owner matched is priced as an API request.
    assert_cost(
        &estimate_request_cost(
            "gpt-5.6-sol",
            &long,
            ServiceTier::Standard,
            OWNER_TYPE_SUBSCRIPTION,
            0,
        ),
        272_001.0 * 4.0 / 1e6,
        PRICE_LABEL_STANDARD_SHORT,
    );
    assert_cost(
        &estimate_request_cost(
            "gpt-6-astra",
            &usage(1_000_000, 0, 0, 0),
            ServiceTier::Fast,
            OWNER_TYPE_SUBSCRIPTION,
            0,
        ),
        20.0,
        PRICE_LABEL_FAST_SHORT,
    );
    assert_cost(
        &estimate_request_cost(
            "gpt-5.6-sol",
            &long,
            ServiceTier::Standard,
            OWNER_TYPE_UNATTRIBUTED,
            0,
        ),
        272_001.0 * 8.0 / 1e6,
        PRICE_LABEL_STANDARD_LONG,
    );
    assert_cost(
        &estimate_request_cost(
            "gpt-6-astra",
            &usage(1_000_000, 0, 0, 0),
            ServiceTier::Fast,
            OWNER_TYPE_API_PROFILE,
            0,
        ),
        40.0,
        PRICE_LABEL_FAST_LONG,
    );
    assert_cost(
        &estimate_request_cost(
            "gpt-6-astra",
            &usage(100, 0, 0, 10),
            ServiceTier::Fast,
            OWNER_TYPE_API_PROFILE,
            0,
        ),
        (100.0 * 20.0 + 10.0 * 100.0) / 1e6,
        PRICE_LABEL_FAST_SHORT,
    );
    // Cache writes are part of the input and priced on their own.
    assert_cost(
        &estimate_request_cost(
            "gpt-6-sol",
            &usage(1_000, 200, 300, 0),
            ServiceTier::Standard,
            OWNER_TYPE_API_PROFILE,
            0,
        ),
        (500.0 * 2.0 + 200.0 * 0.2 + 300.0 * 2.5) / 1e6,
        PRICE_LABEL_STANDARD_SHORT,
    );
    // gpt-5.4-mini has one price whatever the length.
    assert_cost(
        &estimate_request_cost(
            "gpt-5.4-mini",
            &long,
            ServiceTier::Standard,
            OWNER_TYPE_API_PROFILE,
            0,
        ),
        272_001.0 * 0.75 / 1e6,
        PRICE_LABEL_STANDARD_SHORT,
    );
}

#[test]
fn new_model_prices_match_openai_standard_and_fast_rates() {
    // USD per million: input, cached input, 30-minute cache write, output.
    let astra = [
        [8.0, 0.4, 10.0, 40.0],
        [16.0, 0.8, 20.0, 60.0],
        [16.0, 0.8, 20.0, 80.0],
        [32.0, 1.6, 40.0, 120.0],
    ];
    let cases = [
        ("gpt-6.3-astra", astra),
        ("gpt-6.2-astra", astra),
        (
            "gpt-6.2-sol",
            [
                [2.0, 0.1, 2.5, 10.0],
                [4.0, 0.2, 5.0, 15.0],
                [4.0, 0.2, 5.0, 20.0],
                [8.0, 0.4, 10.0, 30.0],
            ],
        ),
        (
            "gpt-6.1-terra",
            [
                [1.0, 0.05, 1.25, 5.0],
                [2.0, 0.1, 2.5, 7.5],
                [2.0, 0.1, 2.5, 10.0],
                [4.0, 0.2, 5.0, 15.0],
            ],
        ),
    ];
    let forms = [
        (ServiceTier::Standard, 272_000, PRICE_LABEL_STANDARD_SHORT),
        (ServiceTier::Standard, 272_001, PRICE_LABEL_STANDARD_LONG),
        (ServiceTier::Fast, 272_000, PRICE_LABEL_FAST_SHORT),
        (ServiceTier::Fast, 272_001, PRICE_LABEL_FAST_LONG),
    ];
    for (model, rates) in cases {
        for ((tier, input, label), [fresh, cached, write, output]) in forms.into_iter().zip(rates) {
            let cost = estimate_request_cost(
                model,
                &usage(input, 100_000, 20_000, 10_000),
                tier,
                OWNER_TYPE_API_PROFILE,
                0,
            );
            assert_cost(
                &cost,
                ((input - 120_000) as f64 * fresh
                    + 100_000.0 * cached
                    + 20_000.0 * write
                    + 10_000.0 * output)
                    / 1e6,
                label,
            );
        }
    }
    // ChatGPT sign-in: a long request is still priced at short-context rates, and a cache
    // write is an ordinary non-cached input token.
    let subscription = estimate_request_cost(
        "GPT-6.3 Astra",
        &usage(320_000, 100_000, 20_000, 10_000),
        ServiceTier::Standard,
        OWNER_TYPE_SUBSCRIPTION,
        0,
    );
    assert_cost(&subscription, 2.2, PRICE_LABEL_STANDARD_SHORT);
    assert_eq!(subscription.prices.unwrap().cache_write, Some(8.0));
}

#[test]
fn ultrafast_prices_use_the_model_context_and_response_date() {
    let tier = ServiceTier::from_setting("ultrafast");
    assert_eq!(tier, ServiceTier::Ultrafast);
    let cutoff = parse_rfc3339_seconds("2027-03-01T08:00:00Z").unwrap();
    // USD per million: input, cached input, 30-minute cache write, output.
    let cases = [
        (
            "gpt-6.2-sol",
            cutoff - 1,
            [[6.0, 0.30, 7.5, 30.0], [12.0, 0.60, 15.0, 45.0]],
        ),
        (
            "gpt-6.2-sol",
            cutoff,
            [[12.0, 0.60, 15.0, 60.0], [24.0, 1.20, 30.0, 90.0]],
        ),
        (
            "gpt-6.2-astra",
            cutoff - 1,
            [[24.0, 1.20, 30.0, 120.0], [48.0, 2.40, 60.0, 180.0]],
        ),
        (
            "gpt-6.2-astra",
            cutoff,
            [[48.0, 2.40, 60.0, 240.0], [96.0, 4.80, 120.0, 360.0]],
        ),
        (
            "gpt-6-astra",
            cutoff - 1,
            [[60.0, 6.0, 75.0, 300.0], [120.0, 12.0, 150.0, 450.0]],
        ),
        (
            "gpt-6.1-sol",
            cutoff - 1,
            [[12.0, 0.60, 15.0, 60.0], [24.0, 1.20, 30.0, 90.0]],
        ),
    ];
    let forms = [
        (272_000, PRICE_LABEL_ULTRAFAST_SHORT),
        (272_001, PRICE_LABEL_ULTRAFAST_LONG),
    ];
    for (model, when, rates) in cases {
        for ((input, label), [fresh, cached, write, output]) in forms.into_iter().zip(rates) {
            let cost = estimate_request_cost(
                model,
                &usage(input, 100_000, 20_000, 10_000),
                tier,
                OWNER_TYPE_API_PROFILE,
                when,
            );
            assert_cost(
                &cost,
                ((input - 120_000) as f64 * fresh
                    + 100_000.0 * cached
                    + 20_000.0 * write
                    + 10_000.0 * output)
                    / 1e6,
                label,
            );
        }
    }
    // Dollar estimates are not included-usage charges. No long-context or cache-write premium
    // applies to a request by a signed-in subscriber.
    let subscription = estimate_request_cost(
        "gpt-6.2-sol",
        &usage(320_000, 100_000, 20_000, 10_000),
        tier,
        OWNER_TYPE_SUBSCRIPTION,
        cutoff - 1,
    );
    assert_cost(&subscription, 1.65, PRICE_LABEL_ULTRAFAST_SHORT);
    assert_eq!(subscription.prices.unwrap().cache_write, Some(6.0));
}

#[test]
fn auto_review_waiver_requires_chatgpt_sign_in_and_known_effective_date() {
    let usage = usage(50, 10, 3, 5);
    let cutoff = parse_rfc3339_seconds("2026-10-07T00:00:00Z").unwrap();
    let estimate = |owner, when| {
        estimate_request_cost(AUTO_REVIEW_MODEL, &usage, ServiceTier::Other, owner, when)
    };
    assert_cost(
        &estimate(OWNER_TYPE_SUBSCRIPTION, cutoff),
        0.0,
        PRICE_LABEL_AUTO_REVIEW_FREE,
    );
    for (owner, when) in [
        (OWNER_TYPE_SUBSCRIPTION, cutoff - 1),
        (OWNER_TYPE_API_PROFILE, cutoff),
        (OWNER_TYPE_UNATTRIBUTED, cutoff),
    ] {
        assert_eq!(
            estimate(owner, when).price_label,
            UNPRICED_MISSING_MODEL_PRICE
        );
    }
}

#[test]
fn missing_prices_leave_the_request_unpriced_with_the_reason() {
    let long = usage(LONG_CONTEXT_THRESHOLD_TOKENS + 1, 0, 0, 0);
    let cases = [
        (
            "gpt-5.5",
            long.clone(),
            ServiceTier::Fast,
            UNPRICED_MISSING_TIER_PRICE,
        ),
        (
            "gpt-5.6-sol",
            usage(10, 0, 0, 0),
            ServiceTier::from_setting("flex"),
            UNPRICED_MISSING_TIER_PRICE,
        ),
        (
            "gpt-6.3-astra",
            usage(10, 0, 0, 0),
            ServiceTier::Ultrafast,
            UNPRICED_MISSING_TIER_PRICE,
        ),
        (
            "gpt-6.1-terra",
            usage(10, 0, 0, 0),
            ServiceTier::Ultrafast,
            UNPRICED_MISSING_TIER_PRICE,
        ),
        (
            "codex-auto-review",
            usage(10, 0, 0, 0),
            ServiceTier::Standard,
            UNPRICED_MISSING_MODEL_PRICE,
        ),
        (
            "gpt-5.5",
            usage(10, 0, 5, 0),
            ServiceTier::Standard,
            UNPRICED_MISSING_CACHE_WRITE_PRICE,
        ),
    ];
    for (model, usage, tier, reason) in cases {
        let cost = estimate_request_cost(model, &usage, tier, OWNER_TYPE_API_PROFILE, 0);
        assert_eq!(
            cost,
            EstimatedCost {
                cost_usd: None,
                price_label: reason,
                prices: None
            },
            "{model}"
        );
    }
    assert_eq!(ServiceTier::from_setting("priority"), ServiceTier::Fast);
    assert_eq!(ServiceTier::from_setting("fast"), ServiceTier::Fast);
    assert_eq!(ServiceTier::from_setting("default"), ServiceTier::Standard);
    assert_eq!(ServiceTier::from_setting(""), ServiceTier::Standard);
}

fn bills(
    db_path: &Path,
    range: &str,
    owner: Option<(&str, &str)>,
    model: Option<&str>,
    page: u32,
    page_size: u32,
    now: &str,
) -> Value {
    let connection = open_usage_connection(db_path, now).unwrap();
    let query = BillsQuery::new(
        range,
        owner.map(|(owner_type, _)| owner_type),
        owner.map(|(_, owner_id)| owner_id),
        model.map(str::to_string),
        None,
        page,
        page_size,
    )
    .unwrap();
    list_bills(&connection, &query, parse_rfc3339_seconds(now).unwrap()).unwrap()
}

fn response_ids(page: &Value) -> Vec<String> {
    page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["response_id"].as_str().unwrap().to_string())
        .collect()
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "expected {expected}, got {actual}"
    );
}

#[test]
fn the_bill_lists_each_response_with_what_it_was_charged() {
    let root = temp_root("bills");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    attribute(&db_path, OWNER_TYPE_API_PROFILE, "api-x", PROVIDER_API, T0);
    let mut fast = vec![session_meta_line(
        "2026-06-15T01:00:00Z",
        "thread-a",
        "openai",
    )];
    fast.push(thread_settings_line(
        "2026-06-15T01:00:01Z",
        "gpt-6.1-sol",
        "openai",
        json!("priority"),
    ));
    fast.push(record_line(
        "2026-06-15T01:01:00Z",
        "resp-long",
        "thread-a",
        300_000,
        200_000,
        1_000,
    ));
    fast.push(record_line(
        "2026-06-15T01:03:00Z",
        "resp-short",
        "thread-a",
        1_000,
        0,
        10,
    ));
    write_rollout(&codex_home, "fast", &fast);
    let mut api = vec![session_meta_line(
        "2026-06-15T01:00:00Z",
        "thread-api",
        "api",
    )];
    api.push(turn_context_line(
        "2026-06-15T01:00:01Z",
        "turn-1",
        "gpt-5.5",
    ));
    api.push(record_line(
        "2026-06-15T01:02:00Z",
        "resp-api",
        "thread-api",
        100,
        0,
        10,
    ));
    write_rollout(&codex_home, "api", &api);
    let mut other = vec![session_meta_line(
        "2026-06-15T01:00:00Z",
        "thread-o",
        "custom",
    )];
    other.push(turn_context_line(
        "2026-06-15T01:00:01Z",
        "turn-1",
        "codex-auto-review",
    ));
    other.push(record_line(
        "2026-06-15T01:04:00Z",
        "resp-other",
        "thread-o",
        50,
        0,
        5,
    ));
    write_rollout(&codex_home, "other", &other);
    let now = "2026-06-15T02:00:00Z";
    stats(&db_path, &codex_home, now);

    let all = bills(&db_path, "all", None, None, 1, 50, now);
    assert_eq!(
        response_ids(&all),
        ["resp-other", "resp-short", "resp-api", "resp-long"]
    );
    let long_cost = estimate_request_cost(
        "gpt-6.1-sol",
        &TokenUsage {
            input_tokens: 300_000,
            cached_input_tokens: 200_000,
            cache_write_input_tokens: 0,
            output_tokens: 1_000,
            reasoning_output_tokens: 500,
            total_tokens: 301_000,
        },
        ServiceTier::Fast,
        OWNER_TYPE_SUBSCRIPTION,
        0,
    );
    assert_eq!(long_cost.price_label, PRICE_LABEL_FAST_SHORT);
    let long = &all["records"][3];
    assert_eq!(long["price_label"], PRICE_LABEL_FAST_SHORT);
    assert_eq!(long["fresh_input_tokens"], 100_000);
    assert_eq!(long["owner_type"], OWNER_TYPE_SUBSCRIPTION);
    assert_eq!(long["owner_id"], "sub-a");
    assert_eq!(long["legacy"], false);
    let charges = long["charges"].as_array().unwrap();
    let kinds = charges
        .iter()
        .map(|charge| charge["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["input", "cached_input", "cache_write", "output"]);
    // 300K input on a subscription is still Fast mode at the short-context rate:
    // gpt-6.1-sol $4 / $0.20 / $4 / $20 per 1M (no cache-write premium).
    let prices = charges
        .iter()
        .map(|charge| charge["price_per_million"].as_f64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(prices, [4.0, 0.2, 4.0, 20.0]);
    assert_eq!(charges[0]["tokens"], 100_000);
    assert_eq!(charges[1]["tokens"], 200_000);
    let charged = charges
        .iter()
        .map(|charge| charge["cost_usd"].as_f64().unwrap())
        .sum::<f64>();
    assert_close(charged, long["estimated_cost_usd"].as_f64().unwrap());
    assert_close(
        long["estimated_cost_usd"].as_f64().unwrap(),
        long_cost.cost_usd.unwrap(),
    );
    // gpt-5.5 has no cache-write price; a request without cache writes still has every row.
    let api_charges = all["records"][2]["charges"].as_array().unwrap();
    assert_eq!(api_charges[2]["price_per_million"], Value::Null);
    assert_eq!(api_charges[2]["cost_usd"], 0.0);
    let unpriced = &all["records"][0];
    assert_eq!(unpriced["owner_type"], "");
    assert_eq!(unpriced["price_label"], UNPRICED_MISSING_MODEL_PRICE);
    assert_eq!(unpriced["estimated_cost_usd"], Value::Null);
    assert_eq!(unpriced["charges"], Value::Null);

    let summary = &all["summary"];
    assert_eq!(summary["request_count"], 4);
    assert_eq!(summary["unpriced_count"], 1);
    assert_eq!(summary["input_tokens"], 301_150);
    assert_eq!(summary["cached_input_tokens"], 200_000);
    assert_eq!(summary["fresh_input_tokens"], 101_150);
    let priced_sum = all["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|record| record["estimated_cost_usd"].as_f64())
        .sum::<f64>();
    assert_close(summary["estimated_cost_usd"].as_f64().unwrap(), priced_sum);
    assert_eq!(
        all["owners"],
        json!([
            { "owner_type": OWNER_TYPE_SUBSCRIPTION, "owner_id": "sub-a", "request_count": 2 },
            { "owner_type": "", "owner_id": "", "request_count": 1 },
            { "owner_type": OWNER_TYPE_API_PROFILE, "owner_id": "api-x", "request_count": 1 }
        ])
    );

    let account = bills(
        &db_path,
        "all",
        Some((OWNER_TYPE_SUBSCRIPTION, "sub-a")),
        None,
        1,
        50,
        now,
    );
    assert_eq!(response_ids(&account), ["resp-short", "resp-long"]);
    assert_eq!(
        account["models"],
        json!([{ "model": "gpt-6.1-sol", "request_count": 2 }])
    );
    // The owner list does not follow the model filter, the model list follows the owner.
    let api_model = bills(&db_path, "all", None, Some("gpt-5.5"), 1, 50, now);
    assert_eq!(response_ids(&api_model), ["resp-api"]);
    assert_eq!(api_model["owners"].as_array().unwrap().len(), 3);
    let unattributed = bills(
        &db_path,
        "all",
        Some(("unattributed", "")),
        None,
        1,
        50,
        now,
    );
    assert_eq!(response_ids(&unattributed), ["resp-other"]);
    let second_page = bills(&db_path, "all", None, None, 2, 3, now);
    assert_eq!(response_ids(&second_page), ["resp-long"]);
    assert_eq!(second_page["summary"]["request_count"], 4);
    // 7 days back from 06-22 01:02:30 leaves the two later responses.
    let window = bills(
        &db_path,
        "days_7",
        None,
        None,
        1,
        50,
        "2026-06-22T01:02:30Z",
    );
    assert_eq!(response_ids(&window), ["resp-other", "resp-short"]);

    assert!(BillsQuery::new("week", None, None, None, None, 1, 50).is_err());
    assert!(BillsQuery::new(
        "all",
        Some(OWNER_TYPE_SUBSCRIPTION),
        None,
        None,
        None,
        1,
        50
    )
    .is_err());
    assert!(BillsQuery::new("all", Some("someone"), Some("x"), None, None, 1, 50).is_err());
    assert!(BillsQuery::new("all", None, None, None, None, 0, 50).is_err());
    assert!(BillsQuery::new("all", None, None, None, None, 1, 0).is_err());
    assert!(BillsQuery::new("all", None, None, None, None, 1, 201).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn thread_bills_include_its_archived_requests_across_accounts_and_compose_with_filters() {
    let root = temp_root("thread-bills");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    attribute(&db_path, OWNER_TYPE_API_PROFILE, "api-x", PROVIDER_API, T0);

    let thread_id = "thread-a";
    let mut archived = subscription_session("2026-06-15T01:00:00Z", thread_id, "gpt-6.1-sol");
    archived.extend([
        record_line(
            "2026-06-15T01:01:00Z",
            "before-window",
            thread_id,
            50,
            0,
            10,
        ),
        record_line(
            "2026-06-15T01:03:00Z",
            "on-subscription",
            thread_id,
            100,
            10,
            20,
        ),
        thread_settings_line("2026-06-15T01:04:00Z", "gpt-5.5", PROVIDER_API, Value::Null),
        record_line("2026-06-15T01:05:00Z", "on-api", thread_id, 200, 20, 40),
    ]);
    let archive_dir = codex_home.join("archived_sessions");
    fs::create_dir_all(&archive_dir).unwrap();
    let compressed = zstd::encode_all((archived.join("\n") + "\n").as_bytes(), 1).unwrap();
    fs::write(archive_dir.join("rollout-a.jsonl.zst"), compressed).unwrap();

    let other_id = "thread-a-related";
    let mut other = subscription_session("2026-06-15T01:00:00Z", other_id, "gpt-6.2-astra");
    other.push(record_line(
        "2026-06-15T01:06:00Z",
        "another-thread",
        other_id,
        1_000,
        200,
        100,
    ));
    write_rollout(&codex_home, "other", &other);
    let now = "2026-06-22T01:02:00Z";
    stats(&db_path, &codex_home, now);

    let connection = open_usage_connection(&db_path, now).unwrap();
    let list = |range, thread_id: &str, owner: Option<(&str, &str)>, model: Option<&str>, page| {
        let query = BillsQuery::new(
            range,
            owner.map(|(kind, _)| kind),
            owner.map(|(_, id)| id),
            model.map(str::to_string),
            Some(thread_id.to_string()),
            page,
            1,
        )
        .unwrap();
        list_bills(&connection, &query, parse_rfc3339_seconds(now).unwrap()).unwrap()
    };

    let current = list("days_7", thread_id, None, None, 1);
    assert_eq!(response_ids(&current), ["on-api"]);
    assert_eq!(current["summary"]["request_count"], 2);
    assert_eq!(current["summary"]["total_tokens"], 360);
    assert_eq!(current["records"][0]["thread_id"], thread_id);
    assert_eq!(
        current["owners"],
        json!([
            { "owner_type": OWNER_TYPE_API_PROFILE, "owner_id": "api-x", "request_count": 1 },
            { "owner_type": OWNER_TYPE_SUBSCRIPTION, "owner_id": "sub-a", "request_count": 1 }
        ])
    );
    assert_eq!(
        current["models"],
        json!([
            { "model": "gpt-5.5", "request_count": 1 },
            { "model": "gpt-6.1-sol", "request_count": 1 }
        ])
    );
    let second = list("days_7", thread_id, None, None, 2);
    assert_eq!(response_ids(&second), ["on-subscription"]);
    assert_eq!(second["summary"], current["summary"]);
    let all = list("all", thread_id, None, None, 3);
    assert_eq!(all["summary"]["request_count"], 3);
    assert_eq!(response_ids(&all), ["before-window"]);

    let api_filter = Some((OWNER_TYPE_API_PROFILE, "api-x"));
    let exact = list("all", thread_id, api_filter, Some("gpt-5.5"), 1);
    assert_eq!(response_ids(&exact), ["on-api"]);
    assert_eq!(exact["summary"]["request_count"], 1);
    assert_eq!(
        exact["models"],
        json!([{ "model": "gpt-5.5", "request_count": 1 }])
    );
    assert_eq!(exact["owners"].as_array().unwrap().len(), 2);
    let no_intersection = list("all", thread_id, api_filter, Some("gpt-6.1-sol"), 1);
    assert!(response_ids(&no_intersection).is_empty());
    assert_eq!(no_intersection["summary"]["request_count"], 0);
    let missing = list("all", "thread", None, None, 1);
    assert_eq!(missing["summary"]["request_count"], 0);
    assert!(response_ids(&missing).is_empty());
    assert_eq!(missing["owners"], json!([]));
    assert_eq!(missing["models"], json!([]));
    assert_eq!(
        BillsQuery::new("all", None, None, None, Some(" ".to_string()), 1, 1),
        Err("token 账单会话 ID 不能为空".to_string())
    );
    drop(connection);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prices_are_backfilled_only_where_they_reproduce_the_stored_cost() {
    let root = temp_root("backfill");
    let db_path = root.join("usage.sqlite");
    fs::create_dir_all(&root).unwrap();
    let matching = usage(1_000, 200, 0, 100);
    let matching_cost = estimate_request_cost(
        "gpt-6-sol",
        &matching,
        ServiceTier::Standard,
        OWNER_TYPE_SUBSCRIPTION,
        0,
    );
    {
        let connection = Connection::open(&db_path).unwrap();
        // The usage_records table as 6.0.5 and 6.0.6 created it, without price columns.
        connection
            .execute_batch(
                r#"
                CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                INSERT INTO meta VALUES ('records_counted_after', '2026-06-15T00:00:00Z');
                CREATE TABLE usage_records (
                    response_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,
                    owner_type TEXT NOT NULL, owner_id TEXT NOT NULL, model TEXT NOT NULL,
                    timestamp_seconds INTEGER NOT NULL, input_tokens INTEGER NOT NULL,
                    cached_input_tokens INTEGER NOT NULL, cache_write_input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL, reasoning_output_tokens INTEGER NOT NULL,
                    total_tokens INTEGER NOT NULL, price_label TEXT NOT NULL,
                    estimated_cost_usd REAL
                ) WITHOUT ROWID;
                "#,
            )
            .unwrap();
        let insert = |response_id: &str, label: &str, cost: Option<f64>| {
            connection
                .execute(
                    "INSERT INTO usage_records VALUES (?1, 't', 'subscription', 'sub-a', \
                     'gpt-6-sol', 1781485200, 1000, 200, 0, 100, 0, 1100, ?2, ?3)",
                    rusqlite::params![response_id, label, cost],
                )
                .unwrap();
        };
        insert(
            "resp-match",
            PRICE_LABEL_STANDARD_SHORT,
            matching_cost.cost_usd,
        );
        insert("resp-mismatch", PRICE_LABEL_STANDARD_SHORT, Some(1.0));
        insert("resp-unpriced", UNPRICED_MISSING_TIER_PRICE, None);
    }

    let page = bills(&db_path, "all", None, None, 1, 50, "2026-06-15T02:00:00Z");
    let by_id = |id: &str| {
        page["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["response_id"] == id)
            .unwrap()
            .clone()
    };
    let charged = by_id("resp-match")["charges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|charge| charge["price_per_million"].clone())
        .collect::<Vec<_>>();
    assert_eq!(charged, [json!(2.0), json!(0.2), json!(2.5), json!(10.0)]);
    let mismatch = by_id("resp-mismatch");
    assert_eq!(mismatch["charges"], Value::Null);
    assert_eq!(mismatch["estimated_cost_usd"], 1.0);
    assert_eq!(by_id("resp-unpriced")["charges"], Value::Null);
    // A second open finds the columns and backfills nothing again.
    let again = bills(&db_path, "all", None, None, 1, 50, "2026-06-15T02:00:00Z");
    assert_eq!(again["records"], page["records"]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn records_stored_without_a_price_are_priced_from_their_rollout_once() {
    // sub-a: two Fast requests whose model previously had no price and one Ultrafast request
    // whose tier previously had no price. sub-b: one where the tier still has no price, and one
    // whose rollout is gone.
    let root = temp_root("reprice");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let mut lines = vec![session_meta_line(
        "2026-06-15T01:00:00Z",
        "thread-a",
        "openai",
    )];
    lines.push(thread_settings_line(
        "2026-06-15T01:00:01Z",
        "gpt-6.2-sol",
        "openai",
        json!("ultrafast"),
    ));
    let ultrafast_at = "2026-06-15T01:00:02Z";
    lines.push(record_line(
        ultrafast_at,
        "resp-ultrafast",
        "thread-a",
        247_423,
        247_168,
        327,
    ));
    lines.push(thread_settings_line(
        "2026-06-15T01:00:03Z",
        "gpt-6.3-astra",
        "openai",
        json!("priority"),
    ));
    lines.push(record_line(
        "2026-06-15T01:01:00Z",
        "resp-long",
        "thread-a",
        300_000,
        0,
        100,
    ));
    lines.push(record_line(
        "2026-06-15T01:02:00Z",
        "resp-short",
        "thread-a",
        1_000,
        0,
        10,
    ));
    let path = write_rollout(&codex_home, "reprice", &lines);
    let mut flex = vec![session_meta_line(
        "2026-06-15T01:00:00Z",
        "thread-f",
        "openai",
    )];
    flex.push(thread_settings_line(
        "2026-06-15T01:00:01Z",
        "gpt-6.1-sol",
        "openai",
        json!("flex"),
    ));
    flex.push(record_line(
        "2026-06-15T01:05:00Z",
        "resp-flex",
        "thread-f",
        2_000,
        0,
        20,
    ));
    let flex_path = write_rollout(&codex_home, "flex", &flex);

    // The old price reasons and a cursor at the end of each rollout. The timing backfill is
    // already done, so only a price-table update can cause the files to be read again.
    {
        let mut connection = open_usage_connection(&db_path, "2026-06-15T02:00:00Z").unwrap();
        let transaction = connection.transaction().unwrap();
        let unpriced =
            |response_id: &str, thread_id: &str, timestamp: &str, owner: &str, usage| UsageRecord {
                response_id: response_id.to_string(),
                thread_id: thread_id.to_string(),
                timestamp_seconds: parse_rfc3339_seconds(timestamp).unwrap(),
                owner: OwnerAttribution {
                    owner_type: OWNER_TYPE_SUBSCRIPTION.to_string(),
                    owner_id: owner.to_string(),
                },
                model: "gpt-6.1-sol".to_string(),
                usage,
                service_tier: ServiceTier::Standard,
                cost: EstimatedCost {
                    cost_usd: None,
                    price_label: UNPRICED_MISSING_MODEL_PRICE,
                    prices: None,
                },
                timing: RequestTiming::default(),
            };
        for (rollout, owner) in [(&path, "sub-a"), (&flex_path, "sub-b")] {
            let read = read_new_records(rollout, None).unwrap();
            for record in read.records.iter() {
                let stored = unpriced(
                    &record.response_id,
                    &record.thread_id,
                    "2026-06-15T01:00:00Z",
                    owner,
                    record.usage.clone(),
                );
                let stored = UsageRecord {
                    model: record.model.clone(),
                    timestamp_seconds: record.timestamp_seconds,
                    cost: EstimatedCost {
                        price_label: if record.response_id == "resp-ultrafast" {
                            UNPRICED_MISSING_TIER_PRICE
                        } else {
                            UNPRICED_MISSING_MODEL_PRICE
                        },
                        ..stored.cost
                    },
                    ..stored
                };
                insert_record(&transaction, &stored, true).unwrap();
            }
            let metadata = fs::metadata(rollout).unwrap();
            let stamp = FileStamp {
                modified_nanos: metadata
                    .modified()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos() as i64,
                size: metadata.len(),
            };
            save_cursor(
                &transaction,
                &rollout.to_string_lossy(),
                stamp,
                &read.cursor,
            )
            .unwrap();
        }
        let gone = unpriced(
            "resp-gone",
            "thread-gone",
            "2026-06-15T01:00:30Z",
            "sub-b",
            usage(500, 0, 0, 5),
        );
        insert_record(&transaction, &gone, true).unwrap();
        transaction
            .execute(
                "INSERT INTO meta VALUES ('unpriced_records_checked_for', '2026-11-23')",
                [],
            )
            .unwrap();
        mark_timings_filled(&transaction, "2026-06-15T02:00:00Z").unwrap();
        transaction.commit().unwrap();
        // The earliest record lacks a tier price, not a model price. It too triggers a re-read.
        assert_eq!(
            pending_reprice(&connection).unwrap().unwrap().reread_since,
            parse_rfc3339_seconds(ultrafast_at)
        );
    }

    let response = stats(&db_path, &codex_home, "2026-06-15T03:00:00Z");
    let all = window(&response, "subscriptions", "sub-a", "all");
    // Astra 6.3 Fast, subscription: 301,000 input at 16/M and 110 output at 80/M.
    let fast_cost = (301_000.0 * 16.0 + 110.0 * 80.0) / 1e6;
    // USD: 255 fresh input at 6/M, 247,168 cached input at 0.30/M, 327 output at 30/M.
    let ultrafast_cost = 0.0854904;
    let expected = fast_cost + ultrafast_cost;
    assert_eq!(all["priced"], true, "{all}");
    assert_close(all["estimated_cost_usd"].as_f64().unwrap(), expected);
    assert_eq!(
        all["pricing_contexts"],
        json!({ PRICE_LABEL_FAST_SHORT: 2, PRICE_LABEL_ULTRAFAST_SHORT: 1 })
    );
    assert_eq!(all["total_tokens"], 548_860);
    // Found on a tier without a price: that is its reason now. Not found: its tier is unknown.
    let other = window(&response, "subscriptions", "sub-b", "all");
    assert_eq!(other["priced"], false, "{other}");
    assert_eq!(
        other["unpriced_reasons"],
        json!({ UNPRICED_MISSING_SERVICE_TIER: 1, UNPRICED_MISSING_TIER_PRICE: 1 })
    );
    let connection = Connection::open(&db_path).unwrap();
    for table in ["usage_hourly", "usage_totals"] {
        let unpriced: i64 = connection
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE price_label = ?1"),
                [UNPRICED_MISSING_MODEL_PRICE],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unpriced, 0, "{table}");
        let (count, cost): (i64, f64) = connection
            .query_row(
                &format!(
                    "SELECT record_count, estimated_cost_usd FROM {table} WHERE price_label = ?1"
                ),
                [PRICE_LABEL_ULTRAFAST_SHORT],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 1, "{table}");
        assert_close(cost, ultrafast_cost);
    }
    let checked: String = connection
        .query_row(
            "SELECT value FROM meta WHERE key = 'unpriced_records_checked_for'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(checked, PRICING_UPDATED_AT);
    // A later table reads again from the earliest record a re-read can still price; the one
    // whose rollout is gone, stored before it, no longer counts.
    connection
        .execute(
            "UPDATE meta SET value = '2026-01-01' WHERE key = 'unpriced_records_checked_for'",
            [],
        )
        .unwrap();
    assert_eq!(
        pending_reprice(&connection).unwrap().unwrap().reread_since,
        parse_rfc3339_seconds("2026-06-15T01:05:00Z")
    );
    connection
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'unpriced_records_checked_for'",
            [PRICING_UPDATED_AT],
        )
        .unwrap();
    drop(connection);
    let page = bills(&db_path, "all", None, None, 1, 50, "2026-06-15T03:00:00Z");
    assert_eq!(
        response_ids(&page),
        [
            "resp-flex",
            "resp-short",
            "resp-long",
            "resp-gone",
            "resp-ultrafast"
        ]
    );
    let ultrafast = &page["records"][4];
    assert_eq!(ultrafast["price_label"], PRICE_LABEL_ULTRAFAST_SHORT);
    assert_close(
        ultrafast["estimated_cost_usd"].as_f64().unwrap(),
        ultrafast_cost,
    );
    let charges = ultrafast["charges"].as_array().unwrap();
    for (charge, price) in charges.iter().zip([6.0, 0.30, 6.0, 30.0]) {
        assert_close(charge["price_per_million"].as_f64().unwrap(), price);
    }
    assert_eq!(charges.len(), 4);
    assert_eq!(page["records"][2]["price_label"], PRICE_LABEL_FAST_SHORT);
    assert!(page["records"][2]["charges"].is_array());
    assert_eq!(
        page["records"][3]["price_label"],
        UNPRICED_MISSING_SERVICE_TIER
    );

    // Checked once: the next refresh reads nothing again and changes nothing.
    let again = stats(&db_path, &codex_home, "2026-06-15T03:01:00Z");
    assert_eq!(window(&again, "subscriptions", "sub-a", "all"), all);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn historical_free_auto_reviews_are_priced_without_rollouts() {
    let root = temp_root("auto-review-waiver");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    let now = "2026-11-18T00:00:00Z";
    let cutoff = parse_rfc3339_seconds("2026-10-07T00:00:00Z").unwrap();
    {
        let mut connection = open_usage_connection(&db_path, T0).unwrap();
        let transaction = connection.transaction().unwrap();
        transaction
            .execute(
                "INSERT INTO meta VALUES ('unpriced_records_checked_for', '2026-10-17')",
                [],
            )
            .unwrap();
        for (response_id, owner_type, timestamp_seconds) in [
            ("waived", OWNER_TYPE_SUBSCRIPTION, cutoff),
            ("before", OWNER_TYPE_SUBSCRIPTION, cutoff - 1),
            ("api", OWNER_TYPE_API_PROFILE, cutoff),
            ("legacy:unknown", OWNER_TYPE_SUBSCRIPTION, cutoff),
        ] {
            insert_record(
                &transaction,
                &UsageRecord {
                    response_id: response_id.to_string(),
                    thread_id: "same-thread".to_string(),
                    timestamp_seconds,
                    owner: OwnerAttribution {
                        owner_type: owner_type.to_string(),
                        owner_id: "owner-id".to_string(),
                    },
                    model: AUTO_REVIEW_MODEL.to_string(),
                    usage: usage(50, 10, 0, 5),
                    service_tier: ServiceTier::Other,
                    cost: EstimatedCost {
                        cost_usd: None,
                        price_label: UNPRICED_MISSING_MODEL_PRICE,
                        prices: None,
                    },
                    timing: RequestTiming::default(),
                },
                !response_id.starts_with("legacy:"),
            )
            .unwrap();
        }
        transaction.commit().unwrap();
    }
    let summary = stats(&db_path, &codex_home, now);
    let all = window(&summary, "subscriptions", "owner-id", "all");
    assert_eq!(all["total_tokens"], 110);
    assert_eq!(
        all["pricing_contexts"],
        json!({ PRICE_LABEL_AUTO_REVIEW_FREE: 1 })
    );
    assert_eq!(
        all["unpriced_reasons"],
        json!({ UNPRICED_MISSING_MODEL_PRICE: 1 })
    );

    let page = bills(&db_path, "all", None, None, 1, 50, now);
    let waived = page["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["response_id"] == "waived")
        .unwrap();
    assert_eq!(waived["estimated_cost_usd"], 0.0);
    assert_eq!(waived["price_label"], PRICE_LABEL_AUTO_REVIEW_FREE);
    assert!(waived["charges"]
        .as_array()
        .unwrap()
        .iter()
        .all(|charge| charge["price_per_million"] == 0.0 && charge["cost_usd"] == 0.0));
    assert_eq!(page["summary"]["unpriced_count"], 3);

    let connection = Connection::open(&db_path).unwrap();
    for table in ["usage_hourly", "usage_totals"] {
        let (count, cost): (i64, f64) = connection
            .query_row(
                &format!(
                    "SELECT record_count, estimated_cost_usd FROM {table} WHERE price_label = ?1"
                ),
                [PRICE_LABEL_AUTO_REVIEW_FREE],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, cost), (1, 0.0));
    }
    assert!(pending_reprice(&connection).unwrap().is_none());
    drop(connection);
    assert_eq!(stats(&db_path, &codex_home, now), summary);
    assert_eq!(bills(&db_path, "all", None, None, 1, 50, now), page);
    fs::remove_dir_all(root).unwrap();
}

/// A line laid out the way Codex writes it: `timestamp`, `ordinal`, `type`, then `payload`
/// starting with its `type` (`json!` sorts the keys).
fn written_line(timestamp: &str, kind: &str, payload_type: &str, rest: &str) -> String {
    format!(
        r#"{{"timestamp":"{timestamp}","ordinal":1,"type":"{kind}","payload":{{"type":"{payload_type}"{rest}}}}}"#
    )
}

fn millis(timestamp: &str) -> i64 {
    crate::time_util::parse_rfc3339_millis(timestamp).unwrap()
}

/// A rollout of two timed responses and one (a compaction) with no output item.
fn timed_rollout_lines(thread_id: &str) -> Vec<String> {
    vec![
        session_meta_line("2026-06-15T01:00:00.000Z", thread_id, "openai"),
        turn_context_line("2026-06-15T01:00:00.100Z", "turn-1", "gpt-5.5"),
        written_line(
            "2026-06-15T01:00:01.000Z",
            "response_item",
            "message",
            r#","id":"msg_u","role":"user","content":[]"#,
        ),
        written_line(
            "2026-06-15T01:00:01.500Z",
            "event_msg",
            "token_count",
            r#","info":null"#,
        ),
        // Codex notes each item as completed just before writing it.
        written_line(
            "2026-06-15T01:00:04.000Z",
            "event_msg",
            "item_completed",
            r#","item":{}"#,
        ),
        written_line(
            "2026-06-15T01:00:04.003Z",
            "response_item",
            "reasoning",
            r#","id":"rs_1","summary":[]"#,
        ),
        written_line(
            "2026-06-15T01:00:06.000Z",
            "response_item",
            "custom_tool_call",
            r#","id":"ctc_1","name":"exec","input":"""#,
        ),
        record_line("2026-06-15T01:00:06.400Z", "resp-1", thread_id, 100, 0, 40),
        written_line(
            "2026-06-15T01:00:06.700Z",
            "event_msg",
            "item_completed",
            r#","item":{}"#,
        ),
        written_line(
            "2026-06-15T01:00:07.000Z",
            "response_item",
            "custom_tool_call_output",
            r#","call_id":"ctc_1","output":"ok""#,
        ),
        written_line(
            "2026-06-15T01:00:07.001Z",
            "event_msg",
            "token_count",
            r#","info":null"#,
        ),
        // Laid out otherwise (keys sorted): read through the parsed fallback.
        json!({
            "timestamp": "2026-06-15T01:00:09.000Z",
            "type": "response_item",
            "payload": { "type": "message", "role": "assistant", "content": [] }
        })
        .to_string(),
        record_line("2026-06-15T01:00:10.001Z", "resp-2", thread_id, 120, 0, 30),
        json!({
            "timestamp": "2026-06-15T01:00:11.000Z",
            "type": "compacted",
            "payload": { "message": "" }
        })
        .to_string(),
        record_line("2026-06-15T01:00:12.000Z", "resp-3", thread_id, 50, 0, 5),
    ]
}

#[test]
fn each_response_is_timed_from_the_line_before_its_first_output() {
    let root = temp_root("timing-lines");
    let codex_home = root.join("codex");
    let lines = timed_rollout_lines("thread-t");
    let path = write_rollout(&codex_home, "timed", &lines);

    let read = read_new_records(&path, None).unwrap();
    let timing = read
        .records
        .iter()
        .map(|record| (record.request_started_ms, record.completed_ms))
        .collect::<Vec<_>>();
    assert_eq!(
        timing,
        [
            (
                Some(millis("2026-06-15T01:00:01.500Z")),
                millis("2026-06-15T01:00:06.400Z")
            ),
            (
                Some(millis("2026-06-15T01:00:07.001Z")),
                millis("2026-06-15T01:00:10.001Z")
            ),
            (None, millis("2026-06-15T01:00:12.000Z")),
        ]
    );

    // Read in two parts, split after the first output item: the start carries over.
    let split = write_rollout(&codex_home, "split", &lines[..6]);
    let first = read_new_records(&split, None).unwrap();
    assert!(first.records.is_empty());
    assert!(first.cursor.output_started);
    append_lines(&split, &lines[6..]);
    let second = read_new_records(&split, Some(&first.cursor)).unwrap();
    assert_eq!(
        second.records[0].request_started_ms,
        Some(millis("2026-06-15T01:00:01.500Z"))
    );
    fs::remove_dir_all(root).unwrap();
}

fn write_codex_log(codex_home: &Path, name: &str, rows: &[(&str, &str, &str, &str)]) {
    fs::create_dir_all(codex_home).unwrap();
    let connection = Connection::open(codex_home.join(name)).unwrap();
    connection
        .execute_batch(
            r#"
            CREATE TABLE logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL,
                ts_nanos INTEGER NOT NULL, level TEXT NOT NULL, target TEXT NOT NULL,
                feedback_log_body TEXT, module_path TEXT, file TEXT, line INTEGER,
                thread_id TEXT, process_uuid TEXT, estimated_bytes INTEGER NOT NULL DEFAULT 0
            );
            "#,
        )
        .unwrap();
    for (timestamp, thread_id, target, body) in rows {
        let at = millis(timestamp);
        connection
            .execute(
                "INSERT INTO logs(ts, ts_nanos, level, target, feedback_log_body, thread_id) \
                 VALUES (?1, ?2, 'DEBUG', ?3, ?4, ?5)",
                rusqlite::params![
                    at.div_euclid(1000),
                    at.rem_euclid(1000) * 1_000_000,
                    target,
                    body,
                    thread_id
                ],
            )
            .unwrap();
    }
}

const STREAM_TARGET: &str = "codex_core::stream_events_utils";
const OUTPUT_ADDED: &str =
    r#"session_loop{}:try_run_sampling_request{}: Output item item_type="reasoning" item_id="rs""#;
const OUTPUT_DONE: &str = r#"session_loop{}:receiving_stream:handle_responses{}:handle_output_item_done: Output item item_type="reasoning" item_id="rs""#;

#[test]
fn first_token_times_come_from_the_newest_codex_log() {
    let root = temp_root("timing-log");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    write_rollout(&codex_home, "timed", &timed_rollout_lines("thread-t"));
    // An older log database that would give a different answer.
    write_codex_log(
        &codex_home,
        "logs_1.sqlite",
        &[(
            "2026-06-15T01:00:02.000Z",
            "thread-t",
            STREAM_TARGET,
            OUTPUT_ADDED,
        )],
    );
    write_codex_log(
        &codex_home,
        "logs_2.sqlite",
        &[
            // The previous response's item, before this request was sent.
            (
                "2026-06-15T01:00:01.200Z",
                "thread-t",
                STREAM_TARGET,
                OUTPUT_ADDED,
            ),
            (
                "2026-06-15T01:00:02.000Z",
                "thread-o",
                STREAM_TARGET,
                OUTPUT_ADDED,
            ),
            (
                "2026-06-15T01:00:02.500Z",
                "thread-t",
                "codex_core::session::turn",
                "Output item item_type=\"x\"",
            ),
            (
                "2026-06-15T01:00:03.250Z",
                "thread-t",
                STREAM_TARGET,
                OUTPUT_ADDED,
            ),
            (
                "2026-06-15T01:00:04.003Z",
                "thread-t",
                STREAM_TARGET,
                OUTPUT_DONE,
            ),
        ],
    );

    stats(&db_path, &codex_home, "2026-06-15T01:05:00Z");
    let page = bills(&db_path, "all", None, None, 1, 50, "2026-06-15T01:05:00Z");
    let timing = page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| {
            (
                record["response_id"].as_str().unwrap().to_string(),
                record["duration_ms"].clone(),
                record["first_token_ms"].clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        timing,
        [
            ("resp-3".to_string(), Value::Null, Value::Null),
            ("resp-2".to_string(), json!(3_000), Value::Null),
            ("resp-1".to_string(), json!(4_900), json!(1_750)),
        ]
    );
    fs::remove_dir_all(root).unwrap();
}

/// An `item_completed` line the way Codex writes it: the start of the item after the item.
fn item_completed_line(timestamp: &str, item_type: &str, started: &str) -> String {
    written_line(
        timestamp,
        "event_msg",
        "item_completed",
        &format!(
            r#","thread_id":"thread-r","turn_id":"turn","item":{{"type":"{item_type}","id":"x"}},"started_at_ms":{},"completed_at_ms":{}"#,
            millis(started),
            millis(timestamp)
        ),
    )
}

#[test]
fn first_token_times_come_from_the_rollout_before_the_codex_log() {
    let root = temp_root("timing-rollout");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let thread_id = "thread-r";
    let lines = vec![
        session_meta_line("2026-06-15T01:00:00.000Z", thread_id, "openai"),
        turn_context_line("2026-06-15T01:00:00.100Z", "turn-1", "gpt-5.5"),
        written_line(
            "2026-06-15T01:00:01.000Z",
            "event_msg",
            "token_count",
            r#","info":null"#,
        ),
        // A tool run reported the same way is not model output.
        item_completed_line(
            "2026-06-15T01:00:01.200Z",
            "CommandExecution",
            "2026-06-15T01:00:01.100Z",
        ),
        item_completed_line(
            "2026-06-15T01:00:03.000Z",
            "Reasoning",
            "2026-06-15T01:00:01.800Z",
        ),
        written_line(
            "2026-06-15T01:00:03.001Z",
            "response_item",
            "reasoning",
            r#","id":"rs_1","summary":[]"#,
        ),
        item_completed_line(
            "2026-06-15T01:00:05.000Z",
            "AgentMessage",
            "2026-06-15T01:00:03.500Z",
        ),
        written_line(
            "2026-06-15T01:00:05.001Z",
            "response_item",
            "message",
            r#","id":"msg_a","role":"assistant","content":[]"#,
        ),
        record_line(
            "2026-06-15T01:00:05.500Z",
            "resp-r1",
            thread_id,
            100,
            0,
            400,
        ),
        written_line(
            "2026-06-15T01:00:06.000Z",
            "response_item",
            "message",
            r#","id":"msg_u","role":"user","content":[]"#,
        ),
        // Opens with a tool call: the rollout has no start for it, the Codex log has.
        written_line(
            "2026-06-15T01:00:08.000Z",
            "response_item",
            "custom_tool_call",
            r#","id":"ctc_1","name":"exec","input":"""#,
        ),
        record_line("2026-06-15T01:00:09.000Z", "resp-r2", thread_id, 100, 0, 50),
    ];
    let path = write_rollout(&codex_home, "rollout-first", &lines);
    write_codex_log(
        &codex_home,
        "logs_2.sqlite",
        &[
            (
                "2026-06-15T01:00:02.000Z",
                thread_id,
                STREAM_TARGET,
                OUTPUT_ADDED,
            ),
            (
                "2026-06-15T01:00:07.000Z",
                thread_id,
                STREAM_TARGET,
                OUTPUT_ADDED,
            ),
        ],
    );

    // Read in two parts, split between the reasoning's start and its record: the start carries
    // over in the cursor.
    let first = read_new_records(&path, None).unwrap();
    assert_eq!(
        first.records[0].first_output_ms,
        Some(millis("2026-06-15T01:00:01.800Z"))
    );
    assert_eq!(first.records[1].first_output_ms, None);
    let split = write_rollout(&codex_home, "split-first", &lines[..5]);
    let part = read_new_records(&split, None).unwrap();
    assert_eq!(
        part.cursor.first_output_ms,
        Some(millis("2026-06-15T01:00:01.800Z"))
    );
    append_lines(&split, &lines[5..]);
    let rest = read_new_records(&split, Some(&part.cursor)).unwrap();
    assert_eq!(
        rest.records[0].first_output_ms,
        Some(millis("2026-06-15T01:00:01.800Z"))
    );
    fs::remove_file(&split).unwrap();

    stats(&db_path, &codex_home, "2026-06-15T01:05:00Z");
    let page = bills(&db_path, "all", None, None, 1, 50, "2026-06-15T01:05:00Z");
    let timing = page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| {
            (
                record["response_id"].as_str().unwrap().to_string(),
                record["duration_ms"].clone(),
                record["first_token_ms"].clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        timing,
        [
            // From the Codex log: 01:00:07.000 - 01:00:06.000.
            ("resp-r2".to_string(), json!(3_000), json!(1_000)),
            // From the rollout (01:00:01.800 - 01:00:01.000), not the log's 01:00:02.000.
            ("resp-r1".to_string(), json!(4_500), json!(800)),
        ]
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn records_stored_before_durations_get_them_from_one_reread() {
    let root = temp_root("timing-fill");
    let db_path = root.join("usage.sqlite");
    let codex_home = root.join("codex");
    attribute(
        &db_path,
        OWNER_TYPE_SUBSCRIPTION,
        "sub-a",
        PROVIDER_SUBSCRIPTION,
        T0,
    );
    let path = write_rollout(&codex_home, "timed", &timed_rollout_lines("thread-t"));
    // What the previous version stored: the records without durations, and a cursor at the end.
    {
        let mut connection = open_usage_connection(&db_path, "2026-06-15T01:01:00Z").unwrap();
        let transaction = connection.transaction().unwrap();
        let read = read_new_records(&path, None).unwrap();
        for record in &read.records {
            let owner = OwnerAttribution {
                owner_type: OWNER_TYPE_SUBSCRIPTION.to_string(),
                owner_id: "sub-a".to_string(),
            };
            let cost = estimate_request_cost(
                &record.model,
                &record.usage,
                ServiceTier::Standard,
                &owner.owner_type,
                record.timestamp_seconds,
            );
            let stored = UsageRecord {
                response_id: record.response_id.clone(),
                thread_id: record.thread_id.clone(),
                timestamp_seconds: record.timestamp_seconds,
                owner,
                model: record.model.clone(),
                usage: record.usage.clone(),
                service_tier: ServiceTier::Standard,
                cost,
                timing: RequestTiming::default(),
            };
            insert_record(&transaction, &stored, true).unwrap();
        }
        let metadata = fs::metadata(&path).unwrap();
        let stamp = FileStamp {
            modified_nanos: metadata
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos() as i64,
            size: metadata.len(),
        };
        save_cursor(&transaction, &path.to_string_lossy(), stamp, &read.cursor).unwrap();
        transaction.commit().unwrap();
    }
    let durations = |db_path: &Path| {
        bills(db_path, "all", None, None, 1, 50, "2026-06-15T02:00:00Z")["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| record["duration_ms"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(durations(&db_path), [Value::Null, Value::Null, Value::Null]);

    let before = stats(&db_path, &codex_home, "2026-06-15T02:00:00Z");
    assert_eq!(
        durations(&db_path),
        [Value::Null, json!(3_000), json!(4_900)]
    );
    let filled: String = Connection::open(&db_path)
        .unwrap()
        .query_row(
            "SELECT value FROM meta WHERE key = 'request_rollout_first_tokens_filled'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(filled, "2026-06-15T02:00:00Z");
    // Once filled, a refresh reads nothing again and the totals stay as they were.
    let after = stats(&db_path, &codex_home, "2026-06-15T02:01:00Z");
    assert_eq!(
        window(&after, "subscriptions", "sub-a", "all"),
        window(&before, "subscriptions", "sub-a", "all")
    );
    fs::remove_dir_all(root).unwrap();
}
