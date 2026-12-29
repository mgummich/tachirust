# Changelog

All notable changes to **TachiRust** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- Clean-room specification (`docs/CLEAN_ROOM_SPEC.md`) and multi-crate system architecture (`docs/ARCHITECTURE.md`).
- Open-source repository governance: dual `MIT OR Apache-2.0` licensing, clean-room `CONTRIBUTING.md`, `SECURITY.md`, `CODE_OF_CONDUCT.md`, `cargo-deny` policy, and CI pipeline.
- Phase 1 MVP Core crates:
  - `tachirust-domain`: Strongly-typed domain entities, deterministic 63-bit numeric source IDs, error taxonomy, and `MangaSource` trait.
  - `tachirust-net`: `reqwest` + `rustls` HTTP client with DNS/IP SSRF blocking, per-host token-bucket rate limiting, and image magic-byte validation.
  - `tachirust-storage`: Split SQLite WAL pool (1 serialized writer + N concurrent readers), FTS5 full-text library search, `ComicInfo.xml` metadata generator/parser, and crash-atomic `.cbz` packager/reader.
  - `tachirust-sources`: Source registry, `LocalSource` (directory & `.cbz` indexing with natural sort), and native `MangaDexSource` (API v5).
  - `tachirust-engine`: Library & category management, non-destructive chapter refresh, unified page streaming pipeline with bounded disk cache, persistent crash-recovering download queue, and real-time `EventBus`.
  - `tachirust-api` & `tachirust-server`: Idiomatic REST v1 API (RFC 9457 errors), Server-Sent Events (`/api/v1/events`), OPDS 1.2 + OPDS-PSE v1.1 streaming feeds (`/api/opds/v1.2`), HTTP Basic Auth middleware, and TOML/ENV configuration.
- Phase 2 Sandboxed WASM & Declarative Ecosystem:
  - Capability-free `wasmtime` sandbox host (`32 MiB` memory ceiling, CPU instruction fuel metering, `20s` epoch deadline interruption, and per-call `Slab` handle arena preventing memory leaks).
  - First-party `WasmNativeSource` (`.wasm` self-describing JSON/HTML-selector ABI) and clean-room `AidokuAixSource` (`.aix` ZIP package loader + `std`/`net`/`html`/`json`/`defaults`/`env` host ABI + fallback stubbing).
  - Zero-code `DeclarativeSource` TOML + CSS scraper engine with lazy-image attribute chains, `Referer` injection, and built-in WordPress Madara preset generator.
  - Hot-install/uninstall REST endpoints (`/api/v1/plugins/*`), SHA-256 package verification, TachiRust + Aidoku `index.min.json` repository catalog sync, startup plugin auto-loader, and per-source JSON settings.
- Phase 3 Frontend & Compatibility Layer:
  - Embedded ultra-lightweight WebUI (`tachirust-api` feature `embedded-ui`, zero external CDN requests, strict CSP) covering Library FTS5 search, Categories, Source Catalog Browse, 3-mode Manga Reader (Webtoon, LTR, RTL), live SSE Download Queue, and browser `.wasm`/`.aix`/Madara Plugin Installer.
  - Optional `tachirust-compat-suwayomi` crate (`compat-suwayomi` feature) mounting `/api/graphql` (queries, mutations, GraphiQL IDE, and `graphql-transport-ws` / `graphql-ws` WebSocket subscriptions) plus legacy singular `/api/v1/manga/*` media routes, mapping WASM/native sources cleanly onto virtual `SourceType` and `ExtensionType` GraphQL nodes.
- Phase 4 Automation, Backups, Trackers & Hardening:
  - `tachirust-backup`: Clean-room Mihon `.tachibk` / `.proto.gz` protobuf exporter, 64 MiB decompression-bounded monotonic importer (preserving newer reading progress and unmapped numeric sources), and scheduled snapshot rotation.
  - `tachirust-trackers`: AniList, MyAnimeList, and MangaUpdates connectors with automatic chapter progress advancement and resilient SQLite outbox retries.
  - Automated Library Updater (`tachirust-engine::updater`) with scheduled interval loop, smart skip policies (`skip_completed`, `skip_unread`, `skip_unstarted`, excluded categories, `OnlyFetchOnce`), and new-chapter auto-download triggers.
  - Argon2id password verification (supporting `$argon2id$...` PHC hashes), 256-bit CSPRNG `Bearer` + `HttpOnly` session cookies (`/api/v1/auth/login` & `/logout`), FlareSolverr Cloudflare challenge bridge (`tachirust-net::flaresolverr`), and semaphore-bounded on-the-fly WebP/resize page transcoding (`?max_width=&format=webp` and OPDS-PSE `width={maxWidth}`).
