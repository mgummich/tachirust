//! Machine-readable OpenAPI 3.1.0 schema generator (`GET /api/v1/openapi.json`).

use axum::Json;
use serde_json::{Map, Value, json};

pub(crate) async fn get_openapi_json() -> Json<Value> {
    Json(build_openapi_spec())
}

#[must_use]
fn build_openapi_spec() -> Value {
    let mut paths = Map::new();
    for group in [
        system_and_source_paths(),
        library_paths(),
        ops_and_tracker_paths(),
    ] {
        if let Value::Object(map) = group {
            paths.extend(map);
        }
    }

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "TachiRust Core REST & SSE API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "100% safe-Rust, JVM-free manga library, crash-atomic CBZ downloader, and OPDS-PSE server.",
            "license": {
                "name": "MIT OR Apache-2.0",
                "identifier": "MIT OR Apache-2.0"
            }
        },
        "servers": [{ "url": "/api/v1", "description": "REST v1 Base Path" }],
        "components": {
            "securitySchemes": {
                "BasicAuth": { "type": "http", "scheme": "basic" },
                "BearerAuth": { "type": "http", "scheme": "bearer" },
                "SessionCookie": {
                    "type": "apiKey",
                    "in": "cookie",
                    "name": "tachirust_session"
                }
            },
            "schemas": {
                "ProblemDetails": {
                    "type": "object",
                    "required": ["type", "title", "status", "detail"],
                    "properties": {
                        "type": { "type": "string" },
                        "title": { "type": "string" },
                        "status": { "type": "integer" },
                        "detail": { "type": "string" }
                    }
                }
            }
        },
        "security": [
            { "BasicAuth": [] },
            { "BearerAuth": [] },
            { "SessionCookie": [] }
        ],
        "paths": Value::Object(paths)
    })
}

fn system_and_source_paths() -> Value {
    json!({
        "/health": { "get": { "summary": "Authenticated server health and queue counts" } },
        "/health/live": { "get": { "summary": "Unauthenticated container liveness probe", "security": [] } },
        "/openapi.json": { "get": { "summary": "OpenAPI 3.1.0 machine-readable specification" } },
        "/metrics": { "get": { "summary": "Prometheus / OpenMetrics text exposition" } },
        "/events": { "get": { "summary": "Live Server-Sent Events stream" } },
        "/auth/status": { "get": { "summary": "Authentication mode and session check", "security": [] } },
        "/auth/login": { "post": { "summary": "Argon2id login issuing persistent Bearer & sliding HttpOnly session cookie", "security": [] } },
        "/auth/logout": { "post": { "summary": "Revoke active session token" } },
        "/auth/logout-all": { "post": { "summary": "Revoke all active session tokens across every device" } },
        "/history": { "get": { "summary": "Recent reading history ordered by last_read_at DESC" } },
        "/sources": { "get": { "summary": "List registered Local, Native, Declarative, and WASM/.aix sources" } },
        "/sources/search-all": {
            "get": { "summary": "Bounded concurrent cross-source catalog search with per-source fault isolation" },
            "post": { "summary": "Bounded concurrent cross-source catalog search with source subset and timeout controls" }
        },
        "/sources/lookup-url": { "post": { "summary": "Resolve pasted manga/chapter URL to source and entry" } },
        "/sources/{slug}/filters": { "get": { "summary": "Typed filter schema descriptors for a source" } },
        "/sources/{slug}/icon": { "get": { "summary": "Source icon image" } },
        "/sources/{slug}/settings": {
            "get": { "summary": "Read per-source JSON configuration" },
            "put": { "summary": "Update and hot-reload per-source JSON configuration" }
        },
        "/sources/{slug}/settings/schema": { "get": { "summary": "UI settings schema for a source" } },
        "/sources/{slug}/listings/{kind}": { "get": { "summary": "Paginated popular or latest listing" } },
        "/sources/{slug}/search": {
            "get": { "summary": "Paginated keyword & JSON-encoded filter search" },
            "post": { "summary": "Paginated keyword & typed FilterValue array search" }
        },
        "/sources/{slug}/import": { "post": { "summary": "Import manga details & chapters into SQLite" } }
    })
}

