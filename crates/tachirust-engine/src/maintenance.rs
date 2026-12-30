//! Chapter `.cbz` export streaming and library/archive/cache maintenance operations.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use tracing::warn;

use tachirust_domain::{
    Chapter, ChapterId, DomainError, DomainResult, ImageRequest, MaintenanceGcOptions,
    MaintenanceGcReport, MaintenanceVerifyOptions, MaintenanceVerifyReport, Manga,
};
use tachirust_net::{detect_image_mime, extension_for_mime};
use tachirust_storage::{ComicInfo, StagedPage, count_cbz_pages, sanitize_filename};

use crate::AppEngine;

/// Upper bound on cumulative page bytes packaged into an on-demand exported `.cbz` archive (256 MiB).
const MAX_EXPORT_CBZ_BYTES: u64 = 256 * 1024 * 1024;
/// GC never removes anything changed more recently: a download or export that started after the
/// "no active workers" check may still be writing it.
const GC_GRACE_AGE: Duration = Duration::from_secs(3600);

static NEXT_EXPORT_STAGE_ID: AtomicU64 = AtomicU64::new(1);

/// Open `.cbz` file handle ready for chunked HTTP streaming; automatically removes ephemeral
/// export files on drop (including early client disconnects).
pub struct ExportedCbzStream {
    pub file_name: String,
    pub file: tokio::fs::File,
    pub size_bytes: u64,
    temp_cleanup_path: Option<PathBuf>,
}

impl ExportedCbzStream {
    #[must_use]
    pub fn persistent(file_name: String, file: tokio::fs::File, size_bytes: u64) -> Self {
        Self {
            file_name,
            file,
            size_bytes,
            temp_cleanup_path: None,
        }
    }

    pub(crate) fn ephemeral(
        file_name: String,
        file: tokio::fs::File,
        size_bytes: u64,
        cleanup_path: PathBuf,
    ) -> Self {
        Self {
            file_name,
            file,
            size_bytes,
            temp_cleanup_path: Some(cleanup_path),
        }
    }
}

