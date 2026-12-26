# Security Policy

## Security Model

TachiRust is designed to process untrusted remote HTML/JSON/images and execute third-party WebAssembly (`.wasm` / `.aix`) source plugins safely:

1. **Memory Safety**: 100% safe Rust (`#![forbid(unsafe_code)]`) across all TachiRust workspace crates; TLS via `rustls` (no OpenSSL C surface).
2. **SSRF Mitigation (`tachirust-net`)**: Outbound scraper and plugin HTTP requests resolve DNS through a hardened resolver that blocks loopback (`127.0.0.0/8`, `::1`), unspecified (`0.0.0.0/8`), private RFC1918 (`10/8`, `172.16/12`, `192.168/16`), link-local/cloud metadata (`169.254/16`, `fe80::/10`), and unique-local (`fc00::/7`) addresses by default.
3. **WASM Sandboxing (`tachirust-sources`)**: Plugins run with zero WASI filesystem/socket privileges, capped linear memory (`32 MiB`), CPU instruction fuel limits, and wall-clock epoch deadlines.
4. **Media & Path Sanitization (`tachirust-storage`)**: Downloaded files verify image magic bytes before archiving and enforce strict path-component sanitization to prevent zip-slip and directory traversal.
5. **Safe Defaults**: The HTTP server binds to `127.0.0.1:4567` by default. Enabling LAN/WAN binding without authentication logs a startup security warning.

## Supported Versions

| Version | Supported |
| :--- | :--- |
| `0.1.x` (`main`) | Yes |

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities (such as SSRF bypasses, WASM sandbox escapes, path traversal, or authentication flaws).

- Report vulnerabilities privately via **GitHub Private Vulnerability Reporting** (Security Advisories tab) or directly to the maintainer (`github@tacolove.de`).
- Include reproduction steps, affected crate/endpoint, and impact assessment.
- We aim to acknowledge reports within **48 hours** and publish a coordinated fix + advisory within **14 days**.