fn library_paths() -> Value {
    json!({
        "/mangas": { "get": { "summary": "Query library with FTS5, category, unread/downloaded/status/tracked filters, sorting, and keyset cursor pagination (limit, after_id)" } },
        "/mangas/{id}": {
            "get": { "summary": "Get manga details and counts" },
            "patch": { "summary": "Update library flag, update_strategy, reader/chapter flags, or scanlator_filter" }
        },
        "/mangas/{id}/refresh": { "post": { "summary": "Refresh manga metadata and non-destructively merge chapters" } },
        "/mangas/{id}/cover": {
            "get": { "summary": "Stream cached or custom manga cover image" },
            "put": { "summary": "Upload custom cover override" },
            "delete": { "summary": "Reset custom cover override" }
        },
        "/mangas/{id}/categories": { "put": { "summary": "Replace category assignments for a manga" } },
        "/mangas/{id}/chapters": { "get": { "summary": "List chapters ordered by source_order DESC" } },
        "/mangas/{id}/chapters/{chapter_id}/read-previous": { "post": { "summary": "Mark target chapter and all earlier chapters read/unread" } },
        "/mangas/{id}/tracks": {
            "get": { "summary": "List external tracker bindings for a manga" },
            "put": { "summary": "Bind or update external tracker entry" }
        },
        "/mangas/{id}/tracks/pull": { "post": { "summary": "Pull remote reading progress, status, and score from bound trackers and optionally mark chapters read" } },
        "/mangas/{id}/tracks/{tracker_id}": { "delete": { "summary": "Unbind external tracker entry" } },
        "/chapters/batch": { "post": { "summary": "Batch mark chapters read/unread or bookmarked" } },
        "/chapters/{id}": {
            "get": { "summary": "Get single chapter metadata" },
            "patch": { "summary": "Update chapter read/page/bookmark progress" }
        },
        "/chapters/{id}/cbz": { "get": { "summary": "Stream downloaded or on-demand packaged CBZ archive with ComicInfo.xml" } },
        "/chapters/{id}/pages": { "get": { "summary": "Resolve chapter page list" } },
        "/chapters/{id}/pages/{index}": { "get": { "summary": "Stream verified page image with optional resize/WebP transcoding" } },
        "/chapters/{id}/download": { "delete": { "summary": "Delete downloaded CBZ archive from disk" } },
        "/categories": { "get": { "summary": "List categories" }, "post": { "summary": "Create category" } },
        "/categories/{id}": { "patch": { "summary": "Update category" }, "delete": { "summary": "Delete category" } }
    })
}

fn ops_and_tracker_paths() -> Value {
    json!({
        "/downloads": {
            "get": { "summary": "List persistent download queue" },
            "post": { "summary": "Enqueue chapter IDs for atomic CBZ download" },
            "delete": { "summary": "Clear queued and failed jobs" }
        },
        "/downloads/pause": { "post": { "summary": "Pause download workers" } },
        "/downloads/resume": { "post": { "summary": "Resume download workers" } },
        "/downloads/{job_id}": { "patch": { "summary": "Reorder download job priority" }, "delete": { "summary": "Cancel download job" } },
        "/downloads/{job_id}/retry": { "post": { "summary": "Retry failed download job" } },
        "/maintenance/verify": { "post": { "summary": "Audit and optionally repair downloaded CBZ archives, custom covers, orphan files, and manga rollup counters" } },
        "/maintenance/gc": { "post": { "summary": "Prune expired auth sessions, enforce/clear disk caches, clean staging artifacts, and remove orphan CBZ files" } },
        "/plugins/repos": { "get": { "summary": "List plugin repos" }, "post": { "summary": "Add plugin repo" }, "delete": { "summary": "Remove plugin repo" } },
        "/plugins/catalog": { "get": { "summary": "Fetch merged remote plugin catalog" } },
        "/plugins/install": { "post": { "summary": "Hot-install .wasm, .aix, or .toml plugin" } },
        "/plugins/declarative": { "post": { "summary": "Install declarative TOML or Madara preset" } },
        "/plugins/{slug}": { "delete": { "summary": "Uninstall dynamic plugin" } },
        "/updater/status": { "get": { "summary": "Current library updater status" } },
        "/updater/run": { "post": { "summary": "Trigger manual library refresh" } },
        "/backups": { "get": { "summary": "List retained .tachibk snapshots" }, "post": { "summary": "Create .tachibk snapshot" } },
        "/backups/export": { "get": { "summary": "Stream .tachibk backup download" } },
        "/backups/import": { "post": { "summary": "Monotonically restore .tachibk / .proto.gz backup" } },
        "/backups/{filename}": { "get": { "summary": "Download named .tachibk snapshot" } },
        "/trackers": { "get": { "summary": "List tracker connectors and status" } },
        "/trackers/sync": { "post": { "summary": "Flush pending tracker outbox entries" } },
        "/trackers/{tracker_id}/account": { "put": { "summary": "Connect tracker via direct token" }, "delete": { "summary": "Disconnect tracker" } },
        "/trackers/{tracker_id}/oauth/authorize": { "post": { "summary": "Begin OAuth2 + PKCE authorization flow" } },
        "/trackers/{tracker_id}/oauth/callback": { "get": { "summary": "Complete browser OAuth2 + PKCE callback" }, "post": { "summary": "Complete OAuth2 + PKCE code exchange" } },
        "/trackers/{tracker_id}/search": { "get": { "summary": "Search remote tracker catalog" } }
    })
}
