use std::convert::Infallible;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use base64::Engine;
use bytes::BytesMut;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio_stream::wrappers::BroadcastStream;

use tachirust_domain::{
    BackupFileInfo, BackupImportReport, Category, CategoryId, CategoryPatch, Chapter, ChapterId,
    ChapterPatch, CreateCategory, DeepUrlMatch, DomainError, DownloadJob, DownloadJobId,
    DriverKind, FilterValue, GlobalSearchRequest, GlobalSearchResponse, ImageTransform,
    ListingKind, MaintenanceGcOptions, MaintenanceGcReport, MaintenanceVerifyOptions,
    MaintenanceVerifyReport, Manga, MangaFilter, MangaId, MangaPage, MangaPatch, MangaSortField,
    MangaTrack, MediaPayload, OAuthAuthorizeRequest, OAuthAuthorizeResponse, OutputImageFormat,
    PageRef, PluginRepo, PublicationStatus, ReadingHistoryEntry, RemotePluginEntry, ServerHealth,
    SourceDescriptor, SourceFilterDescriptor, TrackerAccountInfo, TrackerPullReport,
    TrackerSearchItem, UpdaterStatus, UpsertMangaTrack,
};
use tachirust_engine::ExportedCbzStream;

use crate::auth::{
    ClientIp, DEFAULT_SESSION_TTL_SECS, IsHttpsRequest, SessionVerifyOutcome,
    extract_session_cookie, format_session_cookie,
};
use crate::{ApiError, ApiState};

const MIB: usize = 1024 * 1024;

pub(crate) fn router() -> Router<ApiState> {
    Router::new()
        .route("/health", get(get_health))
        .route("/health/live", get(get_liveness))
        .route("/openapi.json", get(crate::openapi::get_openapi_json))
        .route("/metrics", get(get_prometheus_metrics))
        .route("/history", get(get_reading_history))
        .route("/events", get(sse_events))
        .route("/auth/status", get(auth_status))
        .route("/auth/login", post(auth_login))
        .route("/auth/logout", post(auth_logout))
        .route("/auth/logout-all", post(auth_logout_all))
        .route("/sources", get(list_sources))
        .route(
            "/sources/search-all",
            get(search_all_sources_get).post(search_all_sources_post),
        )
        .route("/sources/lookup-url", post(lookup_source_url))
        .route("/sources/{slug}/filters", get(get_source_filters))
        .route("/sources/{slug}/icon", get(get_source_icon))
        .route(
            "/sources/{slug}/settings",
            get(get_source_settings).put(put_source_settings),
        )
        .route(
            "/sources/{slug}/settings/schema",
            get(get_source_settings_schema),
        )
        .route("/sources/{slug}/listings/{kind}", get(get_source_listing))
        .route(
            "/sources/{slug}/search",
            get(search_source).post(search_source_post),
        )
        .route("/sources/{slug}/import", post(import_source_manga))
        .route(
            "/plugins/repos",
            get(list_plugin_repos)
                .post(add_plugin_repo)
                .delete(remove_plugin_repo),
        )
        .route("/plugins/catalog", get(get_plugin_catalog))
        .route(
            "/plugins/install",
            // 16 MiB package, sent as base64
            post(install_plugin).layer(DefaultBodyLimit::max(24 * MIB)),
        )
        .route("/plugins/declarative", post(install_declarative_plugin))
        .route("/plugins/{slug}", delete(uninstall_plugin))
        .route("/mangas", get(list_mangas))
        .route("/mangas/{id}", get(get_manga).patch(patch_manga))
        .route("/mangas/{id}/refresh", post(refresh_manga))
        .route(
            "/mangas/{id}/cover",
            get(get_manga_cover)
                .put(upload_custom_manga_cover)
                .delete(reset_custom_manga_cover)
                .layer(DefaultBodyLimit::max(16 * MIB)),
        )
        .route("/mangas/{id}/categories", put(set_manga_categories))
        .route("/mangas/{id}/chapters", get(list_chapters))
        .route(
            "/mangas/{id}/chapters/{chapter_id}/read-previous",
            post(mark_previous_chapters_read),
        )
        .route(
            "/mangas/{id}/tracks",
            get(list_manga_tracks).put(bind_manga_track),
        )
        .route("/mangas/{id}/tracks/pull", post(pull_manga_tracks))
        .route(
            "/mangas/{id}/tracks/{tracker_id}",
            delete(unbind_manga_track),
        )
        .route("/chapters/batch", post(batch_chapters))
        .route("/chapters/{id}", get(get_chapter).patch(patch_chapter))
        .route("/chapters/{id}/cbz", get(export_chapter_cbz))
        .route("/chapters/{id}/pages", get(list_chapter_pages))
        .route("/chapters/{id}/pages/{index}", get(stream_chapter_page))
        .route("/chapters/{id}/download", delete(delete_chapter_download))
        .route("/maintenance/verify", post(run_maintenance_verify))
        .route("/maintenance/gc", post(run_maintenance_gc))
        .route("/categories", get(list_categories).post(create_category))
        .route(
            "/categories/{id}",
            patch(patch_category).delete(delete_category),
        )
        .route(
            "/downloads",
            get(list_downloads)
                .post(enqueue_downloads)
                .delete(clear_downloads),
        )
        .route("/downloads/pause", post(pause_downloads))
        .route("/downloads/resume", post(resume_downloads))
        .route(
            "/downloads/{job_id}",
            patch(reorder_download).delete(cancel_download),
        )
        .route("/downloads/{job_id}/retry", post(retry_download))
        .route("/updater/status", get(get_updater_status))
        .route("/updater/run", post(run_updater))
        .route("/backups", get(list_backups).post(create_backup))
        .route("/backups/export", get(export_backup))
        .route(
            "/backups/import",
            post(import_backup).layer(DefaultBodyLimit::max(64 * MIB)),
        )
        .route("/backups/{filename}", get(download_backup_snapshot))
        .route("/trackers", get(list_trackers))
        .route("/trackers/sync", post(sync_trackers))
        .route(
            "/trackers/{tracker_id}/account",
            put(connect_tracker).delete(disconnect_tracker),
        )
        .route(
            "/trackers/{tracker_id}/oauth/authorize",
            post(begin_tracker_oauth),
        )
        .route(
            "/trackers/{tracker_id}/oauth/callback",
            get(complete_tracker_oauth_get).post(complete_tracker_oauth_post),
        )
        .route("/trackers/{tracker_id}/search", get(search_tracker))
}

