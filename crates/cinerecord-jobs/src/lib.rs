mod cinepersona_import;

use std::{collections::HashSet, time::Duration};

pub use cinepersona_import::{cinepersona_import_running, run_cinepersona_import};
use cinepersona_import::{store_cinepersona_library, wait_until_processed};

use anyhow::Result;
use chrono::Utc;
use cinerecord_core::{
    AppConfig, AppEvent, FetchResult, MovieRecord, ScheduledTask, ScheduledTaskLog,
    SyncExecuteRequest, SyncExecuteResult, SyncPreviewRequest, SyncPreviewResult, SyncTask,
    TaskStatus,
};
use cinerecord_platforms::{
    CinePersonaActivity, PushStatus, build_sync_preview, execute_sync_with_progress,
    fetch_cinepersona_movies, fetch_platform, fetch_platform_wishlist, push_cinepersona_items,
    test_platform,
};
use cinerecord_storage::{
    StoragePaths, add_scheduled_task_log, complete_scheduled_task_run, get_scheduled_task,
    import_legacy_csv, list_library_items, replace_library_items, replace_wishlist_items,
    update_platform_local_counts, update_task_status, upsert_platform_state,
};
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::broadcast::Sender;
use tracing::info;
use uuid::Uuid;

pub async fn run_platform_test(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    platform: &str,
    task: Option<&SyncTask>,
) -> Result<cinerecord_core::PlatformValidationResult> {
    let result = test_platform(platform, config).await?;
    upsert_platform_state(
        pool,
        platform,
        result.success,
        Some(&result.message),
        if result.success {
            result.profile.as_ref()
        } else {
            None
        },
    )
    .await?;
    emit_event(
        events,
        "platform.validated",
        task.map(|task| task.id.clone()),
        json!(result),
    );
    Ok(result)
}

pub async fn run_fetch_platform(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    platform: &str,
    task: &SyncTask,
) -> Result<FetchResult> {
    update_task_status(pool, &task.id, TaskStatus::Running, task.payload.clone()).await?;
    emit_log(
        events,
        Some(task.id.clone()),
        format!("Fetching {platform} data"),
    );

    let (result, records) = match fetch_platform(platform, config).await {
        Ok(value) => value,
        Err(error) => {
            update_task_status(
                pool,
                &task.id,
                TaskStatus::Failed,
                json!({
                    "platform": platform,
                    "error": error.to_string()
                }),
            )
            .await?;
            emit_log(
                events,
                Some(task.id.clone()),
                format!("Fetch {platform} failed: {error}"),
            );
            return Err(error);
        }
    };
    let existing_records = list_library_items(pool, Some(platform))
        .await
        .unwrap_or_default();
    let records = merge_existing_library_metadata(records, &existing_records);
    if platform == "cinepersona" {
        store_cinepersona_library(pool, &records).await?;
    } else {
        replace_library_items(pool, platform, &records).await?;
    }
    update_platform_local_counts(pool, platform, Some(records.len()), None).await?;
    update_task_status(
        pool,
        &task.id,
        TaskStatus::Succeeded,
        json!({
            "platform": platform,
            "stored_count": result.stored_count,
            "item_count": result.item_count
        }),
    )
    .await?;

    emit_event(
        events,
        "fetch.completed",
        Some(task.id.clone()),
        json!({
            "platform": platform,
            "item_count": result.item_count,
            "stored_count": result.stored_count
        }),
    );
    Ok(result)
}

fn merge_existing_library_metadata(
    mut fetched: Vec<MovieRecord>,
    existing: &[MovieRecord],
) -> Vec<MovieRecord> {
    let mut by_external_id = std::collections::HashMap::new();
    for item in existing {
        if let Some(external_id) = item.external_id.as_deref() {
            by_external_id.insert(external_id.to_string(), item);
        }
    }
    for item in &mut fetched {
        let Some(existing_item) = item
            .external_id
            .as_deref()
            .and_then(|external_id| by_external_id.get(external_id))
        else {
            continue;
        };
        if item.year.is_none() {
            item.year = existing_item.year;
        }
        if item.source_url.is_none() {
            item.source_url = existing_item.source_url.clone();
        }
        merge_raw_json_fields(&mut item.raw_json, &existing_item.raw_json);
    }
    fetched
}

fn merge_raw_json_fields(target: &mut serde_json::Value, existing: &serde_json::Value) {
    let Some(target_map) = target.as_object_mut() else {
        return;
    };
    let Some(existing_map) = existing.as_object() else {
        return;
    };
    for key in [
        "Cover URL",
        "Cover",
        "poster",
        "poster_url",
        "Year",
        "Genres",
        "Directors",
        "IMDb Rating",
        "Num Votes",
        "Runtime",
        "TMDB ID",
        "douban_id",
        "Type",
    ] {
        if !target_map.contains_key(key) {
            if let Some(value) = existing_map.get(key) {
                target_map.insert(key.to_string(), value.clone());
            }
        }
    }
}

