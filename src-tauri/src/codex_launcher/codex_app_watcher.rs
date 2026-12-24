use super::{
    ide_snapshot::{codex_desktop_display_name, codex_instance_pids, detect_ide_app, ProcessLink},
    process_control::root_pids,
};
use crate::app_log::{log_event, log_event_once};
use crate::paths::codex_app_instances_dir;
use crate::time_util::now_string;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    thread,
    time::{Duration as StdDuration, Instant},
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

const WATCHER_INTERVAL_MS: u64 = 5_000;
const PROCESS_CACHE_MAX_AGE: StdDuration = StdDuration::from_secs(6);
const PENDING_RELAUNCH_TTL_MS: u64 = 30_000;
const SUPPRESSED_OPEN_TTL_MS: u64 = 30_000;
const OPEN_ABSENCE_RESET_MS: u64 = 3_000;
const OPEN_RECONCILE_INTERVAL_MS: u64 = 60_000;
const WATCHER_RESTART_DELAY_MS: u64 = 1_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexProcess {
    pub(crate) pid: u64,
    parent_pid: u64,
    started_at: u64,
    pub(crate) executable_path: String,
    pub(crate) command_line: String,
}

#[derive(Default)]
pub(crate) struct CodexAppOpenOutcome {
    pub(crate) relaunch_expected: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CodexAppOpenSignature {
    root_processes: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, Default)]
struct CodexAppWatcherSnapshot {
    captured_at: String,
    captured_instant: Option<Instant>,
    processes: Vec<CodexProcess>,
    error: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ExpectedCodexAppOpen {
    executables: Vec<String>,
    source: String,
    until: Option<Instant>,
}

#[derive(Clone, Debug, Default)]
struct SuppressedCodexAppOpen {
    count: usize,
    source: String,
    until: Option<Instant>,
}

static CURRENT_CODEX_APP_PROCESSES: OnceLock<Mutex<CodexAppWatcherSnapshot>> = OnceLock::new();
static EXPECTED_CODEX_APP_OPEN: OnceLock<Mutex<ExpectedCodexAppOpen>> = OnceLock::new();
static SUPPRESSED_CODEX_APP_OPENS: OnceLock<Mutex<SuppressedCodexAppOpen>> = OnceLock::new();
static AUTOMATIC_OPEN_DISABLED: AtomicBool = AtomicBool::new(false);

pub(super) fn disable_automatic_codex_app_open() {
    AUTOMATIC_OPEN_DISABLED.store(true, Ordering::SeqCst);
}

fn current_codex_app_processes_state() -> &'static Mutex<CodexAppWatcherSnapshot> {
    CURRENT_CODEX_APP_PROCESSES.get_or_init(|| Mutex::new(CodexAppWatcherSnapshot::default()))
}

fn expected_codex_app_open_state() -> &'static Mutex<ExpectedCodexAppOpen> {
    EXPECTED_CODEX_APP_OPEN.get_or_init(|| Mutex::new(ExpectedCodexAppOpen::default()))
}

fn suppressed_codex_app_open_state() -> &'static Mutex<SuppressedCodexAppOpen> {
    SUPPRESSED_CODEX_APP_OPENS.get_or_init(|| Mutex::new(SuppressedCodexAppOpen::default()))
}

// `support` is the desktop compatibility status. The caller supplies it so that the watcher does
// not depend on the instance manager, which itself drives the watcher.
pub(crate) fn current_codex_app_processes_value(support: &Value) -> Result<Value, String> {
    let needs_refresh = {
        let snapshot = current_codex_app_processes_state()
            .lock()
            .map_err(|_| "Codex watcher 状态锁异常".to_string())?;
        !snapshot_is_fresh(snapshot.captured_instant, PROCESS_CACHE_MAX_AGE)
    };
    if needs_refresh {
        match running_codex_processes() {
            Ok(processes) => update_current_codex_app_processes(processes, None),
            Err(err) => update_current_codex_app_processes(Vec::new(), Some(err)),
        }
    }
    let snapshot = current_codex_app_processes_state()
        .lock()
        .map_err(|_| "Codex watcher 状态锁异常".to_string())?
        .clone();
    let pids = codex_root_pids(&snapshot.processes);
    let all_pids = codex_pids(&snapshot.processes);
    let entries = snapshot
        .processes
        .iter()
        .map(|process| {
            json!({
                "pid": process.pid,
                "parentPid": process.parent_pid,
                "startedAt": process.started_at,
                "name": executable_name(&process.executable_path),
                "executablePath": process.executable_path,
                "kind": "codex",
                "displayName": codex_desktop_display_name(&process.executable_path)
            })
        })
        .collect::<Vec<_>>();

    Ok(json!({
        "capturedAt": if snapshot.captured_at.is_empty() { now_string() } else { snapshot.captured_at },
        "pids": pids,
        "allPids": all_pids,
        "processCount": snapshot.processes.len(),
        "entries": entries,
        "error": snapshot.error,
        "compatibilityStatus": support.get("status").cloned().unwrap_or(Value::Null),
        "supported": support.get("supported").cloned().unwrap_or(Value::Bool(false)),
        "requiresUpdate": support.get("requiresUpdate").cloned().unwrap_or(Value::Bool(false)),
        "compatibilityMessage": support.get("message").cloned().unwrap_or(Value::Null),
        "installedExecutable": support.get("executable").cloned().unwrap_or(Value::Null)
    }))
}

