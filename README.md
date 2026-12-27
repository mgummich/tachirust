# TachiRust

**A 100% safe-Rust, JVM-free, clean-room self-hosted manga library, downloader, and OPDS-PSE streaming server.**

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust: 2024 Edition](https://img.shields.io/badge/rust-2024%20edition-orange.svg)](Cargo.toml)
[![Unsafe: Forbidden](https://img.shields.io/badge/unsafe-forbidden-brightgreen.svg)](Cargo.toml)

---

## Why TachiRust?

Traditional self-hosted manga servers embed a full JVM + Android DEX translation pipeline in-process, often consuming **500 MB–2+ GB of RAM**, suffering from `SQLITE_BUSY` lock contention during library refreshes, and risking half-written archives or unisolated scraper hangs.

**TachiRust** is built from scratch in strict **clean-room Rust** (zero upstream code copied, zero JVM):

- **Tiny Footprint**: `< 25 MB` idle RSS and `< 80 MB` peak RSS under concurrent downloads — ideal for Raspberry Pi, low-power NAS boxes, and micro-VPS instances.
- **Compile-Time Safety**: `#![forbid(unsafe_code)]` and `deny(unwrap_used, expect_used)` enforced across every workspace crate; pure-Rust TLS (`rustls`).
- **Lock-Free Read Concurrency**: Split SQLite WAL pool (`1` serialized writer + `N` read-only readers) + SQLite FTS5 instant full-text library search.
- **Crash-Atomic Downloads**: Pages stage to temp disk, pass image magic-byte verification (rejecting HTML/Cloudflare error pages), package `ComicInfo.xml` into `.cbz.tmp`, `fsync`, and atomically `rename()` to `.cbz`.
- **JVM-Free Source Ecosystem**: Local directory/CBZ scanner, built-in native Rust drivers (e.g., MangaDex API v5), declarative scraper templates, and sandboxed WebAssembly (`.wasm` / Aidoku `.aix`) plugins.
- **Dual-Layer API (Option C)**: Clean idiomatic REST v1 + Server-Sent Events (`/api/v1/*`) and OPDS 1.2 + OPDS-PSE page streaming (`/api/opds/v1.2/*`) in core, with an isolated optional compatibility adapter path for legacy GraphQL clients.

---

## Workspace Architecture

| Crate | Responsibility |
| :--- | :--- |
| `crates/tachirust-domain` | Pure strongly-typed entities, deterministic 63-bit source IDs, error taxonomy, and `MangaSource` trait |
| `crates/tachirust-net` | Hardened `reqwest` + `rustls` client, DNS/IP SSRF blocker, per-host token-bucket rate limiter, magic-byte validator |
| `crates/tachirust-storage` | Split SQLite WAL pools, FTS5 migrations, `ComicInfo.xml` codec, crash-atomic `.cbz` packager/extractor, LRU page cache |
| `crates/tachirust-sources` | Thread-safe `SourceRegistry`, `LocalSource` (folders + `.cbz`), `MangaDexSource` (API v5), Declarative TOML/Madara engine, and Wasmtime `.wasm`/`.aix` sandbox |
| `crates/tachirust-backup` | Clean-room Mihon `.tachibk` / `.proto.gz` streaming backup exporter, decompression-bounded monotonic importer, and snapshot rotation |
| `crates/tachirust-trackers` | External progress tracker connectors (AniList, MyAnimeList, MangaUpdates) with resilient SQLite outbox sync |
| `crates/tachirust-engine` | Library & category orchestration, automated library updater, unified page & WebP/resize pipeline, persistent download worker, `EventBus` |
| `crates/tachirust-api` | Axum REST v1 (RFC 9457 Problem Details), live SSE stream, OPDS 1.2 + OPDS-PSE v1.1 XML feeds, HTTP Basic Auth, and embedded lightweight WebUI (`embedded-ui`) |
| `crates/tachirust-compat-suwayomi` | Optional clean-room Suwayomi GraphQL (`/api/graphql` + WebSocket subscriptions) & legacy media adapter (`compat-suwayomi`) |
| `crates/tachirust-server` | Single-binary entrypoint, TOML + `TACHIRUST_*` environment config loader, structured `tracing`, graceful shutdown |

---

## Quick Start

### 1. Build & Run

```sh
cargo build --release
./target/release/tachirust
```

By default, TachiRust binds to `http://127.0.0.1:4567` (serving the embedded lightweight WebUI at `/`, REST + SSE at `/api/v1/*`, OPDS-PSE at `/api/opds/v1.2`, and the optional Suwayomi-compatible GraphQL endpoint + GraphiQL IDE at `/api/graphql`) and initializes its runtime directory at `./data`.

### 2. Custom Configuration

```sh
cp config.example.toml config.toml
./target/release/tachirust --config config.toml
```

Or configure purely via environment variables:

```sh
TACHIRUST_BIND_ADDR="0.0.0.0:4567" \
TACHIRUST_DATA_DIR="/var/lib/tachirust" \
TACHIRUST_AUTH_USERNAME="reader" \
TACHIRUST_AUTH_PASSWORD="change-me-strong-password" \
./target/release/tachirust
```

### 3. Connect an E-Reader (KOReader, Panels, Chunky)

Point any OPDS 1.2 or OPDS-PSE compatible reader to:

```text
http://<host>:4567/api/opds/v1.2
```

OPDS-PSE clients stream individual pages on demand without downloading full `.cbz` archives first.

---

## Documentation

- [Clean-Room Specification](docs/CLEAN_ROOM_SPEC.md) — Clean-room charter, provenance rules, functional requirements, and resource budgets.
- [System Architecture](docs/ARCHITECTURE.md) — Multi-crate dependency DAG, SQLite WAL schema, sandboxing model, and failure-mode mitigations.
- [REST, SSE & OPDS API Reference](docs/API.md) — Complete HTTP endpoint, payload, and OPDS-PSE reference.
- [Configuration Guide](docs/CONFIGURATION.md) — `config.toml` keys, `TACHIRUST_*` environment overrides, and filesystem layout.
- [Production Deployment Guide](docs/DEPLOYMENT.md) — Docker Compose, FlareSolverr sidecar, hardened `systemd`, TLS reverse proxies, and Prometheus metrics.
- [Plugin & Scraper Authoring Guide](docs/PLUGIN_DEVELOPMENT.md) — Writing Declarative `.toml` scrapers, `.wasm` sources, Aidoku `.aix` packages, and repository indexes.
- [Contributing & Clean-Room Rules](CONTRIBUTING.md) — Mandatory clean-room attestation and Rust coding standards.
- [Security Policy](SECURITY.md) — SSRF, sandboxing, and vulnerability disclosure guidelines.

---

## Clean-Room Statement

TachiRust is an independent clean-room implementation developed strictly from black-box functional requirements and open public standards (OPDS 1.2, OPDS-PSE, ComicInfo.xml, Aidoku `.aix` ABI, and public API docs) without inspecting or copying source code from `Suwayomi-Server` or `Tachidesk`.

## License

Dual-licensed under either of:

- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- **MIT License** ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.
