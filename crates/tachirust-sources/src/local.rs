use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;

use tachirust_domain::{
    ContentRating, DomainError, DomainResult, DriverKind, FilterValue, ImageRequest, ListingKind,
    MangaDetails, MangaPage, MangaSource, MangaSummary, MediaPayload, PageRef, PublicationStatus,
    RemoteChapter, SourceDescriptor, SourceSlug,
};
use tachirust_net::{compute_etag, detect_image_mime};
use tachirust_storage::{
    ComicInfo, count_pdf_pages, is_valid_archive_image_name, list_cbz_page_entries,
    list_epub_page_entries, natural_cmp, read_cbz_comic_info, read_cbz_page, read_epub_metadata,
    read_epub_page, read_pdf_page, read_zip_image_entry,
};

const PAGE_SIZE: usize = 24;

/// Built-in driver indexing `<data_dir>/local/` folders and `.cbz`/`.zip` archives.
pub struct LocalSource {
    root: PathBuf,
    descriptor: SourceDescriptor,
}

impl LocalSource {
    pub fn new(root: PathBuf) -> DomainResult<Self> {
        let slug = SourceSlug::parse("local")?;
        let descriptor = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::Local,
            name: "Local Library".to_owned(),
            lang: "multi".to_owned(),
            version: 1,
            base_url: None,
            content_rating: ContentRating::Safe,
            supports_latest: true,
        };
        Ok(Self { root, descriptor })
    }

    fn resolve_safe_path(&self, rel: &str) -> DomainResult<PathBuf> {
        if rel.is_empty() {
            return Err(DomainError::Validation(
                "local source key must not be empty".to_owned(),
            ));
        }
        let p = Path::new(rel);
        if p.is_absolute() {
            return Err(DomainError::Validation(
                "local source key must be relative".to_owned(),
            ));
        }
        for c in p.components() {
            if !matches!(c, Component::Normal(_)) {
                return Err(DomainError::Validation(format!(
                    "path traversal rejected in local key '{rel}'"
                )));
            }
        }
        Ok(self.root.join(p))
    }

    async fn scan_all_series(&self) -> DomainResult<Vec<(u64, MangaSummary)>> {
        let mut dir = match tokio::fs::read_dir(&self.root).await {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(DomainError::Storage(format!("local scan failed: {e}"))),
        };

        let mut items = Vec::new();
        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| DomainError::Storage(format!("local entry read failed: {e}")))?
        {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());

            if meta.is_dir() {
                let cover = find_dir_cover(&entry.path())
                    .await
                    .map(|rel_file| format!("local-file://{file_name}/{rel_file}"));
                items.push((
                    mtime,
                    MangaSummary {
                        source_key: file_name.clone(),
                        title: file_name,
                        cover_url: cover,
                    },
                ));
            } else if meta.is_file()
                && let Some(scheme) = archive_scheme(&file_name)
            {
                let title = strip_archive_ext(&file_name).to_owned();
                items.push((
                    mtime,
                    MangaSummary {
                        source_key: file_name.clone(),
                        title,
                        cover_url: Some(format!("{scheme}://{file_name}#0")),
                    },
                ));
            }
        }

        Ok(items)
    }
}

