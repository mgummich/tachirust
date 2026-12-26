use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use base64::Engine;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_stream::wrappers::BroadcastStream;

use tachirust_domain::{
    Category, CategoryId, CategoryPatch, Chapter, ChapterId, ChapterPatch, CreateCategory,
    DomainError, DownloadJob, DownloadJobId, DriverKind, ListingKind, Manga, MangaFilter, MangaId,
    MangaPage, MangaPatch, MediaPayload, PageRef, PluginRepo, RemotePluginEntry, ServerHealth,
    SourceDescriptor,
};

use crate::{ApiError, ApiState};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/health", get(get_health))
        .route("/events", get(sse_events))
        .route("/sources", get(list_sources))
        .route(
            "/sources/{slug}/settings",
            get(get_source_settings).put(put_source_settings),
        )
        .route("/sources/{slug}/listings/{kind}", get(get_source_listing))
        .route("/sources/{slug}/search", get(search_source))
        .route("/sources/{slug}/import", post(import_source_manga))
        .route(
            "/plugins/repos",
            get(list_plugin_repos)
                .post(add_plugin_repo)
                .delete(remove_plugin_repo),
        )
        .route("/plugins/catalog", get(get_plugin_catalog))
        .route("/plugins/install", post(install_plugin))
        .route("/plugins/declarative", post(install_declarative_plugin))
        .route("/plugins/{slug}", delete(uninstall_plugin))
        .route("/mangas", get(list_mangas))
        .route("/mangas/{id}", get(get_manga).patch(patch_manga))
        .route("/mangas/{id}/refresh", post(refresh_manga))
        .route("/mangas/{id}/cover", get(get_manga_cover))
        .route("/mangas/{id}/categories", put(set_manga_categories))
        .route("/mangas/{id}/chapters", get(list_chapters))
        .route("/chapters/batch", post(batch_chapters))
        .route("/chapters/{id}", get(get_chapter).patch(patch_chapter))
        .route("/chapters/{id}/pages", get(list_chapter_pages))
        .route("/chapters/{id}/pages/{index}", get(stream_chapter_page))
        .route("/chapters/{id}/download", delete(delete_chapter_download))
        .route("/categories", get(list_categories).post(create_category))
        .route(
            "/categories/{id}",
            patch(patch_category).delete(delete_category),
        )
        .route("/downloads", get(list_downloads).post(enqueue_downloads))
        .route("/downloads/pause", post(pause_downloads))
        .route("/downloads/resume", post(resume_downloads))
        .route("/downloads/{job_id}", delete(cancel_download))
        .route("/downloads/{job_id}/retry", post(retry_download))
}

async fn get_health(State(state): State<ApiState>) -> Result<Json<ServerHealth>, ApiError> {
    Ok(Json(state.engine.health().await?))
}

async fn sse_events(
    State(state): State<ApiState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let rx = state.engine.subscribe_events();
    let stream = BroadcastStream::new(rx).filter_map(|msg| async move {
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
}

async fn search_source(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<MangaPage>, ApiError> {
    Ok(Json(
        state
            .engine
            .source_search(&slug, &query.q, &[], query.page)
            .await?,
    ))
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

#[derive(Debug, Deserialize)]
struct ListMangasQuery {
    in_library: Option<bool>,
    q: Option<String>,
    category_id: Option<i64>,
    #[serde(default)]
    unread_only: bool,
}

async fn list_mangas(
    State(state): State<ApiState>,
    Query(q): Query<ListMangasQuery>,
) -> Result<Json<Vec<Manga>>, ApiError> {
    let filter = MangaFilter {
        in_library: Some(q.in_library.unwrap_or(true)),
        query: q.q,
        category_id: q.category_id,
        unread_only: q.unread_only,
    };
    Ok(Json(state.engine.list_mangas(&filter).await?))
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

async fn stream_chapter_page(
    State(state): State<ApiState>,
    Path((id, index)): Path<(i64, u32)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let payload = state
        .engine
        .stream_chapter_page(ChapterId(id), index, false)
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
        match body.driver_kind {
            DriverKind::WasmAix => {
                state
                    .engine
                    .install_aix_bytes(&bytes, body.sha256.as_deref(), body.repo_url.as_deref())
                    .await?
            }
            DriverKind::WasmWit => {
                state
                    .engine
                    .install_wasm_bytes(
                        &bytes,
                        None,
                        body.sha256.as_deref(),
                        body.repo_url.as_deref(),
                    )
                    .await?
            }
            DriverKind::Declarative => {
                let raw = std::str::from_utf8(&bytes).map_err(|e| {
                    ApiError(DomainError::Validation(format!(
                        "declarative package is not valid UTF-8: {e}"
                    )))
                })?;
                state
                    .engine
                    .install_declarative_toml(raw, body.repo_url.as_deref())
                    .await?
            }
            DriverKind::Local | DriverKind::Native => {
                return Err(ApiError(DomainError::Validation(
                    "cannot dynamically install local or native drivers".to_owned(),
                )));
            }
        }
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

pub(crate) fn media_response(payload: MediaPayload, req_headers: &HeaderMap) -> Response {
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
