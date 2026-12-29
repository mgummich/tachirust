use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde::Deserialize;

use tachirust_domain::{
    DeepUrlMatch, DomainError, DriverKind, FilterValue, GlobalSearchRequest, GlobalSearchResponse,
    ListingKind, Manga, MangaPage, PluginRepo, RemotePluginEntry, SourceDescriptor,
    SourceFilterDescriptor,
};

use super::{default_page, default_true, media_response};
use crate::{ApiError, ApiState};

pub(super) async fn list_sources(
    State(state): State<ApiState>,
) -> Result<Json<Vec<SourceDescriptor>>, ApiError> {
    Ok(Json(state.engine.list_sources()?))
}

pub(super) async fn get_source_filters(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<Json<Vec<SourceFilterDescriptor>>, ApiError> {
    Ok(Json(state.engine.source_filters(&slug)?))
}

pub(super) async fn get_source_settings_schema(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(state.engine.source_settings_schema(&slug)?))
}

pub(super) async fn get_source_icon(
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
pub(super) struct LookupUrlBody {
    url: String,
    #[serde(default = "default_true")]
    import: bool,
}

pub(super) async fn lookup_source_url(
    State(state): State<ApiState>,
    Json(body): Json<LookupUrlBody>,
) -> Result<Json<DeepUrlMatch>, ApiError> {
    Ok(Json(
        state.engine.lookup_deep_url(&body.url, body.import).await?,
    ))
}

#[derive(Debug, Deserialize)]
pub(super) struct PageQuery {
    #[serde(default = "default_page")]
    page: u32,
}

pub(super) async fn get_source_listing(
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
pub(super) struct SearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default = "default_page")]
    page: u32,
    filters: Option<String>,
}

pub(super) async fn search_source(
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
pub(super) struct SearchPostBody {
    #[serde(default)]
    q: String,
    #[serde(default = "default_page")]
    page: u32,
    #[serde(default)]
    filters: Vec<FilterValue>,
}

pub(super) async fn search_source_post(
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
pub(super) struct SearchAllQuery {
    #[serde(default)]
    q: String,
    #[serde(default = "default_page")]
    page: u32,
    #[serde(default = "default_true")]
    include_nsfw: bool,
    sources: Option<String>,
    timeout_ms: Option<u64>,
}

pub(super) async fn search_all_sources_get(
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

pub(super) async fn search_all_sources_post(
    State(state): State<ApiState>,
    Json(req): Json<GlobalSearchRequest>,
) -> Result<Json<GlobalSearchResponse>, ApiError> {
    Ok(Json(state.engine.search_all_sources(&req).await?))
}

#[derive(Debug, Deserialize)]
pub(super) struct ImportMangaBody {
    source_key: String,
    #[serde(default = "default_true")]
    add_to_library: bool,
}

pub(super) async fn import_source_manga(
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

pub(super) async fn get_source_settings(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(state.engine.get_source_settings(&slug).await?))
}

pub(super) async fn put_source_settings(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    Json(settings): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        state.engine.put_source_settings(&slug, settings).await?,
    ))
}

pub(super) async fn list_plugin_repos(
    State(state): State<ApiState>,
) -> Result<Json<Vec<PluginRepo>>, ApiError> {
    Ok(Json(state.engine.list_plugin_repos().await?))
}

#[derive(Debug, Deserialize)]
pub(super) struct AddRepoBody {
    url: String,
    name: String,
}

pub(super) async fn add_plugin_repo(
    State(state): State<ApiState>,
    Json(body): Json<AddRepoBody>,
) -> Result<(StatusCode, Json<PluginRepo>), ApiError> {
    let repo = state.engine.add_plugin_repo(&body.url, &body.name).await?;
    Ok((StatusCode::CREATED, Json(repo)))
}

#[derive(Debug, Deserialize)]
pub(super) struct RemoveRepoBody {
    url: String,
}

pub(super) async fn remove_plugin_repo(
    State(state): State<ApiState>,
    Json(body): Json<RemoveRepoBody>,
) -> Result<StatusCode, ApiError> {
    state.engine.remove_plugin_repo(&body.url).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn get_plugin_catalog(
    State(state): State<ApiState>,
) -> Result<Json<Vec<RemotePluginEntry>>, ApiError> {
    Ok(Json(state.engine.fetch_plugin_catalog().await?))
}

#[derive(Debug, Deserialize)]
pub(super) struct InstallPluginBody {
    driver_kind: DriverKind,
    download_url: Option<String>,
    package_base64: Option<String>,
    sha256: Option<String>,
    repo_url: Option<String>,
}

pub(super) async fn install_plugin(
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
pub(super) struct InstallDeclarativeBody {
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

pub(super) async fn install_declarative_plugin(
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

pub(super) async fn uninstall_plugin(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.engine.uninstall_plugin(&slug).await?;
    Ok(StatusCode::NO_CONTENT)
}