#[async_trait]
impl MangaSource for LocalSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    async fn fetch_listing(&self, kind: ListingKind, page: u32) -> DomainResult<MangaPage> {
        let mut items = self.scan_all_series().await?;
        match kind {
            ListingKind::Popular => items.sort_by(|(_, a), (_, b)| natural_cmp(&a.title, &b.title)),
            ListingKind::Latest => items.sort_by(|(ta, a), (tb, b)| {
                tb.cmp(ta).then_with(|| natural_cmp(&a.title, &b.title))
            }),
        }
        Ok(paginate(items.into_iter().map(|(_, m)| m).collect(), page))
    }

    async fn search(
        &self,
        query: &str,
        _filters: &[FilterValue],
        page: u32,
    ) -> DomainResult<MangaPage> {
        let needle = query.trim().to_ascii_lowercase();
        let mut items: Vec<MangaSummary> = self
            .scan_all_series()
            .await?
            .into_iter()
            .map(|(_, m)| m)
            .filter(|m| needle.is_empty() || m.title.to_ascii_lowercase().contains(&needle))
            .collect();
        items.sort_by(|a, b| natural_cmp(&a.title, &b.title));
        Ok(paginate(items, page))
    }

    async fn fetch_manga_details(&self, manga_key: &str) -> DomainResult<MangaDetails> {
        let target = self.resolve_safe_path(manga_key)?;
        let meta = tokio::fs::metadata(&target).await.map_err(|_| {
            DomainError::NotFound(format!("local manga '{manga_key}' does not exist"))
        })?;

        if meta.is_file()
            && let Some(scheme) = archive_scheme(manga_key)
        {
            let fallback_title = strip_archive_ext(manga_key).to_owned();
            if is_epub_filename(manga_key) {
                let epub_meta = read_epub_metadata(target).await.unwrap_or_default();
                return Ok(MangaDetails {
                    source_key: manga_key.to_owned(),
                    title: epub_meta.title.unwrap_or(fallback_title),
                    author: epub_meta.author,
                    artist: None,
                    description: epub_meta.description,
                    genres: epub_meta.genres,
                    status: PublicationStatus::Unknown,
                    cover_url: Some(format!("{scheme}://{manga_key}#0")),
                });
            }
            let info = if is_cbz_filename(manga_key) {
                read_cbz_comic_info(target).await?.unwrap_or_default()
            } else {
                ComicInfo::default()
            };
            return Ok(MangaDetails {
                source_key: manga_key.to_owned(),
                title: info
                    .series
                    .clone()
                    .or(info.title.clone())
                    .unwrap_or(fallback_title),
                author: info.writer.clone(),
                artist: info.penciller.clone(),
                description: info.summary.clone(),
                genres: info.genres_vec(),
                status: PublicationStatus::Unknown,
                cover_url: Some(format!("{scheme}://{manga_key}#0")),
            });
        }

        if !meta.is_dir() {
            return Err(DomainError::Validation(format!(
                "unsupported local entry '{manga_key}'"
            )));
        }

        // Check for ComicInfo.xml inside the series folder or inside its first .cbz archive.
        let xml_path = target.join("ComicInfo.xml");
        let mut comic_info = tokio::fs::read_to_string(&xml_path)
            .await
            .ok()
            .and_then(|s| ComicInfo::parse_xml(&s));

        if comic_info.is_none()
            && let Some(first_cbz) = find_first_cbz_in_dir(&target).await
        {
            comic_info = read_cbz_comic_info(first_cbz).await.ok().flatten();
        }

        let info = comic_info.unwrap_or_default();
        let cover_url = if let Some(rel_file) = find_dir_cover(&target).await {
            Some(format!("local-file://{manga_key}/{rel_file}"))
        } else {
            find_first_matching_file(&target, |n| archive_scheme(n).is_some())
                .await
                .and_then(|arc_name| {
                    let scheme = archive_scheme(&arc_name)?;
                    Some(format!("{scheme}://{manga_key}/{arc_name}#0"))
                })
        };

        Ok(MangaDetails {
            source_key: manga_key.to_owned(),
            title: info.series.clone().unwrap_or_else(|| manga_key.to_owned()),
            author: info.writer.clone(),
            artist: info.penciller.clone(),
            description: info.summary.clone(),
            genres: info.genres_vec(),
            status: PublicationStatus::Unknown,
            cover_url,
        })
    }

    async fn fetch_chapters(&self, manga_key: &str) -> DomainResult<Vec<RemoteChapter>> {
        let target = self.resolve_safe_path(manga_key)?;
        let meta = tokio::fs::metadata(&target).await.map_err(|_| {
            DomainError::NotFound(format!("local manga '{manga_key}' does not exist"))
        })?;

        if meta.is_file() && archive_scheme(manga_key).is_some() {
            let mtime = file_mtime(&meta);
            let info = if is_cbz_filename(manga_key) {
                read_cbz_comic_info(target).await?.unwrap_or_default()
            } else {
                ComicInfo::default()
            };
            let ch_num = info.number.as_deref().and_then(|n| n.parse::<f64>().ok());
            return Ok(vec![RemoteChapter {
                source_key: manga_key.to_owned(),
                url: None,
                title: info
                    .title
                    .unwrap_or_else(|| strip_archive_ext(manga_key).to_owned()),
                chapter_number: ch_num.or(Some(1.0)),
                volume_number: info.volume.map(f64::from),
                scanlator: None,
                uploaded_at: Some(mtime),
            }]);
        }

        let mut dir = tokio::fs::read_dir(&target)
            .await
            .map_err(|e| DomainError::Storage(format!("failed reading local manga dir: {e}")))?;

        let mut chapters = Vec::new();
        let mut direct_images = 0_usize;

        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| DomainError::Storage(format!("failed reading entry: {e}")))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let Ok(emeta) = entry.metadata().await else {
                continue;
            };
            let mtime = file_mtime(&emeta);

            if emeta.is_file() && archive_scheme(&name).is_some() {
                let title = strip_archive_ext(&name).to_owned();
                let ch_num = extract_trailing_number(&title);
                chapters.push(RemoteChapter {
                    source_key: format!("{manga_key}/{name}"),
                    url: None,
                    title,
                    chapter_number: ch_num,
                    volume_number: None,
                    scanlator: None,
                    uploaded_at: Some(mtime),
                });
            } else if emeta.is_dir() {
                let ch_num = extract_trailing_number(&name);
                chapters.push(RemoteChapter {
                    source_key: format!("{manga_key}/{name}"),
                    url: None,
                    title: name,
                    chapter_number: ch_num,
                    volume_number: None,
                    scanlator: None,
                    uploaded_at: Some(mtime),
                });
            } else if emeta.is_file()
                && is_valid_archive_image_name(&name)
                && !is_cover_basename(&name)
            {
                direct_images += 1;
            }
        }

        if chapters.is_empty() && direct_images > 0 {
            chapters.push(RemoteChapter {
                source_key: manga_key.to_owned(),
                url: None,
                title: "Chapter 1".to_owned(),
                chapter_number: Some(1.0),
                volume_number: None,
                scanlator: None,
                uploaded_at: Some(file_mtime(&meta)),
            });
        }

        chapters.sort_by(|a, b| natural_cmp(&a.title, &b.title));
        Ok(chapters)
    }

    async fn fetch_page_list(
        &self,
        _manga_key: &str,
        chapter_key: &str,
    ) -> DomainResult<Vec<PageRef>> {
        let target = self.resolve_safe_path(chapter_key)?;
        let meta = tokio::fs::metadata(&target).await.map_err(|_| {
            DomainError::NotFound(format!("local chapter '{chapter_key}' not found"))
        })?;

        if meta.is_file()
            && let Some(scheme) = archive_scheme(chapter_key)
        {
            if is_pdf_filename(chapter_key) {
                let count = count_pdf_pages(target).await?;
                return Ok((0..count)
                    .map(|idx| PageRef {
                        index: idx,
                        locator: format!("{scheme}://{chapter_key}#{idx}"),
                        headers: BTreeMap::new(),
                    })
                    .collect());
            }

            let entries = if is_epub_filename(chapter_key) {
                list_epub_page_entries(target).await?
            } else {
                list_cbz_page_entries(target).await?
            };
            return Ok(entries
                .into_iter()
                .enumerate()
                .map(|(idx, entry)| PageRef {
                    index: idx as u32,
                    locator: format!(
                        "{scheme}://{chapter_key}#@{}",
                        encode_entry_fragment(&entry)
                    ),
                    headers: BTreeMap::new(),
                })
                .collect());
        }

        if !meta.is_dir() {
            return Err(DomainError::Validation(format!(
                "unsupported local chapter target '{chapter_key}'"
            )));
        }

        let mut dir = tokio::fs::read_dir(&target)
            .await
            .map_err(|e| DomainError::Storage(format!("failed reading chapter folder: {e}")))?;

        let mut names = Vec::new();
        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| DomainError::Storage(format!("failed reading page entry: {e}")))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            if is_valid_archive_image_name(&name) && !is_cover_basename(&name) {
                names.push(name);
            }
        }
        names.sort_by(|a, b| natural_cmp(a, b));

        Ok(names
            .into_iter()
            .enumerate()
            .map(|(idx, name)| PageRef {
                index: idx as u32,
                locator: format!("local-file://{chapter_key}/{name}"),
                headers: BTreeMap::new(),
            })
            .collect())
    }

    async fn fetch_image(&self, req: &ImageRequest) -> DomainResult<MediaPayload> {
        if let Some(rest) = req.locator.strip_prefix("local-file://") {
            let path = self.resolve_safe_path(rest)?;
            let raw = tokio::fs::read(&path).await.map_err(|e| {
                DomainError::NotFound(format!("local image '{rest}' not readable: {e}"))
            })?;
            let mime = detect_image_mime(&raw)?;
            let etag = compute_etag(&raw);
            return Ok(MediaPayload {
                bytes: Bytes::from(raw),
                content_type: mime.to_owned(),
                etag,
            });
        }

        if let Some(rest) = req.locator.strip_prefix("local-cbz://") {
            let (rel_cbz, target) = parse_zip_locator(rest, "local-cbz")?;
            let cbz_path = self.resolve_safe_path(rel_cbz)?;
            return match target {
                ZipPageTarget::Entry(entry) => read_zip_image_entry(cbz_path, entry).await,
                ZipPageTarget::Index(idx) => read_cbz_page(cbz_path, idx).await,
            };
        }

        if let Some(rest) = req.locator.strip_prefix("local-epub://") {
            let (rel_epub, target) = parse_zip_locator(rest, "local-epub")?;
            let epub_path = self.resolve_safe_path(rel_epub)?;
            return match target {
                ZipPageTarget::Entry(entry) => read_zip_image_entry(epub_path, entry).await,
                ZipPageTarget::Index(idx) => read_epub_page(epub_path, idx).await,
            };
        }

        if let Some(rest) = req.locator.strip_prefix("local-pdf://") {
            let (rel_pdf, page_idx) = parse_indexed_locator(rest, "local-pdf")?;
            let pdf_path = self.resolve_safe_path(rel_pdf)?;
            return read_pdf_page(pdf_path, page_idx).await;
        }

        Err(DomainError::Validation(format!(
            "unsupported local image locator '{}'",
            req.locator
        )))
    }
}

