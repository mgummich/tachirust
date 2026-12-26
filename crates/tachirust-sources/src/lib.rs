//! Source registry and built-in JVM-free drivers (`LocalSource`, `MangaDexSource`).

pub mod local;
pub mod mangadex;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use tachirust_domain::{DomainError, DomainResult, MangaSource, SourceDescriptor, SourceSlug};

pub use local::LocalSource;
pub use mangadex::MangaDexSource;

#[derive(Clone, Default)]
pub struct SourceRegistry {
    sources: Arc<RwLock<BTreeMap<SourceSlug, Arc<dyn MangaSource>>>>,
}

impl SourceRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, source: Arc<dyn MangaSource>) -> DomainResult<()> {
        let slug = source.descriptor().slug.clone();
        let mut guard = self
            .sources
            .write()
            .map_err(|_| DomainError::Internal("source registry lock poisoned".to_owned()))?;
        guard.insert(slug, source);
        Ok(())
    }

    pub fn get(&self, slug_raw: &str) -> DomainResult<Arc<dyn MangaSource>> {
        let slug = SourceSlug::parse(slug_raw)?;
        let guard = self
            .sources
            .read()
            .map_err(|_| DomainError::Internal("source registry lock poisoned".to_owned()))?;
        guard
            .get(&slug)
            .cloned()
            .ok_or_else(|| DomainError::NotFound(format!("source '{slug_raw}' is not registered")))
    }

    pub fn list(&self) -> DomainResult<Vec<SourceDescriptor>> {
        let guard = self
            .sources
            .read()
            .map_err(|_| DomainError::Internal("source registry lock poisoned".to_owned()))?;
        Ok(guard.values().map(|s| s.descriptor().clone()).collect())
    }

    pub fn len(&self) -> usize {
        self.sources.read().map_or(0, |g| g.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
