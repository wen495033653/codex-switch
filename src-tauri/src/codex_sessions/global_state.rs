use super::support::resolve_global_state_path_for_root;
use crate::{app_log::log_event, atomic_file::write_file_atomically};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Map, Value};
use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

const GLOBAL_STATE_SQLITE_MAX_USER_VERSION: i64 = 1;
const GLOBAL_STATE_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(3000);
const GLOBAL_STATE_SQLITE_SCOPE_GLOBAL: &str = "global";
const GLOBAL_STATE_SQLITE_OWNER_ATOMS_PREFIX: &str = "electron-owner-atoms:";
const GLOBAL_STATE_SQLITE_OWNER_ATOMS_UPPER_BOUND: &str = "electron-owner-atoms;";
const GLOBAL_STATE_SQLITE_PERSISTED_ATOM_SENTINEL: &str = "electron-persisted-atom-state";
const OPEN_IN_TARGET_PREFERENCES_OWNER_PREFIX: &str =
    "electron-owner-value:open-in-target-preferences:";
const OPEN_IN_TARGET_PREFERENCES_OWNER_UPPER_BOUND: &str =
    "electron-owner-value:open-in-target-preferences;";
const MIGRATED_PINNED_THREAD_IDS_OWNER_PREFIX: &str =
    "electron-owner-value:app-server-migrated-pinned-thread-ids-by-host:";

static VACUUM_BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(super) enum SqliteRowMutation {
    Update {
        scope: String,
        key: String,
        value: Value,
    },
    Delete {
        scope: String,
        key: String,
    },
}

#[derive(Debug, Default)]
pub(super) struct SqliteMutationPlan {
    pub(super) changes: usize,
    pub(super) mutations: Vec<SqliteRowMutation>,
}

struct ThreadIdMatcher {
    exact_ids: HashSet<String>,
    bare_ids: Vec<String>,
}

impl ThreadIdMatcher {
    fn from_ids(ids: &[String]) -> Self {
        let mut exact_ids = HashSet::new();
        let mut bare_seen = HashSet::new();
        let mut bare_ids = Vec::new();
        for raw in ids {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let bare = strip_local_thread_prefix(raw);
            if bare.is_empty() {
                continue;
            }
            exact_ids.insert(raw.to_string());
            exact_ids.insert(bare.to_string());
            exact_ids.insert(format!("local:{bare}"));
            exact_ids.insert(format!("local%3A{bare}"));
            exact_ids.insert(format!("local%3a{bare}"));
            if bare_seen.insert(bare.to_string()) {
                bare_ids.push(bare.to_string());
            }
        }
        Self {
            exact_ids,
            bare_ids,
        }
    }

    fn is_empty(&self) -> bool {
        self.exact_ids.is_empty()
    }

    fn matches_exact(&self, value: &str) -> bool {
        self.exact_ids.contains(value)
    }

    fn contains_any_bare_id(&self, haystack: &str) -> bool {
        self.bare_ids
            .iter()
            .any(|bare| haystack.contains(bare.as_str()))
    }

    fn matches_local_thread_tuple(&self, value: &str) -> bool {
        if !(value.starts_with('[') && value.ends_with(']')) || !self.contains_any_bare_id(value) {
            return false;
        }
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(value) else {
            return false;
        };
        items.len() >= 2
            && items[0].as_str() == Some("local")
            && items[1]
                .as_str()
                .is_some_and(|thread_id| self.matches_exact(thread_id))
    }

    fn matches_key_or_tuple(&self, value: &str) -> bool {
        self.matches_exact(value) || self.matches_local_thread_tuple(value)
    }
}

fn strip_local_thread_prefix(value: &str) -> &str {
    value
        .strip_prefix("local:")
        .or_else(|| value.strip_prefix("local%3A"))
        .or_else(|| value.strip_prefix("local%3a"))
        .unwrap_or(value)
}

fn is_sqlite_global_state_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sqlite"))
}

