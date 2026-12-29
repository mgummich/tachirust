use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use tachirust_domain::{ChapterId, DownloadJob, DownloadJobId};

use crate::{ApiError, ApiState};

#[derive(Debug, Serialize)]
pub(super) struct DownloadsQueueResponse {
    paused: bool,
    jobs: Vec<DownloadJob>,
}

pub(super) async fn list_downloads(
    State(state): State<ApiState>,
) -> Result<Json<DownloadsQueueResponse>, ApiError> {
    let jobs = state.engine.list_downloads().await?;
    Ok(Json(DownloadsQueueResponse {
        paused: state.engine.is_downloads_paused(),
        jobs,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct EnqueueDownloadsBody {
    chapter_ids: Vec<ChapterId>,
}

pub(super) async fn enqueue_downloads(
    State(state): State<ApiState>,
    Json(body): Json<EnqueueDownloadsBody>,
) -> Result<(StatusCode, Json<Vec<DownloadJob>>), ApiError> {
    let jobs = state.engine.enqueue_downloads(&body.chapter_ids).await?;
    Ok((StatusCode::ACCEPTED, Json(jobs)))
}

pub(super) async fn pause_downloads(State(state): State<ApiState>) -> StatusCode {
    state.engine.pause_downloads();
    StatusCode::NO_CONTENT
}

pub(super) async fn resume_downloads(State(state): State<ApiState>) -> StatusCode {
    state.engine.resume_downloads();
    StatusCode::NO_CONTENT
}

pub(super) async fn retry_download(
    State(state): State<ApiState>,
    Path(job_id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    state.engine.retry_download(DownloadJobId(job_id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn cancel_download(
    State(state): State<ApiState>,
    Path(job_id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    state.engine.cancel_download(DownloadJobId(job_id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
pub(super) struct ClearedDownloadsDto {
    removed: u64,
}

pub(super) async fn clear_downloads(
    State(state): State<ApiState>,
) -> Result<Json<ClearedDownloadsDto>, ApiError> {
    let removed = state.engine.clear_downloads().await?;
    Ok(Json(ClearedDownloadsDto { removed }))
}

#[derive(Debug, Deserialize)]
pub(super) struct ReorderDownloadBody {
    priority: i64,
}

pub(super) async fn reorder_download(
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
