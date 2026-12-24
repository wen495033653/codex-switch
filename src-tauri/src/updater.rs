#[cfg(windows)]
use crate::desktop::cancel_update_restart;
#[cfg(not(windows))]
use crate::desktop::request_app_restart;
use crate::{
    app_log::{log_event, log_event_once},
    blocking_task::run_blocking,
    desktop::{mark_update_restart, AppRuntime},
    json_util::{bool_field, raw_string_field, string_field},
    settings::{read_settings_value, update_settings_value},
};
use serde_json::{json, Value};
#[cfg(windows)]
use std::sync::OnceLock;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

#[tauri::command]
pub(crate) async fn check_update(
    app: AppHandle,
    runtime: State<'_, Arc<UpdateRuntime>>,
    options: Option<Value>,
) -> Result<Value, String> {
    check_update_impl(app, runtime, options).await
}

#[tauri::command]
pub(crate) async fn download_update(
    app: AppHandle,
    runtime: State<'_, Arc<UpdateRuntime>>,
) -> Result<Value, String> {
    download_update_impl(app, runtime).await
}

#[tauri::command]
pub(crate) async fn install_update(
    app: AppHandle,
    runtime: State<'_, Arc<UpdateRuntime>>,
) -> Result<Value, String> {
    let app_runtime = app.state::<AppRuntime>();
    let guard = UpdateInstallGuard::acquire(&app_runtime)?;
    let runtime = Arc::clone(runtime.inner());
    run_blocking("安装更新", move || install_pending_update(&runtime)).await?;

    #[cfg(not(windows))]
    let _transition = app_runtime.lock_exit_transition()?;
    drop(guard);
    #[cfg(not(windows))]
    request_app_restart(&app);

    Ok(json!({
        "ok": true,
        "message": "正在重启安装"
    }))
}

#[tauri::command]
pub(crate) async fn dismiss_update_version(version: String) -> Result<Value, String> {
    run_blocking("忽略更新版本", move || {
        dismiss_update_version_impl(version)
    })
    .await
}

async fn check_update_impl(
    app: AppHandle,
    runtime: State<'_, Arc<UpdateRuntime>>,
    options: Option<Value>,
) -> Result<Value, String> {
    if cfg!(debug_assertions) {
        return Ok(dev_mode_update_result());
    }

    let opts = options.unwrap_or_else(|| json!({}));
    let manual = bool_field(&opts, "manual");

    // The result goes back to the caller only: the startup check logs a failure quietly and a
    // manual check shows it, so no status event is sent for a check.
    match find_update(&app).await? {
        Some(update) => {
            let info = update_info(&update);
            store_pending_update(runtime.inner().as_ref(), update, None);

            let settings = read_settings_value()?;
            let remote_version = string_field(&info, "version");
            let suppressed = !manual
                && !remote_version.is_empty()
                && string_field(&settings, "dismissed_update_version") == remote_version;

            Ok(json!({
                "ok": true,
                "message": format!("发现新版本 {remote_version}"),
                "has_update": true,
                "suppressed": suppressed,
                "current_version": env!("CARGO_PKG_VERSION"),
                "remote_version": remote_version,
                "release_name": string_field(&info, "release_name"),
                "release_notes": raw_string_field(&info, "release_notes"),
                "release_date": string_field(&info, "release_date")
            }))
        }
        None => {
            clear_pending_update(runtime.inner().as_ref());
            Ok(json!({
                "ok": true,
                "has_update": false,
                "current_version": env!("CARGO_PKG_VERSION"),
                "remote_version": env!("CARGO_PKG_VERSION"),
                "message": "当前已是最新版本"
            }))
        }
    }
}

fn dismiss_update_version_impl(version: String) -> Result<Value, String> {
    let value = version.trim();
    if value.is_empty() {
        return Err("版本号不能为空".to_string());
    }
    update_settings_value(&json!({ "dismissed_update_version": value }))?;
    Ok(json!({ "ok": true }))
}

async fn download_update_impl(
    app: AppHandle,
    runtime: State<'_, Arc<UpdateRuntime>>,
) -> Result<Value, String> {
    if cfg!(debug_assertions) {
        return Err(dev_mode_update_result()
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("开发模式不支持在线更新，请使用安装版测试")
            .to_string());
    }

    let pending = read_pending_update(runtime.inner().as_ref())?;
    let (update, existing_bytes) = match pending {
        Some(value) => value,
        None => {
            let update = find_update(&app)
                .await?
                .ok_or_else(|| "当前没有可下载的更新".to_string())?;
            (update, None)
        }
    };
    let info = update_info(&update);

    if existing_bytes.is_some() {
        emit_update_status(
            &app,
            json!({
                "status": "downloaded",
                "update": info
            }),
        );
        return Ok(json!({
            "ok": true,
            "message": "更新已下载完成",
            "downloaded": true,
            "update": info
        }));
    }

    emit_download_started(&app, &info);

    let mut progress = DownloadProgress::new(app.clone());
    // A failure is returned to the caller, which shows it; an error event would show it twice.
    let bytes = update
        .download(
            |chunk_length, content_length| {
                progress.emit_chunk(chunk_length, content_length);
            },
            || {},
        )
        .await
        .map_err(|err| format!("下载更新失败: {err}"))?;

    store_pending_update(runtime.inner().as_ref(), update, Some(bytes));
    emit_update_status(
        &app,
        json!({
            "status": "downloaded",
            "update": info
        }),
    );

    Ok(json!({
        "ok": true,
        "message": "更新已下载完成",
        "downloaded": true,
        "update": info
    }))
}