fn paginate(all: Vec<MangaSummary>, page: u32) -> MangaPage {
    let page_idx = page.saturating_sub(1) as usize;
    let start = page_idx.saturating_mul(PAGE_SIZE);
    if start >= all.len() {
        return MangaPage {
            entries: Vec::new(),
            has_next_page: false,
        };
    }
    let end = (start + PAGE_SIZE).min(all.len());
    let has_next_page = end < all.len();
    MangaPage {
        entries: all[start..end].to_vec(),
        has_next_page,
    }
}

enum ZipPageTarget {
    Entry(String),
    Index(u32),
}

fn encode_entry_fragment(entry: &str) -> String {
    entry.replace('%', "%25").replace('#', "%23")
}

fn decode_entry_fragment(encoded: &str) -> String {
    encoded.replace("%23", "#").replace("%25", "%")
}

fn parse_zip_locator<'a>(rest: &'a str, scheme: &str) -> DomainResult<(&'a str, ZipPageTarget)> {
    let (rel, frag) = rest
        .rsplit_once('#')
        .ok_or_else(|| DomainError::Validation(format!("malformed {scheme} locator")))?;
    if let Some(encoded_entry) = frag.strip_prefix('@') {
        if encoded_entry.is_empty() {
            return Err(DomainError::Validation(format!(
                "empty entry name in {scheme} locator"
            )));
        }
        return Ok((
            rel,
            ZipPageTarget::Entry(decode_entry_fragment(encoded_entry)),
        ));
    }
    let page_idx: u32 = frag
        .parse()
        .map_err(|_| DomainError::Validation(format!("invalid page index in {scheme} locator")))?;
    Ok((rel, ZipPageTarget::Index(page_idx)))
}

