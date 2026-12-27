//! Unified Authentication Manager:
//! - Argon2id password verification (accepting either plaintext or `$argon2id$...` PHC hashes)
//! - 256-bit CSPRNG Bearer & `HttpOnly; SameSite=Lax` Session Cookie tokens (`/api/v1/auth/login`)
//! - Constant-time HTTP Basic Auth fallback for OPDS e-readers & CLI scripts

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argon2::Argon2;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use tachirust_domain::{DomainError, DomainResult};

use crate::ApiState;

pub const SESSION_COOKIE_NAME: &str = "tachirust_session";
const DEFAULT_SESSION_TTL_SECS: u64 = 7 * 24 * 3600;
const BASIC_CACHE_TTL: Duration = Duration::from_secs(900);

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
            let mut salt_bytes = [0_u8; 16];
            let argon_phc = if getrandom::getrandom(&mut salt_bytes).is_ok() {
                SaltString::encode_b64(&salt_bytes).ok().and_then(|salt| {
                    Argon2::default()
                        .hash_password(password_or_phc.as_bytes(), &salt)
                        .ok()
                        .map(|h| h.to_string())
                })
            } else {
                None
            };
            SecretVerifier::PlainAndArgon {
                pass_sha256,
                argon_phc,
            }
        };

        Self {
            user_sha256,
            verifier,
            sessions: RwLock::new(HashMap::new()),
        }
    }

    /// Verifies interactive login credentials via Argon2id and issues a 256-bit session/bearer token.
    pub fn login_and_issue_token(
        &self,
        username: &str,
        password: &str,
    ) -> DomainResult<(String, u64)> {
        if !self.verify_user_pass_argon2(username, password) {
            return Err(DomainError::Validation(
                "invalid username or password".to_owned(),
            ));
        }

        let mut raw = [0_u8; 32];
        getrandom::getrandom(&mut raw)
            .map_err(|e| DomainError::Internal(format!("CSPRNG error: {e}")))?;
        let token = format!("tr_{}", encode_hex(&raw));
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

    #[must_use]
    pub fn verify_header(&self, auth_header: &str) -> bool {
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
                let p_hash: [u8; 32] = Sha256::digest(pass.as_bytes()).into();
                user_ok & bool::from(pass_sha256.ct_eq(&p_hash))
            }
            SecretVerifier::PhcOnly {
                argon_phc,
                verified_cache,
            } => {
                if !user_ok {
                    return false;
                }
                let p_hash: [u8; 32] = Sha256::digest(pass.as_bytes()).into();
                let now = Instant::now();
                if let Ok(g) = verified_cache.read()
                    && g.get(&p_hash).is_some_and(|&exp| exp > now)
                {
                    return true;
                }
                let ok = verify_argon2_phc(argon_phc, pass);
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

    fn verify_user_pass_argon2(&self, user: &str, pass: &str) -> bool {
        let u_hash: [u8; 32] = Sha256::digest(user.as_bytes()).into();
        let user_ok = bool::from(self.user_sha256.ct_eq(&u_hash));

        match &self.verifier {
            SecretVerifier::PlainAndArgon {
                pass_sha256,
                argon_phc,
            } => {
                let pass_ok = match argon_phc.as_deref() {
                    Some(phc) => verify_argon2_phc(phc, pass),
                    None => {
                        let p_hash: [u8; 32] = Sha256::digest(pass.as_bytes()).into();
                        bool::from(pass_sha256.ct_eq(&p_hash))
                    }
                };
                user_ok & pass_ok
            }
            SecretVerifier::PhcOnly { argon_phc, .. } => {
                let pass_ok = verify_argon2_phc(argon_phc, pass);
                user_ok & pass_ok
            }
        }
    }
}

pub async fn require_basic_auth(
    State(state): State<ApiState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let Some(ref expected) = state.auth else {
        return next.run(req).await;
    };

    // Allow unauthenticated POST /api/v1/auth/login so clients can obtain a session token.
    if req.method() == Method::POST && req.uri().path() == "/api/v1/auth/login" {
        return next.run(req).await;
    }

    let header_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|hdr| expected.verify_header(hdr));

    let cookie_ok = !header_ok
        && extract_session_cookie(req.headers()).is_some_and(|tok| expected.verify_token(tok));

    if header_ok || cookie_ok {
        return next.run(req).await;
    }

    let mut resp = (StatusCode::UNAUTHORIZED, "Authentication required").into_response();
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"TachiRust\", charset=\"UTF-8\""),
    );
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

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