async fn get_health(State(state): State<ApiState>) -> Result<Json<ServerHealth>, ApiError> {
    Ok(Json(state.engine.health().await?))
}

#[derive(Debug, Serialize)]
struct LivenessResponse {
    status: &'static str,
}

async fn get_liveness() -> Json<LivenessResponse> {
    Json(LivenessResponse { status: "ok" })
}

async fn sse_events(
    State(state): State<ApiState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let rx = state.engine.subscribe_events();
    let mut shutdown = state.engine.shutdown_receiver();
    // Graceful shutdown waits for open responses, and this one would never end by itself.
    let stopped = async move {
        let _ = shutdown.wait_for(|stop| *stop).await;
    };
    let events = BroadcastStream::new(rx).take_until(Box::pin(stopped));
    let stream = events.filter_map(|msg| async move {
        let ev = msg.ok()?;
        let name = ev.event_name();
        let json = serde_json::to_string(&ev).ok()?;
        Some(Ok(Event::default().event(name).data(json)))
    });

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    )
}

async fn list_sources(
    State(state): State<ApiState>,
) -> Result<Json<Vec<SourceDescriptor>>, ApiError> {
    Ok(Json(state.engine.list_sources()?))
}

async fn get_source_filters(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<Json<Vec<SourceFilterDescriptor>>, ApiError> {
    Ok(Json(state.engine.source_filters(&slug)?))
}

async fn get_source_settings_schema(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(state.engine.source_settings_schema(&slug)?))
}

async fn get_source_icon(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some(payload) = state.engine.source_icon(&slug)? {
        return Ok(media_response(payload, &headers));
    }
    let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\">\
               <rect width=\"64\" height=\"64\" rx=\"14\" fill=\"#d95f2b\"/>\
               <text x=\"32\" y=\"42\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"28\" font-weight=\"bold\" fill=\"#fff\">TR</text>\
               </svg>";
    let mut resp = (StatusCode::OK, svg).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml; charset=utf-8"),
    );
    Ok(resp)
}

#[derive(Debug, Deserialize)]
struct LookupUrlBody {
    url: String,
    #[serde(default = "default_true")]
    import: bool,
}

async fn lookup_source_url(
    State(state): State<ApiState>,
    Json(body): Json<LookupUrlBody>,
) -> Result<Json<DeepUrlMatch>, ApiError> {
    Ok(Json(
        state.engine.lookup_deep_url(&body.url, body.import).await?,
    ))
}

#[derive(Debug, Deserialize)]
struct PageQuery {
    #[serde(default = "default_page")]
    page: u32,
}

const fn default_page() -> u32 {
    1
}

async fn get_source_listing(
    State(state): State<ApiState>,
    Path((slug, kind_raw)): Path<(String, String)>,
    Query(q): Query<PageQuery>,
) -> Result<Json<MangaPage>, ApiError> {
    let kind = match kind_raw.as_str() {
        "popular" => ListingKind::Popular,
        "latest" => ListingKind::Latest,
        other => {
            return Err(ApiError(DomainError::Validation(format!(
                "unknown listing kind '{other}' (expected 'popular' or 'latest')"
            ))));
        }
    };
    Ok(Json(
        state.engine.source_listing(&slug, kind, q.page).await?,
    ))
}

#[derive(Debug, Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default = "default_page")]
    page: u32,
    filters: Option<String>,
}