impl Drop for ExportedCbzStream {
    fn drop(&mut self) {
        if let Some(ref path) = self.temp_cleanup_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn build_chapter_comic_info(
    manga: &Manga,
    chapter: &Chapter,
    page_count: u32,
) -> ComicInfo {
    ComicInfo {
        title: Some(chapter.title.clone()),
        series: Some(manga.title.clone()),
        number: chapter.chapter_number.map(|n| format!("{n}")),
        volume: chapter.volume_number.map(|v| v as i32),
        summary: manga.description.clone(),
        writer: manga.author.clone(),
        penciller: manga.artist.clone(),
        genre: (!manga.genres.is_empty()).then(|| manga.genres.join(", ")),
        page_count: Some(page_count),
        web: chapter.url.clone(),
    }
}

impl AppEngine {
    /// Streams an existing downloaded `.cbz` directly from disk, or packages any local/cached/remote
    /// chapter on demand with `ComicInfo.xml` into an ephemeral disk-backed `.cbz` stream.
    pub async fn export_chapter_cbz(
        &self,
        chapter_id: ChapterId,
    ) -> DomainResult<ExportedCbzStream> {
        if let Ok((file_name, file, size_bytes)) = self.open_downloaded_cbz(chapter_id).await {
            return Ok(ExportedCbzStream::persistent(file_name, file, size_bytes));
        }

        let chapter = self.db.get_chapter(chapter_id).await?;
        let manga = self.db.get_manga(chapter.manga_id).await?;
        let src = self.sources.get(manga.source_slug.as_str())?;
        let pages = self.page_list(&src, &manga, &chapter).await?;
        if pages.is_empty() {
            return Err(DomainError::Validation(
                "cannot export an empty chapter into CBZ".to_owned(),
            ));
        }

        let seq = NEXT_EXPORT_STAGE_ID.fetch_add(1, Ordering::Relaxed);
        let stage_dir = self
            .archive
            .staging_dir()
            .join(format!("export_stage_{}_{seq}", chapter_id.get()));
        tokio::fs::create_dir_all(&stage_dir)
            .await
            .map_err(|e| DomainError::Storage(format!("failed creating export stage dir: {e}")))?;

        let packaged = async {
            let mut staged = Vec::with_capacity(pages.len());
            let mut cumulative_bytes = 0_u64;

            for (pos, page_ref) in pages.iter().enumerate() {
                let cache_key = format!("chapter:{}:page:{}", chapter.id, page_ref.index);
                let payload = if let Some(cached) = self.page_cache.get(&cache_key).await {
                    cached
                } else {
                    let fetched = src
                        .fetch_image(&ImageRequest {
                            locator: page_ref.locator.clone(),
                            headers: page_ref.headers.clone(),
                        })
                        .await?;
                    if manga.source_slug.as_str() != "local" {
                        let _ = self.page_cache.put(&cache_key, &fetched.bytes).await;
                    }
                    fetched
                };

                let mime = detect_image_mime(&payload.bytes)?;
                cumulative_bytes = cumulative_bytes.saturating_add(payload.bytes.len() as u64);
                if cumulative_bytes > MAX_EXPORT_CBZ_BYTES {
                    return Err(DomainError::Validation(format!(
                        "exported chapter exceeds {MAX_EXPORT_CBZ_BYTES}-byte archive limit"
                    )));
                }

                let ext = extension_for_mime(mime).to_owned();
                let page_file = stage_dir.join(format!("{:04}.{ext}", pos + 1));
                tokio::fs::write(&page_file, &payload.bytes)
                    .await
                    .map_err(|e| {
                        DomainError::Storage(format!("failed writing export page: {e}"))
                    })?;

                staged.push(StagedPage {
                    index: pos as u32,
                    extension: ext,
                    path: page_file,
                });
            }

            let total = staged.len() as u32;
            if chapter.page_count != Some(total) {
                let _ = self.db.set_chapter_page_count(chapter_id, total).await;
            }
            let comic_info = build_chapter_comic_info(&manga, &chapter, total);
            self.archive
                .write_ephemeral_export_cbz(chapter_id.get(), comic_info, staged)
                .await
        }
        .await;

        let _ = tokio::fs::remove_dir_all(&stage_dir).await;
        let (tmp_cbz, size_bytes) = packaged?;

        let file = match tokio::fs::File::open(&tmp_cbz).await {
            Ok(f) => f,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp_cbz).await;
                return Err(DomainError::Storage(format!(
                    "failed opening exported CBZ file: {e}"
                )));
            }
        };

        let file_name = format!(
            "{} - {}.cbz",
            sanitize_filename(&manga.title),
            sanitize_filename(&chapter.title)
        );
        Ok(ExportedCbzStream::ephemeral(
            file_name, file, size_bytes, tmp_cbz,
        ))
    }

