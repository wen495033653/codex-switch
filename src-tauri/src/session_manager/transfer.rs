use super::{
    catalog::{conversation_from_path, read_current_state_conversations},
    codex_home::{
        append_session_index_entries, conversation_path_key, ensure_session_relative_path,
        is_compressed_rollout, logical_rollout_path, normalize_relative_path, normalize_status,
        read_session_index, resolve_codex_root, resolve_rollout_file, status_from_relative_path,
        validate_codex_root, validate_session_file_path,
    },
    model::ManifestSession,
    rollout::{open_rollout, parse_session_file_for_list},
    state_db::{backup_state_database_file, thread_metadata_from_manifest, upsert_state_threads},
    util::{backup_stamp, sha256_bytes, sha256_reader},
    zip::{
        validate_zip_store_layout, write_zip_store, ZipArchiveLite, ZIP_V1_LIMIT_ERROR,
        ZIP_V1_MAX_BYTES,
    },
};
use crate::{
    app_log::log_event, codex_sessions::lock_codex_session_io, paths::codex_state_db_path_for_root,
    time_util::now_string,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, BufRead, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};
use tauri::AppHandle;
use tauri_plugin_dialog::{
    DialogExt, MessageDialogButtons, MessageDialogKind, MessageDialogResult,
};

const MANIFEST_FORMAT: &str = "codex-context-manager";

const MANIFEST_VERSION: u32 = 2;

const LEGACY_MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExportManifest {
    format: String,
    version: u32,
    exported_at: String,
    source_os: String,
    sessions: Vec<ManifestSession>,
    #[serde(default)]
    pub(super) dependencies: Vec<ManifestSession>,
}

impl ExportManifest {
    fn new(
        version: u32,
        exported_at: String,
        sessions: Vec<ManifestSession>,
        dependencies: Vec<ManifestSession>,
    ) -> Self {
        Self {
            format: MANIFEST_FORMAT.to_string(),
            version,
            exported_at,
            source_os: std::env::consts::OS.to_string(),
            sessions,
            dependencies,
        }
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec_pretty(self).map_err(|err| format!("生成 manifest.json 失败: {err}"))
    }
}

