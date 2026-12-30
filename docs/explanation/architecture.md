# TachiRust — System & Multi-Crate Architecture

## 1. Architectural Principles

1. **Pure Domain Core (Option C)**: Business entities, state machines, and service traits know nothing about HTTP, GraphQL, OPDS XML, or JVM/APK concepts.
2. **Eliminate Entire Bug Classes by Construction**:
   - **No `SQLITE_BUSY` races**: Split SQLite pool (1 serialized writer connection + `N` concurrent read-only connections in `WAL` mode).
   - **No half-written downloads**: Staging directory + magic-byte image verification + streaming `.cbz.tmp` + `fsync` + atomic `rename()`.
   - **No plugin OOMs or hangs**: Capability-free Wasmtime stores with 32 MB linear memory cap, fuel metering, epoch deadline interrupts, and per-call arena handle reclamation.
   - **No ID confusion**: Strong newtypes (`MangaId`, `ChapterId`, `CategoryId`, `SourceSlug`, `SourceNumericId`, `DownloadJobId`).
   - **No unbounded RAM**: Every network download, CBZ extraction, CBZ creation, and backup restore streams chunk-by-chunk (`tokio::io::AsyncRead`).

---

## 2. Cargo Workspace Layout & Dependency DAG

```text
tachirust/
├── Cargo.toml                        # Workspace lints (#![forbid(unsafe_code)], deny unwrap/expect)
├── justfile                          # Standardized developer verbs (setup/dev/fmt/lint/test/check/build/docs-check)
├── AGENTS.md                         # AI agent & contributor context map
├── LICENSE                           # Dual MIT OR Apache-2.0 license texts
├── .github/                          # CI/docs/release workflows, CONTRIBUTING, SECURITY, CODE_OF_CONDUCT, deny.toml
├── docs/                             # Diátaxis documentation tree + MkDocs config + ADRs + llms.txt
│   ├── mkdocs.yml
│   ├── assets/
│   ├── index.md
│   ├── llms.txt
│   ├── tutorials/
│   ├── guides/
│   ├── reference/
│   ├── explanation/
│   └── adr/
├── examples/                         # Sample config.toml, docker-compose.yml, and systemd unit
└── crates/
    ├── tachirust-plugin-sdk/         # Safe Rust guest SDK for wasm32-unknown-unknown source plugins (standalone workspace)
    ├── tachirust-domain/             # Entities, newtypes, error taxonomy, core traits (zero IO deps)
    ├── tachirust-net/                # reqwest+rustls client, SSRF filter, per-host rate limiter, FlareSolverr
    ├── tachirust-storage/            # SQLite WAL 1W/NR pools (src/db/), SQL migrations, FS Cover/Cache/CBZ manager
    ├── tachirust-sources/            # SourceRegistry + Local driver + Native (MangaDex/Declarative) + Wasmtime (.wasm/.aix)
    ├── tachirust-backup/             # .tachibk / .proto.gz streaming prost encode/decode + scheduled rotation
    ├── tachirust-trackers/           # AniList, MyAnimeList, Kitsu, Shikimori, MangaUpdates OAuth2 + two-way sync
    ├── tachirust-engine/             # AppEngine, global search, maintenance/CBZ export, download workers, EventBus
    ├── tachirust-api/                # Axum /api/v1/* (src/rest/, SSE, OpenAPI 3.1), /api/opds/v1.2/*, embedded WebUI
    ├── tachirust-compat-suwayomi/    # Optional feature `compat-suwayomi`: /api/graphql + WS subscriptions + legacy image routes
    └── tachirust-server/             # CLI/TOML/ENV config loader, tracing, signal handling, router assembly
```

### Dependency Layering (Strictly Acyclic)
- **Layer 0 (Pure Types)**: `tachirust-domain`
- **Layer 1 (Adapters & IO Primitives)**: `tachirust-net`, `tachirust-storage`
- **Layer 2 (Subsystems)**: `tachirust-sources`, `tachirust-backup`, `tachirust-trackers`
- **Layer 3 (Orchestration)**: `tachirust-engine` (exposes `AppEngine` handle + `tokio::sync::broadcast` domain event bus)
- **Layer 4 (Transport / Frontends)**: `tachirust-api` (always enabled), `tachirust-compat-suwayomi` (optional Cargo feature)
- **Layer 5 (Binary)**: `tachirust-server`

