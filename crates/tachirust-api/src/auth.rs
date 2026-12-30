//! Unified Authentication Manager:
//! - Argon2id password verification (accepting either plaintext or `$argon2id$...` PHC hashes)
//! - 256-bit CSPRNG Bearer & `HttpOnly; SameSite=Lax` Session Cookie tokens (`/api/v1/auth/login`)
//! - Constant-time HTTP Basic Auth fallback for OPDS e-readers & CLI scripts
//! - Host/Origin checks against other websites driving the user's browser

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, Semaphore};

use tachirust_domain::{DomainError, DomainResult, unix_timestamp_secs_u64 as unix_now_secs};
use tachirust_engine::AppEngine;

use crate::ApiState;

pub(crate) const SESSION_COOKIE_NAME: &str = "tachirust_session";
pub(crate) const DEFAULT_SESSION_TTL_SECS: u64 = 7 * 24 * 3600;
/// Sliding sessions renew only once at least 24 hours have elapsed (`< 6 days` remaining),
/// avoiding SQLite writes and `Set-Cookie` headers on every page request.
const SLIDING_RENEW_REMAINING_SECS: u64 = DEFAULT_SESSION_TTL_SECS - 24 * 3600;
const BASIC_CACHE_TTL: Duration = Duration::from_secs(900);
const FAILED_LOGIN_DELAY: Duration = Duration::from_millis(500);
const ARGON2_CONCURRENCY: usize = 4;
const MAX_CLIENT_BUCKETS: usize = 1024;
const CLIENT_BUCKET_IDLE_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionVerifyOutcome {
    Invalid,
    Valid,
    ValidAndRenewed,
}

impl SessionVerifyOutcome {
    #[must_use]
    pub const fn is_valid(self) -> bool {
        !matches!(self, Self::Invalid)
    }
}

#[must_use]
pub(crate) fn format_session_cookie(value: &str, max_age_secs: u64, is_https: bool) -> String {
    let secure_attr = if is_https { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE_NAME}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}{secure_attr}"
    )
}

/// Normalizes peer addresses so IPv4-mapped IPv6 sockets map to IPv4 and native IPv6 shares a `/64` bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ClientBucket {
    Unknown,
    V4(Ipv4Addr),
    V6Prefix([u16; 4]),
}

impl ClientBucket {
    fn from_ip(ip: Option<IpAddr>) -> Self {
        match ip.map(|addr| addr.to_canonical()) {
            None => Self::Unknown,
            Some(IpAddr::V4(v4)) => Self::V4(v4),
            Some(IpAddr::V6(v6)) => {
                let segs = v6.segments();
                Self::V6Prefix([segs[0], segs[1], segs[2], segs[3]])
            }
        }
    }
}

struct ClientBucketSlot {
    lock: Arc<AsyncMutex<()>>,
    last_seen: Instant,
}

struct ClientBackoffTable {
    slots: HashMap<ClientBucket, ClientBucketSlot>,
    overflow: Arc<AsyncMutex<()>>,
}

impl ClientBackoffTable {
    fn new() -> Self {
        Self {
            slots: HashMap::new(),
            overflow: Arc::new(AsyncMutex::new(())),
        }
    }

    fn lock_for(&mut self, bucket: ClientBucket) -> Arc<AsyncMutex<()>> {
        let now = Instant::now();
        if let Some(slot) = self.slots.get_mut(&bucket) {
            slot.last_seen = now;
            return Arc::clone(&slot.lock);
        }

        if self.slots.len() >= MAX_CLIENT_BUCKETS {
            self.slots.retain(|_, slot| {
                Arc::strong_count(&slot.lock) > 1
                    || now.duration_since(slot.last_seen) < CLIENT_BUCKET_IDLE_TTL
            });
            if self.slots.len() >= MAX_CLIENT_BUCKETS {
                let oldest_idle = self
                    .slots
                    .iter()
                    .filter(|(_, slot)| Arc::strong_count(&slot.lock) == 1)
                    .min_by_key(|(_, slot)| slot.last_seen)
                    .map(|(&k, _)| k);
                match oldest_idle {
                    Some(evict_key) => {
                        self.slots.remove(&evict_key);
                    }
                    // Every tracked bucket has an active check in flight; fall back to shared throttle.
                    None => return Arc::clone(&self.overflow),
                }
            }
        }

        let lock = Arc::new(AsyncMutex::new(()));
        self.slots.insert(
            bucket,
            ClientBucketSlot {
                lock: Arc::clone(&lock),
                last_seen: now,
            },
        );
        lock
    }
}

