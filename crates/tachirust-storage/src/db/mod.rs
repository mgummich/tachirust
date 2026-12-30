//! Split SQLite WAL storage layer organized into cohesive domain submodules.

mod chapters;
mod downloads;
mod library;
mod maintenance;
mod sources;
mod trackers_auth;

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{AssertSqlSafe, Row, Sqlite, SqliteConnection, SqlitePool, Transaction};

use tachirust_domain::{
    Category, CategoryId, Chapter, ChapterId, DomainError, DomainResult, DownloadJob,
    DownloadJobId, DownloadState, Manga, MangaId, MangaTrack, PublicationStatus, SourceNumericId,
    SourceSlug, UpdateStrategy, unix_timestamp_secs as unix_now,
};

const MIGRATION_0001: &str = include_str!("../../migrations/0001_initial.sql");
const MIGRATION_0002: &str = include_str!("../../migrations/0002_phase4_trackers.sql");
const MIGRATION_0003: &str = include_str!("../../migrations/0003_phase6_parity.sql");
const MIGRATION_0004: &str = include_str!("../../migrations/0004_manga_rollup_triggers.sql");
const MIGRATION_0005: &str = include_str!("../../migrations/0005_auth_sessions.sql");
pub(super) const MAX_DOWNLOAD_ATTEMPTS: i64 = 3;
pub(super) const MAX_PERSISTED_AUTH_SESSIONS: i64 = 1024;

pub struct UpsertTrackerToken<'a> {
    pub tracker_id: &'a str,
    pub username: Option<&'a str>,
    pub access_token: &'a str,
    pub refresh_token: Option<&'a str>,
    pub expires_at: Option<i64>,
    pub client_id: Option<&'a str>,
    pub client_secret: Option<&'a str>,
}

pub struct BackupChapterMerge<'a> {
    pub manga_id: MangaId,
    pub source_key: &'a str,
    pub title: &'a str,
    pub scanlator: Option<&'a str>,
    pub chapter_number: Option<f64>,
    pub source_order: i64,
    pub uploaded_at: Option<i64>,
    pub is_read: bool,
    pub is_bookmarked: bool,
    pub last_page_read: u32,
    pub last_read_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct DataPaths {
    pub root: PathBuf,
    pub db_file: PathBuf,
    pub local_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub page_cache_dir: PathBuf,
    pub cover_cache_dir: PathBuf,
    pub plugins_dir: PathBuf,
    pub backups_dir: PathBuf,
}

impl DataPaths {
    pub async fn initialize(root: impl AsRef<Path>) -> DomainResult<Self> {
        let root = root.as_ref().to_path_buf();
        let db_dir = root.join("db");
        let local_dir = root.join("local");
        let downloads_dir = root.join("downloads");
        let page_cache_dir = root.join("cache").join("pages");
        let cover_cache_dir = root.join("cache").join("covers");
        let plugins_dir = root.join("plugins");
        let backups_dir = root.join("backups");

        for dir in [
            &db_dir,
            &local_dir,
            &downloads_dir,
            &page_cache_dir,
            &cover_cache_dir,
            &plugins_dir,
            &backups_dir,
        ] {
            tokio::fs::create_dir_all(dir).await.map_err(|e| {
                DomainError::Storage(format!(
                    "failed creating directory '{}': {e}",
                    dir.display()
                ))
            })?;
        }

        Ok(Self {
            root,
            db_file: db_dir.join("tachirust.sqlite"),
            local_dir,
            downloads_dir,
            page_cache_dir,
            cover_cache_dir,
            plugins_dir,
            backups_dir,
        })
    }
}

/// Split SQLite WAL storage: 1 serialized writer connection + `N` concurrent read-only connections.
#[derive(Clone)]
pub struct SqliteStorage {
    pub(super) writer: SqlitePool,
    pub(super) reader: SqlitePool,
}

