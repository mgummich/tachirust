use std::cmp::Ordering;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use tokio::io::AsyncWriteExt;

static NEXT_ATOMIC_TMP_ID: AtomicU64 = AtomicU64::new(1);

use bytes::Bytes;
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use tachirust_domain::{DomainError, DomainResult, MediaPayload};
use tachirust_net::{MAX_PAYLOAD_BYTES, compute_etag, detect_image_mime};

use crate::comicinfo::ComicInfo;

#[derive(Debug, Clone)]
pub struct StagedPage {
    pub index: u32,
    pub extension: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ArchiveManager {
    downloads_dir: PathBuf,
    staging_dir: PathBuf,
}

impl ArchiveManager {
    pub async fn new(downloads_dir: PathBuf) -> DomainResult<Self> {
        let staging_dir = downloads_dir.join(".staging");
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .map_err(|e| DomainError::Storage(format!("failed to create staging dir: {e}")))?;
        Ok(Self {
            downloads_dir,
            staging_dir,
        })
    }

    #[must_use]
    pub fn downloads_dir(&self) -> &Path {
        &self.downloads_dir
    }

    #[must_use]
    pub fn staging_dir(&self) -> &Path {
        &self.staging_dir
    }

    /// Purges leftover temporary download directories after an unclean shutdown.
    pub async fn cleanup_staging(&self) -> DomainResult<()> {
        let _ = self.sweep_staging_entries().await?;
        Ok(())
    }

    /// Removes any files or directories inside `.staging/` and returns how many top-level entries were cleaned.
    pub async fn sweep_staging_entries(&self) -> DomainResult<usize> {
        tokio::fs::create_dir_all(&self.staging_dir)
            .await
            .map_err(|e| DomainError::Storage(format!("failed to create staging dir: {e}")))?;
        let mut rd = tokio::fs::read_dir(&self.staging_dir)
            .await
            .map_err(|e| DomainError::Storage(format!("failed reading staging dir: {e}")))?;
        let mut removed = 0_usize;
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| DomainError::Storage(format!("failed reading staging entry: {e}")))?
        {
            let p = entry.path();
            let ok = match entry.file_type().await {
                Ok(ft) if ft.is_dir() => tokio::fs::remove_dir_all(&p).await.is_ok(),
                _ => tokio::fs::remove_file(&p).await.is_ok(),
            };
            if ok {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Computes a safe relative `.cbz` path: `<source>/<manga>/<chapter>.cbz`.
    #[must_use]
    pub fn build_relative_cbz_path(
        source_slug: &str,
        manga_title: &str,
        chapter_title: &str,
        chapter_id: i64,
    ) -> String {
        let src = sanitize_filename(source_slug);
        let manga = sanitize_filename(manga_title);
        // The id goes after truncation: it keeps equal or long titles from sharing one file.
        let ch = sanitize_filename(chapter_title);
        format!("{src}/{manga}/{ch}__{chapter_id}.cbz")
    }

    /// Resolves a stored relative archive path strictly inside `downloads_dir` (preventing traversal).
    pub fn resolve_download_path(&self, rel_path: &str) -> DomainResult<PathBuf> {
        let rel = Path::new(rel_path);
        if rel.is_absolute() {
            return Err(DomainError::Validation(
                "archive relative path must not be absolute".to_owned(),
            ));
        }
        for comp in rel.components() {
            if !matches!(comp, std::path::Component::Normal(_)) {
                return Err(DomainError::Validation(
                    "archive relative path contains traversal components".to_owned(),
                ));
            }
        }
        Ok(self.downloads_dir.join(rel))
    }

    /// Packages verified staged pages and `ComicInfo.xml` into a `.cbz.tmp`, `fsync`s, and atomically renames.
    pub async fn write_cbz_atomic(
        &self,
        job_id: i64,
        target_rel_path: &str,
        comic_info: ComicInfo,
        mut pages: Vec<StagedPage>,
    ) -> DomainResult<u64> {
        if pages.is_empty() {
            return Err(DomainError::Validation(
                "cannot package an empty chapter into CBZ".to_owned(),
            ));
        }
        pages.sort_by_key(|p| p.index);

        let final_path = self.resolve_download_path(target_rel_path)?;
        let tmp_cbz = self.staging_dir.join(format!("job_{job_id}.cbz.tmp"));

        tokio::task::spawn_blocking(move || -> DomainResult<u64> {
            let result = (|| -> DomainResult<u64> {
                if let Some(parent) = final_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        DomainError::Storage(format!("failed to create CBZ parent dir: {e}"))
                    })?;
                }
                write_cbz_file_sync(&tmp_cbz, &comic_info, &pages)?;
                std::fs::rename(&tmp_cbz, &final_path)
                    .map_err(|e| DomainError::Storage(format!("atomic CBZ rename failed: {e}")))?;
                let meta = std::fs::metadata(&final_path)
                    .map_err(|e| DomainError::Storage(format!("CBZ stat failed: {e}")))?;
                Ok(meta.len())
            })();

            if result.is_err() {
                let _ = std::fs::remove_file(&tmp_cbz);
            }
            result
        })
        .await
        .map_err(|e| DomainError::Internal(format!("CBZ blocking task panicked: {e}")))?
    }

