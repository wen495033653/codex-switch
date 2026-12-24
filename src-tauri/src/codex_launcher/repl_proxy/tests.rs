use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};
use toml_edit::DocumentMut;

const PROXY: &str = "http://127.0.0.1:10808";
const OTHER: &str = "http://127.0.0.1:7890";

fn sync_in_home(
    home: &Path,
    desired: Option<&str>,
    previous: Option<&str>,
    apply: bool,
) -> (Value, bool) {
    let mut managed = json!({"nodeRepl":previous, "cuaRepl":previous});
    super::sync_in_home(home, desired, &mut managed, apply)
}

#[test]
fn same_address_manual_setup_is_preserved_and_partial_failure_is_retryable() {
    let home = test_home();
    let plugin = install(&home, "26.12.1");
    let mut managed = json!({});
    super::sync_in_home(&home, Some(PROXY), &mut managed, true);
    let (state, changed) = super::sync_in_home(&home, None, &mut json!({}), true);
    assert_eq!(state["nodeRepl"], "custom");
    assert!(!changed);
    let original = fs::read(&plugin).unwrap();
    fs::write(&plugin, "{").unwrap();
    let (state, _) = super::sync_in_home(&home, Some(OTHER), &mut managed, true);
    assert_eq!(state["cuaRepl"], "error");
    assert_eq!(managed["cuaRepl"], PROXY);
    assert_eq!(managed["nodeRepl"], OTHER);
    fs::write(&plugin, original).unwrap();
    super::sync_in_home(&home, Some(OTHER), &mut managed, true);
    assert_proxy(&home, &plugin, Some(OTHER));
    fs::remove_dir_all(home).unwrap();
}

fn test_home() -> PathBuf {
    let home = std::env::temp_dir().join(format!("switch-repl-{}", rand::random::<u64>()));
    fs::create_dir(&home).unwrap();
    home
}

fn install(home: &Path, version: &str) -> PathBuf {
    let config = format!(
        "# keep\n[mcp_servers.node_repl]\ncommand = 'bin/node_repl.exe'\n\
         [mcp_servers.node_repl.env]\nBROWSER_USE_CODEX_APP_VERSION = '{version}'\n\
         [mcp_servers.other.env]\nHTTP_PROXY = 'independent'\n"
    );
    fs::write(home.join("config.toml"), config).unwrap();
    let dir = home
        .join("plugins/cache/openai-bundled/unified-computer-use")
        .join(version);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(".mcp.json");
    let plugin = json!({"mcpServers":{"cua_repl":{
        "command":"bin/node_repl.exe", "args":["--require-browser-access"],
        "env":{"BROWSER_USE_CODEX_APP_VERSION":version,"KEEP":"intact"}
    }}});
    fs::write(&path, plugin.to_string()).unwrap();
    path
}

fn assert_proxy(home: &Path, plugin: &Path, proxy: Option<&str>) {
    let raw = fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(raw.starts_with("# keep\n"));
    let doc = raw.parse::<DocumentMut>().unwrap();
    let servers = &doc["mcp_servers"];
    assert_eq!(
        servers["other"]["env"]["HTTP_PROXY"].as_str(),
        Some("independent")
    );
    let node = &servers["node_repl"]["env"];
    let data: Value = serde_json::from_slice(&fs::read(plugin).unwrap()).unwrap();
    let cua = &data["mcpServers"]["cua_repl"];
    assert_eq!(cua["args"], json!(["--require-browser-access"]));
    assert_eq!(cua["env"]["KEEP"], "intact");
    for (key, expected) in [
        ("HTTP_PROXY", proxy),
        ("HTTPS_PROXY", proxy),
        ("NO_PROXY", proxy.map(|_| "localhost,127.0.0.1,::1")),
    ] {
        assert_eq!(node.get(key).map(|v| v.as_str().unwrap()), expected);
        assert_eq!(cua["env"].get(key).map(|v| v.as_str().unwrap()), expected);
    }
}

#[test]
fn inspect_then_enable_change_and_disable_both_servers() {
    let home = test_home();
    let plugin = install(&home, "26.12.1");
    let (status, changed) = sync_in_home(&home, Some(PROXY), None, false);
    assert!(!changed);
    assert_eq!(status["nodeRepl"], "pending");
    assert_eq!(status["cuaRepl"], "pending");
    assert_proxy(&home, &plugin, None);

    for (desired, previous, state) in [
        (Some(PROXY), None, "configured"),
        (Some(OTHER), Some(PROXY), "configured"),
        (None, Some(OTHER), "disabled"),
    ] {
        let (status, changed) = sync_in_home(&home, desired, previous, true);
        assert!(changed);
        assert_eq!(status["nodeRepl"], state);
        assert_eq!(status["cuaRepl"], state);
        assert_proxy(&home, &plugin, desired);
        assert!(!sync_in_home(&home, desired, desired, true).1);
    }
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn repairs_regenerated_files_and_follows_the_new_plugin_version() {
    let home = test_home();
    for version in ["26.12.1", "26.12.1", "26.12.2"] {
        let plugin = install(&home, version);
        assert!(sync_in_home(&home, Some(PROXY), Some(PROXY), true).1);
        assert_proxy(&home, &plugin, Some(PROXY));
    }
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn existing_custom_proxies_survive_enabling_and_disabling() {
    let home = test_home();
    let plugin = install(&home, "26.12.1");
    assert!(sync_in_home(&home, Some(OTHER), None, true).1);
    for desired in [Some(PROXY), None] {
        let (status, changed) = sync_in_home(&home, desired, Some(PROXY), true);
        assert!(!changed);
        assert_eq!(status["nodeRepl"], "custom");
        assert_eq!(status["cuaRepl"], "custom");
        assert_proxy(&home, &plugin, Some(OTHER));
    }
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn missing_or_malformed_targets_are_not_replaced() {
    let home = test_home();
    let (status, changed) = sync_in_home(&home, Some(PROXY), None, true);
    assert!(!changed);
    assert_eq!(status["nodeRepl"], "missing");
    assert_eq!(status["cuaRepl"], "missing");
    assert_eq!(fs::read_dir(&home).unwrap().count(), 0);

    let plugin = install(&home, "26.12.1");
    fs::write(&plugin, "{").unwrap();
    let (status, _) = sync_in_home(&home, Some(PROXY), None, true);
    assert_eq!(status["cuaRepl"], "error");
    assert_eq!(fs::read_to_string(&plugin).unwrap(), "{");
    let config = home.join("config.toml");
    fs::write(&config, "[invalid").unwrap();
    let (status, changed) = sync_in_home(&home, Some(PROXY), None, true);
    assert!(!changed);
    assert_eq!(status["nodeRepl"], "error");
    assert_eq!(fs::read_to_string(config).unwrap(), "[invalid");
    fs::remove_dir_all(home).unwrap();
}
