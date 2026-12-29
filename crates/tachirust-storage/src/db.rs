use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{AssertSqlSafe, Row, Sqlite, SqliteConnection, SqlitePool, Transaction};

use tachirust_domain::{
    Category, CategoryId, CategoryPatch, Chapter, ChapterId, ChapterPatch, CreateCategory,
    DomainError, DomainResult, DownloadJob, DownloadJobId, DownloadState, Manga, MangaDetails,
    MangaFilter, MangaId, MangaPatch, MangaSortField, MangaSummary, MangaTrack, PluginRepo,
    PublicationStatus, ReadingHistoryEntry, RemoteChapter, SourceDescriptor, SourceNumericId,
    SourceSlug, TrackerTokenRecord, UpdateStrategy, UpsertMangaTrack,
    unix_timestamp_secs as unix_now,
};

const MIGRATION_0001: &str = include_str!("../migrations/0001_initial.sql");
const MIGRATION_0002: &str = include_str!("../migrations/0002_phase4_trackers.sql");
const MIGRATION_0003: &str = include_str!("../migrations/0003_phase6_parity.sql");
const MIGRATION_0004: &str = include_str!("../migrations/0004_manga_rollup_triggers.sql");
const MIGRATION_0005: &str = include_str!("../migrations/0005_auth_sessions.sql");
const MAX_DOWNLOAD_ATTEMPTS: i64 = 3;
const MAX_PERSISTED_AUTH_SESSIONS: i64 = 1024;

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
    writer: SqlitePool,
    reader: SqlitePool,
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

    // -------------------------------------------------------------------------
    // Sources & Plugin Repositories
    // -------------------------------------------------------------------------

    pub async fn upsert_source(&self, desc: &SourceDescriptor) -> DomainResult<()> {
        self.upsert_installed_source(desc, None, None).await
    }

    pub async fn upsert_installed_source(
        &self,
        desc: &SourceDescriptor,
        pkg_path: Option<&str>,
        repo_url: Option<&str>,
    ) -> DomainResult<()> {
        let now = unix_now();
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;

        // A backup restored before this plugin was installed left an `unmapped.*` row holding
        // the same numeric_id: rename it (and its mangas) so the plugin takes the library over.
        let placeholder: Option<String> = sqlx::query_scalar(
            "SELECT slug FROM sources WHERE numeric_id = ? AND slug != ? AND slug LIKE 'unmapped.%'",
        )
        .bind(desc.numeric_id.get())
        .bind(desc.slug.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;
        if let Some(old_slug) = placeholder {
            sqlx::query("PRAGMA defer_foreign_keys = ON")
                .execute(&mut *tx)
                .await
                .map_err(map_sqlx_err)?;
            for sql in [
                "UPDATE sources SET slug = ? WHERE slug = ?",
                "UPDATE mangas SET source_slug = ? WHERE source_slug = ?",
            ] {
                sqlx::query(sql)
                    .bind(desc.slug.as_str())
                    .bind(&old_slug)
                    .execute(&mut *tx)
                    .await
                    .map_err(map_sqlx_err)?;
            }
        }

        sqlx::query(
            "INSERT INTO sources (
                slug, numeric_id, driver_kind, name, lang, version, base_url,
                content_rating, pkg_path, repo_url, enabled, installed_at
             )
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?)
             ON CONFLICT(slug) DO UPDATE SET
                driver_kind = excluded.driver_kind,
                name = excluded.name,
                lang = excluded.lang,
                version = excluded.version,
                base_url = excluded.base_url,
                content_rating = excluded.content_rating,
                pkg_path = COALESCE(excluded.pkg_path, sources.pkg_path),
                repo_url = COALESCE(excluded.repo_url, sources.repo_url),
                enabled = 1",
        )
        .bind(desc.slug.as_str())
        .bind(desc.numeric_id.get())
        .bind(desc.driver_kind.as_str())
        .bind(&desc.name)
        .bind(&desc.lang)
        .bind(i64::from(desc.version))
        .bind(&desc.base_url)
        .bind(desc.content_rating as i64)
        .bind(pkg_path)
        .bind(repo_url)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;
        tx.commit().await.map_err(map_sqlx_err)?;
        Ok(())
    }

    /// Removes or disables an uninstalled plugin without breaking foreign-key integrity on saved library mangas.
    pub async fn remove_or_disable_plugin_source(
        &self,
        slug: &str,
    ) -> DomainResult<Option<String>> {
        let row = sqlx::query(
            "SELECT pkg_path, (SELECT COUNT(*) FROM mangas WHERE source_slug = ?) AS ref_cnt
             FROM sources WHERE slug = ?",
        )
        .bind(slug)
        .bind(slug)
        .fetch_optional(&self.writer)
        .await
        .map_err(map_sqlx_err)?
        .ok_or_else(|| DomainError::NotFound(format!("source '{slug}' not found")))?;

        let pkg_path: Option<String> = row.get("pkg_path");
        let ref_cnt: i64 = row.get("ref_cnt");

        if ref_cnt == 0 {
            sqlx::query("DELETE FROM sources WHERE slug = ?")
                .bind(slug)
                .execute(&self.writer)
                .await
                .map_err(map_sqlx_err)?;
        } else {
            sqlx::query("UPDATE sources SET enabled = 0, pkg_path = NULL WHERE slug = ?")
                .bind(slug)
                .execute(&self.writer)
                .await
                .map_err(map_sqlx_err)?;
        }

        Ok(pkg_path)
    }

    pub async fn get_source_settings(&self, slug: &str) -> DomainResult<serde_json::Value> {
        let row = sqlx::query("SELECT config_json FROM sources WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.reader)
            .await
            .map_err(map_sqlx_err)?;

        let Some(r) = row else {
            return Ok(serde_json::json!({}));
        };
        let raw: String = r.get("config_json");
        serde_json::from_str(&raw)
            .map_err(|e| DomainError::Storage(format!("corrupt source config_json: {e}")))
    }

    pub async fn set_source_settings(
        &self,
        slug: &str,
        settings: &serde_json::Value,
    ) -> DomainResult<()> {
        if !settings.is_object() {
            return Err(DomainError::Validation(
                "source settings must be a JSON object".to_owned(),
            ));
        }
        let encoded = serde_json::to_string(settings)
            .map_err(|e| DomainError::Validation(format!("invalid settings JSON: {e}")))?;

        let res = sqlx::query("UPDATE sources SET config_json = ? WHERE slug = ?")
            .bind(encoded)
            .bind(slug)
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!("source '{slug}' not found")));
        }
        Ok(())
    }

    pub async fn list_plugin_repos(&self) -> DomainResult<Vec<PluginRepo>> {
        let rows = sqlx::query("SELECT * FROM plugin_repos ORDER BY name COLLATE NOCASE ASC")
            .fetch_all(&self.reader)
            .await
            .map_err(map_sqlx_err)?;
        Ok(rows
            .into_iter()
            .map(|r| PluginRepo {
                url: r.get("url"),
                name: r.get("name"),
                etag: r.get("etag"),
                last_synced_at: r.get("last_synced_at"),
            })
            .collect())
    }

    pub async fn upsert_plugin_repo(&self, url: &str, name: &str) -> DomainResult<PluginRepo> {
        let clean_url = url.trim();
        let clean_name = name.trim();
        if clean_url.is_empty() || clean_name.is_empty() {
            return Err(DomainError::Validation(
                "plugin repository url and name must not be empty".to_owned(),
            ));
        }
        sqlx::query(
            "INSERT INTO plugin_repos (url, name) VALUES (?, ?)
             ON CONFLICT(url) DO UPDATE SET name = excluded.name",
        )
        .bind(clean_url)
        .bind(clean_name)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;

        let row = sqlx::query("SELECT * FROM plugin_repos WHERE url = ?")
            .bind(clean_url)
            .fetch_one(&self.writer)
            .await
            .map_err(map_sqlx_err)?;

        Ok(PluginRepo {
            url: row.get("url"),
            name: row.get("name"),
            etag: row.get("etag"),
            last_synced_at: row.get("last_synced_at"),
        })
    }

    pub async fn touch_plugin_repo_synced(&self, url: &str) -> DomainResult<()> {
        let now = unix_now();
        sqlx::query("UPDATE plugin_repos SET last_synced_at = ? WHERE url = ?")
            .bind(now)
            .bind(url)
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(())
    }

    pub async fn delete_plugin_repo(&self, url: &str) -> DomainResult<()> {
        let res = sqlx::query("DELETE FROM plugin_repos WHERE url = ?")
            .bind(url.trim())
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!(
                "plugin repository '{}' not found",
                url.trim()
            )));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Mangas & Library
    // -------------------------------------------------------------------------

    pub async fn upsert_manga(
        &self,
        source: &SourceDescriptor,
        details: &MangaDetails,
        add_to_library: bool,
    ) -> DomainResult<Manga> {
        let mut tx = self.begin_write().await?;
        let out = tx.upsert_manga(source, details, add_to_library).await?;
        tx.commit().await?;
        Ok(out)
    }

    /// Upserts lightweight catalog browse entries inside a single transaction without clobbering existing details or library flags.
    pub async fn upsert_catalog_summaries(
        &self,
        source: &SourceDescriptor,
        entries: &[MangaSummary],
    ) -> DomainResult<Vec<Manga>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let now = unix_now();
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;
        let mut ids = Vec::with_capacity(entries.len());

        for item in entries {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO mangas (
                    source_slug, source_numeric_id, source_key, title, cover_url,
                    in_library, details_initialized, updated_at
                 )
                 VALUES (?, ?, ?, ?, ?, 0, 0, ?)
                 ON CONFLICT(source_numeric_id, source_key) DO UPDATE SET
                    source_slug = excluded.source_slug,
                    title = CASE WHEN mangas.details_initialized = 1 THEN mangas.title ELSE excluded.title END,
                    cover_url = COALESCE(mangas.cover_url, excluded.cover_url)
                 RETURNING id",
            )
            .bind(source.slug.as_str())
            .bind(source.numeric_id.get())
            .bind(&item.source_key)
            .bind(&item.title)
            .bind(&item.cover_url)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_err)?;

            ids.push(MangaId(id));
        }

        tx.commit().await.map_err(map_sqlx_err)?;

        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.push(self.get_manga_with_pool(&self.writer, id).await?);
        }
        Ok(out)
    }

    pub async fn get_manga(&self, id: MangaId) -> DomainResult<Manga> {
        self.get_manga_with_pool(&self.reader, id).await
    }

    /// Lightweight `O(1)` primary-key existence check that avoids chapter rollup subqueries.
    pub async fn ensure_manga_exists(&self, id: MangaId) -> DomainResult<()> {
        let mut conn = self.reader.acquire().await.map_err(map_sqlx_err)?;
        ensure_manga_exists_conn(&mut conn, id).await
    }

    pub async fn find_manga_by_source_key(
        &self,
        numeric_id: SourceNumericId,
        source_key: &str,
    ) -> DomainResult<Option<Manga>> {
        let row =
            sqlx::query("SELECT id FROM mangas WHERE source_numeric_id = ? AND source_key = ?")
                .bind(numeric_id.get())
                .bind(source_key)
                .fetch_optional(&self.reader)
                .await
                .map_err(map_sqlx_err)?;
        match row {
            Some(r) => Ok(Some(self.get_manga(MangaId(r.get("id"))).await?)),
            None => Ok(None),
        }
    }

    async fn get_manga_with_pool(&self, pool: &SqlitePool, id: MangaId) -> DomainResult<Manga> {
        let mut conn = pool.acquire().await.map_err(map_sqlx_err)?;
        load_manga(&mut conn, id).await
    }

    pub async fn list_mangas(&self, filter: &MangaFilter) -> DomainResult<Vec<Manga>> {
        if filter.limit == Some(0) {
            return Err(DomainError::Validation(
                "limit must be at least 1".to_owned(),
            ));
        }

        let sort_field = filter.sort_by.unwrap_or_default();
        let cursor_anchor = match filter.after_id {
            Some(cursor_id) => Some(self.load_manga_cursor_anchor(cursor_id, sort_field).await?),
            None => None,
        };
        let fts_match = filter.query.as_deref().and_then(build_safe_fts_query);

        let mut sql = String::from("SELECT m.* FROM mangas m WHERE 1 = 1");

        if filter.in_library.is_some() {
            sql.push_str(" AND m.in_library = ?");
        }
        if fts_match.is_some() {
            sql.push_str(" AND m.id IN (SELECT rowid FROM mangas_fts WHERE mangas_fts MATCH ?)");
        }
        if let Some(cat_id) = filter.category_id {
            if cat_id == 0 {
                sql.push_str(
                    " AND NOT EXISTS (SELECT 1 FROM manga_categories mc WHERE mc.manga_id = m.id)",
                );
            } else {
                sql.push_str(
                    " AND EXISTS (SELECT 1 FROM manga_categories mc WHERE mc.manga_id = m.id AND mc.category_id = ?)",
                );
            }
        }
        if filter.unread_only {
            sql.push_str(" AND m.unread_count > 0");
        }
        if filter.downloaded_only {
            sql.push_str(" AND m.downloaded_count > 0");
        }
        if filter.status.is_some() {
            sql.push_str(" AND m.status = ?");
        }
        if filter.tracked_only {
            sql.push_str(" AND EXISTS (SELECT 1 FROM manga_tracks mt WHERE mt.manga_id = m.id)");
        }
        if cursor_anchor.is_some() {
            let cmp_op = if filter.sort_desc { "<" } else { ">" };
            if let Some(metric_expr) = numeric_sort_metric_sql(sort_field) {
                sql.push_str(&format!(
                    " AND ({metric_expr} {cmp_op} ? OR ({metric_expr} = ? AND \
                     (m.title > ? COLLATE NOCASE OR (m.title = ? COLLATE NOCASE AND m.id > ?))))"
                ));
            } else {
                sql.push_str(&format!(
                    " AND (m.title {cmp_op} ? COLLATE NOCASE OR \
                     (m.title = ? COLLATE NOCASE AND m.id > ?))"
                ));
            }
        }

        let dir = if filter.sort_desc { "DESC" } else { "ASC" };
        match numeric_sort_metric_sql(sort_field) {
            Some(metric_expr) => {
                sql.push_str(&format!(
                    " ORDER BY {metric_expr} {dir}, m.title COLLATE NOCASE ASC, m.id ASC"
                ));
            }
            None => {
                sql.push_str(&format!(" ORDER BY m.title COLLATE NOCASE {dir}, m.id ASC"));
            }
        }
        if filter.limit.is_some() {
            sql.push_str(" LIMIT ?");
        }

        // Built from fixed text only; every value is bound below.
        let mut q = sqlx::query(AssertSqlSafe(sql));
        if let Some(in_lib) = filter.in_library {
            q = q.bind(i64::from(in_lib));
        }
        if let Some(ref fts) = fts_match {
            q = q.bind(fts);
        }
        if let Some(cat_id) = filter.category_id
            && cat_id != 0
        {
            q = q.bind(cat_id);
        }
        if let Some(st) = filter.status {
            q = q.bind(st as i64);
        }
        if let Some(ref anchor) = cursor_anchor {
            if let Some(metric) = anchor.metric {
                q = q
                    .bind(metric)
                    .bind(metric)
                    .bind(&anchor.title)
                    .bind(&anchor.title)
                    .bind(anchor.id);
            } else {
                q = q.bind(&anchor.title).bind(&anchor.title).bind(anchor.id);
            }
        }
        if let Some(lim) = filter.limit {
            q = q.bind(i64::from(lim));
        }

        let rows = q.fetch_all(&self.reader).await.map_err(map_sqlx_err)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        // Batch-load category bindings scoped strictly to matched manga IDs (chunked <= 500 binds).
        let manga_ids: Vec<i64> = rows.iter().map(|r| r.get::<i64, _>("id")).collect();
        let mut cat_map: HashMap<i64, Vec<CategoryId>> = HashMap::with_capacity(manga_ids.len());
        for chunk in manga_ids.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let cat_sql = format!(
                "SELECT manga_id, category_id FROM manga_categories \
                 WHERE manga_id IN ({placeholders}) ORDER BY category_id"
            );
            let mut cq = sqlx::query(AssertSqlSafe(cat_sql));
            for &mid in chunk {
                cq = cq.bind(mid);
            }
            let cat_rows = cq.fetch_all(&self.reader).await.map_err(map_sqlx_err)?;
            for r in cat_rows {
                cat_map
                    .entry(r.get::<i64, _>("manga_id"))
                    .or_default()
                    .push(CategoryId(r.get::<i64, _>("category_id")));
            }
        }

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let mid = r.get::<i64, _>("id");
            let cats = cat_map.remove(&mid).unwrap_or_default();
            out.push(decode_manga_row(&r, cats)?);
        }
        Ok(out)
    }

    async fn load_manga_cursor_anchor(
        &self,
        cursor_id: MangaId,
        sort_field: MangaSortField,
    ) -> DomainResult<MangaCursorAnchor> {
        let sql = match numeric_sort_metric_sql(sort_field) {
            Some(metric_expr) => {
                format!("SELECT m.title, {metric_expr} AS sort_metric FROM mangas m WHERE m.id = ?")
            }
            None => "SELECT m.title FROM mangas m WHERE m.id = ?".to_owned(),
        };
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(cursor_id.get())
            .fetch_optional(&self.reader)
            .await
            .map_err(map_sqlx_err)?
            .ok_or_else(|| {
                DomainError::Validation(format!(
                    "invalid after_id cursor: manga {cursor_id} not found"
                ))
            })?;

        Ok(MangaCursorAnchor {
            id: cursor_id.get(),
            title: row.get("title"),
            metric: numeric_sort_metric_sql(sort_field).map(|_| row.get::<i64, _>("sort_metric")),
        })
    }

    pub async fn patch_manga(&self, id: MangaId, patch: &MangaPatch) -> DomainResult<Manga> {
        let mut tx = self.begin_write().await?;
        let out = tx.patch_manga(id, patch).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn count_library_mangas(&self) -> DomainResult<i64> {
        let row = sqlx::query("SELECT COUNT(*) AS cnt FROM mangas WHERE in_library = 1")
            .fetch_one(&self.reader)
            .await
            .map_err(map_sqlx_err)?;
        Ok(row.get::<i64, _>("cnt"))
    }

    pub async fn set_custom_cover_path(
        &self,
        id: MangaId,
        custom_path: Option<&str>,
    ) -> DomainResult<Manga> {
        let now = unix_now();
        let res =
            sqlx::query("UPDATE mangas SET custom_cover_path = ?, updated_at = ? WHERE id = ?")
                .bind(custom_path)
                .bind(now)
                .bind(id.get())
                .execute(&self.writer)
                .await
                .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!("manga {id} not found")));
        }
        self.get_manga_with_pool(&self.writer, id).await
    }

    pub async fn get_custom_cover_path(&self, id: MangaId) -> DomainResult<Option<String>> {
        let row = sqlx::query("SELECT custom_cover_path FROM mangas WHERE id = ?")
            .bind(id.get())
            .fetch_optional(&self.reader)
            .await
            .map_err(map_sqlx_err)?
            .ok_or_else(|| DomainError::NotFound(format!("manga {id} not found")))?;
        Ok(row.get::<Option<String>, _>("custom_cover_path"))
    }

    pub async fn list_reading_history(&self, limit: u32) -> DomainResult<Vec<ReadingHistoryEntry>> {
        let rows = sqlx::query(
            "SELECT c.id AS chapter_id, c.manga_id, m.title AS manga_title,
                    c.title AS chapter_title, c.chapter_number, c.last_page_read,
                    c.page_count, c.is_read, c.last_read_at
             FROM chapters c
             JOIN mangas m ON m.id = c.manga_id
             WHERE c.last_read_at IS NOT NULL
             ORDER BY c.last_read_at DESC, c.id DESC
             LIMIT ?",
        )
        .bind(i64::from(limit.clamp(1, 500)))
        .fetch_all(&self.reader)
        .await
        .map_err(map_sqlx_err)?;

        Ok(rows
            .into_iter()
            .map(|r| ReadingHistoryEntry {
                chapter_id: ChapterId(r.get("chapter_id")),
                manga_id: MangaId(r.get("manga_id")),
                manga_title: r.get("manga_title"),
                chapter_title: r.get("chapter_title"),
                chapter_number: r.get("chapter_number"),
                last_page_read: u32::try_from(r.get::<i64, _>("last_page_read")).unwrap_or(0),
                page_count: r
                    .get::<Option<i64>, _>("page_count")
                    .and_then(|v| u32::try_from(v).ok()),
                is_read: r.get::<i64, _>("is_read") != 0,
                last_read_at: r.get::<Option<i64>, _>("last_read_at").unwrap_or(0),
            })
            .collect())
    }

    // -------------------------------------------------------------------------
    // Chapters (Non-Destructive Merge & Progress Tracking)
    // -------------------------------------------------------------------------

    /// Upserts remote chapters inside a single transaction while preserving read/bookmark/download state.
    pub async fn sync_chapters(
        &self,
        manga_id: MangaId,
        remote: &[RemoteChapter],
    ) -> DomainResult<Vec<Chapter>> {
        let now = unix_now();
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;

        for (chunk_idx, chunk) in remote.chunks(90).enumerate() {
            let base_idx = chunk_idx * 90;
            let values_sql = repeat_sql("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", chunk.len());
            let sql = format!(
                "INSERT INTO chapters (
                    manga_id, source_key, url, title, chapter_number, volume_number,
                    source_order, scanlator, uploaded_at, fetched_at
                 )
                 VALUES {values_sql}
                 ON CONFLICT(manga_id, source_key) DO UPDATE SET
                    url = COALESCE(excluded.url, chapters.url),
                    title = excluded.title,
                    chapter_number = COALESCE(excluded.chapter_number, chapters.chapter_number),
                    volume_number = COALESCE(excluded.volume_number, chapters.volume_number),
                    source_order = excluded.source_order,
                    scanlator = COALESCE(excluded.scanlator, chapters.scanlator),
                    uploaded_at = COALESCE(excluded.uploaded_at, chapters.uploaded_at)"
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for (offset, ch) in chunk.iter().enumerate() {
                // Remote drivers return oldest->newest (0..N).
                let source_order = ((base_idx + offset) as i64) + 1;
                q = q
                    .bind(manga_id.get())
                    .bind(&ch.source_key)
                    .bind(&ch.url)
                    .bind(&ch.title)
                    .bind(ch.chapter_number)
                    .bind(ch.volume_number)
                    .bind(source_order)
                    .bind(&ch.scanlator)
                    .bind(ch.uploaded_at)
                    .bind(now);
            }
            q.execute(&mut *tx).await.map_err(map_sqlx_err)?;
        }

        sqlx::query("UPDATE mangas SET chapters_last_fetched_at = ?, updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(now)
            .bind(manga_id.get())
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_err)?;

        tx.commit().await.map_err(map_sqlx_err)?;
        self.list_chapters_with_pool(&self.writer, manga_id).await
    }

    pub async fn list_chapters(&self, manga_id: MangaId) -> DomainResult<Vec<Chapter>> {
        self.list_chapters_with_pool(&self.reader, manga_id).await
    }

    /// Batch-loads chapters for multiple mangas in bounded `IN (...)` chunks, preserving
    /// `source_order DESC, id DESC` order per manga.
    pub async fn list_chapters_for_mangas(
        &self,
        manga_ids: &[MangaId],
    ) -> DomainResult<HashMap<MangaId, Vec<Chapter>>> {
        if manga_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut grouped: HashMap<MangaId, Vec<Chapter>> = HashMap::with_capacity(manga_ids.len());
        for chunk in manga_ids.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT * FROM chapters WHERE manga_id IN ({placeholders}) \
                 ORDER BY manga_id ASC, source_order DESC, id DESC"
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for &mid in chunk {
                q = q.bind(mid.get());
            }
            let rows = q.fetch_all(&self.reader).await.map_err(map_sqlx_err)?;
            for row in &rows {
                let ch = decode_chapter_row(row)?;
                grouped.entry(ch.manga_id).or_default().push(ch);
            }
        }
        Ok(grouped)
    }

    /// Batch-loads chapters by ID in bounded `IN (...)` chunks, preserving input order and skipping missing IDs.
    pub async fn get_chapters_by_ids(
        &self,
        chapter_ids: &[ChapterId],
    ) -> DomainResult<Vec<Chapter>> {
        if chapter_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut by_id: HashMap<ChapterId, Chapter> = HashMap::with_capacity(chapter_ids.len());
        for chunk in chapter_ids.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!("SELECT * FROM chapters WHERE id IN ({placeholders})");
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for &cid in chunk {
                q = q.bind(cid.get());
            }
            let rows = q.fetch_all(&self.reader).await.map_err(map_sqlx_err)?;
            for row in &rows {
                let ch = decode_chapter_row(row)?;
                by_id.insert(ch.id, ch);
            }
        }
        Ok(chapter_ids
            .iter()
            .filter_map(|cid| by_id.get(cid).cloned())
            .collect())
    }

    async fn list_chapters_with_pool(
        &self,
        pool: &SqlitePool,
        manga_id: MangaId,
    ) -> DomainResult<Vec<Chapter>> {
        let rows = sqlx::query(
            "SELECT * FROM chapters WHERE manga_id = ? ORDER BY source_order DESC, id DESC",
        )
        .bind(manga_id.get())
        .fetch_all(pool)
        .await
        .map_err(map_sqlx_err)?;

        rows.iter().map(decode_chapter_row).collect()
    }

    pub async fn get_chapter(&self, chapter_id: ChapterId) -> DomainResult<Chapter> {
        self.get_chapter_with_pool(&self.reader, chapter_id).await
    }

    async fn get_chapter_with_pool(
        &self,
        pool: &SqlitePool,
        chapter_id: ChapterId,
    ) -> DomainResult<Chapter> {
        let row = sqlx::query("SELECT * FROM chapters WHERE id = ?")
            .bind(chapter_id.get())
            .fetch_optional(pool)
            .await
            .map_err(map_sqlx_err)?
            .ok_or_else(|| DomainError::NotFound(format!("chapter {chapter_id} not found")))?;
        decode_chapter_row(&row)
    }

    pub async fn patch_chapter(
        &self,
        chapter_id: ChapterId,
        patch: &ChapterPatch,
    ) -> DomainResult<Chapter> {
        let current = self.get_chapter_with_pool(&self.writer, chapter_id).await?;
        let now = unix_now();

        let is_read = patch.is_read.unwrap_or(current.is_read);
        let last_page = patch.last_page_read.unwrap_or(current.last_page_read);
        let is_bookmarked = patch.is_bookmarked.unwrap_or(current.is_bookmarked);
        let last_read_at = if patch.is_read.is_some() || patch.last_page_read.is_some() {
            Some(now)
        } else {
            current.last_read_at
        };

        sqlx::query(
            "UPDATE chapters
             SET is_read = ?, last_page_read = ?, last_read_at = ?, is_bookmarked = ?
             WHERE id = ?",
        )
        .bind(i64::from(is_read))
        .bind(i64::from(last_page))
        .bind(last_read_at)
        .bind(i64::from(is_bookmarked))
        .bind(chapter_id.get())
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;

        self.get_chapter_with_pool(&self.writer, chapter_id).await
    }

    pub async fn batch_update_chapters(
        &self,
        chapter_ids: &[ChapterId],
        is_read: Option<bool>,
        is_bookmarked: Option<bool>,
    ) -> DomainResult<u64> {
        enum Mode {
            Both(bool, bool),
            Read(bool),
            Bookmarked(bool),
        }

        if chapter_ids.is_empty() {
            return Ok(0);
        }
        let mode = match (is_read, is_bookmarked) {
            (Some(read), Some(bm)) => Mode::Both(read, bm),
            (Some(read), None) => Mode::Read(read),
            (None, Some(bm)) => Mode::Bookmarked(bm),
            (None, None) => return Ok(0),
        };
        let now = unix_now();
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;
        let mut updated = 0_u64;

        for chunk in chapter_ids.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let mut q = match mode {
                Mode::Both(read, bm) => sqlx::query(AssertSqlSafe(format!(
                    "UPDATE chapters SET is_read = ?, last_read_at = ?, is_bookmarked = ? \
                     WHERE id IN ({placeholders})"
                )))
                .bind(i64::from(read))
                .bind(now)
                .bind(i64::from(bm)),
                Mode::Read(read) => sqlx::query(AssertSqlSafe(format!(
                    "UPDATE chapters SET is_read = ?, last_read_at = ? \
                     WHERE id IN ({placeholders})"
                )))
                .bind(i64::from(read))
                .bind(now),
                Mode::Bookmarked(bm) => sqlx::query(AssertSqlSafe(format!(
                    "UPDATE chapters SET is_bookmarked = ? WHERE id IN ({placeholders})"
                )))
                .bind(i64::from(bm)),
            };
            for &cid in chunk {
                q = q.bind(cid.get());
            }
            let res = q.execute(&mut *tx).await.map_err(map_sqlx_err)?;
            updated = updated.saturating_add(res.rows_affected());
        }

        tx.commit().await.map_err(map_sqlx_err)?;
        Ok(updated)
    }

    /// Marks `up_to_chapter_id` and every earlier chapter (`source_order <= target.source_order`)
    /// on `manga_id` as read or unread, returning the affected `ChapterId`s.
    pub async fn mark_previous_chapters(
        &self,
        manga_id: MangaId,
        up_to_chapter_id: ChapterId,
        is_read: bool,
    ) -> DomainResult<Vec<ChapterId>> {
        let target = self
            .get_chapter_with_pool(&self.writer, up_to_chapter_id)
            .await?;
        if target.manga_id != manga_id {
            return Err(DomainError::Validation(format!(
                "chapter {up_to_chapter_id} does not belong to manga {manga_id}"
            )));
        }
        let now = unix_now();
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;

        let rows = sqlx::query(
            "SELECT id FROM chapters WHERE manga_id = ? AND source_order <= ? ORDER BY source_order ASC",
        )
        .bind(manga_id.get())
        .bind(target.source_order)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        let cids: Vec<ChapterId> = rows
            .into_iter()
            .map(|r| ChapterId(r.get::<i64, _>("id")))
            .collect();

        sqlx::query(
            "UPDATE chapters
             SET is_read = ?, last_read_at = ?
             WHERE manga_id = ? AND source_order <= ?",
        )
        .bind(i64::from(is_read))
        .bind(now)
        .bind(manga_id.get())
        .bind(target.source_order)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        tx.commit().await.map_err(map_sqlx_err)?;
        Ok(cids)
    }

    pub async fn set_chapter_page_count(
        &self,
        chapter_id: ChapterId,
        page_count: u32,
    ) -> DomainResult<()> {
        sqlx::query("UPDATE chapters SET page_count = ? WHERE id = ?")
            .bind(i64::from(page_count))
            .bind(chapter_id.get())
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(())
    }

    pub async fn clear_chapter_download(&self, chapter_id: ChapterId) -> DomainResult<()> {
        sqlx::query(
            "UPDATE chapters
             SET is_downloaded = 0, archive_rel_path = NULL, archive_size_bytes = NULL
             WHERE id = ?",
        )
        .bind(chapter_id.get())
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Categories
    // -------------------------------------------------------------------------

    pub async fn list_categories(&self) -> DomainResult<Vec<Category>> {
        self.list_categories_with_pool(&self.reader).await
    }

    async fn list_categories_with_pool(&self, pool: &SqlitePool) -> DomainResult<Vec<Category>> {
        let rows = sqlx::query(
            "SELECT c.*,
                (SELECT COUNT(*) FROM manga_categories mc
                 JOIN mangas m ON m.id = mc.manga_id
                 WHERE mc.category_id = c.id AND m.in_library = 1) AS manga_count
             FROM categories c
             ORDER BY c.sort_order ASC, c.id ASC",
        )
        .fetch_all(pool)
        .await
        .map_err(map_sqlx_err)?;

        Ok(rows.iter().map(decode_category_row).collect())
    }

    pub async fn create_category(&self, input: &CreateCategory) -> DomainResult<Category> {
        let mut tx = self.begin_write().await?;
        let out = tx.create_category(input).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn patch_category(
        &self,
        id: CategoryId,
        patch: &CategoryPatch,
    ) -> DomainResult<Category> {
        let mut tx = self.begin_write().await?;
        let out = tx.patch_category(id, patch).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn delete_category(&self, id: CategoryId) -> DomainResult<()> {
        let res = sqlx::query("DELETE FROM categories WHERE id = ?")
            .bind(id.get())
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!("category {id} not found")));
        }
        Ok(())
    }

    pub async fn set_manga_categories(
        &self,
        manga_id: MangaId,
        category_ids: &[CategoryId],
    ) -> DomainResult<()> {
        let mut tx = self.begin_write().await?;
        tx.set_manga_categories(manga_id, category_ids).await?;
        tx.commit().await
    }

    // -------------------------------------------------------------------------
    // Crash-Safe Persistent Download Queue
    // -------------------------------------------------------------------------

    /// Resets interrupted `downloading`/`packaging` jobs back to `queued` on startup recovery.
    pub async fn recover_interrupted_downloads(&self) -> DomainResult<u64> {
        let now = unix_now();
        let res = sqlx::query(
            "UPDATE download_jobs
             SET state = 'queued', pages_done = 0, updated_at = ?
             WHERE state IN ('downloading', 'packaging')",
        )
        .bind(now)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(res.rows_affected())
    }

    pub async fn enqueue_downloads(
        &self,
        chapter_ids: &[ChapterId],
    ) -> DomainResult<Vec<DownloadJob>> {
        if chapter_ids.is_empty() {
            return Ok(Vec::new());
        }
        let now = unix_now();
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;
        let mut next_p: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(priority), 0) FROM download_jobs")
                .fetch_one(&mut *tx)
                .await
                .map_err(map_sqlx_err)?;
        let mut created_ids = Vec::with_capacity(chapter_ids.len());

        for cid in chapter_ids {
            let is_downloaded: Option<i64> =
                sqlx::query_scalar("SELECT is_downloaded FROM chapters WHERE id = ?")
                    .bind(cid.get())
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(map_sqlx_err)?;
            let Some(dl_flag) = is_downloaded else {
                return Err(DomainError::NotFound(format!("chapter {cid} not found")));
            };
            if dl_flag != 0 {
                continue;
            }
            next_p = next_p.saturating_add(1);

            let job_id: i64 = sqlx::query_scalar(
                "INSERT INTO download_jobs (chapter_id, priority, state, pages_done, retry_count, created_at, updated_at)
                 VALUES (?, ?, 'queued', 0, 0, ?, ?)
                 ON CONFLICT(chapter_id) DO UPDATE SET
                    state = CASE WHEN download_jobs.state = 'failed' THEN 'queued' ELSE download_jobs.state END,
                    retry_count = CASE WHEN download_jobs.state IN ('failed', 'queued') THEN 0 ELSE download_jobs.retry_count END,
                    last_error = NULL,
                    updated_at = excluded.updated_at
                 RETURNING id",
            )
            .bind(cid.get())
            .bind(next_p)
            .bind(now)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_sqlx_err)?;

            created_ids.push(DownloadJobId(job_id));
        }

        tx.commit().await.map_err(map_sqlx_err)?;
        if created_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(created_ids.len());
        for chunk in created_ids.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT dj.*, c.manga_id, c.title AS chapter_title, m.title AS manga_title
                 FROM download_jobs dj
                 JOIN chapters c ON c.id = dj.chapter_id
                 JOIN mangas m ON m.id = c.manga_id
                 WHERE dj.id IN ({placeholders})
                 ORDER BY dj.priority ASC, dj.id ASC"
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for &jid in chunk {
                q = q.bind(jid.get());
            }
            let rows = q.fetch_all(&self.writer).await.map_err(map_sqlx_err)?;
            out.extend(rows.iter().map(decode_download_job_row));
        }
        Ok(out)
    }

    pub async fn list_download_jobs(&self) -> DomainResult<Vec<DownloadJob>> {
        self.list_download_jobs_with_pool(&self.reader).await
    }

    pub async fn count_download_jobs(&self) -> DomainResult<usize> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM download_jobs")
            .fetch_one(&self.reader)
            .await
            .map_err(map_sqlx_err)?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    async fn list_download_jobs_with_pool(
        &self,
        pool: &SqlitePool,
    ) -> DomainResult<Vec<DownloadJob>> {
        let rows = sqlx::query(
            "SELECT dj.*, c.manga_id, c.title AS chapter_title, m.title AS manga_title
             FROM download_jobs dj
             JOIN chapters c ON c.id = dj.chapter_id
             JOIN mangas m ON m.id = c.manga_id
             ORDER BY dj.priority ASC, dj.id ASC",
        )
        .fetch_all(pool)
        .await
        .map_err(map_sqlx_err)?;

        Ok(rows.iter().map(decode_download_job_row).collect())
    }

    /// Atomically claims the highest-priority `queued` download job whose source has fewer
    /// than `max_per_source` currently active (`downloading` / `packaging`) jobs.
    pub async fn claim_next_download_job(
        &self,
        max_per_source: usize,
    ) -> DomainResult<Option<DownloadJob>> {
        let now = unix_now();
        let cap = i64::try_from(max_per_source.max(1)).unwrap_or(1);
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;

        let next_row = sqlx::query(
            // Failed attempts wait 30 s, then 2 min, before the job is offered again.
            "SELECT dj.id
             FROM download_jobs dj
             JOIN chapters c ON c.id = dj.chapter_id
             JOIN mangas m ON m.id = c.manga_id
             WHERE dj.state = 'queued'
               AND (dj.retry_count = 0 OR dj.updated_at + (30 << (2 * (dj.retry_count - 1))) <= ?)
               AND (
                   SELECT COUNT(*)
                   FROM download_jobs adj
                   JOIN chapters ac ON ac.id = adj.chapter_id
                   JOIN mangas am ON am.id = ac.manga_id
                   WHERE adj.state IN ('downloading', 'packaging')
                     AND am.source_slug = m.source_slug
               ) < ?
             ORDER BY dj.priority ASC, dj.id ASC LIMIT 1",
        )
        .bind(now)
        .bind(cap)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        let Some(r) = next_row else {
            tx.commit().await.map_err(map_sqlx_err)?;
            return Ok(None);
        };
        let jid = r.get::<i64, _>("id");

        sqlx::query(
            "UPDATE download_jobs SET state = 'downloading', pages_done = 0, last_error = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(now)
        .bind(jid)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        let full = sqlx::query(
            "SELECT dj.*, c.manga_id, c.title AS chapter_title, m.title AS manga_title
             FROM download_jobs dj
             JOIN chapters c ON c.id = dj.chapter_id
             JOIN mangas m ON m.id = c.manga_id
             WHERE dj.id = ?",
        )
        .bind(jid)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        tx.commit().await.map_err(map_sqlx_err)?;
        Ok(Some(decode_download_job_row(&full)))
    }

    pub async fn update_download_progress(
        &self,
        job_id: DownloadJobId,
        state: DownloadState,
        pages_done: u32,
        pages_total: u32,
    ) -> DomainResult<()> {
        let now = unix_now();
        let res = sqlx::query(
            "UPDATE download_jobs
             SET state = ?, pages_done = ?, pages_total = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(state.as_str())
        .bind(i64::from(pages_done))
        .bind(i64::from(pages_total))
        .bind(now)
        .bind(job_id.get())
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!(
                "download job {job_id} was cancelled"
            )));
        }
        Ok(())
    }

    pub async fn complete_download_job(
        &self,
        job_id: DownloadJobId,
        chapter_id: ChapterId,
        rel_path: &str,
        size_bytes: u64,
        page_count: u32,
    ) -> DomainResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;
        let deleted = sqlx::query("DELETE FROM download_jobs WHERE id = ?")
            .bind(job_id.get())
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_err)?;
        if deleted.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!(
                "download job {job_id} was cancelled"
            )));
        }

        sqlx::query(
            "UPDATE chapters
             SET is_downloaded = 1, archive_rel_path = ?, archive_size_bytes = ?, page_count = ?
             WHERE id = ?",
        )
        .bind(rel_path)
        .bind(size_bytes as i64)
        .bind(i64::from(page_count))
        .bind(chapter_id.get())
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        tx.commit().await.map_err(map_sqlx_err)?;
        Ok(())
    }

    /// Records a failed attempt. The job is queued again until it used `MAX_DOWNLOAD_ATTEMPTS`.
    /// Returns the new state, or `None` when the job was cancelled meanwhile.
    pub async fn fail_download_job(
        &self,
        job_id: DownloadJobId,
        err_msg: &str,
    ) -> DomainResult<Option<DownloadState>> {
        let state: Option<String> = sqlx::query_scalar(
            "UPDATE download_jobs
             SET state = CASE WHEN retry_count + 1 < ? THEN 'queued' ELSE 'failed' END,
                 retry_count = retry_count + 1, last_error = ?, updated_at = ?
             WHERE id = ?
             RETURNING state",
        )
        .bind(MAX_DOWNLOAD_ATTEMPTS)
        .bind(err_msg)
        .bind(unix_now())
        .bind(job_id.get())
        .fetch_optional(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(state.as_deref().map(DownloadState::from_db))
    }

    pub async fn retry_download_job(&self, job_id: DownloadJobId) -> DomainResult<()> {
        let now = unix_now();
        let res = sqlx::query(
            "UPDATE download_jobs
             SET state = 'queued', pages_done = 0, retry_count = 0, last_error = NULL, updated_at = ?
             WHERE id = ? AND state = 'failed'",
        )
        .bind(now)
        .bind(job_id.get())
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!(
                "no failed download job {job_id}"
            )));
        }
        Ok(())
    }

    pub async fn delete_download_job(&self, job_id: DownloadJobId) -> DomainResult<()> {
        let res = sqlx::query("DELETE FROM download_jobs WHERE id = ?")
            .bind(job_id.get())
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!(
                "download job {job_id} not found"
            )));
        }
        Ok(())
    }

    pub async fn clear_download_queue(&self) -> DomainResult<u64> {
        let res = sqlx::query("DELETE FROM download_jobs WHERE state IN ('queued', 'failed')")
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(res.rows_affected())
    }

    pub async fn reorder_download_job(
        &self,
        job_id: DownloadJobId,
        new_priority: i64,
    ) -> DomainResult<DownloadJob> {
        let now = unix_now();
        let res = sqlx::query("UPDATE download_jobs SET priority = ?, updated_at = ? WHERE id = ?")
            .bind(new_priority)
            .bind(now)
            .bind(job_id.get())
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!(
                "download job {job_id} not found"
            )));
        }
        let full = sqlx::query(
            "SELECT dj.*, c.manga_id, c.title AS chapter_title, m.title AS manga_title
             FROM download_jobs dj
             JOIN chapters c ON c.id = dj.chapter_id
             JOIN mangas m ON m.id = c.manga_id
             WHERE dj.id = ?",
        )
        .bind(job_id.get())
        .fetch_one(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(decode_download_job_row(&full))
    }

    // -------------------------------------------------------------------------
    // Backup Helpers & External Tracker Persistence
    // -------------------------------------------------------------------------

    pub async fn list_all_stored_sources(
        &self,
    ) -> DomainResult<Vec<(SourceSlug, SourceNumericId, String)>> {
        let rows = sqlx::query("SELECT slug, numeric_id, name FROM sources ORDER BY slug ASC")
            .fetch_all(&self.reader)
            .await
            .map_err(map_sqlx_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            if let Ok(slug) = SourceSlug::parse(r.get::<String, _>("slug")) {
                out.push((slug, SourceNumericId(r.get("numeric_id")), r.get("name")));
            }
        }
        Ok(out)
    }

    pub async fn upsert_tracker_account(
        &self,
        tracker_id: &str,
        username: Option<&str>,
        access_token: &str,
    ) -> DomainResult<()> {
        self.upsert_tracker_oauth_tokens(&UpsertTrackerToken {
            tracker_id,
            username,
            access_token,
            refresh_token: None,
            expires_at: None,
            client_id: None,
            client_secret: None,
        })
        .await
    }

    pub async fn upsert_tracker_oauth_tokens(
        &self,
        params: &UpsertTrackerToken<'_>,
    ) -> DomainResult<()> {
        if params.access_token.trim().is_empty() {
            return Err(DomainError::Validation(
                "tracker access_token must not be empty".to_owned(),
            ));
        }
        let now = unix_now();
        sqlx::query(
            "INSERT INTO tracker_accounts (
                tracker_id, username, access_token, refresh_token, expires_at,
                client_id, client_secret, updated_at
             )
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(tracker_id) DO UPDATE SET
                username = COALESCE(excluded.username, tracker_accounts.username),
                access_token = excluded.access_token,
                refresh_token = COALESCE(excluded.refresh_token, tracker_accounts.refresh_token),
                expires_at = COALESCE(excluded.expires_at, tracker_accounts.expires_at),
                client_id = COALESCE(excluded.client_id, tracker_accounts.client_id),
                client_secret = COALESCE(excluded.client_secret, tracker_accounts.client_secret),
                updated_at = excluded.updated_at",
        )
        .bind(params.tracker_id)
        .bind(params.username)
        .bind(params.access_token.trim())
        .bind(params.refresh_token)
        .bind(params.expires_at)
        .bind(params.client_id)
        .bind(params.client_secret)
        .bind(now)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(())
    }

    pub async fn delete_tracker_account(&self, tracker_id: &str) -> DomainResult<()> {
        sqlx::query("DELETE FROM tracker_accounts WHERE tracker_id = ?")
            .bind(tracker_id)
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(())
    }

    pub async fn get_tracker_token_record(
        &self,
        tracker_id: &str,
    ) -> DomainResult<Option<TrackerTokenRecord>> {
        let row = sqlx::query(
            "SELECT tracker_id, username, access_token, refresh_token, expires_at,
                    client_id, client_secret, updated_at
             FROM tracker_accounts WHERE tracker_id = ?",
        )
        .bind(tracker_id)
        .fetch_optional(&self.reader)
        .await
        .map_err(map_sqlx_err)?;

        Ok(row.map(|r| TrackerTokenRecord {
            tracker_id: r.get("tracker_id"),
            username: r.get("username"),
            access_token: r.get("access_token"),
            refresh_token: r.get("refresh_token"),
            expires_at: r.get("expires_at"),
            client_id: r.get("client_id"),
            client_secret: r.get("client_secret"),
            updated_at: r.get("updated_at"),
        }))
    }

    // -------------------------------------------------------------------------
    // Entity Key-Value Metadata & Global Settings (Compat / WebUI Preferences)
    // -------------------------------------------------------------------------

    pub async fn list_entity_meta(
        &self,
        entity_kind: &str,
        entity_id: i64,
    ) -> DomainResult<Vec<(String, String)>> {
        let rows = sqlx::query(
            "SELECT key, value FROM entity_meta
             WHERE entity_kind = ? AND entity_id = ?
             ORDER BY key ASC",
        )
        .bind(entity_kind)
        .bind(entity_id)
        .fetch_all(&self.reader)
        .await
        .map_err(map_sqlx_err)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get("key"), r.get("value")))
            .collect())
    }

    pub async fn set_entity_meta(
        &self,
        entity_kind: &str,
        entity_id: i64,
        key: &str,
        value: &str,
    ) -> DomainResult<()> {
        sqlx::query(
            "INSERT INTO entity_meta (entity_kind, entity_id, key, value)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(entity_kind, entity_id, key) DO UPDATE SET value = excluded.value",
        )
        .bind(entity_kind)
        .bind(entity_id)
        .bind(key)
        .bind(value)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(())
    }

    pub async fn delete_entity_meta(
        &self,
        entity_kind: &str,
        entity_id: i64,
        key: &str,
    ) -> DomainResult<()> {
        sqlx::query("DELETE FROM entity_meta WHERE entity_kind = ? AND entity_id = ? AND key = ?")
            .bind(entity_kind)
            .bind(entity_id)
            .bind(key)
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(())
    }

    pub async fn get_setting_json(&self, key: &str) -> DomainResult<Option<serde_json::Value>> {
        let row = sqlx::query("SELECT value_json FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.reader)
            .await
            .map_err(map_sqlx_err)?;
        let Some(r) = row else {
            return Ok(None);
        };
        let raw: String = r.get("value_json");
        let parsed = serde_json::from_str(&raw)
            .map_err(|e| DomainError::Storage(format!("corrupt settings JSON: {e}")))?;
        Ok(Some(parsed))
    }

    pub async fn put_setting_json(&self, key: &str, val: &serde_json::Value) -> DomainResult<()> {
        let encoded = serde_json::to_string(val)
            .map_err(|e| DomainError::Validation(format!("invalid settings JSON: {e}")))?;
        let now = unix_now();
        sqlx::query(
            "INSERT INTO settings (key, value_json, updated_at)
             VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        )
        .bind(key)
        .bind(encoded)
        .bind(now)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Persistent Authentication Sessions (SHA-256 Hashed Tokens)
    // -------------------------------------------------------------------------

    /// Persists a SHA-256 session token hash bound to `cred_fingerprint`, purging expired or
    /// credential-rotated rows and capping total active sessions at `MAX_PERSISTED_AUTH_SESSIONS`.
    pub async fn store_auth_session(
        &self,
        token_hash_hex: &str,
        cred_fingerprint_hex: &str,
        expires_at: u64,
    ) -> DomainResult<()> {
        let now = unix_now();
        let exp_i64 = i64::try_from(expires_at).unwrap_or(i64::MAX);
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;

        sqlx::query("DELETE FROM auth_sessions WHERE expires_at <= ? OR cred_fingerprint != ?")
            .bind(now)
            .bind(cred_fingerprint_hex)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_err)?;

        sqlx::query(
            "INSERT INTO auth_sessions (token_hash, cred_fingerprint, expires_at, created_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(token_hash) DO UPDATE SET
                cred_fingerprint = excluded.cred_fingerprint,
                expires_at = excluded.expires_at",
        )
        .bind(token_hash_hex)
        .bind(cred_fingerprint_hex)
        .bind(exp_i64)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        sqlx::query(
            "DELETE FROM auth_sessions
             WHERE token_hash IN (
                 SELECT token_hash FROM auth_sessions
                 ORDER BY expires_at DESC
                 LIMIT -1 OFFSET ?
             )",
        )
        .bind(MAX_PERSISTED_AUTH_SESSIONS)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        tx.commit().await.map_err(map_sqlx_err)?;
        Ok(())
    }

    pub async fn verify_auth_session(
        &self,
        token_hash_hex: &str,
        cred_fingerprint_hex: &str,
    ) -> DomainResult<Option<u64>> {
        let now = unix_now();
        let exp: Option<i64> = sqlx::query_scalar(
            "SELECT expires_at FROM auth_sessions
             WHERE token_hash = ? AND cred_fingerprint = ? AND expires_at > ?",
        )
        .bind(token_hash_hex)
        .bind(cred_fingerprint_hex)
        .bind(now)
        .fetch_optional(&self.reader)
        .await
        .map_err(map_sqlx_err)?;
        Ok(exp.and_then(|v| u64::try_from(v).ok()))
    }

    /// Monotonically extends `expires_at` for an active, matching session without resurrecting expired rows.
    pub async fn renew_auth_session(
        &self,
        token_hash_hex: &str,
        cred_fingerprint_hex: &str,
        new_expires_at: u64,
    ) -> DomainResult<bool> {
        let now = unix_now();
        let exp_i64 = i64::try_from(new_expires_at).unwrap_or(i64::MAX);
        let res = sqlx::query(
            "UPDATE auth_sessions
             SET expires_at = ?
             WHERE token_hash = ? AND cred_fingerprint = ? AND expires_at > ? AND expires_at < ?",
        )
        .bind(exp_i64)
        .bind(token_hash_hex)
        .bind(cred_fingerprint_hex)
        .bind(now)
        .bind(exp_i64)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn delete_auth_session(&self, token_hash_hex: &str) -> DomainResult<()> {
        sqlx::query("DELETE FROM auth_sessions WHERE token_hash = ?")
            .bind(token_hash_hex)
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(())
    }

    /// Revokes every persisted session token across all devices and returns the deleted row count.
    pub async fn delete_all_auth_sessions(&self) -> DomainResult<u64> {
        let res = sqlx::query("DELETE FROM auth_sessions")
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(res.rows_affected())
    }

    /// Purges expired session token hashes from `auth_sessions`.
    pub async fn prune_expired_auth_sessions(&self) -> DomainResult<u64> {
        let now = unix_now();
        let res = sqlx::query("DELETE FROM auth_sessions WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(res.rows_affected())
    }

    /// Monotonically applies remote tracker state pulled from an external provider.
    pub async fn apply_pulled_track_state(
        &self,
        track_row_id: i64,
        remote_chapter: f64,
        remote_status: i32,
        remote_score: f64,
        remote_total_chapters: i32,
    ) -> DomainResult<MangaTrack> {
        sqlx::query(
            "UPDATE manga_tracks
             SET last_chapter_read = MAX(last_chapter_read, ?),
                 status = CASE WHEN ? > 0 THEN ? ELSE status END,
                 score = CASE WHEN ? > 0.0 THEN ? ELSE score END,
                 total_chapters = CASE WHEN ? > 0 THEN ? ELSE total_chapters END,
                 sync_pending = CASE WHEN last_chapter_read > ? THEN 1 ELSE 0 END
             WHERE id = ?",
        )
        .bind(remote_chapter)
        .bind(i64::from(remote_status))
        .bind(i64::from(remote_status))
        .bind(remote_score)
        .bind(remote_score)
        .bind(i64::from(remote_total_chapters))
        .bind(i64::from(remote_total_chapters))
        .bind(remote_chapter)
        .bind(track_row_id)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;

        let row = sqlx::query("SELECT * FROM manga_tracks WHERE id = ?")
            .bind(track_row_id)
            .fetch_optional(&self.writer)
            .await
            .map_err(map_sqlx_err)?
            .ok_or_else(|| {
                DomainError::NotFound(format!("manga_tracks row {track_row_id} not found"))
            })?;
        Ok(decode_manga_track_row(&row))
    }

    /// Marks all unread chapters of `manga_id` with `0 < chapter_number <= max_chapter_number` as read.
    pub async fn mark_chapters_read_up_to_number(
        &self,
        manga_id: MangaId,
        max_chapter_number: f64,
    ) -> DomainResult<u64> {
        if max_chapter_number <= 0.0 {
            return Ok(0);
        }
        let now = unix_now();
        let res = sqlx::query(
            "UPDATE chapters
             SET is_read = 1, last_read_at = COALESCE(last_read_at, ?)
             WHERE manga_id = ? AND is_read = 0
               AND chapter_number IS NOT NULL AND chapter_number > 0.0 AND chapter_number <= ?",
        )
        .bind(now)
        .bind(manga_id.get())
        .bind(max_chapter_number)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(res.rows_affected())
    }

    pub async fn list_downloaded_chapter_refs(
        &self,
    ) -> DomainResult<Vec<(ChapterId, Option<String>)>> {
        let rows = sqlx::query(
            "SELECT id, archive_rel_path FROM chapters WHERE is_downloaded != 0 ORDER BY id ASC",
        )
        .fetch_all(&self.reader)
        .await
        .map_err(map_sqlx_err)?;
        Ok(rows
            .into_iter()
            .map(|r| (ChapterId(r.get("id")), r.get("archive_rel_path")))
            .collect())
    }

    pub async fn list_all_referenced_archive_paths(
        &self,
    ) -> DomainResult<std::collections::HashSet<String>> {
        let rows = sqlx::query(
            "SELECT archive_rel_path FROM chapters
             WHERE archive_rel_path IS NOT NULL AND archive_rel_path != ''",
        )
        .fetch_all(&self.reader)
        .await
        .map_err(map_sqlx_err)?;
        Ok(rows
            .into_iter()
            .map(|r| r.get::<String, _>("archive_rel_path"))
            .collect())
    }

    pub async fn list_custom_cover_refs(&self) -> DomainResult<Vec<(MangaId, String)>> {
        let rows = sqlx::query(
            "SELECT id, custom_cover_path FROM mangas
             WHERE custom_cover_path IS NOT NULL AND custom_cover_path != ''
             ORDER BY id ASC",
        )
        .fetch_all(&self.reader)
        .await
        .map_err(map_sqlx_err)?;
        Ok(rows
            .into_iter()
            .map(|r| (MangaId(r.get("id")), r.get("custom_cover_path")))
            .collect())
    }

    pub async fn has_active_download_workers(&self) -> DomainResult<bool> {
        let active: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM download_jobs WHERE state IN ('downloading', 'packaging'))",
        )
        .fetch_one(&self.reader)
        .await
        .map_err(map_sqlx_err)?;
        Ok(active != 0)
    }

    /// Counts (and optionally repairs) any `mangas` rows whose materialized chapter rollup columns
    /// disagree with live `chapters` aggregates.
    pub async fn count_and_repair_drifted_manga_rollups(&self, repair: bool) -> DomainResult<u64> {
        const DRIFT_WHERE_SQL: &str = "
            mangas.chapter_count != (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id)
            OR mangas.unread_count != (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id AND c.is_read = 0)
            OR mangas.downloaded_count != (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id AND c.is_downloaded != 0)
            OR mangas.last_read_at != (SELECT COALESCE(MAX(c.last_read_at), 0) FROM chapters c WHERE c.manga_id = mangas.id)
            OR mangas.latest_upload_at != (SELECT COALESCE(MAX(COALESCE(c.uploaded_at, c.fetched_at)), 0) FROM chapters c WHERE c.manga_id = mangas.id)";

        if !repair {
            let count_sql = format!("SELECT COUNT(*) FROM mangas WHERE {DRIFT_WHERE_SQL}");
            let drifted: i64 = sqlx::query_scalar(AssertSqlSafe(count_sql))
                .fetch_one(&self.reader)
                .await
                .map_err(map_sqlx_err)?;
            return Ok(u64::try_from(drifted).unwrap_or(0));
        }

        let update_sql = format!(
            "UPDATE mangas
             SET chapter_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id),
                 unread_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id AND c.is_read = 0),
                 downloaded_count = (SELECT COUNT(*) FROM chapters c WHERE c.manga_id = mangas.id AND c.is_downloaded != 0),
                 last_read_at = (SELECT COALESCE(MAX(c.last_read_at), 0) FROM chapters c WHERE c.manga_id = mangas.id),
                 latest_upload_at = (SELECT COALESCE(MAX(COALESCE(c.uploaded_at, c.fetched_at)), 0) FROM chapters c WHERE c.manga_id = mangas.id)
             WHERE {DRIFT_WHERE_SQL}"
        );
        let res = sqlx::query(AssertSqlSafe(update_sql))
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        Ok(res.rows_affected())
    }

    pub async fn upsert_manga_track(
        &self,
        manga_id: MangaId,
        input: &UpsertMangaTrack,
        mark_pending: bool,
    ) -> DomainResult<MangaTrack> {
        let mut tx = self.begin_write().await?;
        let out = tx.upsert_manga_track(manga_id, input, mark_pending).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn list_manga_tracks(&self, manga_id: MangaId) -> DomainResult<Vec<MangaTrack>> {
        let rows =
            sqlx::query("SELECT * FROM manga_tracks WHERE manga_id = ? ORDER BY tracker_id ASC")
                .bind(manga_id.get())
                .fetch_all(&self.reader)
                .await
                .map_err(map_sqlx_err)?;
        Ok(rows.iter().map(decode_manga_track_row).collect())
    }

    /// Batch-loads tracker bindings for multiple mangas in bounded `IN (...)` chunks,
    /// preserving `tracker_id ASC` order per manga.
    pub async fn list_tracks_for_mangas(
        &self,
        manga_ids: &[MangaId],
    ) -> DomainResult<HashMap<MangaId, Vec<MangaTrack>>> {
        if manga_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut grouped: HashMap<MangaId, Vec<MangaTrack>> =
            HashMap::with_capacity(manga_ids.len());
        for chunk in manga_ids.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT * FROM manga_tracks WHERE manga_id IN ({placeholders}) \
                 ORDER BY manga_id ASC, tracker_id ASC"
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for &mid in chunk {
                q = q.bind(mid.get());
            }
            let rows = q.fetch_all(&self.reader).await.map_err(map_sqlx_err)?;
            for row in &rows {
                let track = decode_manga_track_row(row);
                grouped.entry(track.manga_id).or_default().push(track);
            }
        }
        Ok(grouped)
    }

    pub async fn delete_manga_track(
        &self,
        manga_id: MangaId,
        tracker_id: &str,
    ) -> DomainResult<()> {
        let res = sqlx::query("DELETE FROM manga_tracks WHERE manga_id = ? AND tracker_id = ?")
            .bind(manga_id.get())
            .bind(tracker_id)
            .execute(&self.writer)
            .await
            .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!(
                "tracker binding '{tracker_id}' not found on manga {manga_id}"
            )));
        }
        Ok(())
    }

    /// Advances `last_chapter_read` monotonically and marks `sync_pending = 1` whenever a higher chapter is read.
    pub async fn advance_tracks_for_manga(
        &self,
        manga_id: MangaId,
        chapter_number: f64,
    ) -> DomainResult<u64> {
        self.advance_tracks_for_mangas(&[(manga_id, chapter_number)])
            .await
    }

    /// Advances tracker progress across multiple `(manga_id, max_chapter_number)` pairs in a single write transaction.
    pub async fn advance_tracks_for_mangas(
        &self,
        progress: &[(MangaId, f64)],
    ) -> DomainResult<u64> {
        if !progress.iter().any(|&(_, num)| num > 0.0) {
            return Ok(0);
        }
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;
        let mut total_affected = 0_u64;
        for &(manga_id, chapter_number) in progress {
            if chapter_number <= 0.0 {
                continue;
            }
            let res = sqlx::query(
                "UPDATE manga_tracks
                 SET last_chapter_read = ?, sync_pending = 1
                 WHERE manga_id = ? AND last_chapter_read < ?",
            )
            .bind(chapter_number)
            .bind(manga_id.get())
            .bind(chapter_number)
            .execute(&mut *tx)
            .await
            .map_err(map_sqlx_err)?;
            total_affected = total_affected.saturating_add(res.rows_affected());
        }
        tx.commit().await.map_err(map_sqlx_err)?;
        Ok(total_affected)
    }

    pub async fn list_pending_tracks(&self) -> DomainResult<Vec<MangaTrack>> {
        let rows = sqlx::query("SELECT * FROM manga_tracks WHERE sync_pending = 1")
            .fetch_all(&self.reader)
            .await
            .map_err(map_sqlx_err)?;
        Ok(rows.iter().map(decode_manga_track_row).collect())
    }

    /// Records what was pushed. Stays pending if the user changed the track during the push.
    pub async fn complete_track_sync(
        &self,
        before: &MangaTrack,
        pushed_chapter: f64,
    ) -> DomainResult<()> {
        sqlx::query(
            "UPDATE manga_tracks
             SET last_chapter_read = MAX(last_chapter_read, ?),
                 sync_pending = (last_chapter_read > ? OR status != ? OR score != ? OR remote_id != ?)
             WHERE id = ?",
        )
        .bind(pushed_chapter)
        .bind(pushed_chapter)
        .bind(i64::from(before.status))
        .bind(before.score)
        .bind(&before.remote_id)
        .bind(before.id)
        .execute(&self.writer)
        .await
        .map_err(map_sqlx_err)?;
        Ok(())
    }
}

