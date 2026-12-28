# Contributing to TachiRust

Thank you for contributing to **TachiRust**! Because TachiRust is a strict **clean-room implementation**, all contributions must comply with our clean-room policy and Rust safety invariants.

---

## 1. Mandatory Clean-Room Policy

Before submitting issues, specifications, or pull requests, read [docs/CLEAN_ROOM_SPEC.md](docs/CLEAN_ROOM_SPEC.md).

### Rules for Code Contributors
1. **No Upstream Source Code**: Do **not** copy, translate, adapt, or reference implementation source code (`.kt`, `.java`, SQL migrations, or internal logic) from `Suwayomi-Server`, `Tachidesk`, or other JVM manga servers.
2. **Permitted References Only**:
   - TachiRust's own specification ([docs/CLEAN_ROOM_SPEC.md](docs/CLEAN_ROOM_SPEC.md)) and architecture ([docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)).
   - Open public specifications: OPDS 1.2, OPDS-PSE v1.1/v1.2, ComicInfo.xml, RFC 9457, Aidoku `.aix` documented WASM ABI, public API documentation (e.g., MangaDex API v5 docs), and publicly documented wire schemas (`.tachibk` protobuf schema / black-box GraphQL SDL).
3. **Specification Separation**: If you have previously studied internal source code of a competing server for a specific subsystem, contribute **only black-box functional requirements or tests** for that subsystem rather than implementation code.

---

## 2. Code Quality & Safety Invariants

Every crate in the workspace enforces strict compile-time guarantees:

- **Zero `unsafe`**: `#![forbid(unsafe_code)]` is enabled workspace-wide.
- **Zero unhandled panics**: `clippy::unwrap_used` and `clippy::expect_used` are denied in library and binary production code (allowed in `#[cfg(test)]` modules with clear assertions).
- **Bounded Memory**: Never read unbounded archives, network bodies, or images fully into memory when streaming or size-capping is possible.
- **Crash Atomicity**: All multi-step file mutations must write to temporary/staging paths, validate content headers, `fsync`, and `rename` atomically.

---

## 3. Development Workflow

### Prerequisites
- Rust `1.100+` (2024 edition)

### Local Checks Before Opening a PR
```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --no-default-features -- -D warnings
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --no-default-features
cargo test --workspace --all-features
cargo clippy --manifest-path sdk/tachirust-plugin-sdk/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path sdk/tachirust-plugin-sdk/Cargo.toml
```

### Commit Style
Use Conventional Commits:
- `feat(storage): add FTS5 prefix search for library mangas`
- `fix(net): block IPv4-mapped IPv6 loopback addresses in SSRF guard`
- `docs(api): document OPDS-PSE page query parameters`
- `test(engine): verify crash recovery of interrupted download jobs`

---

## 4. Dual Licensing

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in TachiRust by you shall be dual-licensed under `MIT OR Apache-2.0`, without any additional terms or conditions.