pub(crate) fn refresh_current_codex_app_processes() -> Result<Vec<CodexProcess>, String> {
    let processes = running_codex_processes()?;
    update_current_codex_app_processes(processes.clone(), None);
    Ok(processes)
}

/// Reuses the watcher's latest scan while it is still fresh, avoiding duplicate full-system
/// process enumerations from 3-second UI polls while still refreshing when the watcher is not
/// running (e.g. dev preview) or right after launching an instance.
pub(crate) fn cached_or_refresh_codex_app_processes() -> Result<Vec<CodexProcess>, String> {
    {
        let snapshot = current_codex_app_processes_state()
            .lock()
            .map_err(|_| "Codex watcher 状态锁异常".to_string())?;
        if snapshot.error.is_none()
            && snapshot_is_fresh(snapshot.captured_instant, PROCESS_CACHE_MAX_AGE)
        {
            return Ok(snapshot.processes.clone());
        }
    }
    refresh_current_codex_app_processes()
}

pub(crate) fn invalidate_current_codex_app_processes_cache() {
    if let Ok(mut snapshot) = current_codex_app_processes_state().lock() {
        snapshot.captured_instant = None;
    }
}

fn snapshot_is_fresh(captured_instant: Option<Instant>, max_age: StdDuration) -> bool {
    captured_instant.is_some_and(|captured_at| captured_at.elapsed() <= max_age)
}

/// The default Codex's processes, without Codex Switch's standalone instances. Restarting,
/// taking over and syncing for a mode switch concern the default Codex only; an instance keeps
/// running with its own home and account.
pub(crate) fn default_codex_processes(
    processes: &[CodexProcess],
    instances_dir: &Path,
) -> Vec<CodexProcess> {
    let links = processes
        .iter()
        .map(|process| ProcessLink {
            pid: process.pid,
            parent_pid: process.parent_pid,
            started_at: process.started_at,
            command_line: &process.command_line,
        })
        .collect::<Vec<_>>();
    let instance_pids = codex_instance_pids(&links, instances_dir);
    processes
        .iter()
        .filter(|process| !instance_pids.contains(&process.pid))
        .cloned()
        .collect()
}

fn default_codex_root_processes_from(
    processes: &[CodexProcess],
    instances_dir: &Path,
) -> Vec<(u64, u64)> {
    codex_open_signature(&default_codex_processes(processes, instances_dir)).root_processes
}

pub(super) fn current_default_codex_root_processes() -> Vec<(u64, u64)> {
    let Ok(instances) = codex_app_instances_dir() else {
        return Vec::new();
    };
    let Ok(snapshot) = current_codex_app_processes_state().lock() else {
        return Vec::new();
    };
    default_codex_root_processes_from(&snapshot.processes, &instances)
}

pub(super) fn refresh_default_codex_root_processes() -> Result<Vec<(u64, u64)>, String> {
    let instances = codex_app_instances_dir()?;
    let processes = refresh_current_codex_app_processes()?;
    Ok(default_codex_root_processes_from(&processes, &instances))
}

pub(crate) fn refresh_default_codex_app_processes() -> Result<Vec<CodexProcess>, String> {
    let processes = refresh_current_codex_app_processes()?;
    Ok(default_codex_processes(
        &processes,
        &codex_app_instances_dir()?,
    ))
}

pub(crate) fn expect_codex_app_open_for_executables(executables: &[String]) {
    expect_codex_app_open_for_executables_from(executables, "expected_relaunch");
}

pub(crate) fn expect_app_command_codex_app_open_for_executables(executables: &[String]) {
    expect_codex_app_open_for_executables_from(executables, "app_command");
}

