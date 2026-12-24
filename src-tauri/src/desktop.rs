use crate::{
    app_log::{log_event, log_event_once},
    atomic_file::write_file_atomically,
    json_util::{bool_field, string_field},
    paths::{app_data_dir, ensure_parent_dir},
    settings::{read_settings_value, update_settings_value},
};
use serde_json::{json, Value};
use std::{
    fs,
    io::ErrorKind,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex, MutexGuard,
    },
    thread,
    time::Duration as StdDuration,
};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, CloseRequestApi, Emitter, Manager, PhysicalSize, Size, Webview, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_autostart::ManagerExt as AutoStartManagerExt;
use time::OffsetDateTime;

const MAIN_WINDOW_LABEL: &str = "main";
const MAIN_WINDOW_ACTIVITY_EVENT: &str = "main-window-activity";

#[tauri::command]
pub(crate) fn get_main_window_activity(app: tauri::AppHandle) -> serde_json::Value {
    main_window_activity_payload(current_main_window_activity(&app))
}

#[tauri::command]
pub(crate) async fn open_dev_log_window(
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    open_dev_log_window_impl(app)
}

#[tauri::command]
pub(crate) async fn hide_dev_log_window(
    app: tauri::AppHandle,
) -> Result<serde_json::Value, String> {
    hide_dev_log_window_impl(app)
}

pub(crate) const AUTO_START_LAUNCH_ARG: &str = "--codex-switch-autostart";

const DEV_AUTO_START_UNSUPPORTED_MESSAGE: &str = "开发模式不支持开机自启，请使用安装后的正式版本。";

fn system_auto_start_supported() -> bool {
    !cfg!(debug_assertions)
}

fn validate_system_auto_start_for_mode(enabled: bool, supported: bool) -> Result<(), String> {
    if enabled && !supported {
        return Err(DEV_AUTO_START_UNSUPPORTED_MESSAGE.to_string());
    }
    Ok(())
}

pub(crate) fn validate_system_auto_start(enabled: bool) -> Result<(), String> {
    validate_system_auto_start_for_mode(enabled, system_auto_start_supported())
}

pub(crate) fn sync_system_auto_start(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let autolaunch = app.autolaunch();
    if enabled {
        if let Err(err) = validate_system_auto_start(enabled) {
            if autolaunch
                .is_enabled()
                .map_err(|err| format!("检查开机自启状态失败: {err}"))?
            {
                autolaunch
                    .disable()
                    .map_err(|err| format!("关闭开机自启失败: {err}"))?;
            }
            return Err(err);
        }
        autolaunch
            .enable()
            .map_err(|err| format!("启用开机自启失败: {err}"))
    } else if autolaunch
        .is_enabled()
        .map_err(|err| format!("检查开机自启状态失败: {err}"))?
    {
        autolaunch
            .disable()
            .map_err(|err| format!("关闭开机自启失败: {err}"))
    } else {
        Ok(())
    }
}

pub(crate) fn sync_system_auto_start_from_settings(app: &AppHandle) -> Result<(), String> {
    let settings = read_settings_value()?;
    sync_system_auto_start(app, bool_field(&settings, "auto_start"))
}

#[derive(Default)]
pub(crate) struct AppRuntime {
    // The UI thread and the async command must not both observe an idle app and proceed.
    // Hold this only while changing the two flags, never during installation.
    exit_transition: Mutex<()>,
    pub(super) is_quitting: AtomicBool,
    pub(super) is_installing_update: AtomicBool,
    pub(crate) window_state_save_generation: AtomicU64,
    pub(crate) window_state_save_worker_running: AtomicBool,
    pub(super) main_window_visible: AtomicBool,
    pub(super) main_window_minimized: AtomicBool,
    pub(super) main_window_focused: AtomicBool,
    pub(super) pending_main_window_maximize: AtomicBool,
}

