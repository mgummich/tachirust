//! Core application engine coordinating storage, sources, page streaming, downloads, and events.

mod maintenance;
mod plugins;
mod transcode;
mod updater;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, OnceCell, Semaphore, broadcast, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{error, info, warn};

use tachirust_backup::BackupManager;
use tachirust_domain::{
    BackupFileInfo, BackupImportReport, Category, CategoryId, CategoryPatch, Chapter, ChapterId,
    ChapterPatch, ContentRating, CreateCategory, DeepUrlMatch, DomainError, DomainEvent,
    DomainResult, DownloadJob, DownloadJobId, DownloadState, FilterValue, GlobalSearchRequest,
    GlobalSearchResponse, ImageRequest, ImageTransform, ListingKind, Manga, MangaFilter, MangaId,
    MangaPage, MangaPatch, MangaTrack, MediaPayload, OAuthAuthorizeRequest, OAuthAuthorizeResponse,
    PageRef, ReadingHistoryEntry, ServerHealth, SourceDescriptor, SourceFilterDescriptor,
    SourceSearchOutcome, TrackerAccountInfo, TrackerPullReport, TrackerSearchItem,
    UpsertMangaTrack,
};
use tachirust_net::{HardenedHttpClient, compute_etag, detect_image_mime, extension_for_mime};
use tachirust_sources::{SourceRegistry, WasmSandboxLimits, WasmSandboxRuntime};
use tachirust_storage::{
    ArchiveManager, DataPaths, DiskPageCache, SqliteStorage, StagedPage, count_cbz_pages,
    read_cbz_page, write_bytes_atomic,
};
use tachirust_trackers::TrackerHub;

pub use maintenance::ExportedCbzStream;
pub use transcode::ImageTranscoder;
pub use updater::UpdaterConfig;
use updater::UpdaterProgressState;

/// Sources sign image URLs for a limited time (MangaDex: 15 minutes), so keep lists well below that.
const PAGE_LIST_TTL: Duration = Duration::from_secs(300);
/// Maximum concurrent source search requests during a cross-source `search_all_sources` query.
const GLOBAL_SEARCH_CONCURRENCY: usize = 6;

type CachedPageList = (Instant, Arc<OnceCell<Vec<PageRef>>>);

#[derive(Debug, Clone)]
pub struct BackupConfig {
    pub interval_secs: u64,
    pub max_retained: usize,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            interval_secs: 0,
            max_retained: 7,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub sqlite_read_connections: u32,
    pub page_cache_max_mib: u64,
    pub concurrent_downloads: usize,
    pub max_concurrent_per_source: usize,
    pub delete_after_read: bool,
    pub wasm_limits: WasmSandboxLimits,
    pub updater: UpdaterConfig,
    pub backup: BackupConfig,
    pub max_concurrent_transcodes: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            sqlite_read_connections: 8,
            page_cache_max_mib: 512,
            concurrent_downloads: 2,
            max_concurrent_per_source: 1,
            delete_after_read: false,
            wasm_limits: WasmSandboxLimits::default(),
            updater: UpdaterConfig::default(),
            backup: BackupConfig::default(),
            max_concurrent_transcodes: 1,
        }
    }
}

pub struct AppEngine {
    pub(crate) db: SqliteStorage,
    archive: ArchiveManager,
    page_cache: DiskPageCache,
    page_lists: tokio::sync::Mutex<HashMap<ChapterId, CachedPageList>>,
    cover_cache: DiskPageCache,
    cover_cache_dir: PathBuf,
    pub(crate) sources: SourceRegistry,
    pub(crate) http: HardenedHttpClient,
    pub(crate) wasm_runtime: Arc<WasmSandboxRuntime>,
    pub(crate) plugins_dir: PathBuf,
    backup_mgr: BackupManager,
    trackers: TrackerHub,
    transcoder: ImageTranscoder,
    pub(crate) updater_cfg: UpdaterConfig,
    pub(crate) updater_state: tokio::sync::Mutex<UpdaterProgressState>,
    tracker_wake: Arc<Notify>,
    events_tx: broadcast::Sender<DomainEvent>,
    downloads_paused: Arc<AtomicBool>,
    download_wake: Arc<Notify>,
    max_concurrent_per_source: usize,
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
        let cover_cache_dir = paths.cover_cache_dir.clone();
        let cover_cache = DiskPageCache::new(paths.cover_cache_dir, 128).await?;
        Self::ensure_plugin_subdirs(&paths.plugins_dir).await?;
        let wasm_runtime = WasmSandboxRuntime::new(cfg.wasm_limits)?;
        let backup_mgr = BackupManager::new(paths.backups_dir, cfg.backup.max_retained).await?;
        let trackers = TrackerHub::with_builtin_providers(http.clone());
        let transcoder = ImageTranscoder::new(cfg.max_concurrent_transcodes);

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
        let tracker_wake = Arc::new(Notify::new());
        let updater_interval = cfg.updater.interval_secs;
        let backup_interval = cfg.backup.interval_secs;