- Phase 5 Production Polish, Observability & Deployment:
  - Library sort modes (`title`, `unread_count`, `last_read`, `latest_upload`, `date_added`), Continue Reading history (`/api/v1/history` + WebUI History view), custom cover upload/reset (`PUT|DELETE /api/v1/mangas/{id}/cover`), and download queue clear/reorder (`DELETE /api/v1/downloads`, `PATCH /api/v1/downloads/{job_id}`).
  - Outbound HTTP/HTTPS proxy support (`network.proxy_url`), OpenMetrics/Prometheus `/api/v1/metrics` endpoint, OPDS `/api/opds/v1.2/continue` and `/api/opds/v1.2/latest` feeds, and expanded Suwayomi GraphQL mutations (`updateCategory`, `deleteCategory`, `updateMangaCategories`, `clearDownloader`, `deleteDownloadedChapter`).
  - Production deployment & release suite: multi-stage distroless `Dockerfile`, `docker-compose.yml` (with optional FlareSolverr profile), hardened `deploy/tachirust.service` (`MemoryMax=384M`), multi-arch `.github/workflows/release.yml`, `docs/DEPLOYMENT.md`, and `docs/PLUGIN_DEVELOPMENT.md`.
- Phase 6 Full Spec Parity, Plugin SDK & Upstream WebUI Compatibility:
  - SOCKS5 outbound proxy support (`reqwest/socks`), `0600`-protected crash-atomic persistent disk cookie & FlareSolverr clearance jar, and pure-Rust local `.epub` (OPF + spine XHTML/SVG) and image-embedded `.pdf` readers alongside folders and `.cbz`.
  - Typed source filter schemas (`GET /api/v1/sources/{slug}/filters`), active filter evaluation across MangaDex, Declarative, Native WASM, and Aidoku `.aix` (`Payload/filters.json`, `Payload/settings.json`, `POST` bodies, `defaults::set`, `modify_image_request`, and packaged icons), plus the `sdk/tachirust-plugin-sdk` safe Rust guest SDK crate.
  - Per-source active download concurrency limit (`downloads.max_concurrent_per_source`), extra library filters (`downloaded_only`, `status`, `tracked_only`), one-call mark-previous-chapters-read (`POST /api/v1/mangas/{id}/chapters/{chapter_id}/read-previous`), deep URL lookup (`POST /api/v1/sources/lookup-url`), scanlator allow/block auto-download filtering, and tracker OAuth2 + PKCE authorization/callback endpoints with automatic token refresh.
  - Machine-readable OpenAPI 3.1 schema (`GET /api/v1/openapi.json`), distroless `tachirust --healthcheck` CLI probe (`GET /api/v1/health/live`), OPDS `/sources` catalog feeds and `pse:lastReadDate`, WebUI Argon2id login modal + custom cover/category/tracker/filter controls, and full `Suwayomi-WebUI` GraphQL parity (`settings`/`setSettings`, `*.meta` key-value storage, `source.filters`/`preferences`, `installExternalExtension`, `restoreBackup`, and `updateStatusChanged` subscription).
- Phase 7 Production Hardening, Global Search, Extended Trackers & Maintenance:
  - Deterministic keyset cursor pagination (`limit`, `after_id`, RFC 8288 `Link: <...>; rel="next"`) across REST `/api/v1/mangas` and OPDS 1.2 feeds backed by SQLite trigger-materialized manga rollup counters and composite covering indexes (`0004_manga_rollup_triggers.sql`).
  - Persistent SQLite authentication sessions (`0005_auth_sessions.sql`) bound to credential fingerprints with 24-hour debounced sliding cookie renewal, automatic HTTPS `; Secure` cookie detection, opt-in `server.trusted_proxies` (`TACHIRUST_TRUSTED_PROXIES`) CIDR hop validation, per-client IP / IPv6 `/64` login backoff sharding, global session revocation (`POST /api/v1/auth/logout-all`), and automated RSS memory & throughput budget verification (`crates/tachirust-api/tests/resource_budgets.rs`).
  - Bounded concurrent cross-source catalog search (`GET|POST /api/v1/sources/search-all`) with per-source timeouts, NSFW filtering, isolated source failure reporting, and WebUI "All Sources (Global Search)" grouped browse mode.
  - Kitsu (`sync_id = 3`) and Shikimori (`sync_id = 4`, including OAuth2 authorization/callback/refresh) tracker connectors, `.tachibk` sync-ID round-trip support, and two-way remote progress pull sync (`POST /api/v1/mangas/{id}/tracks/pull`).
  - Universal streaming chapter `.cbz` export (`GET /api/v1/chapters/{id}/cbz`) with `ComicInfo.xml` generation for downloaded, local folder/EPUB/PDF, and remote chapters, plus library/archive integrity auditing, self-repair, and storage garbage collection (`POST /api/v1/maintenance/verify`, `POST /api/v1/maintenance/gc`).
