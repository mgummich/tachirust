//! GraphQL `QueryRoot`, `MutationRoot`, and `SubscriptionRoot` backed purely by `tachirust-engine`.

use std::collections::HashSet;
use std::sync::Arc;

use async_graphql::{Context, Object, Result as GqlResult, Subscription};
use futures_util::{Stream, StreamExt};
use tokio_stream::wrappers::BroadcastStream;

use tachirust_domain::{
    ChapterId, ChapterPatch, CreateCategory, DomainEvent, ListingKind, MangaFilter, MangaId,
    MangaPatch,
};
use tachirust_engine::AppEngine;

use crate::types::*;

pub struct QueryRoot;

#[Object(rename_fields = "camelCase")]
impl QueryRoot {
    async fn about_server(&self) -> AboutServerPayload {
        AboutServerPayload {
            name: "TachiRust".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            build_type: "Stable".to_owned(),
            build_time: LongString("0".to_owned()),
            github: "https://github.com/moreno/tachirust".to_owned(),
            discord: String::new(),
        }
    }

    async fn manga(&self, ctx: &Context<'_>, id: i32) -> GqlResult<MangaType> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let m = engine
            .get_manga(MangaId(i64::from(id)))
            .await
            .map_err(gql_err)?;
        Ok(MangaType::from(m))
    }

    async fn mangas(
        &self,
        ctx: &Context<'_>,
        condition: Option<MangaConditionInput>,
    ) -> GqlResult<MangaNodeList> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let cond = condition.unwrap_or_default();
        let list = engine
            .list_mangas(&MangaFilter {
                in_library: cond.in_library.or(Some(true)),
                category_id: cond.category_id.map(i64::from),
                query: cond.query,
                ..MangaFilter::default()
            })
            .await
            .map_err(gql_err)?;
        Ok(MangaNodeList::from_vec(list))
    }

    async fn chapter(&self, ctx: &Context<'_>, id: i32) -> GqlResult<ChapterType> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let c = engine
            .get_chapter(ChapterId(i64::from(id)))
            .await
            .map_err(gql_err)?;
        Ok(ChapterType::from(c))
    }

    async fn chapters(
        &self,
        ctx: &Context<'_>,
        condition: ChapterConditionInput,
    ) -> GqlResult<ChapterNodeList> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let mut list = engine
            .list_chapters(MangaId(i64::from(condition.manga_id)))
            .await
            .map_err(gql_err)?;

        if let Some(r) = condition.is_read {
            list.retain(|c| c.is_read == r);
        }
        if let Some(d) = condition.is_downloaded {
            list.retain(|c| c.is_downloaded == d);
        }
        if let Some(b) = condition.is_bookmarked {
            list.retain(|c| c.is_bookmarked == b);
        }

        Ok(ChapterNodeList::from_vec(list))
    }

    async fn categories(&self, ctx: &Context<'_>) -> GqlResult<CategoryNodeList> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let list = engine.list_categories().await.map_err(gql_err)?;
        Ok(CategoryNodeList::from_vec(list))
    }

    async fn source(&self, ctx: &Context<'_>, id: LongString) -> GqlResult<SourceType> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let desc = engine.find_source_descriptor(&id.0).map_err(gql_err)?;
        Ok(SourceType::from(desc))
    }

    async fn sources(&self, ctx: &Context<'_>) -> GqlResult<SourceNodeList> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let nodes: Vec<SourceType> = engine
            .list_sources()
            .map_err(gql_err)?
            .into_iter()
            .map(SourceType::from)
            .collect();
        let total_count = nodes.len();
        Ok(SourceNodeList {
            nodes,
            total_count,
            page_info: PageInfo::default(),
        })
    }

    async fn extensions(&self, ctx: &Context<'_>) -> GqlResult<ExtensionNodeList> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let installed = engine.list_sources().map_err(gql_err)?;
        let remote = engine.fetch_plugin_catalog().await.unwrap_or_default();

        let mut seen = HashSet::new();
        let mut nodes = Vec::new();

        for r in &remote {
            seen.insert(r.slug.to_string());
            nodes.push(ExtensionType::from_remote(r));
        }
        for d in &installed {
            if !seen.contains(d.slug.as_str()) {
                nodes.push(ExtensionType::from_installed(d));
            }
        }

        let total_count = nodes.len();
        Ok(ExtensionNodeList {
            nodes,
            total_count,
            page_info: PageInfo::default(),
        })
    }

    async fn download_status(&self, ctx: &Context<'_>) -> GqlResult<DownloadStatus> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        current_download_status(engine).await
    }

    async fn trackers(&self, ctx: &Context<'_>) -> GqlResult<TrackerNodeList> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let accounts = engine.list_tracker_accounts().await.map_err(gql_err)?;
        let nodes: Vec<TrackerType> = accounts
            .into_iter()
            .map(|a| TrackerType {
                id: a.sync_id,
                name: a.name,
                icon: "/favicon.svg",
                is_logged_in: a.connected,
            })
            .collect();
        let total_count = nodes.len();
        Ok(TrackerNodeList {
            nodes,
            total_count,
            page_info: PageInfo::default(),
        })
    }
}