/// Canonical IPv4 or IPv6 CIDR block used to authenticate immediate reverse-proxy socket peers
/// before trusting forwarded client address headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpCidr {
    V4 { network: u32, mask: u32 },
    V6 { network: u128, mask: u128 },
}

impl IpCidr {
    /// Parses a CIDR range (`"172.16.0.0/12"`, `"fc00::/7"`) or bare host IP (`"127.0.0.1"`, `"::1"`).
    pub fn parse(raw: &str) -> DomainResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(DomainError::Validation(
                "trusted proxy CIDR must not be empty".to_owned(),
            ));
        }

        let (addr_part, prefix_part) = match trimmed.split_once('/') {
            Some((a, p)) => (a.trim(), Some(p.trim())),
            None => (trimmed, None),
        };
        let ip: IpAddr = addr_part.parse().map_err(|e| {
            DomainError::Validation(format!("invalid trusted proxy IP/CIDR '{trimmed}': {e}"))
        })?;

        match ip {
            IpAddr::V4(v4) => {
                let prefix = match prefix_part {
                    Some(p) => p.parse::<u8>().map_err(|_| {
                        DomainError::Validation(format!(
                            "invalid IPv4 prefix length in '{trimmed}'"
                        ))
                    })?,
                    None => 32,
                };
                if prefix > 32 {
                    return Err(DomainError::Validation(format!(
                        "IPv4 CIDR prefix length {prefix} out of range (0..=32) in '{trimmed}'"
                    )));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };
                Ok(Self::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                let prefix = match prefix_part {
                    Some(p) => p.parse::<u8>().map_err(|_| {
                        DomainError::Validation(format!(
                            "invalid IPv6 prefix length in '{trimmed}'"
                        ))
                    })?,
                    None => 128,
                };
                if prefix > 128 {
                    return Err(DomainError::Validation(format!(
                        "IPv6 CIDR prefix length {prefix} out of range (0..=128) in '{trimmed}'"
                    )));
                }
                if let Some(mapped_v4) = v6.to_ipv4_mapped()
                    && prefix >= 96
                {
                    let v4_prefix = prefix - 96;
                    let mask = if v4_prefix == 0 {
                        0
                    } else {
                        u32::MAX << (32 - v4_prefix)
                    };
                    return Ok(Self::V4 {
                        network: u32::from(mapped_v4) & mask,
                        mask,
                    });
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - prefix)
                };
                Ok(Self::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    #[must_use]
    pub fn contains(&self, candidate: IpAddr) -> bool {
        match (*self, candidate.to_canonical()) {
            (Self::V4 { network, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == network,
            (Self::V6 { network, mask }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == network,
            (Self::V6 { network, mask }, IpAddr::V4(v4)) => {
                (u128::from(v4.to_ipv6_mapped()) & mask) == network
            }
            (Self::V4 { .. }, IpAddr::V6(_)) => false,
        }
    }
}

fn parse_forwarded_ip_token(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(ip.to_canonical());
    }
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((v6_str, port_part)) = rest.split_once(']')
        && (port_part.is_empty()
            || port_part
                .strip_prefix(':')
                .is_some_and(|p| p.parse::<u16>().is_ok()))
        && let Ok(v6) = v6_str.parse::<Ipv6Addr>()
    {
        return Some(IpAddr::V6(v6).to_canonical());
    }
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return Some(sa.ip().to_canonical());
    }
    None
}

/// Resolves the effective client IP from the TCP socket peer and, ONLY when the immediate TCP peer
/// matches `trusted_proxies`, walks `X-Forwarded-For` right-to-left stripping trusted hops.
#[must_use]
pub(crate) fn resolve_client_ip(
    peer_ip: Option<IpAddr>,
    headers: &HeaderMap,
    trusted_proxies: &[IpCidr],
) -> Option<IpAddr> {
    let peer = peer_ip?.to_canonical();
    let is_trusted = |ip: IpAddr| trusted_proxies.iter().any(|cidr| cidr.contains(ip));
    if trusted_proxies.is_empty() || !is_trusted(peer) {
        return Some(peer);
    }

    let mut xff_tokens: Vec<&str> = Vec::new();
    for val in headers.get_all("x-forwarded-for") {
        if let Ok(s) = val.to_str() {
            for part in s.split(',') {
                let t = part.trim();
                if !t.is_empty() {
                    xff_tokens.push(t);
                }
            }
        }
    }

    if !xff_tokens.is_empty() {
        let mut last_verified = peer;
        for token in xff_tokens.into_iter().rev() {
            let Some(hop_ip) = parse_forwarded_ip_token(token) else {
                // Stop on malformed entry rather than trusting unverified entries to the left.
                return Some(last_verified);
            };
            if !is_trusted(hop_ip) {
                return Some(hop_ip);
            }
            last_verified = hop_ip;
        }
        return Some(last_verified);
    }

    if let Some(real_ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_forwarded_ip_token)
    {
        return Some(real_ip);
    }

    Some(peer)
}

/// Detects whether the client reached TachiRust over HTTPS so session cookies include `; Secure`
/// behind TLS reverse proxies while remaining usable over plain HTTP on localhost/LAN.
#[must_use]
pub(crate) fn request_is_https(
    uri_scheme: Option<&str>,
    peer_ip: Option<IpAddr>,
    headers: &HeaderMap,
    trusted_proxies: &[IpCidr],
) -> bool {
    if uri_scheme.is_some_and(|s| s.eq_ignore_ascii_case("https")) {
        return true;
    }
    // `reject_foreign_sites` validates `Origin` before routes run; an `https://` Origin proves a secure browser context.
    if headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(|o| o.get(..8))
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return true;
    }
    if let Some(peer) = peer_ip.map(|ip| ip.to_canonical())
        && trusted_proxies.iter().any(|cidr| cidr.contains(peer))
    {
        if headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit(',').next())
            .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
        {
            return true;
        }
        if headers
            .get("x-forwarded-ssl")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("on"))
        {
            return true;
        }
    }
    false
}

