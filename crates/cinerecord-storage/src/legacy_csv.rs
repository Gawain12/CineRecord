use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use cinerecord_core::{AppConfig, MovieIdentifiers, MovieRecord, WishlistRecord};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::fs;

use crate::{
    StoragePaths, normalize_title, replace_library_items, replace_wishlist_items,
    update_platform_local_counts,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibrarySnapshot {
    pub platform: String,
    pub item_count: usize,
}

pub async fn import_legacy_csv(
    paths: &StoragePaths,
    platform: &str,
    config: &AppConfig,
    pool: &SqlitePool,
) -> Result<LibrarySnapshot> {
    let csv_path = find_legacy_csv_path(paths, platform, config)
        .await?
        .with_context(|| {
            format!("没有找到 {platform} 的旧版 CSV 文件，或有多个文件无法确定是哪个账号的")
        })?;
    let wish_path = csv_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix("_ratings.csv"))
        .map(|stem| csv_path.with_file_name(format!("{stem}_wish.csv")))
        .filter(|path| path.is_file());
    let platform_name = platform.to_string();
    let mut items =
        tokio::task::spawn_blocking(move || parse_legacy_csv(&csv_path, &platform_name))
            .await
            .context("legacy CSV parsing task panicked")??;
    if platform == "letterboxd" {
        items = dedupe_rewatches(items);
    }
    replace_library_items(pool, platform, &items).await?;
    update_platform_local_counts(pool, platform, Some(items.len()), None).await?;
    if let Some(wish_path) = wish_path {
        import_legacy_wishlist(pool, platform, wish_path).await?;
    }
    Ok(LibrarySnapshot {
        platform: platform.to_string(),
        item_count: items.len(),
    })
}

/// `<platform>_<user>_wish.csv` sits next to the ratings file. A wishlist already in the
/// database is newer, so it is kept.
async fn import_legacy_wishlist(pool: &SqlitePool, platform: &str, path: PathBuf) -> Result<()> {
    let existing: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM wishlist_items WHERE platform = ?1")
            .bind(platform)
            .fetch_one(pool)
            .await?;
    if existing > 0 {
        return Ok(());
    }
    let platform_name = platform.to_string();
    let items = tokio::task::spawn_blocking(move || parse_legacy_csv(&path, &platform_name))
        .await
        .context("legacy CSV parsing task panicked")??
        .into_iter()
        .map(|item| WishlistRecord {
            id: item.id,
            platform: item.platform,
            title: item.title,
            year: item.year,
            external_id: item.external_id,
            source_url: item.source_url,
            identifiers: item.identifiers,
            created_at: item.rated_at,
            raw_json: item.raw_json,
        })
        .collect::<Vec<_>>();
    replace_wishlist_items(pool, platform, &items).await?;
    update_platform_local_counts(pool, platform, None, Some(items.len())).await
}

/// Brings over the CSV library of the Python version the first time this version starts
/// on the same folder, so an upgrade does not open to an empty library.
///
/// Best effort: a file that cannot be read is reported and skipped, and nothing is ever
/// written to the old files.
pub async fn import_legacy_library_once(
    paths: &StoragePaths,
    config: &AppConfig,
    pool: &SqlitePool,
) -> Vec<(String, Result<usize>)> {
    let mut imported = Vec::new();
    if !paths.root.join("data").is_dir() {
        return imported;
    }
    let existing: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM library_items) + (SELECT COUNT(*) FROM wishlist_items)",
    )
    .fetch_one(pool)
    .await
    .unwrap_or(1);
    if existing > 0 {
        return imported;
    }
    for platform in ["douban", "imdb", "trakt", "tmdb", "letterboxd"] {
        match find_legacy_csv_path(paths, platform, config).await {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(error) => {
                imported.push((platform.to_string(), Err(error)));
                continue;
            }
        }
        let result = import_legacy_csv(paths, platform, config, pool)
            .await
            .map(|snapshot| snapshot.item_count);
        imported.push((platform.to_string(), result));
    }
    imported
}

