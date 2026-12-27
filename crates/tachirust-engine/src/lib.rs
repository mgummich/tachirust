//! Core application engine coordinating storage, sources, page streaming, downloads, and events.

pub mod plugins;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use tachirust_domain::{
    Category, CategoryId, CategoryPatch, Chapter, ChapterId, ChapterPatch, CreateCategory,
    DomainError, DomainEvent, DomainResult, DownloadJob, DownloadJobId, DownloadState, FilterValue,
    ImageRequest, ListingKind, Manga, MangaFilter, MangaId, MangaPage, MangaPatch, MediaPayload,
    PageRef, ServerHealth, SourceDescriptor,
};
use tachirust_net::HardenedHttpClient;
use tachirust_net::media::extension_for_mime;
use tachirust_sources::{SourceRegistry, WasmSandboxLimits, WasmSandboxRuntime};
use tachirust_storage::archive::{count_cbz_pages, read_cbz_page};
use tachirust_storage::{
    ArchiveManager, ComicInfo, DataPaths, DiskPageCache, SqliteStorage, StagedPage,
};

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub sqlite_read_connections: u32,
    pub page_cache_max_mib: u64,
    pub concurrent_downloads: usize,
    pub delete_after_read: bool,
    pub wasm_limits: WasmSandboxLimits,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            sqlite_read_connections: 8,
            page_cache_max_mib: 512,
            concurrent_downloads: 2,
            delete_after_read: false,
            wasm_limits: WasmSandboxLimits::default(),
        }
    }
}

pub struct AppEngine {
    pub(crate) db: SqliteStorage,
    archive: ArchiveManager,
    page_cache: DiskPageCache,
    cover_cache: DiskPageCache,
    pub(crate) sources: SourceRegistry,
    pub(crate) http: HardenedHttpClient,
    pub(crate) wasm_runtime: Arc<WasmSandboxRuntime>,
    pub(crate) plugins_dir: PathBuf,
    events_tx: broadcast::Sender<DomainEvent>,
    downloads_paused: Arc<AtomicBool>,
    download_wake: Arc<Notify>,
    delete_after_read: bool,
    shutdown_tx: watch::Sender<bool>,
    worker_handles: tokio::sync::Mutex<Vec<JoinHandle<()>>>,
}

