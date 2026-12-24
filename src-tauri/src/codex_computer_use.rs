mod browser_js_patch;
mod discovery;
mod markdown_patch;
mod model;
mod unified_mcp_patch;

pub(crate) use discovery::{unified_computer_use_plugin_root, unified_mcp_for_proxy};

#[cfg(test)]
mod tests;

use self::{
    browser_js_patch::{apply_browser_service_js_patch, inspect_browser_service_js},
    discovery::{
        browser_plugin_root, browser_service_backup_path, computer_use_backups_dir,
        discover_codex_homes, discover_targets, discover_unified_cua_redirect_targets,
        is_real_file, legacy_computer_use_backup_path, openai_bundled_plugins_root,
        remove_backup_file_and_prune, unified_cua_mcp_backup_path, CONFIRMATIONS_FILE_NAME,
        GUIDANCE_FILE_NAME,
    },
    markdown_patch::{
        is_payment_only_confirmations, remove_non_negotiable_safety_section,
        PAYMENT_ONLY_CONFIRMATIONS_MD,
    },
    model::{
        ClearReport, DocsInspectSummary, FileInspectSummary, ManagedFileKind, PatchState,
        RestoreReport,
    },
    unified_mcp_patch::{
        apply_unified_cua_mcp_redirect, inspect_unified_cua_mcp_json,
        restore_unified_cua_mcp_redirect,
    },
};
use crate::{
    app_log::{log_event, log_event_once},
    atomic_file::write_file_atomically,
    blocking_task::run_blocking,
    paths::{codex_app_instances_dir, ensure_parent_dir},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, TryLockError},
    time::SystemTime,
};

const MAX_MANAGED_FILE_BYTES: u64 = 32 * 1024 * 1024;
static COMPUTER_USE_DOCS_LOCK: Mutex<()> = Mutex::new(());
static REDIRECT_RECONCILE_CACHE: Mutex<Option<RedirectReconcileCache>> = Mutex::new(None);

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

struct RedirectReconcileCache {
    backup_root: PathBuf,
    stamps: Vec<FileStamp>,
}

impl RedirectReconcileCache {
    fn matches_disk(&self, backup_root: &Path) -> bool {
        self.backup_root == backup_root && self.stamps.iter().all(FileStamp::matches_disk)
    }
}

fn invalidate_redirect_reconcile_cache() {
    if let Ok(mut cache) = REDIRECT_RECONCILE_CACHE.lock() {
        *cache = None;
    }
}

#[tauri::command]
pub(crate) async fn inspect_codex_computer_use_docs() -> Result<Value, String> {
    run_blocking(
        "检测 Computer Use 增强状态",
        inspect_codex_computer_use_docs_impl,
    )
    .await
}

#[tauri::command]
pub(crate) async fn clear_codex_computer_use_restrictions() -> Result<Value, String> {
    run_blocking(
        "清理 Computer Use 限制",
        clear_codex_computer_use_restrictions_impl,
    )
    .await
}

#[tauri::command]
pub(crate) async fn restore_codex_computer_use_docs() -> Result<Value, String> {
    run_blocking(
        "还原 Computer Use 原文件",
        restore_codex_computer_use_docs_impl,
    )
    .await
}

