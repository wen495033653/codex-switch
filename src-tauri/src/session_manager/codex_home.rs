use super::{
    backup::reason_backup_path,
    util::{dedupe_strings, non_empty},
};
use crate::{
    app_log::log_event, codex_sessions::remove_thread_ids_from_global_state,
    json_util::raw_string_field, paths::codex_dir,
};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone)]
pub(super) struct SessionIndexEntry {
    pub(super) thread_name: Option<String>,
    pub(super) title: Option<String>,
    pub(super) updated_at: Option<String>,
}

pub(super) type SessionIndex = HashMap<String, SessionIndexEntry>;

pub(super) fn remove_from_global_state(
    root: &Path,
    ids: &[String],
    reason: &str,
) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    remove_thread_ids_from_global_state(root, ids, |path| reason_backup_path(path, reason))?;
    Ok(())
}

pub(super) fn resolve_codex_root(root: Option<&str>) -> Result<PathBuf, String> {
    let root = root.map(str::trim).filter(|value| !value.is_empty());
    let path = match root {
        Some(root) => PathBuf::from(root),
        None => codex_dir()?,
    };
    if !path.exists() {
        return Err(format!("Codex 数据目录不存在: {}", path.display()));
    }
    if !path.is_dir() {
        return Err(format!("Codex 数据目录不是文件夹: {}", path.display()));
    }
    Ok(path)
}

pub(super) fn session_id_variants(session_id: &str) -> Vec<String> {
    let raw = session_id.trim();
    let bare = raw.strip_prefix("local:").unwrap_or(raw);
    let mut variants = vec![raw.to_string(), bare.to_string()];
    if !bare.is_empty() {
        variants.push(format!("local:{bare}"));
    }
    dedupe_strings(&mut variants);
    variants
}

pub(super) fn session_index_entry<'a>(
    index: &'a SessionIndex,
    session_id: &str,
) -> Option<&'a SessionIndexEntry> {
    session_id_variants(session_id)
        .into_iter()
        .find_map(|variant| index.get(&variant))
}

pub(super) fn session_index_name(index: &SessionIndex, session_id: &str) -> Option<String> {
    session_index_entry(index, session_id).and_then(|entry| entry.thread_name.clone())
}

pub(super) fn session_index_title(index: &SessionIndex, session_id: &str) -> Option<String> {
    let entry = session_index_entry(index, session_id)?;
    entry.thread_name.clone().or_else(|| entry.title.clone())
}

pub(super) fn validate_codex_root(root: &Path) -> Result<(), String> {
    let sessions = root.join("sessions");
    let archived = root.join("archived_sessions");
    if sessions.exists() || archived.exists() {
        Ok(())
    } else {
        Err(format!(
            "不是有效的 Codex 数据目录，缺少 sessions 或 archived_sessions: {}",
            root.display()
        ))
    }
}

pub(super) fn validate_session_file_path(root: &Path, path: &Path) -> Result<(), String> {
    let root = root
        .canonicalize()
        .map_err(|err| format!("读取 Codex 数据目录失败 {}: {err}", root.display()))?;
    let path = path
        .canonicalize()
        .map_err(|err| format!("读取会话文件失败 {}: {err}", path.display()))?;

    if !path.starts_with(&root) {
        return Err(format!(
            "拒绝处理 Codex 数据目录外的文件: {}",
            path.display()
        ));
    }
    if !is_jsonl_file(&path) && !is_compressed_rollout(&path) {
        return Err(format!("拒绝处理非会话文件: {}", path.display()));
    }
    let sessions = root.join("sessions");
    let archived_sessions = root.join("archived_sessions");
    if !path.starts_with(&sessions) && !path.starts_with(&archived_sessions) {
        return Err(format!("拒绝处理非会话目录中的文件: {}", path.display()));
    }
    Ok(())
}

pub(super) fn is_compressed_rollout(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zst"))
        && path
            .file_stem()
            .is_some_and(|stem| is_jsonl_file(Path::new(stem)))
}

pub(super) fn logical_rollout_path(path: &Path) -> Cow<'_, Path> {
    if is_compressed_rollout(path) {
        Cow::Owned(path.with_extension(""))
    } else {
        Cow::Borrowed(path)
    }
}

