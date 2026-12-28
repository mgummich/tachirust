//! Source registry and JVM-free drivers:
//! - `LocalSource` (`local`)
//! - `MangaDexSource` (`native.mangadex`)
//! - `DeclarativeSource` (TOML/CSS site templates including WordPress Madara)
//! - `WasmNativeSource` & `AidokuAixSource` (Wasmtime sandboxed `.wasm` and `.aix` plugins)

pub mod declarative;
pub mod html_dom;
pub mod local;
pub mod mangadex;
pub mod wasm;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use tachirust_domain::{DomainError, DomainResult, MangaSource, SourceDescriptor, SourceSlug};

pub use declarative::{DeclarativeSource, DeclarativeSourceSpec};
pub use local::LocalSource;
pub use mangadex::MangaDexSource;
pub use wasm::aix_plugin::AidokuAixSource;
pub use wasm::native_plugin::{WasmNativeSource, WasmPluginManifest};
pub use wasm::{WasmSandboxLimits, WasmSandboxRuntime};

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

    pub fn unregister(&self, slug_raw: &str) -> DomainResult<SourceDescriptor> {
        let slug = SourceSlug::parse(slug_raw)?;
        let mut guard = self
            .sources
            .write()
            .map_err(|_| DomainError::Internal("source registry lock poisoned".to_owned()))?;
        let removed = guard.remove(&slug).ok_or_else(|| {
            DomainError::NotFound(format!("source '{slug_raw}' is not registered"))
        })?;
        Ok(removed.descriptor().clone())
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

    pub fn all(&self) -> DomainResult<Vec<Arc<dyn MangaSource>>> {
        let guard = self
            .sources
            .read()
            .map_err(|_| DomainError::Internal("source registry lock poisoned".to_owned()))?;
        Ok(guard.values().cloned().collect())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.sources.read().map_or(0, |g| g.len())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
