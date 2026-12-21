use std::{collections::HashSet, ops::Range, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use cinerecord_core::{
    CinePersonaConfig, FetchResult, MovieIdentifiers, MovieRecord, PlatformValidationResult,
    WishlistRecord,
};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

pub const DEFAULT_CINEPERSONA_URL: &str = "https://cinepersona.com";
/// Open API limits: 100 items per write or page, and no offsets above 5000.
const BATCH_SIZE: usize = 100;
const MAX_OFFSET: usize = 5000;
const MAX_JOB_IDS: usize = 50;
/// Wait out a per-minute limit, but give up on hourly or daily quotas.
const MAX_RATE_WAIT_SECS: u64 = 90;

struct CinePersonaClient {
    http: Client,
    base_url: String,
    api_key: String,
}

struct ApiReply {
    status: StatusCode,
    retry_after: Option<u64>,
    /// Items that still fit into today's quota, when that is what rejected the request.
    items_left: Option<usize>,
    body: Value,
}

impl ApiReply {
    fn error(&self) -> String {
        let detail = self
            .body
            .get("error")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        match self.status {
            StatusCode::UNAUTHORIZED => "API Key 无效或已撤销".to_string(),
            StatusCode::FORBIDDEN => format!("API Key 权限不足：{detail}"),
            status => format!("HTTP {status} {detail}").trim().to_string(),
        }
    }
}

impl CinePersonaClient {
    fn new(config: &CinePersonaConfig) -> Result<Self> {
        let api_key = config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .context("未配置 CinePersona API Key")?;
        let base_url = config
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(DEFAULT_CINEPERSONA_URL);
        Ok(Self {
            http: Client::builder()
                .user_agent("CineRecord/2.0")
                .timeout(Duration::from_secs(30))
                .build()?,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
        })
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<ApiReply> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut request = self
                .http
                .request(method.clone(), format!("{}/open/v1{path}", self.base_url))
                .bearer_auth(&self.api_key)
                .query(query);
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = request
                .send()
                .await
                .map_err(|error| anyhow!("无法访问 CinePersona：{}", error.without_url()))?;
            let status = response.status();
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let header = |name: &str| {
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
            };
            let items_left = header("x-ratelimit-window")
                .filter(|window| *window == "24h")
                .and_then(|_| header("x-ratelimit-remaining")?.parse::<usize>().ok());
            if status == StatusCode::TOO_MANY_REQUESTS && attempt < 4 {
                if let Some(wait) = retry_after.filter(|wait| *wait <= MAX_RATE_WAIT_SECS) {
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
            }
            let body = response.json().await.unwrap_or(Value::Null);
            return Ok(ApiReply {
                status,
                retry_after,
                items_left,
                body,
            });
        }
    }

    async fn list_page(
        &self,
        path: &str,
        limit: usize,
        offset: usize,
        before: Option<&str>,
    ) -> Result<Value> {
        let mut query = vec![("limit", limit.to_string()), ("offset", offset.to_string())];
        if let Some(before) = before {
            query.push(("watchedBefore", before.to_string()));
        }
        let reply = self.request(Method::GET, path, &query, None).await?;
        if !reply.status.is_success() {
            bail!("读取 CinePersona 失败：{}", reply.error());
        }
        Ok(reply.body)
    }

    /// Read a whole list, newest first. Past the server's offset limit, continue from the
    /// date of the last item seen.
    async fn list_all(&self, path: &str, key: &str) -> Result<Vec<Value>> {
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        let mut before: Option<String> = None;
        let mut offset = 0;
        loop {
            let page = self
                .list_page(path, BATCH_SIZE, offset, before.as_deref())
                .await?;
            let entries = page
                .get(key)
                .and_then(|value| value.as_array())
                .with_context(|| format!("CinePersona 返回的数据缺少 {key}"))?;
            let last_date = entries
                .last()
                .and_then(|entry| {
                    ["watchedAt", "loggedAt", "addedAt"]
                        .iter()
                        .find_map(|key| entry.get(*key).and_then(|value| value.as_str()))
                })
                .map(ToOwned::to_owned);
            for entry in entries {
                if let Some(id) = entry.pointer("/movie/id").and_then(|value| value.as_str()) {
                    if seen.insert(id.to_string()) {
                        items.push(entry.clone());
                    }
                }
            }
            let has_more = page
                .pointer("/paging/hasMore")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if !has_more || entries.is_empty() {
                return Ok(items);
            }
            offset += BATCH_SIZE;
            if offset > MAX_OFFSET {
                if last_date.is_none() || last_date == before {
                    bail!("CinePersona 记录过多，无法完整读取");
                }
                before = last_date;
                offset = 0;
            }
        }
    }
}

pub async fn test_cinepersona(config: &CinePersonaConfig) -> Result<PlatformValidationResult> {
    let result = |success: bool, message: String, profile: Option<Value>| {
        Ok(PlatformValidationResult {
            platform: "cinepersona".to_string(),
            success,
            message,
            profile,
        })
    };
    let client = match CinePersonaClient::new(config) {
        Ok(client) => client,
        Err(error) => return result(false, error.to_string(), None),
    };
    let reply = match client.request(Method::GET, "/me", &[], None).await {
        Ok(reply) => reply,
        Err(error) => return result(false, error.to_string(), None),
    };
    if reply.status.is_success() {
        let user = reply.body.get("user").cloned().unwrap_or(Value::Null);
        let text = |key: &str| {
            user.get(key)
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
        };
        let name = text("name").or_else(|| text("handle"));
        let profile = json!({
            "user_id": text("handle").or_else(|| text("id")),
            "username": name,
            "display_name": name,
            "avatar": text("image"),
        });
        let display = name.unwrap_or("CinePersona 用户").to_string();
        return result(
            true,
            format!("CinePersona 已连接 · 用户: {display}"),
            Some(profile),
        );
    }
    // Keys issued by device sign-in can read the library but not the profile.
    if reply.status == StatusCode::FORBIDDEN
        && client.list_page("/library", 1, 0, None).await.is_ok()
    {
        return result(
            true,
            "CinePersona 已连接".to_string(),
            Some(json!({ "display_name": config.username })),
        );
    }
    result(false, format!("连接失败：{}", reply.error()), None)
}

struct ListedMovie {
    id: String,
    title: String,
    year: Option<i32>,
    url: Option<String>,
    identifiers: MovieIdentifiers,
}

fn parse_movie(entry: &mut Value) -> Option<ListedMovie> {
    let movie = entry.get("movie")?.clone();
    let text = |key: &str| {
        movie
            .get(key)
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .map(ToOwned::to_owned)
    };
    let title_en = text("titleEn");
    if let (Some(object), Some(title)) = (entry.as_object_mut(), &title_en) {
        object.insert("original_title".to_string(), json!(title));
    }
    Some(ListedMovie {
        id: text("id")?,
        title: text("titleLocalized")
            .or(title_en)
            .unwrap_or_else(|| "Unknown".to_string()),
        year: movie
            .get("releaseYear")
            .and_then(|value| value.as_i64())
            .map(|year| year as i32),
        url: text("url"),
        identifiers: MovieIdentifiers {
            imdb: text("imdbId"),
            tmdb: movie
                .get("tmdbId")
                .and_then(|value| value.as_i64())
                .map(|id| id.to_string()),
            ..MovieIdentifiers::default()
        },
    })
}

fn parse_date(entry: &Value, key: &str) -> Option<DateTime<Utc>> {
    entry
        .get(key)
        .and_then(|value| value.as_str())
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|date| date.with_timezone(&Utc))
}