    /// Packages verified staged pages and `ComicInfo.xml` into a uniquely named ephemeral `.cbz.tmp`
    /// file inside `.staging/` for streaming export without keeping archive bytes in RAM.
    pub async fn write_ephemeral_export_cbz(
        &self,
        chapter_id: i64,
        comic_info: ComicInfo,
        mut pages: Vec<StagedPage>,
    ) -> DomainResult<(PathBuf, u64)> {
        if pages.is_empty() {
            return Err(DomainError::Validation(
                "cannot export an empty chapter into CBZ".to_owned(),
            ));
        }
        pages.sort_by_key(|p| p.index);

        let seq = NEXT_ATOMIC_TMP_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let tmp_cbz = self
            .staging_dir
            .join(format!("export_{chapter_id}_{seq}.cbz.tmp"));

        tokio::task::spawn_blocking(move || -> DomainResult<(PathBuf, u64)> {
            match write_cbz_file_sync(&tmp_cbz, &comic_info, &pages) {
                Ok(size) => Ok((tmp_cbz, size)),
                Err(err) => {
                    let _ = std::fs::remove_file(&tmp_cbz);
                    Err(err)
                }
            }
        })
        .await
        .map_err(|e| DomainError::Internal(format!("CBZ export task panicked: {e}")))?
    }

    pub async fn delete_download(&self, rel_path: &str) -> DomainResult<()> {
        let path = self.resolve_download_path(rel_path)?;
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(DomainError::Storage(format!("failed to delete CBZ: {e}"))),
        }
    }
}

fn write_cbz_file_sync(
    target_path: &Path,
    comic_info: &ComicInfo,
    pages: &[StagedPage],
) -> DomainResult<u64> {
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| DomainError::Storage(format!("failed to create CBZ parent dir: {e}")))?;
    }
    let tmp_file = File::create(target_path)
        .map_err(|e| DomainError::Storage(format!("failed to create temp CBZ file: {e}")))?;
    let mut zip = ZipWriter::new(tmp_file);

    // Images are already compressed; Stored avoids CPU burn and generation loss.
    let stored_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (pos, page) in pages.iter().enumerate() {
        let bytes = std::fs::read(&page.path).map_err(|e| {
            DomainError::Storage(format!("failed reading staged page {}: {e}", page.index))
        })?;
        let _ = detect_image_mime(&bytes)?;
        let entry_name = format!("{:04}.{}", pos + 1, page.extension);
        zip.start_file(entry_name, stored_opts)
            .map_err(|e| DomainError::Storage(format!("ZIP start_file error: {e}")))?;
        zip.write_all(&bytes)
            .map_err(|e| DomainError::Storage(format!("ZIP write error: {e}")))?;
    }

    let deflated_opts =
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let xml = comic_info.to_xml();
    zip.start_file("ComicInfo.xml", deflated_opts)
        .map_err(|e| DomainError::Storage(format!("ZIP ComicInfo error: {e}")))?;
    zip.write_all(xml.as_bytes())
        .map_err(|e| DomainError::Storage(format!("ZIP ComicInfo write error: {e}")))?;

    let underlying = zip
        .finish()
        .map_err(|e| DomainError::Storage(format!("ZIP finish error: {e}")))?;
    underlying
        .sync_all()
        .map_err(|e| DomainError::Storage(format!("CBZ fsync failed: {e}")))?;

    let meta = std::fs::metadata(target_path)
        .map_err(|e| DomainError::Storage(format!("CBZ stat failed: {e}")))?;
    Ok(meta.len())
}