async fn search_source(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<MangaPage>, ApiError> {
    let parsed_filters: Vec<FilterValue> = match query.filters.as_deref() {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(raw).map_err(|e| {
            ApiError(DomainError::Validation(format!(
                "invalid filters JSON query param: {e}"
            )))
        })?,
        _ => Vec::new(),
    };
    Ok(Json(
        state
            .engine
            .source_search(&slug, &query.q, &parsed_filters, query.page)
            .await?,
    ))
}

#[derive(Debug, Deserialize)]
struct SearchPostBody {
    #[serde(default)]
    q: String,
    #[serde(default = "default_page")]
    page: u32,
    #[serde(default)]
    filters: Vec<FilterValue>,
}

async fn search_source_post(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    Json(body): Json<SearchPostBody>,
) -> Result<Json<MangaPage>, ApiError> {
    Ok(Json(
        state
            .engine
            .source_search(&slug, &body.q, &body.filters, body.page)
            .await?,
    ))
}

#[derive(Debug, Deserialize)]
struct SearchAllQuery {
    #[serde(default)]
    q: String,
    #[serde(default = "default_page")]
    page: u32,
    #[serde(default = "default_true")]
    include_nsfw: bool,
    sources: Option<String>,
    timeout_ms: Option<u64>,
}

async fn search_all_sources_get(
    State(state): State<ApiState>,
    Query(q): Query<SearchAllQuery>,
) -> Result<Json<GlobalSearchResponse>, ApiError> {
    let source_slugs = q
        .sources
        .as_deref()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let req = GlobalSearchRequest {
        query: q.q,
        page: q.page,
        source_slugs,
        include_nsfw: q.include_nsfw,
        per_source_timeout_ms: q.timeout_ms,
    };
    Ok(Json(state.engine.search_all_sources(&req).await?))
}

async fn search_all_sources_post(
    State(state): State<ApiState>,
    Json(req): Json<GlobalSearchRequest>,
) -> Result<Json<GlobalSearchResponse>, ApiError> {
    Ok(Json(state.engine.search_all_sources(&req).await?))
}

#[derive(Debug, Deserialize)]
struct ImportMangaBody {
    source_key: String,
    #[serde(default = "default_true")]
    add_to_library: bool,
}

const fn default_true() -> bool {
    true
}

async fn import_source_manga(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    Json(body): Json<ImportMangaBody>,
) -> Result<(StatusCode, Json<Manga>), ApiError> {
    let manga = state
        .engine
        .import_from_source(&slug, &body.source_key, body.add_to_library)
        .await?;
    Ok((StatusCode::CREATED, Json(manga)))
}

const MAX_MANGAS_PAGE_LIMIT: u32 = 500;

#[derive(Debug, Deserialize)]
struct ListMangasQuery {
    in_library: Option<bool>,
    q: Option<String>,
    category_id: Option<i64>,
    #[serde(default)]
    unread_only: bool,
    #[serde(default)]
    downloaded_only: bool,
    status: Option<PublicationStatus>,
    #[serde(default)]
    tracked_only: bool,
    sort_by: Option<MangaSortField>,
    #[serde(default)]
    sort_desc: bool,
    limit: Option<u32>,
    after_id: Option<i64>,
}

async fn list_mangas(
    State(state): State<ApiState>,
    Query(q): Query<ListMangasQuery>,
) -> Result<Response, ApiError> {
    if let Some(lim) = q.limit
        && !(1..=MAX_MANGAS_PAGE_LIMIT).contains(&lim)
    {
        return Err(ApiError(DomainError::Validation(format!(
            "limit must be between 1 and {MAX_MANGAS_PAGE_LIMIT}"
        ))));
    }
    let after_id = match q.after_id {
        Some(id) if id <= 0 => {
            return Err(ApiError(DomainError::Validation(
                "after_id must be a positive manga ID".to_owned(),
            )));
        }
        Some(id) => Some(MangaId(id)),
        None => None,
    };

    let filter = MangaFilter {
        in_library: Some(q.in_library.unwrap_or(true)),
        query: q.q.clone(),
        category_id: q.category_id,
        unread_only: q.unread_only,
        downloaded_only: q.downloaded_only,
        status: q.status,
        tracked_only: q.tracked_only,
        sort_by: q.sort_by,
        sort_desc: q.sort_desc,
        limit: q.limit.map(|lim| lim.saturating_add(1)),
        after_id,
    };

    let mut mangas = state.engine.list_mangas(&filter).await?;
    let Some(lim) = q.limit else {
        return Ok(Json(mangas).into_response());
    };

    let page_cap = lim as usize;
    let has_more = mangas.len() > page_cap;
    if has_more {
        mangas.truncate(page_cap);
    }
    let next_cursor = if has_more {
        mangas.last().map(|m| m.id)
    } else {
        None
    };

    let mut resp = Json(mangas).into_response();
    resp.headers_mut().insert(
        "x-has-more",
        HeaderValue::from_static(if has_more { "true" } else { "false" }),
    );
    if let Some(cursor) = next_cursor {
        let next_href = build_mangas_next_href(&q, lim, cursor);
        if let Ok(cursor_hv) = HeaderValue::from_str(&cursor.to_string()) {
            resp.headers_mut().insert("x-next-cursor", cursor_hv);
        }
        if let Ok(link_hv) = HeaderValue::from_str(&format!("<{next_href}>; rel=\"next\"")) {
            resp.headers_mut().insert(header::LINK, link_hv);
        }
    }
    Ok(resp)
}

fn build_mangas_next_href(q: &ListMangasQuery, limit: u32, next_cursor: MangaId) -> String {
    let mut params = Vec::with_capacity(10);
    if let Some(in_lib) = q.in_library {
        params.push(format!("in_library={in_lib}"));
    }
    if let Some(ref search) = q.q
        && !search.is_empty()
    {
        params.push(format!("q={}", encode_query_component(search)));
    }
    if let Some(cat_id) = q.category_id {
        params.push(format!("category_id={cat_id}"));
    }
    if q.unread_only {
        params.push("unread_only=true".to_owned());
    }
    if q.downloaded_only {
        params.push("downloaded_only=true".to_owned());
    }
    if let Some(status) = q.status
        && let Ok(val) = serde_json::to_value(status)
        && let Some(s) = val.as_str()
    {
        params.push(format!("status={s}"));
    }
    if q.tracked_only {
        params.push("tracked_only=true".to_owned());
    }
    if let Some(sort_by) = q.sort_by
        && let Ok(val) = serde_json::to_value(sort_by)
        && let Some(s) = val.as_str()
    {
        params.push(format!("sort_by={s}"));
    }
    if q.sort_desc {
        params.push("sort_desc=true".to_owned());
    }
    params.push(format!("limit={limit}"));
    params.push(format!("after_id={next_cursor}"));
    format!("/api/v1/mangas?{}", params.join("&"))
}

pub(crate) fn encode_query_component(raw: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

async fn get_manga(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(state.engine.get_manga(MangaId(id)).await?))
}

async fn patch_manga(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(patch): Json<MangaPatch>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(state.engine.patch_manga(MangaId(id), &patch).await?))
}