pub async fn fetch_cinepersona_movies(
    config: &CinePersonaConfig,
) -> Result<(FetchResult, Vec<MovieRecord>)> {
    let entries = CinePersonaClient::new(config)?
        .list_all("/library", "activities")
        .await?;
    let records = entries
        .into_iter()
        // The endpoint also lists films the user gave up on.
        .filter(|entry| entry.get("status").and_then(|value| value.as_str()) != Some("DROPPED"))
        .filter_map(|mut entry| {
            let movie = parse_movie(&mut entry)?;
            Some(MovieRecord {
                id: format!("cinepersona:{}", movie.id),
                platform: "cinepersona".to_string(),
                title: movie.title,
                year: movie.year,
                rating: entry.get("rating").and_then(|value| value.as_f64()),
                rated_at: parse_date(&entry, "watchedAt"),
                external_id: Some(movie.id),
                source_url: movie.url,
                identifiers: movie.identifiers,
                raw_json: entry,
            })
        })
        .collect::<Vec<_>>();
    Ok((
        FetchResult {
            platform: "cinepersona".to_string(),
            item_count: records.len(),
            stored_count: records.len(),
        },
        records,
    ))
}

pub async fn fetch_cinepersona_wishlist(
    config: &CinePersonaConfig,
) -> Result<(Value, Vec<WishlistRecord>)> {
    let entries = CinePersonaClient::new(config)?
        .list_all("/watchlist", "items")
        .await?;
    let records = entries
        .into_iter()
        .filter_map(|mut entry| {
            let movie = parse_movie(&mut entry)?;
            Some(WishlistRecord {
                id: format!("cinepersona:{}", movie.id),
                platform: "cinepersona".to_string(),
                title: movie.title,
                year: movie.year,
                external_id: Some(movie.id),
                source_url: movie.url,
                identifiers: movie.identifiers,
                created_at: parse_date(&entry, "addedAt"),
                raw_json: entry,
            })
        })
        .collect::<Vec<_>>();
    Ok((
        json!({
            "platform": "cinepersona",
            "item_count": records.len(),
            "stored_count": records.len(),
            "implemented": true
        }),
        records,
    ))
}