impl AppRuntime {
    pub(super) fn lock_exit_transition(&self) -> Result<MutexGuard<'_, ()>, String> {
        self.exit_transition.lock().map_err(|err| {
            log_event(
                "app_exit_transition_error",
                json!({ "error": err.to_string() }),
            );
            "应用退出状态锁异常".to_string()
        })
    }

    pub(super) fn try_begin_quit(&self, trigger: &str) -> bool {
        let Ok(transition) = self.lock_exit_transition() else {
            return false;
        };
        if !self.is_installing_update.load(Ordering::SeqCst) {
            self.is_quitting.store(true, Ordering::SeqCst);
            return true;
        }
        drop(transition);
        log_event(
            "app_update_quit_skipped",
            json!({ "trigger": trigger, "reason": "installing_update" }),
        );
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MainWindowActivity {
    visible: bool,
    focused: bool,
}

fn resolve_main_window_activity(
    visible: bool,
    minimized: bool,
    focused: bool,
) -> MainWindowActivity {
    let effective_visible = visible && !minimized;
    MainWindowActivity {
        visible: effective_visible,
        focused: effective_visible && focused,
    }
}

fn current_main_window_activity(app: &AppHandle) -> MainWindowActivity {
    let runtime = app.state::<AppRuntime>();
    resolve_main_window_activity(
        runtime.main_window_visible.load(Ordering::SeqCst),
        runtime.main_window_minimized.load(Ordering::SeqCst),
        runtime.main_window_focused.load(Ordering::SeqCst),
    )
}

fn main_window_activity_payload(activity: MainWindowActivity) -> Value {
    json!({
        "visible": activity.visible,
        "focused": activity.focused
    })
}

fn emit_main_window_activity(app: &AppHandle, activity: MainWindowActivity) {
    let _ = app.emit_to(
        MAIN_WINDOW_LABEL,
        MAIN_WINDOW_ACTIVITY_EVENT,
        main_window_activity_payload(activity),
    );
}

fn set_webview_window_content_visible(window: &WebviewWindow, visible: bool) -> Result<(), String> {
    let webview: &Webview = window.as_ref();
    if visible {
        webview
            .show()
            .map_err(|err| format!("显示 WebView 失败: {err}"))
    } else {
        webview
            .hide()
            .map_err(|err| format!("隐藏 WebView 失败: {err}"))
    }
}

fn set_window_webviews_visible(window: &tauri::Window, visible: bool) -> Result<(), String> {
    for webview in window.webviews() {
        if visible {
            webview
                .show()
                .map_err(|err| format!("显示 WebView 失败: {err}"))?;
        } else {
            webview
                .hide()
                .map_err(|err| format!("隐藏 WebView 失败: {err}"))?;
        }
    }
    Ok(())
}

fn log_window_visibility_error(trigger: &str, error: String) {
    log_event_once(
        "window_visibility_error",
        json!({ "trigger": trigger, "error": error }),
    );
}

const TRAY_SHOW_MAIN_WINDOW_ID: &str = "tray-show-main-window";

const TRAY_QUIT_ID: &str = "tray-quit";

const UPDATE_RESTART_MARKER: &str = ".show-window-after-update-restart";
const UPDATE_RESTART_TTL_SECONDS: i64 = 10 * 60;

fn write_update_restart_marker(path: &Path, timestamp: i64) -> Result<(), String> {
    ensure_parent_dir(path)?;
    write_file_atomically(path, timestamp.to_string().as_bytes())
}

pub(super) fn mark_update_restart() {
    let result = app_data_dir().and_then(|dir| {
        write_update_restart_marker(
            &dir.join(UPDATE_RESTART_MARKER),
            OffsetDateTime::now_utc().unix_timestamp(),
        )
    });
    if let Err(err) = result {
        log_event(
            "app_update_restart_marker_error",
            json!({ "stage": "write", "error": err }),
        );
    }
}

fn remove_update_restart_marker(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("删除更新重启标记失败 {}: {err}", path.display())),
    }
}

