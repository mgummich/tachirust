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
