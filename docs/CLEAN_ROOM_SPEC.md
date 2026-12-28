# TachiRust — Clean-Room Specification

## 1. Clean-Room Charter & Provenance Rules

TachiRust is an independent, clean-room manga server written in 100% Rust (zero JVM). To preserve strict clean-room integrity throughout development, all contributors and automated agents must adhere to the following rules:

### 1.1 Prohibited Inputs
- **Zero Upstream Source Inspection**: Reading, copying, translating, decompiling, or referencing source code (`.kt`, `.java`, build scripts, internal SQL migrations, or internal class hierarchies) from `Suwayomi/Suwayomi-Server` or `Tachidesk` is strictly forbidden.
- **Zero Bytecode/DEX Reuse**: No Android SDK stubs, `dex2jar` pipelines, or JVM runtime components may be embedded or invoked.

### 1.2 Permitted Public Inputs
1. **User-Facing Functional Behavior**: High-level black-box capabilities expected of a self-hosted manga library, downloader, and reader server.
2. **Open Public Standards**:
   - **OPDS 1.2** (Atom Syndication Format RFC 4287 + OPDS Catalog 1.2) and **OPDS-PSE v1.1/v1.2** (`http://vaemendis.net/opds-pse/ns`).
   - **ComicInfo.xml** (ComicRack open metadata XML schema inside `.cbz` ZIP archives).
   - **HTTP / RFC 9457** Problem Details for HTTP APIs, Server-Sent Events (WHATWG SSE), and OAuth 2.0 (RFC 6749).
3. **Open Ecosystem Wire Formats**:
   - **Aidoku `.aix` WASM Package Format**: Public `source.json` manifest specification and documented WebAssembly host import ABI (`std`, `net`, `html`, `json`, `defaults`, `env`).
   - **TachiRust Native WASM ABI**: First-party sandboxed core-WASM JSON & handle-arena host ABI (`tachirust::*` host imports, `tachirust_*` guest exports).
   - **Mihon `.tachibk` / `.proto.gz` Backup Wire Schema**: Publicly documented gzip-compressed Protocol Buffers backup container (`Backup`, `BackupManga`, `BackupChapter`, `BackupCategory`, `BackupTracking`, `BackupHistory`) exported by Mihon's user-facing debug schema dump.
   - **Public GraphQL Introspection Contract (Optional Compat Crate Only)**: If the optional `tachirust-compat-suwayomi` adapter crate is built, it may target only the public wire-level GraphQL SDL / HTTP endpoint contract required by client frontends, never upstream server implementation code.

---

## 2. Core Design Goals & Resource Budgets

| Metric / Property | Target Specification | Enforcement Mechanism |
| :--- | :--- | :--- |
| **Memory Safety** | 100% safe Rust in workspace crates | `#![forbid(unsafe_code)]` at workspace lint level |
| **Panic Freedom** | Zero unhandled runtime panics on invalid input/IO | `clippy::unwrap_used = "deny"`, `clippy::expect_used = "deny"` |
| **Idle RAM (RSS)** | `< 25 MB` (single static binary, SQLite open) | Zero JVM, bounded pools, no full-library in-memory cache |
| **Peak RAM (RSS)** | `< 80 MB` during 4 concurrent downloads + refresh | Streaming HTTP/ZIP pipelines; 32 MB cap per active WASM store |
| **Binary Footprint** | `< 25 MB` stripped release binary (`rustls`, LTO) | Pure Rust TLS (`rustls`), bundled SQLite, optional embedded UI |
| **Plugin Isolation** | Untrusted plugins cannot hang, OOM, or probe LAN | Wasmtime fuel + epoch timeouts, memory cap, SSRF IP blocker |
| **Crash Consistency** | Power loss never leaves corrupt CBZ or half-state | SQLite WAL + temp-file `fsync` + atomic `rename()` |

---

## 3. Black-Box Functional Requirements

