use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{DomainError, DomainResult};

macro_rules! define_i64_id {
    ($name:ident, $doc:expr) => {
        #[doc = $doc]
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub i64);

        impl $name {
            #[must_use]
            pub const fn new(raw: i64) -> Self {
                Self(raw)
            }

            #[must_use]
            pub const fn get(self) -> i64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl From<i64> for $name {
            fn from(value: i64) -> Self {
                Self(value)
            }
        }
    };
}

define_i64_id!(MangaId, "Unique database identifier for a manga record.");
define_i64_id!(
    ChapterId,
    "Unique database identifier for a chapter record."
);
define_i64_id!(
    CategoryId,
    "Unique database identifier for a library category."
);
define_i64_id!(
    DownloadJobId,
    "Unique database identifier for a queued download job."
);
define_i64_id!(
    SourceNumericId,
    "Deterministic 63-bit positive integer source identifier used for backups and legacy clients."
);

/// Canonical human-readable source identifier (e.g., `local`, `native.mangadex`, `aix.en.demo`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SourceSlug(String);

impl SourceSlug {
    /// Validates and constructs a canonical source slug (`[a-z0-9._-]`, 1..=128 chars).
    pub fn parse(raw: impl Into<String>) -> DomainResult<Self> {
        let s = raw.into();
        if s.is_empty() || s.len() > 128 {
            return Err(DomainError::Validation(
                "source slug must be between 1 and 128 characters".to_owned(),
            ));
        }
        let valid = s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
        if !valid || s.starts_with('.') || s.ends_with('.') {
            return Err(DomainError::Validation(format!(
                "invalid source slug '{s}': use lowercase ASCII letters, digits, '.', '_', or '-'"
            )));
        }
        Ok(Self(s))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Computes a deterministic non-negative 63-bit numeric identifier for this source slug.
    ///
    /// `local` maps deterministically to `0` to match universal local-source backup conventions.
    #[must_use]
    pub fn deterministic_numeric_id(&self) -> SourceNumericId {
        if self.0 == "local" {
            return SourceNumericId(0);
        }
        let digest = Sha256::digest(self.0.as_bytes());
        let mut buf = [0_u8; 8];
        buf.copy_from_slice(&digest[..8]);
        // Clear the sign bit so SQLite / Protobuf int64 representations stay strictly positive.
        let positive = u64::from_be_bytes(buf) & 0x7FFF_FFFF_FFFF_FFFF;
        let non_zero = if positive == 0 { 1 } else { positive };
        SourceNumericId(non_zero as i64)
    }
}

impl fmt::Display for SourceSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for SourceSlug {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_slug_maps_to_zero_and_others_are_positive_deterministic() {
        let local = SourceSlug::parse("local");
        assert!(local.is_ok());
        if let Ok(slug) = local {
            assert_eq!(slug.deterministic_numeric_id(), SourceNumericId(0));
        }

        let md1 = SourceSlug::parse("native.mangadex");
        let md2 = SourceSlug::parse("native.mangadex");
        assert!(md1.is_ok() && md2.is_ok());
        if let (Ok(a), Ok(b)) = (md1, md2) {
            assert_eq!(a.deterministic_numeric_id(), b.deterministic_numeric_id());
            assert!(a.deterministic_numeric_id().get() > 0);
        }
    }

    #[test]
    fn rejects_invalid_source_slugs() {
        assert!(SourceSlug::parse("").is_err());
        assert!(SourceSlug::parse("../escape").is_err());
        assert!(SourceSlug::parse("UPPERCASE").is_err());
    }
}
