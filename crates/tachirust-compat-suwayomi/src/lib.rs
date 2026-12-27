//! Optional Clean-Room Suwayomi Compatibility Adapter (`tachirust-compat-suwayomi`).
//!
//! Mounts `/api/graphql` (HTTP POST queries/mutations, GraphiQL IDE, and `graphql-transport-ws` /
//! `graphql-ws` WebSocket subscriptions) plus legacy singular `/api/v1/manga/...` media routes
//! on top of `tachirust-engine` without coupling core domain models to GraphQL or APK concepts.

pub mod schema;
pub mod types;

use std::str::FromStr;
use std::sync::Arc;

use async_graphql::http::{
    ALL_WEBSOCKET_PROTOCOLS, GraphiQLSource, WebSocket as GqlWebSocket, WsMessage,
};
use async_graphql::{BatchRequest, Data, Schema};
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;

use tachirust_api::ApiError;
use tachirust_domain::{ChapterId, DomainError, MangaId, MediaPayload};
use tachirust_engine::AppEngine;

pub use schema::{MutationRoot, QueryRoot, SubscriptionRoot};
pub use types::LongString;

pub type SuwayomiSchema = Schema<QueryRoot, MutationRoot, SubscriptionRoot>;

#[derive(Clone)]
struct CompatState {
    engine: Arc<AppEngine>,
    schema: SuwayomiSchema,
}

#[must_use]
pub fn build_schema(engine: Arc<AppEngine>) -> SuwayomiSchema {
    Schema::build(QueryRoot, MutationRoot, SubscriptionRoot)
        .data(engine)
        .finish()
}

/// Builds the stateless Axum router exposing `/api/graphql` (HTTP + WS) and legacy Suwayomi media routes.
pub fn build_compat_router(engine: Arc<AppEngine>) -> Router {
    let schema = build_schema(Arc::clone(&engine));
    let state = CompatState { engine, schema };

    Router::new()
        .route("/api/graphql", get(graphql_get_or_ws).post(graphql_post))
        .route("/api/v1/settings/about", get(legacy_about))
        .route("/api/v1/manga/{id}/thumbnail", get(legacy_manga_thumbnail))
        .route(
            "/api/v1/manga/{manga_id}/chapter/{chapter_index}/page/{page}",
            get(legacy_manga_chapter_page),
        )
        .with_state(state)
}

async fn graphql_post(State(state): State<CompatState>, body: Bytes) -> Response {
    let req: BatchRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("invalid GraphQL JSON request: {err}"),
            )
                .into_response();
        }
    };

    let resp = state.schema.execute_batch(req).await;
    let Ok(json_bytes) = serde_json::to_vec(&resp) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let mut http_resp = (StatusCode::OK, json_bytes).into_response();
    http_resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    http_resp
}

async fn graphql_get_or_ws(
    State(state): State<CompatState>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    if let Ok(ws_upgrade) = ws {
        let protocol = headers
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|val| val.to_str().ok())
            .and_then(|protocols| {
                protocols
                    .split(',')
                    .find_map(|p| async_graphql::http::WebSocketProtocols::from_str(p.trim()).ok())
            });

        let mut upgrade = ws_upgrade.protocols(ALL_WEBSOCKET_PROTOCOLS);
        if let Some(sec_proto) = protocol {
            upgrade = upgrade.protocols([sec_proto.sec_websocket_protocol()]);
            let schema = state.schema.clone();
            return upgrade.on_upgrade(move |socket| handle_graphql_ws(socket, schema, sec_proto));
        }
        let schema = state.schema.clone();
        return upgrade.on_upgrade(move |socket| {
            handle_graphql_ws(
                socket,
                schema,
                async_graphql::http::WebSocketProtocols::GraphQLWS,
            )
        });
    }

    let html = GraphiQLSource::build()
        .endpoint("/api/graphql")
        .subscription_endpoint("/api/graphql")
        .finish();
    Html(html).into_response()
}

async fn handle_graphql_ws(
    socket: WebSocket,
    schema: SuwayomiSchema,
    protocol: async_graphql::http::WebSocketProtocols,
) {
    let (mut ws_tx, ws_rx) = socket.split();

    let incoming = ws_rx.filter_map(|msg_res| async move {
        match msg_res {
            Ok(Message::Text(t)) => Some(t.to_string()),
            Ok(Message::Binary(b)) => String::from_utf8(b.to_vec()).ok(),
            _ => None,
        }
    });

    let mut gql_stream = Box::pin(
        GqlWebSocket::new(schema, incoming, protocol)
            .on_connection_init(|_| async { Ok(Data::default()) }),
    );

    while let Some(out_msg) = gql_stream.next().await {
        match out_msg {
            WsMessage::Text(text) => {
                if ws_tx.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            WsMessage::Close(code, reason) => {
                let _ = ws_tx
                    .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code,
                        reason: reason.into(),
                    })))
                    .await;
                break;
            }
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyAboutDto {
    name: &'static str,
    version: &'static str,
    build_type: &'static str,
    revision: &'static str,
}

async fn legacy_about() -> Json<LegacyAboutDto> {
    Json(LegacyAboutDto {
        name: "TachiRust",
        version: env!("CARGO_PKG_VERSION"),
        build_type: "Stable",
        revision: "clean-room",
    })
}

async fn legacy_manga_thumbnail(
    State(state): State<CompatState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let payload = state.engine.get_manga_cover(MangaId(id)).await?;
    Ok(compat_media_response(payload, &headers))
}

async fn legacy_manga_chapter_page(
    State(state): State<CompatState>,
    Path((manga_id, chapter_index, page)): Path<(i64, i64, u32)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let chapters = state.engine.list_chapters(MangaId(manga_id)).await?;
    // Match either by `source_order == chapter_index` or by 1-based / 0-based fallback
    let target = chapters
        .iter()
        .find(|c| c.source_order == chapter_index || c.id == ChapterId(chapter_index))
        .ok_or_else(|| {
            DomainError::NotFound(format!(
                "chapter index/id {chapter_index} not found on manga {manga_id}"
            ))
        })?;

    let payload = state
        .engine
        .stream_chapter_page(target.id, page, false)
        .await?;
    Ok(compat_media_response(payload, &headers))
}

fn compat_media_response(payload: MediaPayload, req_headers: &HeaderMap) -> Response {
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