impl SqliteStorage {
    pub async fn open(db_path: &Path, read_connections: u32) -> DomainResult<Self> {
        if let Some(parent) = db_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                DomainError::Storage(format!("failed creating DB parent directory: {e}"))
            })?;
        }

        let write_opts = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5))
            .pragma("temp_store", "MEMORY")
            .pragma("mmap_size", "33554432");

        let writer = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(write_opts)
            .await
            .map_err(|e| DomainError::Storage(format!("failed opening SQLite writer pool: {e}")))?;

        sqlx::raw_sql(MIGRATION_0001)
            .execute(&writer)
            .await
            .map_err(|e| {
                DomainError::Storage(format!("failed running SQLite migration 0001: {e}"))
            })?;

        sqlx::raw_sql(MIGRATION_0002)
            .execute(&writer)
            .await
            .map_err(|e| {
                DomainError::Storage(format!("failed running SQLite migration 0002: {e}"))
            })?;

        sqlx::raw_sql(MIGRATION_0003)
            .execute(&writer)
            .await
            .map_err(|e| {
                DomainError::Storage(format!("failed running SQLite migration 0003: {e}"))
            })?;

        let _ = ensure_column(&writer, "mangas", "scanlator_filter", "TEXT").await?;
        let _ = ensure_column(&writer, "tracker_accounts", "refresh_token", "TEXT").await?;
        let _ = ensure_column(&writer, "tracker_accounts", "expires_at", "INTEGER").await?;
        let _ = ensure_column(&writer, "tracker_accounts", "client_id", "TEXT").await?;
        let _ = ensure_column(&writer, "tracker_accounts", "client_secret", "TEXT").await?;

        let mut added_manga_rollups = false;
        for col in [
            "chapter_count",
            "unread_count",
            "downloaded_count",
            "last_read_at",
            "latest_upload_at",
        ] {
            added_manga_rollups |=
                ensure_column(&writer, "mangas", col, "INTEGER NOT NULL DEFAULT 0").await?;
        }

        sqlx::raw_sql(MIGRATION_0004)
            .execute(&writer)
            .await
            .map_err(|e| {
                DomainError::Storage(format!("failed running SQLite migration 0004: {e}"))
            })?;

        if added_manga_rollups {
            backfill_manga_rollups(&writer).await?;
        }

        sqlx::raw_sql(MIGRATION_0005)
            .execute(&writer)
            .await
            .map_err(|e| {
                DomainError::Storage(format!("failed running SQLite migration 0005: {e}"))
            })?;

        let read_opts = SqliteConnectOptions::new()
            .filename(db_path)
            .read_only(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5))
            .pragma("query_only", "ON")
            .pragma("temp_store", "MEMORY")
            .pragma("mmap_size", "33554432");

        let reader = SqlitePoolOptions::new()
            .max_connections(read_connections.clamp(1, 32))
            .connect_with(read_opts)
            .await
            .map_err(|e| DomainError::Storage(format!("failed opening SQLite reader pool: {e}")))?;

        Ok(Self { writer, reader })
    }

    /// Starts a write transaction spanning several calls. It holds the only writer connection:
    /// other writes wait until it is committed or dropped.
    pub async fn begin_write(&self) -> DomainResult<WriteTx> {
        Ok(WriteTx(self.writer.begin().await.map_err(map_sqlx_err)?))
    }

    pub async fn close(&self) {
        self.reader.close().await;
        self.writer.close().await;
    }
}

