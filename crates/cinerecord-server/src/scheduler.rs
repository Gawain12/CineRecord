use std::{str::FromStr, time::Duration};

use anyhow::{Context, Result};
use chrono::{Local, Utc};
use cinerecord_core::{AppEvent, ScheduledTask};
use cinerecord_jobs::run_scheduled_sync_task;
use cinerecord_storage::{
    claim_due_scheduled_tasks, get_scheduled_task, list_scheduled_tasks, mark_scheduled_task_idle,
    start_scheduled_task_run, take_due_cinepersona_resume, upsert_scheduled_task,
};
use cron::Schedule;
use serde_json::json;
use tokio::time::sleep;

use crate::AppState;

pub fn spawn_scheduler_loop(state: AppState) {
    // Warm the media server cache so the first wishlist load doesn't wait on it.
    let warm_state = state.clone();
    tokio::spawn(async move {
        let _ = crate::api::get_media_server_items(&warm_state).await;
    });
    tokio::spawn(async move {
        if let Err(error) = refresh_next_runs(&state).await {
            tracing::warn!("Refreshing scheduled task times failed: {error}");
        }
        let mut last_trakt_check: Option<std::time::Instant> = None;
        loop {
            // Renew the Trakt token around expiry (no-op otherwise), so a long-running
            // server never shows Trakt as expired while a refresh token exists. Checked
            // every 5 minutes so a network failure doesn't retry on every tick.
            if last_trakt_check.is_none_or(|at| at.elapsed() >= Duration::from_secs(300)) {
                last_trakt_check = Some(std::time::Instant::now());
                if let Err(error) = crate::api::ensure_fresh_trakt_auth(&state).await {
                    tracing::warn!("Trakt token refresh failed: {error:?}");
                }
            }
            // Continue an import that stopped at CinePersona's daily quota.
            match take_due_cinepersona_resume(&state.pool).await {
                Ok(true) => {
                    if let Err(error) = crate::api::start_cinepersona_import(state.clone()).await {
                        tracing::warn!("Resuming the CinePersona import failed: {error}");
                    }
                }
                Ok(false) => {}
                Err(error) => tracing::warn!("Checking the CinePersona import failed: {error}"),
            }
            if let Err(error) = process_due_tasks(state.clone()).await {
                let _ = state.events.send(AppEvent {
                    event_type: "scheduled.task.log".to_string(),
                    task_id: None,
                    timestamp: Utc::now(),
                    payload: json!({
                        "task_name": "scheduler",
                        "log_type": "error",
                        "message": format!("调度器轮询失败: {error}")
                    }),
                });
            }
            sleep(Duration::from_secs(15)).await;
        }
    });
}

pub fn calculate_next_run_at(
    expr: &str,
    from: chrono::DateTime<Utc>,
) -> Result<Option<chrono::DateTime<Utc>>> {
    let normalized = normalize_cron_expression(expr);
    let schedule = Schedule::from_str(&normalized)
        .with_context(|| format!("invalid cron expression: {expr}"))?;
    // Schedules are written in the user's local time ("0 2 * * *" is 2 a.m. here).
    let from = from.with_timezone(&Local);
    Ok(schedule
        .after(&from)
        .next()
        .map(|next| next.with_timezone(&Utc)))
}

fn normalize_cron_expression(expr: &str) -> String {
    let parts = expr.split_whitespace().collect::<Vec<_>>();
    if parts.len() == 5 {
        let weekdays = normalize_weekdays(parts[4]).unwrap_or_else(|| parts[4].to_string());
        format!("0 {} {weekdays}", parts[..4].join(" "))
    } else {
        expr.trim().to_string()
    }
}

/// Unix cron numbers weekdays 0-7 from Sunday (0 and 7), the `cron` crate 1-7.
/// Returns `None` when the field has no plain numbers to convert.
fn normalize_weekdays(field: &str) -> Option<String> {
    let mut days = Vec::new();
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<usize>().ok().filter(|s| *s > 0)?),
            None => (part, 1),
        };
        let (start, end) = match range.split_once('-') {
            Some((start, end)) => (start.parse::<u8>().ok()?, end.parse::<u8>().ok()?),
            None => {
                let day = range.parse::<u8>().ok()?;
                (day, if part.contains('/') { 6 } else { day })
            }
        };
        if start > end || end > 7 {
            return None;
        }
        days.extend((start..=end).step_by(step).map(|day| day % 7 + 1));
    }
    days.sort_unstable();
    days.dedup();
    let days = days.iter().map(u8::to_string).collect::<Vec<_>>();
    Some(days.join(","))
}