#[derive(Debug, Clone)]
pub(super) struct ImportCandidate {
    pub(super) manifest: ManifestSession,
    pub(super) data: Vec<u8>,
    pub(super) target_path: PathBuf,
    pub(super) action: ImportAction,
    pub(super) index_on_import: bool,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum ImportAction {
    Import,
    SkipSame,
    Conflict,
}

pub(super) fn export_conversations_impl(
    app: AppHandle,
    root: String,
    relative_paths: Vec<String>,
) -> Result<Value, String> {
    let root = resolve_codex_root(Some(&root))?;
    validate_codex_root(&root)?;
    if relative_paths.is_empty() {
        return Err("请先选择要导出的会话".to_string());
    }

    let default_name = format!("codex_contexts_{}.codexctx.zip", backup_stamp());
    let selected = app
        .dialog()
        .file()
        .set_title("导出 Codex 会话")
        .set_file_name(default_name)
        .add_filter("Codex Context", &["codexctx.zip", "zip"])
        .blocking_save_file()
        .ok_or_else(|| "导出已取消".to_string())?;
    let export_path = selected
        .into_path()
        .map_err(|err| format!("导出文件路径无效: {err}"))?;

    let bundle = collect_export_bundle(&root, relative_paths)?;
    if bundle.sessions.is_empty() {
        return Err(format!(
            "没有可导出的会话{}",
            if bundle.errors.is_empty() {
                String::new()
            } else {
                format!("：{}", bundle.errors.join("；"))
            }
        ));
    }

    let manifest = ExportManifest::new(
        MANIFEST_VERSION,
        bundle.exported_at,
        bundle.sessions,
        bundle.dependencies,
    );
    let manifest_bytes = manifest.bytes()?;
    let mut zip_entries = vec![("manifest.json".to_string(), manifest_bytes)];
    zip_entries.extend(bundle.entries);
    write_zip_store(&export_path, &zip_entries)?;

    Ok(json!({
        "ok": true,
        "message": format!("导出完成（{} 个会话）", manifest.sessions.len()),
        "report": {
            "path": export_path.to_string_lossy().to_string(),
            "exported": manifest.sessions.len(),
            "total_size": bundle.total_size,
            "failed": bundle.errors.len(),
            "errors": bundle.errors,
            "warnings": bundle.warnings
        }
    }))
}

pub(super) struct ExportBundle {
    exported_at: String,
    pub(super) sessions: Vec<ManifestSession>,
    pub(super) dependencies: Vec<ManifestSession>,
    pub(super) entries: Vec<(String, Vec<u8>)>,
    pub(super) errors: Vec<String>,
    pub(super) warnings: Vec<String>,
    pub(super) total_size: u64,
}

struct ExportFile {
    path: PathBuf,
    session: ManifestSession,
}

/// One JSONL snapshot provides the ZIP entry, its SHA-256 and its size. Compressed rollouts
/// are decoded into that snapshot, never rewritten on disk.
pub(super) fn collect_export_bundle(
    root: &Path,
    relative_paths: Vec<String>,
) -> Result<ExportBundle, String> {
    let _io_guard = lock_codex_session_io("导出会话")?;
    let mut warnings = Vec::new();
    let session_index = read_session_index(root, &mut warnings);
    let catalog = read_current_state_conversations(root, &session_index)?;
    warnings.extend(catalog.warnings);
    let state_by_path = catalog
        .conversations
        .into_iter()
        .map(|item| (conversation_path_key(&root.join(&item.relative_path)), item))
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    let mut bundle = ExportBundle {
        exported_at: now_string(),
        sessions: Vec::new(),
        dependencies: Vec::new(),
        entries: Vec::new(),
        errors: Vec::new(),
        warnings,
        total_size: 0,
    };
    let mut selected = Vec::new();

    for relative_path in relative_paths {
        if !seen.insert(relative_path.clone()) {
            continue;
        }
        let relative = match normalize_relative_path(&relative_path).and_then(|relative| {
            ensure_session_relative_path(&relative)?;
            Ok(relative)
        }) {
            Ok(relative) => relative,
            Err(err) => {
                bundle.errors.push(err);
                continue;
            }
        };
        let logical_path = root.join(&relative);
        let (path, metadata) = match resolve_rollout_file(&logical_path) {
            Ok(file) => file,
            Err(err) => {
                bundle.errors.push(format!(
                    "读取会话文件失败 {}: {err}",
                    logical_path.display()
                ));
                continue;
            }
        };
        if let Err(err) = validate_session_file_path(root, &path) {
            bundle.errors.push(err);
            continue;
        }
        let lower_bound = match export_file_lower_bound(&path, metadata.len()) {
            Ok(len) => len,
            Err(err) => {
                bundle
                    .errors
                    .push(format!("读取会话大小失败 {}: {err}", path.display()));
                continue;
            }
        };
        let status = match status_from_relative_path(&relative) {
            Ok(status) => status,
            Err(err) => {
                bundle.errors.push(err);
                continue;
            }
        };
        let item = match state_by_path.get(&conversation_path_key(&logical_path)) {
            Some(item) => item.clone(),
            None => match conversation_from_path(root, &path, &status, &session_index) {
                Ok(item) => item,
                Err(err) => {
                    bundle.errors.push(err);
                    continue;
                }
            },
        };
        selected.push(ExportFile {
            path,
            session: ManifestSession {
                id: item.id,
                title: item.title,
                updated_at: item.updated_at,
                status: item.status,
                relative_path: item.relative_path,
                size_bytes: lower_bound,
                sha256: String::new(),
            },
        });
    }

    // Reject selections known to be oversized before allocating or decoding any payload.
    let layout = validate_zip_store_layout(selected.iter().map(export_file_layout))?;
    let prepared = prepare_export_files(
        selected,
        ZIP_V1_MAX_BYTES - layout.total_bytes(),
        &mut bundle.errors,
    )?;
    validate_export_layout(&prepared, &bundle.exported_at)?;

    let mut raw_cache = HashMap::new();
    let mut selected_data = Vec::with_capacity(prepared.len());
    for ExportFile { path, session } in prepared {
        let data = match read_exported_data(&path, session.size_bytes as usize) {
            Ok(data) => data,
            Err(err) => {
                bundle.errors.push(err);
                continue;
            }
        };
        let relative = PathBuf::from(&session.relative_path);
        let reference_id = rollout_reference_id(&relative, &session.id);
        raw_cache.insert(reference_id, (relative, data.clone()));
        selected_data.push((session, data));
    }
    for (mut session, data) in selected_data {
        let relative = PathBuf::from(&session.relative_path);
        let flattened = flatten_rollout_with_resolver(&relative, data, &mut |thread_id| {
            if let Some(cached) = raw_cache.get(thread_id) {
                return Ok(cached.clone());
            }
            let loaded = read_history_rollout_from_root(root, thread_id)?;
            raw_cache.insert(thread_id.to_string(), loaded.clone());
            Ok(loaded)
        })?;
        let remaining = ZIP_V1_MAX_BYTES.saturating_sub(bundle.total_size);
        if flattened.len() as u64 > remaining {
            return Err(format!(
                "{ZIP_V1_LIMIT_ERROR}；合并历史后的会话 {} 超出剩余容量",
                session.id
            ));
        }
        session.size_bytes = flattened.len() as u64;
        session.sha256 = sha256_bytes(&flattened);
        bundle.total_size += session.size_bytes;
        bundle
            .entries
            .push((session.relative_path.clone(), flattened));
        bundle.sessions.push(session);
    }
    validate_export_layout_with_dependencies(
        &bundle.sessions,
        &bundle.dependencies,
        &bundle.exported_at,
    )?;
    Ok(bundle)
}

fn read_exported_data(path: &Path, size: usize) -> Result<Vec<u8>, String> {
    let read_error = |err| format!("读取会话文件失败 {}: {err}", path.display());
    let mut reader = open_rollout(path).map_err(read_error)?;
    let mut data = vec![0; size];
    let changed = || format!("导出期间会话文件大小变化，请重新导出: {}", path.display());
    match reader.read_exact(&mut data) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => return Err(changed()),
        Err(err) => return Err(read_error(err)),
    }
    if reader.read(&mut [0]).map_err(read_error)? != 0 {
        return Err(changed());
    }
    Ok(data)
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct HistoryBase {
    pub(super) thread_id: String,
    pub(super) end_ordinal_exclusive: u64,
    pub(super) end_byte_offset: u64,
}

fn history_bases(data: &[u8]) -> Result<Vec<HistoryBase>, String> {
    let Some(line) = data
        .split(|byte| *byte == b'\n')
        .find(|line| !line.is_empty())
    else {
        return Err("会话文件为空".to_string());
    };
    let value: Value =
        serde_json::from_slice(line).map_err(|err| format!("会话首行 JSON 无效: {err}"))?;
    if value.get("type").and_then(Value::as_str) != Some("session_meta") {
        return Err("会话首行不是 session_meta".to_string());
    }
    match value.pointer("/payload/history_base") {
        Some(Value::Null) | None => Ok(Vec::new()),
        Some(value) => {
            let history: HistoryBase = serde_json::from_value(value.clone())
                .map_err(|err| format!("history_base 格式无效: {err}"))?;
            if history.thread_id.trim().is_empty() {
                return Err("history_base.thread_id 不能为空".to_string());
            }
            Ok(vec![history])
        }
    }
}

struct RolloutChainSegment {
    session_id: String,
    data: Vec<u8>,
    end_ordinal_exclusive: Option<u64>,
}

fn read_history_rollout_from_root(
    root: &Path,
    thread_id: &str,
) -> Result<(PathBuf, Vec<u8>), String> {
    let (path, relative) = find_rollout_by_id(root, thread_id)?;
    let (_, metadata) =
        resolve_rollout_file(&path).map_err(|err| format!("历史依赖 {thread_id} 不可读: {err}"))?;
    if metadata.len() > ZIP_V1_MAX_BYTES {
        return Err(format!("历史依赖 {thread_id} 超出大小限制"));
    }
    validate_session_file_path(root, &path)?;
    let reader =
        open_rollout(&path).map_err(|err| format!("读取历史会话 {thread_id} 失败: {err}"))?;
    let mut data = Vec::new();
    reader
        .take(ZIP_V1_MAX_BYTES.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|err| format!("读取历史会话 {thread_id} 失败: {err}"))?;
    if data.len() as u64 > ZIP_V1_MAX_BYTES {
        return Err(format!(
            "{ZIP_V1_LIMIT_ERROR}；历史会话 {thread_id} 超出大小限制"
        ));
    }
    Ok((relative, data))
}

fn rollout_meta_session_id(data: &[u8]) -> Result<String, String> {
    let Some(line) = data
        .split(|byte| *byte == b'\n')
        .find(|line| !line.is_empty())
    else {
        return Err("会话文件为空".to_string());
    };
    let value: Value =
        serde_json::from_slice(line).map_err(|err| format!("会话首行 JSON 无效: {err}"))?;
    if value.get("type").and_then(Value::as_str) != Some("session_meta") {
        return Err("会话首行不是 session_meta".to_string());
    }
    let Some(id) = value
        .pointer("/payload/id")
        .and_then(Value::as_str)
        .map(str::trim)
    else {
        return Err("会话首行缺少 payload.id".to_string());
    };
    if id.is_empty() {
        return Err("会话首行 payload.id 不能为空".to_string());
    }
    Ok(id.to_string())
}

fn flatten_rollout_with_resolver<F>(
    relative: &Path,
    data: Vec<u8>,
    resolve_parent: &mut F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(&str) -> Result<(PathBuf, Vec<u8>), String>,
{
    let initial_bases = history_bases(&data)?;
    if initial_bases.is_empty() {
        return Ok(data);
    }
    let target_session_id = rollout_meta_session_id(&data)?;
    let mut visited = HashSet::new();
    visited.insert(rollout_reference_id(relative, &target_session_id));

    let mut segments = vec![RolloutChainSegment {
        session_id: target_session_id,
        data,
        end_ordinal_exclusive: None,
    }];
    let mut next_history = initial_bases.into_iter().next();
    while let Some(history) = next_history {
        if !visited.insert(history.thread_id.clone()) {
            return Err(format!("历史依赖存在循环引用: {}", history.thread_id));
        }
        let (parent_relative, parent_data) = resolve_parent(&history.thread_id)?;
        validate_history_base_file(&parent_data, &parent_relative, &history.thread_id, &history)?;
        let parent_session_id = rollout_meta_session_id(&parent_data)?;
        next_history = history_bases(&parent_data)?.into_iter().next();
        segments.push(RolloutChainSegment {
            session_id: parent_session_id,
            data: parent_data,
            end_ordinal_exclusive: Some(history.end_ordinal_exclusive),
        });
    }
    segments.reverse();
    flatten_rollout_segments(&segments)
}

fn flatten_rollout_segments(segments: &[RolloutChainSegment]) -> Result<Vec<u8>, String> {
    let target = segments.last().ok_or_else(|| "会话链为空".to_string())?;
    let first_line = target
        .data
        .split(|byte| *byte == b'\n')
        .find(|line| !line.is_empty())
        .ok_or_else(|| "会话文件为空".to_string())?;
    let mut target_meta: Value =
        serde_json::from_slice(first_line).map_err(|err| format!("会话首行 JSON 无效: {err}"))?;
    if let Some(payload) = target_meta
        .get_mut("payload")
        .and_then(Value::as_object_mut)
    {
        payload.remove("history_base");
        payload.remove("forked_from_id");
        payload.remove("forked_from_ordinal_exclusive");
    }
    if let Some(object) = target_meta.as_object_mut() {
        object.insert("ordinal".to_string(), json!(0));
    }

    let capacity: usize = segments.iter().map(|segment| segment.data.len()).sum();
    let mut merged = Vec::with_capacity(capacity);
    serde_json::to_writer(&mut merged, &target_meta)
        .map_err(|err| format!("序列化合并后的 session_meta 失败: {err}"))?;
    merged.push(b'\n');

    let target_id = target.session_id.as_str();
    let mut next_ordinal: u64 = 1;
    for (index, segment) in segments.iter().enumerate() {
        let is_ancestor = index + 1 < segments.len();
        for line in segment
            .data
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .skip(1)
        {
            let mut entry: Value = serde_json::from_slice(line).map_err(|err| {
                format!("合并历史会话 {} 时 JSON 无效: {err}", segment.session_id)
            })?;
            if let Some(limit) = segment.end_ordinal_exclusive {
                if entry
                    .get("ordinal")
                    .and_then(Value::as_u64)
                    .is_some_and(|ordinal| ordinal >= limit)
                {
                    break;
                }
            }
            if let Some(object) = entry.as_object_mut() {
                object.insert("ordinal".to_string(), json!(next_ordinal));
            }
            next_ordinal = next_ordinal
                .checked_add(1)
                .ok_or_else(|| "合并后的会话分页序号超出范围".to_string())?;
            if is_ancestor && segment.session_id != target_id {
                rewrite_ancestor_thread_ids(&mut entry, &segment.session_id, target_id);
            }
            serde_json::to_writer(&mut merged, &entry)
                .map_err(|err| format!("序列化合并后的会话事件失败: {err}"))?;
            merged.push(b'\n');
        }
    }
    Ok(merged)
}

fn rewrite_ancestor_thread_ids(entry: &mut Value, old_id: &str, target_id: &str) {
    let Some(payload) = entry.get_mut("payload").and_then(Value::as_object_mut) else {
        return;
    };
    for key in ["thread_id", "session_id"] {
        if payload.get(key).and_then(Value::as_str) == Some(old_id) {
            payload.insert(key.to_string(), Value::String(target_id.to_string()));
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct RolloutFileIds<'a> {
    session_id: &'a str,
    file_id: &'a str,
    is_rotated_segment: bool,
}

fn rollout_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    name.strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))
}

fn is_uuid_str(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

fn extract_trailing_uuid(value: &str) -> Option<&str> {
    let start = value.len().checked_sub(36)?;
    if !value.is_char_boundary(start) {
        return None;
    }
    if start > 0 && value.as_bytes()[start - 1] != b'-' {
        return None;
    }
    let candidate = &value[start..];
    is_uuid_str(candidate).then_some(candidate)
}

fn parse_rollout_file_ids(path: &Path) -> Option<RolloutFileIds<'_>> {
    let stem = rollout_stem(path)?;
    if let Some((prefix, segment_id)) = stem.rsplit_once('_') {
        if is_uuid_str(segment_id) {
            if let Some(session_id) = extract_trailing_uuid(prefix) {
                return Some(RolloutFileIds {
                    session_id,
                    file_id: segment_id,
                    is_rotated_segment: true,
                });
            }
        }
    }
    let session_id = extract_trailing_uuid(stem)?;
    Some(RolloutFileIds {
        session_id,
        file_id: session_id,
        is_rotated_segment: false,
    })
}

fn rollout_reference_id(path: &Path, fallback_id: &str) -> String {
    match parse_rollout_file_ids(path) {
        Some(ids) => ids.file_id.to_string(),
        None => fallback_id.to_string(),
    }
}

pub(super) fn validate_history_base_file(
    data: &[u8],
    relative_path: &Path,
    thread_id: &str,
    history: &HistoryBase,
) -> Result<(), String> {
    let Some(line) = data
        .split(|byte| *byte == b'\n')
        .find(|line| !line.is_empty())
    else {
        return Err(format!("历史会话 {thread_id} 文件为空"));
    };
    let value: Value = serde_json::from_slice(line)
        .map_err(|err| format!("历史会话 {thread_id} 首行 JSON 无效: {err}"))?;
    let expected_meta_id = match parse_rollout_file_ids(relative_path) {
        Some(ids) if ids.is_rotated_segment => {
            if ids.file_id != thread_id {
                return Err(format!(
                    "历史会话分段 ID 不匹配，要求 {thread_id}，文件名记录为 {}",
                    ids.file_id
                ));
            }
            ids.session_id
        }
        _ => thread_id,
    };
    let actual_id = value.pointer("/payload/id").and_then(Value::as_str);
    if value.get("type").and_then(Value::as_str) != Some("session_meta")
        || actual_id != Some(expected_meta_id)
    {
        return Err(format!(
            "历史会话 ID 不匹配，要求 {expected_meta_id}，实际为 {}",
            actual_id.unwrap_or("未知")
        ));
    }
    let offset_on_line_boundary = usize::try_from(history.end_byte_offset)
        .ok()
        .filter(|&offset| {
            offset <= data.len() && (offset == 0 || data.get(offset - 1) == Some(&b'\n'))
        });
    if let Some(offset) = offset_on_line_boundary {
        return validate_history_base_prefix(
            &data[..offset],
            thread_id,
            history.end_ordinal_exclusive,
        );
    }
    validate_history_base_by_ordinal(data, thread_id, history.end_ordinal_exclusive)
}

fn validate_history_base_prefix(
    prefix: &[u8],
    thread_id: &str,
    end_ordinal_exclusive: u64,
) -> Result<(), String> {
    let mut expected_ordinal = None;
    for line in prefix
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let entry: Value = serde_json::from_slice(line).map_err(|err| {
            format!("历史会话 {thread_id} 在 history_base 范围内 JSON 无效: {err}")
        })?;
        let ordinal = entry
            .get("ordinal")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("历史会话 {thread_id} 缺少分页序号"))?;
        if expected_ordinal.is_some_and(|expected| ordinal != expected) {
            return Err(format!("历史会话 {thread_id} 的分页序号不连续"));
        }
        expected_ordinal = Some(
            ordinal
                .checked_add(1)
                .ok_or_else(|| format!("历史会话 {thread_id} 的分页序号超出范围"))?,
        );
    }
    if expected_ordinal != Some(end_ordinal_exclusive) {
        return Err(format!(
            "历史会话 {thread_id} 的 history_base 序号边界不匹配"
        ));
    }
    Ok(())
}