impl AppEngine {
    pub async fn start(
        paths: DataPaths,
        cfg: EngineConfig,
        sources: SourceRegistry,
        http: HardenedHttpClient,
    ) -> DomainResult<Arc<Self>> {
        let db = SqliteStorage::open(&paths.db_file, cfg.sqlite_read_connections).await?;
        let archive = ArchiveManager::new(paths.downloads_dir).await?;
        let page_cache = DiskPageCache::new(paths.page_cache_dir, cfg.page_cache_max_mib).await?;
        let cover_cache = DiskPageCache::new(paths.cover_cache_dir, 128).await?;
        Self::ensure_plugin_subdirs(&paths.plugins_dir).await?;
        let wasm_runtime = WasmSandboxRuntime::new(cfg.wasm_limits)?;

        // Crash-recovery: wipe partial staging artifacts and requeue interrupted jobs.
        archive.cleanup_staging().await?;
        let recovered = db.recover_interrupted_downloads().await?;
        if recovered > 0 {
            info!(
                recovered_jobs = recovered,
                "requeued interrupted download jobs"
            );
        }

        // Persist all registered source descriptors so relational FKs stay consistent.
        for desc in sources.list()? {
            db.upsert_source(&desc).await?;
        }

        let (events_tx, _) = broadcast::channel(256);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let downloads_paused = Arc::new(AtomicBool::new(false));
        let download_wake = Arc::new(Notify::new());

        let engine = Arc::new(Self {
            db,
            archive,
            page_cache,
            cover_cache,
            sources,
            http,
            wasm_runtime,
            plugins_dir: paths.plugins_dir,
            events_tx,
            downloads_paused,
            download_wake: Arc::clone(&download_wake),
            delete_after_read: cfg.delete_after_read,
            shutdown_tx,
            worker_handles: tokio::sync::Mutex::new(Vec::new()),
        });

        let _ = engine.load_installed_plugins_from_disk().await?;

        let worker_count = cfg.concurrent_downloads.clamp(1, 8);
        let mut handles = Vec::with_capacity(worker_count);
        for worker_idx in 0..worker_count {
            let eng = Arc::clone(&engine);
            let rx = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                eng.download_worker_loop(worker_idx, rx).await;
            }));
        }
        *engine.worker_handles.lock().await = handles;

        // Kick workers immediately in case queued jobs survived from previous run.
        download_wake.notify_waiters();

        Ok(engine)
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.download_wake.notify_waiters();
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.worker_handles.lock().await;
            std::mem::take(&mut *guard)
        };
        for h in handles {
            let _ = h.await;
        }
        self.db.close().await;
    }

    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
        self.events_tx.subscribe()
    }

    fn emit(&self, ev: DomainEvent) {
        let _ = self.events_tx.send(ev);
    }

    pub async fn health(&self) -> DomainResult<ServerHealth> {
        let library_mangas = self.db.count_library_mangas().await?;
        let jobs = self.db.list_download_jobs().await?;
        Ok(ServerHealth {
            status: "ok",
            version: env!("CARGO_PKG_VERSION"),
            registered_sources: self.sources.len(),
            library_mangas,
            queued_downloads: jobs.len(),
            downloads_paused: self.downloads_paused.load(Ordering::Relaxed),
        })
    }

    // -------------------------------------------------------------------------
    // Sources & Catalog Discovery
    // -------------------------------------------------------------------------

    pub fn list_sources(&self) -> DomainResult<Vec<SourceDescriptor>> {
        self.sources.list()
    }

    /// Resolves a source either by canonical slug (`native.mangadex`) or deterministic 63-bit numeric string (`"0"`).
    pub fn find_source_descriptor(&self, id_or_slug: &str) -> DomainResult<SourceDescriptor> {
        let all = self.sources.list()?;
        if let Ok(num) = id_or_slug.parse::<i64>()
            && let Some(found) = all.iter().find(|d| d.numeric_id.get() == num)
        {
            return Ok(found.clone());
        }
        all.into_iter()
            .find(|d| d.slug.as_str() == id_or_slug)
            .ok_or_else(|| DomainError::NotFound(format!("source '{id_or_slug}' not found")))
    }

    /// Browses or searches a source and persists catalog stub rows so legacy clients get integer `MangaId`s immediately.
    pub async fn browse_and_persist_catalog(
        &self,
        id_or_slug: &str,
        listing: Option<ListingKind>,
        search_query: Option<&str>,
        filters: &[FilterValue],
        page: u32,
    ) -> DomainResult<(Vec<Manga>, bool)> {
        let desc = self.find_source_descriptor(id_or_slug)?;
        let page_res = if let Some(kind) = listing {
            self.source_listing(desc.slug.as_str(), kind, page).await?
        } else {
            self.source_search(
                desc.slug.as_str(),
                search_query.unwrap_or_default(),
                filters,
                page,
            )
            .await?
        };
        let persisted = self
            .db
            .upsert_catalog_summaries(&desc, &page_res.entries)
            .await?;
        Ok((persisted, page_res.has_next_page))
    }

    pub async fn register_source(
        &self,
        source: Arc<dyn tachirust_domain::MangaSource>,
    ) -> DomainResult<()> {
        self.db.upsert_source(source.descriptor()).await?;
        self.sources.register(source)
    }

    pub async fn source_listing(
        &self,
        slug: &str,
        kind: ListingKind,
        page: u32,
    ) -> DomainResult<MangaPage> {
        let src = self.sources.get(slug)?;
        src.fetch_listing(kind, page.max(1)).await
    }

    pub async fn source_search(
        &self,
        slug: &str,
        query: &str,
        filters: &[FilterValue],
        page: u32,
    ) -> DomainResult<MangaPage> {
        let src = self.sources.get(slug)?;
        src.search(query, filters, page.max(1)).await
    }

    pub async fn import_from_source(
        &self,
        slug: &str,
        source_key: &str,
        add_to_library: bool,
    ) -> DomainResult<Manga> {
        let src = self.sources.get(slug)?;
        let details = src.fetch_manga_details(source_key).await?;
        let chapters = src.fetch_chapters(source_key).await?;

        let manga = self
            .db
            .upsert_manga(src.descriptor(), &details, add_to_library)
            .await?;
        let synced = self.db.sync_chapters(manga.id, &chapters).await?;

        if add_to_library {
            self.emit(DomainEvent::LibraryUpdated {
                manga_id: manga.id,
                in_library: true,
            });
        }
        self.emit(DomainEvent::ChaptersRefreshed {
            manga_id: manga.id,
            total_chapters: synced.len(),
        });

        self.db.get_manga(manga.id).await
    }

    // -------------------------------------------------------------------------
    // Library, Mangas & Covers
    // -------------------------------------------------------------------------

    pub async fn list_mangas(&self, filter: &MangaFilter) -> DomainResult<Vec<Manga>> {
        self.db.list_mangas(filter).await
    }

    pub async fn get_manga(&self, id: MangaId) -> DomainResult<Manga> {
        self.db.get_manga(id).await
    }

    pub async fn patch_manga(&self, id: MangaId, patch: &MangaPatch) -> DomainResult<Manga> {
        let updated = self.db.patch_manga(id, patch).await?;
        if let Some(in_library) = patch.in_library {
            self.emit(DomainEvent::LibraryUpdated {
                manga_id: id,
                in_library,
            });
        }
        Ok(updated)
    }

    pub async fn refresh_manga(&self, id: MangaId) -> DomainResult<Manga> {
        let current = self.db.get_manga(id).await?;
        let src = self.sources.get(current.source_slug.as_str())?;
        let details = src.fetch_manga_details(&current.source_key).await?;
        let chapters = src.fetch_chapters(&current.source_key).await?;

        let _ = self
            .db
            .upsert_manga(src.descriptor(), &details, current.in_library)
            .await?;
        let synced = self.db.sync_chapters(id, &chapters).await?;

        self.emit(DomainEvent::ChaptersRefreshed {
            manga_id: id,
            total_chapters: synced.len(),
        });

        self.db.get_manga(id).await
    }

    pub async fn get_manga_cover(&self, id: MangaId) -> DomainResult<MediaPayload> {
        let manga = self.db.get_manga(id).await?;
        let cover_url = manga
            .cover_url
            .ok_or_else(|| DomainError::NotFound(format!("manga {id} has no cover image")))?;

        let cache_key = format!("cover:{}:{cover_url}", manga.id);
        if let Some(cached) = self.cover_cache.get(&cache_key).await {
            return Ok(cached);
        }

        let payload = if cover_url.starts_with("local-") {
            let src = self.sources.get(manga.source_slug.as_str())?;
            src.fetch_image(&ImageRequest {
                locator: cover_url,
                headers: BTreeMap::new(),
            })
            .await?
        } else {
            let img = self
                .http
                .get_verified_image(&cover_url, &BTreeMap::new())
                .await?;
            let _ = self.cover_cache.put(&cache_key, &img.bytes).await;
            img
        };

        Ok(payload)
    }

    // -------------------------------------------------------------------------
    // Categories
    // -------------------------------------------------------------------------

    pub async fn list_categories(&self) -> DomainResult<Vec<Category>> {
        self.db.list_categories().await
    }

    pub async fn create_category(&self, input: &CreateCategory) -> DomainResult<Category> {
        self.db.create_category(input).await
    }

    pub async fn patch_category(
        &self,
        id: CategoryId,
        patch: &CategoryPatch,
    ) -> DomainResult<Category> {
        self.db.patch_category(id, patch).await
    }

    pub async fn delete_category(&self, id: CategoryId) -> DomainResult<()> {
        self.db.delete_category(id).await
    }

    pub async fn set_manga_categories(
        &self,
        manga_id: MangaId,
        category_ids: &[CategoryId],
    ) -> DomainResult<Manga> {
        self.db.set_manga_categories(manga_id, category_ids).await?;
        self.db.get_manga(manga_id).await
    }

    // -------------------------------------------------------------------------
    // Chapters & Unified Page Streaming Pipeline
    // -------------------------------------------------------------------------

    pub async fn list_chapters(&self, manga_id: MangaId) -> DomainResult<Vec<Chapter>> {
        let _ = self.db.get_manga(manga_id).await?;
        self.db.list_chapters(manga_id).await
    }

    pub async fn get_chapter(&self, chapter_id: ChapterId) -> DomainResult<Chapter> {
        self.db.get_chapter(chapter_id).await
    }

    pub async fn patch_chapter(
        &self,
        chapter_id: ChapterId,
        patch: &ChapterPatch,
    ) -> DomainResult<Chapter> {
        let mut updated = self.db.patch_chapter(chapter_id, patch).await?;
        if self.delete_after_read
            && patch.is_read == Some(true)
            && updated.is_downloaded
            && let Some(ref rel) = updated.archive_rel_path
        {
            let _ = self.archive.delete_download(rel).await;
            let _ = self.db.clear_chapter_download(chapter_id).await;
            updated = self.db.get_chapter(chapter_id).await?;
        }
        Ok(updated)
    }

    pub async fn batch_update_chapters(
        &self,
        chapter_ids: &[ChapterId],
        is_read: Option<bool>,
        is_bookmarked: Option<bool>,
    ) -> DomainResult<u64> {
        self.db
            .batch_update_chapters(chapter_ids, is_read, is_bookmarked)
            .await
    }

    pub async fn resolve_chapter_pages(&self, chapter_id: ChapterId) -> DomainResult<Vec<PageRef>> {
        let chapter = self.db.get_chapter(chapter_id).await?;

        if chapter.is_downloaded
            && let Some(ref rel) = chapter.archive_rel_path
            && let Ok(cbz_path) = self.archive.resolve_download_path(rel)
            && cbz_path.is_file()
        {
            let count = count_cbz_pages(cbz_path).await?;
            if chapter.page_count != Some(count) {
                let _ = self.db.set_chapter_page_count(chapter_id, count).await;
            }
            return Ok((0..count)
                .map(|idx| PageRef {
                    index: idx,
                    locator: format!("cbz://{rel}#{idx}"),
                    headers: BTreeMap::new(),
                })
                .collect());
        }

        let manga = self.db.get_manga(chapter.manga_id).await?;
        let src = self.sources.get(manga.source_slug.as_str())?;
        let pages = src
            .fetch_page_list(&manga.source_key, &chapter.source_key)
            .await?;

        let count = pages.len() as u32;
        if chapter.page_count != Some(count) {
            let _ = self.db.set_chapter_page_count(chapter_id, count).await;
        }

        Ok(pages)
    }

    pub async fn stream_chapter_page(
        &self,
        chapter_id: ChapterId,
        page_index: u32,
        track_progress: bool,
    ) -> DomainResult<MediaPayload> {
        let chapter = self.db.get_chapter(chapter_id).await?;

        // 1. Fast path: stream directly out of downloaded .cbz archive.
        if chapter.is_downloaded
            && let Some(ref rel) = chapter.archive_rel_path
            && let Ok(cbz_path) = self.archive.resolve_download_path(rel)
            && cbz_path.is_file()
        {
            let payload = read_cbz_page(cbz_path, page_index).await?;
            if track_progress {
                self.record_streamed_progress(&chapter, page_index, chapter.page_count)
                    .await;
            }
            return Ok(payload);
        }

        // 2. Bounded disk page cache lookup.
        let cache_key = format!("chapter:{}:page:{page_index}", chapter.id);
        if let Some(cached) = self.page_cache.get(&cache_key).await {
            if track_progress {
                self.record_streamed_progress(&chapter, page_index, chapter.page_count)
                    .await;
            }
            return Ok(cached);
        }

        // 3. Upstream / local source fetch with magic-byte validation.
        let manga = self.db.get_manga(chapter.manga_id).await?;
        let src = self.sources.get(manga.source_slug.as_str())?;
        let pages = src
            .fetch_page_list(&manga.source_key, &chapter.source_key)
            .await?;

        let total = pages.len() as u32;
        if chapter.page_count != Some(total) {
            let _ = self.db.set_chapter_page_count(chapter_id, total).await;
        }

        let page_ref = pages.get(page_index as usize).ok_or_else(|| {
            DomainError::NotFound(format!(
                "page {page_index} out of range (chapter has {total} pages)"
            ))
        })?;

        let payload = src
            .fetch_image(&ImageRequest {
                locator: page_ref.locator.clone(),
                headers: page_ref.headers.clone(),
            })
            .await?;

        if manga.source_slug.as_str() != "local" {
            let _ = self.page_cache.put(&cache_key, &payload.bytes).await;
        }

        if track_progress {
            self.record_streamed_progress(&chapter, page_index, Some(total))
                .await;
        }

        Ok(payload)
    }

    pub async fn read_downloaded_cbz_bytes(
        &self,
        chapter_id: ChapterId,
    ) -> DomainResult<(String, Vec<u8>)> {
        let chapter = self.db.get_chapter(chapter_id).await?;
        let rel = chapter.archive_rel_path.ok_or_else(|| {
            DomainError::NotFound(format!("chapter {chapter_id} is not downloaded"))
        })?;
        let path = self.archive.resolve_download_path(&rel)?;
        let file_name = path.file_name().map_or_else(
            || format!("chapter_{chapter_id}.cbz"),
            |n| n.to_string_lossy().into_owned(),
        );
        let bytes = tokio::fs::read(&path).await.map_err(|e| {
            DomainError::NotFound(format!("downloaded CBZ file missing on disk: {e}"))
        })?;
        Ok((file_name, bytes))
    }

    async fn record_streamed_progress(
        &self,
        chapter: &Chapter,
        page_index: u32,
        total_pages: Option<u32>,
    ) {
        let new_last = chapter.last_page_read.max(page_index);
        let completed = total_pages.is_some_and(|tot| tot > 0 && page_index + 1 >= tot);
        let new_read = chapter.is_read || completed;
        if new_last != chapter.last_page_read || new_read != chapter.is_read {
            let _ = self
                .db
                .patch_chapter(
                    chapter.id,
                    &ChapterPatch {
                        is_read: Some(new_read),
                        last_page_read: Some(new_last),
                        is_bookmarked: None,
                    },
                )
                .await;
        }
    }

    // -------------------------------------------------------------------------
    // Download Queue Management & Background Workers
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn is_downloads_paused(&self) -> bool {
        self.downloads_paused.load(Ordering::Relaxed)
    }

    pub async fn list_downloads(&self) -> DomainResult<Vec<DownloadJob>> {
        self.db.list_download_jobs().await
    }

    pub async fn enqueue_downloads(
        &self,
        chapter_ids: &[ChapterId],
    ) -> DomainResult<Vec<DownloadJob>> {
        let jobs = self.db.enqueue_downloads(chapter_ids).await?;
        for j in &jobs {
            self.emit(DomainEvent::DownloadQueued {
                job_id: j.id,
                chapter_id: j.chapter_id,
            });
        }
        if !jobs.is_empty() {
            self.download_wake.notify_waiters();
        }
        Ok(jobs)
    }

    pub fn pause_downloads(&self) {
        self.downloads_paused.store(true, Ordering::Relaxed);
        self.emit(DomainEvent::DownloadQueueState { paused: true });
    }

    pub fn resume_downloads(&self) {
        self.downloads_paused.store(false, Ordering::Relaxed);
        self.emit(DomainEvent::DownloadQueueState { paused: false });
        self.download_wake.notify_waiters();
    }

    pub async fn retry_download(&self, job_id: DownloadJobId) -> DomainResult<()> {
        self.db.retry_download_job(job_id).await?;
        self.download_wake.notify_waiters();
        Ok(())
    }

    pub async fn cancel_download(&self, job_id: DownloadJobId) -> DomainResult<()> {
        self.db.delete_download_job(job_id).await
    }

    pub async fn delete_chapter_download(&self, chapter_id: ChapterId) -> DomainResult<Chapter> {
        let ch = self.db.get_chapter(chapter_id).await?;
        if let Some(ref rel) = ch.archive_rel_path {
            self.archive.delete_download(rel).await?;
        }
        self.db.clear_chapter_download(chapter_id).await?;
        self.db.get_chapter(chapter_id).await
    }

    async fn download_worker_loop(
        self: Arc<Self>,
        worker_idx: usize,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }

            if !self.downloads_paused.load(Ordering::Relaxed) {
                match self.db.claim_next_download_job().await {
                    Ok(Some(job)) => {
                        if let Err(err) = self.execute_download_job(&job).await {
                            warn!(
                                worker = worker_idx,
                                job_id = job.id.get(),
                                chapter_id = job.chapter_id.get(),
                                error = %err,
                                "download job failed"
                            );
                            let msg = err.to_string();
                            let _ = self.db.fail_download_job(job.id, &msg).await;
                            self.emit(DomainEvent::DownloadFailed {
                                job_id: job.id,
                                chapter_id: job.chapter_id,
                                error: msg,
                            });
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        error!(worker = worker_idx, error = %err, "failed claiming download job");
                    }
                }
            }

            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                () = self.download_wake.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(3)) => {}
            }
        }
    }

    async fn execute_download_job(&self, job: &DownloadJob) -> DomainResult<()> {
        let chapter = self.db.get_chapter(job.chapter_id).await?;
        let manga = self.db.get_manga(chapter.manga_id).await?;
        let src = self.sources.get(manga.source_slug.as_str())?;

        let pages = src
            .fetch_page_list(&manga.source_key, &chapter.source_key)
            .await?;
        if pages.is_empty() {
            return Err(DomainError::Source {
                source_slug: manga.source_slug.to_string(),
                message: "chapter returned zero pages".to_owned(),
            });
        }

        let total = pages.len() as u32;
        self.db
            .update_download_progress(job.id, DownloadState::Downloading, 0, total)
            .await?;

        let job_stage_dir = self
            .archive
            .staging_dir()
            .join(format!("job_{}", job.id.get()));
        tokio::fs::create_dir_all(&job_stage_dir)
            .await
            .map_err(|e| DomainError::Storage(format!("failed creating job staging dir: {e}")))?;

        let stage_res = self
            .stage_and_package_job(job, &manga, &chapter, &src, &pages, &job_stage_dir)
            .await;

        let _ = tokio::fs::remove_dir_all(&job_stage_dir).await;
        stage_res
    }

    async fn stage_and_package_job(
        &self,
        job: &DownloadJob,
        manga: &Manga,
        chapter: &Chapter,
        src: &Arc<dyn tachirust_domain::MangaSource>,
        pages: &[PageRef],
        job_stage_dir: &std::path::Path,
    ) -> DomainResult<()> {
        let total = pages.len() as u32;
        let mut staged = Vec::with_capacity(pages.len());

        for (pos, page_ref) in pages.iter().enumerate() {
            let payload = src
                .fetch_image(&ImageRequest {
                    locator: page_ref.locator.clone(),
                    headers: page_ref.headers.clone(),
                })
                .await?;
            let ext = extension_for_mime(&payload.content_type).to_owned();
            let page_file = job_stage_dir.join(format!("{:04}.{ext}", pos + 1));
            tokio::fs::write(&page_file, &payload.bytes)
                .await
                .map_err(|e| DomainError::Storage(format!("failed writing staged page: {e}")))?;

            staged.push(StagedPage {
                index: pos as u32,
                extension: ext,
                path: page_file,
            });

            let done = (pos + 1) as u32;
            self.db
                .update_download_progress(job.id, DownloadState::Downloading, done, total)
                .await?;
            self.emit(DomainEvent::DownloadProgress {
                job_id: job.id,
                chapter_id: job.chapter_id,
                pages_done: done,
                pages_total: total,
            });
        }

        self.db
            .update_download_progress(job.id, DownloadState::Packaging, total, total)
            .await?;

        let rel_cbz = ArchiveManager::build_relative_cbz_path(
            manga.source_slug.as_str(),
            &manga.title,
            &chapter.title,
            chapter.id.get(),
        );

        let comic_info = ComicInfo {
            title: Some(chapter.title.clone()),
            series: Some(manga.title.clone()),
            number: chapter.chapter_number.map(|n| format!("{n}")),
            volume: chapter.volume_number.map(|v| v as i32),
            summary: manga.description.clone(),
            writer: manga.author.clone(),
            penciller: manga.artist.clone(),
            genre: (!manga.genres.is_empty()).then(|| manga.genres.join(", ")),
            page_count: Some(total),
            web: chapter.url.clone(),
        };

        let size_bytes = self
            .archive
            .write_cbz_atomic(job.id.get(), &rel_cbz, comic_info, staged)
            .await?;

        self.db
            .complete_download_job(job.id, job.chapter_id, &rel_cbz, size_bytes, total)
            .await?;

        self.emit(DomainEvent::DownloadCompleted {
            job_id: job.id,
            chapter_id: job.chapter_id,
        });

        Ok(())
    }
}
