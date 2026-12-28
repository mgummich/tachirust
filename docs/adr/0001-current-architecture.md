# ADR 0001: Clean-Room Safe-Rust Architecture, Split SQLite WAL, Wasmtime Sandbox, and Dual-Layer API

- **Status**: Accepted
- **Date**: 2026-12-28

## Context

Traditional self-hosted manga servers embed a JVM and Android DEX translation layer in-process, leading to 500 MB–2+ GB idle RAM usage, `SQLITE_BUSY` write contention during library refreshes, corrupt `.cbz` downloads when upstream CDNs return HTML challenge pages, and unrestricted host network access from third-party extensions. TachiRust requires an independent clean-room implementation targeting `< 25 MB` idle RSS and compile-time memory/panic safety while remaining compatible with OPDS-PSE e-readers, Aidoku `.aix` WASM sources, Mihon `.tachibk` backups, and optional Suwayomi GraphQL frontends.

## Decision

1. **100% Safe Clean-Room Rust Workspace**: Enforce `#![forbid(unsafe_code)]`, `clippy::unwrap_used = "deny"`, and `clippy::expect_used = "deny"` across an acyclic 10-crate workspace (`tachirust-domain` at Layer 0 with zero I/O dependencies) plus an isolated `wasm32` guest SDK (`crates/tachirust-plugin-sdk`).
2. **Split 1-Writer / N-Reader SQLite WAL Pool (`tachirust-storage`)**: Serialize all writes through a single `max_connections(1)` writer pool in `WAL` mode while serving REST, OPDS, FTS5 search, and keyset cursor pagination through `N` concurrent `query_only = ON` reader connections.
3. **Crash-Atomic Media & Archive Pipeline**: Validate image magic bytes on every network/cache boundary and write all caches, plugins, backups, and `.cbz` archives to uniquely suffixed staging files with `fsync` before atomic `rename()`.
4. **Capability-Free Wasmtime Arena Sandbox (`tachirust-sources`)**: Execute `.wasm` and Aidoku `.aix` sources with zero WASI capabilities, bounded linear memory (`32 MiB`), CPU fuel metering, epoch interruption, SSRF-filtered host HTTP imports, and a per-call `Slab` handle arena dropped deterministically on return.
5. **Option C Dual-Layer Transport**: Keep core HTTP transport clean and idiomatic (`tachirust-api`: REST v1 + RFC 9457 + SSE + OPDS 1.2/PSE) while isolating legacy GraphQL/WebSocket compatibility behind the optional `tachirust-compat-suwayomi` Cargo feature.

## Consequences

- **Positive**: `< 25 MB` idle RSS, zero `SQLITE_BUSY` reader stalls, deterministic plugin teardown with no guest memory leaks, SSRF protection by default, and clean separation between core domain models and legacy GraphQL wire types.
- **Trade-offs**: Android `.apk` extensions are intentionally unsupported by design (replaced by Declarative TOML/Madara scrapers, native `.wasm` plugins, and Aidoku `.aix` packages); dual-layer transport requires maintaining GraphQL type mappings in `tachirust-compat-suwayomi` when optional frontend compatibility is enabled.
