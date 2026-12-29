//! Core REST v1 router (`/api/v1/*`) organized by domain feature modules.

mod auth;
mod downloads;
mod library;
mod ops;
mod sources;
mod system;

use axum::Router;
use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use bytes::BytesMut;
use tokio::io::AsyncReadExt;

use tachirust_domain::MediaPayload;
use tachirust_engine::ExportedCbzStream;

use crate::ApiState;

pub(crate) const MIB: usize = 1024 * 1024;

pub(super) const fn default_page() -> u32 {
    1
}

pub(super) const fn default_true() -> bool {
    true
}

pub(crate) fn router() -> Router<ApiState> {
    Router::new()
        .route("/health", get(system::get_health))
        .route("/health/live", get(system::get_liveness))
        .route("/openapi.json", get(crate::openapi::get_openapi_json))
        .route("/metrics", get(system::get_prometheus_metrics))
        .route("/history", get(system::get_reading_history))
        .route("/events", get(system::sse_events))
        .route("/auth/status", get(auth::auth_status))
        .route("/auth/login", post(auth::auth_login))
        .route("/auth/logout", post(auth::auth_logout))
        .route("/auth/logout-all", post(auth::auth_logout_all))
        .route("/sources", get(sources::list_sources))
        .route(
            "/sources/search-all",
            get(sources::search_all_sources_get).post(sources::search_all_sources_post),
        )
        .route("/sources/lookup-url", post(sources::lookup_source_url))
        .route("/sources/{slug}/filters", get(sources::get_source_filters))
        .route("/sources/{slug}/icon", get(sources::get_source_icon))
        .route(
            "/sources/{slug}/settings",
            get(sources::get_source_settings).put(sources::put_source_settings),
        )
        .route(
            "/sources/{slug}/settings/schema",
            get(sources::get_source_settings_schema),
        )
        .route(
            "/sources/{slug}/listings/{kind}",
            get(sources::get_source_listing),
        )
        .route(
            "/sources/{slug}/search",
            get(sources::search_source).post(sources::search_source_post),
        )
        .route("/sources/{slug}/import", post(sources::import_source_manga))
        .route(
            "/plugins/repos",
            get(sources::list_plugin_repos)
                .post(sources::add_plugin_repo)
                .delete(sources::remove_plugin_repo),
        )
        .route("/plugins/catalog", get(sources::get_plugin_catalog))
        .route(
            "/plugins/install",
            // 16 MiB package, sent as base64
            post(sources::install_plugin).layer(DefaultBodyLimit::max(24 * MIB)),
        )
        .route(
            "/plugins/declarative",
            post(sources::install_declarative_plugin),
        )
        .route("/plugins/{slug}", delete(sources::uninstall_plugin))
        .route("/mangas", get(library::list_mangas))
        .route(
            "/mangas/{id}",
            get(library::get_manga).patch(library::patch_manga),
        )
        .route("/mangas/{id}/refresh", post(library::refresh_manga))
        .route(
            "/mangas/{id}/cover",
            get(library::get_manga_cover)
                .put(library::upload_custom_manga_cover)
                .delete(library::reset_custom_manga_cover)
                .layer(DefaultBodyLimit::max(16 * MIB)),
        )
        .route(
            "/mangas/{id}/categories",
            put(library::set_manga_categories),
        )
        .route("/mangas/{id}/chapters", get(library::list_chapters))
        .route(
            "/mangas/{id}/chapters/{chapter_id}/read-previous",
            post(library::mark_previous_chapters_read),
        )
        .route(
            "/mangas/{id}/tracks",
            get(ops::list_manga_tracks).put(ops::bind_manga_track),
        )
        .route("/mangas/{id}/tracks/pull", post(ops::pull_manga_tracks))
        .route(
            "/mangas/{id}/tracks/{tracker_id}",
            delete(ops::unbind_manga_track),
        )
        .route("/chapters/batch", post(library::batch_chapters))
        .route(
            "/chapters/{id}",
            get(library::get_chapter).patch(library::patch_chapter),
        )
        .route("/chapters/{id}/cbz", get(library::export_chapter_cbz))
        .route("/chapters/{id}/pages", get(library::list_chapter_pages))
        .route(
            "/chapters/{id}/pages/{index}",
            get(library::stream_chapter_page),
        )
        .route(
            "/chapters/{id}/download",
            delete(library::delete_chapter_download),
        )
        .route("/maintenance/verify", post(ops::run_maintenance_verify))
        .route("/maintenance/gc", post(ops::run_maintenance_gc))
        .route(
            "/categories",
            get(library::list_categories).post(library::create_category),
        )
        .route(
            "/categories/{id}",
            patch(library::patch_category).delete(library::delete_category),
        )
        .route(
            "/downloads",
            get(downloads::list_downloads)
                .post(downloads::enqueue_downloads)
                .delete(downloads::clear_downloads),
        )
        .route("/downloads/pause", post(downloads::pause_downloads))
        .route("/downloads/resume", post(downloads::resume_downloads))
        .route(
            "/downloads/{job_id}",
            patch(downloads::reorder_download).delete(downloads::cancel_download),
        )
        .route("/downloads/{job_id}/retry", post(downloads::retry_download))
        .route("/updater/status", get(ops::get_updater_status))
        .route("/updater/run", post(ops::run_updater))
        .route("/backups", get(ops::list_backups).post(ops::create_backup))
        .route("/backups/export", get(ops::export_backup))
        .route(
            "/backups/import",
            post(ops::import_backup).layer(DefaultBodyLimit::max(64 * MIB)),
        )
        .route("/backups/{filename}", get(ops::download_backup_snapshot))
        .route("/trackers", get(ops::list_trackers))
        .route("/trackers/sync", post(ops::sync_trackers))
        .route(
            "/trackers/{tracker_id}/account",
            put(ops::connect_tracker).delete(ops::disconnect_tracker),
        )
        .route(
            "/trackers/{tracker_id}/oauth/authorize",
            post(ops::begin_tracker_oauth),
        )
        .route(
            "/trackers/{tracker_id}/oauth/callback",
            get(ops::complete_tracker_oauth_get).post(ops::complete_tracker_oauth_post),
        )
        .route("/trackers/{tracker_id}/search", get(ops::search_tracker))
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