fn expect_codex_app_open_for_executables_from(executables: &[String], source: &str) {
    let keys = normalize_executable_keys(executables.iter().map(String::as_str));
    if keys.is_empty() {
        log_event(
            "codex_app_watcher_expect_open_skip",
            json!({ "reason": "empty_executables", "source": source }),
        );
        return;
    }
    if let Ok(mut expected) = expected_codex_app_open_state().lock() {
        expected.executables = keys;
        expected.source = source.to_string();
        expected.until = Some(Instant::now() + StdDuration::from_millis(PENDING_RELAUNCH_TTL_MS));
        log_event(
            "codex_app_watcher_expect_open_set",
            json!({
                "executables": expected.executables.clone(),
                "source": expected.source.clone(),
                "ttlMs": PENDING_RELAUNCH_TTL_MS
            }),
        );
    }
}

pub(crate) fn clear_expected_codex_app_open_for_executables(executables: &[String]) {
    let keys = normalize_executable_keys(executables.iter().map(String::as_str));
    if keys.is_empty() {
        return;
    }
    if let Ok(mut expected) = expected_codex_app_open_state().lock() {
        if expected.executables == keys {
            expected.executables.clear();
            expected.source.clear();
            expected.until = None;
            log_event(
                "codex_app_watcher_expect_open_cleared",
                json!({ "executables": keys }),
            );
        }
    }
}

pub(crate) fn suppress_next_codex_app_open_handler(source: &str) {
    if let Ok(mut suppressed) = suppressed_codex_app_open_state().lock() {
        suppressed.count = suppressed.count.saturating_add(1);
        suppressed.source = source.to_string();
        suppressed.until = Some(Instant::now() + StdDuration::from_millis(SUPPRESSED_OPEN_TTL_MS));
        log_event(
            "codex_app_watcher_suppress_open_set",
            json!({
                "source": suppressed.source.clone(),
                "count": suppressed.count,
                "ttlMs": SUPPRESSED_OPEN_TTL_MS
            }),
        );
    }
}

pub(crate) fn clear_suppressed_codex_app_open_handler(source: &str) {
    if let Ok(mut suppressed) = suppressed_codex_app_open_state().lock() {
        if suppressed.count == 0 || suppressed.source != source {
            return;
        }
        suppressed.count -= 1;
        if suppressed.count == 0 {
            suppressed.source.clear();
            suppressed.until = None;
        }
        log_event(
            "codex_app_watcher_suppress_open_cleared",
            json!({
                "source": source,
                "remaining": suppressed.count
            }),
        );
    }
}

pub(crate) fn start_codex_app_open_watcher<F, T>(on_open: F, on_tick: T)
where
    F: Fn(&[CodexProcess]) -> Result<CodexAppOpenOutcome, String> + Send + 'static,
    T: Fn() + Send + 'static,
{
    if !cfg!(any(windows, target_os = "macos")) {
        log_event(
            "codex_app_watcher_not_started",
            json!({ "reason": "unsupported_platform" }),
        );
        return;
    }

    log_event("codex_app_watcher_started", json!({}));
    thread::spawn(move || {
        // Shared with manual close failures; only restarting Codex Switch resets this latch.
        loop {
            let result = catch_unwind(AssertUnwindSafe(|| {
                watch_codex_app(&on_open, &on_tick, &AUTOMATIC_OPEN_DISABLED)
            }));
            disable_automatic_codex_app_open();
            let panic = result
                .err()
                .map(panic_payload_message)
                .unwrap_or_else(|| "Watcher 意外退出".to_string());
            log_event(
                "codex_app_watcher_panic_error",
                json!({
                    "error": panic,
                    "retry": false,
                    "disabledUntil": "codex_switch_restart",
                    "restartDelayMs": WATCHER_RESTART_DELAY_MS
                }),
            );
            thread::sleep(StdDuration::from_millis(WATCHER_RESTART_DELAY_MS));
        }
    });
}

