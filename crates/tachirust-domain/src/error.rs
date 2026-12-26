use thiserror::Error;

pub type DomainResult<T> = Result<T, DomainError>;

#[derive(Debug, Error)]
pub enum DomainError {
    #[error("not found: {0}")]
    NotFound(String),

    #[error("validation failed: {0}")]
    Validation(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("SSRF policy blocked target: {0}")]
    SsrfBlocked(String),

    #[error("corrupt or unsupported media payload: {0}")]
    CorruptMedia(String),

    #[error("source error ({source_slug}): {message}")]
    Source {
        source_slug: String,
        message: String,
    },

    #[error("network error: {0}")]
    Network(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("internal error: {0}")]
    Internal(String),
}