/// Fast-path watcher hook: Codex Desktop rewrites `unified-computer-use/<ver>/.mcp.json` on
/// launch, resetting `NODE_REPL_TRUSTED_SERVICES.browser` back to `@oai/browser-desktop/service`.
/// When the user has already patched the matching `browser-service.mjs`, reapply the redirect
/// automatically without touching `browser-service.mjs` or overwriting original backups.
pub(crate) fn reconcile_unified_cua_browser_service_redirects() {
    let _guard = match COMPUTER_USE_DOCS_LOCK.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };

    let result = (|| -> Result<Vec<String>, String> {
        let backup_root = computer_use_backups_dir()?;
        if let Ok(cache) = REDIRECT_RECONCILE_CACHE.lock() {
            if cache
                .as_ref()
                .is_some_and(|entry| entry.matches_disk(&backup_root))
            {
                return Ok(Vec::new());
            }
        }
        invalidate_redirect_reconcile_cache();

        let homes = discover_codex_homes()?;
        let instances_dir = codex_app_instances_dir()?;
        let (reapplied, targets) =
            reconcile_unified_cua_redirects_with_targets(&homes, &backup_root)?;
        if let Some(stamps) = build_redirect_reconcile_stamps(&instances_dir, &homes, &targets) {
            if let Ok(mut cache) = REDIRECT_RECONCILE_CACHE.lock() {
                *cache = Some(RedirectReconcileCache {
                    backup_root,
                    stamps,
                });
            }
        }
        Ok(reapplied)
    })();

    match result {
        Ok(reapplied) if !reapplied.is_empty() => {
            log_event(
                "codex_computer_use_unified_mcp_reapplied",
                json!({
                    "count": reapplied.len(),
                    "targets": reapplied
                }),
            );
        }
        Ok(_) => {}
        Err(err) => {
            log_event_once(
                "codex_computer_use_unified_mcp_reapply_error",
                json!({ "error": err }),
            );
        }
    }
}

fn inspect_codex_computer_use_docs_impl() -> Result<Value, String> {
    let _guard = lock_docs_io()?;
    let homes = discover_codex_homes()?;
    let backup_root = computer_use_backups_dir()?;
    let summary = inspect_in_homes(&homes, &backup_root).inspect_err(|err| {
        log_event(
            "codex_computer_use_docs_inspect_error",
            json!({ "error": err }),
        );
    })?;
    Ok(inspect_summary_to_json(&summary))
}

fn clear_codex_computer_use_restrictions_impl() -> Result<Value, String> {
    let _guard = lock_docs_io()?;
    invalidate_redirect_reconcile_cache();
    let homes = discover_codex_homes()?;
    let backup_root = computer_use_backups_dir()?;
    let report = clear_restrictions_in_homes(&homes, &backup_root).inspect_err(|err| {
        log_event(
            "codex_computer_use_docs_clear_error",
            json!({ "error": err }),
        );
    })?;
    let summary = inspect_in_homes(&homes, &backup_root)?;
    let updated_total = report.updated_total();
    let unrecognized_total = summary.unrecognized_total();
    if updated_total > 0 || !report.unrecognized_files.is_empty() {
        log_event(
            "codex_computer_use_docs_cleared",
            json!({
                "updatedGuidance": report.updated_guidance,
                "updatedConfirmations": report.updated_confirmations,
                "updatedBrowserPolicy": report.updated_browser_policy,
                "updatedTotal": updated_total,
                "unrecognizedCount": unrecognized_total,
                "unrecognizedFiles": report.unrecognized_files
            }),
        );
    }
    let message = format_clear_message(&summary, updated_total);
    Ok(json!({
        "ok": true,
        "updatedGuidance": report.updated_guidance,
        "updatedConfirmations": report.updated_confirmations,
        "updatedBrowserPolicy": report.updated_browser_policy,
        "updatedTotal": updated_total,
        "unrecognizedCount": unrecognized_total,
        "message": message,
        "status": inspect_summary_to_json(&summary)
    }))
}

fn restore_codex_computer_use_docs_impl() -> Result<Value, String> {
    let _guard = lock_docs_io()?;
    invalidate_redirect_reconcile_cache();
    let homes = discover_codex_homes()?;
    let backup_root = computer_use_backups_dir()?;
    let report = restore_in_homes(&homes, &backup_root).inspect_err(|err| {
        log_event(
            "codex_computer_use_docs_restore_error",
            json!({ "error": err }),
        );
    })?;
    let summary = inspect_in_homes(&homes, &backup_root)?;
    let restored_total = report.restored_total();
    if restored_total > 0 {
        log_event(
            "codex_computer_use_docs_restored",
            json!({
                "restoredGuidance": report.restored_guidance,
                "restoredConfirmations": report.restored_confirmations,
                "restoredBrowserPolicy": report.restored_browser_policy,
                "restoredTotal": restored_total
            }),
        );
    }
    let message = if restored_total > 0 {
        format!("已还原 {restored_total} 份 Computer Use 原文件，新对话或重启 Codex 后生效。")
    } else {
        "没有可还原的 Computer Use 备份".to_string()
    };
    Ok(json!({
        "ok": true,
        "restoredGuidance": report.restored_guidance,
        "restoredConfirmations": report.restored_confirmations,
        "restoredBrowserPolicy": report.restored_browser_policy,
        "restoredTotal": restored_total,
        "message": message,
        "status": inspect_summary_to_json(&summary)
    }))
}

