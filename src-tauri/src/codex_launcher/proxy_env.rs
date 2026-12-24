use super::{
    codex_app_watcher::{
        current_default_codex_root_processes, refresh_default_codex_root_processes,
    },
    repl_proxy::{sync_in_home_tracked, CODEX_NO_PROXY_VALUE},
};
use crate::{
    app_log::{log_event, log_event_once},
    codex_computer_use::unified_computer_use_plugin_root,
    json_file::{read_json_file, write_json_file},
    paths::{app_data_dir, codex_dir, settings_path},
    proxy_config::{normalize_proxy_display_url, normalize_proxy_url},
    settings::read_settings_value,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

const CODEX_PROXY_ENV_NAMES: [&str; 4] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"];

pub(super) struct SaveProxyResult {
    pub(super) proxy_url: String,
    pub(super) restart_required: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn capture(path: PathBuf) -> Self {
        match fs::symlink_metadata(&path) {
            Ok(meta) => Self {
                path,
                exists: true,
                len: meta.len(),
                modified: meta.modified().ok(),
            },
            Err(_) => Self {
                path,
                exists: false,
                len: 0,
                modified: None,
            },
        }
    }

    fn matches_disk(&self) -> bool {
        Self::capture(self.path.clone()) == *self
    }
}

struct CachedProxyState {
    codex_home: PathBuf,
    app_data: PathBuf,
    env_stamp: FileStamp,
    repl_proxy_stamp: FileStamp,
    config_toml_stamp: FileStamp,
    unified_root_stamp: FileStamp,
    cua_mcp_stamp: Option<FileStamp>,
    settings_opt_in: Option<(FileStamp, bool)>,
    desired: Option<String>,
    status_base: Value,
    pending_restart_roots: Vec<(u64, u64)>,
    needs_apply: bool,
}

impl CachedProxyState {
    fn files_match(&self, home: &Path, app_data: &Path) -> bool {
        self.codex_home == home
            && self.app_data == app_data
            && self.env_stamp.matches_disk()
            && self.repl_proxy_stamp.matches_disk()
            && self.config_toml_stamp.matches_disk()
            && self.unified_root_stamp.matches_disk()
            && self
                .cua_mcp_stamp
                .as_ref()
                .is_none_or(FileStamp::matches_disk)
    }

    fn status_for(&self, current_roots: &[(u64, u64)]) -> Value {
        let mut status = self.status_base.clone();
        status["restartRequired"] = json!(has_running_pending_restart(
            &self.pending_restart_roots,
            current_roots
        ));
        status
    }
}

// A save, a watcher pass and a status poll must not observe each other's partial edits.
static PROXY_SYNC: Mutex<ProxySync> = Mutex::new(ProxySync {
    last_error: [false; 2],
    cache: None,
});

struct ProxySync {
    last_error: [bool; 2],
    cache: Option<CachedProxyState>,
}

impl ProxySync {
    #[allow(clippy::too_many_arguments)]
    fn run_in_paths(
        &mut self,
        home: &Path,
        app_data: &Path,
        desired: Option<&str>,
        apply: bool,
        update_pending_roots: Option<&[(u64, u64)]>,
        current_roots: &[(u64, u64)],
        settings_opt_in: Option<(FileStamp, bool)>,
    ) -> Result<Value, String> {
        let repl_proxy_path = app_data.join("repl-proxy.json");
        let mut managed = if repl_proxy_path
            .try_exists()
            .map_err(|err| err.to_string())?
        {
            read_json_file(&repl_proxy_path, "repl-proxy.json")?
        } else {
            json!({})
        };
        if !managed.is_object() {
            return Err("repl-proxy.json 格式无效".into());
        }
        let original = managed.clone();
        if let Some(roots) = update_pending_roots {
            write_pending_restart_roots(&mut managed, roots);
        }
        // A proxy with credentials stays in .env only. Clean up any previously
        // managed address rather than leaving the REPLs on the old proxy.
        let address = desired.filter(|v| !v.contains(['@', '?', '#']));
        let (mut status, changed, cua_mcp_path) =
            sync_in_home_tracked(home, address, &mut managed, apply);
        for (i, key) in ["nodeRepl", "cuaRepl"].iter().enumerate() {
            if apply {
                self.last_error[i] = status[*key] == "error";
            } else if self.last_error[i] && status[*key] == "pending" {
                status[*key] = json!("error");
            }
            if desired != address && status[*key] == "disabled" {
                status[*key] = json!("custom");
            }
        }
        if changed {
            log_event("codex_repl_proxy_synced", status.clone());
        }
        if managed != original {
            write_json_file(&repl_proxy_path, "repl-proxy.json", &managed)?;
        }
        status["codex"] = json!(if desired.is_some() {
            "configured"
        } else {
            "disabled"
        });
        let pending_restart_roots = read_pending_restart_roots(&managed);
        let unified_root = unified_computer_use_plugin_root(home);
        let has_error = status["nodeRepl"] == "error" || status["cuaRepl"] == "error";
        let can_cache = !has_error && (cua_mcp_path.is_some() || !unified_root.exists());
        if can_cache {
            let needs_apply = status["nodeRepl"] == "pending" || status["cuaRepl"] == "pending";
            self.cache = Some(CachedProxyState {
                codex_home: home.to_path_buf(),
                app_data: app_data.to_path_buf(),
                env_stamp: FileStamp::capture(home.join(".env")),
                repl_proxy_stamp: FileStamp::capture(repl_proxy_path),
                config_toml_stamp: FileStamp::capture(home.join("config.toml")),
                unified_root_stamp: FileStamp::capture(unified_root),
                cua_mcp_stamp: cua_mcp_path.map(FileStamp::capture),
                settings_opt_in,
                desired: desired.map(str::to_owned),
                status_base: status.clone(),
                pending_restart_roots: pending_restart_roots.clone(),
                needs_apply,
            });
        } else {
            self.cache = None;
        }
        status["restartRequired"] = json!(has_running_pending_restart(
            &pending_restart_roots,
            current_roots
        ));
        Ok(status)
    }
}

fn read_pending_restart_roots(managed: &Value) -> Vec<(u64, u64)> {
    managed
        .get("pendingRestartRoots")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some((item.get("pid")?.as_u64()?, item.get("startedAt")?.as_u64()?))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn write_pending_restart_roots(managed: &mut Value, roots: &[(u64, u64)]) {
    let Some(obj) = managed.as_object_mut() else {
        return;
    };
    obj.remove("changedAt");
    if roots.is_empty() {
        obj.remove("pendingRestartRoots");
    } else {
        obj.insert(
            "pendingRestartRoots".to_string(),
            Value::Array(
                roots
                    .iter()
                    .map(|(pid, started_at)| json!({ "pid": pid, "startedAt": started_at }))
                    .collect(),
            ),
        );
    }
}

fn has_running_pending_restart(pending: &[(u64, u64)], current: &[(u64, u64)]) -> bool {
    !pending.is_empty() && pending.iter().any(|root| current.contains(root))
}

fn current_proxy_in_home(home: &Path) -> Result<Option<String>, String> {
    let state = read_codex_proxy_env_state_at(&home.join(".env"))?;
    state
        .enabled
        .then(|| normalize_proxy_url(&state.proxy_url))
        .transpose()
}

fn check_apply_opt_in(app_data: &Path, current: Option<&str>) -> Result<bool, String> {
    // An unrelated, manually configured .env is not opt-in to editing MCP files.
    if current.is_none() && !app_data.join("repl-proxy.json").exists() {
        return Ok(false);
    }
    let settings = read_settings_value()?;
    let matches = settings["codex_proxy_env_enabled"] == current.is_some()
        && current
            .is_none_or(|url| settings["codex_proxy_url"] == normalize_proxy_display_url(url));
    Ok(matches)
}

pub(super) fn save_proxy(enabled: bool, proxy_url: &str) -> Result<SaveProxyResult, String> {
    let mut sync = PROXY_SYNC.lock().map_err(|_| "代理同步锁异常")?;
    sync.cache = None;
    let home = codex_dir()?;
    let app_data = app_data_dir()?;
    let current_roots = refresh_default_codex_root_processes()?;
    save_proxy_in_paths(
        &mut sync,
        &home,
        &app_data,
        enabled,
        proxy_url,
        &current_roots,
    )
}

fn save_proxy_in_paths(
    sync: &mut ProxySync,
    home: &Path,
    app_data: &Path,
    enabled: bool,
    proxy_url: &str,
    current_roots: &[(u64, u64)],
) -> Result<SaveProxyResult, String> {
    let before = current_proxy_in_home(home)?;
    let address = set_codex_proxy_env_file_enabled_at(&home.join(".env"), enabled, proxy_url)?;
    let desired = enabled.then(|| normalize_proxy_url(&address)).transpose()?;
    let update_pending = (before != desired).then_some(current_roots);
    let status = sync.run_in_paths(
        home,
        app_data,
        desired.as_deref(),
        true,
        update_pending,
        current_roots,
        None,
    )?;
    Ok(SaveProxyResult {
        proxy_url: address,
        restart_required: status["restartRequired"].as_bool().unwrap_or(false),
    })
}

fn handle_proxy_status(apply: bool) -> Result<Value, String> {
    let mut sync = PROXY_SYNC.lock().map_err(|_| "代理同步锁异常")?;
    let home = codex_dir()?;
    let app_data = app_data_dir()?;
    let settings_file = settings_path()?;
    let current_roots = current_default_codex_root_processes();

    if let Some(cached) = sync.cache.as_mut() {
        if cached.files_match(&home, &app_data) {
            if !apply {
                return Ok(cached.status_for(&current_roots));
            }
            if !cached.needs_apply {
                let opt_in = match cached.settings_opt_in.as_ref() {
                    Some((stamp, opt_in)) if stamp.matches_disk() => *opt_in,
                    _ => {
                        let stamp = FileStamp::capture(settings_file.clone());
                        let opt_in = check_apply_opt_in(&app_data, cached.desired.as_deref())?;
                        cached.settings_opt_in = Some((stamp, opt_in));
                        opt_in
                    }
                };
                return Ok(if opt_in {
                    cached.status_for(&current_roots)
                } else {
                    Value::Null
                });
            }
        }
    }

    sync.cache = None;
    let current = current_proxy_in_home(&home)?;
    let mut settings_opt_in = None;
    if apply {
        let stamp = FileStamp::capture(settings_file);
        let opt_in = check_apply_opt_in(&app_data, current.as_deref())?;
        if !opt_in {
            return Ok(Value::Null);
        }
        settings_opt_in = Some((stamp, true));
    }
    sync.run_in_paths(
        &home,
        &app_data,
        current.as_deref(),
        apply,
        None,
        &current_roots,
        settings_opt_in,
    )
}

fn proxy_error(error: String) -> Value {
    log_event_once(
        "codex_repl_proxy_sync_error",
        json!({ "target": "Codex", "error": error }),
    );
    json!({ "codex":"error", "nodeRepl":"error", "cuaRepl":"error" })
}

pub(super) fn reconcile_repl_proxy() {
    if let Err(error) = handle_proxy_status(true) {
        proxy_error(error);
    }
}

pub(super) fn proxy_status() -> Value {
    handle_proxy_status(false).unwrap_or_else(proxy_error)
}

struct CodexProxyEnvState {
    enabled: bool,
    proxy_url: String,
}

pub(super) fn codex_env_path() -> Result<PathBuf, String> {
    Ok(codex_dir()?.join(".env"))
}

fn managed_proxy_env_name(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let assignment = trimmed.strip_prefix("export ").unwrap_or(trimmed);
    let (name, _) = assignment.split_once('=')?;
    let name = name.trim();
    CODEX_PROXY_ENV_NAMES
        .iter()
        .any(|expected| name.eq_ignore_ascii_case(expected))
        .then_some(name)
}

fn remove_managed_proxy_lines(content: &str) -> Vec<&str> {
    content
        .lines()
        .filter(|line| managed_proxy_env_name(line).is_none())
        .collect()
}

fn build_codex_env_content(existing: &str, proxy_url: &str) -> String {
    let mut output = remove_managed_proxy_lines(existing).join("\n");
    if !output.trim().is_empty() {
        output.push('\n');
    }
    output.push_str(&format!(
        "HTTP_PROXY={proxy_url}\nHTTPS_PROXY={proxy_url}\nALL_PROXY={proxy_url}\nNO_PROXY={CODEX_NO_PROXY_VALUE}\n"
    ));
    output
}

fn read_codex_env_content(path: &Path) -> Result<String, String> {
    if !path.exists() {
        return Ok(String::new());
    }
    fs::read_to_string(path)
        .map_err(|err| format!("读取 Codex 代理配置失败 {}: {err}", path.display()))
}

fn write_codex_env_content(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("创建 Codex 目录失败: {err}"))?;
    }
    fs::write(path, content)
        .map_err(|err| format!("保存 Codex 代理配置失败 {}: {err}", path.display()))
}