#[cfg(windows)]
pub(super) fn cancel_update_restart() {
    if let Err(err) = app_data_dir()
        .and_then(|dir| remove_update_restart_marker(&dir.join(UPDATE_RESTART_MARKER)))
    {
        log_event(
            "app_update_restart_marker_error",
            json!({ "stage": "cancel", "error": err }),
        );
    }
}

fn consume_update_restart_marker(path: &Path) -> Result<bool, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("读取更新重启标记失败 {}: {err}", path.display())),
    };
    remove_update_restart_marker(path)?;
    let timestamp = text
        .parse::<i64>()
        .map_err(|err| format!("更新重启标记时间戳无效: {err}"))?;
    let age = OffsetDateTime::now_utc()
        .unix_timestamp()
        .saturating_sub(timestamp);
    Ok((0..UPDATE_RESTART_TTL_SECONDS).contains(&age))
}

fn request_app_quit(app: &AppHandle) {
    if app.state::<AppRuntime>().try_begin_quit("tray") {
        app.exit(0);
    }
}

#[cfg(not(windows))]
pub(crate) fn request_app_restart(app: &AppHandle) {
    app.state::<AppRuntime>()
        .is_quitting
        .store(true, Ordering::SeqCst);
    app.request_restart();
}

pub(crate) fn setup_tray(app: &AppHandle) -> Result<(), String> {
    let show_item = MenuItem::with_id(
        app,
        TRAY_SHOW_MAIN_WINDOW_ID,
        "显示主窗口",
        true,
        None::<&str>,
    )
    .map_err(|err| format!("创建托盘菜单失败: {err}"))?;
    let quit_item = MenuItem::with_id(app, TRAY_QUIT_ID, "退出", true, None::<&str>)
        .map_err(|err| format!("创建托盘菜单失败: {err}"))?;
    let menu = Menu::with_items(app, &[&show_item, &quit_item])
        .map_err(|err| format!("创建托盘菜单失败: {err}"))?;

    app.on_menu_event(|app, event| match event.id().as_ref() {
        TRAY_SHOW_MAIN_WINDOW_ID => focus_main_window(app),
        TRAY_QUIT_ID => request_app_quit(app),
        _ => {}
    });

    let icon = Image::from_bytes(include_bytes!("../../build/icon.png"))
        .map_err(|err| format!("加载托盘图标失败: {err}"))?;
    TrayIconBuilder::new()
        .icon(icon)
        .tooltip("Codex Switch")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => focus_main_window(tray.app_handle()),
            _ => {}
        })
        .build(app)
        .map_err(|err| format!("创建托盘图标失败: {err}"))?;
    Ok(())
}

const WINDOW_STATE_PERSIST_DEBOUNCE_MS: u64 = 800;

fn main_window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(MAIN_WINDOW_LABEL)
}

fn dev_log_window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("dev-log")
}

fn dev_log_webview_url(app: &AppHandle) -> WebviewUrl {
    if cfg!(debug_assertions) {
        if let Some(dev_url) = app.config().build.dev_url.as_ref() {
            let mut url = dev_url.clone();
            url.set_query(Some("window=dev-log"));
            return WebviewUrl::External(url);
        }
    }

    WebviewUrl::App("index.html".into())
}

fn restore_window_activity(
    runtime: &AppRuntime,
    unminimize: impl FnOnce() -> Result<(), String>,
    show: impl FnOnce() -> Result<(), String>,
    focus: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    match unminimize() {
        Ok(()) => runtime.main_window_minimized.store(false, Ordering::SeqCst),
        Err(err) => log_window_visibility_error("unminimize", err),
    }
    show()?;
    runtime.main_window_visible.store(true, Ordering::SeqCst);
    match focus() {
        Ok(()) => runtime.main_window_focused.store(true, Ordering::SeqCst),
        Err(err) => log_window_visibility_error("set_focus", err),
    }
    Ok(())
}