fn watch_codex_app<F, T>(on_open: &F, on_tick: &T, automatic_open_disabled: &AtomicBool)
where
    F: Fn(&[CodexProcess]) -> Result<CodexAppOpenOutcome, String>,
    T: Fn(),
{
    let mut candidate_signature: Option<CodexAppOpenSignature> = None;
    let mut open_signature: Option<CodexAppOpenSignature> = None;
    let mut pending_relaunch_executables = Vec::<String>::new();
    let mut pending_relaunch_until: Option<Instant> = None;
    let mut open_absence_since: Option<Instant> = None;
    let mut baseline_current_processes = true;
    let mut last_open_handler_at = Instant::now();

    loop {
        let now = Instant::now();
        if until_expired(pending_relaunch_until, now) {
            pending_relaunch_executables.clear();
            pending_relaunch_until = None;
        }

        let processes = match running_codex_processes() {
            Ok(processes) => processes,
            Err(err) => {
                // Scanned every 5 s: one lasting cause is recorded once per run.
                log_event_once(
                    "codex_app_watcher_scan_error",
                    json!({ "error": err.clone() }),
                );
                update_current_codex_app_processes(Vec::new(), Some(err));
                candidate_signature = None;
                sleep_interval();
                continue;
            }
        };
        update_current_codex_app_processes(processes.clone(), None);
        on_tick();
        let processes = match codex_app_instances_dir() {
            Ok(instances_dir) => default_codex_processes(&processes, &instances_dir),
            Err(err) => {
                log_event_once("codex_app_watcher_scan_error", json!({ "error": err }));
                candidate_signature = None;
                sleep_interval();
                continue;
            }
        };

        if automatic_open_disabled.load(Ordering::SeqCst) {
            sleep_interval();
            continue;
        }

        if processes.is_empty() {
            candidate_signature = None;
            if pending_relaunch_executables.is_empty()
                && open_signature.is_some()
                && open_absence_elapsed(&mut open_absence_since, now)
            {
                log_event(
                    "codex_app_watcher_open_signature_reset",
                    json!({ "reason": "process_absence_elapsed" }),
                );
                open_signature = None;
            }
            if baseline_current_processes {
                log_event(
                    "codex_app_watcher_baseline_empty",
                    json!({ "reason": "no_processes_on_first_scan" }),
                );
                baseline_current_processes = false;
            }
            sleep_interval();
            continue;
        }

        open_absence_since = None;
        let signature = codex_open_signature(&processes);
        let executable_keys = codex_executable_keys(&processes);
        if let Some(expected_source) =
            take_expected_codex_app_open_source_if_matches(&executable_keys, now)
        {
            log_event(
                "codex_app_watcher_expected_open_matched",
                json!({
                    "action": "skip_on_open_handler",
                    "source": expected_source,
                    "signature": codex_open_signature_log_value(&signature),
                    "executables": executable_keys.clone(),
                    "processes": codex_processes_log_value(&processes)
                }),
            );
            open_signature = Some(signature.clone());
            last_open_handler_at = Instant::now();
            candidate_signature = None;
            sleep_interval();
            continue;
        }
        if !pending_relaunch_executables.is_empty()
            && executable_keys == pending_relaunch_executables
        {
            log_event(
                "codex_app_watcher_pending_relaunch_matched",
                json!({
                    "action": "mark_open_without_handler",
                    "signature": codex_open_signature_log_value(&signature),
                    "executables": executable_keys.clone()
                }),
            );
            open_signature = Some(signature.clone());
            last_open_handler_at = Instant::now();
            pending_relaunch_executables.clear();
            pending_relaunch_until = None;
        }

        if baseline_current_processes {
            log_event(
                "codex_app_watcher_baseline_existing_processes",
                json!({
                    "action": "set_open_signature_without_handler",
                    "signature": codex_open_signature_log_value(&signature),
                    "executables": executable_keys.clone(),
                    "processes": codex_processes_log_value(&processes)
                }),
            );
            candidate_signature = Some(signature.clone());
            open_signature = Some(signature.clone());
            pending_relaunch_executables.clear();
            pending_relaunch_until = None;
            open_absence_since = None;
            baseline_current_processes = false;
            last_open_handler_at = Instant::now();
            sleep_interval();
            continue;
        }

        let periodic_reconcile = should_periodically_reconcile(
            open_signature.as_ref(),
            &signature,
            last_open_handler_at.elapsed(),
        );
        if open_signature.as_ref() == Some(&signature) && !periodic_reconcile {
            candidate_signature = None;
            sleep_interval();
            continue;
        }

        if periodic_reconcile {
            log_event(
                "codex_app_watcher_periodic_reconcile",
                json!({
                    "signature": codex_open_signature_log_value(&signature),
                    "executables": executable_keys.clone(),
                    "processes": codex_processes_log_value(&processes),
                    "intervalMs": OPEN_RECONCILE_INTERVAL_MS
                }),
            );
        } else {
            if !confirm_open_candidate(&mut candidate_signature, &signature) {
                log_event(
                    "codex_app_watcher_open_candidate_seen",
                    json!({
                        "signature": codex_open_signature_log_value(&signature),
                        "executables": executable_keys.clone(),
                        "processes": codex_processes_log_value(&processes),
                        "graceMs": WATCHER_INTERVAL_MS
                    }),
                );
                sleep_interval();
                continue;
            }

            if let Some(source) = take_suppressed_codex_app_open_source(now) {
                log_event(
                    "codex_app_watcher_suppressed_open_matched",
                    json!({
                        "action": "skip_on_open_handler",
                        "source": source,
                        "signature": codex_open_signature_log_value(&signature),
                        "executables": executable_keys.clone(),
                        "processes": codex_processes_log_value(&processes)
                    }),
                );
                open_signature = Some(signature.clone());
                last_open_handler_at = Instant::now();
                candidate_signature = None;
                sleep_interval();
                continue;
            }
        }

        log_event(
            "codex_app_watcher_on_open_invoke",
            json!({
                "reason": if periodic_reconcile { "periodic_reconcile" } else { "new_process" },
                "signature": codex_open_signature_log_value(&signature),
                "executables": executable_keys.clone(),
                "processes": codex_processes_log_value(&processes)
            }),
        );
        match run_automatic_open_handler(on_open, &processes, automatic_open_disabled) {
            Some(outcome) if outcome.relaunch_expected => {
                open_signature = Some(signature.clone());
                last_open_handler_at = Instant::now();
                log_event(
                    "codex_app_watcher_on_open_finish",
                    json!({
                        "relaunchExpected": true,
                        "executables": executable_keys.clone()
                    }),
                );
                pending_relaunch_executables = executable_keys;
                pending_relaunch_until =
                    Some(Instant::now() + StdDuration::from_millis(PENDING_RELAUNCH_TTL_MS));
            }
            Some(_) => {
                open_signature = Some(signature.clone());
                last_open_handler_at = Instant::now();
                log_event(
                    "codex_app_watcher_on_open_finish",
                    json!({ "relaunchExpected": false }),
                );
            }
            None => {}
        }
        candidate_signature = None;

        sleep_interval();
    }
}