fn validate_history_base_by_ordinal(
    data: &[u8],
    thread_id: &str,
    end_ordinal_exclusive: u64,
) -> Result<(), String> {
    let mut expected_ordinal = None;
    for line in data
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let entry: Value = serde_json::from_slice(line).map_err(|err| {
            format!("历史会话 {thread_id} 在 history_base 范围内 JSON 无效: {err}")
        })?;
        let ordinal = entry
            .get("ordinal")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("历史会话 {thread_id} 缺少分页序号"))?;
        if ordinal >= end_ordinal_exclusive {
            break;
        }
        if expected_ordinal.is_some_and(|expected| ordinal != expected) {
            return Err(format!("历史会话 {thread_id} 的分页序号不连续"));
        }
        let next_ordinal = ordinal
            .checked_add(1)
            .ok_or_else(|| format!("历史会话 {thread_id} 的分页序号超出范围"))?;
        expected_ordinal = Some(next_ordinal);
        if next_ordinal == end_ordinal_exclusive {
            return Ok(());
        }
    }
    if expected_ordinal != Some(end_ordinal_exclusive) {
        return Err(format!(
            "历史会话 {thread_id} 的 history_base 序号边界不匹配"
        ));
    }
    Ok(())
}

fn find_rollout_by_id(root: &Path, thread_id: &str) -> Result<(PathBuf, PathBuf), String> {
    let mut pending = vec![root.join("sessions"), root.join("archived_sessions")];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(format!(
                    "查找历史会话 {thread_id} 失败 {}: {err}",
                    directory.display()
                ))
            }
        };
        for entry in entries {
            let entry = entry.map_err(|err| format!("查找历史会话 {thread_id} 失败: {err}"))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|err| format!("读取会话路径失败 {}: {err}", path.display()))?;
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if !file_type.is_file() || rollout_stem(&path).is_none() {
                continue;
            }
            let expected_meta_id = match parse_rollout_file_ids(&path) {
                Some(ids) => {
                    if ids.file_id != thread_id {
                        continue;
                    }
                    ids.session_id
                }
                None => {
                    let matched = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.contains(thread_id));
                    if !matched {
                        continue;
                    }
                    thread_id
                }
            };
            let (rollout, _) = resolve_rollout_file(&path)
                .map_err(|err| format!("读取历史会话 {thread_id} 失败: {err}"))?;
            let mut reader = open_rollout(&rollout)
                .map_err(|err| format!("读取历史会话 {thread_id} 失败: {err}"))?;
            let mut first_line = Vec::new();
            reader
                .read_until(b'\n', &mut first_line)
                .map_err(|err| format!("读取历史会话 {thread_id} 首行失败: {err}"))?;
            let first: Value = serde_json::from_slice(&first_line)
                .map_err(|err| format!("历史会话 {thread_id} 首行 JSON 无效: {err}"))?;
            if first.get("type").and_then(Value::as_str) == Some("session_meta")
                && first.pointer("/payload/id").and_then(Value::as_str) == Some(expected_meta_id)
            {
                let logical = logical_rollout_path(&rollout).into_owned();
                let relative = logical
                    .strip_prefix(root)
                    .map_err(|_| format!("历史会话 {thread_id} 位于 Codex 数据目录外"))?;
                return Ok((rollout, relative.to_path_buf()));
            }
        }
    }
    Err(format!("历史依赖缺失: history_base.thread_id={thread_id}"))
}