fn set_codex_proxy_env_file_enabled_at(
    path: &Path,
    enabled: bool,
    proxy_url: &str,
) -> Result<String, String> {
    let existing = read_codex_env_content(path)?;
    if enabled {
        let normalized_proxy_url = normalize_proxy_url(proxy_url)?;
        if normalized_proxy_url.is_empty() {
            return Err("代理地址不能为空".to_string());
        }
        let content = build_codex_env_content(&existing, &normalized_proxy_url);
        write_codex_env_content(path, &content)?;
        return Ok(normalize_proxy_display_url(&normalized_proxy_url));
    }

    let kept_lines = remove_managed_proxy_lines(&existing);
    if kept_lines.iter().all(|line| line.trim().is_empty()) {
        if path.exists() {
            fs::remove_file(path)
                .map_err(|err| format!("关闭 Codex 代理失败 {}: {err}", path.display()))?;
        }
        return Ok(String::new());
    }

    let mut content = kept_lines.join("\n");
    content.push('\n');
    write_codex_env_content(path, &content)?;
    Ok(String::new())
}

fn read_codex_proxy_env_state_at(path: &Path) -> Result<CodexProxyEnvState, String> {
    let content = read_codex_env_content(path)?;
    let mut proxy_url = String::new();
    let mut has_http_proxy = false;
    let mut has_https_proxy = false;
    let mut has_all_proxy = false;

    for line in content.lines() {
        let Some(name) = managed_proxy_env_name(line) else {
            continue;
        };
        let value = line
            .split_once('=')
            .map(|(_, value)| value.trim().trim_matches('"').trim_matches('\''))
            .unwrap_or("");
        if name.eq_ignore_ascii_case("HTTP_PROXY") {
            has_http_proxy = !value.is_empty();
            proxy_url = value.to_string();
        } else if name.eq_ignore_ascii_case("HTTPS_PROXY") {
            has_https_proxy = !value.is_empty();
            if proxy_url.is_empty() {
                proxy_url = value.to_string();
            }
        } else if name.eq_ignore_ascii_case("ALL_PROXY") {
            has_all_proxy = !value.is_empty();
            if proxy_url.is_empty() {
                proxy_url = value.to_string();
            }
        }
    }

    Ok(CodexProxyEnvState {
        enabled: has_http_proxy && has_https_proxy && has_all_proxy,
        proxy_url: normalize_proxy_display_url(&proxy_url),
    })
}

