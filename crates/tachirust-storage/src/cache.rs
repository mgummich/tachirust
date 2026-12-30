use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use sha2::{Digest, Sha256};

use tachirust_domain::{DomainError, DomainResult, MediaPayload};
use tachirust_net::{compute_etag, detect_image_mime};

use crate::archive::write_bytes_atomic;

/// Content-addressed disk cache for remote manga pages and cover images with bounded quota enforcement.
pub struct DiskPageCache {
    root: PathBuf,
    max_bytes: u64,
    writes_since_sweep: AtomicU64,
}

impl DiskPageCache {
    pub async fn new(root: PathBuf, max_mib: u64) -> DomainResult<Self> {
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| DomainError::Storage(format!("failed to create page cache dir: {e}")))?;
        Ok(Self {
            root,
            max_bytes: max_mib.saturating_mul(1024 * 1024),
            writes_since_sweep: AtomicU64::new(0),
        })
    }

    #[must_use]
    fn key_path(&self, cache_key: &str) -> PathBuf {
        let digest = hex::encode(Sha256::digest(cache_key.as_bytes()));
        self.root.join(format!("{digest}.img"))
    }

    pub async fn get(&self, cache_key: &str) -> Option<MediaPayload> {
        let path = self.key_path(cache_key);
        let raw = tokio::fs::read(&path).await.ok()?;
        let mime = detect_image_mime(&raw).ok()?;
        let etag = compute_etag(&raw);
        Some(MediaPayload {
            bytes: Bytes::from(raw),
            content_type: mime.to_owned(),
            etag,
        })
    }

    pub async fn put(&self, cache_key: &str, bytes: &[u8]) -> DomainResult<()> {
        if self.max_bytes == 0 {
            return Ok(());
        }
        let _ = detect_image_mime(bytes)?;
        let final_path = self.key_path(cache_key);
        write_bytes_atomic(&final_path, bytes).await?;

        let count = self.writes_since_sweep.fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_multiple_of(32) {
            let _ = self.enforce_quota().await;
        }
        Ok(())
    }

    pub async fn enforce_quota(&self) -> DomainResult<()> {
        let _ = self.sweep_and_enforce(false).await?;
        Ok(())
    }

    /// Removes orphaned `.img.tmp.*` staging files and either clears all cached `.img` files
    /// (`clear_all_cached = true`) or evicts oldest `.img` entries down to 85% of quota.
    /// Never touches `custom_*` cover files.
    pub async fn sweep_and_enforce(
        &self,
        clear_all_cached: bool,
    ) -> DomainResult<(usize, u64, usize)> {
        let mut entries = Vec::new();
        let mut total_size = 0_u64;
        let mut staging_removed = 0_usize;
        let mut dir = tokio::fs::read_dir(&self.root)
            .await
            .map_err(|e| DomainError::Storage(format!("cache read_dir failed: {e}")))?;

        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| DomainError::Storage(format!("cache entry read failed: {e}")))?
        {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.contains(".tmp.") {
                if tokio::fs::remove_file(entry.path()).await.is_ok() {
                    staging_removed += 1;
                }
                continue;
            }
            if !name_str.ends_with(".img") {
                continue;
            }
            if let Ok(meta) = entry.metadata().await
                && meta.is_file()
            {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                total_size = total_size.saturating_add(meta.len());
                entries.push((mtime, meta.len(), entry.path()));
            }
        }

        let mut files_removed = 0_usize;
        let mut bytes_freed = 0_u64;

        if clear_all_cached {
            for (_, len, path) in entries {
                if tokio::fs::remove_file(&path).await.is_ok() {
                    files_removed += 1;
                    bytes_freed = bytes_freed.saturating_add(len);
                }
            }
            return Ok((files_removed, bytes_freed, staging_removed));
        }

        if total_size <= self.max_bytes {
            return Ok((0, 0, staging_removed));
        }

        // Evict oldest files first until below 85% of quota.
        entries.sort_by_key(|(mtime, _, _)| *mtime);
        let target = (self.max_bytes * 85) / 100;
        for (_, len, path) in entries {
            if total_size <= target {
                break;
            }
            if tokio::fs::remove_file(&path).await.is_ok() {
                total_size = total_size.saturating_sub(len);
                files_removed += 1;
                bytes_freed = bytes_freed.saturating_add(len);
            }
        }
        Ok((files_removed, bytes_freed, staging_removed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn quota_evicts_cached_files_but_keeps_custom_covers() {
        let dir = tempfile::tempdir().ok();
        assert!(dir.is_some());
        let Some(dir) = dir else {
            panic!("test setup failed: dir")
        };
        let root = dir.path().to_path_buf();
        let custom = root.join("custom_1.png");
        let cached = root.join("abc.img");
        for path in [&custom, &cached] {
            assert!(tokio::fs::write(path, vec![0_u8; 1024]).await.is_ok());
        }
        let cache = DiskPageCache::new(root, 0).await;
        assert!(cache.is_ok());
        let Ok(cache) = cache else {
            panic!("test setup failed: cache")
        };
        assert!(cache.enforce_quota().await.is_ok());
        assert!(custom.exists());
        assert!(!cached.exists());
    }

    #[tokio::test]
    async fn concurrent_puts_on_same_key_do_not_collide_on_temp_file() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("test setup failed: dir")
        };
        let Ok(cache) = DiskPageCache::new(dir.path().to_path_buf(), 16).await else {
            panic!("test setup failed: cache")
        };
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
        let (a, b, c, d) = tokio::join!(
            cache.put("cover:42", &png),
            cache.put("cover:42", &png),
            cache.put("cover:42", &png),
            cache.put("cover:42", &png),
        );
        assert!(a.is_ok() && b.is_ok() && c.is_ok() && d.is_ok());
        assert!(cache.get("cover:42").await.is_some());
    }
}
