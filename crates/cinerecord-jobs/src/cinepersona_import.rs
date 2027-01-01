//! Import everything stored locally into CinePersona, resuming when its daily quota runs out.

use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{Result, bail};
use chrono::{Local, Utc};
use cinerecord_core::{
    AppConfig, AppEvent, MovieRecord, TaskStatus, UnifiedMediaItem, WishlistRecord,
};
use cinerecord_platforms::{
    CinePersonaActivity, ImportOutcome, PushStatus, fetch_cinepersona_import_outcome,
    fetch_cinepersona_movies, fetch_cinepersona_wishlist, identifier_keys, push_cinepersona_items,
};
use cinerecord_storage::{
    aggregate_library_records, aggregate_wishlist_records, clear_cinepersona_pushes,
    list_cinepersona_pushes, list_library_items, list_wishlist_items, replace_library_items,
    replace_wishlist_items, save_cinepersona_pushes, set_cinepersona_resume, unified_lookup_keys,
    update_platform_local_counts, update_task_status,
};
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::broadcast::Sender;

use crate::{emit_event, emit_log};

/// Retry a record CinePersona never matched only this often, so it can't eat the daily quota.
const RETRY_UNMATCHED_DAYS: i64 = 7;

/// How long an import waits for CinePersona without seeing any progress.
const MAX_IDLE: Duration = Duration::from_secs(600);

static RUNNING: AtomicBool = AtomicBool::new(false);

struct RunningGuard;

impl Drop for RunningGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

pub fn cinepersona_import_running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

struct Pending {
    key: String,
    fingerprint: String,
    item: UnifiedMediaItem,
    watched: bool,
}

/// What the server already has.
struct Remote {
    watched: HashSet<String>,
    wished: HashSet<String>,
}

impl Remote {
    /// A film that is only on the server's wishlist still needs its watched record.
    fn has(&self, item: &UnifiedMediaItem, watched: bool) -> bool {
        item.search_titles
            .iter()
            .chain([&item.title])
            .flat_map(|title| unified_lookup_keys(&item.identifiers, title, item.year))
            .any(|key| self.watched.contains(&key) || (!watched && self.wished.contains(&key)))
    }
}

/// Store CinePersona's library, keeping the notes about records a sync already sent that the
/// film library does not show: shows, and films listed there under another title. Films that
/// were not matched may be tried again after a week. An empty library was cleared or belongs
/// to another account, so nothing is kept.
pub(crate) async fn store_cinepersona_library(
    pool: &SqlitePool,
    remote: &[MovieRecord],
) -> Result<usize> {
    let mut records = remote.to_vec();
    if !remote.is_empty() {
        let shown = remote
            .iter()
            .flat_map(|record| identifier_keys(&record.identifiers, &record.title, record.year))
            .collect::<HashSet<_>>();
        let retry_before = Utc::now() - chrono::Duration::days(RETRY_UNMATCHED_DAYS);
        records.extend(
            list_library_items(pool, Some("cinepersona"))
                .await?
                .into_iter()
                .filter(|record| record.raw_json["sync_target"] == "cinepersona")
                .filter(|record| {
                    record.raw_json["unmatched"] != true
                        || record
                            .rated_at
                            .is_some_and(|sent_at| sent_at > retry_before)
                })
                .filter(|record| {
                    !identifier_keys(&record.identifiers, &record.title, record.year)
                        .iter()
                        .any(|key| shown.contains(key))
                }),
        );
    }
    replace_library_items(pool, "cinepersona", &records).await?;
    Ok(remote.len())
}

/// Load CinePersona's current records and store them locally.
async fn refresh_remote(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
) -> Result<Remote> {
    let (_, library) = fetch_cinepersona_movies(&config.cinepersona).await?;
    store_cinepersona_library(pool, &library).await?;
    // Keys issued by device sign-in can't read the wishlist; importing still works.
    let wishlist: Option<Vec<WishlistRecord>> =
        match fetch_cinepersona_wishlist(&config.cinepersona).await {
            Ok((_, wishlist)) => {
                replace_wishlist_items(pool, "cinepersona", &wishlist).await?;
                Some(wishlist)
            }
            Err(error) => {
                emit_log(
                    events,
                    None,
                    format!("⚠️ 读取 CinePersona 想看失败，跳过查重：{error}"),
                );
                None
            }
        };
    update_platform_local_counts(
        pool,
        "cinepersona",
        Some(library.len()),
        wishlist.as_ref().map(Vec::len),
    )
    .await?;

    let mut watched = HashSet::new();
    let mut wished = HashSet::new();
    for record in &library {
        let original = record.raw_json["original_title"].as_str().unwrap_or("");
        watched.extend(unified_lookup_keys(
            &record.identifiers,
            &record.title,
            record.year,
        ));
        if !original.is_empty() {
            watched.extend(unified_lookup_keys(
                &record.identifiers,
                original,
                record.year,
            ));
        }
    }
    for record in wishlist.iter().flatten() {
        wished.extend(unified_lookup_keys(
            &record.identifiers,
            &record.title,
            record.year,
        ));
    }
    Ok(Remote { watched, wished })
}