pub(super) fn compressed_rollout_path(logical: &Path) -> PathBuf {
    let mut name = logical.as_os_str().to_owned();
    name.push(".zst");
    PathBuf::from(name)
}

/// Codex keeps a logical `.jsonl` path in the catalog after compressing the rollout.
pub(super) fn resolve_rollout_file(path: &Path) -> io::Result<(PathBuf, fs::Metadata)> {
    let logical = logical_rollout_path(path);
    let (path, metadata) = match logical.metadata() {
        Ok(metadata) => (logical.into_owned(), metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let compressed = if is_compressed_rollout(path) {
                path.to_owned()
            } else {
                compressed_rollout_path(&logical)
            };
            let metadata = compressed.metadata()?;
            (compressed, metadata)
        }
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("会话路径不是文件: {}", path.display()),
        ));
    }
    Ok((path, metadata))
}

pub(super) fn read_session_index(root: &Path, warnings: &mut Vec<String>) -> SessionIndex {
    match read_existing_session_index(root, warnings) {
        Ok(Some(index)) => index,
        Ok(None) => {
            warnings.push(
                "session_index.jsonl 不存在，已使用其他会话元数据推断标题和更新时间".to_string(),
            );
            SessionIndex::new()
        }
        Err(err) => {
            warnings.push(err);
            SessionIndex::new()
        }
    }
}

/// An absent index is normal on a fresh profile. A failed read must never be treated as
/// an empty index when deciding whether a local name is missing.
pub(super) fn read_existing_session_index(
    root: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<SessionIndex>, String> {
    let path = root.join("session_index.jsonl");
    let mut map = HashMap::new();
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            log_event(
                "session_manager_session_index_read_error",
                json!({"path": path, "error": err.to_string()}),
            );
            return Err(format!(
                "读取 session_index.jsonl 失败 {}: {err}",
                path.display()
            ));
        }
    };
    // Read raw lines: `lines()` turns one non-UTF-8 line into an I/O error, which used to end the
    // loop and silently drop every entry after it. A bad line is now reported and skipped.
    let mut reader = BufReader::new(file);
    let mut buffer = Vec::new();
    let mut line_number = 0usize;
    let mut skipped_lines = Vec::new();
    let mut read_error = None;
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => break,
            Ok(_) => line_number += 1,
            Err(err) => {
                read_error = Some(format!(
                    "读取 session_index.jsonl 第 {} 行失败，已停止读取剩余内容: {err}",
                    line_number + 1
                ));
                break;
            }
        }
        let line = match std::str::from_utf8(&buffer) {
            Ok(line) => line,
            Err(err) => {
                skipped_lines.push(format!("第 {line_number} 行不是有效 UTF-8（{err}）"));
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let value = match serde_json::from_str::<Value>(line) {
            Ok(value) => value,
            Err(err) => {
                skipped_lines.push(format!("第 {line_number} 行 JSON 无效（{err}）"));
                continue;
            }
        };
        let id = raw_string_field(&value, "id");
        if id.is_empty() {
            continue;
        }
        let previous = session_index_entry(&map, &id);
        let entry = SessionIndexEntry {
            thread_name: non_empty(raw_string_field(&value, "thread_name"))
                .or_else(|| previous.and_then(|entry| entry.thread_name.clone())),
            title: non_empty(raw_string_field(&value, "title"))
                .or_else(|| previous.and_then(|entry| entry.title.clone())),
            updated_at: non_empty(raw_string_field(&value, "updated_at"))
                .or_else(|| previous.and_then(|entry| entry.updated_at.clone())),
        };
        for variant in session_id_variants(&id) {
            map.insert(variant, entry.clone());
        }
    }
    if !skipped_lines.is_empty() || read_error.is_some() {
        if !skipped_lines.is_empty() {
            warnings.push(format!(
                "session_index.jsonl 有 {} 行无法解码，已跳过：{}",
                skipped_lines.len(),
                skipped_lines.join("；")
            ));
        }
        log_event(
            "session_manager_session_index_read_error",
            json!({
                "path": path.to_string_lossy().to_string(),
                "linesRead": line_number,
                "entries": map.len(),
                "skippedLines": skipped_lines,
                "readError": read_error
            }),
        );
    }
    if let Some(err) = read_error {
        return Err(format!("{}: {err}", path.display()));
    }
    Ok(Some(map))
}

