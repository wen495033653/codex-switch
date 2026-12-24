use super::model::{
    BrowserServiceTarget, ComputerUseVersionTarget, DiscoveredTargets, UnifiedCuaMcpTarget,
};
use crate::paths::{app_data_dir, codex_app_instances_dir, codex_dir};
use std::{
    cmp::Ordering,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

pub(super) const GUIDANCE_FILE_NAME: &str = "guidance.md";
pub(super) const CONFIRMATIONS_FILE_NAME: &str = "confirmations.md";
pub(super) const BROWSER_SERVICE_FILE_NAME: &str = "browser-service.mjs";
pub(super) const UNIFIED_MCP_FILE_NAME: &str = ".mcp.json";
const UNIFIED_MCP_BACKUP_FILE_NAME: &str = "mcp-browser-service.txt";
const BACKUPS_DIR_NAME: &str = "computer-use-backups";
const PLUGINS_BACKUP_NAMESPACE: &str = "plugins";
const COMPUTER_USE_PLUGIN_ID: &str = "computer-use";
const BROWSER_PLUGIN_ID: &str = "browser";
const UNIFIED_COMPUTER_USE_PLUGIN_ID: &str = "unified-computer-use";

pub(super) fn computer_use_backups_dir() -> Result<PathBuf, String> {
    Ok(app_data_dir()?.join(BACKUPS_DIR_NAME))
}

pub(super) fn openai_bundled_plugins_root(codex_home: &Path) -> PathBuf {
    codex_home
        .join("plugins")
        .join("cache")
        .join("openai-bundled")
}

pub(super) fn computer_use_plugin_root(codex_home: &Path) -> PathBuf {
    openai_bundled_plugins_root(codex_home).join(COMPUTER_USE_PLUGIN_ID)
}

pub(super) fn browser_plugin_root(codex_home: &Path) -> PathBuf {
    openai_bundled_plugins_root(codex_home).join(BROWSER_PLUGIN_ID)
}

pub(crate) fn unified_computer_use_plugin_root(codex_home: &Path) -> PathBuf {
    openai_bundled_plugins_root(codex_home).join(UNIFIED_COMPUTER_USE_PLUGIN_ID)
}

pub(super) fn is_link_or_junction(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    metadata.file_type().is_symlink() || fs::read_link(path).is_ok()
}

pub(super) fn is_real_dir(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    metadata.is_dir() && !metadata.file_type().is_symlink() && fs::read_link(path).is_err()
}

pub(super) fn is_real_file(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    metadata.is_file() && !metadata.file_type().is_symlink() && fs::read_link(path).is_err()
}

pub(super) fn discover_codex_homes() -> Result<Vec<(String, PathBuf)>, String> {
    let mut homes = vec![("default".to_string(), codex_dir()?)];
    let instances_dir = codex_app_instances_dir()?;
    if !is_real_dir(&instances_dir) {
        return Ok(homes);
    }
    let entries = fs::read_dir(&instances_dir).map_err(|err| {
        format!(
            "读取 Codex 多开实例目录失败 {}: {err}",
            instances_dir.display()
        )
    })?;
    let mut instance_homes = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| format!("读取 Codex 多开实例条目失败: {err}"))?;
        let root = entry.path();
        if !is_real_dir(&root) {
            continue;
        }
        let Some(name) = root.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if !(name.starts_with("account-") || name.starts_with("api-"))
            || !is_safe_single_segment(name)
        {
            continue;
        }
        let codex_home = root.join("codex-home");
        if is_real_dir(&computer_use_plugin_root(&codex_home))
            || is_real_dir(&browser_plugin_root(&codex_home))
            || is_real_dir(&unified_computer_use_plugin_root(&codex_home))
        {
            instance_homes.push((format!("instance-{name}"), codex_home));
        }
    }
    instance_homes.sort_by(|left, right| left.0.cmp(&right.0));
    homes.extend(instance_homes);
    Ok(homes)
}

pub(super) fn discover_targets(homes: &[(String, PathBuf)]) -> Result<DiscoveredTargets, String> {
    let mut discovered = DiscoveredTargets::default();

    for (scope, codex_home) in homes {
        discover_computer_use_in_home(scope, codex_home, &mut discovered.computer_use)?;
        let home_browser_services = discover_browser_services_in_home(scope, codex_home)?;
        if let Some(default_browser_service) = select_highest_version(&home_browser_services) {
            discover_unified_cua_mcps_in_home(
                scope,
                codex_home,
                &home_browser_services,
                default_browser_service,
                &mut discovered.unified_cua_mcps,
            )?;
        }
        discovered.browser_services.extend(home_browser_services);
    }

    Ok(discovered)
}

