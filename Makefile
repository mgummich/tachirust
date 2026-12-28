# Standardized Developer Interface for TachiRust
.PHONY: setup dev fmt lint test check build docs-check docs-build docs-serve

SDK_MANIFEST := crates/tachirust-plugin-sdk/Cargo.toml
SDK_LOCK     := crates/tachirust-plugin-sdk/Cargo.lock
CARGO_FLAGS  ?=
MKDOCS_PKG   := mkdocs-material>=9.6,<10

setup:
	rustup component add rustfmt clippy 2>/dev/null || true
	cargo fetch --locked

dev:
	cargo run $(CARGO_FLAGS) -p tachirust-server

fmt:
	cargo fmt --all
	cargo fmt --manifest-path $(SDK_MANIFEST)

lint:
	@if command -v node >/dev/null 2>&1; then node --check crates/tachirust-api/assets/app.js; fi
	cargo clippy $(CARGO_FLAGS) --workspace --all-targets --no-default-features -- -D warnings
	cargo clippy $(CARGO_FLAGS) --workspace --all-targets --all-features -- -D warnings
	@cp Cargo.lock $(SDK_LOCK) && \
		(cargo clippy $(CARGO_FLAGS) --manifest-path $(SDK_MANIFEST) --all-targets -- -D warnings; \
		rc=$$?; rm -f $(SDK_LOCK); exit $$rc)

test:
	cargo test $(CARGO_FLAGS) --workspace --no-default-features
	cargo test $(CARGO_FLAGS) --workspace --all-features
	@cp Cargo.lock $(SDK_LOCK) && \
		(cargo test $(CARGO_FLAGS) --manifest-path $(SDK_MANIFEST); \
		rc=$$?; rm -f $(SDK_LOCK); exit $$rc)

check:
	cargo fmt --all -- --check
	cargo fmt --manifest-path $(SDK_MANIFEST) -- --check
	$(MAKE) lint CARGO_FLAGS="$(CARGO_FLAGS)"
	$(MAKE) test CARGO_FLAGS="$(CARGO_FLAGS)"

build:
	cargo build $(CARGO_FLAGS) --release --locked -p tachirust-server

docs-check:
	cargo test $(CARGO_FLAGS) --workspace --doc --all-features
	cargo test $(CARGO_FLAGS) --workspace --examples --all-features
	cargo run $(CARGO_FLAGS) -p tachirust-engine --example embedded_library
	@cp Cargo.lock $(SDK_LOCK) && \
		(cargo test $(CARGO_FLAGS) --manifest-path $(SDK_MANIFEST) --doc && \
		 cargo build $(CARGO_FLAGS) --manifest-path $(SDK_MANIFEST) --examples; \
		 rc=$$?; rm -f $(SDK_LOCK); exit $$rc)
	@python3 -c '\
import pathlib, re, sys; \
md_files = [pathlib.Path(p) for p in ("README.md", "CHANGELOG.md") if pathlib.Path(p).exists()] + \
           ([pathlib.Path("AGENTS.md")] if pathlib.Path("AGENTS.md").exists() else []) + \
           list(pathlib.Path(".github").rglob("*.md")) + \
           list(pathlib.Path("docs").rglob("*.md")); \
link_re = re.compile(r"!?\[[^\]]*\]\(([^)]+)\)"); \
code_re = re.compile(r"```.*?```", re.S); \
missing = []; \
[missing.append(f"{md}: broken link -> {raw}") \
 for md in sorted(md_files) \
 for raw in link_re.findall(code_re.sub("", md.read_text(encoding="utf-8"))) \
 for target in [raw.strip().split()[0].split("#")[0]] \
 if target and not target.startswith(("http://", "https://", "mailto:", "/api/")) \
 and not (md.parent / target).resolve().exists()]; \
print("\n".join(missing)) if missing else print(f"Verified {len(md_files)} Markdown files with 0 broken links."); \
sys.exit(1 if missing else 0)'
	@if command -v mkdocs >/dev/null 2>&1; then \
		mkdocs build --strict -d site; \
	elif command -v uvx >/dev/null 2>&1 && NO_MKDOCS_2_WARNING=1 uvx --offline --with "$(MKDOCS_PKG)" mkdocs --version >/dev/null 2>&1; then \
		NO_MKDOCS_2_WARNING=1 uvx --offline --with "$(MKDOCS_PKG)" mkdocs build --strict -d site; \
	fi

docs-build:
	@if command -v mkdocs >/dev/null 2>&1; then \
		NO_MKDOCS_2_WARNING=1 mkdocs build --strict -d site; \
	elif command -v uvx >/dev/null 2>&1; then \
		NO_MKDOCS_2_WARNING=1 uvx --with "$(MKDOCS_PKG)" mkdocs build --strict -d site; \
	else \
		echo "Install mkdocs-material (pip install '$(MKDOCS_PKG)') or uv first." >&2; exit 1; \
	fi

docs-serve:
	@if command -v mkdocs >/dev/null 2>&1; then \
		NO_MKDOCS_2_WARNING=1 mkdocs serve; \
	elif command -v uvx >/dev/null 2>&1; then \
		NO_MKDOCS_2_WARNING=1 uvx --with "$(MKDOCS_PKG)" mkdocs serve; \
	else \
		echo "Install mkdocs-material (pip install '$(MKDOCS_PKG)') or uv first." >&2; exit 1; \
	fi