/// All-or-nothing group of writes; dropping it without [`WriteTx::commit`] rolls everything back.
pub struct WriteTx(Transaction<'static, Sqlite>);

impl WriteTx {
    pub async fn commit(self) -> DomainResult<()> {
        self.0.commit().await.map_err(map_sqlx_err)
    }

    pub async fn upsert_manga(
        &mut self,
        source: &SourceDescriptor,
        details: &MangaDetails,
        add_to_library: bool,
    ) -> DomainResult<Manga> {
        let now = unix_now();
        let genres_json =
            serde_json::to_string(&details.genres).unwrap_or_else(|_| "[]".to_owned());
        let in_lib_flag = i64::from(add_to_library);
        let in_lib_at = if add_to_library { Some(now) } else { None };

        let was_in_library = sqlx::query(
            "SELECT 1 FROM mangas WHERE source_numeric_id = ? AND source_key = ? AND in_library = 1",
        )
        .bind(source.numeric_id.get())
        .bind(&details.source_key)
        .fetch_optional(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?
        .is_some();

        let raw_id: i64 = sqlx::query_scalar(
            "INSERT INTO mangas (
                source_slug, source_numeric_id, source_key, title, author, artist,
                description, genres_json, status, cover_url, in_library, in_library_at,
                details_initialized, updated_at
             )
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?)
             ON CONFLICT(source_numeric_id, source_key) DO UPDATE SET
                source_slug = excluded.source_slug,
                title = excluded.title,
                author = COALESCE(excluded.author, mangas.author),
                artist = COALESCE(excluded.artist, mangas.artist),
                description = COALESCE(excluded.description, mangas.description),
                genres_json = CASE WHEN excluded.genres_json != '[]' THEN excluded.genres_json ELSE mangas.genres_json END,
                status = CASE WHEN excluded.status != 0 THEN excluded.status ELSE mangas.status END,
                cover_url = COALESCE(excluded.cover_url, mangas.cover_url),
                in_library = CASE WHEN excluded.in_library = 1 THEN 1 ELSE mangas.in_library END,
                in_library_at = COALESCE(mangas.in_library_at, excluded.in_library_at),
                details_initialized = 1,
                updated_at = excluded.updated_at
             RETURNING id",
        )
        .bind(source.slug.as_str())
        .bind(source.numeric_id.get())
        .bind(&details.source_key)
        .bind(&details.title)
        .bind(&details.author)
        .bind(&details.artist)
        .bind(&details.description)
        .bind(&genres_json)
        .bind(details.status as i64)
        .bind(&details.cover_url)
        .bind(in_lib_flag)
        .bind(in_lib_at)
        .bind(now)
        .fetch_one(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?;

        let id = MangaId(raw_id);

        // Assign default categories when newly added to library and uncategorized.
        if add_to_library && !was_in_library {
            sqlx::query(
                "INSERT OR IGNORE INTO manga_categories (manga_id, category_id)
                 SELECT ?, id FROM categories WHERE is_default = 1
                 AND NOT EXISTS (SELECT 1 FROM manga_categories WHERE manga_id = ?)",
            )
            .bind(id.get())
            .bind(id.get())
            .execute(&mut *self.0)
            .await
            .map_err(map_sqlx_err)?;
        }

        load_manga(&mut self.0, id).await
    }

    pub async fn patch_manga(&mut self, id: MangaId, patch: &MangaPatch) -> DomainResult<Manga> {
        let existing = sqlx::query(
            "SELECT in_library, in_library_at, update_strategy, reader_flags, chapter_flags, scanlator_filter
             FROM mangas WHERE id = ?",
        )
        .bind(id.get())
        .fetch_optional(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?
        .ok_or_else(|| DomainError::NotFound(format!("manga {id} not found")))?;

        let existing_in_lib = existing.get::<i64, _>("in_library") != 0;
        let existing_in_lib_at: Option<i64> = existing.get("in_library_at");
        let now = unix_now();
        let in_lib = patch.in_library.unwrap_or(existing_in_lib);
        let in_lib_at = match (existing_in_lib, in_lib) {
            (false, true) => Some(now),
            (_, false) => None,
            (true, true) => existing_in_lib_at.or(Some(now)),
        };
        let strategy = patch
            .update_strategy
            .unwrap_or_else(|| UpdateStrategy::from_i64(existing.get("update_strategy")));
        let r_flags = patch
            .reader_flags
            .unwrap_or_else(|| existing.get("reader_flags"));
        let c_flags = patch
            .chapter_flags
            .unwrap_or_else(|| existing.get("chapter_flags"));
        let scan_filter = match patch.scanlator_filter.as_deref() {
            Some(s) if s.trim().is_empty() => None,
            Some(s) => Some(s.trim().to_owned()),
            None => existing.get("scanlator_filter"),
        };

        sqlx::query(
            "UPDATE mangas
             SET in_library = ?, in_library_at = ?, update_strategy = ?, reader_flags = ?,
                 chapter_flags = ?, scanlator_filter = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(i64::from(in_lib))
        .bind(in_lib_at)
        .bind(strategy as i64)
        .bind(r_flags)
        .bind(c_flags)
        .bind(scan_filter)
        .bind(now)
        .bind(id.get())
        .execute(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?;

        load_manga(&mut self.0, id).await
    }

    /// Updates optional backup flags (`update_strategy`, `reader_flags`, `chapter_flags`) in place without reloading rollups.
    pub async fn update_manga_flags(
        &mut self,
        id: MangaId,
        update_strategy: Option<UpdateStrategy>,
        reader_flags: Option<i64>,
        chapter_flags: Option<i64>,
    ) -> DomainResult<()> {
        let res = sqlx::query(
            "UPDATE mangas
             SET update_strategy = COALESCE(?, update_strategy),
                 reader_flags = COALESCE(?, reader_flags),
                 chapter_flags = COALESCE(?, chapter_flags),
                 updated_at = ?
             WHERE id = ?",
        )
        .bind(update_strategy.map(|u| u as i64))
        .bind(reader_flags)
        .bind(chapter_flags)
        .bind(unix_now())
        .bind(id.get())
        .execute(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?;
        if res.rows_affected() == 0 {
            return Err(DomainError::NotFound(format!("manga {id} not found")));
        }
        Ok(())
    }

    pub async fn create_category(&mut self, input: &CreateCategory) -> DomainResult<Category> {
        let trimmed = input.name.trim();
        if trimmed.is_empty() {
            return Err(DomainError::Validation(
                "category name must not be empty".to_owned(),
            ));
        }

        let max_row = sqlx::query("SELECT COALESCE(MAX(sort_order), 0) AS max_ord FROM categories")
            .fetch_one(&mut *self.0)
            .await
            .map_err(map_sqlx_err)?;
        let next_order = max_row.get::<i64, _>("max_ord") + 1;

        let res = sqlx::query(
            "INSERT INTO categories (name, sort_order, is_default, include_update, auto_download)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(trimmed)
        .bind(next_order)
        .bind(i64::from(input.is_default))
        .bind(i64::from(input.include_update))
        .bind(i64::from(input.auto_download))
        .execute(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?;

        let id = CategoryId(res.last_insert_rowid());
        load_category(&mut self.0, id).await
    }

    pub async fn patch_category(
        &mut self,
        id: CategoryId,
        patch: &CategoryPatch,
    ) -> DomainResult<Category> {
        let current = load_category(&mut self.0, id).await?;
        let name = match patch.name.as_deref() {
            Some(raw) => {
                let t = raw.trim();
                if t.is_empty() {
                    return Err(DomainError::Validation(
                        "category name must not be empty".to_owned(),
                    ));
                }
                t.to_owned()
            }
            None => current.name,
        };

        sqlx::query(
            "UPDATE categories
             SET name = ?, sort_order = ?, is_default = ?, include_update = ?, auto_download = ?
             WHERE id = ?",
        )
        .bind(name)
        .bind(patch.sort_order.unwrap_or(current.sort_order))
        .bind(i64::from(patch.is_default.unwrap_or(current.is_default)))
        .bind(i64::from(
            patch.include_update.unwrap_or(current.include_update),
        ))
        .bind(i64::from(
            patch.auto_download.unwrap_or(current.auto_download),
        ))
        .bind(id.get())
        .execute(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?;

        load_category(&mut self.0, id).await
    }

    pub async fn set_manga_categories(
        &mut self,
        manga_id: MangaId,
        category_ids: &[CategoryId],
    ) -> DomainResult<()> {
        ensure_manga_exists_conn(&mut self.0, manga_id).await?;
        sqlx::query("DELETE FROM manga_categories WHERE manga_id = ?")
            .bind(manga_id.get())
            .execute(&mut *self.0)
            .await
            .map_err(map_sqlx_err)?;

        for cid in category_ids {
            sqlx::query(
                "INSERT OR IGNORE INTO manga_categories (manga_id, category_id) VALUES (?, ?)",
            )
            .bind(manga_id.get())
            .bind(cid.get())
            .execute(&mut *self.0)
            .await
            .map_err(map_sqlx_err)?;
        }
        Ok(())
    }

    /// Resolves a numeric source ID to its installed slug, or creates a disabled placeholder row
    /// (`unmapped.<numeric_id>`) so restored `.tachibk` mangas never fail foreign-key constraints.
    pub async fn resolve_or_create_backup_source(
        &mut self,
        numeric_id: SourceNumericId,
        fallback_name: &str,
    ) -> DomainResult<(SourceSlug, bool)> {
        let existing = sqlx::query("SELECT slug, enabled FROM sources WHERE numeric_id = ?")
            .bind(numeric_id.get())
            .fetch_optional(&mut *self.0)
            .await
            .map_err(map_sqlx_err)?;

        if let Some(r) = existing {
            let slug = SourceSlug::parse(r.get::<String, _>("slug"))?;
            let is_mapped =
                r.get::<i64, _>("enabled") != 0 && !slug.as_str().starts_with("unmapped.");
            return Ok((slug, is_mapped));
        }

        let placeholder =
            SourceSlug::parse(format!("unmapped.{}", numeric_id.get().unsigned_abs()))?;
        let now = unix_now();
        let display = if fallback_name.trim().is_empty() {
            format!("Unmapped Source ({numeric_id})")
        } else {
            fallback_name.trim().to_owned()
        };

        sqlx::query(
            "INSERT INTO sources (slug, numeric_id, driver_kind, name, lang, version, enabled, installed_at)
             VALUES (?, ?, 'native', ?, 'multi', 1, 0, ?)
             ON CONFLICT(slug) DO NOTHING",
        )
        .bind(placeholder.as_str())
        .bind(numeric_id.get())
        .bind(display)
        .bind(now)
        .execute(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?;

        Ok((placeholder, false))
    }

    /// Monotonically merges a chapter from a `.tachibk` backup (OR-merging `is_read`/`is_bookmarked` and `MAX(last_page_read)`).
    pub async fn merge_backup_chapter(&mut self, ch: &BackupChapterMerge<'_>) -> DomainResult<()> {
        self.merge_backup_chapters(std::slice::from_ref(ch)).await
    }

    /// Monotonically merges multiple chapters from a `.tachibk` backup in multi-row chunks (`<= 80` rows / `960` binds).
    pub async fn merge_backup_chapters(
        &mut self,
        chapters: &[BackupChapterMerge<'_>],
    ) -> DomainResult<()> {
        if chapters.is_empty() {
            return Ok(());
        }
        let now = unix_now();
        for chunk in chapters.chunks(80) {
            let values_sql = repeat_sql("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", chunk.len());
            let sql = format!(
                "INSERT INTO chapters (
                    manga_id, source_key, title, chapter_number, source_order, scanlator,
                    uploaded_at, fetched_at, is_read, last_page_read, is_bookmarked, last_read_at
                 )
                 VALUES {values_sql}
                 ON CONFLICT(manga_id, source_key) DO UPDATE SET
                    title = CASE WHEN chapters.title = '' THEN excluded.title ELSE chapters.title END,
                    chapter_number = COALESCE(chapters.chapter_number, excluded.chapter_number),
                    scanlator = COALESCE(chapters.scanlator, excluded.scanlator),
                    uploaded_at = COALESCE(chapters.uploaded_at, excluded.uploaded_at),
                    is_read = MAX(chapters.is_read, excluded.is_read),
                    last_page_read = MAX(chapters.last_page_read, excluded.last_page_read),
                    is_bookmarked = MAX(chapters.is_bookmarked, excluded.is_bookmarked),
                    last_read_at = COALESCE(
                        MAX(chapters.last_read_at, excluded.last_read_at),
                        chapters.last_read_at, excluded.last_read_at)"
            );
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for ch in chunk {
                q = q
                    .bind(ch.manga_id.get())
                    .bind(ch.source_key)
                    .bind(ch.title)
                    .bind(ch.chapter_number)
                    .bind(ch.source_order)
                    .bind(ch.scanlator)
                    .bind(ch.uploaded_at)
                    .bind(now)
                    .bind(i64::from(ch.is_read))
                    .bind(i64::from(ch.last_page_read))
                    .bind(i64::from(ch.is_bookmarked))
                    .bind(ch.last_read_at);
            }
            q.execute(&mut *self.0).await.map_err(map_sqlx_err)?;
        }
        Ok(())
    }

    pub async fn upsert_manga_track(
        &mut self,
        manga_id: MangaId,
        input: &UpsertMangaTrack,
        mark_pending: bool,
    ) -> DomainResult<MangaTrack> {
        ensure_manga_exists_conn(&mut self.0, manga_id).await?;
        sqlx::query(
            "INSERT INTO manga_tracks (
                manga_id, tracker_id, remote_id, remote_url, title,
                last_chapter_read, total_chapters, status, score, sync_pending
             )
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(manga_id, tracker_id) DO UPDATE SET
                remote_id = excluded.remote_id,
                remote_url = COALESCE(excluded.remote_url, manga_tracks.remote_url),
                title = excluded.title,
                last_chapter_read = MAX(manga_tracks.last_chapter_read, excluded.last_chapter_read),
                total_chapters = CASE WHEN excluded.total_chapters > 0 THEN excluded.total_chapters ELSE manga_tracks.total_chapters END,
                status = CASE WHEN excluded.status > 0 THEN excluded.status ELSE manga_tracks.status END,
                score = CASE WHEN excluded.score > 0 THEN excluded.score ELSE manga_tracks.score END,
                sync_pending = MAX(manga_tracks.sync_pending, excluded.sync_pending)",
        )
        .bind(manga_id.get())
        .bind(&input.tracker_id)
        .bind(&input.remote_id)
        .bind(&input.remote_url)
        .bind(&input.title)
        .bind(input.last_chapter_read)
        .bind(i64::from(input.total_chapters))
        .bind(i64::from(input.status))
        .bind(input.score)
        .bind(i64::from(mark_pending))
        .execute(&mut *self.0)
        .await
        .map_err(map_sqlx_err)?;

        let row = sqlx::query("SELECT * FROM manga_tracks WHERE manga_id = ? AND tracker_id = ?")
            .bind(manga_id.get())
            .bind(&input.tracker_id)
            .fetch_one(&mut *self.0)
            .await
            .map_err(map_sqlx_err)?;
        Ok(decode_manga_track_row(&row))
    }
}

async fn ensure_manga_exists_conn(conn: &mut SqliteConnection, id: MangaId) -> DomainResult<()> {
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

fn repeat_sql(token: &str, count: usize) -> String {
    std::iter::repeat_n(token, count)
        .collect::<Vec<_>>()
        .join(", ")
}

fn sql_placeholders(count: usize) -> String {
    repeat_sql("?", count)
}

async fn load_manga(conn: &mut SqliteConnection, id: MangaId) -> DomainResult<Manga> {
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

async fn load_category(conn: &mut SqliteConnection, id: CategoryId) -> DomainResult<Category> {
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

fn decode_manga_row(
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

fn decode_chapter_row(row: &sqlx::sqlite::SqliteRow) -> DomainResult<Chapter> {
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

fn decode_category_row(row: &sqlx::sqlite::SqliteRow) -> Category {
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

fn decode_download_job_row(row: &sqlx::sqlite::SqliteRow) -> DownloadJob {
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

fn decode_manga_track_row(row: &sqlx::sqlite::SqliteRow) -> MangaTrack {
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

struct MangaCursorAnchor {
    id: i64,
    title: String,
    metric: Option<i64>,
}

const fn numeric_sort_metric_sql(sort_field: MangaSortField) -> Option<&'static str> {
    match sort_field {
        MangaSortField::Title => None,
        MangaSortField::UnreadCount => Some("m.unread_count"),
        MangaSortField::LastRead => Some("m.last_read_at"),
        MangaSortField::LatestUpload => Some("m.latest_upload_at"),
        MangaSortField::DateAdded => Some("COALESCE(m.in_library_at, 0)"),
    }
}

/// Sanitizes arbitrary user search input into safe FTS5 prefix tokens (`"one"* "punch"*`).
fn build_safe_fts_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .take(12)
        .map(|tok| format!("\"{tok}\"*"))
        .collect();

    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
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

fn map_sqlx_err(err: sqlx::Error) -> DomainError {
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
    use tachirust_domain::{ContentRating, DriverKind};

    #[tokio::test]
    async fn split_wal_storage_preserves_progress_and_supports_fts_and_crash_recovery() {
        let tmp = tempfile::tempdir();
        assert!(tmp.is_ok());
        let Ok(dir) = tmp else { return };

        let db_res = SqliteStorage::open(&dir.path().join("test.sqlite"), 4).await;
        assert!(db_res.is_ok());
        let Ok(db) = db_res else { return };

        let Ok(slug) = SourceSlug::parse("local") else {
            return;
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

        // Create default category
        let cat = db
            .create_category(&CreateCategory {
                name: "Favorites".to_owned(),
                is_default: true,
                include_update: true,
                auto_download: false,
            })
            .await;
        assert!(cat.is_ok());

        // Upsert manga into library -> should auto-bind default category and populate FTS5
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
        let Ok(manga) = manga_res else { return };
        assert_eq!(manga.category_ids.len(), 1);

        // FTS5 search with punctuation/operators must not error and must match
        let found = db
            .list_mangas(&MangaFilter {
                in_library: Some(true),
                query: Some("Ferris: \"Concurrency\" * -".to_owned()),
                ..MangaFilter::default()
            })
            .await;
        assert_eq!(found.map(|v| v.len()).ok(), Some(1));

        // Sync chapters, mark progress, then re-sync chapters and verify progress is preserved!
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
        let Ok(chapters) = chapters_res else { return };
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

        // Re-sync with updated title -> read & bookmark progress MUST survive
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

        // Enqueue, claim, simulate crash, and recover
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
    async fn dropped_write_transaction_leaves_nothing_behind() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        let src = descriptor("en.demo")?;
        db.upsert_source(&src).await?;
        let mut tx = db.begin_write().await?;
        tx.upsert_manga(&src, &details("m"), true).await?;
        drop(tx);
        assert_eq!(db.count_library_mangas().await?, 0);
        // The writer connection is usable again.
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

        // With max_per_source = 1, claiming twice must pick 1 from en.alpha and skip the 2nd en.alpha to pick en.beta!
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

        // Include case-insensitive title ties ("Alpha" vs "alpha") and identical unread counts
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

        // Unknown cursor ID and zero limit must return Validation errors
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

        // Exceed both 90-row `sync_chapters` chunks and 500-bind `IN (...)` chunks (520 chapters).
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

        // `get_chapters_by_ids` must preserve exact caller order across >500 binds and skip unknown IDs.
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

        // m1 advances 5 -> 520; m2 stays at 10 (since 3 <= 10).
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

        // 1. Simulate a pre-0004 SQLite database populated before rollup columns/triggers existed.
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

        // 2. Opening via `SqliteStorage::open` must add rollup columns, install triggers, and backfill once.
        let db = SqliteStorage::open(&legacy_path, 2).await?;
        let m1 = db.get_manga(MangaId(1)).await?;
        assert_eq!(m1.chapter_count, 2);
        assert_eq!(m1.unread_count, 1);
        assert_eq!(m1.downloaded_count, 1);

        let m2 = db.get_manga(MangaId(2)).await?;
        assert_eq!(m2.chapter_count, 1);
        assert_eq!(m2.unread_count, 0);
        assert_eq!(m2.downloaded_count, 0);

        // Verify LastRead (m1=5000 > m2=4500) and LatestUpload (m2=4000 > m1=3000) keyset sorts & cursors.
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

        // 3. Verify INSERT / UPDATE / DELETE triggers and FTS5 integrity after mutations.
        let m1_chs = db.list_chapters(MangaId(1)).await?;
        let unread_cid = m1_chs[0].id; // c2 (source_order 2)
        let downloaded_cid = m1_chs[1].id; // c1 (source_order 1)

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

        // FTS5 lookup must remain intact after rollup counter updates.
        let fts_hits = db
            .list_mangas(&MangaFilter {
                query: Some("Legacy One".to_owned()),
                ..MangaFilter::default()
            })
            .await?;
        assert_eq!(fts_hits.len(), 1);
        assert_eq!(fts_hits[0].id, MangaId(1));

        // Direct chapter deletion decrements `chapter_count` via `chapters_rollup_ad`.
        sqlx::query("DELETE FROM chapters WHERE id = ?")
            .bind(unread_cid.get())
            .execute(&db.writer)
            .await
            .map_err(map_sqlx_err)?;
        assert_eq!(db.get_manga(MangaId(1)).await?.chapter_count, 1);

        // Second `SqliteStorage::open` on already-migrated DB must succeed idempotently.
        db.close().await;
        let db_reopened = SqliteStorage::open(&legacy_path, 2).await?;
        assert_eq!(db_reopened.get_manga(MangaId(1)).await?.chapter_count, 1);
        db_reopened.close().await;
        Ok(())
    }
}