fn run_automatic_open_handler<F>(
    on_open: &F,
    processes: &[CodexProcess],
    disabled: &AtomicBool,
) -> Option<CodexAppOpenOutcome>
where
    F: Fn(&[CodexProcess]) -> Result<CodexAppOpenOutcome, String>,
{
    if disabled.load(Ordering::SeqCst) {
        return None;
    }
    let (event, error) = match catch_unwind(AssertUnwindSafe(|| on_open(processes))) {
        Ok(Ok(outcome)) => return Some(outcome),
        Ok(Err(error)) => ("codex_app_watcher_on_open_error", error),
        Err(payload) => (
            "codex_app_watcher_on_open_panic_error",
            panic_payload_message(payload),
        ),
    };
    disabled.store(true, Ordering::SeqCst);
    log_event(
        event,
        json!({
            "error": error,
            "retry": false,
            "disabledUntil": "codex_switch_restart",
            "processes": codex_processes_log_value(processes)
        }),
    );
    None
}

/// Processes grouped by executable. Codex runs a dozen processes from one executable, and
/// repeating the full WindowsApps path for each made up most of a log line.
pub(super) fn codex_processes_log_value(processes: &[CodexProcess]) -> Value {
    let mut groups: Vec<(&str, Vec<Value>)> = Vec::new();
    for process in processes {
        let entry = json!({
            "pid": process.pid,
            "parentPid": process.parent_pid,
            "startedAt": process.started_at
        });
        match groups
            .iter_mut()
            .find(|(path, _)| *path == process.executable_path)
        {
            Some((_, entries)) => entries.push(entry),
            None => groups.push((process.executable_path.as_str(), vec![entry])),
        }
    }
    Value::Array(
        groups
            .into_iter()
            .map(|(path, entries)| json!({ "executablePath": path, "processes": entries }))
            .collect(),
    )
}

fn codex_open_signature_log_value(signature: &CodexAppOpenSignature) -> Value {
    json!({
        "rootProcesses": signature
            .root_processes
            .iter()
            .map(|(pid, started_at)| json!({
                "pid": pid,
                "startedAt": started_at
            }))
            .collect::<Vec<_>>()
    })
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_string();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "未知 panic".to_string()
}

fn should_periodically_reconcile(
    open_signature: Option<&CodexAppOpenSignature>,
    current_signature: &CodexAppOpenSignature,
    elapsed: StdDuration,
) -> bool {
    open_signature == Some(current_signature)
        && elapsed >= StdDuration::from_millis(OPEN_RECONCILE_INTERVAL_MS)
}

// A new process set is handled only when the next scan, one watcher interval later, still sees
// the same root processes; the first sighting only records the candidate.
fn confirm_open_candidate(
    candidate_signature: &mut Option<CodexAppOpenSignature>,
    signature: &CodexAppOpenSignature,
) -> bool {
    if candidate_signature.as_ref() == Some(signature) {
        return true;
    }
    *candidate_signature = Some(signature.clone());
    false
}

fn sleep_interval() {
    thread::sleep(StdDuration::from_millis(WATCHER_INTERVAL_MS));
}

