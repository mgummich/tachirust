//! Scheduled & manual library updater with smart skip policies and auto-download triggers.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::warn;

use tachirust_domain::{
    Category, CategoryId, ChapterId, DomainError, DomainEvent, DomainResult, Manga, MangaFilter,
    PublicationStatus, UpdateStrategy, UpdaterStatus,
};

use crate::AppEngine;

#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    /// Background refresh interval in seconds (`0` = manual trigger only).
    pub interval_secs: u64,
    pub skip_completed: bool,
    pub skip_unread: bool,
    pub skip_unstarted: bool,
    pub auto_download_new_chapters: bool,
}

impl Default for UpdaterConfig {
    fn default() -> Self {
        Self {
            interval_secs: 0,
            skip_completed: true,
            skip_unread: false,
            skip_unstarted: false,
            auto_download_new_chapters: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UpdaterProgressState {
    pub(crate) running: bool,
    pub(crate) total: usize,
    pub(crate) completed: usize,
    pub(crate) new_chapters_found: usize,
    pub(crate) last_finished_at: Option<i64>,
}

impl UpdaterProgressState {
    pub(crate) const fn to_status(&self) -> UpdaterStatus {
        UpdaterStatus {
            running: self.running,
            total: self.total,
            completed: self.completed,
            new_chapters_found: self.new_chapters_found,
            last_finished_at: self.last_finished_at,
        }
    }
}

impl AppEngine {
    pub async fn updater_status(&self) -> UpdaterStatus {
        self.updater_state.lock().await.to_status()
    }

    /// Refreshes eligible library mangas (globally or for a single category), applying skip rules
    /// and auto-downloading newly discovered chapters when configured.
    pub async fn run_library_update(
        self: &Arc<Self>,
        category_id: Option<CategoryId>,
    ) -> DomainResult<UpdaterStatus> {
        {
            let mut guard = self.updater_state.lock().await;
            if guard.running {
                return Ok(guard.to_status());
            }
            guard.running = true;
            guard.total = 0;
            guard.completed = 0;
            guard.new_chapters_found = 0;
        }

        // Own task: a caller that goes away (closed browser tab) must not stop the run half-way
        // and leave `running` set forever.
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let result = engine.update_eligible_mangas(category_id).await;
            let mut guard = engine.updater_state.lock().await;
            guard.running = false;
            if let Ok((refreshed_mangas, new_chapters)) = result {
                guard.last_finished_at = Some(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64,
                );
                engine.emit(DomainEvent::UpdaterCompleted {
                    refreshed_mangas,
                    new_chapters,
                });
            }
            result.map(|_| guard.to_status())
        })
        .await
        .map_err(|e| DomainError::Internal(format!("library update task failed: {e}")))?
    }

    /// Returns how many mangas were processed and how many new chapters they had.
    async fn update_eligible_mangas(
        &self,
        category_id: Option<CategoryId>,
    ) -> DomainResult<(usize, usize)> {
        let categories = self.db.list_categories().await?;
        let cat_map: HashMap<CategoryId, Category> =
            categories.into_iter().map(|c| (c.id, c)).collect();

        let all_lib = self
            .db
            .list_mangas(&MangaFilter {
                in_library: Some(true),
                category_id: category_id.map(CategoryId::get),
                ..MangaFilter::default()
            })
            .await?;

        let eligible: Vec<Manga> = all_lib
            .into_iter()
            .filter(|m| should_update_manga(m, category_id, &cat_map, &self.updater_cfg))
            .collect();

        let total = eligible.len();
        {
            let mut guard = self.updater_state.lock().await;
            guard.total = total;
        }
        self.emit(DomainEvent::UpdaterStarted {
            total_mangas: total,
        });

        let mut total_new_chapters = 0_usize;

        let mut processed = 0_usize;
        for (idx, manga) in eligible.into_iter().enumerate() {
            if self.is_shutting_down() {
                break;
            }
            let prev_ids: HashSet<ChapterId> = self
                .db
                .list_chapters(manga.id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|c| c.id)
                .collect();

            let mut manga_new = 0_usize;
            match self.refresh_manga(manga.id).await {
                Ok(_) => {
                    if let Ok(after) = self.db.list_chapters(manga.id).await {
                        let new_cids: Vec<ChapterId> = after
                            .into_iter()
                            .filter(|c| !prev_ids.contains(&c.id) && !c.is_read && !c.is_downloaded)
                            .map(|c| c.id)
                            .collect();
                        manga_new = new_cids.len();
                        total_new_chapters = total_new_chapters.saturating_add(manga_new);

                        let cat_auto_dl = manga
                            .category_ids
                            .iter()
                            .any(|cid| cat_map.get(cid).is_some_and(|c| c.auto_download));
                        if !new_cids.is_empty()
                            && (self.updater_cfg.auto_download_new_chapters || cat_auto_dl)
                        {
                            let _ = self.enqueue_downloads(&new_cids).await;
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        manga_id = manga.id.get(),
                        title = %manga.title,
                        error = %err,
                        "library updater skipped failed manga refresh"
                    );
                }
            }

            let done = idx + 1;
            processed = done;
            {
                let mut guard = self.updater_state.lock().await;
                guard.completed = done;
                guard.new_chapters_found = total_new_chapters;
            }
            self.emit(DomainEvent::UpdaterProgress {
                done,
                total,
                manga_id: manga.id,
                new_chapters: manga_new,
            });
        }

        Ok((processed, total_new_chapters))
    }
}

fn should_update_manga(
    manga: &Manga,
    explicit_cat: Option<CategoryId>,
    cat_map: &HashMap<CategoryId, Category>,
    cfg: &UpdaterConfig,
) -> bool {
    if manga.source_slug.as_str().starts_with("unmapped.") {
        return false;
    }
    if manga.update_strategy == UpdateStrategy::OnlyFetchOnce
        && manga.chapters_last_fetched_at.is_some()
    {
        return false;
    }
    if cfg.skip_completed && manga.status == PublicationStatus::Completed {
        return false;
    }
    if cfg.skip_unread && manga.unread_count > 0 {
        return false;
    }
    if cfg.skip_unstarted && manga.chapter_count > 0 && manga.unread_count == manga.chapter_count {
        return false;
    }
    // During global updates, skip mangas assigned exclusively to excluded categories.
    if explicit_cat.is_none() && !manga.category_ids.is_empty() {
        let any_included = manga
            .category_ids
            .iter()
            .any(|cid| cat_map.get(cid).is_none_or(|c| c.include_update));
        if !any_included {
            return false;
        }
    }
    true
}