---

## 3. Storage & Concurrency Architecture (`tachirust-storage`)

### 3.1 Split SQLite WAL Pool
Standard shared pools cause `SQLITE_BUSY` under mixed read/write load. `tachirust-storage` enforces:
- **Writer Pool**: `SqlitePoolOptions::new().max_connections(1)` with `journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`, `temp_store = MEMORY`, `mmap_size = 33554432` (32 MB cap). All mutations execute sequentially without lock contention.
- **Reader Pool**: `SqlitePoolOptions::new().max_connections(8)` opened with `read_only(true)` + `query_only = ON`. Concurrent REST, OPDS, and page streaming requests never block behind library updates or downloads.

### 3.2 Core Relational Schema (Normalized + FTS5)

```sql
-- Installed or built-in content sources
CREATE TABLE sources (
    slug            TEXT PRIMARY KEY,               -- e.g. 'local', 'native.mangadex', 'aix.en.mangasee'
    numeric_id      INTEGER NOT NULL UNIQUE,        -- Deterministic 63-bit ID (for .tachibk & compat adapter)
    driver_kind     TEXT NOT NULL,                  -- 'local' | 'native' | 'declarative' | 'wasm_wit' | 'wasm_aix'
    name            TEXT NOT NULL,
    lang            TEXT NOT NULL DEFAULT 'multi',
    version         INTEGER NOT NULL DEFAULT 1,
    base_url        TEXT,
    content_rating  INTEGER NOT NULL DEFAULT 0,     -- 0=safe, 1=suggestive, 2=nsfw
    pkg_path        TEXT,                           -- Path to .aix / .wasm / .toml on disk (NULL for built-in)
    repo_url        TEXT,
    config_json     TEXT NOT NULL DEFAULT '{}',     -- Per-source user settings
    enabled         INTEGER NOT NULL DEFAULT 1,
    installed_at    INTEGER NOT NULL
);

-- Remote WASM / .aix / declarative source repositories
CREATE TABLE plugin_repos (
    url             TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    etag            TEXT,
    last_synced_at  INTEGER
);

-- Manga catalog & library entries
CREATE TABLE mangas (
    id                      INTEGER PRIMARY KEY AUTOINCREMENT,
    source_slug             TEXT NOT NULL REFERENCES sources(slug) ON DELETE RESTRICT,
    source_numeric_id       INTEGER NOT NULL,       -- Preserved even if plugin uninstalled/restored first
    source_key              TEXT NOT NULL,          -- Source-relative path or ID
    title                   TEXT NOT NULL,
    author                  TEXT,
    artist                  TEXT,
    description             TEXT,
    genres_json             TEXT NOT NULL DEFAULT '[]',
    status                  INTEGER NOT NULL DEFAULT 0, -- 0=unknown,1=ongoing,2=completed,3=licensed,4=publishing_finished,5=cancelled,6=on_hiatus
    cover_url               TEXT,
    custom_cover_path       TEXT,
    in_library              INTEGER NOT NULL DEFAULT 0,
    in_library_at           INTEGER,
    update_strategy         INTEGER NOT NULL DEFAULT 0, -- 0=always_update, 1=only_fetch_once
    reader_flags            INTEGER NOT NULL DEFAULT 0,
    chapter_flags           INTEGER NOT NULL DEFAULT 0,
    details_initialized     INTEGER NOT NULL DEFAULT 0,
    chapters_last_fetched_at INTEGER,
    updated_at              INTEGER NOT NULL,
    UNIQUE(source_numeric_id, source_key)
);

CREATE INDEX idx_mangas_in_library ON mangas(in_library, title);

-- Full-Text Search virtual table for instant library search
CREATE VIRTUAL TABLE mangas_fts USING fts5(
    title, author, artist, description, genres_json,
    content='mangas', content_rowid='id'
);

-- Categories
CREATE TABLE categories (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    name            TEXT NOT NULL UNIQUE,
    sort_order      INTEGER NOT NULL,
    is_default      INTEGER NOT NULL DEFAULT 0,
    include_update  INTEGER NOT NULL DEFAULT 1,     -- 1=include in global refresh, 0=exclude
    auto_download   INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE manga_categories (
    manga_id        INTEGER NOT NULL REFERENCES mangas(id) ON DELETE CASCADE,
    category_id     INTEGER NOT NULL REFERENCES categories(id) ON DELETE CASCADE,
    PRIMARY KEY (manga_id, category_id)
);

-- Chapters
CREATE TABLE chapters (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    manga_id            INTEGER NOT NULL REFERENCES mangas(id) ON DELETE CASCADE,
    source_key          TEXT NOT NULL,
    url                 TEXT,
    title               TEXT NOT NULL,
    chapter_number      REAL,                       -- Nullable when unnumbered special
    volume_number       REAL,
    source_order        INTEGER NOT NULL,           -- Deterministic order returned by source
    scanlator           TEXT,
    uploaded_at         INTEGER,
    fetched_at          INTEGER NOT NULL,
    page_count          INTEGER,
    is_read             INTEGER NOT NULL DEFAULT 0,
    last_page_read      INTEGER NOT NULL DEFAULT 0,
    last_read_at        INTEGER,
    is_bookmarked       INTEGER NOT NULL DEFAULT 0,
    is_downloaded       INTEGER NOT NULL DEFAULT 0,
    archive_rel_path    TEXT,                       -- Relative path under <data_dir>/downloads/
    archive_size_bytes  INTEGER,
    UNIQUE(manga_id, source_key)
);

CREATE INDEX idx_chapters_manga_order ON chapters(manga_id, source_order DESC);
CREATE INDEX idx_chapters_unread ON chapters(manga_id, is_read);

-- Persistent Download Queue
CREATE TABLE download_jobs (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    chapter_id      INTEGER NOT NULL UNIQUE REFERENCES chapters(id) ON DELETE CASCADE,
    priority        INTEGER NOT NULL,
    state           TEXT NOT NULL,                  -- 'queued' | 'downloading' | 'packaging' | 'failed'
    pages_total     INTEGER,
    pages_done      INTEGER NOT NULL DEFAULT 0,
    retry_count     INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);

CREATE INDEX idx_download_jobs_queue ON download_jobs(state, priority ASC, id ASC);

-- External Tracker Accounts & Bindings
CREATE TABLE tracker_accounts (
    tracker_id      TEXT PRIMARY KEY,               -- 'anilist' | 'myanimelist' | 'mangaupdates'
    username        TEXT,
    access_token    TEXT NOT NULL,
    refresh_token   TEXT,
    expires_at      INTEGER,
    client_id       TEXT,
    client_secret   TEXT,
    updated_at      INTEGER NOT NULL
);

CREATE TABLE manga_tracks (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    manga_id            INTEGER NOT NULL REFERENCES mangas(id) ON DELETE CASCADE,
    tracker_id          TEXT NOT NULL REFERENCES tracker_accounts(tracker_id) ON DELETE CASCADE,
    remote_id           TEXT NOT NULL,
    remote_url          TEXT,
    title               TEXT NOT NULL,
    last_chapter_read   REAL NOT NULL DEFAULT 0,
    total_chapters      INTEGER NOT NULL DEFAULT 0,
    status              INTEGER NOT NULL DEFAULT 0,
    score               REAL NOT NULL DEFAULT 0,
    started_at          INTEGER,
    finished_at         INTEGER,
    sync_pending        INTEGER NOT NULL DEFAULT 0, -- Outbox flag for offline/retry sync
    UNIQUE(manga_id, tracker_id)
);

-- Server Settings KV (typed JSON values overrides over config.toml)
CREATE TABLE settings (
    key             TEXT PRIMARY KEY,
    value_json      TEXT NOT NULL,
    updated_at      INTEGER NOT NULL
);

-- Arbitrary per-entity client metadata (compat GraphQL `*.meta` key-value store)
CREATE TABLE entity_meta (
    entity_type     TEXT NOT NULL,                  -- 'global' | 'manga' | 'chapter' | 'category' | 'source'
    entity_id       INTEGER NOT NULL,
    key             TEXT NOT NULL,
    value           TEXT NOT NULL,
    PRIMARY KEY (entity_type, entity_id, key)
);
```