pub(super) fn append_session_index_entries(
    root: &Path,
    entries: &[(String, String, String)],
) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let path = root.join("session_index.jsonl");
    let mut file = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(&path)
        .map_err(|err| format!("打开 session_index.jsonl 失败 {}: {err}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|err| {
            format!(
                "读取 session_index.jsonl 元数据失败 {}: {err}",
                path.display()
            )
        })?
        .len();
    let mut needs_leading_newline = false;
    if len > 0 {
        file.seek(SeekFrom::End(-1)).map_err(|err| {
            format!(
                "读取 session_index.jsonl 尾部失败 {}: {err}",
                path.display()
            )
        })?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last).map_err(|err| {
            format!(
                "读取 session_index.jsonl 尾部失败 {}: {err}",
                path.display()
            )
        })?;
        needs_leading_newline = last[0] != b'\n';
    }
    let mut buffer = Vec::new();
    if needs_leading_newline {
        buffer.push(b'\n');
    }
    for (id, thread_name, updated_at) in entries {
        let line = json!({
            "id": id,
            "thread_name": thread_name,
            "updated_at": updated_at
        });
        serde_json::to_writer(&mut buffer, &line)
            .map_err(|err| format!("序列化 session_index.jsonl 条目失败: {err}"))?;
        buffer.push(b'\n');
    }
    file.write_all(&buffer).map_err(|err| {
        format!(
            "追加 session_index.jsonl 失败 {}（起始偏移 {len}，计划写入 {} 字节）: {err}",
            path.display(),
            buffer.len()
        )
    })?;
    Ok(())
}

pub(super) fn collect_conversation_files(
    dir: &Path,
    status: &str,
    files: &mut Vec<(String, PathBuf)>,
    errors: &mut Vec<String>,
) {
    if !dir.exists() {
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            errors.push(format!("读取目录失败 {}: {err}", dir.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                errors.push(format!("读取目录条目失败 {}: {err}", dir.display()));
                continue;
            }
        };
        let path = entry.path();
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => {
                collect_conversation_files(&path, status, files, errors);
            }
            Ok(file_type) if file_type.is_file() && is_jsonl_file(&path) => {
                files.push((status.to_string(), path));
            }
            Ok(_) => {}
            Err(err) => errors.push(format!("读取文件类型失败 {}: {err}", path.display())),
        }
    }
}

pub(super) fn relative_path_under_root(root: &Path, path: &Path) -> Option<PathBuf> {
    if let Ok(relative) = path.strip_prefix(root) {
        return Some(relative.to_path_buf());
    }
    if path.exists() {
        let canonical_root = root.canonicalize().ok()?;
        let canonical_path = path.canonicalize().ok()?;
        if let Ok(relative) = canonical_path.strip_prefix(canonical_root) {
            return Some(relative.to_path_buf());
        }
    }
    if cfg!(windows) {
        // A logical .jsonl may not exist because only .jsonl.zst is stored. In that
        // case canonicalization cannot reconcile the regular and extended paths.
        let root_text = path_without_extended_prefix(root);
        let root_text = root_text.trim_end_matches('/');
        let path_text = path_without_extended_prefix(path);
        if path_text
            .get(..root_text.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(root_text))
            && path_text.as_bytes().get(root_text.len()) == Some(&b'/')
        {
            return normalize_relative_path(&path_text[root_text.len() + 1..]).ok();
        }
    }
    None
}

pub(super) fn conversation_path_key(path: &Path) -> String {
    normalized_path_identity(path)
}

pub(super) fn normalized_path_identity(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut value = path_without_extended_prefix(&resolved);
    while value.len() > 1 && value.ends_with('/') {
        value.pop();
    }
    if cfg!(windows) {
        value.to_ascii_lowercase()
    } else {
        value
    }
}