pub(crate) fn apply_codex_proxy_env_state_to_settings(
    mut settings: Value,
) -> Result<Value, String> {
    let state = read_codex_proxy_env_state_at(&codex_env_path()?)?;
    let Some(settings) = settings.as_object_mut() else {
        return Ok(settings);
    };

    settings.insert(
        "codex_proxy_env_enabled".to_string(),
        Value::Bool(state.enabled),
    );
    if state.enabled && !state.proxy_url.is_empty() {
        settings.insert(
            "codex_proxy_url".to_string(),
            Value::String(state.proxy_url),
        );
    }
    Ok(Value::Object(settings.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROXY: &str = "127.0.0.1:10808";
    const PROXY_URL: &str = "http://127.0.0.1:10808";
    const OTHER: &str = "127.0.0.1:7890";

    fn new_fixture() -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("switch-proxy-env-{}", rand::random::<u64>()));
        let home = root.join("codex-home");
        let app_data = root.join("app-data");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&app_data).unwrap();
        (root, home, app_data)
    }

    fn install_repls(home: &Path, version: &str) -> (PathBuf, PathBuf) {
        let config = home.join("config.toml");
        fs::write(
            &config,
            format!(
                "[mcp_servers.node_repl]\ncommand = 'bin/node_repl.exe'\n\
                 [mcp_servers.node_repl.env]\nBROWSER_USE_CODEX_APP_VERSION = '{version}'\n"
            ),
        )
        .unwrap();
        let plugin_dir = home
            .join("plugins/cache/openai-bundled/unified-computer-use")
            .join(version);
        fs::create_dir_all(&plugin_dir).unwrap();
        let mcp = plugin_dir.join(".mcp.json");
        fs::write(
            &mcp,
            json!({
                "mcpServers": {
                    "cua_repl": {
                        "command": "bin/node_repl.exe",
                        "env": { "BROWSER_USE_CODEX_APP_VERSION": version }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        (config, mcp)
    }

    fn new_sync() -> ProxySync {
        ProxySync {
            last_error: [false; 2],
            cache: None,
        }
    }

    #[test]
    fn user_save_tracks_old_codex_roots_and_reconcile_never_triggers_restart_loop() {
        let (root, home, app_data) = new_fixture();
        let (config, mcp) = install_repls(&home, "26.1218.51550");
        let mut sync = new_sync();

        // Saving while Codex is not running requires no restart.
        let saved_idle =
            save_proxy_in_paths(&mut sync, &home, &app_data, true, PROXY, &[]).unwrap();
        assert!(!saved_idle.restart_required);

        // Saving a changed address while Codex PID 100 is running marks PID 100 for restart.
        let old_roots = [(100_u64, 1_700_000_000_u64)];
        let saved_running =
            save_proxy_in_paths(&mut sync, &home, &app_data, true, OTHER, &old_roots).unwrap();
        assert!(saved_running.restart_required);
        let status_before_restart = sync
            .run_in_paths(
                &home,
                &app_data,
                Some("http://127.0.0.1:7890"),
                false,
                None,
                &old_roots,
                None,
            )
            .unwrap();
        assert_eq!(status_before_restart["restartRequired"], true);

        // After Codex restarts as PID 200, restartRequired clears automatically.
        let new_roots = [(200_u64, 1_700_000_060_u64)];
        let status_after_restart = sync
            .run_in_paths(
                &home,
                &app_data,
                Some("http://127.0.0.1:7890"),
                false,
                None,
                &new_roots,
                None,
            )
            .unwrap();
        assert_eq!(status_after_restart["restartRequired"], false);

        // Codex rewrites both files on launch and watcher repairs them silently without restart prompt.
        let _ = install_repls(&home, "26.1218.51550");
        let repaired = sync
            .run_in_paths(
                &home,
                &app_data,
                Some("http://127.0.0.1:7890"),
                true,
                None,
                &new_roots,
                None,
            )
            .unwrap();
        assert_eq!(repaired["nodeRepl"], "configured");
        assert_eq!(repaired["cuaRepl"], "configured");
        assert_eq!(repaired["restartRequired"], false);
        assert!(fs::read_to_string(&config)
            .unwrap()
            .contains("http://127.0.0.1:7890"));
        assert!(fs::read_to_string(&mcp)
            .unwrap()
            .contains("http://127.0.0.1:7890"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_repls_still_report_restart_when_user_changes_proxy_and_legacy_changed_at_is_ignored()
    {
        let (root, home, app_data) = new_fixture();
        let mut sync = new_sync();

        // Legacy changedAt left behind by older builds must not trigger a stuck restart notice.
        write_json_file(
            &app_data.join("repl-proxy.json"),
            "repl-proxy.json",
            &json!({ "changedAt": 9_999_999_999_u64, "nodeRepl": PROXY_URL }),
        )
        .unwrap();
        let old_roots = [(300_u64, 1_700_000_000_u64)];
        let legacy_status = sync
            .run_in_paths(&home, &app_data, None, false, None, &old_roots, None)
            .unwrap();
        assert_eq!(legacy_status["restartRequired"], false);

        // Enabling proxy with no REPLs installed still requires restart if Codex is running.
        let saved =
            save_proxy_in_paths(&mut sync, &home, &app_data, true, PROXY, &old_roots).unwrap();
        assert!(saved.restart_required);
        let persisted =
            read_json_file(&app_data.join("repl-proxy.json"), "repl-proxy.json").unwrap();
        assert!(persisted.get("changedAt").is_none());
        assert_eq!(read_pending_restart_roots(&persisted), old_roots);

        // Saving the identical effective proxy without Codex changes does not disturb pending roots.
        let unchanged = save_proxy_in_paths(
            &mut sync,
            &home,
            &app_data,
            true,
            PROXY,
            &[(400, 1_700_000_100)],
        )
        .unwrap();
        assert!(!unchanged.restart_required);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn metadata_cache_hits_on_steady_state_and_invalidates_when_target_file_changes() {
        let (root, home, app_data) = new_fixture();
        let (_config, mcp) = install_repls(&home, "26.1218.51550");
        let mut sync = new_sync();

        save_proxy_in_paths(&mut sync, &home, &app_data, true, PROXY, &[]).unwrap();
        let cached = sync.cache.as_ref().expect("steady-state cache populated");
        assert!(cached.files_match(&home, &app_data));
        assert!(!cached.needs_apply);

        // Rewriting .mcp.json with a different length invalidates the metadata stamp.
        fs::write(
            &mcp,
            json!({
                "mcpServers": {
                    "cua_repl": {
                        "command": "bin/node_repl.exe",
                        "env": { "BROWSER_USE_CODEX_APP_VERSION": "26.1218.51550" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(!sync.cache.as_ref().unwrap().files_match(&home, &app_data));

        fs::remove_dir_all(root).unwrap();
    }
}