fn export_file_layout(file: &ExportFile) -> (&str, u64) {
    (&file.session.relative_path, file.session.size_bytes)
}

fn export_file_lower_bound(path: &Path, file_size: u64) -> io::Result<u64> {
    if !is_compressed_rollout(path) {
        return Ok(file_size);
    }
    // Zstandard's largest frame header is 18 bytes. Its content size is only a lower bound:
    // it can be omitted, and a rollout can be a concatenation of more than one frame.
    let mut header = [0u8; 18];
    let needed = file_size.min(header.len() as u64) as usize;
    let header = &mut header[..needed];
    fs::File::open(path)?.read_exact(header)?;
    zstd::zstd_safe::get_frame_content_size(header)
        .map(|size| size.unwrap_or(0))
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))
}

fn prepare_export_files(
    files: Vec<ExportFile>,
    mut extra_budget: u64,
    errors: &mut Vec<String>,
) -> Result<Vec<ExportFile>, String> {
    let mut prepared = Vec::with_capacity(files.len());
    for mut file in files {
        if is_compressed_rollout(&file.path) {
            let bound = file.session.size_bytes;
            let budget = bound + extra_budget;
            let bytes = match open_rollout(&file.path)
                .and_then(|reader| io::copy(&mut reader.take(budget + 1), &mut io::sink()))
            {
                Ok(bytes) => bytes,
                Err(err) => {
                    errors.push(format!("读取会话文件失败 {}: {err}", file.path.display()));
                    extra_budget += bound;
                    continue;
                }
            };
            if bytes > budget {
                return Err(format!(
                    "{ZIP_V1_LIMIT_ERROR}；{} 至少有 {bytes} 字节，剩余容量 {budget} 字节",
                    file.path.display()
                ));
            }
            extra_budget = budget - bytes;
            file.session.size_bytes = bytes;
        }
        prepared.push(file);
    }
    Ok(prepared)
}