async fn find_legacy_csv_path(
    paths: &StoragePaths,
    platform: &str,
    config: &AppConfig,
) -> Result<Option<PathBuf>> {
    let mut candidates = Vec::new();
    let mut dir = fs::read_dir(paths.root.join("data")).await?;
    while let Some(entry) = dir.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("csv") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if matches_platform_csv(name, platform) {
            candidates.push(path);
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }

    candidates.sort();

    let preferred = match platform {
        "tmdb" => config
            .platforms
            .tmdb
            .username
            .as_ref()
            .map(|username| format!("tmdb_{username}_ratings.csv")),
        "trakt" => None,
        "imdb" => config
            .platforms
            .imdb
            .user_id
            .as_ref()
            .map(|user_id| format!("imdb_{user_id}_ratings.csv")),
        "douban" => config
            .platforms
            .douban
            .user_id
            .as_ref()
            .map(|user_id| format!("douban_{user_id}_ratings.csv")),
        "letterboxd" => Some("letterboxd_diary.csv".to_string()),
        _ => None,
    };

    if let Some(preferred) = preferred {
        if let Some(path) = candidates.iter().find(|path| {
            path.file_name().and_then(|value| value.to_str()) == Some(preferred.as_str())
        }) {
            return Ok(Some(path.clone()));
        }
    }

    // The old version could also download other people's Douban lists into this folder,
    // so with several files and no match there is no telling which one is the user's.
    if candidates.len() > 1 {
        return Ok(None);
    }
    Ok(candidates.into_iter().next())
}

fn matches_platform_csv(name: &str, platform: &str) -> bool {
    match platform {
        "tmdb" => name.starts_with("tmdb_") && name.ends_with("_ratings.csv"),
        "trakt" => name.starts_with("trakt_") && name.ends_with("_ratings.csv"),
        "imdb" => name.starts_with("imdb_") && name.ends_with("_ratings.csv"),
        "douban" => name.starts_with("douban_") && name.ends_with("_ratings.csv"),
        "letterboxd" => name == "letterboxd_diary.csv" || name.ends_with("diary.csv"),
        _ => false,
    }
}

/// Imports a Letterboxd export uploaded from the browser (`diary.csv`, `ratings.csv`
/// or `watched.csv` for the library, `watchlist.csv` for the wishlist).
pub async fn import_letterboxd_upload(
    pool: &SqlitePool,
    kind: &str,
    content: String,
) -> Result<LibrarySnapshot> {
    match kind {
        "watchlist" => {
            let items = parse_letterboxd_watchlist(content.as_bytes())?;
            replace_wishlist_items(pool, "letterboxd", &items).await?;
            update_platform_local_counts(pool, "letterboxd", None, Some(items.len())).await?;
            Ok(LibrarySnapshot {
                platform: "letterboxd".to_string(),
                item_count: items.len(),
            })
        }
        "library" | "diary" => {
            let items =
                dedupe_rewatches(parse_legacy_csv_reader(content.as_bytes(), "letterboxd")?);
            replace_library_items(pool, "letterboxd", &items).await?;
            update_platform_local_counts(pool, "letterboxd", Some(items.len()), None).await?;
            Ok(LibrarySnapshot {
                platform: "letterboxd".to_string(),
                item_count: items.len(),
            })
        }
        other => anyhow::bail!("unsupported Letterboxd import kind: {other}"),
    }
}

/// Diary exports list every rewatch as its own row; keep only the latest entry per film.
fn dedupe_rewatches(items: Vec<MovieRecord>) -> Vec<MovieRecord> {
    let mut latest: HashMap<(String, Option<i32>), MovieRecord> = HashMap::new();
    for item in items {
        let key = (normalize_title(&item.title), item.year);
        match latest.get(&key) {
            Some(existing) if existing.rated_at >= item.rated_at => {}
            _ => {
                latest.insert(key, item);
            }
        }
    }
    let mut items = latest.into_values().collect::<Vec<_>>();
    items.sort_by(|a, b| b.rated_at.cmp(&a.rated_at));
    items
}