/// Extractor indicating whether the incoming request arrived over HTTPS (direct TLS, verified HTTPS `Origin`, or trusted proxy).
pub(crate) struct IsHttpsRequest(pub bool);

impl FromRequestParts<ApiState> for IsHttpsRequest {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        let peer_ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip());
        Ok(Self(request_is_https(
            parts.uri.scheme_str(),
            peer_ip,
            &parts.headers,
            &state.trusted_proxies,
        )))
    }
}

/// Extracts the effective client IP (`ConnectInfo<SocketAddr>`, plus right-to-left `X-Forwarded-For`
/// strictly when the immediate socket peer is in `ApiState::trusted_proxies`).
pub(crate) struct ClientIp(pub Option<IpAddr>);

impl FromRequestParts<ApiState> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        let peer_ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip());
        Ok(Self(resolve_client_ip(
            peer_ip,
            &parts.headers,
            &state.trusted_proxies,
        )))
    }
}

enum SecretVerifier {
    PlainAndArgon {
        pass_sha256: [u8; 32],
        argon_phc: Option<String>,
    },
    PhcOnly {
        argon_phc: String,
        verified_cache: RwLock<HashMap<[u8; 32], Instant>>,
    },
}

pub struct BasicAuthCredentials {
    user_sha256: [u8; 32],
    /// Domain-separated SHA-256 fingerprint of `(username, password_or_phc)` so credential changes invalidate persisted sessions.
    cred_fingerprint_hex: String,
    verifier: SecretVerifier,
    sessions: RwLock<HashMap<[u8; 32], u64>>,
    /// Caps concurrent Argon2id hash computations globally without holding permits during backoff sleep.
    argon2_compute: Arc<Semaphore>,
    /// Per-client IP / IPv6 `/64` failed-login serialization buckets (bounded LRU).
    client_backoffs: Mutex<ClientBackoffTable>,
}

impl BasicAuthCredentials {
    #[must_use]
    pub fn new(username: &str, password_or_phc: &str) -> Self {
        let user_sha256: [u8; 32] = Sha256::digest(username.as_bytes()).into();
        let mut fp_hasher = Sha256::new();
        fp_hasher.update((username.len() as u64).to_le_bytes());
        fp_hasher.update(username.as_bytes());
        fp_hasher.update(password_or_phc.as_bytes());
        let cred_fingerprint_hex = hex::encode(fp_hasher.finalize());

        let verifier = if password_or_phc.starts_with("$argon2") {
            SecretVerifier::PhcOnly {
                argon_phc: password_or_phc.to_owned(),
                verified_cache: RwLock::new(HashMap::new()),
            }
        } else {
            let pass_sha256: [u8; 32] = Sha256::digest(password_or_phc.as_bytes()).into();
            let argon_phc = Argon2::default()
                .hash_password(password_or_phc.as_bytes())
                .ok()
                .map(|h: PasswordHash| h.to_string());
            SecretVerifier::PlainAndArgon {
                pass_sha256,
                argon_phc,
            }
        };

        Self {
            user_sha256,
            cred_fingerprint_hex,
            verifier,
            sessions: RwLock::new(HashMap::new()),
            argon2_compute: Arc::new(Semaphore::new(ARGON2_CONCURRENCY)),
            client_backoffs: Mutex::new(ClientBackoffTable::new()),
        }
    }