fn validate_export_layout(files: &[ExportFile], exported_at: &str) -> Result<(), String> {
    // Real SHA-256 values are 64 unescaped ASCII characters. Use equal-width placeholders only
    // to measure the manifest before buffering the data; the written manifest uses actual hashes.
    let sessions = files
        .iter()
        .map(|file| {
            let mut session = file.session.clone();
            session.sha256 = "0".repeat(64);
            session
        })
        .collect();
    let manifest_size = ExportManifest::new(
        MANIFEST_VERSION,
        exported_at.to_string(),
        sessions,
        Vec::new(),
    )
    .bytes()?
    .len() as u64;
    validate_zip_store_layout(
        std::iter::once(("manifest.json", manifest_size))
            .chain(files.iter().map(export_file_layout)),
    )?;
    Ok(())
}

fn validate_export_layout_with_dependencies(
    sessions: &[ManifestSession],
    dependencies: &[ManifestSession],
    exported_at: &str,
) -> Result<(), String> {
    let manifest_sessions = sessions
        .iter()
        .map(|session| {
            let mut session = session.clone();
            session.sha256 = "0".repeat(64);
            session
        })
        .collect();
    let manifest_dependencies = dependencies
        .iter()
        .map(|session| {
            let mut session = session.clone();
            session.sha256 = "0".repeat(64);
            session
        })
        .collect();
    let manifest_size = ExportManifest::new(
        MANIFEST_VERSION,
        exported_at.to_string(),
        manifest_sessions,
        manifest_dependencies,
    )
    .bytes()?
    .len() as u64;
    let entries = sessions
        .iter()
        .chain(dependencies)
        .map(|session| (session.relative_path.as_str(), session.size_bytes));
    validate_zip_store_layout(std::iter::once(("manifest.json", manifest_size)).chain(entries))?;
    Ok(())
}

pub(super) struct PreparedImport {
    pub(super) candidates: Vec<ImportCandidate>,
    pub(super) conflicts: Vec<Value>,
    pub(super) active_count: usize,
    pub(super) archived_count: usize,
    pub(super) merged_dependencies: usize,
}

fn read_validated_archive_entry(
    archive: &ZipArchiveLite,
    session: &ManifestSession,
    index_on_import: bool,
) -> Result<(PathBuf, Vec<u8>), String> {
    let relative = normalize_relative_path(&session.relative_path)?;
    ensure_session_relative_path(&relative)?;
    if status_from_relative_path(&relative)? != session.status {
        return Err("manifest status 与 relative_path 不一致".to_string());
    }
    let data = archive.read_entry(&session.relative_path)?;
    let actual_sha = sha256_bytes(&data);
    if actual_sha != session.sha256 {
        return Err("sha256 校验失败".to_string());
    }
    if session.size_bytes != data.len() as u64 {
        return Err("文件大小与 manifest 不一致".to_string());
    }
    validate_rollout_identity(&data, &relative, &session.id, index_on_import)?;
    Ok((relative, data))
}

pub(super) fn prepare_import_candidates_from_archive(
    root: &Path,
    archive: &ZipArchiveLite,
) -> Result<PreparedImport, String> {
    let manifest_bytes = archive.read_entry("manifest.json")?;
    let manifest: ExportManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|err| format!("manifest.json 格式无效: {err}"))?;
    validate_manifest(&manifest)?;

    let mut errors = Vec::new();
    let mut active_count = 0usize;
    let mut archived_count = 0usize;
    let mut raw_sessions = Vec::with_capacity(manifest.sessions.len());
    let mut archive_raw = HashMap::new();

    for session in &manifest.sessions {
        if session.status == "archived" {
            archived_count += 1;
        } else {
            active_count += 1;
        }
        match read_validated_archive_entry(archive, session, true) {
            Ok((relative, data)) => {
                let reference_id = rollout_reference_id(&relative, &session.id);
                archive_raw.insert(reference_id, (relative.clone(), data.clone()));
                raw_sessions.push((session.clone(), relative, data));
            }
            Err(err) => {
                errors.push(format!("{}: {err}", session.relative_path));
            }
        }
    }
    for dependency in &manifest.dependencies {
        match read_validated_archive_entry(archive, dependency, false) {
            Ok((relative, data)) => {
                let reference_id = rollout_reference_id(&relative, &dependency.id);
                archive_raw.insert(reference_id, (relative, data));
            }
            Err(err) => {
                errors.push(format!("历史依赖 {}: {err}", dependency.id));
            }
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "导入包包含不完整会话，未写入任何文件: {}",
            errors.join("；")
        ));
    }

    let _io_guard = lock_codex_session_io("检查会话导入冲突")?;
    let mut disk_cache: HashMap<String, (PathBuf, Vec<u8>)> = HashMap::new();
    let mut candidates = Vec::with_capacity(raw_sessions.len());
    let mut conflicts = Vec::new();
    for (mut session, relative, raw_data) in raw_sessions {
        let data = flatten_rollout_with_resolver(&relative, raw_data, &mut |thread_id| {
            if let Some(entry) = archive_raw.get(thread_id) {
                return Ok(entry.clone());
            }
            if let Some(entry) = disk_cache.get(thread_id) {
                return Ok(entry.clone());
            }
            let loaded = read_history_rollout_from_root(root, thread_id)?;
            disk_cache.insert(thread_id.to_string(), loaded.clone());
            Ok(loaded)
        })?;
        session.size_bytes = data.len() as u64;
        session.sha256 = sha256_bytes(&data);
        let target_path = root.join(&relative);
        let action = match existing_import_file(root, &target_path)? {
            Some((_, sha)) if sha == session.sha256 => ImportAction::SkipSame,
            Some(_) => ImportAction::Conflict,
            None => ImportAction::Import,
        };
        if action == ImportAction::Conflict {
            conflicts.push(json!({
                "id": session.id,
                "title": session.title,
                "relative_path": session.relative_path
            }));
        }
        candidates.push(ImportCandidate {
            manifest: session,
            data,
            target_path,
            action,
            index_on_import: true,
        });
    }

    Ok(PreparedImport {
        candidates,
        conflicts,
        active_count,
        archived_count,
        merged_dependencies: manifest.dependencies.len(),
    })
}

