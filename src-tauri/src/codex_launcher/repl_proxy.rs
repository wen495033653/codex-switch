//! Keep the two desktop-managed REPLs in sync with the default Codex proxy.
//! Only edit existing server environments. Never manufacture a transport or pin a binary.
use crate::{
    app_log::log_event_once,
    atomic_file::FileEdit,
    codex_computer_use::{lock_docs_io, unified_mcp_for_proxy},
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

#[cfg(test)]
mod tests;

const KEYS: [&str; 3] = ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"];
pub(super) const CODEX_NO_PROXY_VALUE: &str = "localhost,127.0.0.1,::1";

struct Sync<'a> {
    desired: Option<&'a str>,
    previous: Option<&'a str>,
    apply: bool,
}

fn values(url: &str) -> [&str; 3] {
    [url, url, CODEX_NO_PROXY_VALUE]
}

impl Sync<'_> {
    // Preserve user-defined proxies, including a custom bypass list. A partially
    // regenerated environment may contain only some of the previously managed keys.
    fn plan(&self, current: [Option<&str>; 3]) -> &'static str {
        let target = self.desired.map(values);
        let old = self.previous.map(values);
        // The same URL in a manually configured server is not ours to remove.
        if old.is_none() && current.iter().any(Option::is_some) {
            return "custom";
        }
        if current == target.map(|v| v.map(Some)).unwrap_or_default() {
            return if target.is_some() {
                "configured"
            } else {
                "disabled"
            };
        }
        for (i, value) in current.into_iter().enumerate() {
            if let Some(v) = value {
                if target.map(|t| t[i]) != Some(v) && old.map(|t| t[i]) != Some(v) {
                    return "custom";
                }
            }
        }
        "pending"
    }

    fn save(
        &self,
        path: &Path,
        before: Vec<u8>,
        body: String,
    ) -> Result<(&'static str, bool), String> {
        let original = std::str::from_utf8(&before).map_err(|_| "代理配置不是 UTF-8")?;
        let mut output = body;
        if original.ends_with('\n') && !output.ends_with('\n') {
            output.push('\n');
        } else if !original.ends_with('\n') {
            output = output.trim_end_matches('\n').to_owned();
        }
        if original.contains("\r\n") {
            output = output.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        if original.starts_with('\u{feff}') {
            output.insert(0, '\u{feff}');
        }
        let changed = FileEdit::new(path.to_owned(), Some(before), output.into_bytes()).apply()?;
        Ok((
            if self.desired.is_some() {
                "configured"
            } else {
                "disabled"
            },
            changed,
        ))
    }

    fn node(
        &self,
        path: &Path,
        version: &mut Option<String>,
    ) -> Result<(&'static str, bool), String> {
        let Some(before) = FileEdit::read(path)? else {
            return Ok(("missing", false));
        };
        let raw = std::str::from_utf8(&before).map_err(|_| "config.toml 不是 UTF-8")?;
        let mut doc = raw
            .trim_start_matches('\u{feff}')
            .parse::<DocumentMut>()
            .map_err(|e| format!("config.toml 解析失败，位置 {:?}", e.span()))?;
        let Some(server) = doc
            .get_mut("mcp_servers")
            .and_then(|v| v.get_mut("node_repl"))
        else {
            return Ok(("missing", false));
        };
        let Some(env) = server.get_mut("env").and_then(|v| v.as_table_like_mut()) else {
            return Ok(("missing", false));
        };
        *version = env
            .get("BROWSER_USE_CODEX_APP_VERSION")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        for (key, item) in env.iter() {
            if custom_key(key) || (KEYS.contains(&key) && item.as_str().is_none()) {
                return Ok(("custom", false));
            }
        }
        let status = self.plan(KEYS.map(|k| env.get(k).and_then(|v| v.as_str())));
        if status != "pending" || !self.apply {
            return Ok((status, false));
        }
        for (i, key) in KEYS.iter().enumerate() {
            if let Some(url) = self.desired {
                let mut next = toml_edit::Value::from(values(url)[i]);
                if let Some(value) = env.get(key).and_then(|item| item.as_value()) {
                    *next.decor_mut() = value.decor().clone();
                }
                env.insert(key, toml_edit::Item::Value(next));
            } else {
                env.remove(key);
            }
        }
        self.save(path, before, doc.to_string())
    }

    fn cua(
        &self,
        home: &Path,
        version: Option<&str>,
        mcp_path: &mut Option<PathBuf>,
    ) -> Result<(&'static str, bool), String> {
        let _guard = lock_docs_io()?;
        let Some(path) = unified_mcp_for_proxy(home, version)? else {
            return Ok(("missing", false));
        };
        *mcp_path = Some(path.clone());
        let Some(before) = FileEdit::read(&path)? else {
            return Ok(("missing", false));
        };
        let mut doc: Value =
            serde_json::from_slice(before.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&before))
                .map_err(|e| format!(".mcp.json 解析失败，行 {} 列 {}", e.line(), e.column()))?;
        let Some(env) = doc
            .pointer_mut("/mcpServers/cua_repl/env")
            .and_then(Value::as_object_mut)
        else {
            return Ok(("missing", false));
        };
        if env.iter().any(|(key, item)| {
            custom_key(key) || (KEYS.contains(&key.as_str()) && !item.is_string())
        }) {
            return Ok(("custom", false));
        }
        let status = self.plan(KEYS.map(|k| env.get(k).and_then(Value::as_str)));
        if status != "pending" || !self.apply {
            return Ok((status, false));
        }
        for (i, key) in KEYS.into_iter().enumerate() {
            if let Some(url) = self.desired {
                env.insert(key.into(), Value::String(values(url)[i].to_owned()));
            } else {
                env.remove(key);
            }
        }
        let body = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        self.save(&path, before, body)
    }
}

