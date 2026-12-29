# TachiRust — Plugin & Source Authoring Guide

TachiRust eliminates the JVM and supports three safe, sandboxed content source formats:

1. **Declarative TOML + CSS Scrapers (`declarative`)** — Zero code required; ideal for WordPress Madara, MangaStream, and standard HTML sites.
2. **TachiRust Native WASM Modules (`wasm_wit` / `.wasm`)** — Language-agnostic WebAssembly (`wasm32-unknown-unknown`) running inside Wasmtime with fuel & memory caps.
3. **Aidoku `.aix` Packages (`wasm_aix` / `.aix`)** — Compatible with ZIP-packaged Aidoku WebAssembly sources (`Payload/source.json` + `Payload/main.wasm`).

---

## 1. Authoring a Declarative TOML Scraper

Drop a `.toml` file into `<data_dir>/plugins/declarative/` or POST it live to `POST /api/v1/plugins/declarative`:

```toml
[source]
slug = "decl.examplecomic"
name = "Example Comic"
lang = "en"
version = 1
base_url = "https://comics.example.org"
content_rating = 0

[popular]
url_template = "{base_url}/manga/page/{page}/?m_orderby=views"
item_selector = "div.page-item-detail"
title_selector = "div.post-title h3 a"
key_selector = "div.post-title h3 a"
key_attr = "href"
cover_selector = "div.item-thumb img"
next_page_selector = "a.nextpostslink"

[search]
url_template = "{base_url}/page/{page}/?s={query}&post_type=wp-manga"
item_selector = "div.c-tabs-item__content"
title_selector = "div.post-title h3 a"
key_selector = "div.post-title h3 a"
cover_selector = "div.tab-thumb img"

[details]
url_template = "{base_url}/{key}"
title_selector = "div.post-title h1"
author_selector = "div.author-content a"
description_selector = "div.summary__content p"
genre_selector = "div.genres-content a"
status_selector = "div.post-status div.summary-content"
cover_selector = "div.summary_image img"

[chapters]
url_template = "{base_url}/{key}"
item_selector = "li.wp-manga-chapter"
title_selector = "a"
key_selector = "a"
reverse_order = true

[pages]
url_template = "{base_url}/{key}"
image_selector = "div.reading-content img.wp-manga-chapter-img"
inject_referer = true
```

For standard **WordPress Madara** sites, install in a single request without writing any selectors:
```sh
curl -X POST http://127.0.0.1:4567/api/v1/plugins/declarative \
  -H "Content-Type: application/json" \
  -d '{"madara":{"slug":"decl.mysite","name":"My Site","base_url":"https://example.org","lang":"en"}}'
```

---

## 2. Authoring a TachiRust Native `.wasm` Source

### Quick Start with `tachirust-plugin-sdk` (Rust)
Use the included [`crates/tachirust-plugin-sdk`](https://github.com/mgummich/tachirust/tree/main/crates/tachirust-plugin-sdk) guest SDK (`#![deny(unsafe_code)]`) so you never write raw FFI pointers by hand:

```rust
use tachirust_plugin_sdk::{GuestSource, PluginManifest, export_plugin, host};

#[derive(Default)]
struct MySource;

impl GuestSource for MySource {
    fn manifest() -> PluginManifest { /* ... */ }
    // implement fetch_listing, search, fetch_manga_details, fetch_chapters, fetch_page_list
}

export_plugin!(MySource);
```

See [`crates/tachirust-plugin-sdk/examples/sample_source.rs`](https://github.com/mgummich/tachirust/blob/main/crates/tachirust-plugin-sdk/examples/sample_source.rs) for a complete example.

### Low-Level Host ABI (Any `wasm32-unknown-unknown` Language)
Compile any language targeting `wasm32-unknown-unknown` (`cdylib`). The sandboxed guest has zero WASI access and communicates exclusively through host imports in the `"tachirust"` namespace:

### Host Imports (`"tachirust"`)
| Function | Signature | Description |
| :--- | :--- | :--- |
| `http_get` | `(url_ptr: i32, url_len: i32, hdr_ptr: i32, hdr_len: i32) -> i32` | SSRF-guarded HTTP GET; returns positive arena `rid` or `-1` |
| `http_post` | `(url_ptr: i32, url_len: i32, hdr_ptr: i32, hdr_len: i32, body_ptr: i32, body_len: i32) -> i32` | SSRF-guarded HTTP POST; returns positive arena `rid` or `-1` |
| `html_select` | `(html_rid: i32, sel_ptr: i32, sel_len: i32) -> i32` | Runs CSS selector on HTML buffer `rid`; returns JSON array `[{text, html, outer_html, attrs}]` `rid` |
| `settings_json` | `() -> i32` | Returns arena `rid` containing per-source `config_json` bytes |
| `buf_len` | `(rid: i32) -> i32` | Byte length of arena buffer `rid` |
| `buf_read` | `(rid: i32, dst_ptr: i32, dst_len: i32) -> i32` | Copies bytes from `rid` into guest linear memory |
| `free_rid` | `(rid: i32) -> ()` | Optional early release (all handles auto-drop at call exit) |
| `log` | `(level: i32, msg_ptr: i32, msg_len: i32) -> ()` | Structured host logging (`0`=debug, `1`=info, `2`=warn) |

### Guest Exports
All JSON-returning functions pack `(ptr as i64) << 32 | (len as i64)`:
- `memory` — WASM linear memory
- `tachirust_alloc(len: i32) -> i32` — Allocator for JSON input buffers
- `tachirust_manifest() -> i64` — `{ "slug", "name", "lang", "version", "base_url", "content_rating", "supports_latest" }`
- `tachirust_fetch_listing(req_ptr: i32, req_len: i32) -> i64` — Returns `MangaPage` JSON
- `tachirust_search(req_ptr: i32, req_len: i32) -> i64` — Returns `MangaPage` JSON
- `tachirust_fetch_manga_details(req_ptr: i32, req_len: i32) -> i64` — Returns `MangaDetails` JSON
- `tachirust_fetch_chapters(req_ptr: i32, req_len: i32) -> i64` — Returns `Vec<RemoteChapter>` JSON
- `tachirust_fetch_page_list(req_ptr: i32, req_len: i32) -> i64` — Returns `Vec<PageRef>` JSON

---

## 3. Hosting a Plugin Repository Index

Serve a static JSON file over HTTPS and register its URL via `POST /api/v1/plugins/repos`:

```json
{
  "name": "Community TachiRust Plugins",
  "plugins": [
    {
      "slug": "wasm.example",
      "name": "Example WASM Source",
      "lang": "en",
      "version": 1,
      "driver_kind": "wasm_wit",
      "content_rating": 0,
      "download_url": "packages/wasm.example-v1.wasm",
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    }
  ]
}
```

TachiRust also parses Aidoku `index.min.json` (`"sources": [...]`) repositories natively.
