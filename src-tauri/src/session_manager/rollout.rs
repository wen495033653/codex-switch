use super::{
    codex_home::is_compressed_rollout,
    model::{ConversationMessage, SessionRuntime, SessionSummary, ThreadDynamicToolMetadata},
    util::{backup_stamp, first_non_empty, hex_bytes, non_empty, truncate_text},
};
use crate::{json_util::raw_string_field, time_util::parse_rfc3339_seconds};
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn conversation_title_from_summary(summary: &SessionSummary) -> String {
    summary
        .title
        .clone()
        .or_else(|| summary.first_user_message.clone())
        .map(|value| truncate_text(&value, 80))
        .unwrap_or_else(|| "未命名会话".to_string())
}

/// Keep the target's own settings separate from the first events in its inherited history.
pub(super) fn observe_runtime(runtime: &mut SessionRuntime, event: &Value) {
    let Some(payload) = event.get("payload") else {
        return;
    };
    let settings = match event.get("type").and_then(Value::as_str) {
        Some("event_msg") => match payload.get("type").and_then(Value::as_str) {
            Some("task_started") => payload,
            Some("thread_settings_applied") => &payload["thread_settings"],
            _ => return,
        },
        Some("session_meta" | "turn_context") => payload,
        _ => return,
    };
    set_first(
        &mut runtime.cwd,
        non_empty(raw_string_field(settings, "cwd")),
    );
    set_first(
        &mut runtime.model,
        non_empty(raw_string_field(settings, "model")),
    );
    set_first(
        &mut runtime.reasoning_effort,
        first_non_empty(&[
            raw_string_field(settings, "effort"),
            raw_string_field(settings, "reasoning_effort"),
        ]),
    );
    set_first(
        &mut runtime.approval_mode,
        first_non_empty(&[
            raw_string_field(settings, "approval_policy"),
            raw_string_field(settings, "approval_mode"),
        ]),
    );
    if runtime.sandbox_policy.is_none() {
        if let Some(policy) = settings
            .get("sandbox_policy")
            .filter(|policy| !policy.is_null())
        {
            runtime.sandbox_policy = Some(policy.to_string());
        }
    }
}

pub(super) fn parse_session_file_for_list(path: &Path) -> Result<SessionSummary, String> {
    parse_session_file_with_limit(path, false, Some(240))
}

pub(super) fn open_rollout(path: &Path) -> io::Result<Box<dyn BufRead>> {
    let file = fs::File::open(path)?;
    if is_compressed_rollout(path) {
        Ok(Box::new(BufReader::new(zstd::Decoder::new(file)?)))
    } else {
        Ok(Box::new(BufReader::new(file)))
    }
}

#[cfg(test)]
pub(super) fn parse_session_file(
    path: &Path,
    include_messages: bool,
) -> Result<SessionSummary, String> {
    parse_session_file_with_limit(path, include_messages, None)
}