fn is_tv(item: &UnifiedMediaItem) -> bool {
    item.media_type.as_deref() == Some("tv")
}

fn to_payload(pending: &Pending) -> serde_json::Value {
    let item = &pending.item;
    let source_platform = item
        .sources
        .first()
        .map(|source| source.platform.as_str())
        .unwrap_or("imdb");
    CinePersonaActivity {
        title: &item.title,
        year: item.year,
        identifiers: &item.identifiers,
        source_platform,
        watched: pending.watched,
        rating: item
            .personal_rating
            .or_else(|| item.sources.iter().find_map(|source| source.rating)),
        // Records synced between platforms carry the sync date, so the earliest is closest
        // to when the film was really watched.
        date: if pending.watched {
            item.sources
                .iter()
                .filter_map(|source| source.rated_at)
                .min()
        } else {
            item.rated_at
        },
        is_tv: is_tv(item),
    }
    .to_json()
}

async fn collect_pending(pool: &SqlitePool, remote: &Remote) -> Result<(Vec<Pending>, usize)> {
    let library = aggregate_library_records(
        list_library_items(pool, None)
            .await?
            .into_iter()
            .filter(|record| record.platform != "cinepersona")
            .collect(),
    );
    let wishlist = aggregate_wishlist_records(
        list_wishlist_items(pool, None)
            .await?
            .into_iter()
            .filter(|record| record.platform != "cinepersona")
            .collect(),
        &library,
        None,
    );
    if library.is_empty() && wishlist.is_empty() {
        bail!("本地还没有数据，请先在「数据」页从豆瓣等平台更新");
    }

    let pushes = list_cinepersona_pushes(pool).await?;
    let retry_before = Utc::now() - chrono::Duration::days(RETRY_UNMATCHED_DAYS);
    let mut unmatched = 0;
    let mut pending = Vec::new();
    let watched_items = library.into_iter().map(|item| (item, true));
    let wished_items = wishlist
        .into_iter()
        .filter(|item| !item.library_matched)
        .map(|item| (item, false));
    for (item, watched) in watched_items.chain(wished_items) {
        if remote.has(&item, watched) {
            continue;
        }
        let key = format!("{}:{}", if watched { "watched" } else { "wish" }, item.id);
        let fingerprint = item
            .personal_rating
            .map(|rating| rating.to_string())
            .unwrap_or_default();
        if let Some((sent, sent_at)) = pushes.get(&key) {
            // TV shows are stored separately and never appear in the film library.
            if *sent == fingerprint && (is_tv(&item) || *sent_at > retry_before) {
                if !is_tv(&item) {
                    unmatched += 1;
                }
                continue;
            }
        }
        pending.push(Pending {
            key,
            fingerprint,
            item,
            watched,
        });
    }
    // Watched films first, newest first, so a daily quota covers what matters most.
    pending.sort_by(|a, b| {
        b.watched
            .cmp(&a.watched)
            .then_with(|| b.item.rated_at.cmp(&a.item.rated_at))
            .then_with(|| a.key.cmp(&b.key))
    });
    Ok((pending, unmatched))
}

/// Wait for CinePersona to process what was sent; imports run there at low priority. Gives
/// up after `max_idle` without progress, returning what has been processed so far.
pub(crate) async fn wait_until_processed(
    config: &AppConfig,
    job_ids: &[String],
    submitted: usize,
    poll: Duration,
    max_idle: Duration,
    log: impl Fn(String),
) -> Result<ImportOutcome> {
    let mut outcome = ImportOutcome::default();
    let mut idle = Duration::ZERO;
    let mut errors = 0;
    while outcome.processed < submitted && idle < max_idle {
        tokio::time::sleep(poll).await;
        idle += poll;
        match fetch_cinepersona_import_outcome(&config.cinepersona, job_ids).await {
            Ok(latest) => {
                errors = 0;
                if latest.processed > outcome.processed {
                    idle = Duration::ZERO;
                    log(format!(
                        "CinePersona 已处理 {}/{submitted}",
                        latest.processed
                    ));
                }
                outcome = latest;
            }
            Err(error) => {
                errors += 1;
                if errors >= 5 {
                    return Err(error);
                }
            }
        }
    }
    Ok(outcome)
}

/// Run one import. `poll` is how often to check whether CinePersona has finished processing.
pub async fn run_cinepersona_import(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    task_id: &str,
    poll: Duration,
) -> Result<()> {
    if RUNNING.swap(true, Ordering::SeqCst) {
        bail!("导入正在进行中");
    }
    let _guard = RunningGuard;
    let outcome = import(pool, events, config, task_id, poll).await;
    let (status, payload) = match &outcome {
        Ok(payload) => (TaskStatus::Succeeded, payload.clone()),
        Err(error) => {
            let message = format!("导入 CinePersona 失败：{error}");
            (
                TaskStatus::Failed,
                json!({ "error": message, "message": message }),
            )
        }
    };
    update_task_status(pool, task_id, status, payload.clone()).await?;
    emit_event(
        events,
        "cinepersona.sync.completed",
        Some(task_id.to_string()),
        payload,
    );
    outcome.map(|_| ())
}