async fn refresh_manga(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(state.engine.refresh_manga(MangaId(id)).await?))
}

async fn get_manga_cover(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let payload = state.engine.get_manga_cover(MangaId(id)).await?;
    Ok(media_response(payload, &headers))
}

#[derive(Debug, Deserialize)]
struct SetCategoriesBody {
    category_ids: Vec<CategoryId>,
}

async fn set_manga_categories(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(body): Json<SetCategoriesBody>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(
        state
            .engine
            .set_manga_categories(MangaId(id), &body.category_ids)
            .await?,
    ))
}

async fn list_chapters(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<Chapter>>, ApiError> {
    Ok(Json(state.engine.list_chapters(MangaId(id)).await?))
}

async fn get_chapter(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Chapter>, ApiError> {
    Ok(Json(state.engine.get_chapter(ChapterId(id)).await?))
}

async fn patch_chapter(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(patch): Json<ChapterPatch>,
) -> Result<Json<Chapter>, ApiError> {
    Ok(Json(
        state.engine.patch_chapter(ChapterId(id), &patch).await?,
    ))
}

#[derive(Debug, Deserialize)]
struct BatchChaptersBody {
    chapter_ids: Vec<ChapterId>,
    is_read: Option<bool>,
    is_bookmarked: Option<bool>,
}

#[derive(Debug, Serialize)]
struct BatchChaptersResponse {
    updated: u64,
}

#[derive(Debug, Deserialize)]
struct MarkPreviousBody {
    #[serde(default = "default_true")]
    is_read: bool,
}

async fn mark_previous_chapters_read(
    State(state): State<ApiState>,
    Path((manga_id, chapter_id)): Path<(i64, i64)>,
    body: Option<Json<MarkPreviousBody>>,
) -> Result<Json<BatchChaptersResponse>, ApiError> {
    let is_read = body.is_none_or(|Json(b)| b.is_read);
    let updated = state
        .engine
        .mark_previous_chapters_read(MangaId(manga_id), ChapterId(chapter_id), is_read)
        .await?;
    Ok(Json(BatchChaptersResponse { updated }))
}

async fn batch_chapters(
    State(state): State<ApiState>,
    Json(body): Json<BatchChaptersBody>,
) -> Result<Json<BatchChaptersResponse>, ApiError> {
    let updated = state
        .engine
        .batch_update_chapters(&body.chapter_ids, body.is_read, body.is_bookmarked)
        .await?;
    Ok(Json(BatchChaptersResponse { updated }))
}

#[derive(Debug, Serialize)]
struct ChapterPagesResponse {
    chapter_id: ChapterId,
    page_count: usize,
    pages: Vec<PageEntryDto>,
}

#[derive(Debug, Serialize)]
struct PageEntryDto {
    index: u32,
    url: String,
}

async fn list_chapter_pages(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<ChapterPagesResponse>, ApiError> {
    let cid = ChapterId(id);
    let pages: Vec<PageRef> = state.engine.resolve_chapter_pages(cid).await?;
    let dto: Vec<PageEntryDto> = pages
        .iter()
        .map(|p| PageEntryDto {
            index: p.index,
            url: format!("/api/v1/chapters/{id}/pages/{}", p.index),
        })
        .collect();
    Ok(Json(ChapterPagesResponse {
        chapter_id: cid,
        page_count: dto.len(),
        pages: dto,
    }))
}

#[derive(Debug, Default, Deserialize)]
struct PageTransformQuery {
    max_width: Option<u32>,
    format: Option<OutputImageFormat>,
}

async fn stream_chapter_page(
    State(state): State<ApiState>,
    Path((id, index)): Path<(i64, u32)>,
    Query(q): Query<PageTransformQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let payload = state
        .engine
        .stream_chapter_page_transformed(
            ChapterId(id),
            index,
            false,
            ImageTransform {
                max_width: q.max_width,
                format: q.format,
            },
        )
        .await?;
    Ok(media_response(payload, &headers))
}

async fn delete_chapter_download(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Chapter>, ApiError> {
    Ok(Json(
        state.engine.delete_chapter_download(ChapterId(id)).await?,
    ))
}

async fn export_chapter_cbz(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let exported = state.engine.export_chapter_cbz(ChapterId(id)).await?;
    Ok(stream_exported_cbz(exported))
}

pub(crate) fn stream_exported_cbz(exported: ExportedCbzStream) -> Response {
    let size = exported.size_bytes;
    let safe_disp = format!(
        "attachment; filename=\"{}\"",
        exported.file_name.replace('"', "_")
    );
    let chunks = futures_util::stream::try_unfold(exported, |mut stream| async move {
        let mut buf = BytesMut::with_capacity(64 * 1024);
        let read = stream.file.read_buf(&mut buf).await?;
        Ok::<_, std::io::Error>((read > 0).then(|| (buf.freeze(), stream)))
    });
    let mut resp = Body::from_stream(chunks).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.comicbook+zip"),
    );
    if let Ok(hv) = HeaderValue::from_str(&safe_disp) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
    }
    resp
}

async fn run_maintenance_verify(
    State(state): State<ApiState>,
    body: Option<Json<MaintenanceVerifyOptions>>,
) -> Result<Json<MaintenanceVerifyReport>, ApiError> {
    let opts = body.map_or_else(MaintenanceVerifyOptions::default, |Json(b)| b);
    Ok(Json(state.engine.verify_library_integrity(opts).await?))
}

async fn run_maintenance_gc(
    State(state): State<ApiState>,
    body: Option<Json<MaintenanceGcOptions>>,
) -> Result<Json<MaintenanceGcReport>, ApiError> {
    let opts = body.map_or_else(MaintenanceGcOptions::default, |Json(b)| b);
    Ok(Json(state.engine.run_storage_gc(opts).await?))
}

async fn list_categories(State(state): State<ApiState>) -> Result<Json<Vec<Category>>, ApiError> {
    Ok(Json(state.engine.list_categories().await?))
}

async fn create_category(
    State(state): State<ApiState>,
    Json(input): Json<CreateCategory>,
) -> Result<(StatusCode, Json<Category>), ApiError> {
    let created = state.engine.create_category(&input).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn patch_category(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(patch): Json<CategoryPatch>,
) -> Result<Json<Category>, ApiError> {
    Ok(Json(
        state.engine.patch_category(CategoryId(id), &patch).await?,
    ))
}

async fn delete_category(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    state.engine.delete_category(CategoryId(id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
struct DownloadsQueueResponse {
    paused: bool,
    jobs: Vec<DownloadJob>,
}

async fn list_downloads(
    State(state): State<ApiState>,
) -> Result<Json<DownloadsQueueResponse>, ApiError> {
    let jobs = state.engine.list_downloads().await?;
    Ok(Json(DownloadsQueueResponse {
        paused: state.engine.is_downloads_paused(),
        jobs,
    }))
}

#[derive(Debug, Deserialize)]
struct EnqueueDownloadsBody {
    chapter_ids: Vec<ChapterId>,
}

async fn enqueue_downloads(
    State(state): State<ApiState>,
    Json(body): Json<EnqueueDownloadsBody>,
) -> Result<(StatusCode, Json<Vec<DownloadJob>>), ApiError> {
    let jobs = state.engine.enqueue_downloads(&body.chapter_ids).await?;
    Ok((StatusCode::ACCEPTED, Json(jobs)))
}

async fn pause_downloads(State(state): State<ApiState>) -> StatusCode {
    state.engine.pause_downloads();
    StatusCode::NO_CONTENT
}

async fn resume_downloads(State(state): State<ApiState>) -> StatusCode {
    state.engine.resume_downloads();
    StatusCode::NO_CONTENT
}

async fn retry_download(
    State(state): State<ApiState>,
    Path(job_id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    state.engine.retry_download(DownloadJobId(job_id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_download(
    State(state): State<ApiState>,
    Path(job_id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    state.engine.cancel_download(DownloadJobId(job_id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
struct ClearedDownloadsDto {
    removed: u64,
}

async fn clear_downloads(
    State(state): State<ApiState>,
) -> Result<Json<ClearedDownloadsDto>, ApiError> {
    let removed = state.engine.clear_downloads().await?;
    Ok(Json(ClearedDownloadsDto { removed }))
}

#[derive(Debug, Deserialize)]
struct ReorderDownloadBody {
    priority: i64,
}

async fn reorder_download(
    State(state): State<ApiState>,
    Path(job_id): Path<i64>,
    Json(body): Json<ReorderDownloadBody>,
) -> Result<Json<DownloadJob>, ApiError> {
    Ok(Json(
        state
            .engine
            .reorder_download(DownloadJobId(job_id), body.priority)
            .await?,
    ))
}

async fn upload_custom_manga_cover(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(
        state
            .engine
            .set_custom_manga_cover(MangaId(id), &body)
            .await?,
    ))
}

async fn reset_custom_manga_cover(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(
        state.engine.clear_custom_manga_cover(MangaId(id)).await?,
    ))
}

#[derive(Debug, Deserialize)]
struct HistoryQuery {
    #[serde(default = "default_history_limit")]
    limit: u32,
}

const fn default_history_limit() -> u32 {
    50
}

async fn get_reading_history(
    State(state): State<ApiState>,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<Vec<ReadingHistoryEntry>>, ApiError> {
    Ok(Json(state.engine.list_reading_history(q.limit).await?))
}

async fn get_prometheus_metrics(State(state): State<ApiState>) -> Result<Response, ApiError> {
    let health = state.engine.health().await?;
    let updater = state.engine.updater_status().await;

    let body = format!(
        "# HELP tachirust_info Static build metadata for TachiRust.\n\
         # TYPE tachirust_info gauge\n\
         tachirust_info{{version=\"{}\"}} 1\n\
         # HELP tachirust_registered_sources Number of registered content sources.\n\
         # TYPE tachirust_registered_sources gauge\n\
         tachirust_registered_sources {}\n\
         # HELP tachirust_library_mangas Number of series saved in library.\n\
         # TYPE tachirust_library_mangas gauge\n\
         tachirust_library_mangas {}\n\
         # HELP tachirust_download_queue_jobs Number of queued, active, or failed download jobs.\n\
         # TYPE tachirust_download_queue_jobs gauge\n\
         tachirust_download_queue_jobs {}\n\
         # HELP tachirust_downloads_paused Whether the download queue is paused (1) or running (0).\n\
         # TYPE tachirust_downloads_paused gauge\n\
         tachirust_downloads_paused {}\n\
         # HELP tachirust_updater_running Whether a library refresh is currently running (1/0).\n\
         # TYPE tachirust_updater_running gauge\n\
         tachirust_updater_running {}\n\
         # HELP tachirust_updater_last_finished_timestamp_seconds Unix timestamp of last completed library refresh.\n\
         # TYPE tachirust_updater_last_finished_timestamp_seconds gauge\n\
         tachirust_updater_last_finished_timestamp_seconds {}\n",
        health.version,
        health.registered_sources,
        health.library_mangas,
        health.queued_downloads,
        u8::from(health.downloads_paused),
        u8::from(updater.running),
        updater.last_finished_at.unwrap_or(0),
    );

    let mut resp = (StatusCode::OK, body).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    Ok(resp)
}

async fn get_source_settings(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(state.engine.get_source_settings(&slug).await?))
}

async fn put_source_settings(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    Json(settings): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        state.engine.put_source_settings(&slug, settings).await?,
    ))
}

async fn list_plugin_repos(
    State(state): State<ApiState>,
) -> Result<Json<Vec<PluginRepo>>, ApiError> {
    Ok(Json(state.engine.list_plugin_repos().await?))
}

#[derive(Debug, Deserialize)]
struct AddRepoBody {
    url: String,
    name: String,
}

async fn add_plugin_repo(
    State(state): State<ApiState>,
    Json(body): Json<AddRepoBody>,
) -> Result<(StatusCode, Json<PluginRepo>), ApiError> {
    let repo = state.engine.add_plugin_repo(&body.url, &body.name).await?;
    Ok((StatusCode::CREATED, Json(repo)))
}

#[derive(Debug, Deserialize)]
struct RemoveRepoBody {
    url: String,
}

async fn remove_plugin_repo(
    State(state): State<ApiState>,
    Json(body): Json<RemoveRepoBody>,
) -> Result<StatusCode, ApiError> {
    state.engine.remove_plugin_repo(&body.url).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_plugin_catalog(
    State(state): State<ApiState>,
) -> Result<Json<Vec<RemotePluginEntry>>, ApiError> {
    Ok(Json(state.engine.fetch_plugin_catalog().await?))
}

#[derive(Debug, Deserialize)]
struct InstallPluginBody {
    driver_kind: DriverKind,
    download_url: Option<String>,
    package_base64: Option<String>,
    sha256: Option<String>,
    repo_url: Option<String>,
}

async fn install_plugin(
    State(state): State<ApiState>,
    Json(body): Json<InstallPluginBody>,
) -> Result<(StatusCode, Json<SourceDescriptor>), ApiError> {
    let desc = if let Some(ref b64) = body.package_base64 {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| {
                ApiError(DomainError::Validation(format!(
                    "invalid package_base64 encoding: {e}"
                )))
            })?;
        state
            .engine
            .install_plugin_bytes(
                body.driver_kind,
                &bytes,
                body.sha256.as_deref(),
                body.repo_url.as_deref(),
            )
            .await?
    } else if let Some(ref dl_url) = body.download_url {
        state
            .engine
            .install_plugin_from_url(
                dl_url,
                body.driver_kind,
                body.sha256.as_deref(),
                body.repo_url.as_deref(),
            )
            .await?
    } else {
        return Err(ApiError(DomainError::Validation(
            "provide either 'download_url' or 'package_base64'".to_owned(),
        )));
    };

    Ok((StatusCode::CREATED, Json(desc)))
}

#[derive(Debug, Deserialize)]
struct InstallDeclarativeBody {
    toml: Option<String>,
    madara: Option<MadaraPresetInput>,
}

#[derive(Debug, Deserialize)]
struct MadaraPresetInput {
    slug: String,
    name: String,
    base_url: String,
    #[serde(default = "default_en")]
    lang: String,
}

fn default_en() -> String {
    "en".to_owned()
}

async fn install_declarative_plugin(
    State(state): State<ApiState>,
    Json(body): Json<InstallDeclarativeBody>,
) -> Result<(StatusCode, Json<SourceDescriptor>), ApiError> {
    let desc = if let Some(ref raw_toml) = body.toml {
        state
            .engine
            .install_declarative_toml(raw_toml, None)
            .await?
    } else if let Some(ref m) = body.madara {
        state
            .engine
            .install_madara_preset(&m.slug, &m.name, &m.base_url, &m.lang)
            .await?
    } else {
        return Err(ApiError(DomainError::Validation(
            "provide either 'toml' or 'madara' preset configuration".to_owned(),
        )));
    };

    Ok((StatusCode::CREATED, Json(desc)))
}

async fn uninstall_plugin(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.engine.uninstall_plugin(&slug).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct LoginBody {
    username: String,
    password: String,
}

#[derive(Debug, Serialize)]
struct LoginResponse {
    auth_enabled: bool,
    token: Option<String>,
    expires_at: Option<u64>,
}

#[derive(Debug, Serialize)]
struct AuthStatusResponse {
    auth_enabled: bool,
    authenticated: bool,
}

async fn auth_status(
    State(state): State<ApiState>,
    ClientIp(client_ip): ClientIp,
    IsHttpsRequest(is_https): IsHttpsRequest,
    headers: HeaderMap,
) -> Response {
    let Some(ref creds) = state.auth else {
        return Json(AuthStatusResponse {
            auth_enabled: false,
            authenticated: true,
        })
        .into_response();
    };
    let header_ok = match headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        Some(hdr) => {
            creds
                .verify_header_persisted(&state.engine, hdr, client_ip)
                .await
        }
        None => false,
    };
    let mut renewed_cookie_token: Option<&str> = None;
    let mut cookie_ok = false;
    if !header_ok && let Some(tok) = extract_session_cookie(&headers) {
        let outcome = creds.verify_token_sliding(&state.engine, tok).await;
        if outcome == SessionVerifyOutcome::ValidAndRenewed {
            renewed_cookie_token = Some(tok);
        }
        cookie_ok = outcome.is_valid();
    }

    let mut resp = Json(AuthStatusResponse {
        auth_enabled: true,
        authenticated: header_ok || cookie_ok,
    })
    .into_response();
    if let Some(tok) = renewed_cookie_token
        && let Ok(hv) = HeaderValue::from_str(&format_session_cookie(
            tok,
            DEFAULT_SESSION_TTL_SECS,
            is_https,
        ))
    {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

async fn auth_login(
    State(state): State<ApiState>,
    ClientIp(client_ip): ClientIp,
    IsHttpsRequest(is_https): IsHttpsRequest,
    Json(body): Json<LoginBody>,
) -> Result<Response, ApiError> {
    let Some(ref creds) = state.auth else {
        return Ok(Json(LoginResponse {
            auth_enabled: false,
            token: None,
            expires_at: None,
        })
        .into_response());
    };

    let Ok((token, expires_at)) = creds
        .login_and_persist_for_client(&state.engine, &body.username, &body.password, client_ip)
        .await
    else {
        return Ok(crate::error::unauthorized_problem(
            "invalid username or password",
        ));
    };

    let cookie = format_session_cookie(&token, DEFAULT_SESSION_TTL_SECS, is_https);
    let mut resp = Json(LoginResponse {
        auth_enabled: true,
        token: Some(token),
        expires_at: Some(expires_at),
    })
    .into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    Ok(resp)
}

async fn auth_logout(
    State(state): State<ApiState>,
    IsHttpsRequest(is_https): IsHttpsRequest,
    headers: HeaderMap,
) -> Response {
    if let Some(ref creds) = state.auth {
        if let Some(bearer) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
        {
            creds.revoke_token_persisted(&state.engine, bearer).await;
        }
        if let Some(cookie_tok) = extract_session_cookie(&headers) {
            creds
                .revoke_token_persisted(&state.engine, cookie_tok)
                .await;
        }
    }

    let clear = format_session_cookie("", 0, is_https);
    let mut resp = StatusCode::NO_CONTENT.into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

#[derive(Debug, Serialize)]
struct LogoutAllResponse {
    revoked_sessions: u64,
}

async fn auth_logout_all(
    State(state): State<ApiState>,
    IsHttpsRequest(is_https): IsHttpsRequest,
) -> Result<Response, ApiError> {
    let revoked_sessions = match state.auth.as_ref() {
        Some(creds) => creds.revoke_all_tokens_persisted(&state.engine).await?,
        None => 0,
    };
    let clear = format_session_cookie("", 0, is_https);
    let mut resp = Json(LogoutAllResponse { revoked_sessions }).into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    Ok(resp)
}

async fn get_updater_status(State(state): State<ApiState>) -> Json<UpdaterStatus> {
    Json(state.engine.updater_status().await)
}

#[derive(Debug, Default, Deserialize)]
struct RunUpdaterBody {
    category_id: Option<CategoryId>,
}

async fn run_updater(
    State(state): State<ApiState>,
    body: Option<Json<RunUpdaterBody>>,
) -> Result<Json<UpdaterStatus>, ApiError> {
    let cat_id = body.and_then(|Json(b)| b.category_id);
    Ok(Json(state.engine.run_library_update(cat_id).await?))
}

async fn list_backups(
    State(state): State<ApiState>,
) -> Result<Json<Vec<BackupFileInfo>>, ApiError> {
    Ok(Json(state.engine.list_backup_snapshots().await?))
}

async fn create_backup(
    State(state): State<ApiState>,
) -> Result<(StatusCode, Json<BackupFileInfo>), ApiError> {
    let info = state.engine.create_backup_snapshot().await?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn export_backup(State(state): State<ApiState>) -> Result<Response, ApiError> {
    let bytes = state.engine.export_backup_bytes().await?;
    let mut resp = (StatusCode::OK, bytes).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/gzip"),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"tachirust_backup.tachibk\""),
    );
    Ok(resp)
}

async fn download_backup_snapshot(
    State(state): State<ApiState>,
    Path(filename): Path<String>,
) -> Result<Response, ApiError> {
    let bytes = state.engine.read_backup_snapshot(&filename).await?;
    let mut resp = (StatusCode::OK, bytes).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/gzip"),
    );
    let disp = format!("attachment; filename=\"{}\"", filename.replace('"', "_"));
    if let Ok(hv) = HeaderValue::from_str(&disp) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
    }
    Ok(resp)
}

#[derive(Debug, Deserialize)]
struct ImportBackupJson {
    backup_base64: String,
}

async fn import_backup(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<BackupImportReport>, ApiError> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("application/json"));

    let raw_bytes = if is_json {
        let parsed: ImportBackupJson = serde_json::from_slice(&body).map_err(|e| {
            ApiError(DomainError::Validation(format!(
                "invalid backup JSON payload: {e}"
            )))
        })?;
        base64::engine::general_purpose::STANDARD
            .decode(parsed.backup_base64.trim())
            .map_err(|e| {
                ApiError(DomainError::Validation(format!(
                    "invalid backup_base64 encoding: {e}"
                )))
            })?
    } else {
        body.to_vec()
    };

    Ok(Json(state.engine.import_backup_bytes(&raw_bytes).await?))
}

async fn list_trackers(
    State(state): State<ApiState>,
) -> Result<Json<Vec<TrackerAccountInfo>>, ApiError> {
    Ok(Json(state.engine.list_tracker_accounts().await?))
}

#[derive(Debug, Deserialize)]
struct ConnectTrackerBody {
    username: Option<String>,
    access_token: String,
}

async fn connect_tracker(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
    Json(body): Json<ConnectTrackerBody>,
) -> Result<StatusCode, ApiError> {
    state
        .engine
        .connect_tracker_account(&tracker_id, body.username.as_deref(), &body.access_token)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn disconnect_tracker(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.engine.disconnect_tracker_account(&tracker_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn begin_tracker_oauth(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
    Json(req): Json<OAuthAuthorizeRequest>,
) -> Result<Json<OAuthAuthorizeResponse>, ApiError> {
    Ok(Json(state.engine.begin_tracker_oauth(&tracker_id, &req)?))
}

#[derive(Debug, Deserialize)]
struct OAuthCallbackParams {
    code: String,
    state: String,
}

async fn complete_tracker_oauth_get(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
    Query(params): Query<OAuthCallbackParams>,
) -> Result<Response, ApiError> {
    let info = state
        .engine
        .complete_tracker_oauth(&tracker_id, &params.code, &params.state)
        .await?;
    let escaped_name = quick_xml::escape::escape(&info.name);
    let html = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"/><title>TachiRust OAuth2</title></head>\
         <body style=\"font-family:sans-serif;background:#111318;color:#eef0f4;padding:2rem\">\
         <h2>Connected to {escaped_name}!</h2><p>You can close this tab and return to TachiRust.</p></body></html>"
    );
    let mut resp = (StatusCode::OK, html).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn complete_tracker_oauth_post(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
    Json(params): Json<OAuthCallbackParams>,
) -> Result<Json<TrackerAccountInfo>, ApiError> {
    Ok(Json(
        state
            .engine
            .complete_tracker_oauth(&tracker_id, &params.code, &params.state)
            .await?,
    ))
}

#[derive(Debug, Deserialize)]
struct TrackerSearchQuery {
    q: String,
}

async fn search_tracker(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
    Query(query): Query<TrackerSearchQuery>,
) -> Result<Json<Vec<TrackerSearchItem>>, ApiError> {
    Ok(Json(
        state.engine.search_tracker(&tracker_id, &query.q).await?,
    ))
}

#[derive(Debug, Serialize)]
struct TrackerSyncResponse {
    synced: usize,
}

async fn sync_trackers(
    State(state): State<ApiState>,
) -> Result<Json<TrackerSyncResponse>, ApiError> {
    let synced = state.engine.flush_tracker_outbox().await?;
    Ok(Json(TrackerSyncResponse { synced }))
}

async fn list_manga_tracks(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<MangaTrack>>, ApiError> {
    Ok(Json(state.engine.list_manga_tracks(MangaId(id)).await?))
}

async fn bind_manga_track(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(input): Json<UpsertMangaTrack>,
) -> Result<Json<MangaTrack>, ApiError> {
    Ok(Json(
        state.engine.bind_manga_track(MangaId(id), &input).await?,
    ))
}

async fn unbind_manga_track(
    State(state): State<ApiState>,
    Path((id, tracker_id)): Path<(i64, String)>,
) -> Result<StatusCode, ApiError> {
    state
        .engine
        .unbind_manga_track(MangaId(id), &tracker_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct PullTracksBody {
    #[serde(default = "default_true")]
    mark_chapters_read: bool,
}

async fn pull_manga_tracks(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    body: Option<Json<PullTracksBody>>,
) -> Result<Json<TrackerPullReport>, ApiError> {
    let mark_read = body.is_none_or(|Json(b)| b.mark_chapters_read);
    Ok(Json(
        state
            .engine
            .pull_manga_tracks(MangaId(id), mark_read)
            .await?,
    ))
}

pub fn media_response(payload: MediaPayload, req_headers: &HeaderMap) -> Response {
    if let Some(inm) = req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && inm == payload.etag
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }

    let mut resp = (StatusCode::OK, payload.bytes).into_response();
    if let Ok(ct) = HeaderValue::from_str(&payload.content_type) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(etag) = HeaderValue::from_str(&payload.etag) {
        resp.headers_mut().insert(header::ETAG, etag);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    resp
}
