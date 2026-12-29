use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde::{Deserialize, Serialize};

use tachirust_domain::{
    BackupFileInfo, BackupImportReport, CategoryId, DomainError, MaintenanceGcOptions,
    MaintenanceGcReport, MaintenanceVerifyOptions, MaintenanceVerifyReport, MangaId, MangaTrack,
    OAuthAuthorizeRequest, OAuthAuthorizeResponse, TrackerAccountInfo, TrackerPullReport,
    TrackerSearchItem, UpdaterStatus, UpsertMangaTrack,
};

use super::default_true;
use crate::{ApiError, ApiState};

pub(super) async fn get_updater_status(State(state): State<ApiState>) -> Json<UpdaterStatus> {
    Json(state.engine.updater_status().await)
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct RunUpdaterBody {
    category_id: Option<CategoryId>,
}

pub(super) async fn run_updater(
    State(state): State<ApiState>,
    body: Option<Json<RunUpdaterBody>>,
) -> Result<Json<UpdaterStatus>, ApiError> {
    let cat_id = body.and_then(|Json(b)| b.category_id);
    Ok(Json(state.engine.run_library_update(cat_id).await?))
}

pub(super) async fn list_backups(
    State(state): State<ApiState>,
) -> Result<Json<Vec<BackupFileInfo>>, ApiError> {
    Ok(Json(state.engine.list_backup_snapshots().await?))
}

pub(super) async fn create_backup(
    State(state): State<ApiState>,
) -> Result<(StatusCode, Json<BackupFileInfo>), ApiError> {
    let info = state.engine.create_backup_snapshot().await?;
    Ok((StatusCode::CREATED, Json(info)))
}

pub(super) async fn export_backup(State(state): State<ApiState>) -> Result<Response, ApiError> {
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

pub(super) async fn download_backup_snapshot(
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

pub(super) async fn import_backup(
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

pub(super) async fn list_trackers(
    State(state): State<ApiState>,
) -> Result<Json<Vec<TrackerAccountInfo>>, ApiError> {
    Ok(Json(state.engine.list_tracker_accounts().await?))
}

#[derive(Debug, Deserialize)]
pub(super) struct ConnectTrackerBody {
    username: Option<String>,
    access_token: String,
}

pub(super) async fn connect_tracker(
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

pub(super) async fn disconnect_tracker(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.engine.disconnect_tracker_account(&tracker_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn begin_tracker_oauth(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
    Json(req): Json<OAuthAuthorizeRequest>,
) -> Result<Json<OAuthAuthorizeResponse>, ApiError> {
    Ok(Json(state.engine.begin_tracker_oauth(&tracker_id, &req)?))
}

#[derive(Debug, Deserialize)]
pub(super) struct OAuthCallbackParams {
    code: String,
    state: String,
}

pub(super) async fn complete_tracker_oauth_get(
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

pub(super) async fn complete_tracker_oauth_post(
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
pub(super) struct TrackerSearchQuery {
    q: String,
}

pub(super) async fn search_tracker(
    State(state): State<ApiState>,
    Path(tracker_id): Path<String>,
    Query(query): Query<TrackerSearchQuery>,
) -> Result<Json<Vec<TrackerSearchItem>>, ApiError> {
    Ok(Json(
        state.engine.search_tracker(&tracker_id, &query.q).await?,
    ))
}

#[derive(Debug, Serialize)]
pub(super) struct TrackerSyncResponse {
    synced: usize,
}

pub(super) async fn sync_trackers(
    State(state): State<ApiState>,
) -> Result<Json<TrackerSyncResponse>, ApiError> {
    let synced = state.engine.flush_tracker_outbox().await?;
    Ok(Json(TrackerSyncResponse { synced }))
}

pub(super) async fn list_manga_tracks(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<MangaTrack>>, ApiError> {
    Ok(Json(state.engine.list_manga_tracks(MangaId(id)).await?))
}

pub(super) async fn bind_manga_track(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Json(input): Json<UpsertMangaTrack>,
) -> Result<Json<MangaTrack>, ApiError> {
    Ok(Json(
        state.engine.bind_manga_track(MangaId(id), &input).await?,
    ))
}

pub(super) async fn unbind_manga_track(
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
pub(super) struct PullTracksBody {
    #[serde(default = "default_true")]
    mark_chapters_read: bool,
}

pub(super) async fn pull_manga_tracks(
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

pub(super) async fn run_maintenance_verify(
    State(state): State<ApiState>,
    body: Option<Json<MaintenanceVerifyOptions>>,
) -> Result<Json<MaintenanceVerifyReport>, ApiError> {
    let opts = body.map_or_else(MaintenanceVerifyOptions::default, |Json(b)| b);
    Ok(Json(state.engine.verify_library_integrity(opts).await?))
}

pub(super) async fn run_maintenance_gc(
    State(state): State<ApiState>,
    body: Option<Json<MaintenanceGcOptions>>,
) -> Result<Json<MaintenanceGcReport>, ApiError> {
    let opts = body.map_or_else(MaintenanceGcOptions::default, |Json(b)| b);
    Ok(Json(state.engine.run_storage_gc(opts).await?))
}