fn show_main_window(app: &AppHandle, window: &WebviewWindow) -> Result<(), String> {
    let runtime = app.state::<AppRuntime>();
    let unminimize = || {
        if window
            .is_minimized()
            .map_err(|err| format!("读取最小化状态失败: {err}"))?
        {
            window
                .unminimize()
                .map_err(|err| format!("恢复主窗口失败: {err}"))?;
        }
        Ok(())
    };
    let show = || {
        window
            .show()
            .map_err(|err| format!("显示主窗口失败: {err}"))?;
        set_webview_window_content_visible(window, true)
    };
    let focus = || {
        if runtime
            .pending_main_window_maximize
            .swap(false, Ordering::SeqCst)
        {
            if let Err(err) = window.maximize() {
                log_window_visibility_error(
                    "restore_maximize",
                    format!("恢复窗口最大化状态失败: {err}"),
                );
            }
        }
        window
            .set_focus()
            .map_err(|err| format!("聚焦主窗口失败: {err}"))
    };
    let result = restore_window_activity(&runtime, unminimize, show, focus);
    emit_main_window_activity(app, current_main_window_activity(app));
    result
}

fn hide_main_window(app: &AppHandle, window: &WebviewWindow) -> Result<(), String> {
    let runtime = app.state::<AppRuntime>();
    runtime.main_window_visible.store(false, Ordering::SeqCst);
    runtime.main_window_minimized.store(false, Ordering::SeqCst);
    runtime.main_window_focused.store(false, Ordering::SeqCst);
    emit_main_window_activity(app, current_main_window_activity(app));
    set_webview_window_content_visible(window, false)?;
    window
        .hide()
        .map_err(|err| format!("收起启动窗口失败: {err}"))?;
    Ok(())
}

pub(crate) fn focus_main_window(app: &AppHandle) {
    let Some(window) = main_window(app) else {
        return;
    };
    if let Err(err) = show_main_window(app, &window) {
        log_window_visibility_error("focus_main_window", err);
    }
}

fn open_dev_log_window_impl(app: AppHandle) -> Result<Value, String> {
    if !cfg!(debug_assertions) {
        return Ok(json!({
            "ok": false,
            "message": "开发日志仅在开发版本可用"
        }));
    }

    if let Some(window) = dev_log_window(&app) {
        if window.is_minimized().unwrap_or(false) {
            let _ = window.unminimize();
        }
        window
            .show()
            .map_err(|err| format!("显示开发日志窗口失败: {err}"))?;
        set_webview_window_content_visible(&window, true)
            .map_err(|err| format!("显示开发日志窗口失败: {err}"))?;
        window
            .set_focus()
            .map_err(|err| format!("聚焦开发日志窗口失败: {err}"))?;
        return Ok(json!({ "ok": true, "reused": true }));
    }

    WebviewWindowBuilder::new(&app, "dev-log", dev_log_webview_url(&app))
        .title("开发日志")
        .inner_size(920.0, 560.0)
        .min_inner_size(520.0, 320.0)
        .resizable(true)
        .initialization_script("window.__CODEX_SWITCH_WINDOW_LABEL = 'dev-log';")
        .build()
        .map_err(|err| format!("打开开发日志窗口失败: {err}"))?;

    Ok(json!({ "ok": true, "reused": false }))
}

fn hide_dev_log_window_impl(app: AppHandle) -> Result<Value, String> {
    if let Some(window) = dev_log_window(&app) {
        set_webview_window_content_visible(&window, false)
            .map_err(|err| format!("隐藏开发日志窗口失败: {err}"))?;
        window
            .hide()
            .map_err(|err| format!("隐藏开发日志窗口失败: {err}"))?;
    }
    Ok(json!({ "ok": true }))
}