        let engine = Arc::new(Self {
            db,
            archive,
            page_cache,
            page_lists: tokio::sync::Mutex::new(HashMap::new()),
            cover_cache,
            cover_cache_dir,
            sources,
            http,
            wasm_runtime,
            plugins_dir: paths.plugins_dir,
            backup_mgr,
            trackers,
            transcoder,
            updater_cfg: cfg.updater,
            updater_state: tokio::sync::Mutex::new(UpdaterProgressState::default()),
            tracker_wake: Arc::clone(&tracker_wake),
            events_tx,
            downloads_paused,
            download_wake: Arc::clone(&download_wake),
            max_concurrent_per_source: cfg.max_concurrent_per_source.clamp(1, 8),
            delete_after_read: cfg.delete_after_read,
            shutdown_tx,
            worker_handles: tokio::sync::Mutex::new(Vec::new()),
        });

        let _ = engine.load_installed_plugins_from_disk().await?;

        let worker_count = cfg.concurrent_downloads.clamp(1, 8);
        let mut handles = Vec::with_capacity(worker_count + 3);
        for worker_idx in 0..worker_count {
            let eng = Arc::clone(&engine);
            let rx = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                eng.download_worker_loop(worker_idx, rx).await;
            }));
        }

        // Non-blocking background tracker outbox flusher
        {
            let eng = Arc::clone(&engine);
            let rx = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                eng.tracker_outbox_loop(rx).await;
            }));
        }

        // Optional scheduled library updater loop
        if updater_interval > 0 {
            let eng = Arc::clone(&engine);
            let mut rx = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                let dur = Duration::from_secs(updater_interval.max(60));
                loop {
                    tokio::select! {
                        _ = rx.changed() => if *rx.borrow() { break; },
                        () = tokio::time::sleep(dur) => {
                            let _ = eng.run_library_update(None).await;
                        }
                    }
                }
            }));
        }

        // Optional scheduled `.tachibk` backup snapshot loop
        if backup_interval > 0 {
            let eng = Arc::clone(&engine);
            let mut rx = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                let dur = Duration::from_secs(backup_interval.max(60));
                loop {
                    tokio::select! {
                        _ = rx.changed() => if *rx.borrow() { break; },
                        () = tokio::time::sleep(dur) => {
                            let _ = eng.create_backup_snapshot().await;
                        }
                    }
                }
            }));
        }

        *engine.worker_handles.lock().await = handles;

        // Kick workers immediately in case queued jobs survived from previous run.
        download_wake.notify_waiters();
        tracker_wake.notify_waiters();

        Ok(engine)
    }

    /// Tells workers, updates and event streams to stop, without waiting for them.
    pub fn begin_shutdown(&self) {
        self.shutdown_tx.send_replace(true);
    }

    #[must_use]
    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    pub async fn shutdown(&self) {
        self.begin_shutdown();
        self.download_wake.notify_waiters();
        self.tracker_wake.notify_waiters();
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
        let queued_downloads = self.db.count_download_jobs().await?;
        Ok(ServerHealth {
            status: "ok",
            version: env!("CARGO_PKG_VERSION"),
            registered_sources: self.sources.len(),
            library_mangas,
            queued_downloads,
            downloads_paused: self.downloads_paused.load(Ordering::Relaxed),
        })
    }

    // -------------------------------------------------------------------------
    // Sources & Catalog Discovery
    // -------------------------------------------------------------------------

    pub fn list_sources(&self) -> DomainResult<Vec<SourceDescriptor>> {
        self.sources.list()
    }

    pub fn source_filters(&self, slug: &str) -> DomainResult<Vec<SourceFilterDescriptor>> {
        let src = self.sources.get(slug)?;
        Ok(src.filter_schema())
    }

    pub fn source_settings_schema(&self, slug: &str) -> DomainResult<serde_json::Value> {
        let src = self.sources.get(slug)?;
        Ok(src.settings_schema())
    }

    pub fn source_icon(&self, slug: &str) -> DomainResult<Option<MediaPayload>> {
        let src = self.sources.get(slug)?;
        Ok(src.icon())
    }

    /// Resolves a pasted manga/chapter URL across all registered sources, optionally importing details.
    pub async fn lookup_deep_url(
        &self,
        raw_url: &str,
        import_if_matched: bool,
    ) -> DomainResult<DeepUrlMatch> {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            return Err(DomainError::Validation("URL must not be empty".to_owned()));
        }
        for src in self.sources.all()? {
            if let Some((manga_key, chapter_key)) = src.resolve_deep_url(trimmed) {
                let desc = src.descriptor().clone();
                let manga = match self
                    .db
                    .find_manga_by_source_key(desc.numeric_id, &manga_key)
                    .await?
                {
                    Some(existing) => Some(existing),
                    None if import_if_matched => Some(
                        self.import_from_source(desc.slug.as_str(), &manga_key, false)
                            .await?,
                    ),
                    None => None,
                };
                return Ok(DeepUrlMatch {
                    source_slug: desc.slug,
                    manga_key,
                    chapter_key,
                    manga,
                });
            }
        }
        Err(DomainError::NotFound(format!(
            "no installed source matched URL '{trimmed}'"
        )))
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

    /// Fans out a keyword search across enabled sources under bounded concurrency and per-source timeouts,
    /// isolating individual source failures while preserving deterministic source ordering.
    pub async fn search_all_sources(
        &self,
        req: &GlobalSearchRequest,
    ) -> DomainResult<GlobalSearchResponse> {
        let query = req.query.trim();
        if query.is_empty() {
            return Err(DomainError::Validation(
                "global search query must not be empty".to_owned(),
            ));
        }
        let page = req.page.max(1);
        let timeout = Duration::from_millis(
            req.per_source_timeout_ms
                .unwrap_or(10_000)
                .clamp(250, 30_000),
        );

        let targets = if req.source_slugs.is_empty() {
            self.sources
                .all()?
                .into_iter()
                .filter(|s| {
                    req.include_nsfw || s.descriptor().content_rating != ContentRating::Nsfw
                })
                .collect::<Vec<_>>()
        } else {
            let mut seen = HashSet::with_capacity(req.source_slugs.len());
            let mut selected = Vec::with_capacity(req.source_slugs.len());
            for raw_slug in &req.source_slugs {
                let slug = raw_slug.trim();
                if slug.is_empty() || !seen.insert(slug.to_owned()) {
                    continue;
                }
                let src = self.sources.get(slug)?;
                if req.include_nsfw || src.descriptor().content_rating != ContentRating::Nsfw {
                    selected.push(src);
                }
            }
            selected
        };

        let limiter = Arc::new(Semaphore::new(GLOBAL_SEARCH_CONCURRENCY));
        let query_owned = query.to_owned();
        let mut join_set = JoinSet::new();

        for (idx, src) in targets.into_iter().enumerate() {
            let sem = Arc::clone(&limiter);
            let q = query_owned.clone();
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let desc = src.descriptor().clone();
                let started = Instant::now();
                let res = tokio::time::timeout(timeout, src.search(&q, &[], page)).await;
                let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

                let outcome = match res {
                    Ok(Ok(mp)) => SourceSearchOutcome {
                        source: desc,
                        entries: mp.entries,
                        has_next_page: mp.has_next_page,
                        duration_ms,
                        error: None,
                    },
                    Ok(Err(err)) => SourceSearchOutcome {
                        source: desc,
                        entries: Vec::new(),
                        has_next_page: false,
                        duration_ms,
                        error: Some(err.to_string()),
                    },
                    Err(_) => SourceSearchOutcome {
                        source: desc,
                        entries: Vec::new(),
                        has_next_page: false,
                        duration_ms,
                        error: Some(format!(
                            "source search timed out after {} ms",
                            timeout.as_millis()
                        )),
                    },
                };
                (idx, outcome)
            });
        }

        let mut indexed = Vec::new();
        while let Some(joined) = join_set.join_next().await {
            if let Ok(pair) = joined {
                indexed.push(pair);
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);

        let mut total_entries = 0_usize;
        let mut succeeded_sources = 0_usize;
        let mut failed_sources = 0_usize;
        let mut results = Vec::with_capacity(indexed.len());

        for (_, outcome) in indexed {
            if outcome.error.is_some() {
                failed_sources += 1;
            } else {
                succeeded_sources += 1;
                total_entries = total_entries.saturating_add(outcome.entries.len());
            }
            results.push(outcome);
        }

        Ok(GlobalSearchResponse {
            query: query_owned,
            page,
            total_entries,
            succeeded_sources,
            failed_sources,
            results,
        })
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
            // `false` keeps the stored library state and never re-adds default categories.
            .upsert_manga(src.descriptor(), &details, false)
            .await?;
        let synced = self.db.sync_chapters(id, &chapters).await?;
        {
            let mut lists = self.page_lists.lock().await;
            for ch in &synced {
                lists.remove(&ch.id);
            }
        }

        self.emit(DomainEvent::ChaptersRefreshed {
            manga_id: id,
            total_chapters: synced.len(),
        });

        self.db.get_manga(id).await
    }

    pub async fn get_manga_cover(&self, id: MangaId) -> DomainResult<MediaPayload> {
        if let Ok(Some(custom_path)) = self.db.get_custom_cover_path(id).await
            && let Ok(raw) = tokio::fs::read(&custom_path).await
            && let Ok(mime) = detect_image_mime(&raw)
        {
            let etag = compute_etag(&raw);
            return Ok(MediaPayload {
                bytes: bytes::Bytes::from(raw),
                content_type: mime.to_owned(),
                etag,
            });
        }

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

    pub async fn set_custom_manga_cover(
        &self,
        id: MangaId,
        image_bytes: &[u8],
    ) -> DomainResult<Manga> {
        self.db.ensure_manga_exists(id).await?;
        let mime = detect_image_mime(image_bytes)?;
        let ext = extension_for_mime(mime);
        let final_path = self
            .cover_cache_dir
            .join(format!("custom_{}.{ext}", id.get()));
        write_bytes_atomic(&final_path, image_bytes).await?;

        let previous = self.db.get_custom_cover_path(id).await?;
        let manga = self
            .db
            .set_custom_cover_path(id, Some(&final_path.to_string_lossy()))
            .await?;
        // Another image format means another file name; nothing else would remove the old one.
        if let Some(old) = previous.map(PathBuf::from)
            && old != final_path
            && old.starts_with(&self.cover_cache_dir)
        {
            let _ = tokio::fs::remove_file(old).await;
        }
        Ok(manga)
    }

    pub async fn clear_custom_manga_cover(&self, id: MangaId) -> DomainResult<Manga> {
        if let Some(old_path) = self.db.get_custom_cover_path(id).await? {
            let p = PathBuf::from(old_path);
            if p.starts_with(&self.cover_cache_dir) && p.is_file() {
                let _ = tokio::fs::remove_file(p).await;
            }
        }
        self.db.set_custom_cover_path(id, None).await
    }

    pub async fn list_reading_history(&self, limit: u32) -> DomainResult<Vec<ReadingHistoryEntry>> {
        self.db.list_reading_history(limit).await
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
        self.db.ensure_manga_exists(manga_id).await?;
        self.db.list_chapters(manga_id).await
    }

    pub async fn get_chapter(&self, chapter_id: ChapterId) -> DomainResult<Chapter> {
        self.db.get_chapter(chapter_id).await
    }

    pub async fn get_chapters_by_ids(
        &self,
        chapter_ids: &[ChapterId],
    ) -> DomainResult<Vec<Chapter>> {
        self.db.get_chapters_by_ids(chapter_ids).await
    }

    pub async fn patch_chapter(
        &self,
        chapter_id: ChapterId,
        patch: &ChapterPatch,
    ) -> DomainResult<Chapter> {
        let updated = self.db.patch_chapter(chapter_id, patch).await?;
        if patch.is_read == Some(true) {
            self.after_chapter_read(&updated).await;
            return self.db.get_chapter(chapter_id).await;
        }
        Ok(updated)
    }

    /// Follow-up work for every way a chapter can become read: tracker sync and `delete_after_read`.
    async fn after_chapter_read(&self, chapter: &Chapter) {
        if let Some(num) = chapter.chapter_number
            && self
                .db
                .advance_tracks_for_manga(chapter.manga_id, num)
                .await
                .unwrap_or(0)
                > 0
        {
            self.tracker_wake.notify_one();
        }
        if self.delete_after_read
            && chapter.is_downloaded
            && let Err(err) = self.delete_chapter_download(chapter.id).await
        {
            warn!(chapter_id = chapter.id.get(), error = %err, "delete_after_read failed");
        }
    }

    /// Batched post-read side effects: advances external tracker progress once per affected manga
    /// (`MAX(chapter_number)`) inside a single transaction and runs `delete_after_read` when enabled.
    async fn after_chapters_marked_read(&self, chapter_ids: &[ChapterId]) {
        if chapter_ids.is_empty() {
            return;
        }
        let Ok(chapters) = self.db.get_chapters_by_ids(chapter_ids).await else {
            return;
        };

        let mut max_chapter_by_manga: HashMap<MangaId, f64> = HashMap::new();
        for ch in &chapters {
            if let Some(num) = ch.chapter_number
                && num > 0.0
            {
                max_chapter_by_manga
                    .entry(ch.manga_id)
                    .and_modify(|cur| {
                        if num > *cur {
                            *cur = num;
                        }
                    })
                    .or_insert(num);
            }
        }

        if !max_chapter_by_manga.is_empty() {
            let updates: Vec<(MangaId, f64)> = max_chapter_by_manga.into_iter().collect();
            if self
                .db
                .advance_tracks_for_mangas(&updates)
                .await
                .unwrap_or(0)
                > 0
            {
                self.tracker_wake.notify_one();
            }
        }

        if self.delete_after_read {
            for ch in &chapters {
                if ch.is_downloaded
                    && let Err(err) = self.delete_chapter_download(ch.id).await
                {
                    warn!(chapter_id = ch.id.get(), error = %err, "delete_after_read failed");
                }
            }
        }
    }

    pub async fn batch_update_chapters(
        &self,
        chapter_ids: &[ChapterId],
        is_read: Option<bool>,
        is_bookmarked: Option<bool>,
    ) -> DomainResult<u64> {
        let updated = self
            .db
            .batch_update_chapters(chapter_ids, is_read, is_bookmarked)
            .await?;
        if is_read == Some(true) {
            self.after_chapters_marked_read(chapter_ids).await;
        }
        Ok(updated)
    }

    pub async fn mark_previous_chapters_read(
        &self,
        manga_id: MangaId,
        up_to_chapter_id: ChapterId,
        is_read: bool,
    ) -> DomainResult<u64> {
        let cids = self
            .db
            .mark_previous_chapters(manga_id, up_to_chapter_id, is_read)
            .await?;
        let count = cids.len() as u64;
        if is_read {
            self.after_chapters_marked_read(&cids).await;
        }
        Ok(count)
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
        let pages = self.page_list(&src, &manga, &chapter).await?;

        let count = pages.len() as u32;
        if chapter.page_count != Some(count) {
            let _ = self.db.set_chapter_page_count(chapter_id, count).await;
        }

        Ok(pages)
    }

    /// Page list of a chapter, kept for a few minutes because readers request one page at a time.
    /// Parallel requests for the same chapter share a single upstream or archive scan.
    async fn page_list(
        &self,
        src: &Arc<dyn tachirust_domain::MangaSource>,
        manga: &Manga,
        chapter: &Chapter,
    ) -> DomainResult<Vec<PageRef>> {
        let fetch = || src.fetch_page_list(&manga.source_key, &chapter.source_key);
        let cell = {
            let mut lists = self.page_lists.lock().await;
            lists.retain(|_, (created, _)| created.elapsed() < PAGE_LIST_TTL);
            let (_, cell) = lists
                .entry(chapter.id)
                .or_insert_with(|| (Instant::now(), Arc::default()));
            Arc::clone(cell)
        };
        let pages = cell.get_or_try_init(fetch).await?.clone();
        if pages.is_empty() {
            self.page_lists.lock().await.remove(&chapter.id);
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
        let pages = self.page_list(&src, &manga, &chapter).await?;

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
            .await;
        if payload.is_err() {
            // The signed URLs may have expired: fetch a new list on the next try.
            self.page_lists.lock().await.remove(&chapter.id);
        }
        let payload = payload?;

        if manga.source_slug.as_str() != "local" {
            let _ = self.page_cache.put(&cache_key, &payload.bytes).await;
        }

        if track_progress {
            self.record_streamed_progress(&chapter, page_index, Some(total))
                .await;
        }

        Ok(payload)
    }

    pub async fn stream_chapter_page_transformed(
        &self,
        chapter_id: ChapterId,
        page_index: u32,
        track_progress: bool,
        transform: ImageTransform,
    ) -> DomainResult<MediaPayload> {
        let raw = self
            .stream_chapter_page(chapter_id, page_index, track_progress)
            .await?;
        self.transcoder.apply(raw, transform).await
    }

    /// Opens a downloaded CBZ for streaming: file name, open file and size in bytes.
    pub async fn open_downloaded_cbz(
        &self,
        chapter_id: ChapterId,
    ) -> DomainResult<(String, tokio::fs::File, u64)> {
        let chapter = self.db.get_chapter(chapter_id).await?;
        let rel = chapter.archive_rel_path.ok_or_else(|| {
            DomainError::NotFound(format!("chapter {chapter_id} is not downloaded"))
        })?;
        let path = self.archive.resolve_download_path(&rel)?;
        let file_name = path.file_name().map_or_else(
            || format!("chapter_{chapter_id}.cbz"),
            |n| n.to_string_lossy().into_owned(),
        );
        let missing = |e: std::io::Error| {
            DomainError::NotFound(format!("downloaded CBZ file missing on disk: {e}"))
        };
        let file = tokio::fs::File::open(&path).await.map_err(missing)?;
        let size = file.metadata().await.map_err(missing)?.len();
        Ok((file_name, file, size))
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
        if completed {
            self.after_chapter_read(chapter).await;
        }
    }

    // -------------------------------------------------------------------------
    // `.tachibk` Backups & External Progress Trackers
    // -------------------------------------------------------------------------

    pub async fn export_backup_bytes(&self) -> DomainResult<Vec<u8>> {
        self.backup_mgr.export_bytes(&self.db).await
    }

    pub async fn create_backup_snapshot(&self) -> DomainResult<BackupFileInfo> {
        let info = self.backup_mgr.create_snapshot_on_disk(&self.db).await?;
        self.emit(DomainEvent::BackupCreated {
            filename: info.filename.clone(),
            size_bytes: info.size_bytes,
        });
        Ok(info)
    }

    pub async fn list_backup_snapshots(&self) -> DomainResult<Vec<BackupFileInfo>> {
        self.backup_mgr.list_snapshots().await
    }

    pub async fn read_backup_snapshot(&self, filename: &str) -> DomainResult<Vec<u8>> {
        self.backup_mgr.read_snapshot_bytes(filename).await
    }

    pub async fn import_backup_bytes(&self, payload: &[u8]) -> DomainResult<BackupImportReport> {
        self.backup_mgr.import_bytes(&self.db, payload).await
    }

    pub async fn list_tracker_accounts(&self) -> DomainResult<Vec<TrackerAccountInfo>> {
        self.trackers.list_accounts(&self.db).await
    }

    pub fn begin_tracker_oauth(
        &self,
        tracker_id: &str,
        req: &OAuthAuthorizeRequest,
    ) -> DomainResult<OAuthAuthorizeResponse> {
        self.trackers.begin_oauth(tracker_id, req)
    }

    pub async fn complete_tracker_oauth(
        &self,
        tracker_id: &str,
        code: &str,
        state: &str,
    ) -> DomainResult<TrackerAccountInfo> {
        let info = self
            .trackers
            .complete_oauth(&self.db, tracker_id, code, state)
            .await?;
        self.tracker_wake.notify_one();
        Ok(info)
    }

    pub async fn list_entity_meta(
        &self,
        entity_kind: &str,
        entity_id: i64,
    ) -> DomainResult<Vec<(String, String)>> {
        self.db.list_entity_meta(entity_kind, entity_id).await
    }

    pub async fn set_entity_meta(
        &self,
        entity_kind: &str,
        entity_id: i64,
        key: &str,
        value: &str,
    ) -> DomainResult<()> {
        self.db
            .set_entity_meta(entity_kind, entity_id, key, value)
            .await
    }

    pub async fn delete_entity_meta(
        &self,
        entity_kind: &str,
        entity_id: i64,
        key: &str,
    ) -> DomainResult<()> {
        self.db
            .delete_entity_meta(entity_kind, entity_id, key)
            .await
    }

    pub async fn get_setting_json(&self, key: &str) -> DomainResult<Option<serde_json::Value>> {
        self.db.get_setting_json(key).await
    }

    pub async fn put_setting_json(&self, key: &str, val: &serde_json::Value) -> DomainResult<()> {
        self.db.put_setting_json(key, val).await
    }

    pub async fn store_auth_session(
        &self,
        token_hash_hex: &str,
        cred_fingerprint_hex: &str,
        expires_at: u64,
    ) -> DomainResult<()> {
        self.db
            .store_auth_session(token_hash_hex, cred_fingerprint_hex, expires_at)
            .await
    }

    pub async fn verify_auth_session(
        &self,
        token_hash_hex: &str,
        cred_fingerprint_hex: &str,
    ) -> DomainResult<Option<u64>> {
        self.db
            .verify_auth_session(token_hash_hex, cred_fingerprint_hex)
            .await
    }

    pub async fn renew_auth_session(
        &self,
        token_hash_hex: &str,
        cred_fingerprint_hex: &str,
        new_expires_at: u64,
    ) -> DomainResult<bool> {
        self.db
            .renew_auth_session(token_hash_hex, cred_fingerprint_hex, new_expires_at)
            .await
    }

    pub async fn revoke_auth_session(&self, token_hash_hex: &str) -> DomainResult<()> {
        self.db.delete_auth_session(token_hash_hex).await
    }

    pub async fn revoke_all_auth_sessions(&self) -> DomainResult<u64> {
        self.db.delete_all_auth_sessions().await
    }

    pub async fn connect_tracker_account(
        &self,
        tracker_id: &str,
        username: Option<&str>,
        access_token: &str,
    ) -> DomainResult<()> {
        self.trackers
            .connect_account(&self.db, tracker_id, username, access_token)
            .await?;
        self.tracker_wake.notify_one();
        Ok(())
    }

    pub async fn disconnect_tracker_account(&self, tracker_id: &str) -> DomainResult<()> {
        self.trackers.disconnect_account(&self.db, tracker_id).await
    }

    pub async fn search_tracker(
        &self,
        tracker_id: &str,
        query: &str,
    ) -> DomainResult<Vec<TrackerSearchItem>> {
        self.trackers.search(&self.db, tracker_id, query).await
    }

    pub async fn list_manga_tracks(&self, manga_id: MangaId) -> DomainResult<Vec<MangaTrack>> {
        self.db.ensure_manga_exists(manga_id).await?;
        self.db.list_manga_tracks(manga_id).await
    }

    pub async fn bind_manga_track(
        &self,
        manga_id: MangaId,
        input: &UpsertMangaTrack,
    ) -> DomainResult<MangaTrack> {
        let track = self.trackers.bind_track(&self.db, manga_id, input).await?;
        self.tracker_wake.notify_one();
        Ok(track)
    }

    pub async fn unbind_manga_track(
        &self,
        manga_id: MangaId,
        tracker_id: &str,
    ) -> DomainResult<()> {
        self.db.delete_manga_track(manga_id, tracker_id).await
    }

    pub async fn pull_manga_tracks(
        &self,
        manga_id: MangaId,
        mark_chapters_read: bool,
    ) -> DomainResult<TrackerPullReport> {
        let (report, synced) = self
            .trackers
            .pull_manga_tracks(&self.db, manga_id, mark_chapters_read)
            .await?;
        for (mid, tracker_id, last_chapter_read) in synced {
            self.emit(DomainEvent::TrackerSynced {
                manga_id: mid,
                tracker_id,
                last_chapter_read,
            });
        }
        if self.delete_after_read
            && report.chapters_marked_read > 0
            && let Ok(chapters) = self.db.list_chapters(manga_id).await
        {
            for ch in chapters {
                if ch.is_read
                    && ch.is_downloaded
                    && let Err(err) = self.delete_chapter_download(ch.id).await
                {
                    warn!(chapter_id = ch.id.get(), error = %err, "delete_after_read after tracker pull failed");
                }
            }
        }
        Ok(report)
    }

    pub async fn flush_tracker_outbox(&self) -> DomainResult<usize> {
        let synced = self.trackers.flush_pending_outbox(&self.db).await?;
        let count = synced.len();
        for (manga_id, tracker_id, last_chapter_read) in synced {
            self.emit(DomainEvent::TrackerSynced {
                manga_id,
                tracker_id,
                last_chapter_read,
            });
        }
        Ok(count)
    }

    async fn tracker_outbox_loop(self: Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let _ = self.flush_tracker_outbox().await;

            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                () = self.tracker_wake.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(60)) => {}
            }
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

    pub async fn clear_downloads(&self) -> DomainResult<u64> {
        self.db.clear_download_queue().await
    }

    pub async fn reorder_download(
        &self,
        job_id: DownloadJobId,
        priority: i64,
    ) -> DomainResult<DownloadJob> {
        self.db.reorder_download_job(job_id, priority).await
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
                match self
                    .db
                    .claim_next_download_job(self.max_concurrent_per_source)
                    .await
                {
                    Ok(Some(job)) => {
                        tokio::select! {
                            res = self.execute_download_job(&job) => {
                                if let Err(err) = res {
                                    self.record_failed_download(worker_idx, &job, &err).await;
                                }
                                // Freeing a per-source slot allows sibling workers to claim the next job.
                                self.download_wake.notify_waiters();
                            }
                            // The job stays `downloading`; the next start queues it again.
                            () = async { let _ = shutdown_rx.wait_for(|stop| *stop).await; } => break,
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

    async fn record_failed_download(&self, worker: usize, job: &DownloadJob, err: &DomainError) {
        let msg = err.to_string();
        let event = match self.db.fail_download_job(job.id, &msg).await {
            Ok(None) => {
                info!(job_id = job.id.get(), "download job cancelled");
                return;
            }
            Ok(Some(DownloadState::Queued)) => DomainEvent::DownloadQueued {
                job_id: job.id,
                chapter_id: job.chapter_id,
            },
            _ => DomainEvent::DownloadFailed {
                job_id: job.id,
                chapter_id: job.chapter_id,
                error: msg,
            },
        };
        warn!(
            worker,
            job_id = job.id.get(),
            chapter_id = job.chapter_id.get(),
            error = %err,
            "download attempt failed"
        );
        self.emit(event);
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

        let comic_info = maintenance::build_chapter_comic_info(manga, chapter, total);

        let size_bytes = self
            .archive
            .write_cbz_atomic(job.id.get(), &rel_cbz, comic_info, staged)
            .await?;

        if let Err(err) = self
            .db
            .complete_download_job(job.id, job.chapter_id, &rel_cbz, size_bytes, total)
            .await
        {
            // Cancelled while packaging: do not leave a file nobody knows about.
            let _ = self.archive.delete_download(&rel_cbz).await;
            return Err(err);
        }

        self.emit(DomainEvent::DownloadCompleted {
            job_id: job.id,
            chapter_id: job.chapter_id,
        });

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tachirust_domain::{
        ContentRating, DriverKind, MangaDetails, PublicationStatus, RemoteChapter, SourceSlug,
    };
    use tachirust_net::NetworkConfig;

    #[tokio::test]
    #[ignore = "manual performance micro-benchmark"]
    async fn benchmark_library_batch_and_backup_hot_paths() {
        let Ok(temp_src) = tempfile::tempdir() else {
            panic!("test setup failed: temp_src")
        };
        let Ok(paths_src) = DataPaths::initialize(temp_src.path()).await else {
            panic!("test setup failed: paths_src")
        };
        let Ok(http) = HardenedHttpClient::new(NetworkConfig::default()) else {
            panic!("test setup failed: http")
        };
        let Ok(engine) = AppEngine::start(
            paths_src,
            EngineConfig::default(),
            SourceRegistry::new(),
            http.clone(),
        )
        .await
        else {
            panic!("test setup failed: engine")
        };
        engine.pause_downloads();

        let Ok(slug) = SourceSlug::parse("wasm.benchsrc") else {
            panic!("test setup failed: slug")
        };
        let src = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::WasmWit,
            name: "Benchmark Source".to_owned(),
            lang: "en".to_owned(),
            version: 1,
            base_url: None,
            content_rating: ContentRating::Safe,
            supports_latest: true,
        };
        assert!(engine.db.upsert_source(&src).await.is_ok());

        let Ok(cat_a) = engine
            .create_category(&CreateCategory {
                name: "Action".to_owned(),
                is_default: false,
                include_update: true,
                auto_download: false,
            })
            .await
        else {
            panic!("test setup failed: cat_a")
        };

        let mut all_chapter_ids = Vec::with_capacity(3_000);
        for m_idx in 0..150 {
            let Ok(manga) = engine
                .db
                .upsert_manga(
                    &src,
                    &MangaDetails {
                        source_key: format!("/series/{m_idx}"),
                        title: format!("Benchmark Manga {m_idx:03}"),
                        author: Some("Author".to_owned()),
                        artist: None,
                        description: Some("Benchmark entry".to_owned()),
                        genres: vec!["Action".to_owned(), "Sci-Fi".to_owned()],
                        status: PublicationStatus::Ongoing,
                        cover_url: None,
                    },
                    true,
                )
                .await
            else {
                panic!("test setup failed: manga")
            };
            assert!(
                engine
                    .db
                    .set_manga_categories(manga.id, &[cat_a.id])
                    .await
                    .is_ok()
            );
            let remote_chs: Vec<RemoteChapter> = (1..=20)
                .map(|c_idx| RemoteChapter {
                    source_key: format!("/series/{m_idx}/ch/{c_idx}"),
                    url: None,
                    title: format!("Chapter {c_idx}"),
                    chapter_number: Some(f64::from(c_idx)),
                    volume_number: None,
                    scanlator: None,
                    uploaded_at: Some(1_700_000_000 + i64::from(c_idx)),
                })
                .collect();
            let Ok(synced) = engine.db.sync_chapters(manga.id, &remote_chs).await else {
                panic!("test setup failed: synced")
            };
            for ch in &synced {
                all_chapter_ids.push(ch.id);
            }
            assert!(
                engine
                    .db
                    .upsert_manga_track(
                        manga.id,
                        &UpsertMangaTrack {
                            tracker_id: "anilist".to_owned(),
                            remote_id: format!("{}", 10_000 + m_idx),
                            remote_url: None,
                            title: manga.title.clone(),
                            last_chapter_read: 0.0,
                            total_chapters: 20,
                            status: 1,
                            score: 8.0,
                        },
                        false,
                    )
                    .await
                    .is_ok()
            );
        }

        assert!(
            engine
                .enqueue_downloads(&all_chapter_ids[..500])
                .await
                .is_ok()
        );

        let t_health = Instant::now();
        for _ in 0..100 {
            let Ok(h) = engine.health().await else {
                panic!("test setup failed: h")
            };
            assert_eq!(h.queued_downloads, 500);
        }
        let health_ms = t_health.elapsed().as_secs_f64() * 1000.0;

        let t_batch = Instant::now();
        let Ok(updated) = engine
            .batch_update_chapters(&all_chapter_ids, Some(true), Some(true))
            .await
        else {
            panic!("test setup failed: updated")
        };
        let batch_ms = t_batch.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(updated, 3_000);

        let t_export = Instant::now();
        let Ok(backup_bytes) = engine.export_backup_bytes().await else {
            panic!("test setup failed: backup_bytes")
        };
        let export_ms = t_export.elapsed().as_secs_f64() * 1000.0;

        let Ok(temp_dst) = tempfile::tempdir() else {
            panic!("test setup failed: temp_dst")
        };
        let Ok(paths_dst) = DataPaths::initialize(temp_dst.path()).await else {
            panic!("test setup failed: paths_dst")
        };
        let Ok(dst_engine) = AppEngine::start(
            paths_dst,
            EngineConfig::default(),
            SourceRegistry::new(),
            http,
        )
        .await
        else {
            panic!("test setup failed: dst_engine")
        };

        let t_import = Instant::now();
        let Ok(report) = dst_engine.import_backup_bytes(&backup_bytes).await else {
            panic!("test setup failed: report")
        };
        let import_ms = t_import.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(report.mangas_restored, 150);
        assert_eq!(report.chapters_merged, 3_000);
        assert_eq!(report.tracks_restored, 150);

        let t_sort = Instant::now();
        for sort_by in [
            tachirust_domain::MangaSortField::UnreadCount,
            tachirust_domain::MangaSortField::LastRead,
            tachirust_domain::MangaSortField::LatestUpload,
        ] {
            for _ in 0..20 {
                let Ok(page) = engine
                    .list_mangas(&MangaFilter {
                        in_library: Some(true),
                        sort_by: Some(sort_by),
                        sort_desc: true,
                        limit: Some(25),
                        ..MangaFilter::default()
                    })
                    .await
                else {
                    panic!("test setup failed: page")
                };
                assert_eq!(page.len(), 25);
            }
        }
        let sort_60x_ms = t_sort.elapsed().as_secs_f64() * 1000.0;

        println!(
            "BENCH_METRICS health_100x_ms={health_ms:.2} sort_60x_ms={sort_60x_ms:.2} batch_mark_3000_ms={batch_ms:.2} export_150m_3000c_ms={export_ms:.2} import_150m_3000c_ms={import_ms:.2}"
        );

        engine.shutdown().await;
        dst_engine.shutdown().await;
    }
}