pub struct MutationRoot;

#[Object(rename_fields = "camelCase")]
impl MutationRoot {
    async fn fetch_source_manga(
        &self,
        ctx: &Context<'_>,
        input: FetchSourceMangaInput,
    ) -> GqlResult<FetchSourceMangaPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let page = u32::try_from(input.page.max(1)).unwrap_or(1);
        let listing = match input.kind {
            FetchSourceMangaType::Popular => Some(ListingKind::Popular),
            FetchSourceMangaType::Latest => Some(ListingKind::Latest),
            FetchSourceMangaType::Search => None,
        };

        let (mangas, has_next_page) = engine
            .browse_and_persist_catalog(&input.source.0, listing, input.query.as_deref(), &[], page)
            .await
            .map_err(gql_err)?;

        Ok(FetchSourceMangaPayload {
            client_mutation_id: input.client_mutation_id,
            mangas: mangas.into_iter().map(MangaType::from).collect(),
            has_next_page,
        })
    }

    async fn fetch_manga(
        &self,
        ctx: &Context<'_>,
        input: FetchMangaInput,
    ) -> GqlResult<FetchMangaPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let m = engine
            .refresh_manga(MangaId(i64::from(input.id)))
            .await
            .map_err(gql_err)?;
        Ok(FetchMangaPayload {
            client_mutation_id: input.client_mutation_id,
            manga: MangaType::from(m),
        })
    }

    async fn fetch_chapters(
        &self,
        ctx: &Context<'_>,
        input: FetchChaptersInput,
    ) -> GqlResult<FetchChaptersPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let mid = MangaId(i64::from(input.manga_id));
        let _ = engine.refresh_manga(mid).await.map_err(gql_err)?;
        let chs = engine.list_chapters(mid).await.map_err(gql_err)?;
        Ok(FetchChaptersPayload {
            client_mutation_id: input.client_mutation_id,
            chapters: chs.into_iter().map(ChapterType::from).collect(),
        })
    }

    async fn fetch_manga_and_chapters(
        &self,
        ctx: &Context<'_>,
        input: FetchMangaInput,
    ) -> GqlResult<FetchMangaAndChaptersPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let mid = MangaId(i64::from(input.id));
        let m = engine.refresh_manga(mid).await.map_err(gql_err)?;
        let chs = engine.list_chapters(mid).await.map_err(gql_err)?;
        Ok(FetchMangaAndChaptersPayload {
            client_mutation_id: input.client_mutation_id,
            manga: MangaType::from(m),
            chapters: chs.into_iter().map(ChapterType::from).collect(),
        })
    }

    async fn fetch_chapter_pages(
        &self,
        ctx: &Context<'_>,
        input: FetchChapterPagesInput,
    ) -> GqlResult<FetchChapterPagesPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let cid = ChapterId(i64::from(input.chapter_id));
        let page_refs = engine.resolve_chapter_pages(cid).await.map_err(gql_err)?;
        let ch = engine.get_chapter(cid).await.map_err(gql_err)?;
        let pages = page_refs
            .into_iter()
            .map(|p| format!("/api/v1/chapters/{}/pages/{}", cid.get(), p.index))
            .collect();

        Ok(FetchChapterPagesPayload {
            client_mutation_id: input.client_mutation_id,
            chapter: ChapterType::from(ch),
            pages,
        })
    }

    async fn update_manga(
        &self,
        ctx: &Context<'_>,
        input: UpdateMangaInput,
    ) -> GqlResult<UpdateMangaPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let m = engine
            .patch_manga(
                MangaId(i64::from(input.id)),
                &MangaPatch {
                    in_library: input.patch.in_library,
                    ..MangaPatch::default()
                },
            )
            .await
            .map_err(gql_err)?;

        Ok(UpdateMangaPayload {
            client_mutation_id: input.client_mutation_id,
            manga: MangaType::from(m),
        })
    }

    async fn update_chapter(
        &self,
        ctx: &Context<'_>,
        input: UpdateChapterInput,
    ) -> GqlResult<UpdateChapterPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let ch = engine
            .patch_chapter(
                ChapterId(i64::from(input.id)),
                &ChapterPatch {
                    is_read: input.patch.is_read,
                    is_bookmarked: input.patch.is_bookmarked,
                    last_page_read: input
                        .patch
                        .last_page_read
                        .and_then(|v| u32::try_from(v.max(0)).ok()),
                },
            )
            .await
            .map_err(gql_err)?;

        Ok(UpdateChapterPayload {
            client_mutation_id: input.client_mutation_id,
            chapter: ChapterType::from(ch),
        })
    }

    async fn update_chapters(
        &self,
        ctx: &Context<'_>,
        input: UpdateChaptersInput,
    ) -> GqlResult<UpdateChaptersPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let cids: Vec<ChapterId> = input
            .ids
            .iter()
            .map(|&id| ChapterId(i64::from(id)))
            .collect();
        let _ = engine
            .batch_update_chapters(&cids, input.patch.is_read, input.patch.is_bookmarked)
            .await
            .map_err(gql_err)?;

        let mut chapters = Vec::with_capacity(cids.len());
        for cid in cids {
            if let Ok(ch) = engine.get_chapter(cid).await {
                chapters.push(ChapterType::from(ch));
            }
        }

        Ok(UpdateChaptersPayload {
            client_mutation_id: input.client_mutation_id,
            chapters,
        })
    }

    async fn create_category(
        &self,
        ctx: &Context<'_>,
        input: CreateCategoryInput,
    ) -> GqlResult<CreateCategoryPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let cat = engine
            .create_category(&CreateCategory {
                name: input.name,
                is_default: input.default.unwrap_or(false),
                include_update: true,
                auto_download: false,
            })
            .await
            .map_err(gql_err)?;
        Ok(CreateCategoryPayload {
            client_mutation_id: input.client_mutation_id,
            category: CategoryType::from(cat),
        })
    }

    async fn enqueue_chapter_download(
        &self,
        ctx: &Context<'_>,
        input: EnqueueChapterDownloadInput,
    ) -> GqlResult<EnqueueChapterDownloadsPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let _ = engine
            .enqueue_downloads(&[ChapterId(i64::from(input.id))])
            .await
            .map_err(gql_err)?;
        Ok(EnqueueChapterDownloadsPayload {
            client_mutation_id: input.client_mutation_id,
            download_status: current_download_status(engine).await?,
        })
    }

    async fn enqueue_chapter_downloads(
        &self,
        ctx: &Context<'_>,
        input: EnqueueChapterDownloadsInput,
    ) -> GqlResult<EnqueueChapterDownloadsPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let cids: Vec<ChapterId> = input
            .ids
            .into_iter()
            .map(|id| ChapterId(i64::from(id)))
            .collect();
        let _ = engine.enqueue_downloads(&cids).await.map_err(gql_err)?;
        Ok(EnqueueChapterDownloadsPayload {
            client_mutation_id: input.client_mutation_id,
            download_status: current_download_status(engine).await?,
        })
    }

    async fn start_downloader(
        &self,
        ctx: &Context<'_>,
        input: Option<DownloaderControlInput>,
    ) -> GqlResult<EnqueueChapterDownloadsPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        engine.resume_downloads();
        Ok(EnqueueChapterDownloadsPayload {
            client_mutation_id: input.and_then(|i| i.client_mutation_id),
            download_status: current_download_status(engine).await?,
        })
    }

    async fn stop_downloader(
        &self,
        ctx: &Context<'_>,
        input: Option<DownloaderControlInput>,
    ) -> GqlResult<EnqueueChapterDownloadsPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        engine.pause_downloads();
        Ok(EnqueueChapterDownloadsPayload {
            client_mutation_id: input.and_then(|i| i.client_mutation_id),
            download_status: current_download_status(engine).await?,
        })
    }

    async fn update_library_manga(
        &self,
        ctx: &Context<'_>,
        input: Option<UpdateLibraryMangaInput>,
    ) -> GqlResult<UpdateLibraryStatusPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let inp = input.unwrap_or_default();
        let first_cat = inp
            .categories
            .as_ref()
            .and_then(|v| v.first().copied())
            .map(|c| tachirust_domain::CategoryId(i64::from(c)));
        let st = engine
            .run_library_update(first_cat)
            .await
            .map_err(gql_err)?;
        Ok(UpdateLibraryStatusPayload {
            client_mutation_id: inp.client_mutation_id,
            is_running: st.running,
            total: st.total,
            completed: st.completed,
        })
    }

    async fn create_backup(
        &self,
        ctx: &Context<'_>,
        input: Option<DownloaderControlInput>,
    ) -> GqlResult<CreateBackupPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let info = engine.create_backup_snapshot().await.map_err(gql_err)?;
        Ok(CreateBackupPayload {
            client_mutation_id: input.and_then(|i| i.client_mutation_id),
            url: format!("/api/v1/backups/{}", info.filename),
        })
    }

    async fn update_category(
        &self,
        ctx: &Context<'_>,
        input: UpdateCategoryInput,
    ) -> GqlResult<CreateCategoryPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let cat = engine
            .patch_category(
                tachirust_domain::CategoryId(i64::from(input.id)),
                &tachirust_domain::CategoryPatch {
                    name: input.patch.name,
                    sort_order: input.patch.order,
                    is_default: input.patch.default,
                    include_update: None,
                    auto_download: None,
                },
            )
            .await
            .map_err(gql_err)?;
        Ok(CreateCategoryPayload {
            client_mutation_id: input.client_mutation_id,
            category: CategoryType::from(cat),
        })
    }

    async fn delete_category(
        &self,
        ctx: &Context<'_>,
        input: DeleteCategoryInput,
    ) -> GqlResult<DeleteCategoryPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        engine
            .delete_category(tachirust_domain::CategoryId(i64::from(input.category_id)))
            .await
            .map_err(gql_err)?;
        Ok(DeleteCategoryPayload {
            client_mutation_id: input.client_mutation_id,
        })
    }

    async fn update_manga_categories(
        &self,
        ctx: &Context<'_>,
        input: UpdateMangaCategoriesInput,
    ) -> GqlResult<UpdateMangaPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let mid = MangaId(i64::from(input.id));
        let current = engine.get_manga(mid).await.map_err(gql_err)?;

        let mut set: Vec<tachirust_domain::CategoryId> =
            if input.patch.clear_categories.unwrap_or(false) {
                Vec::new()
            } else {
                current.category_ids
            };

        if let Some(rem) = input.patch.remove_from_categories {
            let rem_ids: Vec<tachirust_domain::CategoryId> = rem
                .into_iter()
                .map(|c| tachirust_domain::CategoryId(i64::from(c)))
                .collect();
            set.retain(|c| !rem_ids.contains(c));
        }
        if let Some(add) = input.patch.add_to_categories {
            for c in add {
                let cid = tachirust_domain::CategoryId(i64::from(c));
                if !set.contains(&cid) {
                    set.push(cid);
                }
            }
        }

        let updated = engine
            .set_manga_categories(mid, &set)
            .await
            .map_err(gql_err)?;
        Ok(UpdateMangaPayload {
            client_mutation_id: input.client_mutation_id,
            manga: MangaType::from(updated),
        })
    }

    async fn clear_downloader(
        &self,
        ctx: &Context<'_>,
        input: Option<DownloaderControlInput>,
    ) -> GqlResult<EnqueueChapterDownloadsPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let _ = engine.clear_downloads().await.map_err(gql_err)?;
        Ok(EnqueueChapterDownloadsPayload {
            client_mutation_id: input.and_then(|i| i.client_mutation_id),
            download_status: current_download_status(engine).await?,
        })
    }

    async fn delete_downloaded_chapter(
        &self,
        ctx: &Context<'_>,
        input: DeleteDownloadedChapterInput,
    ) -> GqlResult<UpdateChapterPayload> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let ch = engine
            .delete_chapter_download(ChapterId(i64::from(input.id)))
            .await
            .map_err(gql_err)?;
        Ok(UpdateChapterPayload {
            client_mutation_id: input.client_mutation_id,
            chapter: ChapterType::from(ch),
        })
    }
}