    fn cache_session_in_memory(
        &self,
        token_hash: [u8; 32],
        expires_at: u64,
        now: u64,
    ) -> DomainResult<()> {
        let mut guard = self
            .sessions
            .write()
            .map_err(|_| DomainError::Internal("session store lock poisoned".to_owned()))?;
        if guard.len() >= 1024 && !guard.contains_key(&token_hash) {
            guard.retain(|_, &mut exp| exp > now);
            if guard.len() >= 1024
                && let Some(evict_key) = guard.iter().min_by_key(|(_, exp)| **exp).map(|(&k, _)| k)
            {
                guard.remove(&evict_key);
            }
        }
        guard.insert(token_hash, expires_at);
        Ok(())
    }

    /// Verifies interactive login credentials via Argon2id and issues a 256-bit session/bearer token.
    pub async fn login_and_issue_token(
        &self,
        username: &str,
        password: &str,
    ) -> DomainResult<(String, u64)> {
        self.login_and_issue_token_for_client(username, password, None)
            .await
    }

    /// Verifies interactive login credentials with failed-attempt backoff scoped to `client_ip`.
    pub async fn login_and_issue_token_for_client(
        &self,
        username: &str,
        password: &str,
        client_ip: Option<IpAddr>,
    ) -> DomainResult<(String, u64)> {
        if !self
            .verify_user_pass_argon2(username, password, client_ip)
            .await
        {
            return Err(DomainError::Validation(
                "invalid username or password".to_owned(),
            ));
        }

        let mut raw = [0_u8; 32];
        getrandom::fill(&mut raw)
            .map_err(|e| DomainError::Internal(format!("CSPRNG error: {e}")))?;
        let token = format!("tr_{}", hex::encode(raw));
        let token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();

        let now = unix_now_secs();
        let expires_at = now.saturating_add(DEFAULT_SESSION_TTL_SECS);
        self.cache_session_in_memory(token_hash, expires_at, now)?;

        Ok((token, expires_at))
    }

    /// Issues a 256-bit session/bearer token and write-through persists its SHA-256 hash into SQLite.
    pub async fn login_and_persist_for_client(
        &self,
        engine: &AppEngine,
        username: &str,
        password: &str,
        client_ip: Option<IpAddr>,
    ) -> DomainResult<(String, u64)> {
        let (token, expires_at) = self
            .login_and_issue_token_for_client(username, password, client_ip)
            .await?;
        let token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let token_hash_hex = hex::encode(token_hash);
        if let Err(err) = engine
            .store_auth_session(&token_hash_hex, &self.cred_fingerprint_hex, expires_at)
            .await
        {
            self.revoke_token(&token);
            return Err(err);
        }
        Ok((token, expires_at))
    }

    pub fn revoke_token(&self, token: &str) {
        let token_hash: [u8; 32] = Sha256::digest(token.trim().as_bytes()).into();
        if let Ok(mut guard) = self.sessions.write() {
            guard.remove(&token_hash);
        }
    }