pub(super) fn discover_unified_cua_redirect_targets(
    homes: &[(String, PathBuf)],
) -> Result<Vec<UnifiedCuaMcpTarget>, String> {
    let mut targets = Vec::new();
    for (scope, codex_home) in homes {
        let home_browser_services = discover_browser_services_in_home(scope, codex_home)?;
        if let Some(default_browser_service) = select_highest_version(&home_browser_services) {
            discover_unified_cua_mcps_in_home(
                scope,
                codex_home,
                &home_browser_services,
                default_browser_service,
                &mut targets,
            )?;
        }
    }
    Ok(targets)
}

fn discover_computer_use_in_home(
    scope: &str,
    codex_home: &Path,
    out: &mut Vec<ComputerUseVersionTarget>,
) -> Result<(), String> {
    let plugin_root = computer_use_plugin_root(codex_home);
    for (version, version_dir) in scan_plugin_version_dirs(&plugin_root, "Computer Use")? {
        let docs_dir = version_dir.join("docs");
        if !is_real_dir(&docs_dir) {
            continue;
        }
        let guidance_candidate = docs_dir.join(GUIDANCE_FILE_NAME);
        let confirmations_candidate = docs_dir.join(CONFIRMATIONS_FILE_NAME);
        let guidance_path = is_real_file(&guidance_candidate).then_some(guidance_candidate);
        let confirmations_path =
            is_real_file(&confirmations_candidate).then_some(confirmations_candidate);
        if guidance_path.is_none() && confirmations_path.is_none() {
            continue;
        }
        out.push(ComputerUseVersionTarget {
            scope: scope.to_string(),
            version,
            guidance_path,
            confirmations_path,
        });
    }
    Ok(())
}

fn discover_browser_services_in_home(
    scope: &str,
    codex_home: &Path,
) -> Result<Vec<BrowserServiceTarget>, String> {
    let plugin_root = browser_plugin_root(codex_home);
    let mut out = Vec::new();
    for (version, version_dir) in scan_plugin_version_dirs(&plugin_root, "Browser")? {
        let scripts_dir = version_dir.join("scripts");
        if !is_real_dir(&scripts_dir) {
            continue;
        }
        let script_path = scripts_dir.join(BROWSER_SERVICE_FILE_NAME);
        if !is_real_file(&script_path) {
            continue;
        }
        out.push(BrowserServiceTarget {
            scope: scope.to_string(),
            version,
            script_path,
        });
    }
    Ok(out)
}

fn discover_unified_cua_mcps_in_home(
    scope: &str,
    codex_home: &Path,
    home_browser_services: &[BrowserServiceTarget],
    fallback_browser_service: &BrowserServiceTarget,
    out: &mut Vec<UnifiedCuaMcpTarget>,
) -> Result<(), String> {
    let plugin_root = unified_computer_use_plugin_root(codex_home);
    for (version, version_dir) in scan_plugin_version_dirs(&plugin_root, "Unified Computer Use")? {
        let mcp_json_path = version_dir.join(UNIFIED_MCP_FILE_NAME);
        if !is_real_file(&mcp_json_path) {
            continue;
        }
        let matched_service = home_browser_services
            .iter()
            .find(|service| service.version == version)
            .unwrap_or(fallback_browser_service);
        out.push(UnifiedCuaMcpTarget {
            scope: scope.to_string(),
            version,
            mcp_json_path,
            target_browser_service_path: matched_service.script_path.clone(),
        });
    }
    Ok(())
}

/// Follow the active Desktop version. A single installed plugin is unambiguous
/// even on clients without a node_repl version hint.
pub(crate) fn unified_mcp_for_proxy(
    home: &Path,
    version: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let root = unified_computer_use_plugin_root(home);
    let versions = scan_plugin_version_dirs(&root, "Unified Computer Use")?;
    let single = versions.len() == 1;
    Ok(versions
        .into_iter()
        .find(|(v, _)| version.map_or(single, |expected| expected == v))
        .map(|(_, path)| path.join(UNIFIED_MCP_FILE_NAME))
        .filter(|path| is_real_file(path)))
}