pub fn parse_letterboxd_watchlist(reader: impl Read) -> Result<Vec<WishlistRecord>> {
    let mut reader = csv::Reader::from_reader(reader);
    let headers = reader
        .headers()?
        .iter()
        .map(|header| header.trim_start_matches('\u{feff}').to_owned())
        .collect::<Vec<_>>();
    if !headers.iter().any(|header| header == "Name") {
        anyhow::bail!("not a Letterboxd watchlist CSV (missing Name column)");
    }
    let mut items = Vec::new();
    for row in reader.records() {
        let row = row?;
        let map = headers
            .iter()
            .cloned()
            .zip(row.iter().map(ToOwned::to_owned))
            .collect::<HashMap<_, _>>();
        let Some(title) = first_value(&map, &["Name", "Title"]) else {
            continue;
        };
        let uri = first_value(&map, &["Letterboxd URI"]);
        items.push(WishlistRecord {
            id: uuid::Uuid::new_v4().to_string(),
            platform: "letterboxd".to_string(),
            title,
            year: first_value(&map, &["Year"]).and_then(|value| value.parse::<i32>().ok()),
            external_id: uri.clone(),
            source_url: uri.clone(),
            identifiers: MovieIdentifiers {
                letterboxd: uri,
                ..MovieIdentifiers::default()
            },
            created_at: first_value(&map, &["Date"])
                .and_then(|value| parse_legacy_datetime(&value)),
            raw_json: serde_json::to_value(&map)?,
        });
    }
    Ok(items)
}

pub fn parse_legacy_csv(path: &Path, platform: &str) -> Result<Vec<MovieRecord>> {
    parse_legacy_csv_reader(std::fs::File::open(path)?, platform)
}

pub fn parse_legacy_csv_reader(reader: impl Read, platform: &str) -> Result<Vec<MovieRecord>> {
    let mut reader = csv::Reader::from_reader(reader);
    let headers = reader
        .headers()?
        .iter()
        .map(|header| header.trim_start_matches('\u{feff}').to_owned())
        .collect::<Vec<_>>();
    let mut items = Vec::new();

    for row in reader.records() {
        let row = row?;
        let map = headers
            .iter()
            .cloned()
            .zip(row.iter().map(ToOwned::to_owned))
            .collect::<HashMap<_, _>>();
        let raw_json = serde_json::to_value(&map)?;
        let title = first_value(&map, &["Title", "Name", "Film"])
            .unwrap_or_else(|| "Unknown title".to_string());
        // The Python version wrote some years as floats ("2008.0").
        let year = first_value(&map, &["Year", "Release Year"])
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| value as i32);
        // "Your Rating" is out of 10, except Douban's 1–5 stars. Letterboxd's own exports use "Rating" on a
        // 0.5–5 star scale. The old version stored "no rating" as 0.
        let rating = first_value(&map, &["Your Rating"])
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| {
                if platform == "douban" {
                    value * 2.0
                } else {
                    value
                }
            })
            .or_else(|| {
                first_value(&map, &["Rating", "rating"])
                    .and_then(|value| value.parse::<f64>().ok())
                    .map(|value| {
                        if platform == "letterboxd" {
                            value * 2.0
                        } else {
                            value
                        }
                    })
            })
            .filter(|value| *value > 0.0);
        let rated_at = first_value(
            &map,
            &[
                "Date Rated",
                "Watched Date",
                "watched_at",
                "rated_at",
                "Date",
            ],
        )
        .and_then(|value| parse_legacy_datetime(&value));
        let identifiers = MovieIdentifiers {
            imdb: first_value(&map, &["Const", "IMDb ID", "imdb_id"]),
            tmdb: first_value(&map, &["TMDB ID", "tmdb_id"]),
            trakt: first_value(&map, &["Trakt ID", "trakt_id"]),
            douban: first_value(&map, &["douban_id", "Subject ID"]),
            letterboxd: first_value(&map, &["Letterboxd URI"]).or_else(|| {
                (platform == "letterboxd")
                    .then(|| first_value(&map, &["URL"]))
                    .flatten()
            }),
        };
        let external_id = match platform {
            "tmdb" => identifiers.tmdb.clone(),
            "trakt" => identifiers.trakt.clone(),
            "imdb" => identifiers.imdb.clone(),
            "douban" => identifiers.douban.clone(),
            "letterboxd" => identifiers.letterboxd.clone(),
            _ => None,
        };

        items.push(MovieRecord {
            id: uuid::Uuid::new_v4().to_string(),
            platform: platform.to_string(),
            title,
            year,
            rating,
            rated_at,
            external_id,
            source_url: first_value(&map, &["URL", "Link", "Subject Link"]),
            identifiers,
            raw_json,
        });
    }

    Ok(items)
}

