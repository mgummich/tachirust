use std::collections::HashSet;

use sqlx::{AssertSqlSafe, Row};

use tachirust_domain::{ChapterId, DomainResult, MangaId};

use super::{SqliteStorage, map_sqlx_err};

impl SqliteStorage {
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

    pub async fn list_all_referenced_archive_paths(&self) -> DomainResult<HashSet<String>> {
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
}