/// A pending browser sign-in: the user approves `userCode` on the verification page.
pub async fn start_cinepersona_login(base_url: &str) -> Result<Value> {
    device_request(base_url, "code", json!({ "clientName": "CineRecord" })).await
}

/// Returns the reply with its `status`; `approved` carries the new `apiKey`, only once.
pub async fn poll_cinepersona_login(base_url: &str, device_code: &str) -> Result<Value> {
    device_request(base_url, "poll", json!({ "deviceCode": device_code })).await
}

async fn device_request(base_url: &str, step: &str, body: Value) -> Result<Value> {
    let response = Client::builder()
        .user_agent("CineRecord/2.0")
        .timeout(Duration::from_secs(30))
        .build()?
        .post(format!(
            "{}/open/v1/device/{step}",
            base_url.trim().trim_end_matches('/')
        ))
        .json(&body)
        .send()
        .await
        .map_err(|error| anyhow!("无法访问 CinePersona：{}", error.without_url()))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let detail = body["error"].as_str().unwrap_or("");
        bail!("CinePersona 授权失败：HTTP {status} {detail}");
    }
    Ok(body)
}

/// What CinePersona did with submitted records.
#[derive(Debug, Default)]
pub struct ImportOutcome {
    /// Records whose batch has been fully processed.
    pub processed: usize,
    pub stored: usize,
    pub failed: usize,
    pub unmatched: Vec<String>,
}

pub async fn fetch_cinepersona_import_outcome(
    config: &CinePersonaConfig,
    job_ids: &[String],
) -> Result<ImportOutcome> {
    let client = CinePersonaClient::new(config)?;
    let mut outcome = ImportOutcome::default();
    for ids in job_ids.chunks(MAX_JOB_IDS) {
        let reply = client
            .request(Method::GET, "/sync/jobs", &[("ids", ids.join(","))], None)
            .await?;
        if !reply.status.is_success() {
            bail!(reply.error());
        }
        for job in reply.body["jobs"].as_array().into_iter().flatten() {
            if !matches!(job["status"].as_str(), Some("succeeded" | "failed")) {
                continue;
            }
            let count = |key: &str| job[key].as_u64().unwrap_or(0) as usize;
            outcome.processed += count("itemCount");
            outcome.stored += count("stored");
            outcome.failed += count("failed");
            outcome.unmatched.extend(
                job["unmatchedItems"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item["title"].as_str().map(ToOwned::to_owned)),
            );
        }
    }
    Ok(outcome)
}

