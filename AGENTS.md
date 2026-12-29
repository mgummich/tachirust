# AGENTS.md — TachiRust AI & Contributor Guide

## 1. Exact Build, Lint & Test Commands

```sh
# Install rustfmt/clippy components and fetch locked dependencies
just setup

# Full local CI gate (fmt --check + clippy minimal/all-features/SDK + all unit/integration tests)
just check

# Run a single integration or unit test by name
cargo test -p tachirust-api --test regressions rest_and_opds_keyset_pagination
cargo test -p tachirust-storage --lib keyset_cursor_pagination

# Verify doctests, runnable examples, Markdown/HTML links, and MkDocs strict build
just docs-check

# Build or live-preview the Material for MkDocs static site (docs/mkdocs.yml -> site/)
just docs-build
just docs-serve

# Build stripped release server binary (target/release/tachirust)
just build
```

## 2. Tech Stack & Key Dependency Versions

- **Language / MSRV**: Rust `1.100` (`edition = "2024"`, Cargo `resolver = "3"`)
- **HTTP / Transport**: `axum 0.8`, `tower-http 0.7`, `async-graphql 7.2` (optional `compat-suwayomi`)
- **Storage & Archives**: `sqlx 0.9` (SQLite WAL + FTS5), `zip 9`, `quick-xml 0.43`, `prost 0.14` (`.tachibk`), `flate2 1.1`
- **Networking & Auth**: `reqwest 0.13` (`rustls` + `socks`), `argon2 0.6`, `sha2 0.11`, `subtle 2.6`, `getrandom 0.4`
- **Plugin Sandbox & Media**: `wasmtime 52` (fuel + epoch + memory limits), `scraper 0.29`, `image 0.25`

## 3. Workspace & Architecture Map

Full architecture & Mermaid data-flow: [docs/explanation/architecture.md](docs/explanation/architecture.md) | ADRs: [docs/adr/0001-current-architecture.md](docs/adr/0001-current-architecture.md) | Clean-Room Spec: [docs/reference/clean-room-spec.md](docs/reference/clean-room-spec.md) | AI TOC: [docs/llms.txt](docs/llms.txt).

- **Binary Entrypoint**: `crates/tachirust-server` (`src/main.rs` thin entrypoint -> `src/lib.rs` bootstrap, CLI/TOML/ENV config, `--healthcheck`)
- **Layer 0 (Pure Domain)**: `crates/tachirust-domain` — Strongly-typed IDs (`MangaId`, `ChapterId`, `SourceSlug`), entities, `DomainError`, `MangaSource` trait (zero I/O)
- **Layer 1 (I/O Primitives)**:
  - `crates/tachirust-net` — `HardenedHttpClient`, DNS/IP SSRF guard, per-host rate limiter, `0600` persistent cookie jar, FlareSolverr bridge, image magic-byte verifier
  - `crates/tachirust-storage` — `SqliteStorage` (`src/db/`, 1 writer + `N` read-only WAL pools), FTS5 + keyset pagination, `ArchiveManager` (`.cbz`), `.epub`/`.pdf` readers, `DiskPageCache`, `write_bytes_atomic`
- **Layer 2 (Subsystems)**:
  - `crates/tachirust-sources` — `SourceRegistry`, `LocalSource`, `MangaDexSource`, `DeclarativeSource` (TOML/Madara), Wasmtime `WasmNativeSource` & `AidokuAixSource`
  - `crates/tachirust-backup` — Streaming `.tachibk` / `.proto.gz` exporter, bounded monotonic importer, snapshot rotation
  - `crates/tachirust-trackers` — `TrackerHub` (`AniList`, `MyAnimeList`, `Kitsu`, `Shikimori`, `MangaUpdates`, OAuth2 + PKCE, two-way pull sync, SQLite outbox retries)
- **Layer 3 (Orchestration)**: `crates/tachirust-engine` — `AppEngine`, cross-source `search_all_sources`, unified page/WebP transcoding pipeline, streaming CBZ export & storage maintenance (`src/maintenance.rs`), persistent download workers, library updater, `EventBus`
- **Layer 4 (HTTP / UI)**:
  - `crates/tachirust-api` — `/api/v1/*` REST (`src/rest/`) + SSE + OpenAPI 3.1, `/api/opds/v1.2/*` OPDS-PSE, persistent sliding Argon2id auth (`logout-all`, `trusted_proxies`), embedded vanilla SPA (`assets/`)
  - `crates/tachirust-compat-suwayomi` — Optional `/api/graphql` + WebSocket subscriptions + legacy `/api/v1/manga/*` routes
- **Standalone Guest SDK**: `crates/tachirust-plugin-sdk` — Excluded from host workspace (`[workspace].exclude`); zero-WASI `wasm32-unknown-unknown` plugin SDK
- **Internal Boundary Rule**: Each library crate exposes a narrow `pub use` API in `src/lib.rs`; internal domain modules (`ssrf`, `cookies`, `flaresolverr`, `ratelimit`, `db`, `proto`, `wasm`, `maintenance`, `plugins`, `rest`, `opds`, etc.) remain private (`mod` / `pub(crate)`).

## 4. Operational Guardrails

### ALWAYS
- Keep every workspace crate 100% compliant with `#![forbid(unsafe_code)]`, `clippy::unwrap_used = "deny"`, and `clippy::expect_used = "deny"`.
- Stream or size-bound all network payloads, archives, and decompressions (`MAX_PAYLOAD_BYTES` / bounded `take()`), and use `write_bytes_atomic` or staging + `fsync` + `rename()` for disk mutations.
- Validate image magic bytes (`detect_image_mime`) before caching or packaging pages into `.cbz` archives.
- Run `just check` and `just docs-check` across both `--no-default-features` and `--all-features` before finishing changes.

### ASK FIRST
- Adding new external crate dependencies to `Cargo.toml` or changing MSRV (`rust-version`).
- Modifying SQLite schema migrations (`crates/tachirust-storage/migrations/*.sql`), public REST `/api/v1/*` contracts, CLI flags, `TACHIRUST_*` env var names, or `Dockerfile` base images.

### NEVER
- **Clean-Room Boundary**: NEVER read, copy, translate, decompile, or reference implementation source code (`.kt`, `.java`, SQL, or internal classes) from `Suwayomi-Server`, `Tachidesk`, or other JVM manga servers.
- NEVER trust spoofable `X-Forwarded-For` headers from untrusted peers, bypass `HardenedDnsResolver` SSRF checks, or grant WASI filesystem/network capabilities to WASM plugins.
- NEVER expose internal crate submodules as `pub mod` when a narrow crate-root `pub use` suffices.