pub async fn run_fetch_wishlist(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    platform: &str,
    task: &SyncTask,
) -> Result<serde_json::Value> {
    update_task_status(pool, &task.id, TaskStatus::Running, task.payload.clone()).await?;
    let (result, records) = match fetch_platform_wishlist(platform, config).await {
        Ok(value) => value,
        Err(error) => {
            update_task_status(
                pool,
                &task.id,
                TaskStatus::Failed,
                json!({
                    "platform": platform,
                    "wishlist": true,
                    "error": error.to_string()
                }),
            )
            .await?;
            emit_log(
                events,
                Some(task.id.clone()),
                format!("Fetch {platform} wishlist failed: {error}"),
            );
            return Err(error);
        }
    };
    replace_wishlist_items(pool, platform, &records).await?;
    update_platform_local_counts(pool, platform, None, Some(records.len())).await?;
    update_task_status(pool, &task.id, TaskStatus::Succeeded, result.clone()).await?;
    emit_event(
        events,
        "fetch.completed",
        Some(task.id.clone()),
        result.clone(),
    );
    Ok(result)
}

pub async fn mark_stubbed_task(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    task: &SyncTask,
    event_type: &str,
    payload: serde_json::Value,
) -> Result<()> {
    update_task_status(pool, &task.id, TaskStatus::Succeeded, payload.clone()).await?;
    emit_event(events, event_type, Some(task.id.clone()), payload);
    Ok(())
}

async fn validate_sync_platforms(
    pool: &SqlitePool,
    config: &AppConfig,
    source: &str,
    target: &str,
) -> Result<()> {
    if source == "cinepersona" {
        if config.cinepersona.api_key.is_none() {
            return Err(anyhow::anyhow!(
                "CinePersona 未配置，请先在“设置”中填写 API Key 并测试连接。"
            ));
        }
    } else {
        let source_row =
            sqlx::query("SELECT configured, profile_json FROM platform_state WHERE platform = ?1")
                .bind(source)
                .fetch_optional(pool)
                .await?;
        let source_configured: i64 = match source_row {
            Some(r) => {
                use sqlx::Row;
                r.get("configured")
            }
            None => 0,
        };
        if source_configured == 0 {
            return Err(anyhow::anyhow!(
                "源平台 {} 未登录或未完成配置，请先在“设置”中登录并校验。",
                source.to_uppercase()
            ));
        }
    }

    if target == "cinepersona" {
        if config.cinepersona.api_key.is_none() {
            return Err(anyhow::anyhow!(
                "CinePersona 未配置，请先在“设置”中填写 API Key 并测试连接。"
            ));
        }
    } else {
        let target_row =
            sqlx::query("SELECT configured, profile_json FROM platform_state WHERE platform = ?1")
                .bind(target)
                .fetch_optional(pool)
                .await?;
        let (target_configured, target_profile): (i64, Option<String>) = match target_row {
            Some(r) => {
                use sqlx::Row;
                (r.get("configured"), r.get("profile_json"))
            }
            None => (0, None),
        };
        if target_configured == 0 {
            return Err(anyhow::anyhow!(
                "目标平台 {} 未登录或未完成配置，请先在“设置”中登录并校验。",
                target.to_uppercase()
            ));
        }

        if target == "douban" {
            let cookie = config.platforms.douban.cookie.as_deref().unwrap_or("");
            let has_ck = cinerecord_platforms::douban_ck_from_cookie(cookie).is_some();
            let has_dbcl2 =
                cinerecord_platforms::extract_douban_user_id_from_cookie(cookie).is_some();
            if !has_ck || !has_dbcl2 {
                return Err(anyhow::anyhow!(
                    "豆瓣未登录或写入凭据缺失（缺少 dbcl2/ck Cookie），请先在“设置”中重新绑定完整 Cookie。"
                ));
            }
        }
    }

    Ok(())
}

pub async fn run_sync_preview(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    request: &SyncPreviewRequest,
    task: Option<&SyncTask>,
) -> Result<SyncPreviewResult> {
    if let Err(err) = validate_sync_platforms(
        pool,
        config,
        &request.source_platform,
        &request.target_platform,
    )
    .await
    {
        if let Some(task) = task {
            update_task_status(
                pool,
                &task.id,
                TaskStatus::Failed,
                json!({
                    "direction": format!("{}-to-{}", request.source_platform, request.target_platform),
                    "phase": "failed",
                    "error": err.to_string(),
                    "message": format!("同步验证失败: {}", err)
                }),
            )
            .await?;
        }
        return Err(err);
    }
    if let Some(task) = task {
        update_task_status(
            pool,
            &task.id,
            TaskStatus::Running,
            json!({
                "direction": format!("{}-to-{}", request.source_platform, request.target_platform),
                "phase": if request.refresh_before_sync { "refreshing" } else { "previewing" },
                "message": if request.refresh_before_sync { "正在刷新同步双方的本地库" } else { "正在使用本地库生成同步预览" }
            }),
        )
        .await?;
    }
    let task_id = task.map(|task| task.id.clone());
    let result = if request.refresh_before_sync {
        build_refreshed_sync_preview(pool, events, config, request, task_id.as_deref()).await?
    } else {
        build_local_sync_preview(pool, events, request, task_id.as_deref()).await?
    };
    if let Some(task) = task {
        update_task_status(pool, &task.id, TaskStatus::Succeeded, json!(result.clone())).await?;
    }
    emit_event(
        events,
        "sync.preview.ready",
        task.map(|task| task.id.clone()),
        json!(result),
    );
    Ok(result)
}