struct UpdateInstallGuard<'a>(&'a AtomicBool);

impl<'a> UpdateInstallGuard<'a> {
    fn acquire(runtime: &'a AppRuntime) -> Result<Self, String> {
        let _transition = runtime.lock_exit_transition()?;
        if runtime.is_quitting.load(Ordering::SeqCst) {
            return Err("应用正在退出".to_string());
        }
        runtime
            .is_installing_update
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| "正在安装更新".to_string())?;
        Ok(Self(&runtime.is_installing_update))
    }
}

impl Drop for UpdateInstallGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn log_install_error(stage: &str, version: Option<&str>, error: &str) {
    log_event(
        "app_update_install_error",
        json!({
            "stage": stage,
            "targetVersion": version,
            "platform": std::env::consts::OS,
            "error": error
        }),
    );
}

fn prepare_update_restart(stage: &str, version: Option<&str>) {
    mark_update_restart();
    log_event(
        "app_update_restart_requested",
        json!({ "stage": stage, "targetVersion": version, "platform": std::env::consts::OS }),
    );
}

fn install_pending_update(runtime: &UpdateRuntime) -> Result<(), String> {
    let pending = read_pending_update(runtime)
        .inspect_err(|err| log_install_error("read_pending", None, err))?;
    let Some((update, Some(bytes))) = pending else {
        let version = pending.as_ref().map(|(update, _)| update.version.as_str());
        let error = "更新尚未下载完成";
        log_install_error("prepare", version, error);
        return Err(error.to_string());
    };

    if let Err(err) = update.install(&bytes) {
        #[cfg(windows)]
        let stage = if runtime.launching_installer.swap(false, Ordering::SeqCst) {
            cancel_update_restart();
            "launch_installer"
        } else {
            "extract_installer"
        };
        #[cfg(not(windows))]
        let stage = "install";
        log_install_error(stage, Some(&update.version), &err.to_string());
        return Err(format!("安装更新失败: {err}"));
    }
    #[cfg(not(windows))]
    prepare_update_restart("request_restart", Some(&update.version));
    Ok(())
}

fn emit_download_started(app: &AppHandle, info: &Value) {
    emit_update_status(
        app,
        json!({
            "status": "downloading",
            "progress": {
                "percent": 0,
                "transferred": 0,
                "total": 0,
                "bytes_per_second": 0
            },
            "update": info
        }),
    );
}

/// Download progress, sent when the whole percent changes: the plugin calls back for every network
/// chunk, hundreds to thousands of times per download.
struct DownloadProgress {
    app: AppHandle,
    start: Instant,
    transferred: u64,
    last_percent: Option<u64>,
}

impl DownloadProgress {
    fn new(app: AppHandle) -> Self {
        Self {
            app,
            start: Instant::now(),
            transferred: 0,
            last_percent: None,
        }
    }

    fn emit_chunk(&mut self, chunk_length: usize, content_length: Option<u64>) {
        self.transferred = self.transferred.saturating_add(chunk_length as u64);
        let percent = content_length
            .filter(|total| *total > 0)
            .map(|total| (self.transferred as f64 / total as f64) * 100.0)
            .unwrap_or(0.0);
        let whole_percent = percent.floor() as u64;
        if self.last_percent == Some(whole_percent) {
            return;
        }
        self.last_percent = Some(whole_percent);
        let elapsed = self.start.elapsed().as_secs_f64();
        let bytes_per_second = if elapsed > 0.0 {
            (self.transferred as f64 / elapsed).round() as u64
        } else {
            0
        };

        emit_update_status(
            &self.app,
            json!({
                "status": "downloading",
                "progress": {
                    "percent": percent,
                    "transferred": self.transferred,
                    "total": content_length.unwrap_or(0),
                    "bytes_per_second": bytes_per_second
                }
            }),
        );
    }
}

fn format_update_date(date: Option<OffsetDateTime>) -> String {
    date.and_then(|value| value.format(&Rfc3339).ok())
        .unwrap_or_default()
}

fn update_info(update: &Update) -> Value {
    json!({
        "version": update.version,
        "release_name": "",
        "release_notes": update.body.clone().unwrap_or_default(),
        "release_date": format_update_date(update.date),
        "download_url": update.download_url.to_string()
    })
}

fn emit_update_status(app: &AppHandle, payload: Value) {
    if let Err(err) = app.emit("update-status", &payload) {
        log_event_once(
            "app_update_status_emit_error",
            json!({ "status": payload["status"], "error": err.to_string() }),
        );
    }
}