fn first_value(row: &HashMap<String, String>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        row.get(*key)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn parse_legacy_datetime(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|date| DateTime::<Utc>::from_naive_utc_and_offset(date, Utc))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterboxd_diary_ratings_are_scaled_and_rewatches_deduped() {
        let csv = "Date,Name,Year,Letterboxd URI,Rating,Rewatch,Tags,Watched Date\n\
2024-01-02,Heat,1995,https://boxd.it/a,4.5,,,2024-01-01\n\
2024-03-02,Heat,1995,https://boxd.it/b,5,Yes,,2024-03-01\n\
2024-02-02,Alien,1979,https://boxd.it/c,3,,,2024-02-01\n";
        let items =
            dedupe_rewatches(parse_legacy_csv_reader(csv.as_bytes(), "letterboxd").unwrap());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Heat");
        assert_eq!(items[0].rating, Some(10.0));
        assert_eq!(items[1].rating, Some(6.0));
    }

    #[test]
    fn python_version_files_keep_their_scale_and_years() {
        let csv = "Entry Date,Title,Year,URL,Rating_letterboxd,Rewatch,Tags,Date Rated,Your Rating,IMDb ID,TMDB ID\n\
2024-04-12,Se7en,1995.0,https://boxd.it/6gdtNT,5.0,,,2017-08-15,10,tt0114369,807\n\
2024-04-12,Unrated,2001,https://boxd.it/z,,,,2017-08-16,0,,\n";
        let items = parse_legacy_csv_reader(csv.as_bytes(), "letterboxd").unwrap();
        assert_eq!(items[0].rating, Some(10.0));
        assert_eq!(items[0].year, Some(1995));
        assert_eq!(
            items[0].external_id.as_deref(),
            Some("https://boxd.it/6gdtNT")
        );
        assert_eq!(items[1].rating, None);
        let douban = "Your Rating,Title\n4,A\n";
        let items = parse_legacy_csv_reader(douban.as_bytes(), "douban").unwrap();
        assert_eq!(items[0].rating, Some(8.0));
    }

    #[tokio::test]
    async fn first_start_imports_old_library_once_and_only_the_users_file() {
        let root = std::env::temp_dir().join(format!("cinerecord-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("data")).unwrap();
        let row =
            "Const,Your Rating,Date Rated,Title,Year,douban_id\ntt1,8,2024-01-01,Mine,2001,11\n";
        std::fs::write(root.join("data/douban_me_ratings.csv"), row).unwrap();
        std::fs::write(
            root.join("data/douban_friend_ratings.csv"),
            row.replace("Mine", "Theirs"),
        )
        .unwrap();
        std::fs::write(
            root.join("data/douban_me_wish.csv"),
            row.replace("Mine", "Wanted"),
        )
        .unwrap();
        std::fs::write(root.join("data/imdb_a_ratings.csv"), row).unwrap();
        std::fs::write(root.join("data/imdb_b_ratings.csv"), row).unwrap();
        let paths = StoragePaths::from_repo_root(&root);
        let pool = crate::connect(&paths).await.unwrap();
        let mut config = AppConfig::default();
        config.platforms.douban.user_id = Some("me".to_string());

        let imported = import_legacy_library_once(&paths, &config, &pool).await;
        assert_eq!(imported.len(), 1, "ambiguous IMDb files must be left alone");
        assert_eq!(*imported[0].1.as_ref().unwrap(), 1);
        let titles: Vec<String> = sqlx::query_scalar("SELECT title FROM library_items")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(titles, ["Mine"]);
        let wishes: Vec<String> = sqlx::query_scalar("SELECT title FROM wishlist_items")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(wishes, ["Wanted"]);
        assert!(
            import_legacy_library_once(&paths, &config, &pool)
                .await
                .is_empty()
        );
        pool.close().await;
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn letterboxd_watchlist_parses_rows() {
        let csv = "\u{feff}Date,Name,Year,Letterboxd URI\n2024-05-01,Paris Texas,1984,https://boxd.it/x\n";
        let items = parse_letterboxd_watchlist(csv.as_bytes()).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].year, Some(1984));
        assert_eq!(
            items[0].identifiers.letterboxd.as_deref(),
            Some("https://boxd.it/x")
        );
        assert!(parse_letterboxd_watchlist("a,b\n1,2\n".as_bytes()).is_err());
    }
}