async fn build_refreshed_sync_preview(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    request: &SyncPreviewRequest,
    task_id: Option<&str>,
) -> Result<SyncPreviewResult> {
    refresh_platform_for_sync(
        pool,
        events,
        config,
        &request.source_platform,
        "源平台",
        task_id,
    )
    .await?;
    if request.target_platform == "cinepersona" {
        refresh_cinepersona_target(pool, events, config, task_id).await?;
    } else {
        refresh_platform_for_sync(
            pool,
            events,
            config,
            &request.target_platform,
            "目标平台",
            task_id,
        )
        .await?;
    }

    let source_items = list_library_items(pool, Some(&request.source_platform)).await?;
    let target_items = list_library_items(pool, Some(&request.target_platform)).await?;
    let result = build_sync_preview(
        &request.source_platform,
        &request.target_platform,
        &source_items,
        &target_items,
        request,
    )?;
    emit_event(
        events,
        "log",
        task_id.map(ToOwned::to_owned),
        json!({
            "level": "success",
            "message": format!(
                "同步预览已生成：{} -> {}，源 {} 条，目标 {} 条，候选 {} 条",
                request.source_platform.to_uppercase(),
                request.target_platform.to_uppercase(),
                result.source_count,
                result.target_count,
                result.preview_count
            )
        }),
    );
    Ok(result)
}

async fn build_local_sync_preview(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    request: &SyncPreviewRequest,
    task_id: Option<&str>,
) -> Result<SyncPreviewResult> {
    let source_items = list_library_items(pool, Some(&request.source_platform)).await?;
    let target_items = list_library_items(pool, Some(&request.target_platform)).await?;
    let result = build_sync_preview(
        &request.source_platform,
        &request.target_platform,
        &source_items,
        &target_items,
        request,
    )?;
    emit_event(
        events,
        "log",
        task_id.map(ToOwned::to_owned),
        json!({
            "level": "success",
            "message": format!(
                "同步预览已生成：{} -> {}，源 {} 条，目标 {} 条，候选 {} 条（本地库）",
                request.source_platform.to_uppercase(),
                request.target_platform.to_uppercase(),
                result.source_count,
                result.target_count,
                result.preview_count
            )
        }),
    );
    Ok(result)
}

/// Read what the connected CinePersona account really has. A key that may only write still
/// syncs, compared with the records this computer remembers.
async fn refresh_cinepersona_target(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    task_id: Option<&str>,
) -> Result<()> {
    let message = match fetch_cinepersona_movies(&config.cinepersona).await {
        Ok((_, records)) => {
            let count = store_cinepersona_library(pool, &records).await?;
            update_platform_local_counts(pool, "cinepersona", Some(count), None).await?;
            format!("目标平台 CINEPERSONA 已刷新：{count} 条")
        }
        Err(error) => format!("⚠️ 读取 CinePersona 片库失败，改用本地记录比对：{error}"),
    };
    emit_log(events, task_id.map(ToOwned::to_owned), message);
    Ok(())
}

async fn refresh_platform_for_sync(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    platform: &str,
    role: &str,
    task_id: Option<&str>,
) -> Result<FetchResult> {
    emit_event(
        events,
        "sync.progress",
        task_id.map(ToOwned::to_owned),
        json!({
            "phase": "library.refresh.started",
            "platform": platform,
            "role": role,
            "message": format!("正在刷新{role} {} 本地库", platform.to_uppercase())
        }),
    );

    let existing_records = list_library_items(pool, Some(platform))
        .await
        .unwrap_or_default();
    let (result, records) = match fetch_platform(platform, config).await {
        Ok(value) => value,
        Err(error) => {
            emit_event(
                events,
                "log",
                task_id.map(ToOwned::to_owned),
                json!({
                    "level": "error",
                    "message": format!("同步前刷新 {} 失败：{error}", platform.to_uppercase())
                }),
            );
            return Err(error);
        }
    };
    let records = merge_existing_library_metadata(records, &existing_records);
    replace_library_items(pool, platform, &records).await?;

    emit_event(
        events,
        "log",
        task_id.map(ToOwned::to_owned),
        json!({
            "level": "success",
            "message": format!(
                "{} {} 已刷新：{} 条",
                role,
                platform.to_uppercase(),
                result.stored_count
            )
        }),
    );
    emit_event(
        events,
        "sync.progress",
        task_id.map(ToOwned::to_owned),
        json!({
            "phase": "library.refresh.completed",
            "platform": platform,
            "role": role,
            "stored_count": result.stored_count,
            "message": format!("{role} {} 已刷新 · {} 条", platform.to_uppercase(), result.stored_count)
        }),
    );
    Ok(result)
}