### FR-01: Multi-Driver Source & Plugin System (JVM-Free)
- **FR-01.1 Local Source**: Index `<data_dir>/local/` supporting directory-per-series, directory-per-chapter, `.cbz`/`.zip`, `.epub`, and image-embedded `.pdf` archives; parse embedded `ComicInfo.xml` / OPF metadata and local cover images (`cover.{jpg,png,webp,avif}`).
- **FR-01.2 Native Rust Engines**: Built-in compiled sources for high-volume APIs and common layouts:
  - **MangaDex API v5** native async driver.
  - **Declarative CSS/JSON Scraper Engine** supporting configurable Madara / WP-Manga / MangaBox site definitions via signed/validated TOML descriptors.
- **FR-01.3 WASM Plugin Runtime**:
  - Load and execute `.wasm` (TachiRust Native WASM ABI with `tachirust-plugin-sdk`) and `.aix` (Aidoku ZIP package containing `source.json`, `main.wasm`, `icon.png`, optional `filters.json` / `settings.json`).
  - Manage remote plugin repositories (JSON index URLs): fetch index, install, update, uninstall, and persist per-source user settings.
- **FR-01.4 Dual Source Identifier**: Every source carries a canonical string ID (e.g., `local`, `native.mangadex`, `aix.en.example`) and a deterministic 63-bit positive integer ID (`i64`) for backup and legacy client mapping.

### FR-02: Catalog Discovery, Search & Filtering
- **FR-02.1 Listings**: Paginated `popular` and `latest` catalog queries per source.
- **FR-02.2 Search & Filters**: Paginated keyword search combined with typed filter trees (select, multi-select/tri-state genre tags, sort order, text).
- **FR-02.3 Deep URL Lookup**: Resolve a pasted source URL to its manga/chapter entry when supported by the source.

### FR-03: Library & Category Organization
- **FR-03.1 Library State**: Add/remove any discovered manga to/from the user's persistent library (`in_library` flag + timestamps).
- **FR-03.2 Categories**: CRUD for user-defined categories with explicit sort order, default category assignment, and a virtual "Uncategorized" view when a library item has zero category bindings.
- **FR-03.3 Library Querying**: Filter library by category, read/unread status, downloaded status, publication status, tracker state, and full-text title/author/genre search (SQLite FTS5); sort by title, unread count, last read, latest chapter upload, or date added.
- **FR-03.4 Per-Manga Metadata & Overrides**: Custom reader mode/direction flags, chapter sort/filter flags, custom cover upload override, and update strategy (`always_update` vs `only_fetch_once`).

### FR-04: Chapter Management & Page Streaming Pipeline
- **FR-04.1 Chapter Metadata**: Track chapter title, parsed chapter number (`f64`), volume number, scanlator, upload timestamp, source URL/key, page count, `is_read`, `last_page_read`, `is_bookmarked`, and `is_downloaded`.
- **FR-04.2 Deduplication & Merge**: Refreshing chapters from a source updates metadata in-place by canonical `(manga_id, source_chapter_key)` without losing `is_read`, `last_page_read`, `is_bookmarked`, or `is_downloaded` state.
- **FR-04.3 Batch State Mutations**: Mark single, multiple, or "all previous" chapters read/unread, bookmarked/unbookmarked, or deleted from disk.
- **FR-04.4 Unified Page Serving**: Stream page `N` seamlessly regardless of backing store:
  1. Direct zero-copy entry stream from local/downloaded `.cbz` archive (`ETag` + `Cache-Control: immutable`).
  2. Bounded disk page-cache lookup for remote chapters.
  3. On-demand remote fetch via the owning source's HTTP context (preserving Referer, headers, and cookies), validating image magic bytes before caching and streaming to the client.
- **FR-04.5 Optional On-the-Fly Resize/Transcode**: Support bounded `max_width` / WebP conversion (gated by a concurrency semaphore) for low-bandwidth mobile and e-ink OPDS-PSE readers.

### FR-05: Crash-Safe Download Queue & CBZ Archiver
- **FR-05.1 Persistent Queue**: Queue individual chapters or bulk unread chapters; persist queue order and state in SQLite across server restarts.
- **FR-05.2 Concurrency & Rate Control**: Bounded global download workers + per-source concurrency limit (`1..=N`) to avoid IP bans.
- **FR-05.3 Queue Controls**: Start, pause, clear queue, reorder job priority, cancel/retry individual failed jobs, and auto-delete downloaded chapters after reading (configurable).
- **FR-05.4 Atomic CBZ Packaging**:
  - Download pages to staging directory `.staging/<job_id>/`.
  - Verify every page has non-zero size and valid image header bytes (rejecting HTML/Cloudflare interstitials).
  - Package pages (`0001.<ext>`, ...) + generated `ComicInfo.xml` into `<target>.cbz.tmp` using streaming ZIP writes, `fsync`, and atomic `rename()` to `<target>.cbz`.

