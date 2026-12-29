<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/logo-light.svg" />
  <img alt="TachiRust" src="docs/assets/logo-light.svg" width="440" />
</picture>

<p><strong>Replace 1+ GB JVM manga servers with a <code>&lt; 25 MB</code> idle-RAM, 100% safe-Rust (<code>#![forbid(unsafe_code)]</code>) clean-room manga library, crash-atomic <code>.cbz</code> downloader, and OPDS-PSE streaming server.</strong></p>

<p>
  <a href=".github/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/mgummich/tachirust/ci.yml?branch=main&amp;style=flat-square&amp;label=ci" /></a>
  <a href="Cargo.toml"><img alt="Rust 1.100+" src="https://img.shields.io/badge/rust-1.100%2B%20(2024)-d95f2b?style=flat-square" /></a>
  <a href="Cargo.toml"><img alt="Unsafe Forbidden" src="https://img.shields.io/badge/unsafe-forbidden-2ea043?style=flat-square" /></a>
  <a href="LICENSE"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-0969da?style=flat-square" /></a>
</p>

<p>
  <a href="#quick-install">Quickstart</a> ·
  <a href="docs/index.md">Docs</a> ·
  <a href="docs/reference/api.md">API &amp; OPDS</a> ·
  <a href="examples/">Examples</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

<img alt="TachiRust Architecture &amp; Memory Footprint" src="docs/assets/architecture-hero.svg" width="840" />

</div>

---

## Quick Install

```sh
# Build single self-contained binary from source (zero runtime dependencies)
cargo install --path crates/tachirust-server --locked && tachirust

# Or launch with Docker Compose
docker compose -f examples/docker-compose.yml up -d
```

---

## Minimal Working Example

Start the server (`http://127.0.0.1:4567/` WebUI, `http://127.0.0.1:4567/api/opds/v1.2` OPDS-PSE) and query sources or your library over REST v1:

```sh
# 1. Start TachiRust (initializes ./data with SQLite WAL + FTS5 automatically)
tachirust &

# 2. Fan out a bounded global catalog search across all installed sources
curl -sS -X POST http://127.0.0.1:4567/api/v1/sources/search-all \
  -H "Content-Type: application/json" -d '{"query":"Rust","page":1}'

# 3. Query library series with FTS5 search and deterministic keyset pagination
curl -sS "http://127.0.0.1:4567/api/v1/mangas?in_library=true&sort_by=unread_count&sort_desc=true&limit=20"
```

> [!TIP]
> Embed `AppEngine` directly in Rust or compile zero-WASI `.wasm` plugins using [`embedded_library.rs`](crates/tachirust-engine/examples/embedded_library.rs) and [`sample_source.rs`](crates/tachirust-plugin-sdk/examples/sample_source.rs).

---

## Key Features

- **Tiny Footprint & Compile-Time Safety**: `< 25 MB` idle RSS and `< 80 MB` peak RSS under concurrent downloads; `#![forbid(unsafe_code)]`, `deny(unwrap_used, expect_used)`, and pure-Rust `rustls` enforced across every workspace crate.
- **Lock-Free SQLite WAL Concurrency**: Split SQLite pool (`1` serialized writer + `N` `query_only` readers) eliminates `SQLITE_BUSY` stalls while powering instant FTS5 search, trigger-materialized rollups, and `O(log N)` keyset cursor pagination.
- **Crash-Atomic Media & `.cbz` Pipeline**: Every page passes image magic-byte verification (rejecting HTML/anti-bot error pages), stages to disk, embeds `ComicInfo.xml`, `fsync`s, and atomically `rename()`s into `.cbz` (or exports any chapter on demand via `GET /api/v1/chapters/{id}/cbz`).
- **JVM-Free Sandboxed Source Ecosystem**: Indexes local folders, `.cbz`, `.epub`, and `.pdf` files alongside native Rust drivers (MangaDex v5), zero-code Declarative TOML/Madara scrapers, and capability-free Wasmtime (`.wasm` + Aidoku `.aix`) plugins with `32 MiB` memory, fuel, and DNS/IP SSRF guards.
- **Full Reader, Backup & Tracker Stack**: REST v1 (OpenAPI 3.1, RFC 9457, SSE), OPDS 1.2 + OPDS-PSE page streaming/WebP transcoding, Mihon `.tachibk` backups, two-way AniList/MAL/Kitsu/Shikimori/MangaUpdates sync, persistent sliding Argon2id sessions, and optional Suwayomi `/api/graphql` compatibility.

<details>
<summary><strong>Common Environment Variables (<code>TACHIRUST_*</code>)</strong></summary>

| Variable | Default | Description |
| :--- | :--- | :--- |
| `TACHIRUST_BIND_ADDR` | `127.0.0.1:4567` | HTTP listen address (`0.0.0.0:4567` in containers) |
| `TACHIRUST_DATA_DIR` | `./data` | Root directory for SQLite DB, downloads, plugins, backups, and caches |
| `TACHIRUST_AUTH_USERNAME` / `TACHIRUST_AUTH_PASSWORD` | *(unset)* | Enables sharded Argon2id session + Basic Auth (`$argon2id$...` PHC supported) |
| `TACHIRUST_TRUSTED_PROXIES` | *(empty)* | Comma-separated proxy CIDRs permitted to supply `X-Forwarded-For` / `X-Forwarded-Proto` |
| `TACHIRUST_FLARESOLVERR_URL` | *(unset)* | Optional FlareSolverr endpoint (`http://flaresolverr:8191/v1`) for anti-bot clearance |

Full schema: [`docs/reference/configuration.md`](docs/reference/configuration.md) and [`examples/config.toml`](examples/config.toml).

</details>

---

## Documentation & Examples

- **Documentation Hub**: [`docs/index.md`](docs/index.md) · **AI Context Map**: [`docs/llms.txt`](docs/llms.txt)
- **Tutorial**: [Getting Started in 5 Minutes](docs/tutorials/getting-started.md)
- **How-To Guides**: [Production Deployment](docs/guides/deployment.md) · [Plugin & Scraper Authoring](docs/guides/plugin-development.md) · [Troubleshooting](docs/guides/troubleshooting.md)
- **Reference**: [REST, SSE & OPDS API](docs/reference/api.md) · [Configuration & CLI](docs/reference/configuration.md) · [Clean-Room Specification](docs/reference/clean-room-spec.md)
- **Architecture & ADRs**: [System Architecture](docs/explanation/architecture.md) · [ADR 0001: Core Architecture](docs/adr/0001-current-architecture.md)
- **Examples**: [`examples/config.toml`](examples/config.toml) · [`examples/docker-compose.yml`](examples/docker-compose.yml) · [`examples/systemd/tachirust.service`](examples/systemd/tachirust.service) · [`embedded_library.rs`](crates/tachirust-engine/examples/embedded_library.rs)

---

## Contributing & License

TachiRust is developed under strict clean-room rules without inspecting or copying upstream JVM server code — see [`.github/CONTRIBUTING.md`](.github/CONTRIBUTING.md) and [`.github/SECURITY.md`](.github/SECURITY.md) before opening an issue or pull request.

Dual-licensed under [MIT OR Apache-2.0](LICENSE), at your option.
