use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_stream::wrappers::BroadcastStream;

use tachirust_domain::{ReadingHistoryEntry, ServerHealth};

use crate::{ApiError, ApiState};

pub(super) async fn get_health(
    State(state): State<ApiState>,
) -> Result<Json<ServerHealth>, ApiError> {
    Ok(Json(state.engine.health().await?))
}

#[derive(Debug, Serialize)]
pub(super) struct LivenessResponse {
    status: &'static str,
}

pub(super) async fn get_liveness() -> Json<LivenessResponse> {
    Json(LivenessResponse { status: "ok" })
}

pub(super) async fn sse_events(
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

#[derive(Debug, Deserialize)]
pub(super) struct HistoryQuery {
    #[serde(default = "default_history_limit")]
    limit: u32,
}

const fn default_history_limit() -> u32 {
    50
}

pub(super) async fn get_reading_history(
    State(state): State<ApiState>,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<Vec<ReadingHistoryEntry>>, ApiError> {
    Ok(Json(state.engine.list_reading_history(q.limit).await?))
}

pub(super) async fn get_prometheus_metrics(
    State(state): State<ApiState>,
) -> Result<Response, ApiError> {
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