/// Lists naturally-sorted image entry names inside any `.cbz` / `.zip` archive on disk.
///
/// `NotFound` and `CorruptMedia` mean the file itself is gone or broken. A disk or permission
/// problem is `Storage`, because library repair deletes broken files.
pub async fn list_cbz_page_entries(cbz_path: PathBuf) -> DomainResult<Vec<String>> {
    tokio::task::spawn_blocking(move || {
        let file = File::open(&cbz_path).map_err(|e| {
            let msg = format!("CBZ archive '{}' not accessible: {e}", cbz_path.display());
            if e.kind() == std::io::ErrorKind::NotFound {
                DomainError::NotFound(msg)
            } else {
                DomainError::Storage(msg)
            }
        })?;
        let mut archive = ZipArchive::new(file).map_err(|e| match e {
            // InvalidInput is a seek to a nonsense offset, which only a broken archive asks for.
            ZipError::Io(io)
                if io.raw_os_error().is_some() && io.kind() != std::io::ErrorKind::InvalidInput =>
            {
                DomainError::Storage(format!("CBZ read failed: {io}"))
            }
            e => DomainError::CorruptMedia(format!("invalid CBZ archive: {e}")),
        })?;
        Ok(sorted_image_entries(&mut archive))
    })
    .await
    .map_err(|e| DomainError::Internal(format!("CBZ list task failed: {e}")))?
}

/// Counts sorted image entries inside any `.cbz` / `.zip` archive on disk.
pub async fn count_cbz_pages(cbz_path: PathBuf) -> DomainResult<u32> {
    Ok(list_cbz_page_entries(cbz_path).await?.len() as u32)
}

/// Reads `ComicInfo.xml` from a `.cbz` archive if present.
pub async fn read_cbz_comic_info(cbz_path: PathBuf) -> DomainResult<Option<ComicInfo>> {
    tokio::task::spawn_blocking(move || {
        let file = File::open(&cbz_path)
            .map_err(|e| DomainError::NotFound(format!("CBZ not accessible: {e}")))?;
        let mut archive = ZipArchive::new(file)
            .map_err(|e| DomainError::CorruptMedia(format!("invalid CBZ archive: {e}")))?;

        for i in 0..archive.len() {
            if let Ok(entry) = archive.by_index(i) {
                let is_comic_info = entry.name().is_ok_and(|name| {
                    name.rsplit('/')
                        .next()
                        .is_some_and(|base| base.eq_ignore_ascii_case("ComicInfo.xml"))
                });
                if is_comic_info {
                    let mut buf = String::new();
                    entry
                        .take(512 * 1024)
                        .read_to_string(&mut buf)
                        .map_err(|e| {
                            DomainError::CorruptMedia(format!("ComicInfo UTF-8 error: {e}"))
                        })?;
                    return Ok(ComicInfo::parse_xml(&buf));
                }
            }
        }
        Ok(None)
    })
    .await
    .map_err(|e| DomainError::Internal(format!("CBZ ComicInfo task failed: {e}")))?
}

/// Extracts a single 0-indexed image page from a `.cbz` archive with natural entry ordering and size bounds.
pub async fn read_cbz_page(cbz_path: PathBuf, page_index: u32) -> DomainResult<MediaPayload> {
    tokio::task::spawn_blocking(move || {
        let file = File::open(&cbz_path).map_err(|e| {
            DomainError::NotFound(format!(
                "CBZ archive '{}' not accessible: {e}",
                cbz_path.display()
            ))
        })?;
        let mut archive = ZipArchive::new(file)
            .map_err(|e| DomainError::CorruptMedia(format!("invalid CBZ archive: {e}")))?;

        let entries = sorted_image_entries(&mut archive);
        let Some(target_name) = entries.get(page_index as usize) else {
            return Err(DomainError::NotFound(format!(
                "page index {page_index} out of bounds (total {})",
                entries.len()
            )));
        };

        extract_verified_zip_image(&mut archive, target_name)
    })
    .await
    .map_err(|e| DomainError::Internal(format!("CBZ page task failed: {e}")))?
}

/// Extracts a named image entry directly from a `.cbz` / `.epub` ZIP archive in `O(1)` lookup time.
pub async fn read_zip_image_entry(
    zip_path: PathBuf,
    entry_name: String,
) -> DomainResult<MediaPayload> {
    tokio::task::spawn_blocking(move || {
        let file = File::open(&zip_path).map_err(|e| {
            DomainError::NotFound(format!(
                "archive '{}' not accessible: {e}",
                zip_path.display()
            ))
        })?;
        let mut archive = ZipArchive::new(file)
            .map_err(|e| DomainError::CorruptMedia(format!("invalid ZIP archive: {e}")))?;
        extract_verified_zip_image(&mut archive, &entry_name)
    })
    .await
    .map_err(|e| DomainError::Internal(format!("ZIP image read task failed: {e}")))?
}