    pub async fn revoke_token_persisted(
        &self,
        engine: &AppEngine,
        token: &str,
    ) -> DomainResult<()> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let token_hash: [u8; 32] = Sha256::digest(trimmed.as_bytes()).into();
        if let Ok(mut guard) = self.sessions.write() {
            guard.remove(&token_hash);
        }
        engine.revoke_auth_session(&hex::encode(token_hash)).await
    }

    /// Revokes every active Bearer and session-cookie token across memory and SQLite `auth_sessions`.
    pub async fn revoke_all_tokens_persisted(&self, engine: &AppEngine) -> DomainResult<u64> {
        let mem_cleared = if let Ok(mut guard) = self.sessions.write() {
            let count = guard.len() as u64;
            guard.clear();
            count
        } else {
            0
        };
        let db_cleared = engine.revoke_all_auth_sessions().await?;
        Ok(db_cleared.max(mem_cleared))
    }

    #[must_use]
    pub fn verify_token(&self, token: &str) -> bool {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return false;
        }
        let token_hash: [u8; 32] = Sha256::digest(trimmed.as_bytes()).into();
        let now = unix_now_secs();
        self.sessions
            .read()
            .ok()
            .and_then(|g| g.get(&token_hash).copied())
            .is_some_and(|exp| exp > now)
    }

    #[must_use]
    pub fn credential_fingerprint_hex(&self) -> &str {
        &self.cred_fingerprint_hex
    }

    /// Checks the in-memory session cache first, falls back to SQLite `auth_sessions` on cache miss,
    /// and extends `expires_at` by `DEFAULT_SESSION_TTL_SECS` at most once every 24 hours.
    pub async fn verify_token_sliding(
        &self,
        engine: &AppEngine,
        token: &str,
    ) -> SessionVerifyOutcome {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return SessionVerifyOutcome::Invalid;
        }
        let token_hash: [u8; 32] = Sha256::digest(trimmed.as_bytes()).into();
        let now = unix_now_secs();
        let renew_threshold = now.saturating_add(SLIDING_RENEW_REMAINING_SECS);
        let renewed_exp = now.saturating_add(DEFAULT_SESSION_TTL_SECS);

        let cached = self
            .sessions
            .read()
            .ok()
            .and_then(|g| g.get(&token_hash).copied());
        if let Some(exp) = cached {
            if exp >= renew_threshold {
                return SessionVerifyOutcome::Valid;
            }
            if exp > now {
                // Serialize renewal check under write lock so concurrent page requests renew SQLite only once.
                let should_persist_renewal = if let Ok(mut guard) = self.sessions.write() {
                    match guard.get_mut(&token_hash) {
                        Some(cur_exp) if *cur_exp >= renew_threshold => false,
                        Some(cur_exp) if *cur_exp > now => {
                            *cur_exp = renewed_exp;
                            true
                        }
                        _ => return SessionVerifyOutcome::Invalid,
                    }
                } else {
                    false
                };

                if should_persist_renewal {
                    let _ = engine
                        .renew_auth_session(
                            &hex::encode(token_hash),
                            &self.cred_fingerprint_hex,
                            renewed_exp,
                        )
                        .await;
                    return SessionVerifyOutcome::ValidAndRenewed;
                }
                return SessionVerifyOutcome::Valid;
            }
        }

        let token_hash_hex = hex::encode(token_hash);
        if let Ok(Some(db_exp)) = engine
            .verify_auth_session(&token_hash_hex, &self.cred_fingerprint_hex)
            .await
            && db_exp > now
        {
            if db_exp < renew_threshold {
                let _ = self.cache_session_in_memory(token_hash, renewed_exp, now);
                let _ = engine
                    .renew_auth_session(&token_hash_hex, &self.cred_fingerprint_hex, renewed_exp)
                    .await;
                return SessionVerifyOutcome::ValidAndRenewed;
            }
            let _ = self.cache_session_in_memory(token_hash, db_exp, now);
            return SessionVerifyOutcome::Valid;
        }

        if cached.is_some()
            && let Ok(mut guard) = self.sessions.write()
        {
            guard.remove(&token_hash);
        }
        SessionVerifyOutcome::Invalid
    }

    pub async fn verify_token_persisted(&self, engine: &AppEngine, token: &str) -> bool {
        self.verify_token_sliding(engine, token).await.is_valid()
    }

    pub async fn verify_header_persisted(
        &self,
        engine: &AppEngine,
        auth_header: &str,
        client_ip: Option<IpAddr>,
    ) -> bool {
        if let Some(bearer) = auth_header.strip_prefix("Bearer ") {
            return self.verify_token_persisted(engine, bearer).await;
        }
        self.verify_header_for_client(auth_header, client_ip).await
    }

    pub async fn verify_header_for_client(
        &self,
        auth_header: &str,
        client_ip: Option<IpAddr>,
    ) -> bool {
        if let Some(bearer) = auth_header.strip_prefix("Bearer ") {
            return self.verify_token(bearer);
        }
        let Some(encoded) = auth_header.strip_prefix("Basic ") else {
            return false;
        };
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
            return false;
        };
        let Ok(creds_str) = std::str::from_utf8(&decoded) else {
            return false;
        };
        let Some((user, pass)) = creds_str.split_once(':') else {
            return false;
        };

        let u_hash: [u8; 32] = Sha256::digest(user.as_bytes()).into();
        let user_ok = bool::from(self.user_sha256.ct_eq(&u_hash));

        match &self.verifier {
            SecretVerifier::PlainAndArgon { pass_sha256, .. } => {
                self.verify_sha256(user_ok, pass_sha256, pass, client_ip)
                    .await
            }
            SecretVerifier::PhcOnly {
                argon_phc,
                verified_cache,
            } => {
                let p_hash: [u8; 32] = Sha256::digest(pass.as_bytes()).into();
                let now = Instant::now();
                if user_ok
                    && let Ok(g) = verified_cache.read()
                    && g.get(&p_hash).is_some_and(|&exp| exp > now)
                {
                    return true;
                }
                let ok = self
                    .verify_argon2(user_ok, argon_phc, pass, client_ip)
                    .await;
                if ok && let Ok(mut g) = verified_cache.write() {
                    if g.len() >= 64 {
                        g.retain(|_, &mut exp| exp > now);
                    }
                    g.insert(p_hash, now + BASIC_CACHE_TTL);
                }
                ok
            }
        }
    }

    async fn verify_user_pass_argon2(
        &self,
        user: &str,
        pass: &str,
        client_ip: Option<IpAddr>,
    ) -> bool {
        let u_hash: [u8; 32] = Sha256::digest(user.as_bytes()).into();
        let user_ok = bool::from(self.user_sha256.ct_eq(&u_hash));

        match &self.verifier {
            SecretVerifier::PlainAndArgon {
                argon_phc: Some(argon_phc),
                ..
            }
            | SecretVerifier::PhcOnly { argon_phc, .. } => {
                self.verify_argon2(user_ok, argon_phc, pass, client_ip)
                    .await
            }
            SecretVerifier::PlainAndArgon { pass_sha256, .. } => {
                self.verify_sha256(user_ok, pass_sha256, pass, client_ip)
                    .await
            }
        }
    }

    async fn verify_sha256(
        &self,
        user_ok: bool,
        pass_sha256: &[u8; 32],
        pass: &str,
        client_ip: Option<IpAddr>,
    ) -> bool {
        let client_guard = self.client_bucket_lock(client_ip).lock_owned().await;
        let p_hash: [u8; 32] = Sha256::digest(pass.as_bytes()).into();
        let ok = user_ok & bool::from(pass_sha256.ct_eq(&p_hash));
        finish_login_check(client_guard, std::future::ready(ok)).await
    }

    /// Runs Argon2 off async worker threads under a global compute cap while holding only the caller's client bucket during failed-login delay.
    async fn verify_argon2(
        &self,
        user_ok: bool,
        phc: &str,
        pass: &str,
        client_ip: Option<IpAddr>,
    ) -> bool {
        let client_guard = self.client_bucket_lock(client_ip).lock_owned().await;
        let Ok(compute_permit) = Arc::clone(&self.argon2_compute).acquire_owned().await else {
            return false;
        };
        let (phc, pass) = (phc.to_owned(), pass.to_owned());
        finish_login_check(client_guard, async move {
            let pass_ok = tokio::task::spawn_blocking(move || {
                // Held by the hash itself: a started blocking task cannot be cancelled.
                let _compute_permit = compute_permit;
                verify_argon2_phc(&phc, &pass)
            })
            .await
            .unwrap_or(false);
            user_ok & pass_ok
        })
        .await
    }

    fn client_bucket_lock(&self, client_ip: Option<IpAddr>) -> Arc<AsyncMutex<()>> {
        let bucket = ClientBucket::from_ip(client_ip);
        match self.client_backoffs.lock() {
            Ok(mut table) => table.lock_for(bucket),
            Err(poisoned) => poisoned.into_inner().lock_for(bucket),
        }
    }
}

