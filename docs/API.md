# TachiRust — REST, SSE & OPDS API Reference

All core JSON endpoints live under `/api/v1`. Errors follow **RFC 9457 Problem Details** (`application/problem+json`):

```json
{
  "type": "about:blank",
  "title": "Not Found",
  "status": 404,
  "detail": "Manga 42 does not exist"
}
```

---

## 1. System & Events

### `GET /api/v1/health` | `GET /api/v1/health/live`
`/health` returns authenticated server health, version, source count, library count, and download queue summary. `/health/live` is an unauthenticated zero-metadata container liveness probe (`{"status":"ok"}`) used by `tachirust --healthcheck`.

### `GET /api/v1/openapi.json`
Machine-readable **OpenAPI 3.1.0** schema covering all REST v1 endpoints, security schemes, and RFC 9457 error responses.

### `GET /api/v1/metrics`
Prometheus / OpenMetrics (`text/plain; version=0.0.4`) exposition endpoint exporting library, source, queue, and updater gauges.

### `GET /api/v1/history?limit=50`
Lists recently read chapters ordered by `last_read_at DESC` for Continue Reading views.

### `GET /api/v1/events`
Server-Sent Events (`text/event-stream`) feed emitting real-time JSON events:
- `library.updated` — `{ "manga_id": 1, "in_library": true }`
- `chapters.refreshed` — `{ "manga_id": 1, "total_chapters": 24 }`
- `download.queued` — `{ "job_id": 5, "chapter_id": 12 }`
- `download.progress` — `{ "job_id": 5, "chapter_id": 12, "pages_done": 8, "pages_total": 19 }`
- `download.completed` — `{ "job_id": 5, "chapter_id": 12 }`
- `download.failed` — `{ "job_id": 5, "chapter_id": 12, "error": "..." }`
- `download.queue_state` — `{ "paused": false }`

---

## 2. Sources & Catalog Discovery

### `GET /api/v1/sources`
Lists registered sources (`slug`, `numeric_id`, `driver_kind`, `name`, `lang`, `version`, `content_rating`).

### `GET /api/v1/sources/{slug}/listings/{kind}?page=1`
Fetches catalog pages where `{kind}` is `popular` or `latest`.

### `GET /api/v1/sources/{slug}/filters` | `GET /api/v1/sources/{slug}/icon`
Returns typed filter descriptors (`text`, `select`, `multi_select`, `tri_state`, `sort`, `check`) or streams the source icon image.

### `GET /api/v1/sources/{slug}/search?q={query}&page=1&filters={json}` | `POST /api/v1/sources/{slug}/search`
Searches a source catalog by keyword and typed `FilterValue` array (`{ "q": "...", "page": 1, "filters": [{"id": "status", "value": "ongoing"}] }`).

### `POST /api/v1/sources/lookup-url`
Resolves a pasted manga or chapter URL across all installed sources (`{ "url": "https://...", "import": true }`).

### `POST /api/v1/sources/{slug}/import`
Fetches full manga details + chapters from `{slug}` by `source_key` and persists the manga in SQLite (optionally adding directly to library).
```json
{
  "source_key": "a96676e5-8ae2-425e-b549-7f15dd34a6d8",
  "add_to_library": true
}
```

### `GET /api/v1/sources/{slug}/settings` | `PUT /api/v1/sources/{slug}/settings`
Reads or replaces the per-source JSON settings object persisted in SQLite and hot-reloads sandboxed plugin configuration.

---

## 2b. Sandboxed Plugins & Repositories (`.wasm`, Aidoku `.aix`, Declarative `.toml`)

### `GET /api/v1/plugins/repos` | `POST /api/v1/plugins/repos` | `DELETE /api/v1/plugins/repos`
Lists, registers (`{ "url": "https://...", "name": "..." }`), or removes (`{ "url": "https://..." }`) remote plugin repositories (supports both TachiRust JSON indexes and Aidoku `index.min.json` repositories).

### `GET /api/v1/plugins/catalog`
Fetches and merges available plugins across configured repositories, annotating each entry with `installed_version`.

### `POST /api/v1/plugins/install`
Hot-installs a `.wasm` (`wasm_wit`), Aidoku `.aix` (`wasm_aix`), or `.toml` (`declarative`) package from `download_url` or `package_base64`, enforcing optional `sha256` verification without restarting the server.

### `POST /api/v1/plugins/declarative`
Hot-installs either a raw declarative scraper (`{ "toml": "..." }`) or a one-step WordPress Madara preset:
```json
{
  "madara": {
    "slug": "decl.mysite",
    "name": "My Madara Site",
    "base_url": "https://example.org",
    "lang": "en"
  }
}
```

### `DELETE /api/v1/plugins/{slug}`
Hot-unloads a non-builtin plugin and deletes its package file while preserving any saved user library history.

---

## 3. Library, Mangas & Categories

