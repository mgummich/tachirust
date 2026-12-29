# Getting Started with TachiRust (5-Minute Tutorial)

In this tutorial you will build **TachiRust**, start the server locally, import a manga series, and connect either the built-in WebUI or an OPDS-PSE e-reader.

---

## 1. Prerequisites

- **Rust `1.100+`** (`rustup update stable`) and `make`

---

## 2. Build & Start the Server

```sh
git clone https://github.com/mgummich/tachirust.git
cd tachirust
cargo build --release -p tachirust-server
./target/release/tachirust
```

On first boot, TachiRust creates `./data` (`db/`, `local/`, `downloads/`, `cache/`, `plugins/`, `backups/`) and listens on **`http://127.0.0.1:4567`**, exposing:

- **Embedded WebUI**: `http://127.0.0.1:4567/`
- **REST v1 + SSE + OpenAPI 3.1**: `http://127.0.0.1:4567/api/v1/health` & `/api/v1/openapi.json`
- **OPDS 1.2 + OPDS-PSE Feed**: `http://127.0.0.1:4567/api/opds/v1.2`
- **Optional Suwayomi GraphQL + GraphiQL**: `http://127.0.0.1:4567/api/graphql`

---

## 3. Add Your First Series

### Option A: Local `.cbz`, `.epub`, `.pdf`, or Image Folders
Drop any series folder or archive into `./data/local/`:

```text
./data/local/
└── Clean Room Saga/
    ├── cover.jpg
    ├── Chapter 01.cbz
    └── Chapter 02.epub
```

Open `http://127.0.0.1:4567/`, switch to **Browse Sources**, select **`Local Manga [multi] (local)`**, and click the series card to import it into your library.

### Option B: Remote Catalog or Sandboxed Plugin
In **Browse Sources**, select **`MangaDex [en]`** to search and import directly, or visit **Plugins & OPDS** to hot-install a WordPress Madara preset, TachiRust `.wasm` module, or Aidoku `.aix` package without restarting.

---

## 4. Customize Configuration & Enable Authentication

Copy the sample configuration from [`examples/config.toml`](https://github.com/mgummich/tachirust/blob/main/examples/config.toml):

```sh
cp examples/config.toml config.toml
./target/release/tachirust --config config.toml
```

Or configure purely via environment variables before exposing on your LAN:

```sh
TACHIRUST_BIND_ADDR="0.0.0.0:4567" \
TACHIRUST_DATA_DIR="./data" \
TACHIRUST_AUTH_USERNAME="reader" \
TACHIRUST_AUTH_PASSWORD="change-me-strong-password" \
./target/release/tachirust
```

---

## 5. Connect an E-Reader (KOReader, Panels, Chunky)

Add a new OPDS catalog in your reader pointing to:

```text
http://<server-ip>:4567/api/opds/v1.2
```

OPDS-PSE clients stream and resize individual pages on demand (`?page={pageNumber}&width={maxWidth}`) and automatically sync your reading progress back to SQLite.

---

## Next Steps
- Deploy with Docker or `systemd`: [Production Deployment Guide](../guides/deployment.md)
- Configure proxies, updater schedules, and backups: [Configuration Reference](../reference/configuration.md)
- Write a custom scraper or WASM plugin: [Plugin & Source Authoring Guide](../guides/plugin-development.md)