/// Runs `check` plus the failed-login delay in its own task, so a client that hangs up early
/// neither skips the delay nor frees its slot for the next guess.
async fn finish_login_check(
    client_guard: OwnedMutexGuard<()>,
    check: impl Future<Output = bool> + Send + 'static,
) -> bool {
    tokio::spawn(async move {
        let _client_guard = client_guard;
        let ok = check.await;
        if !ok {
            tokio::time::sleep(FAILED_LOGIN_DELAY).await;
        }
        ok
    })
    .await
    .unwrap_or(false)
}

/// Rejects requests that another website makes the user's browser send.
///
/// - A foreign `Origin` means a page of another site is calling us (CSRF).
/// - Without a password, an unknown public `Host` means an attacker's domain was pointed at this
///   server's address (DNS rebinding). With a password, that domain has no credentials to send.
pub(crate) async fn reject_foreign_sites(
    State(state): State<ApiState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
        .map(host_name);
    let is_allowed = |name: &str| state.allowed_hosts.iter().any(|h| h == name);

    if let Some(origin) = req.headers().get(header::ORIGIN) {
        // The port is ignored: common reverse-proxy setups drop it from `Host`.
        let origin_host = origin
            .to_str()
            .ok()
            .and_then(|o| o.split_once("://"))
            .map(|(_, authority)| host_name(authority));
        if !origin_host.is_some_and(|o| Some(&o) == host.as_ref() || is_allowed(&o)) {
            return (StatusCode::FORBIDDEN, "Cross-site request blocked").into_response();
        }
    }

    if state.auth.is_none()
        && let Some(ref name) = host
        && !is_private_host_name(name)
        && !is_allowed(name)
    {
        return (
            StatusCode::FORBIDDEN,
            "Unknown host name. Add it to server.allowed_hosts (TACHIRUST_ALLOWED_HOSTS) or set [auth] credentials.",
        )
            .into_response();
    }

    next.run(req).await
}

/// Lower-case host without port, brackets or trailing dot.
pub(crate) fn host_name(authority: &str) -> String {
    let name = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next(),
        None => authority.split(':').next(),
    };
    name.unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// IP addresses and names that public DNS cannot resolve, so no attacker can own them.