fn until_expired(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|deadline| now >= deadline)
}

fn open_absence_elapsed(absence_since: &mut Option<Instant>, now: Instant) -> bool {
    let started = *absence_since.get_or_insert(now);
    now.duration_since(started) >= StdDuration::from_millis(OPEN_ABSENCE_RESET_MS)
}

fn take_expected_codex_app_open_source_if_matches(
    executable_keys: &[String],
    now: Instant,
) -> Option<String> {
    let Ok(mut expected) = expected_codex_app_open_state().lock() else {
        return None;
    };
    if until_expired(expected.until, now) {
        expected.executables.clear();
        expected.source.clear();
        expected.until = None;
        return None;
    }
    if expected.executables != executable_keys {
        return None;
    }
    let source = expected.source.clone();
    expected.executables.clear();
    expected.source.clear();
    expected.until = None;
    Some(source)
}

fn take_suppressed_codex_app_open_source(now: Instant) -> Option<String> {
    let Ok(mut suppressed) = suppressed_codex_app_open_state().lock() else {
        return None;
    };
    if until_expired(suppressed.until, now) {
        suppressed.count = 0;
        suppressed.source.clear();
        suppressed.until = None;
        return None;
    }
    if suppressed.count == 0 {
        return None;
    }
    suppressed.count -= 1;
    let source = suppressed.source.clone();
    if suppressed.count == 0 {
        suppressed.source.clear();
        suppressed.until = None;
    }
    Some(source)
}

fn normalize_executable_key(path: &str) -> String {
    path.trim().to_ascii_lowercase().replace('\\', "/")
}

fn executable_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_string()
}

fn update_current_codex_app_processes(processes: Vec<CodexProcess>, error: Option<String>) {
    if let Ok(mut snapshot) = current_codex_app_processes_state().lock() {
        snapshot.captured_at = now_string();
        snapshot.captured_instant = Some(Instant::now());
        snapshot.processes = processes;
        snapshot.error = error;
    }
}

fn normalize_executable_keys<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut executables = paths
        .map(normalize_executable_key)
        .filter(|path| !path.is_empty())
        .collect::<Vec<_>>();
    executables.sort();
    executables.dedup();
    executables
}

fn codex_executable_keys(processes: &[CodexProcess]) -> Vec<String> {
    normalize_executable_keys(
        processes
            .iter()
            .map(|process| process.executable_path.as_str()),
    )
}

fn codex_open_signature(processes: &[CodexProcess]) -> CodexAppOpenSignature {
    let root_pids = codex_root_pids(processes)
        .into_iter()
        .collect::<HashSet<_>>();
    let mut root_processes = processes
        .iter()
        .filter(|process| root_pids.contains(&process.pid))
        .map(|process| (process.pid, process.started_at))
        .collect::<Vec<_>>();
    root_processes.sort_unstable();
    root_processes.dedup();
    CodexAppOpenSignature { root_processes }
}

fn codex_pids(processes: &[CodexProcess]) -> Vec<u64> {
    processes.iter().map(|process| process.pid).collect()
}

pub(crate) fn codex_process_tree(processes: &[CodexProcess]) -> Vec<(u64, u64)> {
    processes
        .iter()
        .map(|process| (process.pid, process.parent_pid))
        .collect()
}

fn codex_root_pids(processes: &[CodexProcess]) -> Vec<u64> {
    root_pids(&codex_process_tree(processes))
}

fn running_codex_processes() -> Result<Vec<CodexProcess>, String> {
    let mut system = System::new();
    // 第一阶段只取 Toolhelp 快照自带的 pid/name/parent/start；筛出 ChatGPT 后
    // 才读取 exe/cmd，避免 watcher 每 5 秒查询系统中每个进程的命令行。
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    let candidate_pids = system
        .processes()
        .iter()
        .filter(|(_, process)| {
            let name = process.name().to_string_lossy();
            name.eq_ignore_ascii_case("ChatGPT.exe") || name.eq_ignore_ascii_case("ChatGPT")
        })
        .map(|(pid, _)| *pid)
        .collect::<Vec<_>>();
    if candidate_pids.is_empty() {
        return Ok(Vec::new());
    }

    let detail_refresh_kind = ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::Always)
        .with_exe(UpdateKind::Always)
        .without_tasks();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&candidate_pids),
        false,
        detail_refresh_kind,
    );

    let mut processes = system
        .processes()
        .iter()
        .filter(|(pid, _)| candidate_pids.contains(pid))
        .filter_map(|(pid, process)| {
            let executable_path = process
                .exe()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_default();
            if executable_path.trim().is_empty() {
                return None;
            }
            let name = process.name().to_string_lossy().to_string();
            let (kind, _) = detect_ide_app(&name, &executable_path)?;
            if kind != "codex" {
                return None;
            }
            Some(CodexProcess {
                pid: u64::from(pid.as_u32()),
                parent_pid: process
                    .parent()
                    .map(|pid| u64::from(pid.as_u32()))
                    .unwrap_or(0),
                started_at: process.start_time(),
                executable_path,
                command_line: process_command_line(process),
            })
        })
        .collect::<Vec<_>>();
    processes.sort_by_key(|process| process.pid);
    processes.dedup_by_key(|process| process.pid);
    Ok(processes)
}