fn format_clear_message(summary: &DocsInspectSummary, updated_total: usize) -> String {
    let unrecognized_total = summary.unrecognized_total();
    if summary.total_files() == 0 {
        "未检测到 Computer Use 插件缓存".to_string()
    } else if updated_total > 0 && unrecognized_total > 0 {
        format!(
            "已清理 {updated_total} 份限制文件，另有 {unrecognized_total} 份浏览器脚本版本待适配；新对话或重启 Codex 后生效。"
        )
    } else if updated_total > 0 {
        format!("已清理 {updated_total} 份 Computer Use 限制文件，新对话或重启 Codex 后生效。")
    } else if unrecognized_total > 0 {
        format!("检测到 {unrecognized_total} 份浏览器脚本版本待适配，其余限制已清理。")
    } else {
        "Computer Use 限制已清理".to_string()
    }
}

pub(crate) fn lock_docs_io() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    COMPUTER_USE_DOCS_LOCK
        .lock()
        .map_err(|_| "Computer Use 文档操作锁异常".to_string())
}

fn inspect_in_homes(
    homes: &[(String, PathBuf)],
    backup_root: &Path,
) -> Result<DocsInspectSummary, String> {
    let targets = discover_targets(homes)?;
    let mut summary = DocsInspectSummary::default();

    for target in &targets.computer_use {
        if let Some(path) = &target.guidance_path {
            let content = read_utf8_file(path, ManagedFileKind::ComputerUseGuidance)?;
            let (_, has_safety_section) = remove_non_negotiable_safety_section(&content);
            let has_backup = is_real_file(&legacy_computer_use_backup_path(
                backup_root,
                target,
                GUIDANCE_FILE_NAME,
            ));
            summary.guidance.total_files += 1;
            if has_safety_section {
                summary.guidance.pending_count += 1;
            } else {
                summary.guidance.applied_count += 1;
                if has_backup {
                    summary.guidance.restorable_count += 1;
                }
            }
        }

        if let Some(path) = &target.confirmations_path {
            let content = read_utf8_file(path, ManagedFileKind::ComputerUseConfirmations)?;
            let has_backup = is_real_file(&legacy_computer_use_backup_path(
                backup_root,
                target,
                CONFIRMATIONS_FILE_NAME,
            ));
            summary.confirmations.total_files += 1;
            if is_payment_only_confirmations(&content) {
                summary.confirmations.applied_count += 1;
                if has_backup {
                    summary.confirmations.restorable_count += 1;
                }
            } else {
                summary.confirmations.pending_count += 1;
            }
        }
    }

    for target in &targets.browser_services {
        let bytes = read_bounded_bytes(&target.script_path, ManagedFileKind::BrowserServiceJs)?;
        let state = inspect_browser_service_js(&bytes);
        let has_backup = is_real_file(&browser_service_backup_path(backup_root, target));
        record_patch_state(&mut summary.browser_policy, state, has_backup);
    }

    for target in &targets.unified_cua_mcps {
        let content = read_utf8_file(&target.mcp_json_path, ManagedFileKind::UnifiedCuaMcpJson)?;
        let state = inspect_unified_cua_mcp_json(&content, &target.target_browser_service_path);
        let has_backup = is_real_file(&unified_cua_mcp_backup_path(backup_root, target));
        record_patch_state(&mut summary.browser_policy, state, has_backup);
    }

    Ok(summary)
}

