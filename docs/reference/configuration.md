# TachiRust — Configuration Guide

TachiRust loads configuration in precedence order (highest last):
1. Built-in safe defaults
2. TOML file (`--config <path>`, or `./config.toml` if present)
3. Environment variables (`TACHIRUST_*`)

---

## Configuration Reference (`config.toml`)

```toml
[server]
# Socket address to bind. Keep 127.0.0.1 unless behind TLS reverse proxy or auth is enabled.
bind_addr = "127.0.0.1:4567"

# Root runtime directory for SQLite DB, local manga, downloads, and caches.
data_dir = "./data"

# Structured log filter (error, warn, info, debug, trace, or per-crate e.g. "info,tachirust_engine=debug").
log_level = "info"

# Serve the built-in zero-dependency lightweight WebUI at `/`.
enable_embedded_ui = true

# Enable `/api/graphql` (HTTP + WebSocket subscriptions) and legacy singular `/api/v1/manga/*` routes.
enable_suwayomi_compat = true

# Host names accepted when [auth] is off. IP addresses, single-label names (`nas`) and
# `.localhost`, `.local`, `.lan`, `.internal`, `.home.arpa` always work. Any other name gets
# 403, because a hostile website could point its own domain at this server.
allowed_hosts = []

# Reverse-proxy IPs or CIDRs trusted for right-to-left `X-Forwarded-For` / `X-Real-IP` client IP
# extraction (used to isolate per-client failed-login backoff buckets behind Caddy/Nginx/Traefik).
# Forwarding headers from peers outside this list are always ignored.
trusted_proxies = []

[auth]
# Optional HTTP Basic authentication protecting both /api/v1/* and /api/opds/v1.2/*.
# Leave omitted or empty to disable authentication on localhost.
# username = "admin"
# password = "replace-with-strong-secret"

[storage]
# Maximum read-only SQLite WAL pool connections (writer pool is fixed at 1 serialized connection).
sqlite_read_connections = 8

# Maximum remote reader page cache size on disk in MiB.
page_cache_max_mib = 512

[network]
# User-Agent sent on outbound HTTP requests.
user_agent = "TachiRust/0.1.0"

# Per-request HTTP timeout in seconds.
request_timeout_secs = 30

# Minimum interval in milliseconds between outbound requests to the same hostname.
min_host_interval_ms = 250

# Keep false in production to block SSRF against loopback, RFC1918 LAN, and link-local IPs.
allow_private_ips = false

# Optional FlareSolverr RPC endpoint for Cloudflare 403/503 challenge resolution.
# flaresolverr_url = "http://127.0.0.1:8191/v1"

# Optional outbound HTTP, HTTPS, or SOCKS5 proxy.
# proxy_url = "socks5://127.0.0.1:1080"

[downloads]
# Maximum concurrent chapter downloads across all sources.
concurrent_chapters = 2

# Maximum concurrent chapter downloads targeting a single content source.
max_concurrent_per_source = 1

# Auto-delete downloaded .cbz archive when a chapter is marked read.
delete_after_read = false

[wasm]
# Hard linear memory ceiling in MiB per sandboxed .wasm / .aix plugin call.
max_memory_mib = 32

# Maximum WebAssembly CPU instructions allowed per plugin call before deterministic termination.
fuel_budget = 50000000

# Maximum wall-clock seconds per plugin call before epoch interruption.
epoch_deadline_secs = 20

[updater]
# Background refresh interval in seconds (`0` = manual trigger only; `43200` = every 12 hours).
interval_secs = 0
skip_completed = true
skip_unread = false
skip_unstarted = false
auto_download_new_chapters = false
auto_download_scanlators = []
exclude_scanlators = []

[backups]
# Scheduled `.tachibk` snapshot interval in seconds (`0` = manual only; `86400` = daily).
interval_secs = 0
max_retained = 7
```

---

## Environment Variable Overrides

| Variable | Maps To | Example |
| :--- | :--- | :--- |
| `TACHIRUST_CONFIG` | Path to TOML config file | `/etc/tachirust/config.toml` |
| `TACHIRUST_BIND_ADDR` | `server.bind_addr` | `0.0.0.0:4567` |
| `TACHIRUST_DATA_DIR` | `server.data_dir` | `/var/lib/tachirust` |
| `TACHIRUST_LOG_LEVEL` | `server.log_level` | `info,tachirust_net=debug` |
| `TACHIRUST_AUTH_USERNAME` | `auth.username` | `reader` |
| `TACHIRUST_AUTH_PASSWORD` | `auth.password` | `s3cr3t-p4ssw0rd` |
| `TACHIRUST_CONCURRENT_DOWNLOADS` | `downloads.concurrent_chapters` | `3` |
| `TACHIRUST_MAX_DOWNLOADS_PER_SOURCE` | `downloads.max_concurrent_per_source` | `1` |
| `TACHIRUST_ALLOW_PRIVATE_IPS` | `network.allow_private_ips` | `false` |
| `TACHIRUST_FLARESOLVERR_URL` | `network.flaresolverr_url` | `http://flaresolverr:8191/v1` |
| `TACHIRUST_PROXY_URL` | `network.proxy_url` | `socks5://127.0.0.1:1080` |
| `TACHIRUST_ENABLE_EMBEDDED_UI` | `server.enable_embedded_ui` | `true` |
| `TACHIRUST_ENABLE_SUWAYOMI_COMPAT` | `server.enable_suwayomi_compat` | `true` |
| `TACHIRUST_ALLOWED_HOSTS` | `server.allowed_hosts` (comma-separated) | `manga.example.com` |
| `TACHIRUST_TRUSTED_PROXIES` | `server.trusted_proxies` (comma-separated CIDRs/IPs) | `127.0.0.1/32,::1/128` |

---

## Runtime Data Directory Layout

On startup, TachiRust creates the following hierarchy inside `data_dir` automatically:

- `db/tachirust.sqlite` — Primary SQLite WAL database.
- `local/` — Drop local manga series directories or `.cbz`, `.epub`, and image-embedded `.pdf` archives here to browse via the `local` source.
  - `<Series Title>/cover.jpg` + `<Series Title>/Chapter 01.cbz` (or `.epub`, `.pdf`, or image subfolders)
  - `<Single Volume>.cbz` / `.epub` / `.pdf`
- `downloads/` — Completed atomic `<source>/<manga>/<chapter>.cbz` archives (with embedded `ComicInfo.xml`).
- `downloads/.staging/` — Ephemeral download workspace automatically purged on crash recovery.
- `cache/pages/` — Content-addressed remote page cache.
- `cache/covers/` — Cached manga cover images, plus your uploaded covers (`custom_*`). Automatic cleanup never removes `custom_*` files; keep them if you empty the cache by hand.
- `plugins/` — Installed `.aix`, `.wasm`, and declarative source definitions.
- `backups/` — Exported `.tachibk` archives.
