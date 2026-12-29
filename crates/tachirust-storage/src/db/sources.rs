use sqlx::Row;

use tachirust_domain::{
    DomainError, DomainResult, PluginRepo, SourceDescriptor, SourceNumericId, SourceSlug,
};

use super::{SqliteStorage, WriteTx, map_sqlx_err, unix_now};

impl SqliteStorage {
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
}

impl WriteTx {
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
}
