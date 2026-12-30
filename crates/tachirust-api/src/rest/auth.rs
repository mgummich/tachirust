use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::auth::{
    ClientIp, DEFAULT_SESSION_TTL_SECS, IsHttpsRequest, SessionVerifyOutcome,
    extract_session_cookie, format_session_cookie,
};
use crate::{ApiError, ApiState};

#[derive(Debug, Deserialize)]
pub(super) struct LoginBody {
    username: String,
    password: String,
}

#[derive(Debug, Serialize)]
struct LoginResponse {
    auth_enabled: bool,
    token: Option<String>,
    expires_at: Option<u64>,
}

#[derive(Debug, Serialize)]
struct AuthStatusResponse {
    auth_enabled: bool,
    authenticated: bool,
}

#[derive(Debug, Serialize)]
struct LogoutAllResponse {
    revoked_sessions: u64,
}

pub(super) async fn auth_status(
    State(state): State<ApiState>,
    ClientIp(client_ip): ClientIp,
    IsHttpsRequest(is_https): IsHttpsRequest,
    headers: HeaderMap,
) -> Response {
    let Some(ref creds) = state.auth else {
        return Json(AuthStatusResponse {
            auth_enabled: false,
            authenticated: true,
        })
        .into_response();
    };
    let header_ok = match headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        Some(hdr) => {
            creds
                .verify_header_persisted(&state.engine, hdr, client_ip)
                .await
        }
        None => false,
    };
    let mut renewed_cookie_token: Option<&str> = None;
    let mut cookie_ok = false;
    if !header_ok && let Some(tok) = extract_session_cookie(&headers) {
        let outcome = creds.verify_token_sliding(&state.engine, tok).await;
        if outcome == SessionVerifyOutcome::ValidAndRenewed {
            renewed_cookie_token = Some(tok);
        }
        cookie_ok = outcome.is_valid();
    }

    let mut resp = Json(AuthStatusResponse {
        auth_enabled: true,
        authenticated: header_ok || cookie_ok,
    })
    .into_response();
    if let Some(tok) = renewed_cookie_token
        && let Ok(hv) = HeaderValue::from_str(&format_session_cookie(
            tok,
            DEFAULT_SESSION_TTL_SECS,
            is_https,
        ))
    {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

pub(super) async fn auth_login(
    State(state): State<ApiState>,
    ClientIp(client_ip): ClientIp,
    IsHttpsRequest(is_https): IsHttpsRequest,
    Json(body): Json<LoginBody>,
) -> Result<Response, ApiError> {
    let Some(ref creds) = state.auth else {
        return Ok(Json(LoginResponse {
            auth_enabled: false,
            token: None,
            expires_at: None,
        })
        .into_response());
    };

    let Ok((token, expires_at)) = creds
        .login_and_persist_for_client(&state.engine, &body.username, &body.password, client_ip)
        .await
    else {
        return Ok(crate::error::unauthorized_problem(
            "invalid username or password",
        ));
    };

    let cookie = format_session_cookie(&token, DEFAULT_SESSION_TTL_SECS, is_https);
    let mut resp = Json(LoginResponse {
        auth_enabled: true,
        token: Some(token),
        expires_at: Some(expires_at),
    })
    .into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    Ok(resp)
}

pub(super) async fn auth_logout(
    State(state): State<ApiState>,
    IsHttpsRequest(is_https): IsHttpsRequest,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some(ref creds) = state.auth {
        if let Some(bearer) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
        {
            creds.revoke_token_persisted(&state.engine, bearer).await?;
        }
        if let Some(cookie_tok) = extract_session_cookie(&headers) {
            creds
                .revoke_token_persisted(&state.engine, cookie_tok)
                .await?;
        }
    }

    let clear = format_session_cookie("", 0, is_https);
    let mut resp = StatusCode::NO_CONTENT.into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    Ok(resp)
}

pub(super) async fn auth_logout_all(
    State(state): State<ApiState>,
    IsHttpsRequest(is_https): IsHttpsRequest,
) -> Result<Response, ApiError> {
    let revoked_sessions = match state.auth.as_ref() {
        Some(creds) => creds.revoke_all_tokens_persisted(&state.engine).await?,
        None => 0,
    };
    let clear = format_session_cookie("", 0, is_https);
    let mut resp = Json(LogoutAllResponse { revoked_sessions }).into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    Ok(resp)
}