fn is_private_host_name(name: &str) -> bool {
    name.parse::<IpAddr>().is_ok()
        || !name.contains('.')
        || [".localhost", ".local", ".lan", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

pub(crate) async fn require_basic_auth(
    State(state): State<ApiState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let Some(ref expected) = state.auth else {
        return next.run(req).await;
    };

    // Allow unauthenticated liveness probes, login/status endpoints, and public WebUI static shell assets.
    let path = req.uri().path();
    if (req.method() == Method::POST && path == "/api/v1/auth/login")
        || (req.method() == Method::GET
            && matches!(
                path,
                "/api/v1/health/live"
                    | "/api/v1/auth/status"
                    | "/"
                    | "/assets/style.css"
                    | "/assets/app.js"
                    | "/favicon.svg"
            ))
    {
        return next.run(req).await;
    }

    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let client_ip = resolve_client_ip(peer_ip, req.headers(), &state.trusted_proxies);
    let is_https = request_is_https(
        req.uri().scheme_str(),
        peer_ip,
        req.headers(),
        &state.trusted_proxies,
    );
    let header_ok = match req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        Some(hdr) => {
            expected
                .verify_header_persisted(&state.engine, hdr, client_ip)
                .await
        }
        None => false,
    };

    let mut renewed_cookie_token: Option<String> = None;
    let mut cookie_ok = false;
    if !header_ok && let Some(tok) = extract_session_cookie(req.headers()) {
        let outcome = expected.verify_token_sliding(&state.engine, tok).await;
        if outcome == SessionVerifyOutcome::ValidAndRenewed {
            renewed_cookie_token = Some(tok.to_owned());
        }
        cookie_ok = outcome.is_valid();
    }

    if header_ok || cookie_ok {
        let mut resp = next.run(req).await;
        if let Some(tok) = renewed_cookie_token
            && !resp.headers().contains_key(header::SET_COOKIE)
            && let Ok(hv) = HeaderValue::from_str(&format_session_cookie(
                &tok,
                DEFAULT_SESSION_TTL_SECS,
                is_https,
            ))
        {
            resp.headers_mut().insert(header::SET_COOKIE, hv);
        }
        return resp;
    }

    let is_webui_xhr = req
        .headers()
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("TachiRustWebUI"));

    let mut resp = (StatusCode::UNAUTHORIZED, "Authentication required").into_response();
    if !is_webui_xhr {
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"TachiRust\", charset=\"UTF-8\""),
        );
    }
    resp
}

#[must_use]
pub(crate) fn extract_session_cookie(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.trim().split_once('=')
            && k.trim() == SESSION_COOKIE_NAME
        {
            return Some(v.trim());
        }
    }
    None
}

