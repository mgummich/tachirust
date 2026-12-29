use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use tachirust_domain::{
    Category, CategoryId, CategoryPatch, Chapter, ChapterId, ChapterPatch, CreateCategory,
    DomainError, ImageTransform, Manga, MangaFilter, MangaId, MangaPatch, MangaSortField,
    OutputImageFormat, PageRef, PublicationStatus,
};

use super::{default_true, encode_query_component, media_response, stream_exported_cbz};
use crate::{ApiError, ApiState};

const MAX_MANGAS_PAGE_LIMIT: u32 = 500;

#[derive(Debug, Deserialize)]
pub(super) struct ListMangasQuery {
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

pub(super) async fn list_mangas(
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

pub(super) async fn get_manga(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(state.engine.get_manga(MangaId(id)).await?))
}

pub(super) async fn patch_manga(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(patch): Json<MangaPatch>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(state.engine.patch_manga(MangaId(id), &patch).await?))
}

pub(super) async fn refresh_manga(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(state.engine.refresh_manga(MangaId(id)).await?))
}

pub(super) async fn get_manga_cover(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let payload = state.engine.get_manga_cover(MangaId(id)).await?;
    Ok(media_response(payload, &headers))
}

pub(super) async fn upload_custom_manga_cover(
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

pub(super) async fn reset_custom_manga_cover(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Manga>, ApiError> {
    Ok(Json(
        state.engine.clear_custom_manga_cover(MangaId(id)).await?,
    ))
}

#[derive(Debug, Deserialize)]
pub(super) struct SetCategoriesBody {
    category_ids: Vec<CategoryId>,
}

pub(super) async fn set_manga_categories(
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

pub(super) async fn list_chapters(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<Chapter>>, ApiError> {
    Ok(Json(state.engine.list_chapters(MangaId(id)).await?))
}

pub(super) async fn get_chapter(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Chapter>, ApiError> {
    Ok(Json(state.engine.get_chapter(ChapterId(id)).await?))
}

pub(super) async fn patch_chapter(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(patch): Json<ChapterPatch>,
) -> Result<Json<Chapter>, ApiError> {
    Ok(Json(
        state.engine.patch_chapter(ChapterId(id), &patch).await?,
    ))
}

#[derive(Debug, Deserialize)]
pub(super) struct BatchChaptersBody {
    chapter_ids: Vec<ChapterId>,
    is_read: Option<bool>,
    is_bookmarked: Option<bool>,
}

#[derive(Debug, Serialize)]
pub(super) struct BatchChaptersResponse {
    updated: u64,
}

#[derive(Debug, Deserialize)]
pub(super) struct MarkPreviousBody {
    #[serde(default = "default_true")]
    is_read: bool,
}

pub(super) async fn mark_previous_chapters_read(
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

pub(super) async fn batch_chapters(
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
pub(super) struct ChapterPagesResponse {
    chapter_id: ChapterId,
    page_count: usize,
    pages: Vec<PageEntryDto>,
}

#[derive(Debug, Serialize)]
struct PageEntryDto {
    index: u32,
    url: String,
}

pub(super) async fn list_chapter_pages(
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
pub(super) struct PageTransformQuery {
    max_width: Option<u32>,
    format: Option<OutputImageFormat>,
}

pub(super) async fn stream_chapter_page(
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

pub(super) async fn delete_chapter_download(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Chapter>, ApiError> {
    Ok(Json(
        state.engine.delete_chapter_download(ChapterId(id)).await?,
    ))
}

pub(super) async fn export_chapter_cbz(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let exported = state.engine.export_chapter_cbz(ChapterId(id)).await?;
    Ok(stream_exported_cbz(exported))
}

pub(super) async fn list_categories(
    State(state): State<ApiState>,
) -> Result<Json<Vec<Category>>, ApiError> {
    Ok(Json(state.engine.list_categories().await?))
}

pub(super) async fn create_category(
    State(state): State<ApiState>,
    Json(input): Json<CreateCategory>,
) -> Result<(StatusCode, Json<Category>), ApiError> {
    let created = state.engine.create_category(&input).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

pub(super) async fn patch_category(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(patch): Json<CategoryPatch>,
) -> Result<Json<Category>, ApiError> {
    Ok(Json(
        state.engine.patch_category(CategoryId(id), &patch).await?,
    ))
}

pub(super) async fn delete_category(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    state.engine.delete_category(CategoryId(id)).await?;
    Ok(StatusCode::NO_CONTENT)
}