pub(super) fn import_conversations_impl(app: AppHandle, root: String) -> Result<Value, String> {
    let root = resolve_codex_root(Some(&root))?;
    validate_codex_root(&root)?;

    let selected = app
        .dialog()
        .file()
        .set_title("导入 Codex 会话")
        .add_filter("Codex Context", &["codexctx.zip", "zip"])
        .blocking_pick_file()
        .ok_or_else(|| "导入已取消".to_string())?;
    let import_path = selected
        .into_path()
        .map_err(|err| format!("导入文件路径无效: {err}"))?;

    let archive = ZipArchiveLite::open(&import_path)?;
    let prepared = prepare_import_candidates_from_archive(&root, &archive)?;
    let candidates = prepared.candidates;
    let mut conflicts = prepared.conflicts;
    let mut errors = Vec::new();

    let importable_count = candidates
        .iter()
        .filter(|candidate| candidate.index_on_import && candidate.action == ImportAction::Import)
        .count();
    let skipped_count = candidates
        .iter()
        .filter(|candidate| candidate.index_on_import && candidate.action == ImportAction::SkipSame)
        .count();
    let dependency_line = if prepared.merged_dependencies > 0 {
        format!(
            "\n历史依赖：{} 个（将合并进会话，不单独创建）",
            prepared.merged_dependencies
        )
    } else {
        String::new()
    };
    let choice = app
        .dialog()
        .message(format!(
            "来源文件：{}\n会话数量：{} 个\n进行中：{} 个，已归档：{} 个\n可导入会话：{} 个，重复跳过：{} 个{}\n冲突：{} 个，错误：{} 个\n\n冲突文件不会被覆盖。",
            import_path.display(),
            candidates.len(),
            prepared.active_count,
            prepared.archived_count,
            importable_count,
            skipped_count,
            dependency_line,
            conflicts.len(),
            errors.len()
        ))
        .title("确认导入 Codex 会话")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "导入".to_string(),
            "取消".to_string(),
        ))
        .blocking_show_with_result();
    match choice {
        MessageDialogResult::Ok => {}
        MessageDialogResult::Custom(label) if label == "导入" => {}
        _ => return Err("导入已取消".to_string()),
    }

    let outcome = apply_import_candidates(&root, &candidates)?;
    conflicts.extend(outcome.conflicts);
    errors.extend(outcome.errors);
    let mut message = format!(
        "导入完成：{} 个会话导入，{} 个会话跳过，{} 个冲突",
        outcome.imported,
        outcome.skipped,
        conflicts.len()
    );
    if prepared.merged_dependencies > 0 {
        message.push_str(&format!(
            "（已合并 {} 个历史依赖）",
            prepared.merged_dependencies
        ));
    }
    if !errors.is_empty() {
        message.push_str(&format!("，{} 个失败", errors.len()));
    }
    if let Some(err) = &outcome.sqlite_error {
        message.push_str(&format!(
            "；Codex state 数据库未更新（会话文件已保留，重新导入同一文件可补写索引）：{err}"
        ));
    }

    Ok(json!({
        "ok": errors.is_empty() && outcome.sqlite_error.is_none(),
        "message": message,
        "report": {
            "path": import_path.to_string_lossy().to_string(),
            "imported": outcome.imported,
            "skipped": outcome.skipped,
            "dependencies_imported": outcome.dependencies_imported,
            "dependencies_skipped": outcome.dependencies_skipped,
            "conflicts": conflicts,
            "failed": errors.len(),
            "errors": errors,
            "sqlite_updated": outcome.sqlite_updated,
            "sqlite_error": outcome.sqlite_error,
            "state_backup_path": outcome
                .state_backup_path
                .map(|path| path.to_string_lossy().to_string())
        }
    }))
}

pub(super) struct ImportApplyOutcome {
    pub(super) imported: usize,
    pub(super) skipped: usize,
    pub(super) dependencies_imported: usize,
    pub(super) dependencies_skipped: usize,
    pub(super) conflicts: Vec<Value>,
    pub(super) errors: Vec<String>,
    pub(super) sqlite_updated: usize,
    pub(super) sqlite_error: Option<String>,
    pub(super) state_backup_path: Option<PathBuf>,
}