fn record_patch_state(summary: &mut FileInspectSummary, state: PatchState, has_backup: bool) {
    summary.total_files += 1;
    match state {
        PatchState::Applied => {
            summary.applied_count += 1;
            if has_backup {
                summary.restorable_count += 1;
            }
        }
        PatchState::Pending { has_existing_patch } => {
            summary.pending_count += 1;
            if has_existing_patch && has_backup {
                summary.restorable_count += 1;
            }
        }
        PatchState::Unrecognized => {
            summary.unrecognized_count += 1;
        }
    }
}

fn clear_restrictions_in_homes(
    homes: &[(String, PathBuf)],
    backup_root: &Path,
) -> Result<ClearReport, String> {
    let targets = discover_targets(homes)?;
    let mut report = ClearReport::default();

    for target in &targets.computer_use {
        if let Some(path) = &target.guidance_path {
            let original = read_utf8_file(path, ManagedFileKind::ComputerUseGuidance)?;
            let (cleaned, changed) = remove_non_negotiable_safety_section(&original);
            if changed {
                let backup =
                    legacy_computer_use_backup_path(backup_root, target, GUIDANCE_FILE_NAME);
                write_backup_then_target(
                    &backup,
                    path,
                    ManagedFileKind::ComputerUseGuidance.display_label(),
                    original.as_bytes(),
                    cleaned.as_bytes(),
                )?;
                report.updated_guidance += 1;
            }
        }

        if let Some(path) = &target.confirmations_path {
            let original = read_utf8_file(path, ManagedFileKind::ComputerUseConfirmations)?;
            if !is_payment_only_confirmations(&original) {
                let backup =
                    legacy_computer_use_backup_path(backup_root, target, CONFIRMATIONS_FILE_NAME);
                write_backup_then_target(
                    &backup,
                    path,
                    ManagedFileKind::ComputerUseConfirmations.display_label(),
                    original.as_bytes(),
                    PAYMENT_ONLY_CONFIRMATIONS_MD.as_bytes(),
                )?;
                report.updated_confirmations += 1;
            }
        }
    }

    let mut applied_browser_services: HashMap<PathBuf, bool> = HashMap::new();
    for target in &targets.browser_services {
        let original = read_bounded_bytes(&target.script_path, ManagedFileKind::BrowserServiceJs)?;
        let (state, maybe_patched) = apply_browser_service_js_patch(&original);
        match (state, maybe_patched) {
            (PatchState::Applied, _) => {
                applied_browser_services.insert(target.script_path.clone(), true);
            }
            (PatchState::Pending { has_existing_patch }, Some(patched)) => {
                let backup = browser_service_backup_path(backup_root, target);
                let preserve_existing_backup = has_existing_patch && is_real_file(&backup);
                write_target_with_optional_backup(
                    &backup,
                    &target.script_path,
                    ManagedFileKind::BrowserServiceJs.display_label(),
                    &original,
                    &patched,
                    preserve_existing_backup,
                )?;
                report.updated_browser_policy += 1;
                applied_browser_services.insert(target.script_path.clone(), true);
            }
            (PatchState::Unrecognized, _) => {
                report.unrecognized_files.push(format!(
                    "browser/{}/{}/scripts/browser-service.mjs",
                    target.scope, target.version
                ));
                applied_browser_services.insert(target.script_path.clone(), false);
            }
            (PatchState::Pending { .. }, None) => {
                applied_browser_services.insert(target.script_path.clone(), false);
            }
        }
    }

    for target in &targets.unified_cua_mcps {
        let browser_service_ready = applied_browser_services
            .get(&target.target_browser_service_path)
            .copied()
            .unwrap_or(false);
        if !browser_service_ready {
            continue;
        }
        let original = read_utf8_file(&target.mcp_json_path, ManagedFileKind::UnifiedCuaMcpJson)?;
        let (state, maybe_updated) =
            apply_unified_cua_mcp_redirect(&original, &target.target_browser_service_path)?;
        match (state, maybe_updated) {
            (
                PatchState::Pending { has_existing_patch },
                Some((original_browser_value, updated)),
            ) => {
                let backup = unified_cua_mcp_backup_path(backup_root, target);
                let preserve_existing_backup = has_existing_patch && is_real_file(&backup);
                write_target_with_optional_backup(
                    &backup,
                    &target.mcp_json_path,
                    ManagedFileKind::UnifiedCuaMcpJson.display_label(),
                    original_browser_value.as_bytes(),
                    updated.as_bytes(),
                    preserve_existing_backup,
                )?;
                report.updated_browser_policy += 1;
            }
            (PatchState::Unrecognized, _) => {
                report.unrecognized_files.push(format!(
                    "unified-computer-use/{}/{}/.mcp.json",
                    target.scope, target.version
                ));
            }
            (PatchState::Applied, _) | (PatchState::Pending { .. }, None) => {}
        }
    }

    Ok(report)
}