/// All-or-nothing group of writes; dropping it without [`WriteTx::commit`] rolls everything back.
pub struct WriteTx(pub(super) Transaction<'static, Sqlite>);

impl WriteTx {
    pub async fn commit(self) -> DomainResult<()> {
        self.0.commit().await.map_err(map_sqlx_err)
    }
}

pub(super) async fn ensure_manga_exists_conn(
    conn: &mut SqliteConnection,
    id: MangaId,
) -> DomainResult<()> {
    let found = sqlx::query("SELECT 1 FROM mangas WHERE id = ?")
        .bind(id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_sqlx_err)?;
    if found.is_none() {
        return Err(DomainError::NotFound(format!("manga {id} not found")));
    }
    Ok(())
}

pub(super) fn repeat_sql(token: &str, count: usize) -> String {
    std::iter::repeat_n(token, count)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn sql_placeholders(count: usize) -> String {
    repeat_sql("?", count)
}

pub(super) async fn load_manga(conn: &mut SqliteConnection, id: MangaId) -> DomainResult<Manga> {
    let row = sqlx::query("SELECT m.* FROM mangas m WHERE m.id = ?")
        .bind(id.get())
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_sqlx_err)?
        .ok_or_else(|| DomainError::NotFound(format!("manga {id} not found")))?;

    let cat_rows = sqlx::query(
        "SELECT category_id FROM manga_categories WHERE manga_id = ? ORDER BY category_id ASC",
    )
    .bind(id.get())
    .fetch_all(&mut *conn)
    .await
    .map_err(map_sqlx_err)?;

    let category_ids = cat_rows
        .into_iter()
        .map(|r| CategoryId(r.get::<i64, _>("category_id")))
        .collect();

    decode_manga_row(&row, category_ids)
}

pub(super) async fn load_category(
    conn: &mut SqliteConnection,
    id: CategoryId,
) -> DomainResult<Category> {
    let row = sqlx::query(
        "SELECT c.*,
                (SELECT COUNT(*) FROM manga_categories mc
                 JOIN mangas m ON m.id = mc.manga_id
                 WHERE mc.category_id = c.id AND m.in_library = 1) AS manga_count
             FROM categories c WHERE c.id = ?",
    )
    .bind(id.get())
    .fetch_optional(&mut *conn)
    .await
    .map_err(map_sqlx_err)?
    .ok_or_else(|| DomainError::NotFound(format!("category {id} not found")))?;
    Ok(decode_category_row(&row))
}

pub(super) fn decode_manga_row(
    row: &sqlx::sqlite::SqliteRow,
    category_ids: Vec<CategoryId>,
) -> DomainResult<Manga> {
    let raw_slug: String = row.get("source_slug");
    let slug = SourceSlug::parse(raw_slug)?;
    let genres_raw: String = row.get("genres_json");
    let genres: Vec<String> = serde_json::from_str(&genres_raw).unwrap_or_default();

    Ok(Manga {
        id: MangaId(row.get("id")),
        source_slug: slug,
        source_numeric_id: SourceNumericId(row.get("source_numeric_id")),
        source_key: row.get("source_key"),
        title: row.get("title"),
        author: row.get("author"),
        artist: row.get("artist"),
        description: row.get("description"),
        genres,
        status: PublicationStatus::from_i64(row.get("status")),
        cover_url: row.get("cover_url"),
        has_custom_cover: row
            .get::<Option<String>, _>("custom_cover_path")
            .is_some_and(|s| !s.is_empty()),
        in_library: row.get::<i64, _>("in_library") != 0,
        in_library_at: row.get("in_library_at"),
        update_strategy: UpdateStrategy::from_i64(row.get("update_strategy")),
        reader_flags: row.get("reader_flags"),
        chapter_flags: row.get("chapter_flags"),
        details_initialized: row.get::<i64, _>("details_initialized") != 0,
        chapters_last_fetched_at: row.get("chapters_last_fetched_at"),
        updated_at: row.get("updated_at"),
        unread_count: row.get("unread_count"),
        downloaded_count: row.get("downloaded_count"),
        chapter_count: row.get("chapter_count"),
        category_ids,
        scanlator_filter: row.get("scanlator_filter"),
    })
}

pub(super) fn decode_chapter_row(row: &sqlx::sqlite::SqliteRow) -> DomainResult<Chapter> {
    let page_count = row
        .get::<Option<i64>, _>("page_count")
        .and_then(|v| u32::try_from(v).ok());
    let last_page = u32::try_from(row.get::<i64, _>("last_page_read")).unwrap_or(0);

    Ok(Chapter {
        id: ChapterId(row.get("id")),
        manga_id: MangaId(row.get("manga_id")),
        source_key: row.get("source_key"),
        url: row.get("url"),
        title: row.get("title"),
        chapter_number: row.get("chapter_number"),
        volume_number: row.get("volume_number"),
        source_order: row.get("source_order"),
        scanlator: row.get("scanlator"),
        uploaded_at: row.get("uploaded_at"),
        fetched_at: row.get("fetched_at"),
        page_count,
        is_read: row.get::<i64, _>("is_read") != 0,
        last_page_read: last_page,
        last_read_at: row.get("last_read_at"),
        is_bookmarked: row.get::<i64, _>("is_bookmarked") != 0,
        is_downloaded: row.get::<i64, _>("is_downloaded") != 0,
        archive_rel_path: row.get("archive_rel_path"),
        archive_size_bytes: row.get("archive_size_bytes"),
    })
}

pub(super) fn decode_category_row(row: &sqlx::sqlite::SqliteRow) -> Category {
    Category {
        id: CategoryId(row.get("id")),
        name: row.get("name"),
        sort_order: row.get("sort_order"),
        is_default: row.get::<i64, _>("is_default") != 0,
        include_update: row.get::<i64, _>("include_update") != 0,
        auto_download: row.get::<i64, _>("auto_download") != 0,
        manga_count: row.get("manga_count"),
    }
}

pub(super) fn decode_download_job_row(row: &sqlx::sqlite::SqliteRow) -> DownloadJob {
    let pages_total = row
        .get::<Option<i64>, _>("pages_total")
        .and_then(|v| u32::try_from(v).ok());
    let pages_done = u32::try_from(row.get::<i64, _>("pages_done")).unwrap_or(0);
    let retry_count = u32::try_from(row.get::<i64, _>("retry_count")).unwrap_or(0);
    let state_raw: String = row.get("state");

    DownloadJob {
        id: DownloadJobId(row.get("id")),
        chapter_id: ChapterId(row.get("chapter_id")),
        manga_id: MangaId(row.get("manga_id")),
        manga_title: row.get("manga_title"),
        chapter_title: row.get("chapter_title"),
        priority: row.get("priority"),
        state: DownloadState::from_db(&state_raw),
        pages_total,
        pages_done,
        retry_count,
        last_error: row.get("last_error"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

pub(super) fn decode_manga_track_row(row: &sqlx::sqlite::SqliteRow) -> MangaTrack {
    MangaTrack {
        id: row.get("id"),
        manga_id: MangaId(row.get("manga_id")),
        tracker_id: row.get("tracker_id"),
        remote_id: row.get("remote_id"),
        remote_url: row.get("remote_url"),
        title: row.get("title"),
        last_chapter_read: row.get("last_chapter_read"),
        total_chapters: i32::try_from(row.get::<i64, _>("total_chapters")).unwrap_or(0),
        status: i32::try_from(row.get::<i64, _>("status")).unwrap_or(0),
        score: row.get("score"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
        sync_pending: row.get::<i64, _>("sync_pending") != 0,
    }
}

async fn ensure_column(
    pool: &SqlitePool,
    table: &'static str,
    column: &'static str,
    col_type: &'static str,
) -> DomainResult<bool> {
    let info_sql = format!("PRAGMA table_info({table})");
    let rows = sqlx::query(AssertSqlSafe(info_sql))
        .fetch_all(pool)
        .await
        .map_err(map_sqlx_err)?;
    let exists = rows
        .iter()
        .any(|r| r.get::<String, _>("name").eq_ignore_ascii_case(column));
    if !exists {
        let alter_sql = format!("ALTER TABLE {table} ADD COLUMN {column} {col_type}");
        sqlx::query(AssertSqlSafe(alter_sql))
            .execute(pool)
            .await
            .map_err(map_sqlx_err)?;
        return Ok(true);
    }
    Ok(false)
}

/// One-time migration upgrade when opening an existing SQLite DB that predates `0004_manga_rollup_triggers.sql`.
async fn backfill_manga_rollups(pool: &SqlitePool) -> DomainResult<()> {
    sqlx::raw_sql(
        "DROP TRIGGER IF EXISTS mangas_au;
         CREATE TRIGGER mangas_au AFTER UPDATE OF title, author, artist, description, genres_json ON mangas BEGIN
             INSERT INTO mangas_fts(mangas_fts, rowid, title, author, artist, description, genres_json)
             VALUES ('delete', old.id, old.title, COALESCE(old.author, ''), COALESCE(old.artist, ''), COALESCE(old.description, ''), old.genres_json);
             INSERT INTO mangas_fts(rowid, title, author, artist, description, genres_json)
             VALUES (new.id, new.title, COALESCE(new.author, ''), COALESCE(new.artist, ''), COALESCE(new.description, ''), new.genres_json);
         END;",
    )
    .execute(pool)
    .await
    .map_err(map_sqlx_err)?;

    let has_chapters: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM chapters)")
        .fetch_one(pool)
        .await
        .map_err(map_sqlx_err)?;
    if has_chapters == 0 {
        return Ok(());
    }
    sqlx::query(
        "UPDATE mangas
         SET chapter_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id),
             unread_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id AND c.is_read = 0),
             downloaded_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id AND c.is_downloaded = 1),
             last_read_at = (SELECT COALESCE(MAX(c.last_read_at), 0) FROM chapters c WHERE c.manga_id = mangas.id),
             latest_upload_at = (SELECT COALESCE(MAX(COALESCE(c.uploaded_at, c.fetched_at)), 0) FROM chapters c WHERE c.manga_id = mangas.id)",
    )
    .execute(pool)
    .await
    .map_err(map_sqlx_err)?;
    Ok(())
}

pub(super) fn map_sqlx_err(err: sqlx::Error) -> DomainError {
    if let sqlx::Error::Database(ref db_err) = err
        && db_err.is_unique_violation()
    {
        return DomainError::Conflict(db_err.message().to_owned());
    }
    DomainError::Storage(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tachirust_domain::{
        ChapterPatch, ContentRating, CreateCategory, DriverKind, MangaDetails, MangaFilter,
        MangaSortField, RemoteChapter, SourceDescriptor, UpsertMangaTrack,
    };

    #[tokio::test]
    async fn split_wal_storage_preserves_progress_and_supports_fts_and_crash_recovery() {
        let tmp = tempfile::tempdir();
        assert!(tmp.is_ok());
        let Ok(dir) = tmp else {
            panic!("test setup failed: dir")
        };

        let db_res = SqliteStorage::open(&dir.path().join("test.sqlite"), 4).await;
        assert!(db_res.is_ok());
        let Ok(db) = db_res else {
            panic!("test setup failed: db")
        };

        let Ok(slug) = SourceSlug::parse("local") else {
            panic!("test setup failed: slug")
        };
        let src = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::Local,
            name: "Local Manga".to_owned(),
            lang: "multi".to_owned(),
            version: 1,
            base_url: None,
            content_rating: ContentRating::Safe,
            supports_latest: true,
        };
        assert!(db.upsert_source(&src).await.is_ok());

        let cat = db
            .create_category(&CreateCategory {
                name: "Favorites".to_owned(),
                is_default: true,
                include_update: true,
                auto_download: false,
            })
            .await;
        assert!(cat.is_ok());

        let manga_res = db
            .upsert_manga(
                &src,
                &MangaDetails {
                    source_key: "ferris-quest".to_owned(),
                    title: "Ferris the Crab: Safe Concurrency".to_owned(),
                    author: Some("Graydon".to_owned()),
                    artist: None,
                    description: Some("Zero-cost abstractions adventure".to_owned()),
                    genres: vec!["Adventure".to_owned(), "Systems".to_owned()],
                    status: PublicationStatus::Ongoing,
                    cover_url: None,
                },
                true,
            )
            .await;
        assert!(manga_res.is_ok());
        let Ok(manga) = manga_res else {
            panic!("test setup failed: manga")
        };
        assert_eq!(manga.category_ids.len(), 1);

        let found = db
            .list_mangas(&MangaFilter {
                in_library: Some(true),
                query: Some("Ferris: \"Concurrency\" * -".to_owned()),
                ..MangaFilter::default()
            })
            .await;
        assert_eq!(found.map(|v| v.len()).ok(), Some(1));

        let chapters_res = db
            .sync_chapters(
                manga.id,
                &[RemoteChapter {
                    source_key: "ch-1".to_owned(),
                    url: None,
                    title: "Chapter 1".to_owned(),
                    chapter_number: Some(1.0),
                    volume_number: Some(1.0),
                    scanlator: Some("Rustaceans".to_owned()),
                    uploaded_at: Some(1_700_000_000),
                }],
            )
            .await;
        assert!(chapters_res.is_ok());
        let Ok(chapters) = chapters_res else {
            panic!("test setup failed: chapters")
        };
        assert_eq!(chapters.len(), 1);
        let ch_id = chapters[0].id;

        let patched = db
            .patch_chapter(
                ch_id,
                &ChapterPatch {
                    is_read: Some(true),
                    last_page_read: Some(15),
                    is_bookmarked: Some(true),
                },
            )
            .await;
        assert!(patched.is_ok());

        let resynced = db
            .sync_chapters(
                manga.id,
                &[RemoteChapter {
                    source_key: "ch-1".to_owned(),
                    url: None,
                    title: "Chapter 1 (Remastered)".to_owned(),
                    chapter_number: Some(1.0),
                    volume_number: Some(1.0),
                    scanlator: Some("Rustaceans".to_owned()),
                    uploaded_at: Some(1_700_000_000),
                }],
            )
            .await;
        assert!(resynced.is_ok());
        if let Ok(list) = resynced {
            assert_eq!(list[0].title, "Chapter 1 (Remastered)");
            assert!(list[0].is_read);
            assert_eq!(list[0].last_page_read, 15);
            assert!(list[0].is_bookmarked);
        }

        assert!(db.enqueue_downloads(&[ch_id]).await.is_ok());
        let claimed = db.claim_next_download_job(1).await;
        assert!(claimed.as_ref().is_ok_and(Option::is_some));
        assert_eq!(db.recover_interrupted_downloads().await.ok(), Some(1));
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn descriptor(slug: &str) -> DomainResult<SourceDescriptor> {
        let slug = SourceSlug::parse(slug)?;
        Ok(SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::Declarative,
            name: "Test".to_owned(),
            lang: "en".to_owned(),
            version: 1,
            base_url: None,
            content_rating: ContentRating::Safe,
            supports_latest: true,
        })
    }

    fn details(key: &str) -> MangaDetails {
        MangaDetails {
            source_key: key.to_owned(),
            title: key.to_owned(),
            author: None,
            artist: None,
            description: None,
            genres: Vec::new(),
            status: PublicationStatus::Ongoing,
            cover_url: None,
        }
    }

    #[tokio::test]
    async fn plugin_installed_after_restore_takes_over_its_mangas() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        let real = descriptor("en.demo")?;

        let mut tx = db.begin_write().await?;
        let (slug, mapped) = tx
            .resolve_or_create_backup_source(real.numeric_id, "Demo")
            .await?;
        assert!(!mapped);
        let restored = SourceDescriptor {
            slug,
            ..real.clone()
        };
        let manga = tx.upsert_manga(&restored, &details("m"), true).await?;
        tx.commit().await?;

        db.upsert_installed_source(&real, Some("demo.toml"), None)
            .await?;
        assert_eq!(db.get_manga(manga.id).await?.source_slug, real.slug);
        assert_eq!(db.list_all_stored_sources().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn marking_unread_does_not_count_as_reading() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        let src = descriptor("en.demo")?;
        db.upsert_source(&src).await?;
        let manga = db.upsert_manga(&src, &details("m"), true).await?;
        let remote = RemoteChapter {
            source_key: "c1".to_owned(),
            url: None,
            title: "Chapter 1".to_owned(),
            chapter_number: Some(1.0),
            volume_number: None,
            scanlator: None,
            uploaded_at: None,
        };
        db.sync_chapters(manga.id, &[remote]).await?;
        let id = db.list_chapters(manga.id).await?[0].id;
        let unread = ChapterPatch {
            is_read: Some(false),
            last_page_read: Some(0),
            ..ChapterPatch::default()
        };

        assert_eq!(db.patch_chapter(id, &unread).await?.last_read_at, None);
        db.batch_update_chapters(&[id], Some(false), None).await?;
        db.batch_update_chapters(&[id], Some(false), Some(true))
            .await?;
        db.mark_previous_chapters(manga.id, id, false).await?;
        assert_eq!(db.list_chapters(manga.id).await?[0].last_read_at, None);

        db.batch_update_chapters(&[id], Some(true), None).await?;
        let read_at = db.list_chapters(manga.id).await?[0].last_read_at;
        assert!(read_at.is_some());
        assert_eq!(db.patch_chapter(id, &unread).await?.last_read_at, read_at);
        Ok(())
    }

    #[tokio::test]
    async fn a_new_tracker_login_drops_the_refresh_data_of_the_old_one() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        db.upsert_tracker_oauth_tokens(&UpsertTrackerToken {
            tracker_id: "anilist",
            username: Some("reader"),
            access_token: "old",
            refresh_token: Some("old-refresh"),
            expires_at: Some(1),
            client_id: Some("id"),
            client_secret: Some("secret"),
        })
        .await?;
        db.upsert_tracker_account("anilist", None, "new").await?;

        let rec = db
            .get_tracker_token_record("anilist")
            .await?
            .ok_or("no record")?;
        assert_eq!(rec.access_token, "new");
        assert_eq!(rec.username.as_deref(), Some("reader"));
        assert_eq!((rec.refresh_token, rec.expires_at), (None, None));
        assert_eq!((rec.client_id, rec.client_secret), (None, None));
        Ok(())
    }

    #[tokio::test]
    async fn dropped_write_transaction_leaves_nothing_behind() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        let src = descriptor("en.demo")?;
        db.upsert_source(&src).await?;
        let mut tx = db.begin_write().await?;
        tx.upsert_manga(&src, &details("m"), true).await?;
        drop(tx);
        assert_eq!(db.count_library_mangas().await?, 0);
        db.upsert_manga(&src, &details("m"), true).await?;
        assert_eq!(db.count_library_mangas().await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn failed_download_waits_and_gives_up_after_three_attempts() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        let src = descriptor("en.demo")?;
        db.upsert_source(&src).await?;
        let manga = db.upsert_manga(&src, &details("m"), true).await?;
        let remote = RemoteChapter {
            source_key: "c".to_owned(),
            url: None,
            title: "c".to_owned(),
            chapter_number: None,
            volume_number: None,
            scanlator: None,
            uploaded_at: None,
        };
        let chapter = db.sync_chapters(manga.id, &[remote]).await?[0].id;
        let job = db.enqueue_downloads(&[chapter]).await?[0].id;

        for (wait_secs, expected) in [
            (30, DownloadState::Queued),
            (120, DownloadState::Queued),
            (0, DownloadState::Failed),
        ] {
            assert!(db.claim_next_download_job(1).await?.is_some());
            assert_eq!(db.fail_download_job(job, "offline").await?, Some(expected));
            assert!(db.claim_next_download_job(1).await?.is_none(), "must wait");
            sqlx::query("UPDATE download_jobs SET updated_at = updated_at - ?")
                .bind(wait_secs)
                .execute(&db.writer)
                .await?;
        }
        db.retry_download_job(job).await?;
        assert!(db.claim_next_download_job(1).await?.is_some());
        assert!(db.retry_download_job(job).await.is_err(), "already running");

        db.delete_download_job(job).await?;
        assert_eq!(db.fail_download_job(job, "x").await?, None);
        assert!(
            db.complete_download_job(job, chapter, "a.cbz", 1, 1)
                .await
                .is_err()
        );
        assert!(!db.get_chapter(chapter).await?.is_downloaded);
        Ok(())
    }

    #[tokio::test]
    async fn per_source_download_cap_prevents_hammering_one_source() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        let src_a = descriptor("en.alpha")?;
        let src_b = descriptor("en.beta")?;
        db.upsert_source(&src_a).await?;
        db.upsert_source(&src_b).await?;

        let ma = db.upsert_manga(&src_a, &details("ma"), true).await?;
        let mb = db.upsert_manga(&src_b, &details("mb"), true).await?;
        let mk_ch = |k: &str| RemoteChapter {
            source_key: k.to_owned(),
            url: None,
            title: k.to_owned(),
            chapter_number: Some(1.0),
            volume_number: None,
            scanlator: None,
            uploaded_at: None,
        };
        let ca1 = db
            .sync_chapters(ma.id, &[mk_ch("ca1"), mk_ch("ca2")])
            .await?;
        let cb1 = db.sync_chapters(mb.id, &[mk_ch("cb1")]).await?;
        db.enqueue_downloads(&[ca1[0].id, ca1[1].id, cb1[0].id])
            .await?;

        let first = db.claim_next_download_job(1).await?;
        let second = db.claim_next_download_job(1).await?;
        assert_eq!(first.as_ref().map(|j| j.manga_id), Some(ma.id));
        assert_eq!(second.as_ref().map(|j| j.manga_id), Some(mb.id));
        assert!(db.claim_next_download_job(1).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn keyset_cursor_pagination_walks_exact_order_across_ties_and_sorts() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        let src_a = descriptor("en.alpha")?;
        let src_b = descriptor("en.beta")?;
        db.upsert_source(&src_a).await?;
        db.upsert_source(&src_b).await?;

        let mk_details = |key: &str, title: &str| {
            let mut d = details(key);
            d.title = title.to_owned();
            d
        };
        let mk_ch = |k: &str| RemoteChapter {
            source_key: k.to_owned(),
            url: None,
            title: k.to_owned(),
            chapter_number: Some(1.0),
            volume_number: None,
            scanlator: None,
            uploaded_at: None,
        };

        let m1 = db
            .upsert_manga(&src_a, &mk_details("k1", "Alpha"), true)
            .await?;
        let m2 = db
            .upsert_manga(&src_b, &mk_details("k2", "alpha"), true)
            .await?;
        let m3 = db
            .upsert_manga(&src_a, &mk_details("k3", "Beta"), true)
            .await?;
        let m4 = db
            .upsert_manga(&src_a, &mk_details("k4", "Charlie"), true)
            .await?;
        let m5 = db
            .upsert_manga(&src_a, &mk_details("k5", "Delta"), true)
            .await?;

        db.sync_chapters(m1.id, &[mk_ch("c1"), mk_ch("c2")]).await?;
        db.sync_chapters(m2.id, &[mk_ch("c1"), mk_ch("c2")]).await?;
        db.sync_chapters(m3.id, &[mk_ch("c1"), mk_ch("c2")]).await?;
        db.sync_chapters(m4.id, &[mk_ch("c1")]).await?;
        let _ = m5;

        for (sort_by, sort_desc) in [
            (MangaSortField::Title, false),
            (MangaSortField::Title, true),
            (MangaSortField::UnreadCount, true),
            (MangaSortField::UnreadCount, false),
        ] {
            let full: Vec<MangaId> = db
                .list_mangas(&MangaFilter {
                    in_library: Some(true),
                    sort_by: Some(sort_by),
                    sort_desc,
                    ..MangaFilter::default()
                })
                .await?
                .into_iter()
                .map(|m| m.id)
                .collect();
            assert_eq!(full.len(), 5);

            let mut paged = Vec::new();
            let mut cursor = None;
            loop {
                let batch = db
                    .list_mangas(&MangaFilter {
                        in_library: Some(true),
                        sort_by: Some(sort_by),
                        sort_desc,
                        limit: Some(2),
                        after_id: cursor,
                        ..MangaFilter::default()
                    })
                    .await?;
                if batch.is_empty() {
                    break;
                }
                cursor = batch.last().map(|m| m.id);
                paged.extend(batch.into_iter().map(|m| m.id));
            }
            assert_eq!(
                paged, full,
                "keyset pages must match full sort for {sort_by:?} desc={sort_desc}"
            );
        }

        assert!(
            db.list_mangas(&MangaFilter {
                after_id: Some(MangaId(999_999)),
                limit: Some(10),
                ..MangaFilter::default()
            })
            .await
            .is_err()
        );
        assert!(
            db.list_mangas(&MangaFilter {
                limit: Some(0),
                ..MangaFilter::default()
            })
            .await
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn batch_queries_preserve_ordering_chunk_boundaries_and_monotonic_tracks()
    -> DomainResult<()> {
        let dir = tempfile::tempdir().map_err(|e| DomainError::Storage(e.to_string()))?;
        let db = SqliteStorage::open(&dir.path().join("batch.sqlite"), 2).await?;

        let slug = SourceSlug::parse("local")?;
        let src = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::Local,
            name: "Local".to_owned(),
            lang: "multi".to_owned(),
            version: 1,
            base_url: None,
            content_rating: ContentRating::Safe,
            supports_latest: true,
        };
        db.upsert_source(&src).await?;

        let m1 = db
            .upsert_manga(
                &src,
                &MangaDetails {
                    source_key: "m1".to_owned(),
                    title: "Series One".to_owned(),
                    author: None,
                    artist: None,
                    description: None,
                    genres: vec![],
                    status: PublicationStatus::Ongoing,
                    cover_url: None,
                },
                true,
            )
            .await?;
        let m2 = db
            .upsert_manga(
                &src,
                &MangaDetails {
                    source_key: "m2".to_owned(),
                    title: "Series Two".to_owned(),
                    author: None,
                    artist: None,
                    description: None,
                    genres: vec![],
                    status: PublicationStatus::Ongoing,
                    cover_url: None,
                },
                true,
            )
            .await?;

        db.ensure_manga_exists(m1.id).await?;
        assert!(matches!(
            db.ensure_manga_exists(MangaId(999_999)).await,
            Err(DomainError::NotFound(_))
        ));

        let remote: Vec<RemoteChapter> = (1..=520)
            .map(|n| RemoteChapter {
                source_key: format!("ch-{n}"),
                url: None,
                title: format!("Chapter {n}"),
                chapter_number: Some(f64::from(n)),
                volume_number: None,
                scanlator: None,
                uploaded_at: None,
            })
            .collect();
        let chs_m1 = db.sync_chapters(m1.id, &remote).await?;
        assert_eq!(chs_m1.len(), 520);
        assert_eq!(chs_m1[0].source_order, 520);
        assert_eq!(chs_m1[519].source_order, 1);

        let chs_m2 = db.sync_chapters(m2.id, &remote[..3]).await?;
        assert_eq!(chs_m2.len(), 3);

        let cids: Vec<ChapterId> = chs_m1.iter().map(|c| c.id).collect();
        assert_eq!(db.batch_update_chapters(&cids, None, None).await?, 0);
        assert_eq!(
            db.batch_update_chapters(&cids, Some(true), Some(true))
                .await?,
            520
        );

        let mut requested = vec![cids[519], ChapterId(999_999), cids[0]];
        requested.extend_from_slice(&cids[1..510]);
        let loaded = db.get_chapters_by_ids(&requested).await?;
        assert_eq!(loaded.len(), 511);
        assert_eq!(loaded[0].id, cids[519]);
        assert_eq!(loaded[1].id, cids[0]);
        assert!(loaded.iter().all(|c| c.is_read && c.is_bookmarked));

        let grouped_chs = db.list_chapters_for_mangas(&[m1.id, m2.id]).await?;
        assert_eq!(grouped_chs.get(&m1.id).map(Vec::len), Some(520));
        assert_eq!(grouped_chs.get(&m2.id).map(Vec::len), Some(3));

        db.upsert_manga_track(
            m1.id,
            &UpsertMangaTrack {
                tracker_id: "anilist".to_owned(),
                remote_id: "101".to_owned(),
                remote_url: None,
                title: "Series One".to_owned(),
                last_chapter_read: 5.0,
                total_chapters: 520,
                status: 1,
                score: 0.0,
            },
            false,
        )
        .await?;
        db.upsert_manga_track(
            m2.id,
            &UpsertMangaTrack {
                tracker_id: "myanimelist".to_owned(),
                remote_id: "202".to_owned(),
                remote_url: None,
                title: "Series Two".to_owned(),
                last_chapter_read: 10.0,
                total_chapters: 20,
                status: 1,
                score: 0.0,
            },
            false,
        )
        .await?;

        let advanced = db
            .advance_tracks_for_mangas(&[(m1.id, 520.0), (m2.id, 3.0)])
            .await?;
        assert_eq!(advanced, 1);

        let grouped_tracks = db.list_tracks_for_mangas(&[m1.id, m2.id]).await?;
        assert_eq!(grouped_tracks[&m1.id][0].last_chapter_read, 520.0);
        assert!(grouped_tracks[&m1.id][0].sync_pending);
        assert_eq!(grouped_tracks[&m2.id][0].last_chapter_read, 10.0);
        assert!(!grouped_tracks[&m2.id][0].sync_pending);

        db.enqueue_downloads(&cids[..4]).await?;
        assert_eq!(db.count_download_jobs().await?, 4);
        Ok(())
    }

    #[tokio::test]
    async fn rollup_triggers_and_pre0004_backfill_stay_exact_across_mutations_and_sorts()
    -> DomainResult<()> {
        let dir = tempfile::tempdir().map_err(|e| DomainError::Storage(e.to_string()))?;
        let legacy_path = dir.path().join("legacy_upgrade.sqlite");

        {
            let opts = SqliteConnectOptions::new()
                .filename(&legacy_path)
                .create_if_missing(true)
                .foreign_keys(true);
            let raw_pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .map_err(map_sqlx_err)?;
            sqlx::raw_sql(MIGRATION_0001)
                .execute(&raw_pool)
                .await
                .map_err(map_sqlx_err)?;
            sqlx::raw_sql(MIGRATION_0002)
                .execute(&raw_pool)
                .await
                .map_err(map_sqlx_err)?;
            sqlx::raw_sql(MIGRATION_0003)
                .execute(&raw_pool)
                .await
                .map_err(map_sqlx_err)?;
            sqlx::query(
                "INSERT INTO sources (slug, numeric_id, driver_kind, name, installed_at)
                 VALUES ('local', 0, 'local', 'Local', 1000)",
            )
            .execute(&raw_pool)
            .await
            .map_err(map_sqlx_err)?;
            sqlx::query(
                "INSERT INTO mangas (id, source_slug, source_numeric_id, source_key, title, in_library, in_library_at, updated_at)
                 VALUES (1, 'local', 0, 's1', 'Legacy One', 1, 1000, 1000),
                        (2, 'local', 0, 's2', 'Legacy Two', 1, 1100, 1100)",
            )
            .execute(&raw_pool)
            .await
            .map_err(map_sqlx_err)?;
            sqlx::query(
                "INSERT INTO chapters (manga_id, source_key, title, source_order, uploaded_at, fetched_at, is_read, last_read_at, is_downloaded)
                 VALUES (1, 'c1', 'Ch 1', 1, 2000, 2000, 1, 5000, 1),
                        (1, 'c2', 'Ch 2', 2, 3000, 3000, 0, NULL, 0),
                        (2, 'c1', 'Ch 1', 1, NULL, 4000, 1, 4500, 0)",
            )
            .execute(&raw_pool)
            .await
            .map_err(map_sqlx_err)?;
            raw_pool.close().await;
        }

        let db = SqliteStorage::open(&legacy_path, 2).await?;
        let m1 = db.get_manga(MangaId(1)).await?;
        assert_eq!(m1.chapter_count, 2);
        assert_eq!(m1.unread_count, 1);
        assert_eq!(m1.downloaded_count, 1);

        let m2 = db.get_manga(MangaId(2)).await?;
        assert_eq!(m2.chapter_count, 1);
        assert_eq!(m2.unread_count, 0);
        assert_eq!(m2.downloaded_count, 0);

        let by_last_read = db
            .list_mangas(&MangaFilter {
                in_library: Some(true),
                sort_by: Some(MangaSortField::LastRead),
                sort_desc: true,
                ..MangaFilter::default()
            })
            .await?;
        assert_eq!(
            by_last_read.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![MangaId(1), MangaId(2)]
        );

        let by_latest_upload_page2 = db
            .list_mangas(&MangaFilter {
                in_library: Some(true),
                sort_by: Some(MangaSortField::LatestUpload),
                sort_desc: true,
                after_id: Some(MangaId(2)),
                limit: Some(5),
                ..MangaFilter::default()
            })
            .await?;
        assert_eq!(
            by_latest_upload_page2
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>(),
            vec![MangaId(1)]
        );

        let m1_chs = db.list_chapters(MangaId(1)).await?;
        let unread_cid = m1_chs[0].id;
        let downloaded_cid = m1_chs[1].id;

        db.patch_chapter(
            unread_cid,
            &ChapterPatch {
                is_read: Some(true),
                last_page_read: Some(10),
                is_bookmarked: None,
            },
        )
        .await?;
        db.clear_chapter_download(downloaded_cid).await?;

        let m1_after = db.get_manga(MangaId(1)).await?;
        assert_eq!(m1_after.chapter_count, 2);
        assert_eq!(m1_after.unread_count, 0);
        assert_eq!(m1_after.downloaded_count, 0);

        let fts_hits = db
            .list_mangas(&MangaFilter {
                query: Some("Legacy One".to_owned()),
                ..MangaFilter::default()
            })
            .await?;
        assert_eq!(fts_hits.len(), 1);
        assert_eq!(fts_hits[0].id, MangaId(1));

        sqlx::query("DELETE FROM chapters WHERE id = ?")
            .bind(unread_cid.get())
            .execute(&db.writer)
            .await
            .map_err(map_sqlx_err)?;
        assert_eq!(db.get_manga(MangaId(1)).await?.chapter_count, 1);

        db.close().await;
        let db_reopened = SqliteStorage::open(&legacy_path, 2).await?;
        assert_eq!(db_reopened.get_manga(MangaId(1)).await?.chapter_count, 1);
        db_reopened.close().await;
        Ok(())
    }
}
