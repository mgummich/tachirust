use sqlx::{AssertSqlSafe, Row, SqlitePool};

use tachirust_domain::{
    ChapterId, DomainError, DomainResult, DownloadJob, DownloadJobId, DownloadState,
};

use super::{
    MAX_DOWNLOAD_ATTEMPTS, SqliteStorage, decode_download_job_row, map_sqlx_err, sql_placeholders,
    unix_now,
};

impl SqliteStorage {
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

    pub async fn has_active_download_workers(&self) -> DomainResult<bool> {
        let active: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM download_jobs WHERE state IN ('downloading', 'packaging'))",
        )
        .fetch_one(&self.reader)
        .await
        .map_err(map_sqlx_err)?;
        Ok(active != 0)
    }
}