pub(crate) fn restore_main_window_state(app: &AppHandle) -> Result<(), String> {
    let Some(window) = main_window(app) else {
        return Ok(());
    };
    let settings = read_settings_value()?;
    let bounds = settings.get("window_bounds").unwrap_or(&Value::Null);
    let width = bounds.get("width").and_then(Value::as_u64).unwrap_or(0);
    let height = bounds.get("height").and_then(Value::as_u64).unwrap_or(0);
    if width > 0 && height > 0 {
        let width = width.min(u32::MAX as u64) as u32;
        let height = height.min(u32::MAX as u64) as u32;
        window
            .set_size(Size::Physical(PhysicalSize::new(width, height)))
            .map_err(|err| format!("恢复窗口尺寸失败: {err}"))?;
    }
    // Applying maximize on Windows sends SW_MAXIMIZE, which reveals a hidden window. Defer it
    // until show_main_window runs so tray-only autostart stays hidden.
    app.state::<AppRuntime>()
        .pending_main_window_maximize
        .store(
            bool_field(&settings, "window_is_maximized"),
            Ordering::SeqCst,
        );
    Ok(())
}

fn should_start_hidden(
    args: &[String],
    marker: &Path,
    read_settings: impl FnOnce() -> Result<Value, String>,
) -> Result<bool, String> {
    // Consume the marker on every launch, even if the installer dropped the autostart argument.
    match consume_update_restart_marker(marker) {
        Ok(true) => return Ok(false),
        Ok(false) => {}
        Err(err) => log_event(
            "app_update_restart_marker_error",
            json!({ "stage": "consume", "error": err }),
        ),
    }
    if !args.iter().any(|arg| arg == AUTO_START_LAUNCH_ARG) {
        return Ok(false);
    }
    let settings = read_settings()?;
    Ok(string_field(&settings, "auto_start_launch_mode") == "tray")
}

pub(crate) fn apply_main_window_startup_behavior(
    app: &AppHandle,
    args: &[String],
) -> Result<(), String> {
    let Some(window) = main_window(app) else {
        return Ok(());
    };
    let hidden = app_data_dir().and_then(|dir| {
        should_start_hidden(args, &dir.join(UPDATE_RESTART_MARKER), read_settings_value)
    });
    match hidden {
        Ok(true) => hide_main_window(app, &window),
        Ok(false) => show_main_window(app, &window)
            .inspect_err(|err| log_window_visibility_error("startup_show", err.clone())),
        Err(err) => {
            if let Err(show_err) = show_main_window(app, &window) {
                log_window_visibility_error("startup_show_fallback", show_err);
            }
            Err(err)
        }
    }
}

fn persist_main_window_state(window: &tauri::Window) -> Result<(), String> {
    if !window
        .app_handle()
        .state::<AppRuntime>()
        .main_window_visible
        .load(Ordering::SeqCst)
        || window.is_minimized().unwrap_or(false)
    {
        return Ok(());
    }
    let maximized = window.is_maximized().unwrap_or(false);
    if maximized {
        update_settings_value(&json!({ "window_is_maximized": true }))?;
        return Ok(());
    }

    let size = window
        .inner_size()
        .map_err(|err| format!("读取窗口尺寸失败: {err}"))?;
    update_settings_value(&json!({
        "window_bounds": {
            "width": size.width,
            "height": size.height
        },
        "window_is_maximized": false
    }))?;
    Ok(())
}