    /// Audits downloaded `.cbz` archives, custom cover overrides, orphaned files under `downloads/`,
    /// and materialized SQLite manga rollup columns, optionally repairing broken state in place.
    pub async fn verify_library_integrity(
        &self,
        opts: MaintenanceVerifyOptions,
    ) -> DomainResult<MaintenanceVerifyReport> {
        let downloaded_refs = self.db.list_downloaded_chapter_refs().await?;
        let checked_downloaded_chapters = downloaded_refs.len();
        // An unmounted drive looks like an empty folder; repairing then would forget every download.
        if opts.repair
            && checked_downloaded_chapters > 0
            && !has_download_entries(self.archive.downloads_dir()).await
        {
            return Err(DomainError::Conflict(format!(
                "downloads folder is empty but {checked_downloaded_chapters} chapter(s) are marked \
                 as downloaded; nothing was repaired, check that its drive is mounted"
            )));
        }
        let mut valid_downloaded_chapters = 0_usize;
        let mut missing_or_corrupt_chapters = Vec::new();

        for (cid, rel_opt) in downloaded_refs {
            let checked = match rel_opt
                .as_deref()
                .map(|rel| self.archive.resolve_download_path(rel))
            {
                Some(Ok(path)) => check_archive(path, opts.deep_verify_archives).await,
                _ => Err(DomainError::NotFound("no usable archive path".to_owned())),
            };
            let Err(err) = checked else {
                valid_downloaded_chapters += 1;
                continue;
            };
            missing_or_corrupt_chapters.push(cid);
            if !opts.repair {
                continue;
            }
            if !matches!(err, DomainError::NotFound(_) | DomainError::CorruptMedia(_)) {
                warn!(chapter_id = cid.get(), error = %err, "archive unreadable; left untouched");
                continue;
            }
            if let Some(ref rel) = rel_opt {
                let _ = self.archive.delete_download(rel).await;
            }
            self.db.clear_chapter_download(cid).await?;
        }

        let cover_refs = self.db.list_custom_cover_refs().await?;
        let mut missing_custom_covers = Vec::new();
        for (mid, path_str) in cover_refs {
            let is_broken = match tokio::fs::read(&path_str).await {
                Ok(raw) if detect_image_mime(&raw).is_ok() => continue,
                Ok(_) => true,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            };
            missing_custom_covers.push(mid);
            if opts.repair && is_broken {
                let _ = self.db.set_custom_cover_path(mid, None).await?;
            }
        }

        let referenced_paths = self.db.list_all_referenced_archive_paths().await?;
        let orphans =
            scan_orphan_download_files(self.archive.downloads_dir(), &referenced_paths).await?;
        let orphan_archive_files = orphans.len();
        let orphan_archive_bytes = orphans.iter().map(|(_, len)| *len).sum();

        let drifted_manga_rollups = self
            .db
            .count_and_repair_drifted_manga_rollups(opts.repair)
            .await?;

        Ok(MaintenanceVerifyReport {
            checked_downloaded_chapters,
            valid_downloaded_chapters,
            missing_or_corrupt_chapters,
            missing_custom_covers,
            orphan_archive_files,
            orphan_archive_bytes,
            drifted_manga_rollups,
            repaired: opts.repair,
        })
    }

    /// Prunes expired SQLite auth sessions, sweeps disk caches and `.tmp` staging artifacts,
    /// and removes unreferenced `.cbz` files when no download workers are actively packaging.
    pub async fn run_storage_gc(
        &self,
        opts: MaintenanceGcOptions,
    ) -> DomainResult<MaintenanceGcReport> {
        let expired_sessions_pruned = if opts.prune_expired_sessions {
            self.db.prune_expired_auth_sessions().await?
        } else {
            0
        };

        let (p_files, p_bytes, p_stage) = self
            .page_cache
            .sweep_and_enforce(opts.clear_page_cache)
            .await?;
        let (c_files, c_bytes, c_stage) = self.cover_cache.sweep_and_enforce(false).await?;

        let mut staging_files_removed = p_stage.saturating_add(c_stage);
        let mut orphan_archives_removed = 0_usize;
        let mut orphan_archive_bytes_freed = 0_u64;

        if !self.db.has_active_download_workers().await? {
            staging_files_removed = staging_files_removed
                .saturating_add(sweep_idle_staging_dir(self.archive.staging_dir()).await?);

            if opts.remove_orphan_archives {
                let referenced = self.db.list_all_referenced_archive_paths().await?;
                let orphans =
                    scan_orphan_download_files(self.archive.downloads_dir(), &referenced).await?;
                for (path, len) in orphans {
                    if !changed_recently(&path).await && tokio::fs::remove_file(&path).await.is_ok()
                    {
                        orphan_archives_removed += 1;
                        orphan_archive_bytes_freed = orphan_archive_bytes_freed.saturating_add(len);
                    }
                }
                prune_empty_subdirs(self.archive.downloads_dir()).await;
            }
        }

        Ok(MaintenanceGcReport {
            expired_sessions_pruned,
            orphan_archives_removed,
            orphan_archive_bytes_freed,
            cache_files_removed: p_files.saturating_add(c_files),
            cache_bytes_freed: p_bytes.saturating_add(c_bytes),
            staging_files_removed,
        })
    }
}

