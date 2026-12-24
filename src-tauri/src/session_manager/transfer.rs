use super::{
    catalog::{conversation_from_path, read_current_state_conversations},
    codex_home::{
        append_session_index_entries, compressed_rollout_path, conversation_path_key,
        ensure_session_relative_path, is_compressed_rollout, is_jsonl_file, logical_rollout_path,
        normalize_relative_path, normalize_status, read_existing_session_index, read_session_index,
        resolve_codex_root, resolve_rollout_file, session_index_entry, status_from_relative_path,
        validate_codex_root, validate_session_file_path,
    },
    model::{ManifestSession, SessionRuntime},
    rollout::{observe_runtime, open_rollout, parse_session_file_for_list},
    state_db::{
        backup_state_database_file, read_import_threads, thread_metadata_from_manifest,
        upsert_state_threads, ExistingThread,
    },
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
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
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
    pub(super) dependencies: HashSet<String>,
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

    let bundle = collect_export_bundle(&root, relative_paths).inspect_err(|err| {
        log_event(
            "session_manager_export_error",
            json!({"root":root, "error":err}),
        );
    })?;
    if bundle.sessions.is_empty() {
        log_event(
            "session_manager_export_error",
            json!({"root":root, "errors":bundle.errors}),
        );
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
        if item.status != status || item.id.trim().is_empty() {
            bundle.errors.push(format!(
                "{}: 会话 ID 为空或目录归档状态与路径不一致",
                path.display()
            ));
            continue;
        }
        selected.push(ExportFile {
            path,
            session: ManifestSession {
                id: item.id,
                name: item.name,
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

    let mut batch = RolloutBatch::default();
    for ExportFile { path, session } in prepared {
        let data = match read_exported_data(&path, session.size_bytes as usize) {
            Ok(data) => data,
            Err(err) => {
                bundle.errors.push(err);
                continue;
            }
        };
        let relative = PathBuf::from(&session.relative_path);
        if let Err(err) = validate_rollout_identity(&data, &relative, &session.id, true) {
            bundle.errors.push(format!("{}: {err}", path.display()));
            continue;
        }
        batch.add(session, relative, data, true)?;
    }
    for (session, data, _) in
        batch.flatten(&mut RolloutFiles::new(root), HistorySource::Original)?
    {
        bundle.total_size += session.size_bytes;
        bundle.entries.push((session.relative_path.clone(), data));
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

fn rollout_header(data: &[u8]) -> Result<Value, String> {
    let line = data.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let meta: Value =
        serde_json::from_slice(line).map_err(|err| format!("会话首行 JSON 无效: {err}"))?;
    if meta.get("type").and_then(Value::as_str) != Some("session_meta") {
        return Err("会话首行不是 session_meta".to_string());
    }
    Ok(meta)
}

fn session_meta_id(meta: &Value) -> Result<&str, String> {
    meta.pointer("/payload/id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| "会话首行缺少有效 payload.id".to_owned())
}

fn history_base(meta: &Value) -> Result<Option<HistoryBase>, String> {
    let Some(value) = meta
        .pointer("/payload/history_base")
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    let history: HistoryBase = serde_json::from_value(value.clone())
        .map_err(|err| format!("history_base 格式无效: {err}"))?;
    if history.thread_id.trim().is_empty() {
        return Err("history_base.thread_id 不能为空".to_string());
    }
    Ok(Some(history))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HistorySource {
    Original,
    LocalFallback,
}

#[derive(Clone)]
struct RawRollout {
    relative: PathBuf,
    data: Arc<Vec<u8>>,
    source: HistorySource,
}

struct RolloutChainSegment {
    session_id: String,
    data: Arc<Vec<u8>>,
    end_byte: usize,
}

#[derive(Default)]
struct RolloutBatch {
    raw: HashMap<String, RawRollout>,
    sessions: Vec<(ManifestSession, String)>,
    thread_ids: HashSet<String>,
}

type FlattenedSession = (ManifestSession, Vec<u8>, HashSet<String>);

impl RolloutBatch {
    fn add(
        &mut self,
        session: ManifestSession,
        relative: PathBuf,
        data: Vec<u8>,
        main: bool,
    ) -> Result<(), String> {
        let reference = rollout_reference_id(&relative, &session.id);
        if let Some(other) = self.raw.get(&reference) {
            if *other.data != data {
                return Err(format!(
                    "会话引用 ID {reference} 内容冲突: {} 与 {}",
                    other.relative.display(),
                    relative.display()
                ));
            }
        } else {
            self.raw.insert(
                reference.clone(),
                RawRollout {
                    relative,
                    data: Arc::new(data),
                    source: HistorySource::Original,
                },
            );
        }
        if main {
            if !self.thread_ids.insert(session.id.clone()) {
                return Err(format!("主会话 ID {} 重复，不能写入多个路径", session.id));
            }
            self.sessions.push((session, reference));
        }
        Ok(())
    }

    /// All selected files must remain available in their original form until the last fork
    /// is resolved. Drop the cache before taking ownership of any unchanged byte buffers.
    fn flatten(
        mut self,
        disk: &mut RolloutFiles<'_>,
        disk_source: HistorySource,
    ) -> Result<Vec<FlattenedSession>, String> {
        let mut remaining = ZIP_V1_MAX_BYTES;
        let mut results = Vec::with_capacity(self.sessions.len());
        for (mut session, reference) in self.sessions {
            let target = self.raw[&reference].clone();
            let (data, dependencies) =
                flatten_rollout_with_resolver(&reference, target, remaining, |id| {
                    if let Some(raw) = self.raw.get(id) {
                        return Ok(raw.clone());
                    }
                    let (relative, data) = read_history_rollout_from_root(disk, id)?;
                    let raw = RawRollout {
                        relative,
                        data: Arc::new(data),
                        source: disk_source,
                    };
                    self.raw.insert(id.to_owned(), raw.clone());
                    Ok(raw)
                })
                .map_err(|err| format!("{}: {err}", session.relative_path))?;
            session.size_bytes = data.len() as u64;
            remaining = remaining.checked_sub(session.size_bytes).ok_or_else(|| {
                format!(
                    "{ZIP_V1_LIMIT_ERROR}；合并历史后的会话 {} 超出剩余容量",
                    session.id
                )
            })?;
            if session.sha256.is_empty() || !dependencies.is_empty() {
                session.sha256 = sha256_bytes(&data);
            }
            results.push((session, data, dependencies));
        }
        drop(self.raw);
        Ok(results
            .into_iter()
            .map(|(session, data, dependencies)| {
                (session, Arc::unwrap_or_clone(data), dependencies)
            })
            .collect())
    }
}

fn read_history_rollout_from_root(
    disk: &mut RolloutFiles<'_>,
    thread_id: &str,
) -> Result<(PathBuf, Vec<u8>), String> {
    let root = disk.root;
    let (path, relative) = disk.find_rollout_by_id(thread_id)?;
    let metadata =
        fs::metadata(&path).map_err(|err| format!("历史依赖 {thread_id} 不可读: {err}"))?;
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

fn flatten_rollout_with_resolver(
    reference: &str,
    target: RawRollout,
    remaining: u64,
    mut resolve_parent: impl FnMut(&str) -> Result<RawRollout, String>,
) -> Result<(Arc<Vec<u8>>, HashSet<String>), String> {
    let meta = rollout_header(&target.data)?;
    let mut next_history = history_base(&meta)?;
    let mut runtime = SessionRuntime::default();
    let mode = meta
        .pointer("/payload/history_mode")
        .and_then(Value::as_str);
    if next_history.is_some()
        || mode == Some("paginated")
        || (mode.is_none() && meta.get("ordinal").is_some())
    {
        validate_ordinals(
            &target.data,
            reference,
            next_history.as_ref(),
            None,
            |event| {
                observe_runtime(&mut runtime, event);
            },
        )?;
    }
    let mut dependencies = HashSet::new();
    if next_history.is_none() {
        return Ok((target.data, dependencies));
    }
    let mut segments = vec![RolloutChainSegment {
        session_id: session_meta_id(&meta)?.to_owned(),
        end_byte: target.data.len(),
        data: target.data,
    }];
    while let Some(history) = next_history {
        let id = &history.thread_id;
        if id == reference || !dependencies.insert(id.clone()) {
            return Err(format!("历史依赖存在循环引用: {id}"));
        }
        let parent = resolve_parent(id)?;
        let header = rollout_header(&parent.data)?;
        next_history = history_base(&header)?;
        if let Some(base) = &next_history {
            if base.thread_id == reference || dependencies.contains(&base.thread_id) {
                return Err(format!("历史依赖存在循环引用: {}", base.thread_id));
            }
        }
        let end_byte =
            validate_history_base_file(&parent.data, &parent.relative, &history, parent.source)?;
        segments.push(RolloutChainSegment {
            session_id: session_meta_id(&header)?.to_owned(),
            data: parent.data,
            end_byte,
        });
    }
    segments.reverse();
    let merged = flatten_rollout_segments(&segments, meta, &runtime, remaining)?;
    Ok((Arc::new(merged), dependencies))
}

/// Each source file starts with its own empty usage cursor. Persist the values that the
/// native lines supplied for this response only. Synthesizing thread_settings_applied would
/// also change the settings used to resume the session.
#[derive(Default)]
struct UsageContext {
    provider: String,
    model: String,
    service_tier: String,
}

impl UsageContext {
    fn observe(&mut self, entry: &mut Value) {
        let payload = &entry["payload"];
        let set = |target: &mut String, raw: &Value| {
            if let Some(s) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                *target = s.to_owned();
            }
        };
        match entry["type"].as_str() {
            Some("session_meta") => set(&mut self.provider, &payload["model_provider"]),
            Some("turn_context") => set(&mut self.model, &payload["model"]),
            Some("event_msg") if payload["type"] == "thread_settings_applied" => {
                let settings = &payload["thread_settings"];
                set(&mut self.model, &settings["model"]);
                set(&mut self.provider, &settings["model_provider_id"]);
                if let Some(tier) = settings.get("service_tier") {
                    self.service_tier = tier.as_str().unwrap_or_default().trim().to_owned();
                }
            }
            Some("token_usage_record") if entry.get("codex_switch_origin").is_none() => {
                entry["codex_switch_origin"] = json!({
                    "thread_id": payload["thread_id"],
                    "provider": self.provider,
                    "model": self.model,
                    "service_tier": self.service_tier,
                });
            }
            _ => {}
        }
    }
}

fn flatten_rollout_segments(
    segments: &[RolloutChainSegment],
    mut target_meta: Value,
    runtime: &SessionRuntime,
    remaining: u64,
) -> Result<Vec<u8>, String> {
    let target = segments.last().ok_or_else(|| "会话链为空".to_string())?;
    if let Some(payload) = target_meta
        .get_mut("payload")
        .and_then(Value::as_object_mut)
    {
        payload.remove("history_base");
        payload.remove("forked_from_id");
        payload.remove("forked_from_ordinal_exclusive");
    }
    target_meta["ordinal"] = json!(0);
    target_meta["codex_switch_target"] = json!(runtime);
    let capacity = segments.iter().try_fold(0usize, |size, segment| {
        size.checked_add(segment.end_byte)
            .filter(|total| *total as u64 <= remaining)
            .ok_or_else(|| format!("{ZIP_V1_LIMIT_ERROR}；合并历史有效前缀超出剩余容量"))
    })?;
    let mut merged = Vec::with_capacity(capacity);
    serde_json::to_writer(&mut merged, &target_meta)
        .map_err(|err| format!("序列化合并后的 session_meta 失败: {err}"))?;
    merged.push(b'\n');

    let target_id = target.session_id.as_str();
    let mut next_ordinal: u64 = 1;
    for segment in segments {
        let mut usage = UsageContext::default();
        let mut lines = segment.data[..segment.end_byte]
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.trim_ascii().is_empty());
        if let Some(header) = lines.next() {
            usage.observe(&mut rollout_header(header)?);
        }
        for line in lines {
            let mut entry: Value = serde_json::from_slice(line).map_err(|err| {
                format!("合并历史会话 {} 时 JSON 无效: {err}", segment.session_id)
            })?;
            usage.observe(&mut entry);
            entry["ordinal"] = json!(next_ordinal);
            next_ordinal += 1;
            if segment.session_id != target_id {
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
    if is_compressed_rollout(path) {
        Path::new(path.file_stem()?).file_stem()?.to_str()
    } else if is_jsonl_file(path) {
        path.file_stem()?.to_str()
    } else {
        None
    }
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
    history: &HistoryBase,
    source: HistorySource,
) -> Result<usize, String> {
    let id = &history.thread_id;
    let meta = validate_rollout_identity(data, relative_path, id, false)?;
    let base = history_base(&meta)?;
    let offset = usize::try_from(history.end_byte_offset)
        .ok()
        .filter(|&offset| offset <= data.len() && (offset == 0 || data[offset - 1] == b'\n'));
    // Only original, unflattened source bytes may recover from a provider-sync size change.
    // An ordinal in a locally imported parent can refer to a completely different event.
    let flattened = meta.get("codex_switch_target").is_some();
    if source == HistorySource::LocalFallback && (flattened || offset.is_none()) {
        return Err(format!(
            "本地历史会话 {id} 无法确认原始分页边界，请提供包含原始依赖的导出包"
        ));
    }
    if let Some(offset) = offset {
        let (end, _) = validate_ordinals(&data[..offset], id, base.as_ref(), None, |_| {})?;
        if end != history.end_ordinal_exclusive {
            return Err(format!("历史会话 {id} 的 history_base 序号边界不匹配"));
        }
        return Ok(offset);
    }
    if flattened {
        return Err(format!("已拍平的历史会话 {id} 无法按序号回退"));
    }
    let (_, end_byte) = validate_ordinals(
        data,
        id,
        base.as_ref(),
        Some(history.end_ordinal_exclusive),
        |_| {},
    )?;
    Ok(end_byte)
}

/// With an ordinal limit, stop immediately after its last complete record. With an exact
/// byte boundary, validate the entire supplied prefix, including the segment's first ordinal.
fn validate_ordinals(
    data: &[u8],
    id: &str,
    base: Option<&HistoryBase>,
    stop: Option<u64>,
    mut observe: impl FnMut(&Value),
) -> Result<(u64, usize), String> {
    let mut expected = base.map_or(0, |base| base.end_ordinal_exclusive);
    let mut offset = 0;
    for line in data.split_inclusive(|byte| *byte == b'\n') {
        offset += line.len();
        if line.trim_ascii().is_empty() {
            continue;
        }
        let entry: Value = serde_json::from_slice(line)
            .map_err(|err| format!("会话 {id} 在字节 {offset} 附近 JSON 无效: {err}"))?;
        let ordinal = entry
            .get("ordinal")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("会话 {id} 缺少分页序号，预期 {expected}"))?;
        if ordinal != expected {
            return Err(format!(
                "会话 {id} 的分页序号不连续，预期 {expected}，实际 {ordinal}"
            ));
        }
        observe(&entry);
        expected = expected
            .checked_add(1)
            .ok_or_else(|| format!("会话 {id} 的分页序号超出范围"))?;
        if stop == Some(expected) {
            return Ok((expected, offset));
        }
    }
    if stop.is_some() || offset == 0 {
        return Err(format!("历史会话 {id} 的 history_base 序号边界不匹配"));
    }
    Ok((expected, offset))
}

/// A reference names one physical segment. Enumerate the two session directories only once
/// per locked phase, even when several selected threads have long, shared chains.
struct RolloutFiles<'a> {
    root: &'a Path,
    by_reference: Option<HashMap<String, Vec<PathBuf>>>,
}

impl<'a> RolloutFiles<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            by_reference: None,
        }
    }

    fn paths(&mut self, id: &str) -> Result<&[PathBuf], String> {
        if self.by_reference.is_none() {
            let mut files: HashMap<String, Vec<PathBuf>> = HashMap::new();
            let mut pending = vec![
                self.root.join("sessions"),
                self.root.join("archived_sessions"),
            ];
            while let Some(directory) = pending.pop() {
                let entries = match fs::read_dir(&directory) {
                    Ok(entries) => entries,
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => return Err(format!("查找会话失败 {}: {err}", directory.display())),
                };
                for entry in entries {
                    let entry = entry.map_err(|err| {
                        format!("读取会话目录 {} 失败: {err}", directory.display())
                    })?;
                    let path = entry.path();
                    let kind = entry
                        .file_type()
                        .map_err(|err| format!("读取会话路径失败 {}: {err}", path.display()))?;
                    if kind.is_dir() {
                        pending.push(path);
                    } else if kind.is_file() {
                        if let Some(stem) = rollout_stem(&path) {
                            let reference = parse_rollout_file_ids(&path)
                                .map(|ids| ids.file_id)
                                .unwrap_or_else(|| stem.strip_prefix("rollout-").unwrap_or(stem));
                            files.entry(reference.to_owned()).or_default().push(path);
                        }
                    }
                }
            }
            self.by_reference = Some(files);
        }
        Ok(self
            .by_reference
            .as_ref()
            .and_then(|files| files.get(id))
            .map_or(&[], Vec::as_slice))
    }

    fn find_rollout_by_id(&mut self, id: &str) -> Result<(PathBuf, PathBuf), String> {
        let root = self.root;
        let paths = self.paths(id)?;
        let path = match paths {
            [] => return Err(format!("历史依赖缺失: history_base.thread_id={id}")),
            [path] => path,
            [first, second, ..] => {
                return Err(format!(
                    "历史会话 {id} 存在多个副本: {} 与 {}",
                    first.display(),
                    second.display()
                ))
            }
        };
        let logical = logical_rollout_path(path);
        let relative = logical
            .strip_prefix(root)
            .map_err(|_| format!("历史会话 {id} 位于 Codex 数据目录外"))?;
        Ok((path.clone(), relative.to_path_buf()))
    }

    fn import_conflict(
        &mut self,
        session: &ManifestSession,
        target: &Path,
        existing: &HashMap<String, ExistingThread>,
    ) -> Result<Option<String>, String> {
        if let Some(reason) = existing
            .get(&session.id)
            .and_then(|row| row.path_conflict(target))
        {
            return Ok(Some(reason));
        }
        let reference = rollout_reference_id(target, &session.id);
        for path in self.paths(&reference)? {
            if conversation_path_key(&logical_rollout_path(path)) != conversation_path_key(target) {
                return Ok(Some(format!(
                    "同一会话引用 {reference} 已存在于其他路径: {}",
                    path.display()
                )));
            }
        }
        Ok(None)
    }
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

    let archived_count = manifest
        .sessions
        .iter()
        .filter(|s| s.status == "archived")
        .count();
    let active_count = manifest.sessions.len() - archived_count;
    let mut batch = RolloutBatch::default();
    for (main, sessions) in [(true, manifest.sessions), (false, manifest.dependencies)] {
        for session in sessions {
            let (relative, data) =
                read_validated_archive_entry(archive, &session, main).map_err(|err| {
                    format!(
                        "导入包包含不完整会话，未写入任何文件: {}: {err}",
                        session.relative_path
                    )
                })?;
            batch.add(session, relative, data, main)?;
        }
    }

    let _io_guard = lock_codex_session_io("检查会话导入冲突")?;
    let mut disk = RolloutFiles::new(root);
    let sessions = batch.flatten(&mut disk, HistorySource::LocalFallback)?;
    let existing = read_import_threads(root, sessions.iter().map(|(s, _, _)| s.id.as_str()))?;
    let mut candidates = Vec::with_capacity(sessions.len());
    let mut conflicts = Vec::new();
    let mut merged = HashSet::new();
    for (session, data, dependencies) in sessions {
        let target_path = root.join(normalize_relative_path(&session.relative_path)?);
        let path_conflict = disk.import_conflict(&session, &target_path, &existing)?;
        let action = if path_conflict.is_some() {
            ImportAction::Conflict
        } else {
            match existing_import_file(root, &target_path)? {
                Some((_, sha)) if sha == session.sha256 => ImportAction::SkipSame,
                Some(_) => ImportAction::Conflict,
                None => ImportAction::Import,
            }
        };
        let candidate = ImportCandidate {
            manifest: session,
            data,
            target_path,
            action,
            index_on_import: true,
            dependencies,
        };
        match action {
            ImportAction::Conflict => conflicts.push(import_conflict_json(
                &candidate,
                path_conflict
                    .as_deref()
                    .unwrap_or("同路径会话内容不同，未覆盖"),
            )),
            ImportAction::Import => merged.extend(candidate.dependencies.iter().cloned()),
            ImportAction::SkipSame => {}
        }
        candidates.push(candidate);
    }

    Ok(PreparedImport {
        candidates,
        conflicts,
        active_count,
        archived_count,
        merged_dependencies: merged.len(),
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
    let prepared = prepare_import_candidates_from_archive(&root, &archive).inspect_err(|err| {
        log_event(
            "session_manager_import_apply_error",
            json!({"root": root, "stage":"prepare", "error":err}),
        )
    })?;
    drop(archive);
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

    let outcome = apply_import_candidates(&root, &candidates).inspect_err(|err| {
        log_event(
            "session_manager_import_apply_error",
            json!({"root": root, "stage":"apply", "error":err}),
        )
    })?;
    conflicts.extend(outcome.conflicts);
    errors.extend(outcome.errors);
    let mut message = format!(
        "导入完成：{} 个会话导入，{} 个会话跳过，{} 个冲突",
        outcome.imported,
        outcome.skipped,
        conflicts.len()
    );
    if outcome.merged_dependencies > 0 {
        message.push_str(&format!(
            "（已合并 {} 个历史依赖）",
            outcome.merged_dependencies
        ));
    }
    if !outcome.warnings.is_empty() {
        message.push_str(&format!(
            "，{} 条提示（{}）",
            outcome.warnings.len(),
            outcome.warnings.join("；")
        ));
    }
    if let Some(first) = errors.first() {
        message.push_str(&format!("，{} 个失败（{first}）", errors.len()));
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
            "merged_dependencies": outcome.merged_dependencies,
            "warnings": outcome.warnings,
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
    pub(super) merged_dependencies: usize,
    pub(super) warnings: Vec<String>,
    pub(super) conflicts: Vec<Value>,
    pub(super) errors: Vec<String>,
    pub(super) sqlite_updated: usize,
    pub(super) sqlite_error: Option<String>,
    pub(super) state_backup_path: Option<PathBuf>,
}

/// Writes the confirmed candidates under the session I/O lock. The classification shown in the
/// confirmation dialog predates user confirmation, so it is re-checked here: new files are created
/// with `create_new` (a file that appeared meanwhile is a conflict, never overwritten) and
/// "same content" skips are re-hashed. Only successfully parsed files enter the index transaction.
pub(super) fn apply_import_candidates(
    root: &Path,
    candidates: &[ImportCandidate],
) -> Result<ImportApplyOutcome, String> {
    let _io_guard = lock_codex_session_io("导入会话")?;
    validate_import_lineage_locked(candidates)?;
    let existing = read_import_threads(
        root,
        candidates
            .iter()
            .filter(|c| c.index_on_import && c.action != ImportAction::Conflict)
            .map(|c| c.manifest.id.as_str()),
    )?;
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
        merged_dependencies: 0,
        warnings: Vec::new(),
        conflicts: Vec::new(),
        errors: Vec::new(),
        sqlite_updated: 0,
        sqlite_error: None,
        state_backup_path,
    };
    let mut disk = RolloutFiles::new(root);
    let mut indexed = Vec::new();
    let mut merged = HashSet::<&String>::new();
    for candidate in candidates {
        if candidate.action == ImportAction::Conflict {
            continue;
        }
        if let Some(reason) =
            disk.import_conflict(&candidate.manifest, &candidate.target_path, &existing)?
        {
            outcome
                .conflicts
                .push(import_conflict_json(candidate, &reason));
            continue;
        }
        match candidate.action {
            ImportAction::Import => match write_new_import_file(candidate) {
                Ok(()) => {
                    if candidate.index_on_import {
                        outcome.imported += 1;
                        merged.extend(&candidate.dependencies);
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

    outcome.merged_dependencies = merged.len();
    if !indexed.is_empty() {
        update_import_indexes(root, &indexed, &existing, &mut outcome);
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
                "indexCandidates": indexed.len(),
                "errors": outcome.errors,
                "sqliteError": outcome.sqlite_error
            }),
        );
    }
    Ok(outcome)
}

fn update_import_indexes(
    root: &Path,
    indexed: &[(&ImportCandidate, PathBuf)],
    existing: &HashMap<String, ExistingThread>,
    outcome: &mut ImportApplyOutcome,
) {
    let index = match read_existing_session_index(root, &mut outcome.warnings) {
        Ok(index) => index,
        Err(err) => {
            outcome
                .errors
                .push(format!("{err}；会话文件已保留，未更新名称和数据库索引"));
            return;
        }
    };
    let mut metadata = Vec::with_capacity(indexed.len());
    let mut entries = Vec::new();
    for (candidate, path) in indexed {
        let session = &candidate.manifest;
        let summary = match parse_session_file_for_list(path) {
            Ok(summary)
                if summary.parse_error.is_none() && summary.id.as_ref() == Some(&session.id) =>
            {
                summary
            }
            Ok(summary) => {
                outcome.errors.push(format!(
                    "会话摘要无效 {}: {}，未写入索引",
                    path.display(),
                    summary.parse_error.as_deref().unwrap_or("会话 ID 不匹配")
                ));
                continue;
            }
            Err(err) => {
                outcome.errors.push(format!("{err}，未写入索引"));
                continue;
            }
        };
        let mut item = thread_metadata_from_manifest(session, path, &summary);
        let local = index
            .as_ref()
            .and_then(|index| session_index_entry(index, &session.id));
        let local_name = local.and_then(|entry| entry.thread_name.as_ref());
        item.repair_only = candidate.action == ImportAction::SkipSame;
        if item.repair_only {
            let name = existing
                .get(&session.id)
                .and_then(|row| row.name.clone())
                .or_else(|| local_name.cloned());
            if let Some(name) = name {
                item.title = name.clone();
                item.name = Some(name);
            }
        }
        if let Some(name) = &item.name {
            let keep_local = item.repair_only
                && local.is_some_and(|entry| entry.thread_name.is_some() || entry.title.is_some());
            if !keep_local && local_name != Some(name) {
                entries.push((
                    session.id.clone(),
                    name.clone(),
                    session.updated_at.clone().unwrap_or_else(now_string),
                ));
            }
        }
        metadata.push(item);
    }
    match upsert_state_threads(root, &metadata) {
        Ok(updated) => outcome.sqlite_updated = updated,
        Err(err) => {
            outcome.sqlite_error = Some(err);
            return;
        }
    }
    if index.is_none() {
        outcome
            .warnings
            .push("session_index.jsonl 不存在，已跳过名称索引回写，未新建文件".to_string());
    } else if let Err(err) = append_session_index_entries(root, &entries) {
        outcome
            .errors
            .push(format!("{err}；会话文件已保留，重新导入可补写名称索引"));
    }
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
    if !is_compressed_rollout(&path) {
        let compressed = compressed_rollout_path(logical_path);
        if compressed
            .try_exists()
            .map_err(|err| format!("检查压缩会话失败 {}: {err}", compressed.display()))?
        {
            return Err(format!(
                "会话同时存在明文和压缩副本，无法确认导入目标: {}",
                logical_path.display()
            ));
        }
    }
    let sha = open_rollout(&path)
        .and_then(sha256_reader)
        .map_err(|err| format!("读取会话文件失败 {}: {err}", path.display()))?;
    Ok(Some((path, sha)))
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
) -> Result<Value, String> {
    let value = rollout_header(data)?;
    let expected_meta_id = match parse_rollout_file_ids(relative_path) {
        Some(ids) => {
            let segment_alias =
                !index_on_import && ids.is_rotated_segment && expected_id == ids.file_id;
            if expected_id != ids.session_id && !segment_alias {
                return Err(format!(
                    "会话 ID 不匹配，要求 {expected_id}，文件名记录 {}",
                    ids.session_id
                ));
            }
            ids.session_id
        }
        None => expected_id,
    };
    let actual_id = session_meta_id(&value)?;
    if actual_id != expected_meta_id {
        return Err(format!(
            "会话 ID 不匹配，要求 {expected_meta_id}，payload.id 为 {actual_id}"
        ));
    }
    Ok(value)
}

#[cfg(test)]
pub(super) fn validate_import_lineage(
    _root: &Path,
    candidates: &[ImportCandidate],
) -> Result<(), String> {
    let _io_guard = lock_codex_session_io("检查导入会话历史依赖")?;
    validate_import_lineage_locked(candidates)
}

// The confirmation step receives only immutable, self-contained snapshots. Never resolve a
// second, potentially different, set of parents after the user has confirmed the import.
fn validate_import_lineage_locked(candidates: &[ImportCandidate]) -> Result<(), String> {
    for candidate in candidates {
        if history_base(&rollout_header(&candidate.data)?)?.is_some() {
            return Err(format!(
                "导入会话 {} 仍含未合并的历史依赖",
                candidate.manifest.id
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_manager::backup::unique_backup_id;

    #[test]
    fn unmodified_rollouts_reuse_the_original_allocation() {
        let mut batch = RolloutBatch::default();
        let session = prepared_file(PathBuf::new(), 0).session;
        let relative = PathBuf::from(&session.relative_path);
        let data = br#"{"type":"session_meta","payload":{"id":"fixture"}}"#.to_vec();
        let original = data.as_ptr();
        batch.add(session, relative, data, true).unwrap();
        let entries = batch
            .flatten(
                &mut RolloutFiles::new(Path::new(".")),
                HistorySource::Original,
            )
            .unwrap();
        assert_eq!(entries[0].1.as_ptr(), original);
    }

    #[test]
    fn explicit_settings_override_the_segment_provider_and_existing_origins_survive() {
        let mut context = UsageContext::default();
        context.observe(&mut json!({"type":"session_meta","payload":{"model_provider":"openai"}}));
        context.observe(&mut json!({"type":"event_msg","payload":{
            "type":"thread_settings_applied",
            "thread_settings":{"model_provider_id":"api","model":"gpt-6.2-sol","service_tier":"priority"}
        }}));
        let mut record = json!({"type":"token_usage_record","payload":{"thread_id":"thread"}});
        context.observe(&mut record);
        UsageContext::default().observe(&mut record);
        assert_eq!(
            record["codex_switch_origin"],
            json!({
                "provider":"api","model":"gpt-6.2-sol","service_tier":"priority","thread_id":"thread"
            })
        );
    }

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
                name: None,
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