fn schedule_main_window_state_persist(window: &tauri::Window) {
    let app = window.app_handle().clone();
    let window = window.clone();
    let runtime = app.state::<AppRuntime>();
    runtime
        .window_state_save_generation
        .fetch_add(1, Ordering::SeqCst);
    if runtime
        .window_state_save_worker_running
        .swap(true, Ordering::SeqCst)
    {
        return;
    }

    thread::spawn(move || {
        let runtime = app.state::<AppRuntime>();
        loop {
            let observed = runtime.window_state_save_generation.load(Ordering::SeqCst);
            thread::sleep(StdDuration::from_millis(WINDOW_STATE_PERSIST_DEBOUNCE_MS));
            if runtime.window_state_save_generation.load(Ordering::SeqCst) != observed {
                continue;
            }
            if let Err(err) = persist_main_window_state(&window) {
                log_window_state_save_error("resize", err);
            }
            runtime
                .window_state_save_worker_running
                .store(false, Ordering::SeqCst);
            if runtime.window_state_save_generation.load(Ordering::SeqCst) == observed {
                break;
            }
            if runtime
                .window_state_save_worker_running
                .swap(true, Ordering::SeqCst)
            {
                break;
            }
        }
    });
}

fn sync_main_window_minimized_state(window: &tauri::Window) {
    let app = window.app_handle();
    let runtime = app.state::<AppRuntime>();
    let minimized = window.is_minimized().unwrap_or(false);
    let was_minimized = runtime
        .main_window_minimized
        .swap(minimized, Ordering::SeqCst);
    if minimized == was_minimized {
        return;
    }
    if minimized {
        runtime.main_window_focused.store(false, Ordering::SeqCst);
        emit_main_window_activity(app, current_main_window_activity(app));
        if let Err(err) = set_window_webviews_visible(window, false) {
            log_window_visibility_error("minimize_hide_webview", err);
        }
        return;
    }
    if runtime.main_window_visible.load(Ordering::SeqCst) {
        if let Err(err) = set_window_webviews_visible(window, true) {
            log_window_visibility_error("restore_show_webview", err);
        }
        runtime
            .main_window_focused
            .store(window.is_focused().unwrap_or(false), Ordering::SeqCst);
        emit_main_window_activity(app, current_main_window_activity(app));
    }
}

fn handle_main_window_focus(window: &tauri::Window, focused: bool) {
    sync_main_window_minimized_state(window);
    let app = window.app_handle();
    let runtime = app.state::<AppRuntime>();
    let effective_focused = focused
        && runtime.main_window_visible.load(Ordering::SeqCst)
        && !runtime.main_window_minimized.load(Ordering::SeqCst);
    let prev_focused = runtime
        .main_window_focused
        .swap(effective_focused, Ordering::SeqCst);
    if effective_focused != prev_focused {
        emit_main_window_activity(app, current_main_window_activity(app));
    }
}

pub(crate) fn handle_main_window_event(window: &tauri::Window, event: &WindowEvent) {
    if window.label() != MAIN_WINDOW_LABEL {
        return;
    }
    match event {
        WindowEvent::Resized(_) => {
            sync_main_window_minimized_state(window);
            if window
                .app_handle()
                .state::<AppRuntime>()
                .main_window_visible
                .load(Ordering::SeqCst)
            {
                schedule_main_window_state_persist(window);
            }
        }
        WindowEvent::Focused(focused) => handle_main_window_focus(window, *focused),
        WindowEvent::CloseRequested { api, .. } => handle_main_window_close(window, api),
        _ => {}
    }
}

/// Resizing saves repeatedly, so one lasting cause (for example an unwritable settings.json) is
/// recorded once per run and trigger instead of on every resize.
fn log_window_state_save_error(trigger: &str, error: String) {
    log_event_once(
        "window_state_save_error",
        json!({ "trigger": trigger, "error": error }),
    );
}