pub(crate) fn extract_verified_zip_image(
    archive: &mut ZipArchive<File>,
    entry_name: &str,
) -> DomainResult<MediaPayload> {
    let entry = archive
        .by_name(entry_name)
        .map_err(|e| DomainError::NotFound(format!("archive image entry missing: {e}")))?;

    if entry.size() > MAX_PAYLOAD_BYTES as u64 {
        return Err(DomainError::Validation(format!(
            "archive image entry exceeds maximum size ({MAX_PAYLOAD_BYTES} bytes)"
        )));
    }

    let mut buf = Vec::with_capacity(entry.size().min(4 * 1024 * 1024) as usize);
    entry
        .take((MAX_PAYLOAD_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| DomainError::CorruptMedia(format!("archive image read error: {e}")))?;

    if buf.len() > MAX_PAYLOAD_BYTES {
        return Err(DomainError::Validation(
            "archive image uncompressed size exceeded limit".to_owned(),
        ));
    }

    let mime = detect_image_mime(&buf)?;
    let etag = compute_etag(&buf);
    Ok(MediaPayload {
        bytes: Bytes::from(buf),
        content_type: mime.to_owned(),
        etag,
    })
}

fn sorted_image_entries(archive: &mut ZipArchive<File>) -> Vec<String> {
    let mut names = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            if entry.is_dir() {
                continue;
            }
            if let Ok(name) = entry.name()
                && is_valid_archive_image_name(&name)
            {
                names.push(name.into_owned());
            }
        }
    }
    names.sort_by(|a, b| natural_cmp(a, b));
    names
}

#[must_use]
pub fn is_valid_archive_image_name(name: &str) -> bool {
    if name.starts_with("__MACOSX/") || name.contains("/__MACOSX/") {
        return false;
    }
    let base = name.rsplit('/').next().unwrap_or(name);
    if base.starts_with('.') {
        return false;
    }
    let Some((_, ext)) = base.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "heic" | "bmp"
    )
}

/// Sanitizes an arbitrary title into a portable single path segment without traversal characters.
#[must_use]
pub fn sanitize_filename(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_matches('.');
    if trimmed.is_empty() {
        return "unnamed".to_owned();
    }
    // Filesystems cap names at 255 bytes; 200 leaves room for the id and extension.
    let mut end = trimmed.len().min(200);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_owned()
}

/// Human natural sort comparison (`"2.jpg" < "10.jpg"`).
#[must_use]
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();

    while let (Some(&ca), Some(&cb)) = (ia.peek(), ib.peek()) {
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let mut na = String::new();
            while let Some(&d) = ia.peek() {
                if d.is_ascii_digit() {
                    na.push(d);
                    ia.next();
                } else {
                    break;
                }
            }
            let mut nb = String::new();
            while let Some(&d) = ib.peek() {
                if d.is_ascii_digit() {
                    nb.push(d);
                    ib.next();
                } else {
                    break;
                }
            }
            let sa = na.trim_start_matches('0');
            let sb = nb.trim_start_matches('0');
            match sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb)) {
                Ordering::Equal => continue,
                non_eq => return non_eq,
            }
        }

        let la = ca.to_ascii_lowercase();
        let lb = cb.to_ascii_lowercase();
        match la.cmp(&lb) {
            Ordering::Equal => {
                ia.next();
                ib.next();
            }
            non_eq => return non_eq,
        }
    }

    ia.count().cmp(&ib.count()).then_with(|| a.cmp(b))
}

