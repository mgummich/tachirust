use axum::extract::State;
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::ApiState;

/// Pre-hashed HTTP Basic Auth credentials evaluated in constant time (`subtle::ConstantTimeEq`).
#[derive(Clone)]
pub struct BasicAuthCredentials {
    user_sha256: [u8; 32],
    pass_sha256: [u8; 32],
}

impl BasicAuthCredentials {
    #[must_use]
    pub fn new(username: &str, password: &str) -> Self {
        let user_sha256: [u8; 32] = Sha256::digest(username.as_bytes()).into();
        let pass_sha256: [u8; 32] = Sha256::digest(password.as_bytes()).into();
        Self {
            user_sha256,
            pass_sha256,
        }
    }

    #[must_use]
    pub fn verify_header(&self, auth_header: &str) -> bool {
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
        let p_hash: [u8; 32] = Sha256::digest(pass.as_bytes()).into();

        bool::from(self.user_sha256.ct_eq(&u_hash) & self.pass_sha256.ct_eq(&p_hash))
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

    let authorized = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|hdr| expected.verify_header(hdr));

    if authorized {
        return next.run(req).await;
    }

    let mut resp = (StatusCode::UNAUTHORIZED, "Authentication required").into_response();
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"TachiRust\", charset=\"UTF-8\""),
    );
    resp
}
