//! Zero-dependency embedded lightweight WebUI (`< 35 KB` uncompressed) compiled into the single binary.

use axum::Router;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::ApiState;

const INDEX_HTML: &str = include_str!("../assets/index.html");
const STYLE_CSS: &str = include_str!("../assets/style.css");
const APP_JS: &str = include_str!("../assets/app.js");
const FAVICON_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\">\
  <rect width=\"64\" height=\"64\" rx=\"12\" fill=\"#e06c3b\"/>\
  <text x=\"32\" y=\"42\" font-family=\"sans-serif\" font-size=\"28\" font-weight=\"800\" \
  text-anchor=\"middle\" fill=\"#ffffff\">TR</text></svg>";

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/", get(serve_index))
        .route("/assets/style.css", get(serve_css))
        .route("/assets/app.js", get(serve_js))
        .route("/favicon.svg", get(serve_favicon))
}

async fn serve_index() -> Response {
    let mut resp = (StatusCode::OK, INDEX_HTML).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' https: http: data:; style-src 'self' 'unsafe-inline'; script-src 'self'",
        ),
    );
    resp
}

async fn serve_css() -> Response {
    static_asset(STYLE_CSS, "text/css; charset=utf-8")
}

async fn serve_js() -> Response {
    static_asset(APP_JS, "application/javascript; charset=utf-8")
}

async fn serve_favicon() -> Response {
    static_asset(FAVICON_SVG, "image/svg+xml; charset=utf-8")
}

fn static_asset(body: &'static str, content_type: &'static str) -> Response {
    let mut resp = (StatusCode::OK, body).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    resp
}