fn handle_main_window_close(window: &tauri::Window, api: &CloseRequestApi) {
    if let Err(err) = persist_main_window_state(window) {
        log_window_state_save_error("close", err);
    }

    let app = window.app_handle().clone();
    if app.state::<AppRuntime>().is_quitting.load(Ordering::SeqCst) {
        return;
    }
    api.prevent_close();
    let runtime = app.state::<AppRuntime>();
    runtime.main_window_visible.store(false, Ordering::SeqCst);
    runtime.main_window_minimized.store(false, Ordering::SeqCst);
    runtime.main_window_focused.store(false, Ordering::SeqCst);
    emit_main_window_activity(&app, current_main_window_activity(&app));
    if let Err(err) = set_window_webviews_visible(window, false) {
        log_window_visibility_error("close_hide_webview", err);
    }
    if let Err(err) = window.hide() {
        log_window_visibility_error("close_hide_window", format!("隐藏主窗口失败: {err}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_window_activity_only_records_successful_steps() {
        let app = AppRuntime::default();
        app.main_window_minimized.store(true, Ordering::SeqCst);
        let failed = || Err("fixture window error".to_string());
        let succeeded = || Ok(());

        let error = restore_window_activity(&app, failed, failed, || {
            panic!("cannot focus a hidden window")
        });
        assert_eq!(error, Err("fixture window error".to_string()));
        assert!(app.main_window_minimized.load(Ordering::SeqCst));
        assert!(!app.main_window_visible.load(Ordering::SeqCst));
        assert!(!app.main_window_focused.load(Ordering::SeqCst));

        restore_window_activity(&app, succeeded, succeeded, failed).unwrap();
        assert!(!app.main_window_minimized.load(Ordering::SeqCst));
        assert!(app.main_window_visible.load(Ordering::SeqCst));
        assert!(!app.main_window_focused.load(Ordering::SeqCst));

        restore_window_activity(&app, succeeded, succeeded, succeeded).unwrap();
        assert!(app.main_window_focused.load(Ordering::SeqCst));
    }

    #[test]
    fn update_restart_overrides_tray_autostart_once_and_discards_expired_markers() {
        let marker = std::env::temp_dir().join(format!(
            "codex-switch-restart-marker-{}",
            std::process::id()
        ));
        let args = [AUTO_START_LAUNCH_ARG.to_string()];
        let tray = || Ok(json!({ "auto_start_launch_mode": "tray" }));
        let hidden = || should_start_hidden(&args, &marker, tray).unwrap();
        let now = OffsetDateTime::now_utc().unix_timestamp();

        write_update_restart_marker(&marker, now).unwrap();
        assert!(!hidden());
        assert!(!marker.exists());
        assert!(hidden());

        write_update_restart_marker(&marker, now - UPDATE_RESTART_TTL_SECONDS).unwrap();
        assert!(hidden());
        assert!(!marker.exists());

        write_update_restart_marker(&marker, now).unwrap();
        assert!(!should_start_hidden(&[], &marker, tray).unwrap());
        assert!(hidden());
    }

    #[test]
    fn validate_system_auto_start_rejects_enabled_in_dev_mode() {
        assert_eq!(
            validate_system_auto_start_for_mode(true, false),
            Err(DEV_AUTO_START_UNSUPPORTED_MESSAGE.to_string())
        );
    }

    #[test]
    fn validate_system_auto_start_allows_disabled_in_dev_mode() {
        assert_eq!(validate_system_auto_start_for_mode(false, false), Ok(()));
    }

    #[test]
    fn validate_system_auto_start_allows_enabled_in_supported_mode() {
        assert_eq!(validate_system_auto_start_for_mode(true, true), Ok(()));
    }

    #[test]
    fn resolve_main_window_activity_clears_focus_when_hidden_or_minimized() {
        assert_eq!(
            resolve_main_window_activity(false, false, true),
            MainWindowActivity {
                visible: false,
                focused: false
            }
        );
        assert_eq!(
            resolve_main_window_activity(true, true, true),
            MainWindowActivity {
                visible: false,
                focused: false
            }
        );
        assert_eq!(
            resolve_main_window_activity(true, false, false),
            MainWindowActivity {
                visible: true,
                focused: false
            }
        );
        assert_eq!(
            resolve_main_window_activity(true, false, true),
            MainWindowActivity {
                visible: true,
                focused: true
            }
        );
    }
}