/// Writes the confirmed candidates under the session I/O lock. The classification shown in the
/// confirmation dialog was made without the lock, so it is re-checked here: new files are created
/// with `create_new` (a file that appeared meanwhile is a conflict, never overwritten) and
/// "same content" skips are re-hashed. One failed file does not stop the batch; every file that
/// is on disk afterwards is indexed in one upsert.
pub(super) fn apply_import_candidates(
    root: &Path,
    candidates: &[ImportCandidate],
) -> Result<ImportApplyOutcome, String> {
    let _io_guard = lock_codex_session_io("导入会话")?;
    validate_import_lineage_locked(root, candidates)?;
    let state_db = codex_state_db_path_for_root(root)?;
    let state_backup_path = if state_db.exists()
        && candidates.iter().any(|candidate| {
            candidate.index_on_import
                && matches!(
                    candidate.action,
                    ImportAction::Import | ImportAction::SkipSame
                )
        }) {
        Some(backup_state_database_file(&state_db, "import")?)
    } else {
        None
    };

    let mut outcome = ImportApplyOutcome {
        imported: 0,
        skipped: 0,
        dependencies_imported: 0,
        dependencies_skipped: 0,
        conflicts: Vec::new(),
        errors: Vec::new(),
        sqlite_updated: 0,
        sqlite_error: None,
        state_backup_path,
    };
    let mut indexed = Vec::new();
    for candidate in candidates {
        match candidate.action {
            ImportAction::Import => match write_new_import_file(candidate) {
                Ok(()) => {
                    if candidate.index_on_import {
                        outcome.imported += 1;
                        indexed.push((candidate, candidate.target_path.clone()));
                    } else {
                        outcome.dependencies_imported += 1;
                    }
                }
                Err(ImportWriteError::AlreadyExists) => {
                    outcome.conflicts.push(import_conflict_json(
                        candidate,
                        "目标文件在确认导入后出现，未覆盖",
                    ));
                }
                Err(ImportWriteError::Failed(err)) => outcome
                    .errors
                    .push(format!("{}: {err}", candidate.manifest.relative_path)),
            },
            ImportAction::SkipSame => match existing_import_file(root, &candidate.target_path) {
                Ok(Some((path, sha))) if sha == candidate.manifest.sha256 => {
                    if candidate.index_on_import {
                        outcome.skipped += 1;
                        indexed.push((candidate, path));
                    } else {
                        outcome.dependencies_skipped += 1;
                    }
                }
                Ok(_) => outcome.conflicts.push(import_conflict_json(
                    candidate,
                    "目标文件在确认导入后发生变化，未覆盖",
                )),
                Err(err) => outcome.errors.push(format!(
                    "{}: 复核已存在会话失败: {err}",
                    candidate.manifest.relative_path
                )),
            },
            ImportAction::Conflict => {}
        }
    }

    if !indexed.is_empty() {
        let index_entries = indexed
            .iter()
            .map(|(candidate, _)| {
                let updated_at = candidate
                    .manifest
                    .updated_at
                    .clone()
                    .unwrap_or_else(now_string);
                (
                    candidate.manifest.id.clone(),
                    candidate.manifest.title.clone(),
                    updated_at,
                )
            })
            .collect::<Vec<_>>();
        if let Err(err) = append_session_index_entries(root, &index_entries) {
            outcome.errors.push(err);
        }
    }

    if state_db.exists() && !indexed.is_empty() {
        let thread_metadata = indexed
            .iter()
            .map(|(candidate, path)| {
                let summary = parse_session_file_for_list(path).unwrap_or_default();
                thread_metadata_from_manifest(&candidate.manifest, path, &summary)
            })
            .collect::<Vec<_>>();
        match upsert_state_threads(root, &thread_metadata) {
            Ok(updated) => outcome.sqlite_updated = updated,
            Err(err) => outcome.sqlite_error = Some(err),
        }
    }

    if !outcome.errors.is_empty() || outcome.sqlite_error.is_some() {
        log_event(
            "session_manager_import_apply_error",
            json!({
                "root": root.to_string_lossy().to_string(),
                "candidates": candidates.len(),
                "imported": outcome.imported,
                "skipped": outcome.skipped,
                "lateConflicts": outcome.conflicts.len(),
                "indexedFiles": indexed.len(),
                "errors": outcome.errors,
                "sqliteError": outcome.sqlite_error
            }),
        );
    }
    Ok(outcome)
}

enum ImportWriteError {
    AlreadyExists,
    Failed(String),
}

fn write_new_import_file(candidate: &ImportCandidate) -> Result<(), ImportWriteError> {
    let path = &candidate.target_path;
    // Compression can create the sibling after the confirmation dialog. create_new also
    // protects the plain path if that one appears after this check.
    match resolve_rollout_file(path) {
        Ok(_) => return Err(ImportWriteError::AlreadyExists),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ImportWriteError::Failed(format!(
                "复核导入目标失败 {}: {err}",
                path.display()
            )))
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            ImportWriteError::Failed(format!("创建导入目录失败 {}: {err}", parent.display()))
        })?;
    }
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            return Err(ImportWriteError::AlreadyExists)
        }
        Err(err) => {
            return Err(ImportWriteError::Failed(format!(
                "创建导入会话失败 {}: {err}",
                path.display()
            )))
        }
    };
    if let Err(err) = file.write_all(&candidate.data) {
        drop(file);
        let mut message = format!("写入导入会话失败 {}: {err}", path.display());
        // create_new guarantees this call created the file, so the partial copy is ours to remove.
        if let Err(remove_err) = fs::remove_file(path) {
            message.push_str(&format!("；清理未完成文件失败: {remove_err}"));
        }
        return Err(ImportWriteError::Failed(message));
    }
    Ok(())
}

fn import_conflict_json(candidate: &ImportCandidate, reason: &str) -> Value {
    json!({
        "id": candidate.manifest.id,
        "title": candidate.manifest.title,
        "relative_path": candidate.manifest.relative_path,
        "reason": reason
    })
}

fn existing_import_file(
    root: &Path,
    logical_path: &Path,
) -> Result<Option<(PathBuf, String)>, String> {
    let path = match resolve_rollout_file(logical_path) {
        Ok((path, _)) => path,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "读取会话文件失败 {}: {err}",
                logical_path.display()
            ))
        }
    };
    validate_session_file_path(root, &path)?;
    let sha = open_rollout(&path)
        .and_then(sha256_reader)
        .map_err(|err| format!("读取会话文件失败 {}: {err}", path.display()))?;
    Ok(Some((path, sha)))
}

#[cfg(test)]
pub(super) fn build_import_candidate(
    root: &Path,
    archive: &ZipArchiveLite,
    session: &ManifestSession,
) -> Result<ImportCandidate, String> {
    let (relative, data) = read_validated_archive_entry(archive, session, true)?;
    let target_path = root.join(relative);
    let _io_guard = lock_codex_session_io("检查会话导入冲突")?;
    let action = match existing_import_file(root, &target_path)? {
        Some((_, sha)) if sha == session.sha256 => ImportAction::SkipSame,
        Some(_) => ImportAction::Conflict,
        None => ImportAction::Import,
    };
    Ok(ImportCandidate {
        manifest: session.clone(),
        data,
        target_path,
        action,
        index_on_import: true,
    })
}

fn validate_manifest(manifest: &ExportManifest) -> Result<(), String> {
    if manifest.format != MANIFEST_FORMAT {
        return Err("manifest format 不受支持".to_string());
    }
    if ![LEGACY_MANIFEST_VERSION, MANIFEST_VERSION].contains(&manifest.version) {
        return Err(format!("manifest version 不受支持: {}", manifest.version));
    }
    if manifest.version == LEGACY_MANIFEST_VERSION && !manifest.dependencies.is_empty() {
        return Err("V1 manifest 不支持 dependencies".to_string());
    }
    let mut seen = HashSet::new();
    for session in manifest.sessions.iter().chain(&manifest.dependencies) {
        if session.id.trim().is_empty() {
            return Err("manifest 中存在空会话 ID".to_string());
        }
        if !seen.insert(session.relative_path.clone()) {
            return Err(format!(
                "manifest 中存在重复路径: {}",
                session.relative_path
            ));
        }
        let status = normalize_status(&session.status)?;
        let relative = normalize_relative_path(&session.relative_path)?;
        ensure_session_relative_path(&relative)?;
        if status_from_relative_path(&relative)? != status {
            return Err(format!(
                "manifest 状态与路径不一致: {}",
                session.relative_path
            ));
        }
        if session.sha256.len() != 64 || !session.sha256.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(format!("manifest sha256 无效: {}", session.relative_path));
        }
    }
    Ok(())
}