/// One record to send to CinePersona.
pub struct CinePersonaActivity<'a> {
    pub title: &'a str,
    pub year: Option<i32>,
    pub identifiers: &'a MovieIdentifiers,
    pub source_platform: &'a str,
    pub watched: bool,
    pub rating: Option<f64>,
    pub date: Option<DateTime<Utc>>,
    pub is_tv: bool,
}

impl CinePersonaActivity<'_> {
    pub fn to_json(&self) -> Value {
        let ids = self.identifiers;
        let douban = ids
            .douban
            .as_deref()
            .filter(|id| !id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit()));
        // The server keeps a single source id and reads it as the id of `source`, preferring
        // Trakt's. So name Douban when its id is present, and send a Trakt id only for Trakt.
        let source = if douban.is_some() {
            "DOUBAN".to_string()
        } else {
            self.source_platform.to_uppercase()
        };
        let mut id_json = serde_json::Map::new();
        if let Some(imdb) = ids.imdb.as_deref().filter(|id| id.starts_with("tt")) {
            id_json.insert("imdb".to_string(), json!(imdb));
        }
        if let Some(tmdb) = ids.tmdb.as_deref().and_then(|id| id.parse::<i64>().ok()) {
            id_json.insert("tmdb".to_string(), json!(tmdb));
        }
        if let Some(douban) = douban {
            id_json.insert("douban".to_string(), json!(douban));
        } else if source == "TRAKT" {
            if let Some(trakt) = &ids.trakt {
                id_json.insert("trakt".to_string(), json!(trakt));
            }
        }
        if let Some(letterboxd) = &ids.letterboxd {
            id_json.insert("letterboxd".to_string(), json!(letterboxd));
        }

        let mut activity = json!({
            "source": source,
            "status": if self.watched { "WATCHED" } else { "PLAN_TO_WATCH" },
        });
        // One out-of-range rating would make the server reject the whole batch.
        if let Some(rating) = self
            .rating
            .filter(|r| self.watched && (0.5..=10.0).contains(r))
        {
            activity["rating"] = json!(rating);
        }
        if let Some(date) = self.date {
            activity["date"] = json!(date.to_rfc3339());
            activity["logDate"] = json!(date.to_rfc3339());
        }
        let mut item = json!({
            "ids": id_json,
            "activity": activity,
            "fallback": { "title": self.title, "year": self.year },
        });
        if self.is_tv {
            item["mediaType"] = json!("tv");
        }
        item
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PushStatus {
    /// Accepted by CinePersona, which matches and stores records in the background.
    Submitted,
    Failed(String),
    /// Not sent because the quota ran out.
    Deferred,
}

pub struct PushReport {
    pub statuses: Vec<PushStatus>,
    /// Ids to look up with [`fetch_cinepersona_import_outcome`].
    pub job_ids: Vec<String>,
    /// Seconds until the quota resets, when it ran out.
    pub retry_after: Option<u64>,
}

