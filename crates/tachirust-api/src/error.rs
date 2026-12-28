use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use tachirust_domain::DomainError;

#[derive(Debug)]
pub struct ApiError(pub DomainError);

#[derive(Debug, Serialize)]
struct ProblemDetails {
    #[serde(rename = "type")]
    problem_type: &'static str,
    title: &'static str,
    status: u16,
    detail: String,
}

impl From<DomainError> for ApiError {
    fn from(value: DomainError) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, title) = match &self.0 {
            DomainError::NotFound(_) => (StatusCode::NOT_FOUND, "Not Found"),
            DomainError::Validation(_) => (StatusCode::BAD_REQUEST, "Bad Request"),
            DomainError::Conflict(_) => (StatusCode::CONFLICT, "Conflict"),
            DomainError::SsrfBlocked(_) => (StatusCode::FORBIDDEN, "Outbound Target Blocked"),
            DomainError::CorruptMedia(_) => (StatusCode::UNPROCESSABLE_ENTITY, "Corrupt Media"),
            DomainError::Source { .. } | DomainError::Network(_) => {
                (StatusCode::BAD_GATEWAY, "Upstream Source Error")
            }
            DomainError::Storage(_) | DomainError::Internal(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
            }
        };

        let body = ProblemDetails {
            problem_type: "about:blank",
            title,
            status: status.as_u16(),
            detail: self.0.to_string(),
        };

        let mut resp = (status, Json(body)).into_response();
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        resp
    }
}

#[must_use]
pub(crate) fn unauthorized_problem(detail: impl Into<String>) -> Response {
    let body = ProblemDetails {
        problem_type: "about:blank",
        title: "Unauthorized",
        status: StatusCode::UNAUTHORIZED.as_u16(),
        detail: detail.into(),
    };
    let mut resp = (StatusCode::UNAUTHORIZED, Json(body)).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    resp
}
