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

/// Transport configuration for constructing the HTTP/SSE/OPDS router via [`build_router_with_config`].
pub struct ApiRouterConfig {
    pub auth: Option<BasicAuthCredentials>,
    pub enable_embedded_ui: bool,
    pub extra_protected_routes: Router,
    pub allowed_hosts: Vec<String>,
    pub trusted_proxies: Vec<IpCidr>,
}

impl Default for ApiRouterConfig {
    fn default() -> Self {
        Self {
            auth: None,
            enable_embedded_ui: true,
            extra_protected_routes: Router::new(),
            allowed_hosts: Vec::new(),
            trusted_proxies: Vec::new(),
        }
    }
}

impl ApiRouterConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_auth(mut self, auth: Option<BasicAuthCredentials>) -> Self {
        self.auth = auth;
        self
    }

    #[must_use]
    pub fn with_embedded_ui(mut self, enabled: bool) -> Self {
        self.enable_embedded_ui = enabled;
        self
    }

    #[must_use]
    pub fn with_extra_routes(mut self, routes: Router) -> Self {
        self.extra_protected_routes = routes;
        self
    }

    #[must_use]
    pub fn with_allowed_hosts(mut self, hosts: Vec<String>) -> Self {
        self.allowed_hosts = hosts;
        self
    }

    #[must_use]
    pub fn with_trusted_proxies(mut self, proxies: Vec<IpCidr>) -> Self {
        self.trusted_proxies = proxies;
        self
    }
}

pub fn build_router(engine: Arc<AppEngine>, auth: Option<BasicAuthCredentials>) -> Router {
    build_router_with_config(engine, ApiRouterConfig::new().with_auth(auth))
}

pub fn build_router_with_config(engine: Arc<AppEngine>, cfg: ApiRouterConfig) -> Router {
    let state = ApiState {
        engine,
        auth: cfg.auth.map(Arc::new),
        allowed_hosts: cfg
            .allowed_hosts
            .iter()
            .map(|h| auth::host_name(h.trim()))
            .collect(),
        trusted_proxies: Arc::from(cfg.trusted_proxies),
    };

    let app = Router::new()
        .nest("/api/v1", rest::router())
        .nest("/api/opds/v1.2", opds::router());

    #[cfg(feature = "embedded-ui")]
    let app = if cfg.enable_embedded_ui {
        app.merge(webui::router())
    } else {
        app
    };
    #[cfg(not(feature = "embedded-ui"))]
    let _ = cfg.enable_embedded_ui;

    app.with_state(state.clone())
        .merge(cfg.extra_protected_routes)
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