pub async fn run_sync_execute(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    request: &SyncExecuteRequest,
    task: &SyncTask,
) -> Result<SyncExecuteResult> {
    if let Err(err) = validate_sync_platforms(
        pool,
        config,
        &request.source_platform,
        &request.target_platform,
    )
    .await
    {
        update_task_status(
            pool,
            &task.id,
            TaskStatus::Failed,
            json!({
                "direction": format!("{}-to-{}", request.source_platform, request.target_platform),
                "phase": "failed",
                "error": err.to_string(),
                "message": format!("同步验证失败: {}", err)
            }),
        )
        .await?;
        return Err(err);
    }
    update_task_status(pool, &task.id, TaskStatus::Running, task.payload.clone()).await?;

    update_task_status(
        pool,
        &task.id,
        TaskStatus::Running,
        json!({
            "direction": format!("{}-to-{}", request.source_platform, request.target_platform),
            "phase": if request.refresh_before_sync { "refreshing" } else { "previewing" },
            "message": if request.refresh_before_sync { "执行前正在刷新同步双方的本地库" } else { "正在使用本地库确认待执行条目" }
        }),
    )
    .await?;

    let preview_request = SyncPreviewRequest {
        source_platform: request.source_platform.clone(),
        target_platform: request.target_platform.clone(),
        recent_limit: request.recent_limit,
        only_new: request.only_new,
        overwrite: request.overwrite,
        default_rating: request.default_rating,
        refresh_before_sync: request.refresh_before_sync,
    };
    let mut preview = if request.refresh_before_sync {
        build_refreshed_sync_preview(pool, events, config, &preview_request, Some(&task.id)).await?
    } else {
        build_local_sync_preview(pool, events, &preview_request, Some(&task.id)).await?
    };
    if !request.selected_target_ids.is_empty() {
        let allowed = request
            .selected_target_ids
            .iter()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .collect::<std::collections::HashSet<_>>();
        preview.items.retain(|item| {
            allowed.contains(item.selection_key.as_str())
                || item
                    .target_linking_id
                    .as_deref()
                    .is_some_and(|value| allowed.contains(value))
        });
        preview.preview_count = preview.items.len();
    }
    emit_event(
        events,
        "sync.progress",
        Some(task.id.clone()),
        json!({
            "phase": "execution.prepared",
            "direction": &preview.direction,
            "current": 0,
            "total": preview.items.len(),
            "message": format!("执行清单已确认 · 共 {} 项", preview.items.len())
        }),
    );
    let result = if request.target_platform == "cinepersona" {
        run_cinepersona_sync_task(events, config, task, &preview, Duration::from_secs(3)).await?
    } else {
        execute_sync_with_progress(config, &preview, |payload| {
            emit_event(events, "sync.progress", Some(task.id.clone()), payload);
        })
        .await?
    };
    persist_successful_sync_items(pool, &request.target_platform, &preview, &result).await?;
    update_task_status(pool, &task.id, TaskStatus::Succeeded, json!(result.clone())).await?;
    emit_event(
        events,
        "sync.completed",
        Some(task.id.clone()),
        json!(result.clone()),
    );
    Ok(result)
}

async fn persist_successful_sync_items(
    pool: &SqlitePool,
    target_platform: &str,
    preview: &SyncPreviewResult,
    result: &SyncExecuteResult,
) -> Result<()> {
    let mut records = list_library_items(pool, Some(target_platform)).await?;
    let mut changed = false;

    for (preview_item, executed) in preview.items.iter().zip(result.items.iter()) {
        let unmatched = executed.reason.as_deref() == Some(CINEPERSONA_UNMATCHED);
        if executed.status != "success" && !unmatched {
            continue;
        }

        if let Some(existing) = records
            .iter_mut()
            .find(|record| record_matches_sync_target(record, target_platform, preview_item))
        {
            if executed.source_rating.is_some() && existing.rating != executed.source_rating {
                existing.rating = executed.source_rating;
                existing.rated_at = Some(Utc::now());
                changed = true;
            }
            continue;
        }

        let mut identifiers = preview_item.identifiers.clone();
        let target_id = executed.target_linking_id.clone();
        match target_platform {
            "imdb" => identifiers.imdb = target_id.clone(),
            "tmdb" => identifiers.tmdb = target_id.clone(),
            "douban" => identifiers.douban = target_id.clone(),
            "trakt" => {
                if target_id
                    .as_deref()
                    .is_some_and(|value| value.chars().all(|ch| ch.is_ascii_digit()))
                {
                    identifiers.trakt = target_id.clone();
                }
            }
            _ => {}
        }
        let external_id = match target_platform {
            "imdb" => identifiers.imdb.clone(),
            "tmdb" => identifiers.tmdb.clone(),
            "douban" => identifiers.douban.clone(),
            "trakt" => identifiers.trakt.clone(),
            _ => target_id.clone(),
        };
        let mut raw_json = json!({
            "IMDb ID": identifiers.imdb,
            "TMDB ID": identifiers.tmdb,
            "Trakt ID": identifiers.trakt,
            "douban_id": identifiers.douban,
            "sync_source": preview_item.source_platform,
            "sync_target": target_platform,
        });
        if preview_item.is_tv {
            raw_json["Type"] = json!("tv");
        }
        if unmatched {
            raw_json["unmatched"] = json!(true);
        }
        records.push(MovieRecord {
            id: Uuid::new_v4().to_string(),
            platform: target_platform.to_string(),
            title: executed.title.clone(),
            year: executed.year,
            rating: executed.source_rating,
            rated_at: Some(Utc::now()),
            external_id,
            source_url: executed.target_url.clone(),
            identifiers,
            raw_json,
        });
        changed = true;
    }

    if changed {
        replace_library_items(pool, target_platform, &records).await?;
        update_platform_local_counts(pool, target_platform, Some(records.len()), None).await?;
    }
    Ok(())
}

