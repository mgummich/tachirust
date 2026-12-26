//! Clean Core HTTP Transport (`tachirust-api`): REST v1, Server-Sent Events, OPDS 1.2 + OPDS-PSE, and Basic Auth.

pub mod auth;
pub mod error;
pub mod opds;
pub mod rest;

use std::sync::Arc;

use axum::Router;
use axum::middleware;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

use tachirust_engine::AppEngine;

pub use auth::BasicAuthCredentials;
pub use error::ApiError;

#[derive(Clone)]
pub struct ApiState {
    pub engine: Arc<AppEngine>,
    pub auth: Option<Arc<BasicAuthCredentials>>,
}

pub fn build_router(engine: Arc<AppEngine>, auth: Option<BasicAuthCredentials>) -> Router {
    let state = ApiState {
        engine,
        auth: auth.map(Arc::new),
    };

    Router::new()
        .nest("/api/v1", rest::router())
        .nest("/api/opds/v1.2", opds::router())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_basic_auth,
        ))
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