### 3.3 Filesystem Layout & Atomic Disk Protocol

```text
<data_dir>/
├── config.toml                 # Static boot configuration (bind addr, DB path, resource limits)
├── db/
│   └── tachirust.sqlite        # WAL database (0600 permissions)
├── plugins/
│   ├── aix/                    # Installed Aidoku .aix packages
│   ├── wasm/                   # Installed TachiRust WIT .wasm components
│   └── declarative/            # TOML/JSON scraper definitions
├── local/                      # User-dropped local manga folders & .cbz archives
├── downloads/
│   ├── .staging/<job_id>/      # Temporary page files during active download (wiped on boot recovery)
│   └── <sanitized_source>/<sanitized_manga>/<sanitized_chapter>.cbz
├── cache/
│   ├── covers/                 # Content-addressed cover thumbnails (<sha256_prefix>.webp)
│   └── pages/                  # LRU-evicted remote reader page cache (bounded disk quota, e.g. 512 MB)
└── backups/
    └── tachirust_YYYYMMDD_HHMMSS.tachibk
```

---

## 4. Sandboxed Source Runtime (`tachirust-sources`)

### 4.1 Unified Rust Trait
All drivers (`LocalSource`, `MangaDexSource`, `DeclarativeSource`, `WasmNativeSource`, `AidokuAixSource`) implement one async trait:

