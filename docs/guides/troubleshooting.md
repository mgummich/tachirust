# Troubleshooting & Operations Recipes

Common operational questions and step-by-step fixes when running **TachiRust**.

---

## 1. `403 Forbidden: Unknown host name` or `Cross-site request blocked`

### Cause
When `[auth]` is disabled, TachiRust blocks requests carrying an unknown public `Host` header (DNS-rebinding protection) or a mismatched `Origin` header (CSRF protection).

### Fix
1. **Recommended**: Enable `[auth]` credentials (`TACHIRUST_AUTH_USERNAME` + `TACHIRUST_AUTH_PASSWORD`) whenever TachiRust is reachable beyond `localhost`.
2. **Behind an authenticating reverse proxy (Authelia, Authentik, Cloudflare Access)**: Add your public domain to `server.allowed_hosts` in `config.toml` or set:
   ```sh
   TACHIRUST_ALLOWED_HOSTS="manga.example.com"
   ```
   Ensure your proxy forwards the original `Host` header (`proxy_set_header Host $host;`).

---

## 2. Browser Shows Native Basic Auth Popup Instead of WebUI Login Modal

### Cause
Standard OPDS readers and CLI tools expect `WWW-Authenticate: Basic` on `401 Unauthorized`, whereas browser XHR requests from the built-in WebUI send `X-Requested-With: TachiRustWebUI` to suppress the browser popup and open the Argon2id session login modal.

### Fix
- Visit `/` directly in your browser (which is publicly served so the SPA shell loads) and sign in through the modal (`POST /api/v1/auth/login`), rather than navigating directly to a protected `/api/v1/*` JSON endpoint in the address bar while logged out.

---

## 3. Upstream Source Returns `403/503` Cloudflare Challenge or `CorruptMedia`

### Cause
TachiRust verifies magic bytes (`JPEG`, `PNG`, `WebP`, `GIF`, `AVIF`, `BMP`) on every fetched image and rejects HTML challenge pages instead of saving corrupt `001.jpg` entries.

### Fix
1. Start the optional FlareSolverr sidecar ([`examples/docker-compose.yml`](https://github.com/mgummich/tachirust/blob/main/examples/docker-compose.yml)):
   ```sh
   TACHIRUST_FLARESOLVERR_URL="http://flaresolverr:8191/v1" \
   docker compose -f examples/docker-compose.yml --profile flaresolverr up -d
   ```
2. Solved `cf_clearance` tokens and matching `User-Agent` strings are persisted automatically in `<data_dir>/cookies.json` (`0600` permissions) across restarts.

---

## 4. Sandboxed `.wasm` or `.aix` Plugin Fails with `execution budget exceeded`

### Cause
Wasmtime enforces a `32 MiB` linear memory limit, `50,000,000` instruction fuel budget, and `20s` wall-clock epoch timeout per call by default. Very large HTML catalog pages can exceed the default fuel budget.

### Fix
Increase `[wasm]` limits in `config.toml`:
```toml
[wasm]
max_memory_mib = 64
fuel_budget = 150000000
epoch_deadline_secs = 30
```

---

## 5. Container Healthcheck Fails on Custom Port

### Cause
`tachirust --healthcheck` probes `server.bind_addr` from `config.toml` or `TACHIRUST_BIND_ADDR`. If `TACHIRUST_BIND_ADDR` was passed only on the command line without environment visibility inside `HEALTHCHECK`, the probe defaults to `127.0.0.1:4567`.

### Fix
Set `TACHIRUST_BIND_ADDR` as a container environment variable (or pass `--config /path/to/config.toml` to `--healthcheck`).