fn scan_plugin_version_dirs(
    plugin_root: &Path,
    label: &str,
) -> Result<Vec<(String, PathBuf)>, String> {
    match fs::symlink_metadata(plugin_root) {
        Ok(metadata) => {
            if !metadata.is_dir()
                || metadata.file_type().is_symlink()
                || fs::read_link(plugin_root).is_ok()
            {
                return Ok(Vec::new());
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(format!(
                "读取 {label} 插件目录失败 {}: {err}",
                plugin_root.display()
            ))
        }
    }

    let entries = fs::read_dir(plugin_root).map_err(|err| {
        format!(
            "扫描 {label} 插件版本目录失败 {}: {err}",
            plugin_root.display()
        )
    })?;
    let mut version_dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            format!(
                "读取 {label} 插件目录条目失败 {}: {err}",
                plugin_root.display()
            )
        })?;
        let version_dir = entry.path();
        if !is_real_dir(&version_dir) {
            continue;
        }
        let Some(version) = version_dir.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if version.starts_with('.') || !is_safe_single_segment(version) {
            continue;
        }
        version_dirs.push((version.to_string(), version_dir));
    }
    version_dirs.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(version_dirs)
}

fn select_highest_version(targets: &[BrowserServiceTarget]) -> Option<&BrowserServiceTarget> {
    targets
        .iter()
        .max_by(|left, right| compare_version_labels(&left.version, &right.version))
}

fn compare_version_labels(left: &str, right: &str) -> Ordering {
    let left_parts: Option<Vec<u64>> = left
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect();
    let right_parts: Option<Vec<u64>> = right
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect();
    match (left_parts, right_parts) {
        (Some(a), Some(b)) => a.cmp(&b).then_with(|| left.cmp(right)),
        _ => left.cmp(right),
    }
}

pub(super) fn is_safe_single_segment(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// Legacy backup path layout for `computer-use` docs — kept untouched for 100% compatibility
/// with existing backups on disk (`<backup_root>/<scope>/<version>/<file_name>`).
pub(super) fn legacy_computer_use_backup_path(
    backup_root: &Path,
    target: &ComputerUseVersionTarget,
    file_name: &str,
) -> PathBuf {
    backup_root
        .join(&target.scope)
        .join(&target.version)
        .join(file_name)
}

/// Isolated backup path for `browser` plugin `scripts/browser-service.mjs`.
/// First segment is always `"plugins"`, disjoint from legacy `"default"` / `"instance-*"`.
pub(super) fn browser_service_backup_path(
    backup_root: &Path,
    target: &BrowserServiceTarget,
) -> PathBuf {
    backup_root
        .join(PLUGINS_BACKUP_NAMESPACE)
        .join(BROWSER_PLUGIN_ID)
        .join(&target.scope)
        .join(&target.version)
        .join("scripts")
        .join(BROWSER_SERVICE_FILE_NAME)
}

/// Isolated backup path storing the original `NODE_REPL_TRUSTED_SERVICES.browser` value for
/// `unified-computer-use/<version>/.mcp.json` so restore updates only that field in place.
pub(super) fn unified_cua_mcp_backup_path(
    backup_root: &Path,
    target: &UnifiedCuaMcpTarget,
) -> PathBuf {
    backup_root
        .join(PLUGINS_BACKUP_NAMESPACE)
        .join(UNIFIED_COMPUTER_USE_PLUGIN_ID)
        .join(&target.scope)
        .join(&target.version)
        .join(UNIFIED_MCP_BACKUP_FILE_NAME)
}

pub(super) fn remove_backup_file_and_prune(
    backup_path: &Path,
    backup_root: &Path,
) -> Result<(), String> {
    if is_link_or_junction(backup_path) {
        return Err(format!(
            "拒绝删除符号链接备份路径 {}",
            backup_path.display()
        ));
    }
    match fs::remove_file(backup_path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!("清理备份文件失败 {}: {err}", backup_path.display()));
        }
    }
    prune_empty_parent_dirs(backup_path.parent(), backup_root);
    Ok(())
}

fn prune_empty_parent_dirs(mut current: Option<&Path>, stop_at: &Path) {
    while let Some(dir) = current {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}