```rust
#[async_trait::async_trait]
pub trait MangaSource: Send + Sync {
    fn descriptor(&self) -> &SourceDescriptor;
    async fn fetch_listing(&self, kind: ListingKind, page: u32) -> DomainResult<MangaPage>;
    async fn search(&self, query: &str, filters: &[FilterValue], page: u32) -> DomainResult<MangaPage>;
    async fn fetch_manga_details(&self, source_key: &str) -> DomainResult<MangaDetails>;
    async fn fetch_chapters(&self, manga_key: &str) -> DomainResult<Vec<RemoteChapter>>;
    async fn fetch_page_list(&self, manga_key: &str, chapter_key: &str) -> DomainResult<Vec<PageRef>>;
    async fn fetch_image(&self, req: &ImageRequest) -> DomainResult<MediaPayload>;
}
```

### 4.2 Wasmtime Security & Resource Controls
1. **Shared `wasmtime::Engine` & In-Memory `Module` Reuse**: `.wasm` modules are JIT-compiled once when loaded or installed and shared across concurrent calls so per-request instantiation is lightweight.
2. **Ephemeral `Store<HostCallCtx>` Per Invocation**:
   - **Linear Memory Cap**: `32 MiB` hard ceiling via `ResourceLimiter`.
   - **CPU Fuel + Wall-Clock Epoch Timeout**: Default `50_000_000` instructions fuel + `20s` wall-clock epoch deadline (interrupts infinite loops even across host async awaits).
   - **Zero WASI Capabilities**: No filesystem, env var, clock, or socket imports exposed unless mediated by explicit `HostCallCtx`.
   - **Arena Handle Table (`slab::Slab<HostValue>`)**: Required for Aidoku `.aix` ABI where guest code holds integer IDs (`rid`) to strings, JSON nodes, HTML `scraper` DOM trees, and HTTP requests. Because the `Slab` lives inside the per-call `Store`, **every DOM tree and buffer is dropped deterministically when the call returns**, making guest memory leaks across requests impossible. One call may hold at most 4,096 handles and 128 MiB behind them; further inserts return `-1`.

---

## 5. Dual-Layer API & Compatibility Boundary

```mermaid
flowchart TD
    subgraph Clients["Supported Clients"]
        WebUI["Lightweight WebUI / Custom Clients"]
        EREADER["KOReader / Panels / E-Ink (OPDS)"]
        SUWA["Suwayomi-WebUI / Sorayomi (Optional)"]
    end

    subgraph Transport["Layer 4: Transport Crates"]
        REST["tachirust-api (/api/v1 REST + SSE)"]
        OPDS["tachirust-api (/api/opds/v1.2 + PSE)"]
        COMPAT["tachirust-compat-suwayomi (/api/graphql + WS)"]
    end

    subgraph Core["Layer 3: Pure Rust Engine"]
        ENG["tachirust-engine (Library, Reader, Queue, Updater, EventBus)"]
    end

    subgraph Infra["Layers 1-2: Subsystems"]
        DB["tachirust-storage (SQLite WAL 1W/NR + Atomic CBZ)"]
        SRC["tachirust-sources (Local + Native + Wasmtime .wasm/.aix)"]
        TRK["tachirust-trackers + tachirust-backup (.tachibk)"]
        NET["tachirust-net (rustls + SSRF Guard + RateLimiter)"]
    end

    WebUI --> REST
    EREADER --> OPDS
    SUWA -. "feature: compat-suwayomi" .-> COMPAT

    REST --> ENG
    OPDS --> ENG
    COMPAT -.-> ENG

    ENG --> DB
    ENG --> SRC
    ENG --> TRK
    SRC --> NET
    TRK --> NET
```