fn path_without_extended_prefix(path: &Path) -> String {
    let value = path.to_string_lossy().replace('\\', "/");
    if let Some(rest) = value.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else if let Some(rest) = value.strip_prefix("//?/") {
        rest.to_string()
    } else {
        value
    }
}

pub(super) fn remove_empty_parent_dirs(root: &Path, parent: Option<&Path>) {
    let Ok(root) = root.canonicalize() else {
        return;
    };
    let protected = [root.join("sessions"), root.join("archived_sessions")];
    let mut current = parent.map(PathBuf::from);
    while let Some(dir) = current {
        let Ok(canonical) = dir.canonicalize() else {
            break;
        };
        if canonical == root || !canonical.starts_with(&root) || protected.contains(&canonical) {
            break;
        }
        match fs::remove_dir(&canonical) {
            Ok(()) => current = canonical.parent().map(PathBuf::from),
            Err(_) => break,
        }
    }
}

pub(super) fn normalize_relative_path(value: &str) -> Result<PathBuf, String> {
    let raw = value.trim();
    if raw.is_empty() {
        return Err("会话相对路径为空".to_string());
    }
    if raw.contains('\\') {
        return Err(format!("会话路径不能包含反斜杠: {raw}"));
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        return Err(format!("会话路径不能是绝对路径: {raw}"));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            _ => return Err(format!("会话路径不安全: {raw}")),
        }
    }
    Ok(normalized)
}

pub(super) fn ensure_session_relative_path(path: &Path) -> Result<(), String> {
    let mut components = path.components();
    let first = components
        .next()
        .and_then(|component| component.as_os_str().to_str())
        .unwrap_or("");
    if first != "sessions" && first != "archived_sessions" {
        return Err(format!(
            "会话路径必须位于 sessions 或 archived_sessions: {}",
            path.display()
        ));
    }
    if !is_jsonl_file(path) {
        return Err(format!("会话文件必须是 .jsonl: {}", path.display()));
    }
    Ok(())
}

pub(super) fn status_from_relative_path(path: &Path) -> Result<String, String> {
    let first = path
        .components()
        .next()
        .and_then(|component| component.as_os_str().to_str())
        .unwrap_or("");
    match first {
        "sessions" => Ok("active".to_string()),
        "archived_sessions" => Ok("archived".to_string()),
        _ => Err(format!("无法从路径判断会话状态: {}", path.display())),
    }
}

pub(super) fn normalize_status(status: &str) -> Result<String, String> {
    match status.trim().to_ascii_lowercase().as_str() {
        "active" => Ok("active".to_string()),
        "archived" => Ok("archived".to_string()),
        _ => Err(format!("不支持的会话状态: {status}")),
    }
}

pub(super) fn is_jsonl_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
}

pub(super) fn extract_uuid_like(value: &str) -> Option<String> {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() < 36 {
        return None;
    }
    for start in 0..=(chars.len() - 36) {
        let slice = &chars[start..start + 36];
        if [8, 13, 18, 23].iter().all(|index| slice[*index] == '-')
            && slice
                .iter()
                .enumerate()
                .all(|(index, ch)| [8, 13, 18, 23].contains(&index) || ch.is_ascii_hexdigit())
        {
            return Some(slice.iter().collect());
        }
    }
    None
}

pub(super) fn reassigned_relative_path(
    relative: &Path,
    old_id: &str,
    new_id: &str,
) -> Result<PathBuf, String> {
    let file_name = relative
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| format!("会话文件名无效: {}", relative.display()))?;
    let new_file_name = if !old_id.is_empty() && file_name.contains(old_id) {
        file_name.replace(old_id, new_id)
    } else if is_jsonl_file(relative) {
        let (stem, extension) = file_name.rsplit_once('.').unwrap();
        format!("{stem}-{new_id}.{extension}")
    } else {
        format!("{file_name}-{new_id}")
    };
    Ok(relative
        .parent()
        .map(|parent| parent.join(&new_file_name))
        .unwrap_or_else(|| PathBuf::from(new_file_name)))
}

pub(super) fn path_to_slash(path: impl AsRef<Path>) -> String {
    path.as_ref()
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/")
}