fn parse_indexed_locator<'a>(rest: &'a str, scheme: &str) -> DomainResult<(&'a str, u32)> {
    let (rel, idx_str) = rest
        .rsplit_once('#')
        .ok_or_else(|| DomainError::Validation(format!("malformed {scheme} locator")))?;
    let page_idx: u32 = idx_str
        .parse()
        .map_err(|_| DomainError::Validation(format!("invalid page index in {scheme} locator")))?;
    Ok((rel, page_idx))
}

fn is_cbz_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".cbz") || lower.ends_with(".zip")
}

fn is_epub_filename(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".epub")
}

fn is_pdf_filename(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".pdf")
}

fn archive_scheme(name: &str) -> Option<&'static str> {
    if is_cbz_filename(name) {
        Some("local-cbz")
    } else if is_epub_filename(name) {
        Some("local-epub")
    } else if is_pdf_filename(name) {
        Some("local-pdf")
    } else {
        None
    }
}

fn strip_archive_ext(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

fn is_cover_basename(name: &str) -> bool {
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    stem.eq_ignore_ascii_case("cover") || stem.eq_ignore_ascii_case("folder")
}

async fn find_dir_cover(dir: &Path) -> Option<String> {
    let candidates = [
        "cover.jpg",
        "cover.jpeg",
        "cover.png",
        "cover.webp",
        "cover.avif",
        "cover.gif",
    ];
    for c in candidates {
        if dir.join(c).is_file() {
            return Some(c.to_owned());
        }
    }
    None
}

async fn find_first_matching_file(dir: &Path, predicate: impl Fn(&str) -> bool) -> Option<String> {
    let mut rd = tokio::fs::read_dir(dir).await.ok()?;
    let mut names = Vec::new();
    while let Ok(Some(e)) = rd.next_entry().await {
        let name = e.file_name().to_string_lossy().to_string();
        if predicate(&name) {
            names.push(name);
        }
    }
    names.sort_by(|a, b| natural_cmp(a, b));
    names.into_iter().next()
}

async fn find_first_cbz_in_dir(dir: &Path) -> Option<PathBuf> {
    find_first_matching_file(dir, is_cbz_filename)
        .await
        .map(|n| dir.join(n))
}

fn file_mtime(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

fn extract_trailing_number(title: &str) -> Option<f64> {
    let tokens: Vec<&str> = title
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter(|s| !s.is_empty() && s.chars().any(|c| c.is_ascii_digit()))
        .collect();
    tokens.last().and_then(|last| last.parse::<f64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_source_indexes_series_folders_and_blocks_traversal() {
        let tmp = tempfile::tempdir();
        assert!(tmp.is_ok());
        let Ok(dir) = tmp else {
            panic!("test setup failed: dir")
        };

        let series_dir = dir.path().join("Rust Chronicles");
        let ch1_dir = series_dir.join("Chapter 01");
        assert!(tokio::fs::create_dir_all(&ch1_dir).await.is_ok());

        let png_bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        assert!(
            tokio::fs::write(series_dir.join("cover.png"), png_bytes)
                .await
                .is_ok()
        );
        assert!(
            tokio::fs::write(ch1_dir.join("2.png"), png_bytes)
                .await
                .is_ok()
        );
        assert!(
            tokio::fs::write(ch1_dir.join("10.png"), png_bytes)
                .await
                .is_ok()
        );
        assert!(
            tokio::fs::write(
                series_dir.join("ComicInfo.xml"),
                "<ComicInfo><Series>Rust Chronicles</Series><Writer>Ferris</Writer></ComicInfo>",
            )
            .await
            .is_ok()
        );

        let src_res = LocalSource::new(dir.path().to_path_buf());
        assert!(src_res.is_ok());
        let Ok(src) = src_res else {
            panic!("test setup failed: src")
        };

        // Must reject directory traversal
        assert!(src.fetch_manga_details("../outside").await.is_err());

        let listing = src.fetch_listing(ListingKind::Popular, 1).await;
        assert_eq!(listing.map(|p| p.entries.len()).ok(), Some(1));

        let details = src.fetch_manga_details("Rust Chronicles").await;
        assert!(details.is_ok());
        if let Ok(d) = details {
            assert_eq!(d.author.as_deref(), Some("Ferris"));
        }

        let chapters = src.fetch_chapters("Rust Chronicles").await;
        assert_eq!(chapters.as_ref().map(Vec::len).ok(), Some(1));

        let pages = src
            .fetch_page_list("Rust Chronicles", "Rust Chronicles/Chapter 01")
            .await;
        assert!(pages.is_ok());
        if let Ok(p) = pages {
            assert_eq!(p.len(), 2);
            // Verify natural order: 2.png comes before 10.png
            assert!(p[0].locator.ends_with("/2.png"));
            assert!(p[1].locator.ends_with("/10.png"));

            let img = src
                .fetch_image(&ImageRequest {
                    locator: p[0].locator.clone(),
                    headers: BTreeMap::new(),
                })
                .await;
            assert!(img.is_ok());
        }
    }
}