fn record_matches_sync_target(
    record: &MovieRecord,
    target_platform: &str,
    item: &cinerecord_core::SyncPreviewItem,
) -> bool {
    match target_platform {
        "imdb" => {
            record.identifiers.imdb.is_some() && record.identifiers.imdb == item.identifiers.imdb
        }
        "tmdb" => {
            record.identifiers.tmdb.is_some() && record.identifiers.tmdb == item.identifiers.tmdb
        }
        "douban" => {
            record.identifiers.douban.is_some()
                && record.identifiers.douban == item.identifiers.douban
        }
        "trakt" => {
            (record.identifiers.trakt.is_some()
                && record.identifiers.trakt == item.identifiers.trakt)
                || (record.identifiers.imdb.is_some()
                    && record.identifiers.imdb == item.identifiers.imdb)
                || (record.identifiers.tmdb.is_some()
                    && record.identifiers.tmdb == item.identifiers.tmdb)
        }
        _ => record.external_id.is_some() && record.external_id == item.target_linking_id,
    }
}

pub async fn run_import_legacy(
    paths: &StoragePaths,
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    platform: &str,
    task: &SyncTask,
) -> Result<cinerecord_storage::LibrarySnapshot> {
    update_task_status(pool, &task.id, TaskStatus::Running, task.payload.clone()).await?;
    emit_log(
        events,
        Some(task.id.clone()),
        format!("正在导入旧版 CSV：{platform}"),
    );

    let snapshot = import_legacy_csv(paths, platform, config, pool).await?;
    let payload = json!({
        "platform": snapshot.platform,
        "item_count": snapshot.item_count,
        "source": "legacy_csv"
    });
    update_task_status(pool, &task.id, TaskStatus::Succeeded, payload.clone()).await?;
    emit_event(events, "fetch.completed", Some(task.id.clone()), payload);
    Ok(snapshot)
}

pub async fn run_scheduled_sync_task(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    config: &AppConfig,
    task: &ScheduledTask,
    next_run_at: Option<chrono::DateTime<Utc>>,
) -> Result<SyncExecuteResult> {
    emit_scheduled_log(
        pool,
        events,
        task,
        "start",
        format!(
            "开始执行定时同步 {} -> {}",
            task.source_platform, task.target_platform
        ),
    )
    .await?;

    let request = SyncExecuteRequest {
        source_platform: task.source_platform.clone(),
        target_platform: task.target_platform.clone(),
        recent_limit: task.recent_limit,
        only_new: task.only_new,
        overwrite: task.overwrite,
        default_rating: task.default_rating,
        refresh_before_sync: true,
        selected_target_ids: Vec::new(),
    };

    let result = run_sync_execute(
        pool,
        events,
        config,
        &request,
        &SyncTask {
            id: format!("scheduled-{}", task.id),
            name: task.name.clone(),
            kind: cinerecord_core::TaskKind::SyncExecute,
            status: TaskStatus::Running,
            payload: json!({
                "scheduled_task_id": task.id,
                "direction": format!("{}-to-{}", task.source_platform, task.target_platform)
            }),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        },
    )
    .await;

    match result {
        Ok(result) => {
            let summary = format!(
                "完成：成功 {}，跳过 {}，失败 {}",
                result.success_count, result.skipped_count, result.failed_count
            );
            complete_scheduled_task_run(pool, &task.id, next_run_at, Some(&summary)).await?;
            if let Some(updated) = get_scheduled_task(pool, &task.id).await? {
                emit_event(
                    events,
                    "scheduled.task.updated",
                    Some(task.id.clone()),
                    json!(updated),
                );
            }
            emit_scheduled_log(pool, events, task, "success", summary).await?;
            Ok(result)
        }
        Err(error) => {
            let message = format!("执行失败：{error}");
            complete_scheduled_task_run(pool, &task.id, next_run_at, Some(&message)).await?;
            if let Some(updated) = get_scheduled_task(pool, &task.id).await? {
                emit_event(
                    events,
                    "scheduled.task.updated",
                    Some(task.id.clone()),
                    json!(updated),
                );
            }
            emit_scheduled_log(pool, events, task, "error", message.clone()).await?;
            Err(error)
        }
    }
}

fn emit_log(events: &Sender<AppEvent>, task_id: Option<String>, message: String) {
    emit_event(
        events,
        "log",
        task_id,
        json!({
            "message": message,
            "level": "info"
        }),
    );
}

fn emit_event(
    events: &Sender<AppEvent>,
    event_type: &str,
    task_id: Option<String>,
    payload: serde_json::Value,
) {
    let event = AppEvent {
        event_type: event_type.to_string(),
        task_id,
        timestamp: Utc::now(),
        payload,
    };
    let _ = events.send(event);
    info!(target: "cinerecord.events", event_type);
}

async fn emit_scheduled_log(
    pool: &SqlitePool,
    events: &Sender<AppEvent>,
    task: &ScheduledTask,
    log_type: &str,
    message: String,
) -> Result<()> {
    let log = ScheduledTaskLog {
        id: Uuid::new_v4().to_string(),
        task_id: Some(task.id.clone()),
        task_name: task.name.clone(),
        source_platform: Some(task.source_platform.clone()),
        target_platform: Some(task.target_platform.clone()),
        log_type: log_type.to_string(),
        message: message.clone(),
        created_at: Utc::now(),
    };
    add_scheduled_task_log(pool, &log).await?;
    emit_event(
        events,
        "scheduled.task.log",
        Some(task.id.clone()),
        json!(log),
    );
    Ok(())
}

