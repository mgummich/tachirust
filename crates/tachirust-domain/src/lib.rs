//! Pure domain types, strongly-typed identifiers, error taxonomy, and core traits.
//!
//! This crate performs zero network or filesystem I/O.

pub mod error;
pub mod events;
pub mod ids;
pub mod models;
pub mod source;

pub use error::{DomainError, DomainResult};
pub use events::DomainEvent;
pub use ids::{CategoryId, ChapterId, DownloadJobId, MangaId, SourceNumericId, SourceSlug};
pub use models::*;
pub use source::MangaSource;

/// Current UTC Unix timestamp in whole seconds (`u64`).
#[must_use]
pub fn unix_timestamp_secs_u64() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Current UTC Unix timestamp in whole seconds (`i64`) for SQLite `INTEGER` columns.
#[must_use]
pub fn unix_timestamp_secs() -> i64 {
    i64::try_from(unix_timestamp_secs_u64()).unwrap_or(i64::MAX)
}