/// Crash-atomically writes `bytes` to `target` via a uniquely suffixed sibling staging file,
/// flushing contents (`sync_all`) before renaming into place and removing staging files on error.
pub async fn write_bytes_atomic(target: &Path, bytes: &[u8]) -> DomainResult<()> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| DomainError::Storage(format!("failed creating parent dir: {e}")))?;
    }
    let seq = NEXT_ATOMIC_TMP_ID.fetch_add(1, AtomicOrdering::Relaxed);
    let file_name = target
        .file_name()
        .map_or_else(|| "file".into(), |n| n.to_string_lossy());
    let tmp_path = target.with_file_name(format!("{file_name}.tmp.{seq}"));

    let write_res = async {
        let mut file = tokio::fs::File::create(&tmp_path).await?;
        file.write_all(bytes).await?;
        file.sync_all().await
    }
    .await;

    if let Err(e) = write_res {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(DomainError::Storage(format!(
            "failed writing staging file '{}': {e}",
            tmp_path.display()
        )));
    }
    if let Err(e) = tokio::fs::rename(&tmp_path, target).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(DomainError::Storage(format!(
            "failed atomic rename to '{}': {e}",
            target.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_sorts_numeric_runs_properly() {
        let mut items = vec!["10.jpg", "2.jpg", "1.jpg", "01_extra.jpg", "20.jpg"];
        items.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            items,
            vec!["1.jpg", "01_extra.jpg", "2.jpg", "10.jpg", "20.jpg"]
        );
    }

    #[test]
    fn sanitize_prevents_traversal_dotfiles_and_empty_segments() {
        let escaped = sanitize_filename("../../etc/passwd");
        assert_eq!(escaped, "_.._etc_passwd");
        assert!(!escaped.starts_with('.'));
        assert!(!escaped.contains('/'));
        assert_eq!(sanitize_filename("..."), "unnamed");

        for long in ["A".repeat(300), "\u{6f2b}".repeat(300)] {
            let one = ArchiveManager::build_relative_cbz_path("s", &long, &long, 1);
            let two = ArchiveManager::build_relative_cbz_path("s", &long, &long, 2);
            assert_ne!(one, two, "long titles must keep the chapter id");
            assert!(one.split('/').all(|part| part.len() <= 255));
        }
        assert_eq!(sanitize_filename("One: Piece?"), "One_ Piece_");
    }

    #[tokio::test]
    async fn atomic_cbz_roundtrip_writes_and_reads_pages_and_comicinfo() {
        let tmp = tempfile::tempdir();
        assert!(tmp.is_ok());
        let Ok(dir) = tmp else {
            panic!("test setup failed: dir")
        };

        let mgr_res = ArchiveManager::new(dir.path().join("downloads")).await;
        assert!(mgr_res.is_ok());
        let Ok(mgr) = mgr_res else {
            panic!("test setup failed: mgr")
        };

        let p1 = mgr.staging_dir().join("p1.png");
        let p2 = mgr.staging_dir().join("p2.jpg");
        let png_bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
        let jpg_bytes = [0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F'];
        assert!(tokio::fs::write(&p1, png_bytes).await.is_ok());
        assert!(tokio::fs::write(&p2, jpg_bytes).await.is_ok());

        let rel = ArchiveManager::build_relative_cbz_path("local", "Demo Manga", "Chapter 1", 7);
        let info = ComicInfo {
            title: Some("Chapter 1".to_owned()),
            series: Some("Demo Manga".to_owned()),
            page_count: Some(2),
            ..ComicInfo::default()
        };

        let size = mgr
            .write_cbz_atomic(
                99,
                &rel,
                info.clone(),
                vec![
                    StagedPage {
                        index: 1,
                        extension: "jpg".to_owned(),
                        path: p2,
                    },
                    StagedPage {
                        index: 0,
                        extension: "png".to_owned(),
                        path: p1,
                    },
                ],
            )
            .await;
        assert!(size.is_ok());

        let cbz_path_res = mgr.resolve_download_path(&rel);
        assert!(cbz_path_res.is_ok());
        let Ok(cbz_path) = cbz_path_res else {
            panic!("test setup failed: cbz_path")
        };

        assert_eq!(count_cbz_pages(cbz_path.clone()).await.ok(), Some(2));
        assert_eq!(
            read_cbz_comic_info(cbz_path.clone()).await.ok().flatten(),
            Some(info)
        );

        let page0 = read_cbz_page(cbz_path.clone(), 0).await;
        assert!(page0.is_ok());
        if let Ok(payload) = page0 {
            assert_eq!(payload.content_type, "image/png");
            assert_eq!(payload.bytes.as_ref(), &png_bytes);
        }

        // Idempotent deletion: succeeds when present and when already removed.
        assert!(mgr.delete_download(&rel).await.is_ok());
        assert!(mgr.delete_download(&rel).await.is_ok());

        // Failed CBZ packaging (corrupt/non-image page) must clean up `.staging/job_<id>.cbz.tmp`.
        let bad_page = mgr.staging_dir().join("bad.html");
        assert!(
            tokio::fs::write(&bad_page, b"<html>error</html>")
                .await
                .is_ok()
        );
        let failed = mgr
            .write_cbz_atomic(
                404,
                &rel,
                ComicInfo::default(),
                vec![StagedPage {
                    index: 0,
                    extension: "png".to_owned(),
                    path: bad_page,
                }],
            )
            .await;
        assert!(failed.is_err());
        assert!(!mgr.staging_dir().join("job_404.cbz.tmp").exists());
    }
}
