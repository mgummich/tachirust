use std::collections::HashMap;

use sqlx::{AssertSqlSafe, Row, SqlitePool};

use tachirust_domain::{
    Category, CategoryId, CategoryPatch, ChapterId, CreateCategory, DomainError, DomainResult,
    Manga, MangaDetails, MangaFilter, MangaId, MangaPatch, MangaSortField, MangaSummary,
    ReadingHistoryEntry, SourceDescriptor, SourceNumericId, UpdateStrategy,
};

use super::{
    SqliteStorage, WriteTx, decode_category_row, decode_manga_row, ensure_manga_exists_conn,
    load_category, load_manga, map_sqlx_err, sql_placeholders, unix_now,
};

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

impl SqliteStorage {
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

    pub(super) async fn get_manga_with_pool(
        &self,
        pool: &SqlitePool,
        id: MangaId,
    ) -> DomainResult<Manga> {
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
}

impl WriteTx {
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
}
