//! Runnable example embedding `AppEngine` in pure Rust:
//! indexes a local manga folder, imports it into the SQLite WAL library, queries via FTS5 + keyset
//! cursor pagination, streams a verified page image, and shuts down cleanly.

use std::error::Error;
use std::sync::Arc;

use tachirust_domain::{MangaFilter, MangaSortField};
use tachirust_engine::{AppEngine, EngineConfig};
use tachirust_net::{HardenedHttpClient, NetworkConfig};
use tachirust_sources::{LocalSource, SourceRegistry};
use tachirust_storage::DataPaths;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let paths = DataPaths::initialize(temp.path()).await?;

    // Seed a local 2-page series under `<data_dir>/local/Clean Room Saga/Chapter 01/`
    let chapter_dir = paths.local_dir.join("Clean Room Saga").join("Chapter 01");
    tokio::fs::create_dir_all(&chapter_dir).await?;
    let minimal_png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
    tokio::fs::write(chapter_dir.join("01.png"), minimal_png).await?;
    tokio::fs::write(chapter_dir.join("02.png"), minimal_png).await?;

    let registry = SourceRegistry::new();
    registry.register(Arc::new(LocalSource::new(paths.local_dir.clone())?))?;
    let http = HardenedHttpClient::new(NetworkConfig::default())?;
    let engine = AppEngine::start(paths, EngineConfig::default(), registry, http).await?;

    let manga = engine
        .import_from_source("local", "Clean Room Saga", true)
        .await?;
    let page = engine
        .list_mangas(&MangaFilter {
            in_library: Some(true),
            query: Some("Clean Room".to_owned()),
            sort_by: Some(MangaSortField::Title),
            limit: Some(10),
            ..MangaFilter::default()
        })
        .await?;
    assert_eq!(page.len(), 1);

    let chapters = engine.list_chapters(manga.id).await?;
    let first_page = engine.stream_chapter_page(chapters[0].id, 0, true).await?;
    println!(
        "Imported '{}' ({} chapter, streamed {} bytes of {})",
        manga.title,
        chapters.len(),
        first_page.bytes.len(),
        first_page.content_type
    );

    engine.shutdown().await;
    Ok(())
}
