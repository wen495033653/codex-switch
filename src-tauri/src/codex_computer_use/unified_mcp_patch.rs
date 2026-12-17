use super::model::PatchState;
use serde_json::Value;
use std::path::Path;

pub(super) const DEFAULT_UNIFIED_BROWSER_SERVICE: &str = "@oai/browser-desktop/service";

pub(super) fn format_service_path_for_mcp(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    trimmed.replace('\\', "/")
}

pub(super) fn inspect_unified_cua_mcp_json(
    content: &str,
    expected_browser_service_path: &Path,
) -> PatchState {
    let Some(current_browser) = extract_browser_service_value(content) else {
        return PatchState::Unrecognized;
    };
    let expected = format_service_path_for_mcp(expected_browser_service_path);
    if service_paths_match(&current_browser, &expected) {
        return PatchState::Applied;
    }
    if current_browser == DEFAULT_UNIFIED_BROWSER_SERVICE {
        return PatchState::Pending {
            has_existing_patch: false,
        };
    }
    if is_local_browser_service_redirect(&current_browser, expected_browser_service_path) {
        return PatchState::Pending {
            has_existing_patch: true,
        };
    }
    PatchState::Unrecognized
}

pub(super) fn apply_unified_cua_mcp_redirect(
    content: &str,
    expected_browser_service_path: &Path,
) -> Result<(PatchState, Option<(String, String)>), String> {
    let state = inspect_unified_cua_mcp_json(content, expected_browser_service_path);
    if !matches!(state, PatchState::Pending { .. }) {
        return Ok((state, None));
    }
    let Some(original_browser) = extract_browser_service_value(content) else {
        return Ok((PatchState::Unrecognized, None));
    };
    let expected = format_service_path_for_mcp(expected_browser_service_path);
    let updated = replace_browser_service_in_mcp_json(content, &expected)?;
    Ok((state, Some((original_browser, updated))))
}

pub(super) fn restore_unified_cua_mcp_redirect(
    content: &str,
    expected_browser_service_path: &Path,
    original_browser_value: &str,
) -> Result<Option<String>, String> {
    let state = inspect_unified_cua_mcp_json(content, expected_browser_service_path);
    let should_restore = matches!(
        state,
        PatchState::Applied
            | PatchState::Pending {
                has_existing_patch: true
            }
    );
    if !should_restore {
        return Ok(None);
    }
    let target_value = original_browser_value.trim();
    if target_value.is_empty() {
        return Ok(None);
    }
    let restored = replace_browser_service_in_mcp_json(content, target_value)?;
    Ok(Some(restored))
}

fn extract_browser_service_value(content: &str) -> Option<String> {
    let root: Value = serde_json::from_str(content).ok()?;
    let trusted_raw = root
        .get("mcpServers")?
        .get("cua_repl")?
        .get("env")?
        .get("NODE_REPL_TRUSTED_SERVICES")?
        .as_str()?;
    let trusted: Value = serde_json::from_str(trusted_raw).ok()?;
    trusted.get("browser")?.as_str().map(str::to_string)
}

fn replace_browser_service_in_mcp_json(
    content: &str,
    new_browser_value: &str,
) -> Result<String, String> {
    let mut root: Value = serde_json::from_str(content)
        .map_err(|err| format!("解析 unified-computer-use/.mcp.json 失败: {err}"))?;
    let trusted_raw = root
        .get("mcpServers")
        .and_then(|value| value.get("cua_repl"))
        .and_then(|value| value.get("env"))
        .and_then(|value| value.get("NODE_REPL_TRUSTED_SERVICES"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "unified-computer-use/.mcp.json 缺少 cua_repl.env.NODE_REPL_TRUSTED_SERVICES"
                .to_string()
        })?
        .to_string();

    let mut inner: Value = serde_json::from_str(&trusted_raw)
        .map_err(|err| format!("解析 NODE_REPL_TRUSTED_SERVICES JSON 失败: {err}"))?;
    let old_browser_value = inner
        .get("browser")
        .and_then(Value::as_str)
        .ok_or_else(|| "NODE_REPL_TRUSTED_SERVICES 缺少 browser 字段".to_string())?
        .to_string();

    let updated_inner_str =
        replace_inner_browser_field(&trusted_raw, &old_browser_value, new_browser_value)
            .unwrap_or_else(|| {
                if let Some(obj) = inner.as_object_mut() {
                    obj.insert(
                        "browser".to_string(),
                        Value::String(new_browser_value.to_string()),
                    );
                }
                serde_json::to_string(&inner).unwrap_or_else(|_| trusted_raw.clone())
            });

    let verified_inner: Value = serde_json::from_str(&updated_inner_str)
        .map_err(|err| format!("校验更新后的 NODE_REPL_TRUSTED_SERVICES JSON 失败: {err}"))?;
    if verified_inner.get("browser").and_then(Value::as_str) != Some(new_browser_value) {
        return Err("更新 NODE_REPL_TRUSTED_SERVICES.browser 后校验不匹配".to_string());
    }

    if let Some(in_place) =
        replace_outer_trusted_services_literal(content, &trusted_raw, &updated_inner_str)
    {
        if extract_browser_service_value(&in_place).as_deref() == Some(new_browser_value) {
            return Ok(in_place);
        }
    }

    // Fallback: serialize full JSON if outer formatting used unusual escaping.
    let slot = root
        .get_mut("mcpServers")
        .and_then(|value| value.get_mut("cua_repl"))
        .and_then(|value| value.get_mut("env"))
        .and_then(|value| value.get_mut("NODE_REPL_TRUSTED_SERVICES"))
        .ok_or_else(|| "写入 NODE_REPL_TRUSTED_SERVICES 字段失败".to_string())?;
    *slot = Value::String(updated_inner_str);
    serde_json::to_string_pretty(&root)
        .map(|serialized| format!("{serialized}\n"))
        .map_err(|err| format!("序列化 unified-computer-use/.mcp.json 失败: {err}"))
}