fn is_sqlite_sentinel_row(scope: &str, key: &str) -> bool {
    scope == GLOBAL_STATE_SQLITE_SCOPE_GLOBAL
        && (key == GLOBAL_STATE_SQLITE_PERSISTED_ATOM_SENTINEL
            || key.starts_with(GLOBAL_STATE_SQLITE_OWNER_ATOMS_PREFIX))
}

fn sibling_backup_path(path: &Path) -> Result<PathBuf, String> {
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| format!("Codex global state 文件名无效: {}", path.display()))?;
    Ok(path.with_file_name(format!("{file_name}.bak")))
}

fn vacuum_temp_path(backup_path: &Path) -> PathBuf {
    let file_name = backup_path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("global-state.sqlite.bak");
    let pid = std::process::id();
    let seq = VACUUM_BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    backup_path.with_file_name(format!(".{file_name}.{pid}.{seq}.vacuum-tmp"))
}

fn open_sqlite_global_state(path: &Path, read_write: bool) -> Result<Connection, String> {
    let flags = if read_write {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let connection = Connection::open_with_flags(path, flags).map_err(|err| {
        format!(
            "打开 Codex global state 数据库失败 {}: {err}",
            path.display()
        )
    })?;
    connection
        .busy_timeout(GLOBAL_STATE_SQLITE_BUSY_TIMEOUT)
        .map_err(|err| format!("配置 Codex global state 数据库等待超时失败: {err}"))?;
    validate_sqlite_global_state_schema(&connection, path)?;
    Ok(connection)
}

fn validate_sqlite_global_state_schema(connection: &Connection, path: &Path) -> Result<(), String> {
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|err| {
            format!(
                "读取 Codex global state 数据库版本失败 {}: {err}",
                path.display()
            )
        })?;
    if user_version > GLOBAL_STATE_SQLITE_MAX_USER_VERSION {
        return Err(format!(
            "不支持的 Codex global state 数据库版本 user_version={user_version}（最高支持 {GLOBAL_STATE_SQLITE_MAX_USER_VERSION}）: {}",
            path.display()
        ));
    }
    let has_settings_table: i64 = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings')",
            [],
            |row| row.get(0),
        )
        .map_err(|err| {
            format!(
                "检查 Codex global state settings 表失败 {}: {err}",
                path.display()
            )
        })?;
    if has_settings_table == 0 {
        return Err(format!(
            "Codex global state 数据库缺少 settings 表: {}",
            path.display()
        ));
    }
    let mut statement = connection
        .prepare("PRAGMA table_info(settings)")
        .map_err(|err| {
            format!(
                "读取 Codex global state settings 表结构失败 {}: {err}",
                path.display()
            )
        })?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| {
            format!(
                "读取 Codex global state settings 表结构失败 {}: {err}",
                path.display()
            )
        })?;
    let mut columns = HashSet::new();
    for row in rows {
        columns.insert(row.map_err(|err| {
            format!(
                "读取 Codex global state settings 列失败 {}: {err}",
                path.display()
            )
        })?);
    }
    let missing = ["scope", "key", "value"]
        .into_iter()
        .filter(|column| !columns.contains(*column))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(format!(
            "Codex global state 数据库 settings 表缺少必需列 [{}]: {}",
            missing.join(", "),
            path.display()
        ));
    }
    Ok(())
}