### `GET /api/v1/mangas`
Query parameters:
- `in_library` (`true` | `false`, default `true`)
- `q` (SQLite FTS5 full-text search across title, author, artist, description, genres)
- `category_id` (filter by category ID; `0` returns uncategorized library items)
- `unread_only` (`true` | `false`)
- `downloaded_only` (`true` | `false`)
- `tracked_only` (`true` | `false`)
- `status` (`ongoing` | `completed` | `on_hiatus` | `cancelled` | `licensed` | `publishing_finished`)
- `sort_by` (`title` | `unread_count` | `last_read` | `latest_upload` | `date_added`)
- `sort_desc` (`true` | `false`)
- `limit` (`1..=500`, optional) — Enables keyset cursor pagination and emits `X-Has-More`, `X-Next-Cursor`, and RFC 8288 `Link: <...>; rel="next"` response headers
- `after_id` (positive manga ID, optional) — Resumes strictly after the cursor item in the active sort order

### `GET /api/v1/mangas/{id}`
Returns full manga record including `unread_count`, `downloaded_count`, `chapter_count`, and assigned `category_ids`.

### `PATCH /api/v1/mangas/{id}`
Updates `in_library`, `reader_flags`, `chapter_flags`, or `update_strategy`.
```json
{
  "in_library": true
}
```

### `POST /api/v1/mangas/{id}/refresh`
Refreshes manga metadata and chapters from its upstream source non-destructively (preserving read/bookmark/download state).

### `GET /api/v1/mangas/{id}/cover` | `PUT /api/v1/mangas/{id}/cover` | `DELETE /api/v1/mangas/{id}/cover`
Streams the manga cover image (custom override -> local cover -> cached upstream cover) with `ETag` caching, uploads a custom magic-byte-verified cover override, or resets to the source cover.

### `GET /api/v1/categories` | `POST /api/v1/categories`
Lists or creates library categories (`name`, `is_default`, `include_update`, `auto_download`).

### `PATCH /api/v1/categories/{id}` | `DELETE /api/v1/categories/{id}`
Updates or deletes a category.

### `PUT /api/v1/mangas/{id}/categories`
Replaces category assignments for a manga:
```json
{
  "category_ids": [1, 3]
}
```

---

## 4. Chapters & Page Streaming

### `GET /api/v1/mangas/{id}/chapters`
Lists chapters ordered by `source_order DESC`.

### `GET /api/v1/chapters/{id}`
Returns a single chapter record.

### `PATCH /api/v1/chapters/{id}`
Updates reading progress or bookmark state:
```json
{
  "is_read": true,
  "last_page_read": 18,
  "is_bookmarked": false
}
```

### `POST /api/v1/chapters/batch` | `POST /api/v1/mangas/{id}/chapters/{chapter_id}/read-previous`
Atomically updates multiple chapters (`chapter_ids`, `is_read`, `is_bookmarked`), or marks `{chapter_id}` and all earlier chapters (`source_order <= target`) read/unread in one call.

### `GET /api/v1/chapters/{id}/pages`
Resolves and returns the chapter page count and page descriptors.

### `GET /api/v1/chapters/{id}/pages/{index}`
Streams 0-indexed page `{index}` (`0..page_count`) directly from:
1. Downloaded `.cbz` archive
2. Local source archive/folder
3. Bounded disk page cache
4. Upstream source HTTP stream (verified for valid image magic bytes and cached)

Optional query parameters:
- `max_width` (`64..=4096`) — Semaphore-bounded proportional downscaling
- `format` (`webp` | `jpeg` | `png`) — On-the-fly pure-Rust image transcoding

---

## 4b. Authentication, Automated Updater, `.tachibk` Backups & Trackers

### `POST /api/v1/auth/login` | `POST /api/v1/auth/logout`
Verifies username + password via **Argon2id** (supports `$argon2id$...` PHC hashes in `config.toml`), issuing a 256-bit `Bearer` token and `HttpOnly; SameSite=Lax` `tachirust_session` cookie (or returning `401 Unauthorized` `application/problem+json` on invalid credentials); `/logout` revokes the session token immediately.

### `GET /api/v1/updater/status` | `POST /api/v1/updater/run`
Returns live library refresh progress or triggers a global/category update (`{ "category_id": null }`) applying skip policies and auto-download hooks.

### `GET /api/v1/backups` | `POST /api/v1/backups` | `GET /api/v1/backups/export` | `POST /api/v1/backups/import`
Lists or creates rotated `.tachibk` snapshots on disk, streams a live `.tachibk` download, or monotonically imports a `.tachibk` / `.proto.gz` archive (raw gzip body or `{ "backup_base64": "..." }`) while preserving unmapped source entries.