### 5.1 Core REST + SSE Surface (`tachirust-api`)
- `GET /api/v1/health` — Liveness, DB latency, memory stats, active queue metrics.
- `GET|POST /api/v1/sources`, `/api/v1/plugins/repos`, `/api/v1/plugins/install` — Source discovery, `.aix`/`.wasm` repo sync & install, catalog browse/search.
- `GET|POST|PATCH /api/v1/mangas`, `/api/v1/mangas/{id}/chapters` — Library management, FTS5 search, chapter refresh & batch read/bookmark state.
- `GET /api/v1/chapters/{id}/pages/{index}` — Streaming page endpoint (`ETag`, byte caching, optional `?max_width=`).
- `GET|POST|PATCH|DELETE /api/v1/categories` — Category management & manga assignments.
- `GET|POST|DELETE /api/v1/downloads` — Queue state, enqueue, reorder, pause/resume.
- `POST /api/v1/updater/run` — Trigger global or category library update.
- `GET /api/v1/events` — Multiplexed **Server-Sent Events** (`download.progress`, `download.queue_state`, `updater.progress`, `library.updated`, `chapters.refreshed`) with tiny framing overhead.
- `GET /api/v1/backups/export`, `POST /api/v1/backups/import` — Streaming `.tachibk` backup/restore.
- `GET /api/opds/v1.2/*` — Full OPDS 1.2 + OPDS-PSE v1.1 XML feeds.

### 5.2 Optional Suwayomi Compatibility Adapter (`tachirust-compat-suwayomi`)
- Isolated behind Cargo feature `compat-suwayomi` and runtime flag `server.enable_suwayomi_compat = true`.
- Translates `AppEngine` calls and `EventBus` broadcasts into `async-graphql` queries, mutations, and GraphQL-over-WebSocket (`graphql-transport-ws`) subscriptions.
- Maps WASM/native `SourceDescriptor` onto virtual `ExtensionType` / `SourceType` nodes using `sources.numeric_id` (`LongString`), keeping `tachirust-domain` 100% free of APK or Relay boilerplate.

---

## 6. Bug-Elimination Matrix (JVM Servers vs. TachiRust)

| Common Manga Server Failure Mode | Root Cause in Traditional Servers | TachiRust Mitigation |
| :--- | :--- | :--- |
| **500 MB–2 GB idle RAM / OOM kills on NAS/Raspberry Pi** | JVM heap + loaded DEX classes + uncollected DOM trees | Native Rust binary, shared `wasmtime::Module` instances, per-call `Slab` teardown (`< 25 MB` idle) |
| **Corrupted `.cbz` or Cloudflare HTML saved as `001.jpg`** | Saving HTTP 200/403 bodies blindly without content validation or atomic rename | Magic-byte header verification (`jpeg`/`png`/`webp`/`avif`/`gif`) + `.cbz.tmp` `fsync` + atomic `rename()` |
| **`SQLITE_BUSY` / locked DB during batch updates** | Multiple writer connections competing for SQLite lock | Single serialized writer pool + `N` read-only WAL connections |
| **Hung update queue from broken scraper** | Blocking socket or infinite regex/loop inside extension | Per-request timeout + Wasmtime CPU fuel cap + 20s epoch interruption |
| **Lost read progress on chapter URL change or backup restore** | Destructive `DELETE + INSERT` on refresh or naive overwrite on restore | Upsert by canonical key + monotonic progress merge (`max(last_page_read)`, `is_read` OR-merge) |
| **SSRF / Local network exposure via malicious plugin** | Extensions share host process network stack unrestricted | Custom `reqwest::dns::Resolve` + socket connector blocking loopback, link-local, and RFC1918 IPs |
