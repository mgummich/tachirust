# TachiRust

**TachiRust replaces 1+ GB JVM manga servers with a `< 25 MB` idle-RAM, 100% safe-Rust (`#![forbid(unsafe_code)]`) clean-room manga library, crash-atomic `.cbz` downloader, and OPDS-PSE streaming server.**

[![CI](https://github.com/moreno/tachirust/actions/workflows/ci.yml/badge.svg)](.github/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust: 1.100+ (2024 Edition)](https://img.shields.io/badge/rust-1.100%2B%20(2024)-orange.svg)](Cargo.toml)
[![Unsafe: Forbidden](https://img.shields.io/badge/unsafe-forbidden-brightgreen.svg)](Cargo.toml)

---

## Install & Run

```sh
# Build from source (single self-contained binary, zero runtime dependencies)
cargo install --path crates/tachirust-server --locked
tachirust

# Or launch with Docker Compose
docker compose -f examples/docker-compose.yml up -d
```

---

## Minimal Working Example

Start the server and import + query a manga series over the REST v1 API (or open the built-in WebUI at `http://127.0.0.1:4567/` and OPDS-PSE catalog at `http://127.0.0.1:4567/api/opds/v1.2`):

```sh
# 1. Start TachiRust on http://127.0.0.1:4567 (creates ./data automatically)
tachirust &

# 2. Install a zero-code WordPress Madara source or browse built-in Local / MangaDex sources
curl -sS http://127.0.0.1:4567/api/v1/sources | jq '.[].slug'

# 3. Query your library with SQLite FTS5 search and keyset cursor pagination
curl -sS "http://127.0.0.1:4567/api/v1/mangas?in_library=true&sort_by=unread_count&sort_desc=true&limit=20"
```

For embedding `AppEngine` directly inside Rust applications or writing `.wasm` plugins, see [`crates/tachirust-engine/examples/embedded_library.rs`](crates/tachirust-engine/examples/embedded_library.rs) and [`crates/tachirust-plugin-sdk/examples/sample_source.rs`](crates/tachirust-plugin-sdk/examples/sample_source.rs).

---

## Key Differentiators

- **Tiny Footprint & Compile-Time Safety**: `< 25 MB` idle RSS and `< 80 MB` peak RSS under concurrent downloads; `#![forbid(unsafe_code)]`, `deny(unwrap_used, expect_used)`, and pure-Rust `rustls` enforced across every workspace crate.
- **Lock-Free SQLite WAL Concurrency**: Split SQLite pool (`1` serialized writer + `N` `query_only` readers) eliminates `SQLITE_BUSY` stalls while powering instant FTS5 search and deterministic keyset pagination.
- **Crash-Atomic Media & `.cbz` Pipeline**: Every page passes image magic-byte verification (rejecting HTML/Cloudflare error pages), stages to temp disk, embeds `ComicInfo.xml`, `fsync`s, and atomically `rename()`s into `.cbz`.
- **JVM-Free Sandboxed Source Ecosystem**: Indexes local folders, `.cbz`, `.epub`, and `.pdf` files alongside native Rust drivers (MangaDex v5), zero-code Declarative TOML/Madara scrapers, and capability-free Wasmtime (`.wasm` + Aidoku `.aix`) plugins with `32 MiB` memory, fuel, and SSRF guards.
- **Dual-Layer Transport**: Idiomatic REST v1 (OpenAPI 3.1, RFC 9457, SSE), OPDS 1.2 + OPDS-PSE on-demand page streaming/WebP transcoding, Mihon `.tachibk` backups, AniList/MAL/MangaUpdates OAuth2 PKCE sync, and an optional Suwayomi-compatible `/api/graphql` adapter.

---

## Documentation & Examples

- **[Documentation Hub (`docs/index.md`)](docs/index.md)** & **[AI Context TOC (`docs/llms.txt`)](docs/llms.txt)**
- **Tutorial**: [Getting Started in 5 Minutes](docs/tutorials/getting-started.md)
- **Guides**: [Production Deployment](docs/guides/deployment.md) • [Plugin & Scraper Authoring](docs/guides/plugin-development.md) • [Troubleshooting](docs/guides/troubleshooting.md)
- **Reference**: [REST, SSE & OPDS API](docs/reference/api.md) • [Configuration & Env Vars](docs/reference/configuration.md) • [Clean-Room Spec](docs/reference/clean-room-spec.md)
- **Architecture & ADRs**: [System Architecture](docs/explanation/architecture.md) • [ADR 0001: Core Architecture](docs/adr/0001-current-architecture.md)
- **Examples**: [Sample `config.toml`](examples/config.toml) • [Docker Compose + FlareSolverr](examples/docker-compose.yml) • [Hardened `systemd` Unit](examples/systemd/tachirust.service) • [Guest WASM Plugin Example](crates/tachirust-plugin-sdk/examples/sample_source.rs)

---

## Contributing & License

TachiRust is developed under strict clean-room rules without inspecting or copying upstream JVM server code — please read [.github/CONTRIBUTING.md](.github/CONTRIBUTING.md) and [.github/SECURITY.md](.github/SECURITY.md) before opening an issue or pull request.

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