### FR-06: Automated Library Updater
- **FR-06.1 Scheduled & Manual Refresh**: Configurable interval timer (e.g., every 12h) or manual trigger per category or per manga.
- **FR-06.2 Smart Skip Rules**: Optional skip policies (matching Mihon/mobile expectations): skip completed series, skip series with unread chapters, skip series not started, or skip categories excluded from global update.
- **FR-06.3 Auto-Download Hook**: Automatically enqueue newly discovered chapters for mangas/categories with auto-download enabled (optionally filtered by scanlator).

### FR-07: OPDS 1.2 & OPDS-PSE Page Streaming
- **FR-07.1 Navigation Feeds**: Root catalog -> Library, Categories, Latest Updates, Unread, Continue Reading, Sources, and OpenSearch XML descriptor.
- **FR-07.2 Acquisition & Streaming**: Serve full `.cbz` acquisition links (`application/vnd.comicbook+zip`) alongside OPDS-PSE streaming links (`rel="http://vaemendis.net/opds-pse/stream"`, `pse:count`, `pse:lastRead`, `pse:lastReadDate`) compatible with KOReader, Panels, and e-ink readers.

### FR-08: Backup & Restore (`.tachibk` / `.proto.gz`)
- **FR-08.1 Import**: Stream-decompress `.tachibk` / `.proto.gz` backups, upserting categories, mangas, chapters (merging `is_read` / `last_page_read` / `is_bookmarked` monotonically so newer progress is never overwritten by older backups), history, and tracker bindings. Provide an unmapped-source report if numeric source IDs are not yet installed.
- **FR-08.2 Export & Rotation**: Generate standard `.tachibk` backups on demand and on a scheduled cron with retention count rotation (`max_backups`).

### FR-09: External Progress Trackers
- **FR-09.1 Supported Services**: Trait-based connectors for **AniList**, **MyAnimeList**, and **MangaUpdates** (extensible to Shikimori / Bangumi / Kitsu).
- **FR-09.2 Two-Way Binding & Auto-Sync**: OAuth2 / PKCE authentication flow, title search & link per manga, manual status/score/chapter edit, and background non-blocking chapter progress push when a chapter is marked read.

### FR-10: Networking Hardening, Auth & Anti-Bot Support
- **FR-10.1 Server Authentication**: Configurable modes: `none` (localhost bind default `127.0.0.1`), `basic` (HTTP Basic for OPDS + UI), or `session/bearer` (Argon2id password hash + HttpOnly cookie / API bearer token).
- **FR-10.2 SSRF & Egress Guard**: Block WASM/scraper requests targeting loopback, link-local (`169.254.0.0/16`), and private RFC1918 subnets unless explicitly allowlisted by administrator configuration.
- **FR-10.3 Proxy & FlareSolverr**: Global SOCKS5/HTTP outbound proxy support, persistent encrypted/protected cookie jar, custom User-Agent override, and optional FlareSolverr challenge solver hook on HTTP 403/503 Cloudflare challenges.

### FR-11: Dual-Layer API Architecture (Option C)
- **FR-11.1 Core API (`tachirust-api`)**: Versioned idiomatic REST/JSON API (`/api/v1/*`) with OpenAPI 3.1 schema, RFC 9457 errors, Server-Sent Events (`/api/v1/events`) for live queue/updater progress, and OPDS (`/api/opds/v1.2/*`).
- **FR-11.2 Optional Suwayomi Compatibility Adapter (`tachirust-compat-suwayomi`)**: Compile-time & runtime toggleable crate mounting `/api/graphql` (queries, mutations, WebSocket subscriptions) and legacy media paths, translating pure domain models and WASM/native sources into Suwayomi-compatible client payloads without polluting `tachirust-domain`.
