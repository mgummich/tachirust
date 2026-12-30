use std::collections::HashMap;

use sqlx::{AssertSqlSafe, Row};

use tachirust_domain::{
    DomainError, DomainResult, MangaId, MangaTrack, TrackerTokenRecord, UpsertMangaTrack,
};

use super::{
    MAX_PERSISTED_AUTH_SESSIONS, SqliteStorage, UpsertTrackerToken, WriteTx,
    decode_manga_track_row, ensure_manga_exists_conn, map_sqlx_err, sql_placeholders, unix_now,
};

impl SqliteStorage {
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

    /// Replaces the whole login: refresh data of an older login does not fit a new access token.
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
                refresh_token = excluded.refresh_token,
                expires_at = excluded.expires_at,
                client_id = excluded.client_id,
                client_secret = excluded.client_secret,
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

    // -------------------------------------------------------------------------
    // Manga Tracker Bindings, Outbox & Two-Way Pull Sync
    // -------------------------------------------------------------------------

    /// Monotonically applies remote tracker state pulled from an external provider.
    ///
    /// A status or score (0 = not set) the user changed here but that is not pushed yet wins over
    /// the remote one, and the track stays pending until it is pushed.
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
                 status = CASE WHEN ? > 0 AND NOT (sync_pending AND status > 0) THEN ? ELSE status END,
                 score = CASE WHEN ? > 0.0 AND NOT (sync_pending AND score > 0.0) THEN ? ELSE score END,
                 total_chapters = CASE WHEN ? > 0 THEN ? ELSE total_chapters END,
                 sync_pending = last_chapter_read > ?
                     OR (sync_pending AND ((status > 0 AND status != ?) OR (score > 0.0 AND score != ?)))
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
        .bind(i64::from(remote_status))
        .bind(remote_score)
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

impl WriteTx {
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
