//! Public Codex announcements are independent of individual accounts and quota refreshes.
use crate::{
    app_log::{log_event_once, truncate_for_log},
    json_file::{read_json_file, write_json_file},
    paths::app_data_dir,
    settings::read_settings_value,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{sync::Mutex, thread, time::Duration};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_notification::NotificationExt;
use time::{OffsetDateTime, UtcOffset};

const PRIMARY: &str = "https://www.gpt-pool.com/resets/codex.json";
const BACKUP: &str = "https://gpt-pool.com/resets/codex.json";
const INTERVAL: Duration = Duration::from_secs(300);
const RECEIPT: &str = "reset-notice.json";

#[derive(Default)]
pub(crate) struct ResetNotice(Mutex<Option<Snapshot>>);

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    #[serde(with = "time::serde::rfc3339")]
    checked_at: OffsetDateTime,
    upcoming: Option<Plan>,
    #[serde(skip_deserializing)]
    from_backup: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    #[serde(with = "time::serde::rfc3339")]
    time: OffsetDateTime,
    url: Option<String>,
    timing: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    deadline: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    window_start: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    window_end: Option<OffsetDateTime>,
}

#[tauri::command]
pub(crate) fn get_reset_notice(state: State<'_, ResetNotice>) -> Result<Option<Snapshot>, String> {
    state
        .0
        .lock()
        .map(|snapshot| snapshot.clone())
        .map_err(|err| err.to_string())
}

fn fetch_endpoint(url: &str) -> Result<Snapshot, String> {
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .and_then(|client| client.get(url).send())
        .map_err(|err| format!("{err:?}"))?;
    let status = response.status();
    let body = response.text().map_err(|err| err.to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {status}: {}", truncate_for_log(&body, 300)));
    }
    serde_json::from_str(&body)
        .map_err(|err| format!("HTTP {status}: {err}: {}", truncate_for_log(&body, 300)))
}

fn fetch_with(
    mut request: impl FnMut(&str) -> Result<Snapshot, String>,
) -> Result<Snapshot, String> {
    let mut fresh = |url| {
        let snapshot = request(url)?;
        if snapshot.is_stale(OffsetDateTime::now_utc()) {
            return Err(format!("重置快照已过期，检查时间 {}", snapshot.checked_at));
        }
        Ok(snapshot)
    };
    let primary_error = match fresh(PRIMARY) {
        Ok(snapshot) => return Ok(snapshot),
        Err(err) => err,
    };
    log_event_once(
        "reset_notice_primary_error",
        json!({"url": PRIMARY, "error": primary_error, "handling": "try_backup"}),
    );
    let mut snapshot =
        fresh(BACKUP).map_err(|err| format!("{PRIMARY}: {primary_error}, {BACKUP}: {err}"))?;
    snapshot.from_backup = true;
    Ok(snapshot)
}

impl Snapshot {
    fn is_stale(&self, now: OffsetDateTime) -> bool {
        now - self.checked_at >= INTERVAL * 2
    }

    fn active_plan(&self, now: OffsetDateTime) -> Option<&Plan> {
        if self.is_stale(now) {
            return None;
        }
        self.upcoming.as_ref().filter(|plan| {
            plan.deadline
                .or(plan.window_end)
                .is_none_or(|end| end > now)
        })
    }
}

fn beijing(value: OffsetDateTime) -> String {
    let local = value.to_offset(UtcOffset::from_hms(8, 0, 0).unwrap());
    format!(
        "{:02}-{:02} {:02}:{:02}",
        local.month() as u8,
        local.day(),
        local.hour(),
        local.minute()
    )
}

impl Plan {
    fn already_sent(&self, previous: &Value) -> bool {
        // Sources can temporarily revert to an older post during a refresh.
        previous["time"]
            .as_i64()
            .is_some_and(|time| time >= self.time.unix_timestamp())
            || self
                .url
                .as_deref()
                .is_some_and(|url| previous["url"] == url)
    }

    fn message(&self, english: bool) -> String {
        if let Some(deadline) = self.deadline {
            let time = beijing(deadline);
            return match (english, self.timing.as_deref()) {
                (false, Some("by")) => format!("预计 {time} 前重置（北京时间）"),
                (false, Some("around")) => format!("预计 {time} 左右重置（北京时间）"),
                (false, _) => format!("预计 {time} 重置（北京时间）"),
                (true, Some("by")) => format!("Expected by {time} (Beijing time)"),
                (true, Some("around")) => format!("Expected around {time} (Beijing time)"),
                (true, _) => format!("Expected at {time} (Beijing time)"),
            };
        }
        if let (Some(start), Some(end)) = (self.window_start, self.window_end) {
            let (start, end) = (beijing(start), beijing(end));
            return if english {
                format!("Expected between {start} and {end} (Beijing time)")
            } else {
                format!("预计 {start} 至 {end} 之间重置（北京时间）")
            };
        }
        if english {
            "Exact time pending".into()
        } else {
            "具体时间待定".into()
        }
    }