async fn find_update(app: &AppHandle) -> Result<Option<Update>, String> {
    let builder = app.updater_builder();
    // 2.11.0 runs this hook after extraction but before ShellExecuteW, then exits directly
    // on success. Replacing cleanup_before_exit keeps the tray and IPC alive on failure.
    #[cfg(windows)]
    let (builder, target_version) = {
        let launching = Arc::clone(&app.state::<Arc<UpdateRuntime>>().launching_installer);
        // The hook belongs to this particular Update, even if a later check replaces pending.
        let target_version = Arc::new(OnceLock::<String>::new());
        let version = Arc::clone(&target_version);
        let builder = builder.on_before_exit(move || {
            launching.store(true, Ordering::SeqCst);
            prepare_update_restart("launch_installer", version.get().map(String::as_str));
        });
        (builder, target_version)
    };
    let updater = builder
        .build()
        .map_err(|err| format!("初始化更新器失败: {err}"))?;
    let update = updater
        .check()
        .await
        .map_err(|err| format!("检查更新失败: {err}"))?;
    #[cfg(windows)]
    if let Some(update) = &update {
        target_version.get_or_init(|| update.version.clone());
    }
    Ok(update)
}

fn dev_mode_update_result() -> Value {
    json!({
        "ok": true,
        "has_update": false,
        "current_version": env!("CARGO_PKG_VERSION"),
        "remote_version": env!("CARGO_PKG_VERSION"),
        "dev_mode": true,
        "message": "开发模式不支持在线更新，请使用安装版测试"
    })
}

struct PendingUpdate {
    update: Update,
    bytes: Option<Vec<u8>>,
}

type PendingUpdateData = Option<(Update, Option<Vec<u8>>)>;

#[derive(Default)]
pub(crate) struct UpdateRuntime {
    pending: Mutex<Option<PendingUpdate>>,
    #[cfg(windows)]
    launching_installer: Arc<AtomicBool>,
}

fn clear_pending_update(runtime: &UpdateRuntime) {
    if let Ok(mut pending) = runtime.pending.lock() {
        *pending = None;
    }
}

fn store_pending_update(runtime: &UpdateRuntime, update: Update, bytes: Option<Vec<u8>>) {
    if let Ok(mut pending) = runtime.pending.lock() {
        *pending = Some(PendingUpdate { update, bytes });
    }
}

fn read_pending_update(runtime: &UpdateRuntime) -> Result<PendingUpdateData, String> {
    runtime
        .pending
        .lock()
        .map_err(|_| "更新状态锁异常".to_string())
        .map(|pending| {
            pending
                .as_ref()
                .map(|item| (item.update.clone(), item.bytes.clone()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_error_records_stage_platform_version_and_original_error() {
        let error = "fixture: access denied";
        log_install_error("launch_installer", Some("9.9.9"), error);
        let entries = crate::app_log::get_dev_log_entries();
        assert!(entries.as_array().unwrap().iter().any(|entry| {
            entry["level"] == "error"
                && entry["details"]["event"] == "app_update_install_error"
                && entry["details"]["details"]
                    == json!({
                        "stage": "launch_installer",
                        "targetVersion": "9.9.9",
                        "platform": std::env::consts::OS,
                        "error": error
                    })
        }));
    }

    #[test]
    fn installation_blocks_quit_and_duplicate_installs_until_the_guard_drops() {
        let app = AppRuntime::default();
        let attempt = || -> Result<(), String> {
            let _guard = UpdateInstallGuard::acquire(&app)?;
            assert!(!app.try_begin_quit("tray"));
            assert!(!app.try_begin_quit("native"));
            assert!(!app.is_quitting.load(Ordering::SeqCst));
            assert_eq!(
                UpdateInstallGuard::acquire(&app).err().as_deref(),
                Some("正在安装更新")
            );
            assert!(app.is_installing_update.load(Ordering::SeqCst));
            install_pending_update(&UpdateRuntime::default())?;
            Ok(())
        };
        assert_eq!(attempt(), Err("更新尚未下载完成".to_string()));
        assert!(!app.is_installing_update.load(Ordering::SeqCst));
        assert!(!app.is_quitting.load(Ordering::SeqCst));

        let guard = UpdateInstallGuard::acquire(&app).unwrap();
        drop(guard);
        assert!(!app.is_installing_update.load(Ordering::SeqCst));
        assert!(app.try_begin_quit("tray"));
        assert!(app.is_quitting.load(Ordering::SeqCst));
        assert!(UpdateInstallGuard::acquire(&app).is_err());
        assert!(!app.is_installing_update.load(Ordering::SeqCst));
    }

    #[test]
    fn install_pending_update_rejects_missing_download() {
        let runtime = UpdateRuntime::default();
        assert_eq!(
            install_pending_update(&runtime),
            Err("更新尚未下载完成".to_string())
        );
    }
}