fn vacuum_into_backup_path(connection: &Connection, backup_path: &Path) -> Result<(), String> {
    let target_was_empty_placeholder = fs::metadata(backup_path)
        .map(|metadata| metadata.is_file() && metadata.len() == 0)
        .unwrap_or(false);
    if let Some(parent) = backup_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                if target_was_empty_placeholder {
                    let _ = fs::remove_file(backup_path);
                }
                format!(
                    "创建 Codex global state 备份目录失败 {}: {err}",
                    parent.display()
                )
            })?;
        }
    }
    let temp_path = vacuum_temp_path(backup_path);
    let temp_path_str = temp_path.to_str().ok_or_else(|| {
        if target_was_empty_placeholder {
            let _ = fs::remove_file(backup_path);
        }
        format!(
            "备份 Codex global state 路径不是有效 UTF-8: {}",
            temp_path.display()
        )
    })?;
    if let Err(err) = connection.execute("VACUUM main INTO ?1", [temp_path_str]) {
        let _ = fs::remove_file(&temp_path);
        if target_was_empty_placeholder {
            let _ = fs::remove_file(backup_path);
        }
        return Err(format!(
            "备份 Codex global state 失败 {}: {err}",
            backup_path.display()
        ));
    }
    if let Err(err) = fs::rename(&temp_path, backup_path) {
        let _ = fs::remove_file(&temp_path);
        if target_was_empty_placeholder {
            let _ = fs::remove_file(backup_path);
        }
        return Err(format!(
            "写入 Codex global state 备份失败 {}: {err}",
            backup_path.display()
        ));
    }
    Ok(())
}

pub(super) fn rewrite_sqlite_global_state(
    path: &Path,
    backup_path: impl FnOnce() -> Result<PathBuf, String>,
    mut plan: impl FnMut(&Connection) -> Result<SqliteMutationPlan, String>,
) -> Result<usize, String> {
    if !path.exists() {
        return Ok(0);
    }
    let mut connection = open_sqlite_global_state(path, true)?;
    let initial_plan = plan(&connection)?;
    if initial_plan.changes == 0 || initial_plan.mutations.is_empty() {
        return Ok(0);
    }
    let backup = backup_path()?;
    vacuum_into_backup_path(&connection, &backup)?;

    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| {
            format!(
                "开始 Codex global state 写入事务失败 {}: {err}",
                path.display()
            )
        })?;
    let final_plan = plan(&transaction)?;
    if final_plan.changes == 0 || final_plan.mutations.is_empty() {
        transaction.commit().map_err(|err| {
            format!(
                "提交 Codex global state 空事务失败 {}: {err}",
                path.display()
            )
        })?;
        return Ok(0);
    }
    for mutation in &final_plan.mutations {
        match mutation {
            SqliteRowMutation::Update { scope, key, value } => {
                if is_sqlite_sentinel_row(scope, key) {
                    return Err(format!(
                        "拒绝改写 Codex global state 哨兵行 ({scope}, {key})"
                    ));
                }
                let serialized = serde_json::to_string(value).map_err(|err| {
                    format!("序列化 Codex global state 失败 ({scope}, {key}): {err}")
                })?;
                transaction
                    .execute(
                        "UPDATE settings SET value = ?1 WHERE scope = ?2 AND key = ?3",
                        params![serialized, scope, key],
                    )
                    .map_err(|err| {
                        format!(
                            "更新 Codex global state 失败 {} ({scope}, {key}): {err}",
                            path.display()
                        )
                    })?;
            }
            SqliteRowMutation::Delete { scope, key } => {
                if is_sqlite_sentinel_row(scope, key) {
                    return Err(format!(
                        "拒绝删除 Codex global state 哨兵行 ({scope}, {key})"
                    ));
                }
                transaction
                    .execute(
                        "DELETE FROM settings WHERE scope = ?1 AND key = ?2",
                        params![scope, key],
                    )
                    .map_err(|err| {
                        format!(
                            "删除 Codex global state 行失败 {} ({scope}, {key}): {err}",
                            path.display()
                        )
                    })?;
            }
        }
    }
    transaction.commit().map_err(|err| {
        format!(
            "提交 Codex global state 写入事务失败 {}: {err}",
            path.display()
        )
    })?;
    Ok(final_plan.changes)
}

pub(super) fn to_desktop_workspace_path(value: &str) -> Option<String> {
    let stripped = value.trim();
    if stripped.is_empty() {
        return None;
    }
    let lower = stripped.to_ascii_lowercase();
    if lower.starts_with(r"\\?\unc\") {
        return Some(format!(r"\\{}", stripped[8..].replace('/', "\\")));
    }
    if let Some(stripped) = stripped.strip_prefix(r"\\?\") {
        return Some(stripped.replace('\\', "/"));
    }
    Some(stripped.to_string())
}

