use async_trait::async_trait;

use crate::error::DomainResult;
use crate::models::{
    FilterValue, ImageRequest, ListingKind, MangaDetails, MangaPage, MediaPayload, PageRef,
    RemoteChapter, SourceDescriptor, SourceFilterDescriptor,
};

/// Unified JVM-free content source contract implemented by Local, Native, Declarative, and WASM drivers.
#[async_trait]
pub trait MangaSource: Send + Sync {
    fn descriptor(&self) -> &SourceDescriptor;

    /// Typed search/catalog filter descriptors supported by this source.
    fn filter_schema(&self) -> Vec<SourceFilterDescriptor> {
        Vec::new()
    }

    /// Optional UI settings schema (e.g. from Aidoku `settings.json` or plugin manifest).
    fn settings_schema(&self) -> serde_json::Value {
        serde_json::Value::Array(Vec::new())
    }

    /// Hot-applies updated per-source JSON settings in memory without reloading or recompiling the driver.
    fn update_settings(&self, _settings: serde_json::Value) -> DomainResult<()> {
        Ok(())
    }

    /// Optional packaged source icon (e.g. `Payload/icon.png` inside `.aix`).
    fn icon(&self) -> Option<MediaPayload> {
        None
    }

    /// Attempts to match a pasted HTTP(S) URL to `(manga_key, optional_chapter_key)` on this source.
    fn resolve_deep_url(&self, _raw_url: &str) -> Option<(String, Option<String>)> {
        None
    }

    async fn fetch_listing(&self, kind: ListingKind, page: u32) -> DomainResult<MangaPage>;

    async fn search(
        &self,
        query: &str,
        filters: &[FilterValue],
        page: u32,
    ) -> DomainResult<MangaPage>;

    async fn fetch_manga_details(&self, manga_key: &str) -> DomainResult<MangaDetails>;

    async fn fetch_chapters(&self, manga_key: &str) -> DomainResult<Vec<RemoteChapter>>;

    async fn fetch_page_list(
        &self,
        manga_key: &str,
        chapter_key: &str,
    ) -> DomainResult<Vec<PageRef>>;

    async fn fetch_image(&self, req: &ImageRequest) -> DomainResult<MediaPayload>;
}
