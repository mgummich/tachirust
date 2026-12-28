//! Unified Authentication Manager:
//! - Argon2id password verification (accepting either plaintext or `$argon2id$...` PHC hashes)
//! - 256-bit CSPRNG Bearer & `HttpOnly; SameSite=Lax` Session Cookie tokens (`/api/v1/auth/login`)
//! - Constant-time HTTP Basic Auth fallback for OPDS e-readers & CLI scripts
//! - Host/Origin checks against other websites driving the user's browser

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use tachirust_domain::{DomainError, DomainResult};

use crate::ApiState;

pub const SESSION_COOKIE_NAME: &str = "tachirust_session";
const DEFAULT_SESSION_TTL_SECS: u64 = 7 * 24 * 3600;
const BASIC_CACHE_TTL: Duration = Duration::from_secs(900);
const FAILED_LOGIN_DELAY: Duration = Duration::from_millis(500);
const ARGON2_CONCURRENCY: usize = 4;
const MAX_CLIENT_BUCKETS: usize = 1024;
const CLIENT_BUCKET_IDLE_TTL: Duration = Duration::from_secs(600);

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

/// Extracts the TCP peer IP when `ConnectInfo<SocketAddr>` is attached; ignores spoofable forwarding headers.
pub(crate) struct ClientIp(pub Option<IpAddr>);

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip());
        Ok(Self(ip))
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
    verifier: SecretVerifier,
    sessions: RwLock<HashMap<[u8; 32], u64>>,
    /// Caps concurrent Argon2id hash computations globally without holding permits during backoff sleep.
    argon2_compute: Semaphore,
    /// Per-client IP / IPv6 `/64` failed-login serialization buckets (bounded LRU).
    client_backoffs: Mutex<ClientBackoffTable>,
}

impl BasicAuthCredentials {
    #[must_use]
    pub fn new(username: &str, password_or_phc: &str) -> Self {
        let user_sha256: [u8; 32] = Sha256::digest(username.as_bytes()).into();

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
            verifier,
            sessions: RwLock::new(HashMap::new()),
            argon2_compute: Semaphore::new(ARGON2_CONCURRENCY),
            client_backoffs: Mutex::new(ClientBackoffTable::new()),
        }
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

        let mut guard = self
            .sessions
            .write()
            .map_err(|_| DomainError::Internal("session store lock poisoned".to_owned()))?;
        if guard.len() >= 1024 {
            guard.retain(|_, &mut exp| exp > now);
        }
        guard.insert(token_hash, expires_at);

        Ok((token, expires_at))
    }

    pub fn revoke_token(&self, token: &str) {
        let token_hash: [u8; 32] = Sha256::digest(token.trim().as_bytes()).into();
        if let Ok(mut guard) = self.sessions.write() {
            guard.remove(&token_hash);
        }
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

    pub async fn verify_header(&self, auth_header: &str) -> bool {
        self.verify_header_for_client(auth_header, None).await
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
                let bucket = self.client_bucket_lock(client_ip);
                let _client_guard = bucket.lock().await;
                let p_hash: [u8; 32] = Sha256::digest(pass.as_bytes()).into();
                let ok = user_ok & bool::from(pass_sha256.ct_eq(&p_hash));
                if !ok {
                    tokio::time::sleep(FAILED_LOGIN_DELAY).await;
                }
                ok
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
                let bucket = self.client_bucket_lock(client_ip);
                let _client_guard = bucket.lock().await;
                let p_hash: [u8; 32] = Sha256::digest(pass.as_bytes()).into();
                let ok = user_ok & bool::from(pass_sha256.ct_eq(&p_hash));
                if !ok {
                    tokio::time::sleep(FAILED_LOGIN_DELAY).await;
                }
                ok
            }
        }
    }

    /// Runs Argon2 off async worker threads under a global compute cap while holding only the caller's client bucket during failed-login delay.
    async fn verify_argon2(
        &self,
        user_ok: bool,
        phc: &str,
        pass: &str,
        client_ip: Option<IpAddr>,
    ) -> bool {
        let bucket = self.client_bucket_lock(client_ip);
        let _client_guard = bucket.lock().await;
        let pass_ok = {
            let _compute_permit = self.argon2_compute.acquire().await;
            let (phc, pass) = (phc.to_owned(), pass.to_owned());
            tokio::task::spawn_blocking(move || verify_argon2_phc(&phc, &pass))
                .await
                .unwrap_or(false)
        };
        let ok = user_ok & pass_ok;
        if !ok {
            tokio::time::sleep(FAILED_LOGIN_DELAY).await;
        }
        ok
    }

    fn client_bucket_lock(&self, client_ip: Option<IpAddr>) -> Arc<AsyncMutex<()>> {
        let bucket = ClientBucket::from_ip(client_ip);
        match self.client_backoffs.lock() {
            Ok(mut table) => table.lock_for(bucket),
            Err(poisoned) => poisoned.into_inner().lock_for(bucket),
        }
    }
}

/// Rejects requests that another website makes the user's browser send.
///
/// - A foreign `Origin` means a page of another site is calling us (CSRF).
/// - Without a password, an unknown public `Host` means an attacker's domain was pointed at this
///   server's address (DNS rebinding). With a password, that domain has no credentials to send.
pub async fn reject_foreign_sites(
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

pub async fn require_basic_auth(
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
    let header_ok = match req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        Some(hdr) => expected.verify_header_for_client(hdr, peer_ip).await,
        None => false,
    };

    let cookie_ok = !header_ok
        && extract_session_cookie(req.headers()).is_some_and(|tok| expected.verify_token(tok));

    if header_ok || cookie_ok {
        return next.run(req).await;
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
pub fn extract_session_cookie(headers: &HeaderMap) -> Option<&str> {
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

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