pub(super) fn read_pinned_thread_ids(path: &Path) -> Result<Vec<String>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    if is_sqlite_global_state_path(path) {
        let connection = open_sqlite_global_state(path, false)?;
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        let legacy_raw: Option<String> = connection
            .query_row(
                "SELECT value FROM settings WHERE scope = ?1 AND key = 'pinned-thread-ids'",
                [GLOBAL_STATE_SQLITE_SCOPE_GLOBAL],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| {
                format!(
                    "读取 Codex global state pinned-thread-ids 失败 {}: {err}",
                    path.display()
                )
            })?;
        if let Some(raw) = legacy_raw {
            let value: Value = serde_json::from_str(&raw)
                .map_err(|err| format!("解析 Codex global state 失败 {}: {err}", path.display()))?;
            if let Some(items) = value.as_array() {
                collect_pinned_thread_ids(items, &mut seen, &mut ids);
            }
        }
        let mut statement = connection
            .prepare(
                "SELECT value
                 FROM settings
                 WHERE scope >= ?1 AND scope < ?2
                   AND key = 'app-server-pinned-thread-order-v1'
                 ORDER BY scope",
            )
            .map_err(|err| {
                format!(
                    "查询 Codex global state pinned 排序失败 {}: {err}",
                    path.display()
                )
            })?;
        let rows = statement
            .query_map(
                params![
                    GLOBAL_STATE_SQLITE_OWNER_ATOMS_PREFIX,
                    GLOBAL_STATE_SQLITE_OWNER_ATOMS_UPPER_BOUND
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(|err| {
                format!(
                    "读取 Codex global state pinned 排序失败 {}: {err}",
                    path.display()
                )
            })?;
        for row in rows {
            let raw = row.map_err(|err| {
                format!(
                    "读取 Codex global state pinned 排序行失败 {}: {err}",
                    path.display()
                )
            })?;
            let value: Value = serde_json::from_str(&raw)
                .map_err(|err| format!("解析 Codex global state 失败 {}: {err}", path.display()))?;
            if let Some(items) = value.as_array() {
                collect_pinned_thread_ids(items, &mut seen, &mut ids);
            }
        }
        return Ok(ids);
    }

    let content = fs::read_to_string(path)
        .map_err(|err| format!("读取 Codex global state 失败 {}: {err}", path.display()))?;
    let state: Value = serde_json::from_str(&content)
        .map_err(|err| format!("解析 Codex global state 失败 {}: {err}", path.display()))?;
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    if let Some(items) = state.get("pinned-thread-ids").and_then(Value::as_array) {
        collect_pinned_thread_ids(items, &mut seen, &mut ids);
    }
    Ok(ids)
}

fn collect_pinned_thread_ids(items: &[Value], seen: &mut HashSet<String>, out: &mut Vec<String>) {
    for item in items {
        let Some(thread_id) = item.as_str().map(str::trim).filter(|id| !id.is_empty()) else {
            continue;
        };
        if seen.insert(thread_id.to_string()) {
            out.push(thread_id.to_string());
        }
    }
}

#[cfg(test)]
pub(super) fn sync_global_state_workspace_roots(path: &Path) -> Result<usize, String> {
    sync_global_state_workspace_roots_with_diagnostics(path, None)
}

#[cfg(test)]
pub(super) fn preview_global_state_workspace_roots(path: &Path) -> Result<usize, String> {
    preview_global_state_workspace_roots_with_diagnostics(path, None)
}

pub(super) fn preview_global_state_workspace_roots_with_diagnostics(
    path: &Path,
    trigger: Option<&str>,
) -> Result<usize, String> {
    let updated = if !path.exists() {
        0
    } else if is_sqlite_global_state_path(path) {
        let connection = open_sqlite_global_state(path, false)?;
        plan_sqlite_workspace_root_updates(&connection, path)?.changes
    } else {
        let state = load_global_state(path)?;
        let next = normalized_global_state_workspace_roots(&state);
        global_state_update_count(&state, &next)
    };
    if let Some(trigger) = trigger {
        log_event(
            "session_sync_preflight_global_state_summary",
            json!({
                "trigger": trigger,
                "globalState": path.to_string_lossy().to_string(),
                "updated": updated
            }),
        );
    }
    Ok(updated)
}

/// The one read-modify-write of `.codex-global-state.json`, shared by the session sync and the
/// session manager fallback path (caller holds the session I/O lock). `update` edits the parsed
/// JSON and returns how many changes it made; with none, nothing is written. Otherwise the
/// original text is saved to `backup_path()` (the caller picks the location) and the file is
/// rewritten in place, only if it still exists: a file removed meanwhile is reported, never
/// recreated.
pub(super) fn rewrite_global_state_file(
    path: &Path,
    backup_path: impl FnOnce() -> Result<PathBuf, String>,
    update: impl FnOnce(&mut Value) -> usize,
) -> Result<usize, String> {
    let original_content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(format!(
                "读取 Codex global state 失败 {}: {err}",
                path.display()
            ))
        }
    };
    let mut value: Value = serde_json::from_str(&original_content)
        .map_err(|err| format!("解析 Codex global state 失败 {}: {err}", path.display()))?;
    let updated = update(&mut value);
    if updated == 0 {
        return Ok(0);
    }
    let backup_path = backup_path()?;
    fs::write(&backup_path, &original_content).map_err(|err| {
        format!(
            "备份 Codex global state 失败 {}: {err}",
            backup_path.display()
        )
    })?;
    let mut output = serde_json::to_string_pretty(&value)
        .map_err(|err| format!("序列化 Codex global state 失败: {err}"))?;
    output.push('\n');
    // The whole document is rewritten, so it is replaced atomically: a crash mid-write used to
    // leave Codex a truncated global state. A file deleted since it was read is not recreated.
    if !path.exists() {
        return Err(format!(
            "Codex global state 在写入前被删除，未重新创建: {}",
            path.display()
        ));
    }
    write_file_atomically(path, output.as_bytes())
        .map_err(|err| format!("写入 Codex global state 失败 {}: {err}", path.display()))?;
    Ok(updated)
}