/// Send items in batches the server accepts. `on_batch` runs after each batch. `bulk` marks
/// a whole-library import, which the server handles at low priority.
pub async fn push_cinepersona_items(
    config: &CinePersonaConfig,
    items: &[Value],
    bulk: bool,
    mut on_batch: impl FnMut(Range<usize>, &PushStatus),
) -> Result<PushReport> {
    let client = CinePersonaClient::new(config)?;
    let mut statuses = Vec::with_capacity(items.len());
    let mut job_ids = Vec::new();
    let mut batch_size = BATCH_SIZE;
    while statuses.len() < items.len() {
        let range = statuses.len()..(statuses.len() + batch_size).min(items.len());
        let body = json!({
            "items": &items[range.clone()],
            "options": { "strict": false, "bulk": bulk },
        });
        let status = match client
            .request(Method::POST, "/sync", &[], Some(&body))
            .await
        {
            Ok(reply) if reply.status.is_success() => {
                job_ids.extend(
                    reply.body["jobs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|job| job["taskId"].as_str().map(ToOwned::to_owned)),
                );
                PushStatus::Submitted
            }
            Ok(reply) if reply.status == StatusCode::TOO_MANY_REQUESTS => {
                // Use up what is left of the quota before stopping.
                if let Some(left) = reply.items_left.filter(|n| (1..range.len()).contains(n)) {
                    batch_size = left;
                    continue;
                }
                on_batch(range, &PushStatus::Deferred);
                statuses.resize(items.len(), PushStatus::Deferred);
                return Ok(PushReport {
                    statuses,
                    job_ids,
                    retry_after: Some(reply.retry_after.unwrap_or(3600)),
                });
            }
            // Every later batch would fail the same way.
            Ok(reply)
                if matches!(
                    reply.status,
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) =>
            {
                bail!(reply.error());
            }
            Ok(reply) => PushStatus::Failed(reply.error()),
            Err(error) => PushStatus::Failed(error.to_string()),
        };
        on_batch(range.clone(), &status);
        statuses.resize(range.end, status);
    }
    Ok(PushReport {
        statuses,
        job_ids,
        retry_after: None,
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Serve canned responses in order and return the first line and body size of each request.
    async fn serve(
        responses: Vec<(u16, &'static str, String)>,
    ) -> (
        CinePersonaConfig,
        tokio::task::JoinHandle<Vec<(String, Value)>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = CinePersonaConfig {
            base_url: Some(format!("http://{}/", listener.local_addr().unwrap())),
            api_key: Some("key".into()),
            ..CinePersonaConfig::default()
        };
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, headers, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut data = Vec::new();
                let mut buffer = vec![0; 65536];
                let (head, sent) = loop {
                    let size = stream.read(&mut buffer).await.unwrap();
                    data.extend_from_slice(&buffer[..size]);
                    let text = String::from_utf8_lossy(&data).to_string();
                    let Some((head, sent)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length: ")?
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0);
                    if sent.len() >= length {
                        break (head.to_string(), sent.to_string());
                    }
                };
                requests.push((
                    head.lines().next().unwrap().to_string(),
                    serde_json::from_str(&sent).unwrap_or(Value::Null),
                ));
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nconnection: close\r\n{headers}content-length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        (config, handle)
    }

    #[tokio::test]
    async fn library_is_read_page_by_page_without_dropped_films() {
        let page = |id: &str, status: &str, more: bool| {
            json!({
                "activities": [{
                    "status": status, "rating": 8, "watchedAt": "2024-01-02T03:04:05Z",
                    "movie": { "id": id, "titleEn": "Seven Samurai", "titleLocalized": "七武士",
                               "imdbId": "tt0047478", "tmdbId": 346, "releaseYear": 1954 }
                }],
                "paging": { "hasMore": more }
            })
            .to_string()
        };
        let (config, server) = serve(vec![
            (200, "", page("a", "WATCHED", true)),
            (200, "", page("b", "DROPPED", false)),
        ])
        .await;
        let (_, records) = fetch_cinepersona_movies(&config).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].title, "七武士");
        assert_eq!(records[0].rating, Some(8.0));
        assert_eq!(records[0].identifiers.tmdb.as_deref(), Some("346"));
        assert!(records[0].rated_at.is_some());
        let requests = server.await.unwrap();
        assert!(
            requests[0]
                .0
                .contains("/open/v1/library?limit=100&offset=0")
        );
        assert!(requests[1].0.contains("offset=100"));
    }

    #[tokio::test]
    async fn push_splits_batches_and_stops_at_the_daily_quota() {
        let (config, server) = serve(vec![
            (202, "", "{}".into()),
            (400, "", r#"{"error":"bad"}"#.into()),
            (429, "retry-after: 7200\r\n", "{}".into()),
        ])
        .await;
        let items = (0..450).map(|n| json!({ "n": n })).collect::<Vec<_>>();
        let report = push_cinepersona_items(&config, &items, true, |_, _| {})
            .await
            .unwrap();
        assert_eq!(report.retry_after, Some(7200));
        assert_eq!(report.statuses.len(), 450);
        assert_eq!(report.statuses[99], PushStatus::Submitted);
        assert!(matches!(report.statuses[100], PushStatus::Failed(_)));
        assert_eq!(report.statuses[200], PushStatus::Deferred);
        assert_eq!(report.statuses[449], PushStatus::Deferred);
        for (_, body) in server.await.unwrap() {
            assert_eq!(body["items"].as_array().unwrap().len(), 100);
        }
    }

    #[tokio::test]
    async fn push_uses_up_the_rest_of_the_quota_and_reports_jobs() {
        let quota = |left: &str| {
            let headers = format!(
                "retry-after: 7200\r\nx-ratelimit-window: 24h\r\nx-ratelimit-remaining: {left}\r\n"
            );
            (429, &*Box::leak(headers.into_boxed_str()), "{}".to_string())
        };
        let accepted = (202, "", r#"{"jobs":[{"taskId":"j1"}]}"#.to_string());
        let (config, server) = serve(vec![quota("30"), accepted, quota("0")]).await;
        let items = vec![json!({}); 150];
        let report = push_cinepersona_items(&config, &items, true, |_, _| {})
            .await
            .unwrap();
        assert_eq!(report.job_ids, ["j1"]);
        assert_eq!(report.statuses[29], PushStatus::Submitted);
        assert_eq!(report.statuses[30], PushStatus::Deferred);
        let requests = server.await.unwrap();
        assert_eq!(requests[1].1["items"].as_array().unwrap().len(), 30);
        assert_eq!(requests[1].1["options"]["bulk"], true);
    }

    #[tokio::test]
    async fn outcome_counts_only_finished_jobs() {
        let body = json!({ "jobs": [
            { "status": "succeeded", "itemCount": 3, "stored": 2, "unmatched": 1, "failed": 0,
              "unmatchedItems": [{ "title": "某剧", "year": 2020 }] },
            { "status": "processing", "itemCount": 5, "stored": 0 }
        ]});
        let (config, _server) = serve(vec![(200, "", body.to_string())]).await;
        let outcome = fetch_cinepersona_import_outcome(&config, &["a".into(), "b".into()])
            .await
            .unwrap();
        assert_eq!((outcome.processed, outcome.stored), (3, 2));
        assert_eq!(outcome.unmatched, ["某剧"]);
    }

    #[tokio::test]
    async fn invalid_key_stops_the_push() {
        let (config, _server) = serve(vec![(401, "", "{}".into())]).await;
        assert!(
            push_cinepersona_items(&config, &[json!({})], false, |_, _| {})
                .await
                .is_err()
        );
    }

    #[test]
    fn activity_names_the_platform_its_id_belongs_to() {
        let ids = MovieIdentifiers {
            douban: Some("1295399".into()),
            trakt: Some("999".into()),
            ..MovieIdentifiers::default()
        };
        let activity = |watched, rating| {
            CinePersonaActivity {
                title: "七武士",
                year: Some(1954),
                identifiers: &ids,
                source_platform: "trakt",
                watched,
                rating,
                date: None,
                is_tv: false,
            }
            .to_json()
        };
        let watched = activity(true, Some(9.0));
        assert_eq!(watched["activity"]["source"], "DOUBAN");
        assert_eq!(watched["ids"], json!({ "douban": "1295399" }));
        assert_eq!(watched["activity"]["rating"], 9.0);
        assert!(activity(true, Some(0.0))["activity"]["rating"].is_null());
        assert_eq!(
            activity(false, Some(9.0))["activity"]["status"],
            "PLAN_TO_WATCH"
        );
    }
}