pub(super) fn process_command_line(process: &sysinfo::Process) -> String {
    process
        .cmd()
        .iter()
        .map(|item| item.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn watcher_test_process(pid: u64) -> CodexProcess {
        CodexProcess {
            pid,
            parent_pid: 0,
            started_at: 100,
            executable_path: "Codex/ChatGPT.exe".to_string(),
            command_line: String::new(),
        }
    }

    #[test]
    fn externally_disabled_automatic_open_never_invokes_handler() {
        disable_automatic_codex_app_open();
        for pid in [44, 44, 45] {
            assert!(run_automatic_open_handler(
                &|_| panic!("manual close failure must also stop automatic close attempts"),
                &[watcher_test_process(pid)],
                &AUTOMATIC_OPEN_DISABLED,
            )
            .is_none());
        }
    }

    #[test]
    fn automatic_open_error_disables_all_later_attempts_and_logs() {
        let calls = Cell::new(0);
        let on_open = |_: &[CodexProcess]| {
            calls.set(calls.get() + 1);
            Err("test watcher termination failed: exitCode=128; access denied".to_string())
        };
        let disabled = AtomicBool::new(false);
        for pid in [42, 42, 43] {
            assert!(
                run_automatic_open_handler(&on_open, &[watcher_test_process(pid)], &disabled,)
                    .is_none()
            );
        }
        assert!(disabled.load(Ordering::SeqCst));
        assert_eq!(calls.get(), 1);
        let logs = crate::app_log::get_dev_log_entries();
        let entry = logs
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| {
                entry["details"]["details"]["error"]
                    == "test watcher termination failed: exitCode=128; access denied"
            })
            .unwrap();
        assert_eq!(entry["details"]["event"], "codex_app_watcher_on_open_error");
        assert_eq!(entry["details"]["details"]["retry"], false);
    }

    #[test]
    fn automatic_open_panic_disables_later_attempts() {
        let calls = Cell::new(0);
        let on_open = |_: &[CodexProcess]| -> Result<CodexAppOpenOutcome, String> {
            calls.set(calls.get() + 1);
            panic!("test watcher handler panic");
        };
        let disabled = AtomicBool::new(false);
        for _ in 0..2 {
            assert!(run_automatic_open_handler(&on_open, &[], &disabled).is_none());
        }
        assert!(disabled.load(Ordering::SeqCst));
        assert_eq!(calls.get(), 1);
        let logs = crate::app_log::get_dev_log_entries();
        let entry = logs
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["details"]["details"]["error"] == "test watcher handler panic")
            .unwrap();
        assert_eq!(
            entry["details"]["event"],
            "codex_app_watcher_on_open_panic_error"
        );
        assert_eq!(entry["details"]["details"]["retry"], false);
    }

    #[test]
    fn successful_automatic_open_keeps_watcher_enabled() {
        let calls = Cell::new(0);
        let on_open = |_: &[CodexProcess]| {
            calls.set(calls.get() + 1);
            Ok(CodexAppOpenOutcome {
                relaunch_expected: calls.get() == 2,
            })
        };
        let disabled = AtomicBool::new(false);
        assert!(
            !run_automatic_open_handler(&on_open, &[], &disabled)
                .unwrap()
                .relaunch_expected
        );
        assert!(
            run_automatic_open_handler(&on_open, &[], &disabled)
                .unwrap()
                .relaunch_expected
        );
        assert!(!disabled.load(Ordering::SeqCst));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn codex_executable_keys_normalize_and_deduplicate_paths() {
        let processes = vec![
            CodexProcess {
                pid: 1,
                parent_pid: 0,
                started_at: 100,
                executable_path: r"C:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
            CodexProcess {
                pid: 2,
                parent_pid: 1,
                started_at: 100,
                executable_path: "c:/codex/codex.exe".to_string(),
                command_line: String::new(),
            },
        ];

        assert_eq!(
            codex_executable_keys(&processes),
            vec!["c:/codex/codex.exe"]
        );
    }

    #[test]
    fn codex_root_pids_returns_processes_without_codex_parent() {
        let processes = vec![
            CodexProcess {
                pid: 10,
                parent_pid: 1,
                started_at: 100,
                executable_path: r"C:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
            CodexProcess {
                pid: 11,
                parent_pid: 10,
                started_at: 100,
                executable_path: r"C:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
            CodexProcess {
                pid: 12,
                parent_pid: 10,
                started_at: 100,
                executable_path: r"C:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
        ];

        assert_eq!(codex_root_pids(&processes), vec![10]);
    }

    #[test]
    fn codex_open_signature_tracks_root_pid_and_start_time() {
        let first = vec![
            CodexProcess {
                pid: 10,
                parent_pid: 1,
                started_at: 100,
                executable_path: r"C:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
            CodexProcess {
                pid: 11,
                parent_pid: 10,
                started_at: 100,
                executable_path: r"C:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
        ];
        let restarted = vec![
            CodexProcess {
                pid: 20,
                parent_pid: 1,
                started_at: 200,
                executable_path: r"C:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
            CodexProcess {
                pid: 21,
                parent_pid: 20,
                started_at: 200,
                executable_path: r"C:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
        ];
        let moved = vec![
            CodexProcess {
                pid: 10,
                parent_pid: 1,
                started_at: 100,
                executable_path: r"D:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
            CodexProcess {
                pid: 11,
                parent_pid: 10,
                started_at: 100,
                executable_path: r"D:\Codex\codex.exe".to_string(),
                command_line: String::new(),
            },
        ];
        let reused_pid = vec![CodexProcess {
            pid: 10,
            parent_pid: 1,
            started_at: 300,
            executable_path: r"C:\Codex\codex.exe".to_string(),
            command_line: String::new(),
        }];

        assert_eq!(
            codex_executable_keys(&first),
            codex_executable_keys(&restarted)
        );
        assert_ne!(
            codex_open_signature(&first),
            codex_open_signature(&restarted)
        );
        assert_eq!(codex_open_signature(&first), codex_open_signature(&moved));
        assert_ne!(
            codex_open_signature(&first),
            codex_open_signature(&reused_pid)
        );
    }

    #[test]
    fn new_process_set_is_confirmed_only_by_the_next_scan() {
        let first = CodexAppOpenSignature {
            root_processes: vec![(10, 100)],
        };
        let replaced = CodexAppOpenSignature {
            root_processes: vec![(20, 200)],
        };
        let mut candidate = None;

        assert!(!confirm_open_candidate(&mut candidate, &first));
        assert!(!confirm_open_candidate(&mut candidate, &replaced));
        assert!(confirm_open_candidate(&mut candidate, &replaced));
        assert_eq!(candidate, Some(replaced));
    }

    #[test]
    fn periodic_reconcile_only_runs_for_same_open_process_after_interval() {
        let open = CodexAppOpenSignature {
            root_processes: vec![(10, 100)],
        };
        let same = open.clone();
        let restarted = CodexAppOpenSignature {
            root_processes: vec![(10, 200)],
        };

        assert!(!should_periodically_reconcile(
            Some(&open),
            &same,
            StdDuration::from_millis(OPEN_RECONCILE_INTERVAL_MS - 1),
        ));
        assert!(should_periodically_reconcile(
            Some(&open),
            &same,
            StdDuration::from_millis(OPEN_RECONCILE_INTERVAL_MS),
        ));
        assert!(!should_periodically_reconcile(
            Some(&open),
            &restarted,
            StdDuration::from_millis(OPEN_RECONCILE_INTERVAL_MS),
        ));
    }

    #[test]
    fn app_command_expected_open_skips_handler_once() {
        let executables = vec![r"C:\Codex\AppCommand\codex.exe".to_string()];
        let executable_keys = normalize_executable_keys(executables.iter().map(String::as_str));

        expect_app_command_codex_app_open_for_executables(&executables);

        assert_eq!(
            take_expected_codex_app_open_source_if_matches(&executable_keys, Instant::now()),
            Some("app_command".to_string())
        );
        assert_eq!(
            take_expected_codex_app_open_source_if_matches(&executable_keys, Instant::now()),
            None
        );
    }

    #[test]
    fn snapshot_freshness_respects_max_age_and_invalidation() {
        let now = Instant::now();
        assert!(snapshot_is_fresh(Some(now), PROCESS_CACHE_MAX_AGE));
        assert!(!snapshot_is_fresh(None, PROCESS_CACHE_MAX_AGE));
        assert!(!snapshot_is_fresh(
            now.checked_sub(PROCESS_CACHE_MAX_AGE + StdDuration::from_secs(1)),
            PROCESS_CACHE_MAX_AGE
        ));
    }
}
