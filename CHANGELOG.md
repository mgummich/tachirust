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
  - Embedded ultra-lightweight WebUI (`tachirust-api` feature `embedded-ui`, `< 35 KB` uncompressed, zero external CDN requests, strict CSP) covering Library FTS5 search, Categories, Source Catalog Browse, 3-mode Manga Reader (Webtoon, LTR, RTL), live SSE Download Queue, and browser `.wasm`/`.aix`/Madara Plugin Installer.
  - Optional `tachirust-compat-suwayomi` crate (`compat-suwayomi` feature) mounting `/api/graphql` (queries, mutations, GraphiQL IDE, and `graphql-transport-ws` / `graphql-ws` WebSocket subscriptions) plus legacy singular `/api/v1/manga/*` media routes, mapping WASM/native sources cleanly onto virtual `SourceType` and `ExtensionType` GraphQL nodes.
