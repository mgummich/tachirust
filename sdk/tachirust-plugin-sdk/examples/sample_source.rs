//! Minimal example TachiRust `.wasm` source built with `tachirust-plugin-sdk`.
//!
//! Build for Wasmtime with:
//! `cargo build --manifest-path sdk/tachirust-plugin-sdk/Cargo.toml --example sample_source --target wasm32-unknown-unknown --release`

use std::collections::BTreeMap;

use tachirust_plugin_sdk::{
    FilterValue, GuestSource, ListingKind, MangaDetails, MangaPage, MangaSummary, PageRef,
    PluginManifest, PublicationStatus, RemoteChapter, export_plugin, host,
};

#[derive(Default)]
struct SampleSource;

impl GuestSource for SampleSource {
    fn manifest() -> PluginManifest {
        PluginManifest {
            slug: "wasm.sample".to_owned(),
            name: "Sample Rust WASM Source".to_owned(),
            lang: "en".to_owned(),
            version: 1,
            base_url: Some("https://comics.example.org".to_owned()),
            content_rating: 0,
            supports_latest: true,
        }
    }

    fn fetch_listing(&self, _kind: ListingKind, page: u32) -> Result<MangaPage, String> {
        let html_bytes = host::http_get(
            &format!("https://comics.example.org/catalog?page={page}"),
            &BTreeMap::new(),
        )?;
        let html = String::from_utf8_lossy(&html_bytes);
        let cards = host::select_html(&html, "article.comic-card a")?;
        let entries = cards
            .into_iter()
            .filter_map(|node| {
                let href = node.attr("href")?.to_owned();
                Some(MangaSummary {
                    source_key: href,
                    title: node.text,
                    cover_url: None,
                })
            })
            .collect();
        Ok(MangaPage {
            entries,
            has_next_page: false,
        })
    }

    fn search(
        &self,
        query: &str,
        _filters: &[FilterValue],
        page: u32,
    ) -> Result<MangaPage, String> {
        host::log_info(&format!(
            "searching sample source for '{query}' (page {page})"
        ));
        self.fetch_listing(ListingKind::Popular, page)
    }

    fn fetch_manga_details(&self, manga_key: &str) -> Result<MangaDetails, String> {
        Ok(MangaDetails {
            source_key: manga_key.to_owned(),
            title: manga_key.to_owned(),
            author: None,
            artist: None,
            description: None,
            genres: Vec::new(),
            status: PublicationStatus::Ongoing,
            cover_url: None,
        })
    }

    fn fetch_chapters(&self, _manga_key: &str) -> Result<Vec<RemoteChapter>, String> {
        Ok(Vec::new())
    }

    fn fetch_page_list(&self, _m: &str, _c: &str) -> Result<Vec<PageRef>, String> {
        Ok(Vec::new())
    }
}

export_plugin!(SampleSource);

fn main() {
    let m = SampleSource::manifest();
    println!("{} v{} ({})", m.name, m.version, m.slug);
}
