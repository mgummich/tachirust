//! Clean Core HTTP Transport (`tachirust-api`): REST v1, Server-Sent Events, OPDS 1.2 + OPDS-PSE,
//! Basic Auth, and optional embedded lightweight WebUI (`embedded-ui`).

mod auth;
mod error;
mod opds;
mod openapi;
mod rest;
#[cfg(feature = "embedded-ui")]
mod webui;

use std::sync::Arc;

use axum::Router;
use axum::middleware;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

use tachirust_engine::AppEngine;

pub use auth::{BasicAuthCredentials, IpCidr};
pub use error::ApiError;
pub use rest::media_response;

#[derive(Clone)]
pub struct ApiState {
    pub engine: Arc<AppEngine>,
    pub auth: Option<Arc<BasicAuthCredentials>>,
    pub allowed_hosts: Arc<[String]>,
    pub trusted_proxies: Arc<[IpCidr]>,
}

pub fn build_router(engine: Arc<AppEngine>, auth: Option<BasicAuthCredentials>) -> Router {
    build_router_with_extra(engine, auth, true, Router::new(), &[])
}

pub fn build_router_with_extra(
    engine: Arc<AppEngine>,
    auth: Option<BasicAuthCredentials>,
    enable_embedded_ui: bool,
    extra_protected_routes: Router,
    allowed_hosts: &[String],
) -> Router {
    build_router_with_proxies(
        engine,
        auth,
        enable_embedded_ui,
        extra_protected_routes,
        allowed_hosts,
        &[],
    )
}

pub fn build_router_with_proxies(
    engine: Arc<AppEngine>,
    auth: Option<BasicAuthCredentials>,
    enable_embedded_ui: bool,
    extra_protected_routes: Router,
    allowed_hosts: &[String],
    trusted_proxies: &[IpCidr],
) -> Router {
    let state = ApiState {
        engine,
        auth: auth.map(Arc::new),
        allowed_hosts: allowed_hosts
            .iter()
            .map(|h| auth::host_name(h.trim()))
            .collect(),
        trusted_proxies: Arc::from(trusted_proxies),
    };

    let app = Router::new()
        .nest("/api/v1", rest::router())
        .nest("/api/opds/v1.2", opds::router());

    #[cfg(feature = "embedded-ui")]
    let app = if enable_embedded_ui {
        app.merge(webui::router())
    } else {
        app
    };
    #[cfg(not(feature = "embedded-ui"))]
    let _ = enable_embedded_ui;

    app.with_state(state.clone())
        .merge(extra_protected_routes)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_basic_auth,
        ))
        .layer(middleware::from_fn_with_state(
            state,
            auth::reject_foreign_sites,
        ))
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
}