pub(super) fn sync_global_state_workspace_roots_with_diagnostics(
    path: &Path,
    trigger: Option<&str>,
) -> Result<usize, String> {
    if !path.exists() {
        if let Some(trigger) = trigger {
            log_event(
                "session_sync_global_state_missing",
                json!({
                    "trigger": trigger,
                    "globalState": path.to_string_lossy().to_string()
                }),
            );
        }
        return Ok(0);
    }

    let backup_path = || sibling_backup_path(path);
    let updated = if is_sqlite_global_state_path(path) {
        rewrite_sqlite_global_state(path, backup_path, |connection| {
            plan_sqlite_workspace_root_updates(connection, path)
        })?
    } else {
        rewrite_global_state_file(path, backup_path, |value| {
            // A non-object document has no workspace roots to normalize (it was read as empty).
            let Some(state) = value.as_object_mut() else {
                return 0;
            };
            let next = normalized_global_state_workspace_roots(state);
            let updated = global_state_update_count(state, &next);
            for (key, value) in next {
                state.insert(key, value);
            }
            updated
        })?
    };
    if let Some(trigger) = trigger {
        log_event(
            "session_sync_global_state_summary",
            json!({
                "trigger": trigger,
                "globalState": path.to_string_lossy().to_string(),
                "updated": updated
            }),
        );
    }
    Ok(updated)
}