async fn import(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    task_id: &str,
    poll: Duration,
) -> Result<serde_json::Value> {
    let log = |message: String| emit_log(events, Some(task_id.to_string()), message);
    set_cinepersona_resume(pool, None).await?;
    update_task_status(
        pool,
        task_id,
        TaskStatus::Running,
        json!({ "message": "正在对比 CinePersona 已有的记录" }),
    )
    .await?;
    log("正在对比 CinePersona 已有的记录…".to_string());

    let remote = refresh_remote(pool, events, config).await?;
    if remote.watched.is_empty() && remote.wished.is_empty() {
        // The library was cleared on the site, so what was sent before is gone there.
        clear_cinepersona_pushes(pool).await?;
    }
    let (pending, already_unmatched) = collect_pending(pool, &remote).await?;
    if pending.is_empty() {
        let mut message = "CinePersona 已是最新，没有需要导入的记录".to_string();
        if already_unmatched > 0 {
            message += &format!(
                "（另有 {already_unmatched} 部已提交过，但不在 CinePersona 的电影列表里，可能被归为剧集或没匹配上）"
            );
        }
        return Ok(json!({ "submitted": 0, "unmatched": already_unmatched, "message": message }));
    }

    let total = pending.len();
    log(format!("需要导入 {total} 条记录"));
    let payloads = pending.iter().map(to_payload).collect::<Vec<_>>();
    let report = push_cinepersona_items(&config.cinepersona, &payloads, true, |range, status| {
        let label = match status {
            PushStatus::Submitted => format!("已提交 {}/{total}", range.end),
            PushStatus::Failed(reason) => format!(
                "❌ 第 {}-{} 条提交失败：{reason}",
                range.start + 1,
                range.end
            ),
            PushStatus::Deferred => format!("今日额度已用完，还剩 {} 条", total - range.start),
        };
        emit_log(events, Some(task_id.to_string()), label);
    })
    .await?;

    let submitted = pending
        .iter()
        .zip(&report.statuses)
        .filter(|(_, status)| **status == PushStatus::Submitted)
        .map(|(pending, _)| pending)
        .collect::<Vec<_>>();
    let failed = report
        .statuses
        .iter()
        .filter(|status| matches!(status, PushStatus::Failed(_)))
        .count();
    let remaining = total - submitted.len() - failed;
    save_cinepersona_pushes(
        pool,
        submitted
            .iter()
            .map(|pending| (pending.key.as_str(), pending.fingerprint.as_str())),
    )
    .await?;

    let resume_at = report
        .retry_after
        .map(|seconds| Utc::now() + chrono::Duration::seconds(seconds as i64 + 60));
    set_cinepersona_resume(pool, resume_at).await?;

    let mut parts = Vec::new();
    let mut outcome = ImportOutcome::default();
    if !submitted.is_empty() {
        log("已提交，等待 CinePersona 匹配…".to_string());
        match wait_until_processed(
            config,
            &report.job_ids,
            submitted.len(),
            poll,
            MAX_IDLE,
            &log,
        )
        .await
        {
            Ok(result) => {
                outcome = result;
                parts.push(format!("已导入 {} 条", outcome.stored));
                if !outcome.unmatched.is_empty() {
                    parts.push(format!("{} 条没匹配上", outcome.unmatched.len()));
                }
                let waiting = submitted.len().saturating_sub(outcome.processed);
                if waiting > 0 {
                    parts.push(format!("{waiting} 条 CinePersona 还在处理"));
                }
            }
            Err(error) => {
                log(format!("⚠️ 查询导入结果失败：{error}"));
                parts.push(format!("已提交 {} 条，暂时查不到处理结果", submitted.len()));
            }
        }
        refresh_remote(pool, events, config).await?;
    }
    let failed = failed + outcome.failed;
    if failed > 0 {
        parts.push(format!("{failed} 条失败"));
    }
    if let Some(resume_at) = resume_at {
        parts.push(format!(
            "CinePersona 今日额度已用完，剩下 {remaining} 条会在 {} 自动继续（CineRecord 需保持运行）",
            resume_at.with_timezone(&Local).format("%m-%d %H:%M")
        ));
    }
    if !outcome.unmatched.is_empty() {
        let shown = outcome
            .unmatched
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("、");
        log(format!(
            "没匹配上：{shown}{}",
            if outcome.unmatched.len() > 20 {
                " 等"
            } else {
                ""
            }
        ));
    }
    if submitted.is_empty() && failed > 0 && resume_at.is_none() {
        bail!(parts.join("，"));
    }
    Ok(json!({
        "total": total,
        "submitted": submitted.len(),
        "confirmed": outcome.stored,
        "unmatched": outcome.unmatched.len(),
        "failed": failed,
        "remaining": remaining,
        "resume_at": resume_at,
        "message": parts.join("，"),
    }))
}
