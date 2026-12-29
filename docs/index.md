# TachiRust Documentation

Welcome to the **TachiRust** documentation hub, organized using the [Diátaxis](https://diataxis.fr/) framework.

---

## Tutorials (Learning-Oriented)
- [Getting Started in 5 Minutes](tutorials/getting-started.md) — Build or run TachiRust, drop a local `.cbz`/`.epub` series or browse MangaDex, and connect an OPDS-PSE e-reader.

## How-To Guides (Task-Oriented)
- [Production Deployment Guide](guides/deployment.md) — Docker Compose, FlareSolverr sidecar, hardened Linux `systemd`, Caddy/Nginx reverse proxies, Argon2id PHC hashing, and Prometheus metrics.
- [Plugin & Source Authoring Guide](guides/plugin-development.md) — Author zero-code Declarative `.toml` / Madara scrapers, safe Rust `.wasm` plugins with `tachirust-plugin-sdk`, Aidoku `.aix` packages, and repository JSON indexes.
- [Troubleshooting & Operations Recipes](guides/troubleshooting.md) — Resolve reverse-proxy `403` `allowed_hosts` / CSRF blocks, Cloudflare challenges, WASM execution budgets, and OPDS Basic Auth prompts.

## Reference (Information-Oriented)
- [REST, SSE & OPDS API Reference](reference/api.md) — Complete `/api/v1/*`, `/api/opds/v1.2/*`, and optional `/api/graphql` endpoints (paired with live `/api/v1/openapi.json`).
- [Configuration & Environment Reference](reference/configuration.md) — `config.toml` schema, `TACHIRUST_*` environment overrides, CLI flags, and runtime `<data_dir>` layout.
- [Clean-Room Specification](reference/clean-room-spec.md) — Clean-room charter, permitted standards, resource budgets, and `FR-01..FR-11` functional requirements.

## Explanation & Architecture (Understanding-Oriented)
- [System & Multi-Crate Architecture](explanation/architecture.md) — 5-layer acyclic crate DAG, split 1-writer/N-reader SQLite WAL concurrency, Wasmtime arena isolation, and failure-mode mitigations.
- [ADR 0001: Clean-Room Rust Architecture & Core Trade-Offs](adr/0001-current-architecture.md) — Key architectural decisions and trade-offs.
- [ADR 0000: Decision Record Template](adr/0000-template.md) — Template for proposing new architectural changes.

## Machine & AI Indexes
- [`llms.txt`](llms.txt) — Curated Diátaxis table of contents and crate map for LLM/AI assistants.
- [Examples Directory](https://github.com/mgummich/tachirust/tree/main/examples) — Sample `config.toml`, `docker-compose.yml`, and hardened `systemd` unit.