/// Removes deleted/overwritten thread references from a Codex home's active global state store:
/// `.codex-global-state.sqlite` when present (leaving any legacy `.codex-global-state.json`
/// untouched), or `.codex-global-state.json` otherwise.
pub(crate) fn remove_thread_ids_from_global_state(
    root: &Path,
    ids: &[String],
    backup_path: impl FnOnce(&Path) -> Result<PathBuf, String>,
) -> Result<usize, String> {
    let matcher = ThreadIdMatcher::from_ids(ids);
    if matcher.is_empty() {
        return Ok(0);
    }
    let path = resolve_global_state_path_for_root(root);
    if !path.exists() {
        return Ok(0);
    }
    if is_sqlite_global_state_path(&path) {
        rewrite_sqlite_global_state(
            &path,
            || backup_path(&path),
            |connection| plan_sqlite_thread_id_removals(connection, &path, &matcher),
        )
    } else {
        rewrite_global_state_file(
            &path,
            || backup_path(&path),
            |value| remove_thread_ids_from_json_value(value, &matcher),
        )
    }
}

fn plan_sqlite_workspace_root_updates(
    connection: &Connection,
    path: &Path,
) -> Result<SqliteMutationPlan, String> {
    let mut statement = connection
        .prepare(
            "SELECT key, value
             FROM settings
             WHERE scope = ?1
               AND (
                 key IN (
                   'electron-saved-workspace-roots',
                   'project-order',
                   'active-workspace-roots',
                   'electron-workspace-root-labels',
                   'open-in-target-preferences'
                 )
                 OR (key >= ?2 AND key < ?3)
               )
             ORDER BY key",
        )
        .map_err(|err| {
            format!(
                "查询 Codex global state 工作区配置失败 {}: {err}",
                path.display()
            )
        })?;
    let rows = statement
        .query_map(
            params![
                GLOBAL_STATE_SQLITE_SCOPE_GLOBAL,
                OPEN_IN_TARGET_PREFERENCES_OWNER_PREFIX,
                OPEN_IN_TARGET_PREFERENCES_OWNER_UPPER_BOUND
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(|err| {
            format!(
                "读取 Codex global state 工作区配置失败 {}: {err}",
                path.display()
            )
        })?;

    let mut plan = SqliteMutationPlan::default();
    for row in rows {
        let (key, raw_value) = row.map_err(|err| {
            format!(
                "读取 Codex global state 工作区配置行失败 {}: {err}",
                path.display()
            )
        })?;
        let value: Value = serde_json::from_str(&raw_value).map_err(|err| {
            format!(
                "解析 Codex global state 失败 {} (global, {key}): {err}",
                path.display()
            )
        })?;
        if let Some(next_value) = normalize_workspace_root_entry(&key, &value) {
            plan.changes += 1;
            plan.mutations.push(SqliteRowMutation::Update {
                scope: GLOBAL_STATE_SQLITE_SCOPE_GLOBAL.to_string(),
                key,
                value: next_value,
            });
        }
    }
    Ok(plan)
}

fn plan_sqlite_thread_id_removals(
    connection: &Connection,
    path: &Path,
    matcher: &ThreadIdMatcher,
) -> Result<SqliteMutationPlan, String> {
    let mut statement = connection
        .prepare("SELECT scope, key, value FROM settings ORDER BY scope, key")
        .map_err(|err| format!("查询 Codex global state 失败 {}: {err}", path.display()))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|err| format!("读取 Codex global state 失败 {}: {err}", path.display()))?;

    let mut plan = SqliteMutationPlan::default();
    for row in rows {
        let (scope, key, raw_value) =
            row.map_err(|err| format!("读取 Codex global state 行失败 {}: {err}", path.display()))?;
        if is_sqlite_sentinel_row(&scope, &key) {
            continue;
        }
        let should_delete_row = matcher.matches_exact(&key)
            || (scope != GLOBAL_STATE_SQLITE_SCOPE_GLOBAL
                && key
                    .split_once(':')
                    .is_some_and(|(_, suffix)| matcher.matches_key_or_tuple(suffix)));
        if should_delete_row {
            plan.changes += 1;
            plan.mutations
                .push(SqliteRowMutation::Delete { scope, key });
            continue;
        }
        if !matcher.contains_any_bare_id(&raw_value) {
            continue;
        }
        let mut value: Value = serde_json::from_str(&raw_value).map_err(|err| {
            format!(
                "解析 Codex global state 失败 {} ({scope}, {key}): {err}",
                path.display()
            )
        })?;
        let removed = remove_thread_ids_from_sqlite_row_value(&key, &mut value, matcher);
        if removed > 0 {
            plan.changes += removed;
            plan.mutations
                .push(SqliteRowMutation::Update { scope, key, value });
        }
    }
    Ok(plan)
}

fn remove_thread_ids_from_sqlite_row_value(
    key: &str,
    value: &mut Value,
    matcher: &ThreadIdMatcher,
) -> usize {
    if is_thread_id_array_key(key) {
        filter_thread_id_array(value, matcher)
    } else if key.starts_with(MIGRATED_PINNED_THREAD_IDS_OWNER_PREFIX) {
        filter_host_thread_id_arrays(value, matcher)
    } else if key == "electron-thread-read-state-v1" {
        filter_thread_read_state(value, matcher)
            + remove_matching_object_keys_in_value(value, matcher)
    } else {
        remove_matching_object_keys_in_value(value, matcher)
    }
}

fn is_thread_id_array_key(key: &str) -> bool {
    matches!(
        key,
        "pinned-thread-ids"
            | "pinnedThreadIds"
            | "projectless-thread-ids"
            | "app-server-pinned-thread-order-v1"
    )
}

fn filter_thread_id_array(value: &mut Value, matcher: &ThreadIdMatcher) -> usize {
    let Some(items) = value.as_array_mut() else {
        return 0;
    };
    let before = items.len();
    items.retain(|item| item.as_str().is_none_or(|id| !matcher.matches_exact(id)));
    before.saturating_sub(items.len())
}

fn filter_host_thread_id_arrays(value: &mut Value, matcher: &ThreadIdMatcher) -> usize {
    let Some(hosts) = value.as_object_mut() else {
        return 0;
    };
    let mut removed = 0usize;
    for host_value in hosts.values_mut() {
        removed += filter_thread_id_array(host_value, matcher);
    }
    removed
}

fn filter_thread_read_state(value: &mut Value, matcher: &ThreadIdMatcher) -> usize {
    let Some(unread_by_identity) = value
        .as_object_mut()
        .and_then(|map| map.get_mut("unreadByIdentity"))
        .and_then(Value::as_object_mut)
    else {
        return 0;
    };
    let mut removed = 0usize;
    for hosts in unread_by_identity.values_mut() {
        removed += filter_host_thread_id_arrays(hosts, matcher);
    }
    removed
}

fn remove_matching_object_keys_in_value(value: &mut Value, matcher: &ThreadIdMatcher) -> usize {
    match value {
        Value::Object(map) => {
            let keys = map
                .keys()
                .filter(|key| matcher.matches_key_or_tuple(key))
                .cloned()
                .collect::<Vec<_>>();
            let mut removed = 0usize;
            for key in keys {
                map.remove(&key);
                removed += 1;
            }
            for child in map.values_mut() {
                removed += remove_matching_object_keys_in_value(child, matcher);
            }
            removed
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|item| remove_matching_object_keys_in_value(item, matcher))
            .sum(),
        _ => 0,
    }
}

fn remove_thread_ids_from_json_value(value: &mut Value, matcher: &ThreadIdMatcher) -> usize {
    match value {
        Value::Object(map) => {
            let keys = map
                .keys()
                .filter(|key| matcher.matches_key_or_tuple(key))
                .cloned()
                .collect::<Vec<_>>();
            let mut removed = 0usize;
            for key in keys {
                map.remove(&key);
                removed += 1;
            }
            for (key, child) in map.iter_mut() {
                if is_thread_id_array_key(key) {
                    removed += filter_thread_id_array(child, matcher);
                } else if key.starts_with(MIGRATED_PINNED_THREAD_IDS_OWNER_PREFIX) {
                    removed += filter_host_thread_id_arrays(child, matcher);
                } else if key == "electron-thread-read-state-v1" {
                    removed += filter_thread_read_state(child, matcher);
                    removed += remove_thread_ids_from_json_value(child, matcher);
                } else {
                    removed += remove_thread_ids_from_json_value(child, matcher);
                }
            }
            removed
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|item| remove_thread_ids_from_json_value(item, matcher))
            .sum(),
        _ => 0,
    }
}

fn load_global_state(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let content = fs::read_to_string(path)
        .map_err(|err| format!("读取 Codex global state 失败 {}: {err}", path.display()))?;
    parse_global_state(&content, path)
}

fn parse_global_state(content: &str, path: &Path) -> Result<Map<String, Value>, String> {
    let value: Value = serde_json::from_str(content)
        .map_err(|err| format!("解析 Codex global state 失败 {}: {err}", path.display()))?;
    Ok(value.as_object().cloned().unwrap_or_default())
}

fn normalize_workspace_root_entry(key: &str, value: &Value) -> Option<Value> {
    let next = match key {
        "electron-saved-workspace-roots" | "project-order" => {
            json!(dedupe_paths(path_array(value)))
        }
        "active-workspace-roots" => {
            let normalized = dedupe_paths(path_array(value));
            if value.is_array() {
                json!(normalized)
            } else if let Some(first) = normalized.first() {
                json!(first)
            } else {
                value.clone()
            }
        }
        "electron-workspace-root-labels" => {
            let labels = copy_resolved_object_keys(value.as_object())?;
            Value::Object(labels)
        }
        _ if key == "open-in-target-preferences"
            || key.starts_with(OPEN_IN_TARGET_PREFERENCES_OWNER_PREFIX) =>
        {
            let open_targets = value.as_object()?;
            let mut next_open_targets = open_targets.clone();
            if let Some(per_path) =
                copy_resolved_object_keys(open_targets.get("perPath").and_then(Value::as_object))
            {
                next_open_targets.insert("perPath".to_string(), Value::Object(per_path));
            }
            Value::Object(next_open_targets)
        }
        _ => return None,
    };
    (next != *value).then_some(next)
}

fn normalized_global_state_workspace_roots(state: &Map<String, Value>) -> Map<String, Value> {
    let mut next = Map::new();
    for (key, value) in state {
        if let Some(normalized) = normalize_workspace_root_entry(key, value) {
            next.insert(key.clone(), normalized);
        }
    }
    next
}

fn copy_resolved_object_keys(value: Option<&Map<String, Value>>) -> Option<Map<String, Value>> {
    let value = value?;
    let mut next = Map::new();
    for (key, item) in value {
        next.insert(
            to_desktop_workspace_path(key).unwrap_or_else(|| key.clone()),
            item.clone(),
        );
    }
    Some(next)
}

fn global_state_update_count(state: &Map<String, Value>, next: &Map<String, Value>) -> usize {
    next.iter()
        .filter(|(key, value)| state.get(*key) != Some(*value))
        .count()
}

fn path_array(value: &Value) -> Vec<String> {
    if let Some(items) = value.as_array() {
        items
            .iter()
            .filter_map(Value::as_str)
            .filter(|item| !item.trim().is_empty())
            .map(ToString::to_string)
            .collect()
    } else if let Some(value) = value.as_str().filter(|item| !item.trim().is_empty()) {
        vec![value.to_string()]
    } else {
        Vec::new()
    }
}

fn dedupe_paths(paths: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for path in paths {
        let normalized = to_desktop_workspace_path(&path).unwrap_or(path);
        if seen.insert(normalized.to_ascii_lowercase()) {
            result.push(normalized);
        }
    }
    result
}