/// How long a sync waits for CinePersona without seeing any progress.
const CINEPERSONA_SYNC_IDLE: Duration = Duration::from_secs(60);
const CINEPERSONA_UNMATCHED: &str = "CinePersona 没有匹配到这部影视";

async fn run_cinepersona_sync_task(
    events: &Sender<AppEvent>,
    config: &AppConfig,
    task: &SyncTask,
    preview: &SyncPreviewResult,
    poll: Duration,
) -> Result<SyncExecuteResult> {
    let items = preview
        .items
        .iter()
        .filter(|item| item.action != "skip" && item.reason.is_none())
        .collect::<Vec<_>>();
    let payloads = items
        .iter()
        .map(|item| {
            CinePersonaActivity {
                title: &item.title,
                year: item.year,
                identifiers: &item.identifiers,
                source_platform: &item.source_platform,
                watched: true,
                rating: item.source_rating,
                date: item.source_rated_at,
                is_tv: item.is_tv,
            }
            .to_json()
        })
        .collect::<Vec<_>>();
    let describe = |status: &PushStatus| match status {
        PushStatus::Submitted => ("success", "已提交，CinePersona 正在处理".to_string()),
        PushStatus::Failed(reason) => ("failed", format!("提交失败：{reason}")),
        PushStatus::Deferred => (
            "skipped",
            "CinePersona 今日额度已用完，请明天再同步".to_string(),
        ),
    };
    let report = push_cinepersona_items(&config.cinepersona, &payloads, false, |range, status| {
        let (status, reason) = describe(status);
        for index in range {
            emit_event(
                events,
                "sync.progress",
                Some(task.id.clone()),
                json!({
                    "phase": "item.completed",
                    "direction": &preview.direction,
                    "current": index + 1,
                    "total": items.len(),
                    "title": items[index].title,
                    "status": status,
                    "message": format!("{}/{} · {} · {reason}", index + 1, items.len(), items[index].title)
                }),
            );
        }
    })
    .await?;

    let submitted = report
        .statuses
        .iter()
        .filter(|status| **status == PushStatus::Submitted)
        .count();
    let log = |message: String| emit_log(events, Some(task.id.clone()), message);
    let mut unmatched = HashSet::new();
    let mut stored_note = "已提交，CinePersona 正在处理".to_string();
    if submitted > 0 {
        log("已提交，等待 CinePersona 匹配…".to_string());
        match wait_until_processed(
            config,
            &report.job_ids,
            submitted,
            poll,
            CINEPERSONA_SYNC_IDLE,
            &log,
        )
        .await
        {
            Ok(outcome) => {
                let waiting = submitted.saturating_sub(outcome.processed);
                log(format!(
                    "CinePersona 已存入 {} 条，没匹配上 {} 条，失败 {} 条，还在处理 {waiting} 条",
                    outcome.stored,
                    outcome.unmatched.len(),
                    outcome.failed
                ));
                if waiting == 0 && outcome.failed == 0 {
                    stored_note = "CinePersona 已存入".to_string();
                }
                unmatched.extend(outcome.unmatched);
            }
            Err(error) => log(format!("⚠️ 查询导入结果失败：{error}")),
        }
    }

    let mut statuses = report.statuses.iter();
    let executed = preview
        .items
        .iter()
        .map(|item| {
            let (status, reason) = if item.action == "skip" || item.reason.is_some() {
                ("skipped", item.reason.clone())
            } else {
                match statuses.next() {
                    Some(PushStatus::Submitted) if unmatched.contains(&item.title) => {
                        ("failed", Some(CINEPERSONA_UNMATCHED.to_string()))
                    }
                    Some(PushStatus::Submitted) => ("success", Some(stored_note.clone())),
                    Some(status) => {
                        let (status, reason) = describe(status);
                        (status, Some(reason))
                    }
                    None => ("failed", None),
                }
            };
            cinerecord_core::SyncExecutionItem {
                title: item.title.clone(),
                year: item.year,
                status: status.to_string(),
                reason,
                target_linking_id: item
                    .identifiers
                    .imdb
                    .clone()
                    .or_else(|| item.identifiers.tmdb.clone()),
                source_rating: item.source_rating,
                source_url: item.source_url.clone(),
                target_url: None,
            }
        })
        .collect::<Vec<_>>();
    let count = |status: &str| executed.iter().filter(|item| item.status == status).count();
    Ok(SyncExecuteResult {
        direction: preview.direction.clone(),
        success_count: count("success"),
        failed_count: count("failed"),
        skipped_count: count("skipped"),
        items: executed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cinerecord_core::{MovieIdentifiers, SyncExecutionItem, SyncPreviewItem};
    use cinerecord_storage::{connect, list_platforms};

    #[tokio::test]
    async fn successful_sync_is_added_to_target_library_and_counts() {
        let root = std::env::temp_dir().join(format!("cinerecord-jobs-test-{}", Uuid::new_v4()));
        let paths = StoragePaths::from_repo_root(&root);
        let pool = connect(&paths)
            .await
            .expect("test storage should initialize");
        upsert_platform_state(
            &pool,
            "trakt",
            true,
            Some("Trakt test account"),
            Some(&json!({"display_name": "tester", "watched": 0})),
        )
        .await
        .expect("platform state should initialize");

        let preview = SyncPreviewResult {
            direction: "imdb-to-trakt".to_string(),
            source_count: 1,
            target_count: 0,
            preview_count: 1,
            items: vec![SyncPreviewItem {
                selection_key: String::new(),
                source_rated_at: None,
                title: "Chef".to_string(),
                year: Some(2014),
                source_platform: "imdb".to_string(),
                target_platform: "trakt".to_string(),
                source_rating: Some(7.0),
                target_existing_rating: None,
                source_url: Some("https://www.imdb.com/title/tt2883512/".to_string()),
                target_linking_id: Some("tt2883512".to_string()),
                identifiers: MovieIdentifiers {
                    imdb: Some("tt2883512".to_string()),
                    ..MovieIdentifiers::default()
                },
                is_tv: false,
                action: "new".to_string(),
                reason: None,
            }],
        };
        let result = SyncExecuteResult {
            direction: preview.direction.clone(),
            success_count: 1,
            failed_count: 0,
            skipped_count: 0,
            items: vec![SyncExecutionItem {
                title: "Chef".to_string(),
                year: Some(2014),
                source_rating: Some(7.0),
                source_url: Some("https://www.imdb.com/title/tt2883512/".to_string()),
                target_linking_id: Some("tt2883512".to_string()),
                target_url: Some("https://trakt.tv/search/imdb/tt2883512".to_string()),
                status: "success".to_string(),
                reason: None,
            }],
        };

        persist_successful_sync_items(&pool, "trakt", &preview, &result)
            .await
            .expect("successful sync should persist");

        let records = list_library_items(&pool, Some("trakt"))
            .await
            .expect("target library should load");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].identifiers.imdb.as_deref(), Some("tt2883512"));
        assert_eq!(records[0].rating, Some(7.0));

        let mut config = AppConfig::default();
        config.platforms.trakt.client_id = Some("test-client".to_string());
        config.platforms.trakt.access_token = Some("test-token".to_string());
        let platforms = list_platforms(&config, &pool)
            .await
            .expect("platform state should load");
        let trakt = platforms
            .iter()
            .find(|platform| platform.id == "trakt")
            .expect("trakt descriptor should exist");
        assert_eq!(
            trakt
                .status
                .profile
                .as_ref()
                .and_then(|profile| profile.get("watched")),
            Some(&json!(1))
        );

        pool.close().await;
        tokio::fs::remove_dir_all(root).await.ok();
    }

    #[tokio::test]
    async fn douban_sync_persists_resolved_subject_id() {
        let root = std::env::temp_dir().join(format!("cinerecord-douban-test-{}", Uuid::new_v4()));
        let paths = StoragePaths::from_repo_root(&root);
        let pool = connect(&paths)
            .await
            .expect("test storage should initialize");

        let preview = SyncPreviewResult {
            direction: "trakt-to-douban".to_string(),
            source_count: 1,
            target_count: 0,
            preview_count: 1,
            items: vec![SyncPreviewItem {
                selection_key: String::new(),
                source_rated_at: None,
                title: "Fear and Desire".to_string(),
                year: Some(1953),
                source_platform: "trakt".to_string(),
                target_platform: "douban".to_string(),
                source_rating: None,
                target_existing_rating: None,
                source_url: None,
                target_linking_id: Some("tt0045758".to_string()),
                identifiers: MovieIdentifiers {
                    imdb: Some("tt0045758".to_string()),
                    ..MovieIdentifiers::default()
                },
                is_tv: false,
                action: "new".to_string(),
                reason: None,
            }],
        };
        let result = SyncExecuteResult {
            direction: preview.direction.clone(),
            success_count: 1,
            failed_count: 0,
            skipped_count: 0,
            items: vec![SyncExecutionItem {
                title: "Fear and Desire".to_string(),
                year: Some(1953),
                source_rating: None,
                source_url: None,
                target_linking_id: Some("1293398".to_string()),
                target_url: Some("https://movie.douban.com/subject/1293398/".to_string()),
                status: "success".to_string(),
                reason: None,
            }],
        };

        persist_successful_sync_items(&pool, "douban", &preview, &result)
            .await
            .expect("resolved Douban item should persist");

        let records = list_library_items(&pool, Some("douban"))
            .await
            .expect("Douban library should load");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].identifiers.douban.as_deref(), Some("1293398"));
        assert_eq!(records[0].identifiers.imdb.as_deref(), Some("tt0045758"));

        pool.close().await;
        tokio::fs::remove_dir_all(root).await.ok();
    }

    /// A CinePersona stand-in: `library` is what the account holds, `sent` what it received.
    /// Titles in `unknown` are never matched.
    struct FakeCinePersona {
        library: std::sync::Mutex<Vec<serde_json::Value>>,
        sent: std::sync::Mutex<Vec<serde_json::Value>>,
        unknown: Vec<&'static str>,
    }

    impl FakeCinePersona {
        fn take_sent(&self) -> Vec<String> {
            std::mem::take(&mut *self.sent.lock().unwrap())
                .iter()
                .map(|item| item["fallback"]["title"].as_str().unwrap().to_string())
                .collect()
        }

        fn reply(&self, request: &str, body: &str) -> serde_json::Value {
            if request.starts_with("GET /open/v1/library") {
                return json!({ "activities": *self.library.lock().unwrap(), "paging": { "hasMore": false } });
            }
            if request.starts_with("POST /open/v1/sync") {
                let body: serde_json::Value = serde_json::from_str(body).unwrap();
                *self.sent.lock().unwrap() = body["items"].as_array().unwrap().clone();
                return json!({ "jobs": [{ "taskId": "job" }] });
            }
            let sent = self.sent.lock().unwrap();
            let unmatched = sent
                .iter()
                .map(|item| item["fallback"].clone())
                .filter(|item| self.unknown.contains(&item["title"].as_str().unwrap()))
                .collect::<Vec<_>>();
            json!({ "jobs": [{ "status": "succeeded", "itemCount": sent.len(),
                "stored": sent.len() - unmatched.len(), "failed": 0, "unmatchedItems": unmatched }] })
        }
    }

    async fn serve(fake: std::sync::Arc<FakeCinePersona>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                let mut buffer = vec![0; 65536];
                let (head, body) = loop {
                    let size = stream.read(&mut buffer).await.unwrap();
                    data.extend_from_slice(&buffer[..size]);
                    let text = String::from_utf8_lossy(&data).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .to_lowercase()
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
                        .unwrap_or(0);
                    if body.len() >= length {
                        break (head.to_string(), body.to_string());
                    }
                };
                let reply = fake.reply(&head, &body).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        url
    }

    #[tokio::test]
    async fn cinepersona_sync_follows_what_the_account_really_has() {
        let root = std::env::temp_dir().join(format!("cinerecord-cp-test-{}", Uuid::new_v4()));
        let pool = connect(&StoragePaths::from_repo_root(&root)).await.unwrap();
        let (events, _keep) = tokio::sync::broadcast::channel(256);
        let fake = std::sync::Arc::new(FakeCinePersona {
            library: Default::default(),
            sent: Default::default(),
            unknown: vec!["冷门片"],
        });
        let mut config = AppConfig::default();
        config.cinepersona.api_key = Some("first".into());
        config.cinepersona.base_url = Some(serve(fake.clone()).await);

        let record = |title: &str, tmdb: &str, kind: &str, rating| MovieRecord {
            id: format!("trakt:{tmdb}"),
            platform: "trakt".into(),
            title: title.into(),
            year: Some(2000),
            rating,
            rated_at: Some(Utc::now()),
            external_id: Some(tmdb.into()),
            source_url: None,
            identifiers: MovieIdentifiers {
                tmdb: Some(tmdb.into()),
                ..MovieIdentifiers::default()
            },
            raw_json: json!({ "TMDB ID": tmdb, "Type": kind }),
        };
        let source = [
            record("影片", "9000001", "movie", Some(8.0)),
            record("未评分", "9000002", "movie", None),
            record("某剧", "9000003", "tv", Some(9.0)),
            record("冷门片", "9000004", "movie", Some(7.0)),
        ];
        replace_library_items(&pool, "trakt", &source)
            .await
            .unwrap();

        let task = SyncTask {
            id: "task".into(),
            name: "task".into(),
            kind: cinerecord_core::TaskKind::SyncExecute,
            status: TaskStatus::Running,
            payload: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let request = SyncPreviewRequest {
            source_platform: "trakt".into(),
            target_platform: "cinepersona".into(),
            recent_limit: 0,
            only_new: true,
            overwrite: false,
            default_rating: None,
            refresh_before_sync: false,
        };
        let sync = async || {
            refresh_cinepersona_target(&pool, &events, &config, None)
                .await
                .unwrap();
            let preview = build_local_sync_preview(&pool, &events, &request, None)
                .await
                .unwrap();
            let poll = Duration::from_millis(1);
            let result = run_cinepersona_sync_task(&events, &config, &task, &preview, poll)
                .await
                .unwrap();
            persist_successful_sync_items(&pool, "cinepersona", &preview, &result)
                .await
                .unwrap();
            let sent = fake.sent.lock().unwrap().clone();
            let mut titles = fake.take_sent();
            titles.sort();
            (titles, result, sent)
        };

        // Everything is sent, the show as a show; the unmatched film is not called a success.
        let all = ["冷门片", "影片", "未评分", "某剧"];
        let (titles, result, sent) = sync().await;
        assert_eq!(titles, all);
        assert_eq!((result.success_count, result.failed_count), (3, 1));
        for item in &sent {
            let is_show = item["fallback"]["title"] == "某剧";
            assert_eq!(item["mediaType"] == "tv", is_show);
        }

        // The account shows one film under another title; nothing is sent a second time.
        let shown = |title: &str, tmdb: i64| {
            json!({ "status": "WATCHED", "rating": 8, "movie": { "id": title, "titleEn": title,
                "tmdbId": tmdb, "releaseYear": 2000 } })
        };
        *fake.library.lock().unwrap() = vec![shown("Film", 9000001)];
        let (titles, result, _) = sync().await;
        assert!(titles.is_empty(), "{titles:?}");
        assert_eq!(result.skipped_count, 4);

        // Cleared on the site: everything is sent again.
        fake.library.lock().unwrap().clear();
        assert_eq!(sync().await.0, all);

        // Another account that already has films of its own gets everything it lacks.
        cinerecord_storage::forget_cinepersona_account(&pool)
            .await
            .unwrap();
        *fake.library.lock().unwrap() = vec![shown("Other", 9000009)];
        assert_eq!(sync().await.0, all);

        pool.close().await;
        tokio::fs::remove_dir_all(root).await.ok();
    }
}
