# TachiRust — Production Deployment Guide

TachiRust compiles into a single self-contained binary (**~15 MB** stripped) requiring `< 25 MB` of idle RAM, making it ideal for Raspberry Pi, NAS appliances, and micro-VPS instances.

---

## 1. Docker Compose

```sh
docker compose -f examples/docker-compose.yml up -d
```

To enable automatic Cloudflare 403/503 challenge solving with the optional FlareSolverr sidecar:

```sh
TACHIRUST_FLARESOLVERR_URL="http://flaresolverr:8191/v1" \
docker compose -f examples/docker-compose.yml --profile flaresolverr up -d
```

---

## 2. Hardened Linux `systemd` Service

1. Copy the release binary to `/usr/local/bin/tachirust` (`chmod 0755`).
2. Install the unit file from [`examples/systemd/tachirust.service`](https://github.com/mgummich/tachirust/blob/main/examples/systemd/tachirust.service):
   ```sh
   sudo cp examples/systemd/tachirust.service /etc/systemd/system/tachirust.service
   sudo systemctl daemon-reload
   sudo systemctl enable --now tachirust
   ```
3. Inspect logs and memory usage:
   ```sh
   systemctl status tachirust
   journalctl -u tachirust -f
   ```

---

## 3. Reverse Proxy (Caddy & Nginx)

Because TachiRust serves Server-Sent Events (`/api/v1/events`) and optional GraphQL WebSocket subscriptions (`/api/graphql`), configure your TLS reverse proxy for streaming connections.

If you use a public host name without TachiRust's own `[auth]` credentials, list it in `server.allowed_hosts` (`TACHIRUST_ALLOWED_HOSTS`); other public names get `403`. The proxy must pass the original `Host` header, as below.

When TachiRust `[auth]` is enabled behind a reverse proxy, add the proxy's loopback or container network CIDR to `server.trusted_proxies` (e.g. `TACHIRUST_TRUSTED_PROXIES="127.0.0.1/32,::1/128"`) so failed-login backoff buckets isolate real end-user IPs via right-to-left `X-Forwarded-For` verification rather than grouping all proxied traffic under the proxy IP.

### Caddy (`Caddyfile`)
```caddyfile
manga.example.com {
    reverse_proxy 127.0.0.1:4567
}
```

### Nginx
```nginx
location / {
    proxy_pass http://127.0.0.1:4567;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    # WebSocket & SSE streaming support
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_buffering off;
    proxy_read_timeout 3600s;
}
```

---

## 4. Argon2id Password Hashing

You can store an Argon2id PHC hash directly in `config.toml` instead of a plaintext password:

```toml
[auth]
username = "reader"
password = "$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>"
```

Clients can authenticate via:
- Interactive login (`POST /api/v1/auth/login`) -> sets `HttpOnly; SameSite=Lax` cookie `tachirust_session` and returns `{ "token": "tr_..." }` for `Authorization: Bearer <token>`.
- Standard HTTP Basic Auth (`Authorization: Basic ...`) for OPDS 1.2 / OPDS-PSE e-readers (KOReader, Panels).

---

## 5. Prometheus / OpenMetrics Monitoring

Scrape `/api/v1/metrics` (`text/plain; version=0.0.4`) to monitor:
- `tachirust_library_mangas`
- `tachirust_registered_sources`
- `tachirust_download_queue_jobs`
- `tachirust_downloads_paused`
- `tachirust_updater_running`
- `tachirust_updater_last_finished_timestamp_seconds`