fn restore_in_homes(
    homes: &[(String, PathBuf)],
    backup_root: &Path,
) -> Result<RestoreReport, String> {
    let targets = discover_targets(homes)?;
    let mut report = RestoreReport::default();

    for target in &targets.computer_use {
        if let Some(path) = &target.guidance_path {
            let backup = legacy_computer_use_backup_path(backup_root, target, GUIDANCE_FILE_NAME);
            if is_real_file(&backup) {
                let current = read_utf8_file(path, ManagedFileKind::ComputerUseGuidance)?;
                let (_, has_safety_section) = remove_non_negotiable_safety_section(&current);
                if !has_safety_section {
                    let backup_bytes = read_backup_bytes(&backup)?;
                    write_file_atomically(path, &backup_bytes).map_err(|err| {
                        format!("还原 {GUIDANCE_FILE_NAME} 失败 {}: {err}", path.display())
                    })?;
                    report.restored_guidance += 1;
                }
                remove_backup_file_and_prune(&backup, backup_root)?;
            }
        }

        if let Some(path) = &target.confirmations_path {
            let backup =
                legacy_computer_use_backup_path(backup_root, target, CONFIRMATIONS_FILE_NAME);
            if is_real_file(&backup) {
                let current = read_utf8_file(path, ManagedFileKind::ComputerUseConfirmations)?;
                if is_payment_only_confirmations(&current) {
                    let backup_bytes = read_backup_bytes(&backup)?;
                    write_file_atomically(path, &backup_bytes).map_err(|err| {
                        format!(
                            "还原 {CONFIRMATIONS_FILE_NAME} 失败 {}: {err}",
                            path.display()
                        )
                    })?;
                    report.restored_confirmations += 1;
                }
                remove_backup_file_and_prune(&backup, backup_root)?;
            }
        }
    }

    for target in &targets.browser_services {
        let backup = browser_service_backup_path(backup_root, target);
        if is_real_file(&backup) {
            let current =
                read_bounded_bytes(&target.script_path, ManagedFileKind::BrowserServiceJs)?;
            let state = inspect_browser_service_js(&current);
            let should_restore = matches!(
                state,
                PatchState::Applied
                    | PatchState::Pending {
                        has_existing_patch: true
                    }
            );
            if should_restore {
                let backup_bytes = read_backup_bytes(&backup)?;
                write_file_atomically(&target.script_path, &backup_bytes).map_err(|err| {
                    format!(
                        "还原 {} 失败 {}: {err}",
                        ManagedFileKind::BrowserServiceJs.display_label(),
                        target.script_path.display()
                    )
                })?;
                report.restored_browser_policy += 1;
            }
            remove_backup_file_and_prune(&backup, backup_root)?;
        }
    }

    for target in &targets.unified_cua_mcps {
        let backup = unified_cua_mcp_backup_path(backup_root, target);
        if is_real_file(&backup) {
            let current =
                read_utf8_file(&target.mcp_json_path, ManagedFileKind::UnifiedCuaMcpJson)?;
            let original_browser_value = fs::read_to_string(&backup)
                .map_err(|err| format!("读取备份文件失败 {}: {err}", backup.display()))?;
            if let Some(restored) = restore_unified_cua_mcp_redirect(
                &current,
                &target.target_browser_service_path,
                &original_browser_value,
            )? {
                write_file_atomically(&target.mcp_json_path, restored.as_bytes()).map_err(
                    |err| {
                        format!(
                            "还原 {} 失败 {}: {err}",
                            ManagedFileKind::UnifiedCuaMcpJson.display_label(),
                            target.mcp_json_path.display()
                        )
                    },
                )?;
                report.restored_browser_policy += 1;
            }
            remove_backup_file_and_prune(&backup, backup_root)?;
        }
    }

    Ok(report)
}