fn verify_argon2_phc(phc_str: &str, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc_str) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hanging_up_on_a_wrong_login_keeps_its_slots_until_the_check_is_done() {
        let creds = BasicAuthCredentials::new("reader", "right");
        let login = creds.login_and_issue_token("reader", "wrong");
        let gave_up = tokio::time::timeout(Duration::from_millis(1), login).await;
        assert!(gave_up.is_err());
        assert_eq!(
            creds.argon2_compute.available_permits(),
            ARGON2_CONCURRENCY - 1
        );
        assert!(creds.client_bucket_lock(None).try_lock().is_err());

        let basic = base64::engine::general_purpose::STANDARD.encode("reader:wrong");
        let creds = BasicAuthCredentials::new("reader", "right");
        let header = format!("Basic {basic}");
        let check = creds.verify_header_for_client(&header, None);
        assert!(
            tokio::time::timeout(Duration::from_millis(1), check)
                .await
                .is_err()
        );
        assert!(creds.client_bucket_lock(None).try_lock().is_err());
    }

    #[test]
    fn ip_cidr_parses_v4_v6_bare_hosts_and_dual_stack_mapped_peers() -> DomainResult<()> {
        let lo_v4 = IpCidr::parse("127.0.0.1")?;
        let docker_v4 = IpCidr::parse("172.16.0.0/12")?;
        let ula_v6 = IpCidr::parse("fc00::/7")?;
        let mapped_v6 = IpCidr::parse("::ffff:10.0.0.0/104")?;

        let Ok(ip_lo) = "127.0.0.1".parse() else {
            panic!("test setup failed: ip_lo")
        };
        let Ok(ip_lo_mapped) = "::ffff:127.0.0.1".parse() else {
            panic!("test setup failed: ip_lo_mapped")
        };
        let Ok(ip_docker) = "172.18.0.5".parse() else {
            panic!("test setup failed: ip_docker")
        };
        let Ok(ip_public) = "198.51.100.42".parse() else {
            panic!("test setup failed: ip_public")
        };
        let Ok(ip_ula) = "fd12:3456::1".parse() else {
            panic!("test setup failed: ip_ula")
        };
        let Ok(ip_ten) = "10.42.1.9".parse() else {
            panic!("test setup failed: ip_ten")
        };

        assert!(lo_v4.contains(ip_lo));
        assert!(lo_v4.contains(ip_lo_mapped));
        assert!(docker_v4.contains(ip_docker));
        assert!(!docker_v4.contains(ip_public));
        assert!(ula_v6.contains(ip_ula));
        assert!(!ula_v6.contains(ip_lo));
        assert!(mapped_v6.contains(ip_ten));

        assert!(IpCidr::parse("").is_err());
        assert!(IpCidr::parse("127.0.0.1/33").is_err());
        assert!(IpCidr::parse("2001:db8::/129").is_err());
        assert!(IpCidr::parse("not-an-ip/24").is_err());
        Ok(())
    }

    #[test]
    fn resolve_client_ip_walks_xff_right_to_left_only_for_trusted_peers() -> DomainResult<()> {
        let trusted = [
            IpCidr::parse("127.0.0.1/32")?,
            IpCidr::parse("172.16.0.0/12")?,
        ];
        let Ok(proxy_lo) = "127.0.0.1".parse() else {
            panic!("test setup failed: proxy_lo")
        };
        let Ok(untrusted_peer) = "198.51.100.10".parse() else {
            panic!("test setup failed: untrusted_peer")
        };
        let Ok(real_client) = "203.0.113.7".parse() else {
            panic!("test setup failed: real_client")
        };

        // 1. Untrusted peer: X-Forwarded-For is completely ignored.
        let mut spoof_headers = HeaderMap::new();
        spoof_headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
        assert_eq!(
            resolve_client_ip(Some(untrusted_peer), &spoof_headers, &trusted),
            Some(untrusted_peer)
        );

        // 2. Trusted peer + multi-hop chain with client-prepended spoofed entry (`1.1.1.1`):
        //    `1.1.1.1` (spoofed) -> `203.0.113.7` (real client) -> `172.18.0.2` (edge proxy) -> `127.0.0.1`
        let mut chain_headers = HeaderMap::new();
        chain_headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.1.1.1, 203.0.113.7, 172.18.0.2"),
        );
        assert_eq!(
            resolve_client_ip(Some(proxy_lo), &chain_headers, &trusted),
            Some(real_client)
        );

        // 3. Malformed rightmost entry stops leftward traversal safely at the last verified hop.
        let mut bad_headers = HeaderMap::new();
        bad_headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.7, garbage-token"),
        );
        assert_eq!(
            resolve_client_ip(Some(proxy_lo), &bad_headers, &trusted),
            Some(proxy_lo)
        );

        // 4. Single-hop `X-Real-IP` fallback when `X-Forwarded-For` is absent.
        let mut real_ip_headers = HeaderMap::new();
        real_ip_headers.insert(
            "x-real-ip",
            HeaderValue::from_static("[::ffff:203.0.113.7]:443"),
        );
        assert_eq!(
            resolve_client_ip(Some(proxy_lo), &real_ip_headers, &trusted),
            Some(real_client)
        );
        Ok(())
    }

    #[test]
    fn request_is_https_detects_tls_origin_and_trusted_proxy_proto_only() -> DomainResult<()> {
        let trusted = [IpCidr::parse("127.0.0.1/32")?];
        let Ok(proxy_lo) = "127.0.0.1".parse() else {
            panic!("test setup failed: proxy_lo")
        };
        let Ok(lan_peer) = "192.168.1.50".parse() else {
            panic!("test setup failed: lan_peer")
        };

        // Plain HTTP on LAN (even with spoofed X-Forwarded-Proto from untrusted peer) stays non-Secure.
        let mut spoofed_proto = HeaderMap::new();
        spoofed_proto.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert!(!request_is_https(
            Some("http"),
            Some(lan_peer),
            &spoofed_proto,
            &trusted
        ));

        // Trusted reverse proxy forwarding `X-Forwarded-Proto: https` marks request HTTPS.
        assert!(request_is_https(
            None,
            Some(proxy_lo),
            &spoofed_proto,
            &trusted
        ));

        // Verified `Origin: https://...` browser request marks request HTTPS even without `trusted_proxies`.
        let mut https_origin = HeaderMap::new();
        https_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://manga.example.com"),
        );
        assert!(request_is_https(None, Some(lan_peer), &https_origin, &[]));
        Ok(())
    }
}