### `GET /api/v1/trackers` | `PUT|DELETE /api/v1/trackers/{id}/account` | `POST /api/v1/trackers/{id}/oauth/authorize` | `GET|POST /api/v1/trackers/{id}/oauth/callback` | `GET /api/v1/trackers/{id}/search?q=` | `POST /api/v1/trackers/sync`
Manages **AniList**, **MyAnimeList**, and **MangaUpdates** accounts (via direct API token or interactive **OAuth2 + PKCE** flow with automatic refresh-token renewal), searches remote titles, and flushes pending tracker outbox entries; `GET|PUT|DELETE /api/v1/mangas/{id}/tracks` manages per-manga bindings.

---

## 5. Crash-Safe Download Queue

### `GET /api/v1/downloads`
Lists queued, active, and failed download jobs plus `{ "paused": bool }`.

### `POST /api/v1/downloads`
Enqueues one or more chapters for atomic `.cbz` download:
```json
{
  "chapter_ids": [101, 102, 103]
}
```

### `POST /api/v1/downloads/pause` | `POST /api/v1/downloads/resume`
Pauses or resumes background download workers.

### `POST /api/v1/downloads/{job_id}/retry` | `DELETE /api/v1/downloads/{job_id}`
Retries a job in state `failed` (other states return `404`), or cancels/removes a job, also while it is downloading. Failed attempts are repeated automatically after 30 seconds and 2 minutes before the job becomes `failed`.

### `DELETE /api/v1/chapters/{id}/download`
Deletes a chapter's downloaded `.cbz` archive from disk and clears `is_downloaded`.

---

## 6. OPDS 1.2 & OPDS-PSE Page Streaming (`/api/opds/v1.2`)

| Endpoint | Feed Type | Description |
| :--- | :--- | :--- |
| `GET /api/opds/v1.2` | Navigation | Root OPDS catalog + OpenSearch link |
| `GET /api/opds/v1.2/opensearch.xml` | OpenSearch | XML search template descriptor |
| `GET /api/opds/v1.2/library?q=&limit=&after_id=` | Navigation | Library series feed with FTS5 search and Atom `<link rel="next">` keyset pagination (default `limit=50`, max `200`; also supported on `/unread`, `/continue`, `/latest`, and `/categories/{id}`) |
| `GET /api/opds/v1.2/categories` | Navigation | Categories navigation feed |
| `GET /api/opds/v1.2/categories/{id}` | Navigation | Mangas in category (`0` = Uncategorized) |
| `GET /api/opds/v1.2/unread` | Navigation | Library series with unread chapters |
| `GET /api/opds/v1.2/continue` | Navigation | Continue Reading feed ordered by recent reading activity |
| `GET /api/opds/v1.2/latest` | Navigation | Library series ordered by latest chapter upload |
| `GET /api/opds/v1.2/sources` | Navigation | Registered content sources feed |
| `GET /api/opds/v1.2/sources/{slug}` | Navigation | Remote/local source catalog feed (`?q=&page=`) |
| `GET /api/opds/v1.2/mangas/{id}` | Acquisition | Chapter entries with `.cbz` download + OPDS-PSE stream link (`pse:count`, `pse:lastRead`, `pse:lastReadDate`) |
| `GET /api/opds/v1.2/chapters/{id}/cbz` | Binary | `application/vnd.comicbook+zip` download |
| `GET /api/opds/v1.2/chapters/{id}/stream?page={n}` | Image | OPDS-PSE 0-based page stream (updates `last_page_read`) |

---

## 7. Embedded WebUI & Optional Suwayomi Compatibility Adapter

### Embedded Lightweight WebUI (Feature `embedded-ui`)
- `GET /` — Single-binary embedded SPA (zero external CDN dependencies) providing Library search, Categories, Catalog Browse, 3-mode Reader (Vertical Webtoon, Paged LTR, Manga RTL), live SSE Download Queue, and `.wasm`/`.aix`/Madara Plugin Installer.

### Optional Suwayomi Compatibility Layer (Crate `tachirust-compat-suwayomi`, Feature `compat-suwayomi`)
- `POST /api/graphql` — GraphQL queries & mutations (`aboutServer`, `mangas`, `manga`, `chapters`, `categories`, `sources`, `extensions`, `downloadStatus`, `fetchSourceManga`, `fetchMangaAndChapters`, `fetchChapterPages`, `updateManga`, `updateChapter`, `updateChapters`, `createCategory`, `enqueueChapterDownloads`, `startDownloader`, `stopDownloader`).
- `GET /api/graphql` — Negotiates `graphql-transport-ws` / `graphql-ws` WebSocket subscriptions (`downloadChanged`, `downloadStatusChanged`), or serves interactive GraphiQL IDE in browsers.
- `GET /api/v1/settings/about`, `GET /api/v1/manga/{id}/thumbnail`, `GET /api/v1/manga/{mangaId}/chapter/{chapterIndex}/page/{page}` — Legacy media and server info compatibility routes.