fn parse_session_file_with_limit(
    path: &Path,
    include_messages: bool,
    max_lines: Option<usize>,
) -> Result<SessionSummary, String> {
    let mut reader =
        open_rollout(path).map_err(|err| format!("读取会话文件失败 {}: {err}", path.display()))?;
    let mut summary = SessionSummary::default();
    let mut valid_lines = 0usize;
    let mut flattened = false;
    let mut event_messages = Vec::new();
    let mut fallback_messages = Vec::new();
    let mut bytes = Vec::new();
    let mut line_index = 0usize;

    loop {
        if max_lines.is_some_and(|limit| line_index >= limit) {
            break;
        }
        bytes.clear();
        let read = reader
            .read_until(b'\n', &mut bytes)
            .map_err(|err| format!("读取会话文件失败 {}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        line_index += 1;
        // A line that is not UTF-8 is no JSON either; it is skipped like any unreadable line.
        let Ok(line) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        valid_lines += 1;
        let timestamp = non_empty(raw_string_field(&value, "timestamp"));
        update_summary_times(&mut summary, timestamp.as_deref());
        let event_type = raw_string_field(&value, "type");
        let payload = value.get("payload").unwrap_or(&Value::Null);

        if valid_lines == 1 {
            if let Some(runtime) = value.get("codex_switch_target") {
                summary.runtime = serde_json::from_value(runtime.clone())
                    .map_err(|err| format!("目标运行配置无效 {}: {err}", path.display()))?;
                flattened = true;
            }
        }
        if !flattened {
            observe_runtime(&mut summary.runtime, &value);
        }
        if event_type == "session_meta" {
            set_first(&mut summary.id, non_empty(raw_string_field(payload, "id")));
            set_first(&mut summary.source, session_source(payload));
            set_first(
                &mut summary.thread_source,
                non_empty(raw_string_field(payload, "thread_source")),
            );
            set_first(
                &mut summary.model_provider,
                non_empty(raw_string_field(payload, "model_provider")),
            );
            set_first(
                &mut summary.cli_version,
                non_empty(raw_string_field(payload, "cli_version")),
            );
            set_first(
                &mut summary.agent_nickname,
                non_empty(raw_string_field(payload, "agent_nickname")),
            );
            set_first(
                &mut summary.agent_role,
                non_empty(raw_string_field(payload, "agent_role")),
            );
            set_first(
                &mut summary.agent_path,
                non_empty(raw_string_field(payload, "agent_path")),
            );
            set_first(
                &mut summary.history_mode,
                non_empty(raw_string_field(payload, "history_mode")),
            );
            set_first(
                &mut summary.parent_thread_id,
                session_parent_thread_id(payload),
            );
            if summary.dynamic_tools.is_empty() {
                summary.dynamic_tools = session_dynamic_tools(payload);
            }
            continue;
        }

        let payload_type = raw_string_field(payload, "type");
        if event_type == "event_msg" {
            if payload_type == "thread_name_updated" && !flattened {
                set_first(
                    &mut summary.title,
                    first_non_empty(&[
                        raw_string_field(payload, "thread_name"),
                        raw_string_field(payload, "title"),
                        raw_string_field(payload, "name"),
                    ]),
                );
            } else if payload_type == "user_message" {
                if let Some(text) = readable_payload_text(payload) {
                    push_readable_message(
                        &mut event_messages,
                        "user",
                        text,
                        timestamp.clone(),
                        include_messages,
                    );
                }
            } else if payload_type == "agent_message" {
                if let Some(text) = readable_payload_text(payload) {
                    push_readable_message(
                        &mut event_messages,
                        "assistant",
                        text,
                        timestamp.clone(),
                        include_messages,
                    );
                }
            }
        } else if event_type == "response_item" && payload_type == "message" {
            let role = raw_string_field(payload, "role");
            if role == "user" || role == "assistant" {
                if let Some(text) = readable_payload_text(payload) {
                    push_readable_message(
                        &mut fallback_messages,
                        &role,
                        text,
                        timestamp.clone(),
                        include_messages,
                    );
                }
            }
        }
    }

    if valid_lines == 0 {
        summary.parse_error = Some("没有识别到有效 JSONL 事件".to_string());
    }

    let chosen = if event_messages.is_empty() {
        fallback_messages
    } else {
        event_messages
    };
    for message in &chosen {
        if message.role == "user" && summary.first_user_message.is_none() {
            summary.first_user_message = Some(message.text.clone());
        }
        if summary.preview.is_none() {
            summary.preview = Some(truncate_text(&message.text, 120));
        }
    }
    summary.messages = chosen;
    Ok(summary)
}

fn session_source(payload: &Value) -> Option<String> {
    let source = payload.get("source")?;
    if let Some(value) = source.as_str().map(str::to_string).and_then(non_empty) {
        return Some(value);
    }
    if source.is_object() || source.is_array() {
        return serde_json::to_string(source).ok();
    }
    None
}

fn session_parent_thread_id(payload: &Value) -> Option<String> {
    first_non_empty(&[
        raw_string_field(payload, "parent_thread_id"),
        raw_string_field(payload, "forked_from_id"),
        payload
            .pointer("/source/subagent/thread_spawn/parent_thread_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    ])
}

fn session_dynamic_tools(payload: &Value) -> Vec<ThreadDynamicToolMetadata> {
    let Some(items) = payload.get("dynamic_tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut tools = Vec::new();
    for item in items {
        let item_type = raw_string_field(item, "type");
        if item_type == "namespace" {
            let namespace = non_empty(raw_string_field(item, "name"));
            for tool in item
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(tool) = dynamic_tool_metadata(tool, namespace.clone()) {
                    tools.push(tool);
                }
            }
        } else if let Some(tool) = dynamic_tool_metadata(item, None) {
            tools.push(tool);
        }
    }
    tools
}

fn dynamic_tool_metadata(
    value: &Value,
    namespace: Option<String>,
) -> Option<ThreadDynamicToolMetadata> {
    if raw_string_field(value, "type") != "function" {
        return None;
    }
    let name = non_empty(raw_string_field(value, "name"))?;
    let input_schema = value
        .get("inputSchema")
        .or_else(|| value.get("input_schema"))
        .and_then(|schema| serde_json::to_string(schema).ok())
        .unwrap_or_else(|| "{}".to_string());
    Some(ThreadDynamicToolMetadata {
        name,
        description: raw_string_field(value, "description"),
        input_schema,
        defer_loading: value
            .get("deferLoading")
            .or_else(|| value.get("defer_loading"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        namespace,
    })
}

pub(super) fn readable_payload_text(payload: &Value) -> Option<String> {
    let message = raw_string_field(payload, "message");
    if !message.trim().is_empty() {
        return Some(message.trim().to_string());
    }

    if let Some(text_elements) = payload.get("text_elements").and_then(Value::as_array) {
        let text = text_elements
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            return Some(text);
        }
    }

    match payload.get("content") {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_string()),
        Some(Value::Array(items)) => {
            let text = items
                .iter()
                .filter_map(|item| {
                    item.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                })
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

fn push_readable_message(
    messages: &mut Vec<ConversationMessage>,
    role: &str,
    text: String,
    timestamp: Option<String>,
    include_messages: bool,
) {
    let text = text.trim().to_string();
    if text.is_empty() {
        return;
    }
    if include_messages || messages.is_empty() {
        messages.push(ConversationMessage {
            role: role.to_string(),
            text,
            timestamp,
            offset: None,
        });
    }
}

fn update_summary_times(summary: &mut SessionSummary, timestamp: Option<&str>) {
    let Some(timestamp) = timestamp else {
        return;
    };
    if parse_rfc3339_seconds(timestamp).is_none() {
        return;
    }
    if summary.created_at.is_none() {
        summary.created_at = Some(timestamp.to_string());
    }
    if summary
        .updated_at
        .as_deref()
        .and_then(parse_rfc3339_seconds)
        .is_none_or(|current| parse_rfc3339_seconds(timestamp).unwrap_or(current) >= current)
    {
        summary.updated_at = Some(timestamp.to_string());
    }
}

pub(super) fn copy_session_with_new_id(
    source: &Path,
    target: &Path,
    old_id: &str,
    new_id: &str,
) -> Result<(), String> {
    let mut content = Vec::new();
    open_rollout(source)
        .and_then(|mut reader| reader.read_to_end(&mut content))
        .map_err(|err| format!("读取会话文件失败 {}: {err}", source.display()))?;
    let output = rewrite_session_id_content(&content, old_id, new_id)?;
    let write_error = |err| {
        format!(
            "写入修改 ID 后的会话失败 {} -> {}: {err}",
            source.display(),
            target.display()
        )
    };
    let mut file = fs::File::create_new(target).map_err(write_error)?;
    let result = if is_compressed_rollout(target) {
        zstd::Encoder::new(&mut file, 0).and_then(|mut encoder| {
            encoder.write_all(&output)?;
            encoder.finish().map(|_| ())
        })
    } else {
        file.write_all(&output)
    };
    drop(file);
    result.map_err(|err| {
        let mut error = write_error(err);
        if let Err(cleanup) = fs::remove_file(target) {
            error.push_str(&format!(
                "；清理未完成目标失败 {}: {cleanup}",
                target.display()
            ));
        }
        error
    })
}

pub(super) fn rewrite_session_id_content(
    content: &[u8],
    old_id: &str,
    new_id: &str,
) -> Result<Vec<u8>, String> {
    let mut output = Vec::with_capacity(content.len());
    for segment in content.split_inclusive(|byte| *byte == b'\n') {
        let (line, line_ending) = split_line_ending(segment);
        // Blank, non-UTF-8 and non-JSON lines hold no id to rewrite and are copied unchanged.
        let value = std::str::from_utf8(line)
            .ok()
            .filter(|line| !line.trim().is_empty())
            .and_then(|line| serde_json::from_str::<Value>(line).ok());
        let Some(mut value) = value else {
            output.extend_from_slice(segment);
            continue;
        };
        replace_exact_string_value(&mut value, old_id, new_id);
        let updated = serde_json::to_vec(&value)
            .map_err(|err| format!("序列化修改 ID 后的会话失败: {err}"))?;
        output.extend_from_slice(&updated);
        output.extend_from_slice(line_ending);
    }
    Ok(output)
}

fn replace_exact_string_value(value: &mut Value, old_value: &str, new_value: &str) {
    match value {
        Value::String(text) if text == old_value => *text = new_value.to_string(),
        Value::Array(items) => {
            for item in items {
                replace_exact_string_value(item, old_value, new_value);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                replace_exact_string_value(item, old_value, new_value);
            }
        }
        _ => {}
    }
}

fn split_line_ending(segment: &[u8]) -> (&[u8], &[u8]) {
    if let Some(line) = segment.strip_suffix(b"\r\n") {
        (line, b"\r\n")
    } else if let Some(line) = segment.strip_suffix(b"\n") {
        (line, b"\n")
    } else {
        (segment, b"")
    }
}

fn set_first(target: &mut Option<String>, value: Option<String>) {
    if target.is_none() {
        *target = value;
    }
}

pub(super) fn new_session_id(seed: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let digest = Sha256::digest(format!("{seed}-{nanos}-{}", backup_stamp()).as_bytes());
    let hex = hex_bytes(&digest);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}