/// Tasks saved by older versions had their next run computed in UTC; recompute them.
async fn refresh_next_runs(state: &AppState) -> Result<()> {
    let now = Utc::now();
    for mut task in list_scheduled_tasks(&state.pool).await? {
        if task.paused || task.running || task.next_run_at.is_none_or(|next| next <= now) {
            continue;
        }
        if let Ok(next) = calculate_next_run_at(&task.schedule, now) {
            if next.is_some() && next != task.next_run_at {
                task.next_run_at = next;
                upsert_scheduled_task(&state.pool, &task).await?;
            }
        }
    }
    Ok(())
}

async fn process_due_tasks(state: AppState) -> Result<()> {
    let due_tasks = claim_due_scheduled_tasks(&state.pool, Utc::now()).await?;
    for task in due_tasks {
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(error) = run_one_scheduled_task(state, task).await {
                tracing::error!("scheduled task failed: {error}");
            }
        });
    }
    Ok(())
}

pub async fn trigger_scheduled_task_now(state: AppState, task_id: &str) -> Result<ScheduledTask> {
    let task = get_scheduled_task(&state.pool, task_id)
        .await?
        .with_context(|| format!("scheduled task {task_id} not found"))?;
    if task.paused {
        anyhow::bail!("paused task cannot be run until re-enabled");
    }
    if !start_scheduled_task_run(&state.pool, &task.id).await? {
        anyhow::bail!("scheduled task is already running");
    }

    let running_task = ScheduledTask {
        running: true,
        ..task
    };
    let state_for_run = state.clone();
    let task_for_run = running_task.clone();
    tokio::spawn(async move {
        if let Err(error) = run_one_scheduled_task(state_for_run, task_for_run).await {
            tracing::error!("manual scheduled task run failed: {error}");
        }
    });

    Ok(running_task)
}

async fn run_one_scheduled_task(state: AppState, task: ScheduledTask) -> Result<()> {
    // Unattended runs have no UI to trigger a token refresh, so do it here.
    if task.source_platform == "trakt" || task.target_platform == "trakt" {
        if let Err(error) = crate::api::ensure_fresh_trakt_auth(&state).await {
            tracing::warn!("Trakt token refresh before scheduled task failed: {error:?}");
        }
    }
    let config = state.config.read().await.clone();
    let now = Utc::now();
    let next_run = match calculate_next_run_at(&task.schedule, now) {
        Ok(next) => next,
        Err(error) => {
            let message = format!("Cron 无法解析，任务已暂停: {error}");
            mark_scheduled_task_idle(&state.pool, &task.id, true, None, Some(&message)).await?;
            let _ = state.events.send(AppEvent {
                event_type: "scheduled.task.updated".to_string(),
                task_id: Some(task.id.clone()),
                timestamp: Utc::now(),
                payload: json!({
                    "id": task.id,
                    "paused": true,
                    "running": false,
                    "last_status_message": message
                }),
            });
            return Ok(());
        }
    };

    let _ = run_scheduled_sync_task(&state.pool, &state.events, &config, &task, next_run).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::{Datelike, Timelike, Weekday};

    use super::*;

    #[test]
    fn schedules_run_in_local_time() {
        let next = calculate_next_run_at("0 2 * * *", Utc::now())
            .unwrap()
            .unwrap()
            .with_timezone(&Local);
        assert_eq!((next.hour(), next.minute()), (2, 0));
    }

    #[test]
    fn weekdays_follow_unix_numbering() {
        for (expr, expected) in [
            ("0 0 * * 0", Weekday::Sun),
            ("0 0 * * 7", Weekday::Sun),
            ("0 0 * * 1", Weekday::Mon),
            ("0 0 * * SUN", Weekday::Sun),
        ] {
            let next = calculate_next_run_at(expr, Utc::now()).unwrap().unwrap();
            assert_eq!(next.with_timezone(&Local).weekday(), expected, "{expr}");
        }
        assert_eq!(normalize_weekdays("1-5").as_deref(), Some("2,3,4,5,6"));
        assert_eq!(normalize_weekdays("5-7").as_deref(), Some("1,6,7"));
        assert_eq!(normalize_weekdays("*"), None);
    }
}