pub struct SubscriptionRoot;

#[Subscription(rename_fields = "camelCase")]
impl SubscriptionRoot {
    async fn download_changed(
        &self,
        ctx: &Context<'_>,
    ) -> futures_util::stream::BoxStream<'static, DownloadStatus> {
        let Some(engine) = ctx.data_opt::<Arc<AppEngine>>().cloned() else {
            return futures_util::stream::empty().boxed();
        };
        download_status_stream(engine).await.boxed()
    }

    async fn download_status_changed(
        &self,
        ctx: &Context<'_>,
    ) -> futures_util::stream::BoxStream<'static, DownloadStatus> {
        let Some(engine) = ctx.data_opt::<Arc<AppEngine>>().cloned() else {
            return futures_util::stream::empty().boxed();
        };
        download_status_stream(engine).await.boxed()
    }
}

async fn download_status_stream(engine: Arc<AppEngine>) -> impl Stream<Item = DownloadStatus> {
    let initial = current_download_status(&engine).await.ok();
    let rx = engine.subscribe_events();

    let updates = BroadcastStream::new(rx).filter_map(move |ev_res| {
        let eng = Arc::clone(&engine);
        async move {
            let ev = ev_res.ok()?;
            if matches!(
                ev,
                DomainEvent::DownloadQueued { .. }
                    | DomainEvent::DownloadProgress { .. }
                    | DomainEvent::DownloadCompleted { .. }
                    | DomainEvent::DownloadFailed { .. }
                    | DomainEvent::DownloadQueueState { .. }
            ) {
                current_download_status(&eng).await.ok()
            } else {
                None
            }
        }
    });

    futures_util::stream::iter(initial).chain(updates)
}

async fn current_download_status(engine: &AppEngine) -> GqlResult<DownloadStatus> {
    let jobs = engine.list_downloads().await.map_err(gql_err)?;
    let state = if engine.is_downloads_paused() {
        DownloaderState::Stopped
    } else {
        DownloaderState::Started
    };
    Ok(DownloadStatus {
        state,
        queue: jobs.into_iter().map(DownloadType::from).collect(),
    })
}

fn gql_err(err: tachirust_domain::DomainError) -> async_graphql::Error {
    async_graphql::Error::new(err.to_string())
}