async fn has_download_entries(downloads_root: &Path) -> bool {
    let Ok(mut rd) = tokio::fs::read_dir(downloads_root).await else {
        return false;
    };
    while let Ok(Some(entry)) = rd.next_entry().await {
        if entry.file_name() != ".staging" {
            return true;
        }
    }
    false
}

/// `NotFound` / `CorruptMedia`: the archive is gone or broken. Any other error: it could not be read.
async fn check_archive(path: PathBuf, deep: bool) -> DomainResult<()> {
    let meta = tokio::fs::metadata(&path).await.map_err(|e| {
        let msg = format!("archive '{}' not accessible: {e}", path.display());
        if e.kind() == std::io::ErrorKind::NotFound {
            DomainError::NotFound(msg)
        } else {
            DomainError::Storage(msg)
        }
    })?;
    if !meta.is_file() || (deep && count_cbz_pages(path).await? == 0) {
        return Err(DomainError::CorruptMedia("archive has no pages".to_owned()));
    }
    Ok(())
}

/// Also true when the age is unknown, so that GC keeps the file.
async fn changed_recently(path: &Path) -> bool {
    let modified = tokio::fs::metadata(path).await.and_then(|m| m.modified());
    modified
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_none_or(|age| age < GC_GRACE_AGE)
}

async fn scan_orphan_download_files(
    downloads_root: &Path,
    referenced: &std::collections::HashSet<String>,
) -> DomainResult<Vec<(PathBuf, u64)>> {
    if !downloads_root.exists() {
        return Ok(Vec::new());
    }
    let mut stack = vec![downloads_root.to_path_buf()];
    let mut orphans = Vec::new();

    while let Some(dir) = stack.pop() {
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(DomainError::Storage(format!(
                    "failed scanning downloads directory '{}': {e}",
                    dir.display()
                )));
            }
        };
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| DomainError::Storage(format!("downloads entry read failed: {e}")))?
        {
            let name = entry.file_name();
            if name == ".staging" {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && let Ok(rel) = path.strip_prefix(downloads_root)
            {
                let normalized = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                if !referenced.contains(&normalized) {
                    orphans.push((path, meta.len()));
                }
            }
        }
    }

    Ok(orphans)
}

async fn sweep_idle_staging_dir(staging_dir: &Path) -> DomainResult<usize> {
    if !staging_dir.exists() {
        return Ok(0);
    }
    let mut rd = tokio::fs::read_dir(staging_dir)
        .await
        .map_err(|e| DomainError::Storage(format!("staging read_dir failed: {e}")))?;
    let mut removed = 0_usize;

    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| DomainError::Storage(format!("staging entry read failed: {e}")))?
    {
        let path = entry.path();
        if changed_recently(&path).await {
            continue;
        }
        let ok = match entry.file_type().await {
            Ok(ft) if ft.is_dir() => tokio::fs::remove_dir_all(&path).await.is_ok(),
            _ => tokio::fs::remove_file(&path).await.is_ok(),
        };
        if ok {
            removed += 1;
        }
    }
    Ok(removed)
}

async fn prune_empty_subdirs(downloads_root: &Path) {
    let Ok(mut top) = tokio::fs::read_dir(downloads_root).await else {
        return;
    };
    let mut dirs = Vec::new();
    while let Ok(Some(entry)) = top.next_entry().await {
        if entry.file_name() == ".staging" {
            continue;
        }
        let path = entry.path();
        if entry.file_type().await.is_ok_and(|ft| ft.is_dir()) {
            dirs.push(path);
        }
    }
    let mut all_dirs = Vec::new();
    while let Some(dir) = dirs.pop() {
        if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(sub)) = rd.next_entry().await {
                if sub.file_type().await.is_ok_and(|ft| ft.is_dir()) {
                    dirs.push(sub.path());
                }
            }
        }
        all_dirs.push(dir);
    }
    // Deepest children were pushed last; removing in reverse order prunes empty leaf trees bottom-up.
    for dir in all_dirs.into_iter().rev() {
        let _ = tokio::fs::remove_dir(&dir).await;
    }
}