fn validate_rollout_identity(
    data: &[u8],
    relative_path: &Path,
    expected_id: &str,
    index_on_import: bool,
) -> Result<(), String> {
    let line = data
        .split(|byte| *byte == b'\n')
        .find(|line| !line.is_empty())
        .ok_or_else(|| "会话文件为空".to_string())?;
    let value: Value =
        serde_json::from_slice(line).map_err(|err| format!("会话首行 JSON 无效: {err}"))?;
    let actual_id = value.pointer("/payload/id").and_then(Value::as_str);
    let expected_meta_id = match parse_rollout_file_ids(relative_path) {
        Some(ids) if ids.is_rotated_segment && !index_on_import => {
            if expected_id != ids.file_id && expected_id != ids.session_id {
                return Err(format!(
                    "会话分段 ID 不匹配，manifest 要求 {expected_id}，文件名记录 {}",
                    ids.file_id
                ));
            }
            ids.session_id
        }
        _ => expected_id,
    };
    if value.get("type").and_then(Value::as_str) != Some("session_meta")
        || actual_id != Some(expected_meta_id)
    {
        return Err(format!(
            "会话 ID 不匹配，manifest 要求 {expected_meta_id}，文件记录 {}",
            actual_id.unwrap_or("未知")
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn validate_import_lineage(
    root: &Path,
    candidates: &[ImportCandidate],
) -> Result<(), String> {
    let _io_guard = lock_codex_session_io("检查导入会话历史依赖")?;
    validate_import_lineage_locked(root, candidates)
}

fn validate_import_lineage_locked(
    root: &Path,
    candidates: &[ImportCandidate],
) -> Result<(), String> {
    let included = candidates
        .iter()
        .filter(|candidate| candidate.action != ImportAction::Conflict)
        .map(|candidate| {
            let relative = PathBuf::from(&candidate.manifest.relative_path);
            let key = rollout_reference_id(&relative, &candidate.manifest.id);
            (key, (relative, candidate.data.as_slice()))
        })
        .collect::<HashMap<_, _>>();
    let mut pending = Vec::new();
    for candidate in candidates {
        pending.extend(history_bases(&candidate.data)?);
    }
    let mut checked = HashSet::new();
    while let Some(history) = pending.pop() {
        let key = (
            history.thread_id.clone(),
            history.end_ordinal_exclusive,
            history.end_byte_offset,
        );
        if !checked.insert(key) {
            continue;
        }
        let (relative, data) = match included.get(history.thread_id.as_str()) {
            Some((relative, data)) => (relative.clone(), data.to_vec()),
            None => {
                let (path, relative) = find_rollout_by_id(root, &history.thread_id)?;
                let (_, metadata) = resolve_rollout_file(&path)
                    .map_err(|err| format!("历史依赖 {} 不可读: {err}", history.thread_id))?;
                if metadata.len() > ZIP_V1_MAX_BYTES {
                    return Err(format!("历史依赖 {} 超出大小限制", history.thread_id));
                }
                validate_session_file_path(root, &path)?;
                let reader = open_rollout(&path)
                    .map_err(|err| format!("历史依赖 {} 不可读: {err}", history.thread_id))?;
                let mut data = Vec::new();
                reader
                    .take(ZIP_V1_MAX_BYTES.saturating_add(1))
                    .read_to_end(&mut data)
                    .map_err(|err| format!("历史依赖 {} 不可读: {err}", history.thread_id))?;
                if data.len() as u64 > ZIP_V1_MAX_BYTES {
                    return Err(format!("历史依赖 {} 超出大小限制", history.thread_id));
                }
                (relative, data)
            }
        };
        validate_history_base_file(&data, &relative, &history.thread_id, &history)?;
        pending.extend(history_bases(&data)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_manager::backup::unique_backup_id;

    #[test]
    fn manifest_accepts_legacy_v1_and_new_v2_formats() {
        let legacy: ExportManifest = serde_json::from_value(json!({
            "format": MANIFEST_FORMAT,
            "version": LEGACY_MANIFEST_VERSION,
            "exported_at": "2026-12-21T00:00:00Z",
            "source_os": "macos",
            "sessions": []
        }))
        .unwrap();
        validate_manifest(&legacy).unwrap();
        assert!(legacy.dependencies.is_empty());

        let current = ExportManifest::new(
            MANIFEST_VERSION,
            "2026-12-21T00:00:00Z".to_string(),
            vec![],
            vec![],
        );
        validate_manifest(&current).unwrap();
    }

    fn prepared_file(path: PathBuf, bytes: u64) -> ExportFile {
        ExportFile {
            path,
            session: ManifestSession {
                id: "fixture".to_string(),
                title: "fixture".to_string(),
                updated_at: None,
                status: "active".to_string(),
                relative_path: "sessions/rollout-fixture.jsonl".to_string(),
                size_bytes: bytes,
                sha256: String::new(),
            },
        }
    }

    #[test]
    fn export_size_preflight_counts_every_compressed_frame() {
        let root = std::env::temp_dir().join(unique_backup_id("zip-preflight"));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("rollout-fixture.jsonl.zst");
        let mut compressed = zstd::bulk::compress(b"first", 0).unwrap();
        compressed.extend(zstd::bulk::compress(b"second", 0).unwrap());
        fs::write(&path, &compressed).unwrap();
        let lower_bound = export_file_lower_bound(&path, compressed.len() as u64).unwrap();

        assert_eq!(lower_bound, 5);
        let mut errors = Vec::new();
        let result = prepare_export_files(
            vec![prepared_file(path.clone(), lower_bound)],
            0,
            &mut errors,
        );
        assert!(result.err().unwrap().starts_with(ZIP_V1_LIMIT_ERROR));
        let files = prepare_export_files(
            vec![prepared_file(path.clone(), lower_bound)],
            6,
            &mut errors,
        )
        .unwrap();
        assert!(errors.is_empty());
        assert_eq!(files[0].session.size_bytes, 11);
        assert_eq!(read_exported_data(&path, 11).unwrap(), b"firstsecond");
        assert!(read_exported_data(&path, 10)
            .unwrap_err()
            .contains("大小变化"));
        assert!(read_exported_data(&path, 12)
            .unwrap_err()
            .contains("大小变化"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn export_manifest_counts_toward_the_limit_before_buffering_payloads() {
        let entry = prepared_file(PathBuf::new(), ZIP_V1_MAX_BYTES - 160);
        validate_zip_store_layout([export_file_layout(&entry)]).unwrap();
        let err = validate_export_layout(&[entry], "2026-11-18T00:00:00Z").unwrap_err();
        assert!(err.starts_with(ZIP_V1_LIMIT_ERROR), "{err}");
    }
}