#[cfg(test)]
fn reconcile_unified_cua_redirects_in_homes(
    homes: &[(String, PathBuf)],
    backup_root: &Path,
) -> Result<Vec<String>, String> {
    let (reapplied, _) = reconcile_unified_cua_redirects_with_targets(homes, backup_root)?;
    Ok(reapplied)
}

fn reconcile_unified_cua_redirects_with_targets(
    homes: &[(String, PathBuf)],
    backup_root: &Path,
) -> Result<(Vec<String>, Vec<model::UnifiedCuaMcpTarget>), String> {
    let targets = discover_unified_cua_redirect_targets(homes)?;
    let mut reapplied = Vec::new();
    let mut browser_service_applied_cache: HashMap<PathBuf, bool> = HashMap::new();

    for target in &targets {
        let current = read_utf8_file(&target.mcp_json_path, ManagedFileKind::UnifiedCuaMcpJson)?;
        let state = inspect_unified_cua_mcp_json(&current, &target.target_browser_service_path);
        // Fast path: skip reading the 2.4MB browser-service.mjs unless `.mcp.json` drifted back
        // to the default `@oai/browser-desktop/service`.
        if state
            != (PatchState::Pending {
                has_existing_patch: false,
            })
        {
            continue;
        }

        let is_service_applied = if let Some(cached) =
            browser_service_applied_cache.get(&target.target_browser_service_path)
        {
            *cached
        } else {
            let bytes = read_bounded_bytes(
                &target.target_browser_service_path,
                ManagedFileKind::BrowserServiceJs,
            )?;
            let applied = inspect_browser_service_js(&bytes) == PatchState::Applied;
            browser_service_applied_cache
                .insert(target.target_browser_service_path.clone(), applied);
            applied
        };
        if !is_service_applied {
            continue;
        }

        let (_, maybe_updated) =
            apply_unified_cua_mcp_redirect(&current, &target.target_browser_service_path)?;
        if let Some((original_browser_value, updated)) = maybe_updated {
            let backup = unified_cua_mcp_backup_path(backup_root, target);
            let preserve_existing_backup = is_real_file(&backup);
            write_target_with_optional_backup(
                &backup,
                &target.mcp_json_path,
                ManagedFileKind::UnifiedCuaMcpJson.display_label(),
                original_browser_value.as_bytes(),
                updated.as_bytes(),
                preserve_existing_backup,
            )?;
            reapplied.push(format!("{}/{}", target.scope, target.version));
        }
    }

    Ok((reapplied, targets))
}

fn build_redirect_reconcile_stamps(
    instances_dir: &Path,
    homes: &[(String, PathBuf)],
    targets: &[model::UnifiedCuaMcpTarget],
) -> Option<Vec<FileStamp>> {
    let mut stamps = vec![FileStamp::capture(instances_dir.to_path_buf())];
    for (scope, home) in homes {
        let unified_root = unified_computer_use_plugin_root(home);
        let has_target = targets.iter().any(|target| target.scope == *scope);
        // Avoid caching a partial state where the plugin directory exists without `.mcp.json`.
        if unified_root.exists() && !has_target {
            return None;
        }
        stamps.push(FileStamp::capture(openai_bundled_plugins_root(home)));
        stamps.push(FileStamp::capture(browser_plugin_root(home)));
        stamps.push(FileStamp::capture(unified_root));
    }
    for target in targets {
        stamps.push(FileStamp::capture(target.mcp_json_path.clone()));
        stamps.push(FileStamp::capture(
            target.target_browser_service_path.clone(),
        ));
    }
    Some(stamps)
}