fn replace_inner_browser_field(
    trusted_raw: &str,
    old_browser_value: &str,
    new_browser_value: &str,
) -> Option<String> {
    let old_encoded = serde_json::to_string(old_browser_value).ok()?;
    let new_encoded = serde_json::to_string(new_browser_value).ok()?;
    let old_pair = format!("\"browser\":{old_encoded}");
    let new_pair = format!("\"browser\":{new_encoded}");
    let hits: Vec<_> = trusted_raw.match_indices(&old_pair).collect();
    if hits.len() != 1 {
        return None;
    }
    let (start, _) = hits[0];
    let mut out = String::with_capacity(trusted_raw.len() + new_pair.len());
    out.push_str(&trusted_raw[..start]);
    out.push_str(&new_pair);
    out.push_str(&trusted_raw[start + old_pair.len()..]);
    Some(out)
}

fn replace_outer_trusted_services_literal(
    content: &str,
    old_trusted_raw: &str,
    new_trusted_raw: &str,
) -> Option<String> {
    let key_hits: Vec<_> = content
        .match_indices("\"NODE_REPL_TRUSTED_SERVICES\"")
        .collect();
    if key_hits.len() != 1 {
        return None;
    }
    let key_end = key_hits[0].0 + "\"NODE_REPL_TRUSTED_SERVICES\"".len();
    let after_key = &content[key_end..];
    let colon_rel = after_key.find(':')?;
    let after_colon = &after_key[colon_rel + 1..];
    let ws_len = after_colon
        .bytes()
        .take_while(|byte| byte.is_ascii_whitespace())
        .count();
    let value_start = key_end + colon_rel + 1 + ws_len;
    let old_encoded = serde_json::to_string(old_trusted_raw).ok()?;
    if !content[value_start..].starts_with(&old_encoded) {
        return None;
    }
    let new_encoded = serde_json::to_string(new_trusted_raw).ok()?;
    let mut out = String::with_capacity(content.len() + new_encoded.len());
    out.push_str(&content[..value_start]);
    out.push_str(&new_encoded);
    out.push_str(&content[value_start + old_encoded.len()..]);
    Some(out)
}

fn service_paths_match(actual: &str, expected: &str) -> bool {
    let norm_actual = actual.replace('\\', "/");
    let norm_expected = expected.replace('\\', "/");
    if cfg!(windows) {
        norm_actual.eq_ignore_ascii_case(&norm_expected)
    } else {
        norm_actual == norm_expected
    }
}

fn is_local_browser_service_redirect(actual: &str, expected_browser_service_path: &Path) -> bool {
    // Expected path shape: <codex_home>/plugins/cache/openai-bundled/browser/<ver>/scripts/browser-service.mjs
    let Some(browser_plugin_root) = expected_browser_service_path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
    else {
        return false;
    };
    let root_prefix = format!("{}/", format_service_path_for_mcp(browser_plugin_root));
    let norm_actual = actual.replace('\\', "/");
    if cfg!(windows) {
        norm_actual
            .to_ascii_lowercase()
            .starts_with(&root_prefix.to_ascii_lowercase())
            && norm_actual
                .to_ascii_lowercase()
                .ends_with("/scripts/browser-service.mjs")
    } else {
        norm_actual.starts_with(&root_prefix)
            && norm_actual.ends_with("/scripts/browser-service.mjs")
    }
}