    fn notify(&self, app: &AppHandle) -> Result<(), String> {
        let path = app_data_dir()?.join(RECEIPT);
        if path.exists() && self.already_sent(&read_json_file(&path, RECEIPT)?) {
            return Ok(());
        }
        let english = read_settings_value()?["ui_language"] == "en";
        let title = if english {
            "Codex quota reset announced"
        } else {
            "Codex 额度重置预告"
        };
        app.notification()
            .builder()
            .title(title)
            .body(self.message(english))
            .show()
            .map_err(|err| format!("发送重置通知失败: {err}"))?;
        write_json_file(
            &path,
            RECEIPT,
            &json!({"time": self.time.unix_timestamp(), "url": self.url}),
        )
    }
}

fn poll(app: &AppHandle) -> Result<(), String> {
    let snapshot = fetch_with(fetch_endpoint)?;
    *app.state::<ResetNotice>()
        .0
        .lock()
        .map_err(|err| err.to_string())? = Some(snapshot.clone());
    if let Err(err) = app.emit_to("main", "reset-notice", &snapshot) {
        log_event_once("reset_notice_emit_error", json!({"error": err.to_string()}));
    }
    if let Some(plan) = snapshot.active_plan(OffsetDateTime::now_utc()) {
        plan.notify(app)?;
    }
    Ok(())
}

pub(crate) fn start(app: AppHandle) {
    thread::spawn(move || loop {
        if let Err(err) = poll(&app) {
            log_event_once(
                "reset_notice_error",
                json!({"error": err, "handling": "skipped"}),
            );
        }
        thread::sleep(INTERVAL);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_deadline_is_beijing_time_and_only_valid_with_a_recent_check() {
        let mut snapshot: Snapshot = serde_json::from_value(json!({
            "checkedAt": "2026-12-28T23:32:00Z",
            "upcoming": {
                "time": "2026-12-28T23:03:00Z",
                "timing": "by",
                "deadline": "2026-12-29T00:00:00Z"
            }
        }))
        .unwrap();
        let now = snapshot.checked_at;
        let plan = snapshot.active_plan(now).unwrap();
        assert_eq!(plan.message(false), "预计 12-29 08:00 前重置（北京时间）");
        assert!(snapshot
            .active_plan(now + Duration::from_secs(600))
            .is_none());
        snapshot.checked_at = plan.deadline.unwrap();
        assert!(snapshot.active_plan(snapshot.checked_at).is_none());
    }

    #[test]
    fn date_only_plan_has_a_window_and_deduplicates_the_same_post_across_refreshes() {
        let snapshot: Snapshot = serde_json::from_value(json!({
            "checkedAt": "2026-12-29T01:00:00Z",
            "upcoming": {
                "time": "2026-12-29T00:58:00Z",
                "url": "https://x.com/thsottiaux/status/123",
                "timing": "tomorrow",
                "windowStart": "2026-12-29T08:00:00Z",
                "windowEnd": "2026-12-30T08:00:00Z"
            }
        }))
        .unwrap();
        let plan = snapshot.active_plan(snapshot.checked_at).unwrap();
        assert_eq!(
            plan.message(false),
            "预计 12-29 16:00 至 12-30 16:00 之间重置（北京时间）"
        );
        assert!(plan.already_sent(&json!({"url":plan.url, "time":0})));
        assert!(plan.already_sent(&json!({"time":plan.time.unix_timestamp()})));
        assert!(!plan.already_sent(&json!({"time":plan.time.unix_timestamp() - 1})));
    }

    #[test]
    fn stale_primary_uses_backup_then_rechecks_primary_even_without_an_announcement() {
        let fresh: Snapshot = serde_json::from_value(json!({
            "checkedAt": crate::time_util::now_string(),
            "upcoming": null,
            "fromBackup": true
        }))
        .unwrap();
        let mut stale = fresh.clone();
        stale.checked_at -= INTERVAL * 2;
        let mut responses = [stale, fresh.clone(), fresh].into_iter();
        let mut calls = Vec::new();
        let mut request = |url: &str| {
            calls.push(url.to_owned());
            Ok(responses.next().unwrap())
        };
        assert!(fetch_with(&mut request).unwrap().from_backup);
        assert!(!fetch_with(request).unwrap().from_backup);
        assert_eq!(calls, [PRIMARY, BACKUP, PRIMARY]);
    }

    #[test]
    fn both_failures_are_reported() {
        let result = fetch_with(|url| {
            Err(if url == PRIMARY {
                "timeout"
            } else {
                "HTTP 503"
            }
            .into())
        });
        let error = result.err().unwrap();
        assert!(error.contains("timeout") && error.contains("HTTP 503"));
    }

    #[test]
    #[ignore = "requires the live public reset feed"]
    fn live_feed_is_current() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let snapshot = fetch_with(fetch_endpoint).unwrap();
        println!(
            "checked_at={} upcoming={} fromBackup={}",
            snapshot.checked_at,
            snapshot.upcoming.is_some(),
            snapshot.from_backup
        );
        assert!(!snapshot.is_stale(OffsetDateTime::now_utc()));
    }
}
