# Standardized Developer Interface for TachiRust
set shell := ["sh", "-cu"]

sdk_manifest := "crates/tachirust-plugin-sdk/Cargo.toml"
sdk_lock     := "crates/tachirust-plugin-sdk/Cargo.lock"
cargo_flags  := env("CARGO_FLAGS", "")
mkdocs_cfg   := "docs/mkdocs.yml"
mkdocs_pkg   := "mkdocs-material>=9.6,<10"

# Install rustfmt/clippy toolchain components and fetch locked dependencies
setup:
    rustup component add rustfmt clippy 2>/dev/null || true
    cargo fetch --locked

# Run local development server
dev:
    cargo run {{cargo_flags}} -p tachirust-server

# Auto-format workspace and standalone guest plugin SDK
fmt:
    cargo fmt --all
    cargo fmt --manifest-path {{sdk_manifest}}

# Static analysis, JS syntax check, and clippy across minimal, all-features, and plugin SDK
lint:
    @if command -v node >/dev/null 2>&1; then node --check crates/tachirust-api/assets/app.js; fi
    cargo clippy {{cargo_flags}} --workspace --all-targets --no-default-features -- -D warnings
    cargo clippy {{cargo_flags}} --workspace --all-targets --all-features -- -D warnings
    @cp Cargo.lock {{sdk_lock}} && (cargo clippy {{cargo_flags}} --manifest-path {{sdk_manifest}} --all-targets -- -D warnings; rc=$?; rm -f {{sdk_lock}}; exit $rc)

# Unit, integration, regression, and resource-budget tests across workspace and plugin SDK
test:
    cargo test {{cargo_flags}} --workspace --no-default-features
    cargo test {{cargo_flags}} --workspace --all-features
    @cp Cargo.lock {{sdk_lock}} && (cargo test {{cargo_flags}} --manifest-path {{sdk_manifest}}; rc=$?; rm -f {{sdk_lock}}; exit $rc)

# Full local CI gate (fmt --check + lint + test)
check:
    cargo fmt --all -- --check
    cargo fmt --manifest-path {{sdk_manifest}} -- --check
    just lint
    just test

# Build stripped release server binary (target/release/tachirust)
build:
    cargo build {{cargo_flags}} --release --locked -p tachirust-server

# Verify doctests, runnable examples, Markdown links, and MkDocs strict build
docs-check:
    cargo test {{cargo_flags}} --workspace --doc --all-features
    cargo test {{cargo_flags}} --workspace --examples --all-features
    cargo run {{cargo_flags}} -p tachirust-engine --example embedded_library
    @cp Cargo.lock {{sdk_lock}} && (cargo test {{cargo_flags}} --manifest-path {{sdk_manifest}} --doc && cargo build {{cargo_flags}} --manifest-path {{sdk_manifest}} --examples; rc=$?; rm -f {{sdk_lock}}; exit $rc)
    just _verify-md-links
    @if command -v mkdocs >/dev/null 2>&1; then \
        NO_MKDOCS_2_WARNING=1 mkdocs build -f {{mkdocs_cfg}} --strict; \
    elif command -v uvx >/dev/null 2>&1 && NO_MKDOCS_2_WARNING=1 uvx --offline --with "{{mkdocs_pkg}}" mkdocs --version >/dev/null 2>&1; then \
        NO_MKDOCS_2_WARNING=1 uvx --offline --with "{{mkdocs_pkg}}" mkdocs build -f {{mkdocs_cfg}} --strict; \
    fi

# Build Material for MkDocs static site into site/
docs-build:
    @if command -v mkdocs >/dev/null 2>&1; then \
        NO_MKDOCS_2_WARNING=1 mkdocs build -f {{mkdocs_cfg}} --strict; \
    elif command -v uvx >/dev/null 2>&1; then \
        NO_MKDOCS_2_WARNING=1 uvx --with "{{mkdocs_pkg}}" mkdocs build -f {{mkdocs_cfg}} --strict; \
    else \
        echo "Install mkdocs-material (pip install '{{mkdocs_pkg}}') or uv first." >&2; exit 1; \
    fi

# Live-preview Material for MkDocs static site locally
docs-serve:
    @if command -v mkdocs >/dev/null 2>&1; then \
        NO_MKDOCS_2_WARNING=1 mkdocs serve -f {{mkdocs_cfg}}; \
    elif command -v uvx >/dev/null 2>&1; then \
        NO_MKDOCS_2_WARNING=1 uvx --with "{{mkdocs_pkg}}" mkdocs serve -f {{mkdocs_cfg}}; \
    else \
        echo "Install mkdocs-material (pip install '{{mkdocs_pkg}}') or uv first." >&2; exit 1; \
    fi

[private]
_verify-md-links:
    #!/usr/bin/env python3
    import pathlib
    import re
    import sys

    md_files = (
        [pathlib.Path(p) for p in ("README.md", "CHANGELOG.md", "AGENTS.md") if pathlib.Path(p).exists()]
        + list(pathlib.Path(".github").rglob("*.md"))
        + list(pathlib.Path("docs").rglob("*.md"))
    )
    link_re = re.compile(r"!?\[[^\]]*\]\(([^)]+)\)")
    src_re = re.compile(r'\b(?:src|srcset|href)="([^"]+)"')
    code_re = re.compile(r"```.*?```", re.S)
    missing = []

    for md in sorted(md_files):
        stripped = code_re.sub("", md.read_text(encoding="utf-8"))
        candidates = link_re.findall(stripped) + src_re.findall(stripped)
        for raw in candidates:
            target = raw.strip().split()[0].split("#")[0]
            if not target or target.startswith(("http://", "https://", "mailto:", "/api/")):
                continue
            if not (md.parent / target).resolve().exists():
                missing.append(f"{md}: broken link -> {raw}")

    if missing:
        print("\n".join(missing))
        sys.exit(1)
    print(f"Verified {len(md_files)} Markdown files with 0 broken links.")