fn custom_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("ALL_PROXY")
        || (!KEYS.contains(&key) && KEYS.iter().any(|k| key.eq_ignore_ascii_case(k)))
}

fn report(target: &str, result: Result<(&'static str, bool), String>) -> (&'static str, bool) {
    result.unwrap_or_else(|error| {
        log_event_once(
            "codex_repl_proxy_sync_error",
            json!({ "target": target, "error": error }),
        );
        ("error", false)
    })
}

pub(super) fn sync_in_home_tracked(
    home: &Path,
    desired: Option<&str>,
    managed: &mut Value,
    apply: bool,
) -> (Value, bool, Option<PathBuf>) {
    let sync = |key: &str| Sync {
        desired,
        previous: managed[key].as_str(),
        apply,
    };
    let mut version = None;
    let (node, node_changed) = report(
        "node_repl",
        sync("nodeRepl").node(&home.join("config.toml"), &mut version),
    );
    let mut cua_mcp_path = None;
    let (cua, cua_changed) = report(
        "cua_repl",
        sync("cuaRepl").cua(home, version.as_deref(), &mut cua_mcp_path),
    );
    // Only successful writes transfer ownership. Keep the previous address on
    // a failed edit, so a retry can distinguish it from a manual override.
    if apply {
        for (key, state, changed) in [
            ("nodeRepl", node, node_changed),
            ("cuaRepl", cua, cua_changed),
        ] {
            if changed {
                managed[key] = json!(desired);
            } else if matches!(state, "disabled" | "custom") && managed[key].is_string() {
                managed[key] = Value::Null;
            }
        }
    }
    (
        json!({ "nodeRepl": node, "cuaRepl": cua }),
        node_changed || cua_changed,
        cua_mcp_path,
    )
}

#[cfg(test)]
pub(super) fn sync_in_home(
    home: &Path,
    desired: Option<&str>,
    managed: &mut Value,
    apply: bool,
) -> (Value, bool) {
    let (status, changed, _) = sync_in_home_tracked(home, desired, managed, apply);
    (status, changed)
}
