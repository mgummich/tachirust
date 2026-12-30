use std::collections::HashMap;

use sqlx::{AssertSqlSafe, Row, SqlitePool};

use tachirust_domain::{
    Chapter, ChapterId, ChapterPatch, DomainError, DomainResult, MangaId, RemoteChapter,
};

use super::{
    BackupChapterMerge, SqliteStorage, WriteTx, decode_chapter_row, map_sqlx_err, repeat_sql,
    sql_placeholders, unix_now,
};

impl SqliteStorage {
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
        // Marking a chapter unread is not reading it, also when that resets the page to 0.
        let was_read_now = patch.is_read == Some(true)
            || patch
                .last_page_read
                .is_some_and(|page| page > 0 || patch.is_read.is_none());
        let last_read_at = if was_read_now {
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
        // Marking unread keeps the old reading time.
        let read_at = (is_read == Some(true)).then(unix_now);
        let mut tx = self.writer.begin().await.map_err(map_sqlx_err)?;
        let mut updated = 0_u64;

        for chunk in chapter_ids.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let mut q = match mode {
                Mode::Both(read, bm) => sqlx::query(AssertSqlSafe(format!(
                    "UPDATE chapters SET is_read = ?, last_read_at = COALESCE(?, last_read_at), \
                     is_bookmarked = ? WHERE id IN ({placeholders})"
                )))
                .bind(i64::from(read))
                .bind(read_at)
                .bind(i64::from(bm)),
                Mode::Read(read) => sqlx::query(AssertSqlSafe(format!(
                    "UPDATE chapters SET is_read = ?, last_read_at = COALESCE(?, last_read_at) \
                     WHERE id IN ({placeholders})"
                )))
                .bind(i64::from(read))
                .bind(read_at),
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
        let read_at = is_read.then(unix_now);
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
             SET is_read = ?, last_read_at = COALESCE(?, last_read_at)
             WHERE manga_id = ? AND source_order <= ?",
        )
        .bind(i64::from(is_read))
        .bind(read_at)
        .bind(manga_id.get())
        .bind(target.source_order)
        .execute(&mut *tx)
        .await
        .map_err(map_sqlx_err)?;

        tx.commit().await.map_err(map_sqlx_err)?;
        Ok(cids)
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
}

impl WriteTx {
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
}