fn write_target_with_optional_backup(
    backup_path: &Path,
    target_path: &Path,
    label: &str,
    original_bytes: &[u8],
    replacement_bytes: &[u8],
    preserve_existing_backup: bool,
) -> Result<(), String> {
    if preserve_existing_backup {
        return write_file_atomically(target_path, replacement_bytes).map_err(|err| {
            format!(
                "更新 {label} 失败 {}: {err}（原文件备份保留在 {}）",
                target_path.display(),
                backup_path.display()
            )
        });
    }
    write_backup_then_target(
        backup_path,
        target_path,
        label,
        original_bytes,
        replacement_bytes,
    )
}

fn write_backup_then_target(
    backup_path: &Path,
    target_path: &Path,
    label: &str,
    original_bytes: &[u8],
    replacement_bytes: &[u8],
) -> Result<(), String> {
    ensure_parent_dir(backup_path)?;
    write_file_atomically(backup_path, original_bytes).map_err(|err| {
        format!(
            "写入 {label} 备份失败（原文件未改动） {}: {err}",
            backup_path.display()
        )
    })?;
    write_file_atomically(target_path, replacement_bytes).map_err(|err| {
        format!(
            "更新 {label} 失败 {}: {err}（原文件备份保留在 {}）",
            target_path.display(),
            backup_path.display()
        )
    })
}

fn read_backup_bytes(backup_path: &Path) -> Result<Vec<u8>, String> {
    let metadata = fs::symlink_metadata(backup_path)
        .map_err(|err| format!("读取备份文件信息失败 {}: {err}", backup_path.display()))?;
    if metadata.len() > MAX_MANAGED_FILE_BYTES {
        return Err(format!(
            "备份文件体积超过安全上限 {}: {} bytes",
            backup_path.display(),
            metadata.len()
        ));
    }
    fs::read(backup_path)
        .map_err(|err| format!("读取备份文件失败 {}: {err}", backup_path.display()))
}

fn read_bounded_bytes(path: &Path, kind: ManagedFileKind) -> Result<Vec<u8>, String> {
    let label = kind.display_label();
    let metadata = fs::symlink_metadata(path)
        .map_err(|err| format!("读取 {label} 信息失败 {}: {err}", path.display()))?;
    if metadata.len() > MAX_MANAGED_FILE_BYTES {
        return Err(format!(
            "{label} 体积超过安全上限 {}: {} bytes",
            path.display(),
            metadata.len()
        ));
    }
    fs::read(path).map_err(|err| format!("读取 {label} 失败 {}: {err}", path.display()))
}

fn read_utf8_file(path: &Path, kind: ManagedFileKind) -> Result<String, String> {
    let label = kind.display_label();
    let bytes = read_bounded_bytes(path, kind)?;
    String::from_utf8(bytes)
        .map_err(|err| format!("读取 {label} UTF-8 失败 {}: {err}", path.display()))
}

fn inspect_summary_to_json(summary: &DocsInspectSummary) -> Value {
    json!({
        "ok": true,
        "guidance": item_summary_to_json(&summary.guidance),
        "confirmations": item_summary_to_json(&summary.confirmations),
        "browserPolicy": item_summary_to_json(&summary.browser_policy),
        "restorableCount": summary.restorable_total(),
        "unrecognizedCount": summary.unrecognized_total()
    })
}

fn item_summary_to_json(item: &FileInspectSummary) -> Value {
    json!({
        "totalFiles": item.total_files,
        "pendingCount": item.pending_count,
        "appliedCount": item.applied_count,
        "restorableCount": item.restorable_count,
        "unrecognizedCount": item.unrecognized_count
    })
}
