//! Pure-Rust, memory-bounded readers for local `.epub` (OPF + spine XHTML/SVG)
//! and image-embedded `.pdf` (`/Subtype /Image` JPEG & Flate streams) comic/manga files.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Instant, SystemTime};

use bytes::Bytes;
use flate2::read::ZlibDecoder;
use image::{DynamicImage, GrayImage, ImageFormat, RgbImage};
use quick_xml::Reader;
use quick_xml::escape::unescape;
use quick_xml::events::Event;
use zip::ZipArchive;

use tachirust_domain::{DomainError, DomainResult, MediaPayload};
use tachirust_net::{MAX_PAYLOAD_BYTES, compute_etag, detect_image_mime};

use crate::archive::{extract_verified_zip_image, is_valid_archive_image_name, natural_cmp};

const MAX_XML_ENTRY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PDF_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_RAW_PIXELS: u64 = 32_000_000;
const MAX_CACHED_PDF_INDEXES: usize = 32;

struct CachedPdfIndex {
    file_len: u64,
    modified: Option<SystemTime>,
    last_used: Instant,
    streams: Arc<[PdfImageStream]>,
}

static PDF_INDEX_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedPdfIndex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, Default)]
pub struct EbookMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub genres: Vec<String>,
}

// -----------------------------------------------------------------------------
// 1. EPUB 2 / EPUB 3 Fixed-Layout Comic & Manga Reader
// -----------------------------------------------------------------------------

pub async fn read_epub_metadata(epub_path: PathBuf) -> DomainResult<EbookMetadata> {
    tokio::task::spawn_blocking(move || {
        let mut archive = open_epub_zip(&epub_path)?;
        Ok(inspect_epub(&mut archive)?.0)
    })
    .await
    .map_err(|e| DomainError::Internal(format!("EPUB metadata task failed: {e}")))?
}

pub async fn list_epub_page_entries(epub_path: PathBuf) -> DomainResult<Vec<String>> {
    tokio::task::spawn_blocking(move || {
        let mut archive = open_epub_zip(&epub_path)?;
        let (_, pages) = inspect_epub(&mut archive)?;
        Ok(pages)
    })
    .await
    .map_err(|e| DomainError::Internal(format!("EPUB page list task failed: {e}")))?
}

pub async fn read_epub_page(epub_path: PathBuf, page_index: u32) -> DomainResult<MediaPayload> {
    tokio::task::spawn_blocking(move || {
        let mut archive = open_epub_zip(&epub_path)?;
        let (_, pages) = inspect_epub(&mut archive)?;
        let Some(entry_name) = pages.get(page_index as usize) else {
            return Err(DomainError::NotFound(format!(
                "EPUB page index {page_index} out of bounds (total {})",
                pages.len()
            )));
        };
        extract_verified_zip_image(&mut archive, entry_name)
    })
    .await
    .map_err(|e| DomainError::Internal(format!("EPUB page task failed: {e}")))?
}

fn open_epub_zip(path: &PathBuf) -> DomainResult<ZipArchive<File>> {
    let file = File::open(path).map_err(|e| {
        DomainError::NotFound(format!("EPUB '{}' not accessible: {e}", path.display()))
    })?;
    ZipArchive::new(file).map_err(|e| DomainError::CorruptMedia(format!("invalid EPUB ZIP: {e}")))
}

fn inspect_epub(archive: &mut ZipArchive<File>) -> DomainResult<(EbookMetadata, Vec<String>)> {
    let all_zip_names: HashSet<String> = (0..archive.len())
        .filter_map(|i| {
            let e = archive.by_index(i).ok()?;
            if e.is_dir() {
                None
            } else {
                e.name().ok().map(std::borrow::Cow::into_owned)
            }
        })
        .collect();

    let opf_path = read_zip_utf8(archive, "META-INF/container.xml")
        .and_then(|xml| parse_container_rootfile(&xml))
        .or_else(|| {
            all_zip_names
                .iter()
                .find(|n| n.to_ascii_lowercase().ends_with(".opf"))
                .cloned()
        });

    let mut metadata = EbookMetadata::default();
    let mut ordered_images = Vec::new();
    let mut seen_images = HashSet::new();

    if let Some(ref opf_entry) = opf_path
        && let Some(opf_xml) = read_zip_utf8(archive, opf_entry)
    {
        let opf_dir = parent_zip_dir(opf_entry);
        let parsed = parse_opf_document(&opf_xml, &opf_dir);
        metadata = parsed.metadata;

        // If OPF declares an explicit cover image item, place it first when not yet queued.
        if let Some(ref cov_id) = parsed.cover_item_id
            && let Some(item) = parsed.manifest.get(cov_id)
            && all_zip_names.contains(&item.zip_path)
            && is_valid_archive_image_name(&item.zip_path)
            && seen_images.insert(item.zip_path.clone())
        {
            ordered_images.push(item.zip_path.clone());
        }

        for idref in &parsed.spine_idrefs {
            let Some(item) = parsed.manifest.get(idref) else {
                continue;
            };
            if item.media_type.starts_with("image/") || is_valid_archive_image_name(&item.zip_path)
            {
                if all_zip_names.contains(&item.zip_path)
                    && seen_images.insert(item.zip_path.clone())
                {
                    ordered_images.push(item.zip_path.clone());
                }
            } else if let Some(xhtml) = read_zip_utf8(archive, &item.zip_path) {
                let xhtml_dir = parent_zip_dir(&item.zip_path);
                for img_rel in extract_xhtml_image_refs(&xhtml, &xhtml_dir) {
                    if all_zip_names.contains(&img_rel) && seen_images.insert(img_rel.clone()) {
                        ordered_images.push(img_rel);
                    }
                }
            }
        }
    }

    if ordered_images.is_empty() {
        let mut fallback: Vec<String> = all_zip_names
            .into_iter()
            .filter(|n| is_valid_archive_image_name(n))
            .collect();
        fallback.sort_by(|a, b| natural_cmp(a, b));
        ordered_images = fallback;
    }

    Ok((metadata, ordered_images))
}

fn read_zip_utf8(archive: &mut ZipArchive<File>, entry_name: &str) -> Option<String> {
    let entry = archive.by_name(entry_name).ok()?;
    if entry.size() > MAX_XML_ENTRY_BYTES {
        return None;
    }
    let mut s = String::new();
    entry
        .take(MAX_XML_ENTRY_BYTES)
        .read_to_string(&mut s)
        .ok()?;
    Some(s)
}

fn parse_container_rootfile(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    reader.config_mut().check_end_names = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e) | Event::Empty(ref e)) => {
                if local_tag_name(e.name().as_ref()).eq_ignore_ascii_case("rootfile") {
                    for attr in e.attributes().flatten() {
                        if local_tag_name(attr.key.as_ref()).eq_ignore_ascii_case("full-path")
                            && let Ok(val) = unescape(&attr.value)
                        {
                            return Some(val.into_owned());
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    None
}

struct ManifestItem {
    zip_path: String,
    media_type: String,
}

#[derive(Default)]
struct ParsedOpf {
    metadata: EbookMetadata,
    manifest: HashMap<String, ManifestItem>,
    spine_idrefs: Vec<String>,
    cover_item_id: Option<String>,
}

fn parse_opf_document(xml: &str, opf_dir: &str) -> ParsedOpf {
    let mut out = ParsedOpf::default();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    reader.config_mut().check_end_names = false;

    let mut current_meta_tag: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                let tag = local_tag_name(e.name().as_ref()).to_ascii_lowercase();
                match tag.as_str() {
                    "title" | "creator" | "description" | "subject" => {
                        current_meta_tag = Some(tag);
                    }
                    "meta" => handle_opf_meta_attrs(e, &mut out),
                    "item" => handle_opf_manifest_item(e, opf_dir, &mut out),
                    "itemref" => handle_opf_spine_itemref(e, &mut out),
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let tag = local_tag_name(e.name().as_ref()).to_ascii_lowercase();
                match tag.as_str() {
                    "meta" => handle_opf_meta_attrs(e, &mut out),
                    "item" => handle_opf_manifest_item(e, opf_dir, &mut out),
                    "itemref" => handle_opf_spine_itemref(e, &mut out),
                    _ => {}
                }
            }
            Ok(Event::Text(ref t)) => {
                if let Some(ref tag) = current_meta_tag
                    && let Ok(raw) = unescape(t.as_ref())
                {
                    let val = raw.trim();
                    if !val.is_empty() {
                        match tag.as_str() {
                            "title" if out.metadata.title.is_none() => {
                                out.metadata.title = Some(val.to_owned());
                            }
                            "creator" if out.metadata.author.is_none() => {
                                out.metadata.author = Some(val.to_owned());
                            }
                            "description" if out.metadata.description.is_none() => {
                                out.metadata.description = Some(val.to_owned());
                            }
                            "subject" => out.metadata.genres.push(val.to_owned()),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(_)) => {
                current_meta_tag = None;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    out
}

fn handle_opf_meta_attrs(e: &quick_xml::events::BytesStart<'_>, out: &mut ParsedOpf) {
    let mut name_is_cover = false;
    let mut content_val = None;
    for attr in e.attributes().flatten() {
        let k = local_tag_name(attr.key.as_ref());
        let Ok(v) = unescape(&attr.value) else {
            continue;
        };
        if k.eq_ignore_ascii_case("name") && v.eq_ignore_ascii_case("cover") {
            name_is_cover = true;
        } else if k.eq_ignore_ascii_case("content") {
            content_val = Some(v.into_owned());
        }
    }
    if name_is_cover && out.cover_item_id.is_none() {
        out.cover_item_id = content_val;
    }
}

fn handle_opf_manifest_item(
    e: &quick_xml::events::BytesStart<'_>,
    opf_dir: &str,
    out: &mut ParsedOpf,
) {
    let mut id = None;
    let mut href = None;
    let mut media_type = String::new();
    let mut is_cover_prop = false;

    for attr in e.attributes().flatten() {
        let k = local_tag_name(attr.key.as_ref());
        let Ok(v) = unescape(&attr.value) else {
            continue;
        };
        if k.eq_ignore_ascii_case("id") {
            id = Some(v.into_owned());
        } else if k.eq_ignore_ascii_case("href") {
            href = Some(v.into_owned());
        } else if k.eq_ignore_ascii_case("media-type") {
            media_type = v.to_ascii_lowercase();
        } else if k.eq_ignore_ascii_case("properties")
            && v.split_whitespace().any(|p| p == "cover-image")
        {
            is_cover_prop = true;
        }
    }

    if let (Some(item_id), Some(raw_href)) = (id, href)
        && let Some(zip_path) = resolve_zip_rel(opf_dir, &raw_href)
    {
        if is_cover_prop {
            out.cover_item_id = Some(item_id.clone());
        }
        out.manifest.insert(
            item_id,
            ManifestItem {
                zip_path,
                media_type,
            },
        );
    }
}

fn handle_opf_spine_itemref(e: &quick_xml::events::BytesStart<'_>, out: &mut ParsedOpf) {
    for attr in e.attributes().flatten() {
        if local_tag_name(attr.key.as_ref()).eq_ignore_ascii_case("idref")
            && let Ok(v) = unescape(&attr.value)
        {
            out.spine_idrefs.push(v.into_owned());
        }
    }
}

fn extract_xhtml_image_refs(xhtml: &str, base_dir: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut reader = Reader::from_str(xhtml);
    reader.config_mut().check_end_names = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e) | Event::Empty(ref e)) => {
                let qn = e.name();
                let tag = local_tag_name(qn.as_ref());
                if tag.eq_ignore_ascii_case("img") || tag.eq_ignore_ascii_case("image") {
                    for attr in e.attributes().flatten() {
                        let k = local_tag_name(attr.key.as_ref());
                        if (k.eq_ignore_ascii_case("src") || k.eq_ignore_ascii_case("href"))
                            && let Ok(v) = unescape(&attr.value)
                            && let Some(resolved) = resolve_zip_rel(base_dir, &v)
                        {
                            refs.push(resolved);
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    refs
}

fn local_tag_name(raw: &str) -> &str {
    raw.rsplit(':').next().unwrap_or(raw)
}

fn parent_zip_dir(entry_path: &str) -> String {
    match entry_path.rfind('/') {
        Some(idx) => entry_path[..idx].to_owned(),
        None => String::new(),
    }
}

fn resolve_zip_rel(base_dir: &str, href: &str) -> Option<String> {
    let clean = href.split(['#', '?']).next().unwrap_or(href).trim();
    if clean.is_empty() {
        return None;
    }
    let decoded = percent_decode_path(clean);
    let combined = if base_dir.is_empty() || decoded.starts_with('/') {
        decoded.trim_start_matches('/').to_owned()
    } else {
        format!("{base_dir}/{decoded}")
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop()?;
        } else {
            stack.push(seg);
        }
    }
    (!stack.is_empty()).then(|| stack.join("/"))
}

fn percent_decode_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex_str, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// -----------------------------------------------------------------------------
// 2. Pure-Rust Image-Embedded PDF Comic / Manga Reader
// -----------------------------------------------------------------------------

pub async fn count_pdf_pages(pdf_path: PathBuf) -> DomainResult<u32> {
    tokio::task::spawn_blocking(move || {
        let (_, streams) = open_and_index_pdf(&pdf_path)?;
        Ok(streams.len() as u32)
    })
    .await
    .map_err(|e| DomainError::Internal(format!("PDF page count task failed: {e}")))?
}

pub async fn read_pdf_page(pdf_path: PathBuf, page_index: u32) -> DomainResult<MediaPayload> {
    tokio::task::spawn_blocking(move || {
        let (mut file, streams) = open_and_index_pdf(&pdf_path)?;
        let Some(spec) = streams.get(page_index as usize) else {
            return Err(DomainError::NotFound(format!(
                "PDF page index {page_index} out of bounds (total {})",
                streams.len()
            )));
        };
        let raw_stream = read_pdf_stream_range(&mut file, spec)?;
        decode_pdf_image_bytes(raw_stream, spec)
    })
    .await
    .map_err(|e| DomainError::Internal(format!("PDF page read task failed: {e}")))?
}

#[derive(Debug, Clone)]
struct PdfImageStream {
    obj_num: u32,
    data_start: usize,
    data_end: usize,
    filter: PdfStreamFilter,
    width: u32,
    height: u32,
    channels: u8,
    predictor: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PdfStreamFilter {
    DctOrRaw,
    FlateThenDct,
    FlatePixels,
}

/// Opens `path`, validates its size cap, and returns an open handle plus its `(len, mtime)`-validated
/// stream-offset table so subsequent page reads seek directly to the target stream instead of re-reading the file.
fn open_and_index_pdf(path: &Path) -> DomainResult<(File, Arc<[PdfImageStream]>)> {
    let mut file = File::open(path).map_err(|e| {
        DomainError::NotFound(format!("PDF '{}' not accessible: {e}", path.display()))
    })?;
    let meta = file
        .metadata()
        .map_err(|e| DomainError::Storage(format!("PDF metadata error: {e}")))?;
    let file_len = meta.len();
    if file_len > MAX_PDF_FILE_BYTES {
        return Err(DomainError::Validation(
            "PDF exceeds 128 MiB memory safety bound".to_owned(),
        ));
    }
    let modified = meta.modified().ok();

    if let Ok(mut cache) = PDF_INDEX_CACHE.lock()
        && let Some(entry) = cache.get_mut(path)
        && entry.file_len == file_len
        && entry.modified == modified
    {
        entry.last_used = Instant::now();
        return Ok((file, Arc::clone(&entry.streams)));
    }

    let mut buf = Vec::with_capacity(file_len as usize);
    (&mut file)
        .take(MAX_PDF_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| DomainError::Storage(format!("PDF read error: {e}")))?;
    if !buf.starts_with(b"%PDF-") {
        return Err(DomainError::CorruptMedia("missing %PDF- header".to_owned()));
    }

    let streams: Arc<[PdfImageStream]> = Arc::from(locate_pdf_image_streams(&buf)?);
    if let Ok(mut cache) = PDF_INDEX_CACHE.lock() {
        if cache.len() >= MAX_CACHED_PDF_INDEXES
            && !cache.contains_key(path)
            && let Some(oldest_key) = cache
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest_key);
        }
        cache.insert(
            path.to_path_buf(),
            CachedPdfIndex {
                file_len,
                modified,
                last_used: Instant::now(),
                streams: Arc::clone(&streams),
            },
        );
    }

    Ok((file, streams))
}

fn read_pdf_stream_range(file: &mut File, spec: &PdfImageStream) -> DomainResult<Vec<u8>> {
    let stream_len = spec
        .data_end
        .checked_sub(spec.data_start)
        .ok_or_else(|| DomainError::CorruptMedia("PDF stream slice out of bounds".to_owned()))?;
    if stream_len > MAX_PAYLOAD_BYTES {
        return Err(DomainError::Validation(
            "PDF image stream exceeds payload limit".to_owned(),
        ));
    }
    file.seek(SeekFrom::Start(spec.data_start as u64))
        .map_err(|e| DomainError::Storage(format!("PDF stream seek error: {e}")))?;
    let mut raw = vec![0_u8; stream_len];
    file.read_exact(&mut raw)
        .map_err(|e| DomainError::CorruptMedia(format!("PDF stream read error: {e}")))?;
    Ok(raw)
}

fn locate_pdf_image_streams(pdf: &[u8]) -> DomainResult<Vec<PdfImageStream>> {
    let mut images_by_obj: HashMap<u32, PdfImageStream> = HashMap::new();
    let mut page_xobj_order: Vec<(u32, Vec<u32>)> = Vec::new();
    let mut page_tree: HashMap<u32, Vec<u32>> = HashMap::new();

    let mut pos = 0;
    while pos < pdf.len() {
        let Some((obj_num, body_start)) = find_next_indirect_obj(pdf, pos) else {
            break;
        };
        let Some(dict_end) = find_balanced_dict_end(pdf, body_start) else {
            pos = body_start + 1;
            continue;
        };
        let dict_bytes = &pdf[body_start..dict_end + 2];
        let dict_str = String::from_utf8_lossy(dict_bytes);

        if contains_pdf_name(&dict_str, "/Subtype", "/Image") {
            let after_dict = dict_end + 2;
            if let Some(stream_kw) = find_subslice_bounded(pdf, after_dict, 64, b"stream") {
                let mut data_start = stream_kw + 6;
                if pdf.get(data_start) == Some(&b'\r') {
                    data_start += 1;
                }
                if pdf.get(data_start) == Some(&b'\n') {
                    data_start += 1;
                }

                let explicit_len = parse_pdf_int_field(&dict_str, "/Length");
                let data_end = explicit_len
                    .and_then(|l| usize::try_from(l).ok())
                    .map(|l| data_start.saturating_add(l))
                    .filter(|&end| {
                        end <= pdf.len() && pdf[end..].starts_with(b"endstream")
                            || end + 2 <= pdf.len()
                                && (pdf[end..].starts_with(b"\nendstream")
                                    || pdf[end..].starts_with(b"\r\nendstream"))
                    })
                    .or_else(|| find_subslice(pdf, data_start, b"endstream"))
                    .unwrap_or(data_start);

                let mut trimmed_end = data_end.min(pdf.len());
                if explicit_len.is_none() && trimmed_end > data_start {
                    if pdf.get(trimmed_end - 1) == Some(&b'\n') {
                        trimmed_end -= 1;
                    }
                    if trimmed_end > data_start && pdf.get(trimmed_end - 1) == Some(&b'\r') {
                        trimmed_end -= 1;
                    }
                }

                if trimmed_end > data_start {
                    let width = parse_pdf_int_field(&dict_str, "/Width")
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(0);
                    let height = parse_pdf_int_field(&dict_str, "/Height")
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(0);
                    let predictor = parse_pdf_int_field(&dict_str, "/Predictor")
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(1);
                    let channels = if dict_str.contains("/DeviceGray") {
                        1
                    } else {
                        3
                    };
                    let has_flate = dict_str.contains("/FlateDecode");
                    let has_dct =
                        dict_str.contains("/DCTDecode") || dict_str.contains("/JPXDecode");
                    let filter = match (has_flate, has_dct) {
                        (true, true) => PdfStreamFilter::FlateThenDct,
                        (true, false) => PdfStreamFilter::FlatePixels,
                        _ => PdfStreamFilter::DctOrRaw,
                    };

                    images_by_obj.insert(
                        obj_num,
                        PdfImageStream {
                            obj_num,
                            data_start,
                            data_end: trimmed_end,
                            filter,
                            width,
                            height,
                            channels,
                            predictor,
                        },
                    );
                    pos = trimmed_end;
                    continue;
                }
            }
        } else if contains_pdf_name(&dict_str, "/Type", "/Page") {
            let refs = extract_indirect_refs(&dict_str);
            if !refs.is_empty() {
                page_xobj_order.push((obj_num, refs));
            }
        } else if contains_pdf_name(&dict_str, "/Type", "/Pages")
            && let Some((_, after_kids)) = dict_str.split_once("/Kids")
        {
            let kids = after_kids.split(']').next().unwrap_or_default();
            page_tree.insert(obj_num, extract_indirect_refs(kids));
        }

        pos = dict_end + 2;
    }

    let mut ordered = Vec::with_capacity(images_by_obj.len());
    let mut used = HashSet::new();

    // Pages the tree does not reach come last, by object number.
    let reading_order = pdf_reading_order(&page_tree);
    page_xobj_order.sort_by_key(|(num, _)| {
        let position = reading_order.get(num).copied().unwrap_or(usize::MAX);
        (position, *num)
    });
    for (_, refs) in page_xobj_order {
        for r in refs {
            if let Some(img) = images_by_obj.get(&r)
                && used.insert(r)
            {
                ordered.push(img.clone());
            }
        }
    }

    if ordered.is_empty() {
        let mut remaining: Vec<PdfImageStream> = images_by_obj.into_values().collect();
        remaining.sort_by_key(|s| s.obj_num);
        ordered = remaining;
    }

    Ok(ordered)
}

/// Position of every object in the page tree. Object numbers say nothing about page order.
fn pdf_reading_order(page_tree: &HashMap<u32, Vec<u32>>) -> HashMap<u32, usize> {
    let children: HashSet<u32> = page_tree.values().flatten().copied().collect();
    let mut stack: Vec<u32> = page_tree
        .keys()
        .copied()
        .filter(|node| !children.contains(node))
        .collect();
    stack.sort_unstable_by(|a, b| b.cmp(a));

    let mut order = HashMap::new();
    while let Some(node) = stack.pop() {
        // A broken file can list a node twice or form a loop.
        if order.contains_key(&node) {
            continue;
        }
        order.insert(node, order.len());
        if let Some(kids) = page_tree.get(&node) {
            stack.extend(kids.iter().rev());
        }
    }
    order
}

fn decode_pdf_image_bytes(raw: Vec<u8>, spec: &PdfImageStream) -> DomainResult<MediaPayload> {
    match spec.filter {
        PdfStreamFilter::DctOrRaw => {
            let mime = detect_image_mime(&raw)?;
            let etag = compute_etag(&raw);
            Ok(MediaPayload {
                bytes: Bytes::from(raw),
                content_type: mime.to_owned(),
                etag,
            })
        }
        PdfStreamFilter::FlateThenDct => {
            let inflated = zlib_decompress_bounded(&raw, MAX_PAYLOAD_BYTES)?;
            let mime = detect_image_mime(&inflated)?;
            let etag = compute_etag(&inflated);
            Ok(MediaPayload {
                bytes: Bytes::from(inflated),
                content_type: mime.to_owned(),
                etag,
            })
        }
        PdfStreamFilter::FlatePixels => {
            let inflated = zlib_decompress_bounded(&raw, MAX_PAYLOAD_BYTES)?;
            // Some writers compress a ready-made PNG/JPEG inside FlateDecode directly.
            if let Ok(mime) = detect_image_mime(&inflated) {
                let etag = compute_etag(&inflated);
                return Ok(MediaPayload {
                    bytes: Bytes::from(inflated),
                    content_type: mime.to_owned(),
                    etag,
                });
            }

            if spec.width == 0
                || spec.height == 0
                || u64::from(spec.width).saturating_mul(u64::from(spec.height)) > MAX_RAW_PIXELS
            {
                return Err(DomainError::CorruptMedia(
                    "invalid or oversized PDF raw image dimensions".to_owned(),
                ));
            }

            let row_bytes = (spec.width as usize).saturating_mul(spec.channels as usize);
            let pixels = if spec.predictor >= 10 {
                unfilter_png_predictor(&inflated, row_bytes, spec.channels as usize)?
            } else {
                inflated
            };

            let expected = row_bytes.saturating_mul(spec.height as usize);
            if pixels.len() < expected {
                return Err(DomainError::CorruptMedia(
                    "PDF raw pixel buffer shorter than declared dimensions".to_owned(),
                ));
            }
            let trimmed = pixels[..expected].to_vec();

            let dyn_img = if spec.channels == 1 {
                GrayImage::from_raw(spec.width, spec.height, trimmed)
                    .map(DynamicImage::ImageLuma8)
                    .ok_or_else(|| {
                        DomainError::CorruptMedia("failed constructing GrayImage".to_owned())
                    })?
            } else {
                RgbImage::from_raw(spec.width, spec.height, trimmed)
                    .map(DynamicImage::ImageRgb8)
                    .ok_or_else(|| {
                        DomainError::CorruptMedia("failed constructing RgbImage".to_owned())
                    })?
            };

            let mut png_out = Cursor::new(Vec::new());
            dyn_img
                .write_to(&mut png_out, ImageFormat::Png)
                .map_err(|e| DomainError::CorruptMedia(format!("PDF PNG encode failed: {e}")))?;
            let bytes = png_out.into_inner();
            let etag = compute_etag(&bytes);
            Ok(MediaPayload {
                bytes: Bytes::from(bytes),
                content_type: "image/png".to_owned(),
                etag,
            })
        }
    }
}

fn zlib_decompress_bounded(compressed: &[u8], max_out: usize) -> DomainResult<Vec<u8>> {
    let decoder = ZlibDecoder::new(compressed);
    let mut out = Vec::new();
    decoder
        .take((max_out + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| DomainError::CorruptMedia(format!("PDF FlateDecode error: {e}")))?;
    if out.len() > max_out {
        return Err(DomainError::Validation(
            "PDF FlateDecode output exceeded safety cap".to_owned(),
        ));
    }
    Ok(out)
}

fn unfilter_png_predictor(data: &[u8], row_bytes: usize, bpp: usize) -> DomainResult<Vec<u8>> {
    let stride = row_bytes + 1;
    if stride <= 1 || !data.len().is_multiple_of(stride) {
        return Err(DomainError::CorruptMedia(
            "malformed PDF PNG predictor row stride".to_owned(),
        ));
    }
    let rows = data.len() / stride;
    let mut out = vec![0_u8; rows * row_bytes];

    for r in 0..rows {
        let filter_type = data[r * stride];
        let src = &data[r * stride + 1..(r + 1) * stride];
        let (prev_part, cur_part) = out.split_at_mut(r * row_bytes);
        let dst = &mut cur_part[..row_bytes];
        let prev = if r > 0 {
            Some(&prev_part[(r - 1) * row_bytes..r * row_bytes])
        } else {
            None
        };

        for i in 0..row_bytes {
            let left = if i >= bpp { dst[i - bpp] } else { 0 };
            let up = prev.map_or(0, |p| p[i]);
            let up_left = if i >= bpp {
                prev.map_or(0, |p| p[i - bpp])
            } else {
                0
            };
            dst[i] = match filter_type {
                0 => src[i],
                1 => src[i].wrapping_add(left),
                2 => src[i].wrapping_add(up),
                3 => src[i].wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                4 => src[i].wrapping_add(paeth(left, up, up_left)),
                _ => {
                    return Err(DomainError::CorruptMedia(
                        "unknown PNG predictor".to_owned(),
                    ));
                }
            };
        }
    }
    Ok(out)
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i32::from(a) + i32::from(b) - i32::from(c);
    let pa = (p - i32::from(a)).abs();
    let pb = (p - i32::from(b)).abs();
    let pc = (p - i32::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn find_next_indirect_obj(pdf: &[u8], mut i: usize) -> Option<(u32, usize)> {
    while i + 8 < pdf.len() {
        if pdf[i].is_ascii_digit() && (i == 0 || pdf[i - 1].is_ascii_whitespace()) {
            let num_start = i;
            while i < pdf.len() && pdf[i].is_ascii_digit() {
                i += 1;
            }
            let num_str = std::str::from_utf8(&pdf[num_start..i]).ok()?;
            let mut j = i;
            while j < pdf.len() && matches!(pdf[j], b' ' | b'\t') {
                j += 1;
            }
            let gen_start = j;
            while j < pdf.len() && pdf[j].is_ascii_digit() {
                j += 1;
            }
            if j > gen_start {
                while j < pdf.len() && matches!(pdf[j], b' ' | b'\t') {
                    j += 1;
                }
                if pdf[j..].starts_with(b"obj")
                    && pdf
                        .get(j + 3)
                        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'<')
                    && let Ok(obj_num) = num_str.parse::<u32>()
                    && let Some(dict_open) = find_subslice_bounded(pdf, j + 3, 64, b"<<")
                {
                    return Some((obj_num, dict_open));
                }
            }
        }
        i += 1;
    }
    None
}

/// Finds the byte index of the outer closing `>>` matching `<<` at `dict_open`, handling nested dictionaries.
fn find_balanced_dict_end(pdf: &[u8], dict_open: usize) -> Option<usize> {
    if pdf.get(dict_open..dict_open + 2) != Some(b"<<") {
        return None;
    }
    let mut depth = 0_u32;
    let mut paren_depth = 0_u32;
    let mut i = dict_open;
    while i < pdf.len() {
        let b = pdf[i];
        if paren_depth > 0 {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'(' {
                paren_depth += 1;
            } else if b == b')' {
                paren_depth -= 1;
            }
            i += 1;
            continue;
        }
        if b == b'(' {
            paren_depth = 1;
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < pdf.len() && !matches!(pdf[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        if i + 1 < pdf.len() && &pdf[i..i + 2] == b"<<" {
            depth += 1;
            i += 2;
            continue;
        }
        if i + 1 < pdf.len() && &pdf[i..i + 2] == b">>" {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    None
}

fn find_subslice(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|rel| from + rel)
}

fn find_subslice_bounded(
    haystack: &[u8],
    from: usize,
    max_scan: usize,
    needle: &[u8],
) -> Option<usize> {
    let end = from.saturating_add(max_scan).min(haystack.len());
    haystack
        .get(from..end)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|rel| from + rel)
}

fn contains_pdf_name(dict: &str, key: &str, val: &str) -> bool {
    let Some((_, after_key)) = dict.split_once(key) else {
        return false;
    };
    let trimmed = after_key.trim_start();
    trimmed.starts_with(val)
        && trimmed[val.len()..]
            .chars()
            .next()
            .is_none_or(|c| c.is_ascii_whitespace() || matches!(c, '/' | '>' | '[' | '<'))
}

fn parse_pdf_int_field(dict: &str, key: &str) -> Option<i64> {
    let (_, after) = dict.split_once(key)?;
    let trimmed = after.trim_start();
    let num_tok: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if num_tok.is_empty() {
        return None;
    }
    // Ignore indirect length references like `12 0 R` so we fall back to `endstream` search.
    let rest = trimmed[num_tok.len()..].trim_start();
    if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        let after_gen: &str = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if after_gen.trim_start().starts_with('R') {
            return None;
        }
    }
    num_tok.parse::<i64>().ok()
}

fn extract_indirect_refs(dict: &str) -> Vec<u32> {
    let tokens: Vec<&str> = dict
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, '[' | ']' | '<' | '>' | '/'))
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = Vec::new();
    for w in tokens.windows(3) {
        if w[2] == "R"
            && w[1].chars().all(|c| c.is_ascii_digit())
            && let Ok(obj_id) = w[0].parse::<u32>()
        {
            out.push(obj_id);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    #[tokio::test]
    async fn epub_reader_parses_opf_metadata_and_spine_xhtml_page_order() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("test setup failed: dir")
        };
        let epub_path = dir.path().join("rust_manga.epub");

        let png1 = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 10, 20];
        let png2 = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 30, 40];

        if let Ok(f) = File::create(&epub_path) {
            let mut zw = ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            let _ = zw.start_file("META-INF/container.xml", opts);
            let _ = zw.write_all(
                br#"<?xml version="1.0"?>
                <container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
                  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
                </container>"#,
            );
            let _ = zw.start_file("OEBPS/content.opf", opts);
            let _ = zw.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
                <package xmlns="http://www.idpf.org/2007/opf" version="3.0">
                  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
                    <dc:title>EPUB Manga Vol 1</dc:title>
                    <dc:creator>Ferris Sensei</dc:creator>
                    <dc:subject>Sci-Fi</dc:subject>
                  </metadata>
                  <manifest>
                    <item id="p1" href="text/p1.xhtml" media-type="application/xhtml+xml"/>
                    <item id="p2" href="text/p2.xhtml" media-type="application/xhtml+xml"/>
                    <item id="i_second" href="img/z_first_in_spine.png" media-type="image/png"/>
                    <item id="i_first" href="img/a_second_in_spine.png" media-type="image/png"/>
                  </manifest>
                  <spine>
                    <itemref idref="p1"/>
                    <itemref idref="p2"/>
                  </spine>
                </package>"#,
            );
            let _ = zw.start_file("OEBPS/text/p1.xhtml", opts);
            let _ = zw.write_all(
                br#"<html><body><img src="../img/z_first_in_spine.png"/></body></html>"#,
            );
            let _ = zw.start_file("OEBPS/text/p2.xhtml", opts);
            let _ =
                zw.write_all(br#"<html><body><svg><image xlink:href="../img/a_second_in_spine.png"/></svg></body></html>"#);
            let _ = zw.start_file("OEBPS/img/z_first_in_spine.png", opts);
            let _ = zw.write_all(&png1);
            let _ = zw.start_file("OEBPS/img/a_second_in_spine.png", opts);
            let _ = zw.write_all(&png2);
            let _ = zw.finish();
        }

        let meta = read_epub_metadata(epub_path.clone()).await;
        assert!(meta.is_ok());
        if let Ok(m) = meta {
            assert_eq!(m.title.as_deref(), Some("EPUB Manga Vol 1"));
            assert_eq!(m.author.as_deref(), Some("Ferris Sensei"));
            assert_eq!(m.genres, vec!["Sci-Fi"]);
        }

        let entries = list_epub_page_entries(epub_path.clone()).await.ok();
        assert_eq!(
            entries.as_deref(),
            Some(
                [
                    "OEBPS/img/z_first_in_spine.png".to_owned(),
                    "OEBPS/img/a_second_in_spine.png".to_owned(),
                ]
                .as_slice()
            )
        );
        // Spine order MUST win over alphabetical filename order!
        let p0 = read_epub_page(epub_path.clone(), 0).await;
        assert_eq!(p0.map(|p| p.bytes.to_vec()).ok(), Some(png1.to_vec()));
        let p1 = crate::archive::read_zip_image_entry(
            epub_path,
            "OEBPS/img/a_second_in_spine.png".to_owned(),
        )
        .await;
        assert_eq!(p1.map(|p| p.bytes.to_vec()).ok(), Some(png2.to_vec()));
    }

    #[test]
    fn pdf_pages_follow_the_page_tree_not_the_object_numbers() {
        // Tree: 1 -> [9, 2], 2 -> [8, 3]. Reading order is 9, 8, 3; page 4 is not in the tree.
        let mut pdf = b"%PDF-1.4\n\
            1 0 obj << /Type /Pages /Kids [9 0 R 2 0 R] /Count 3 >> endobj\n\
            2 0 obj << /Type /Pages /Parent 1 0 R /Kids [ 8 0 R 3 0 R ] /Count 2 >> endobj\n"
            .to_vec();
        for (page, image) in [(3, 13), (4, 14), (8, 18), (9, 19)] {
            pdf.extend_from_slice(
                format!(
                    "{page} 0 obj << /Type /Page /Resources << /XObject << /Im0 {image} 0 R >> >> >> endobj\n\
                     {image} 0 obj << /Subtype /Image /Filter /DCTDecode /Length 4 >>\nstream\nabcd\nendstream\nendobj\n"
                )
                .as_bytes(),
            );
        }
        let order = locate_pdf_image_streams(&pdf)
            .map(|imgs| imgs.iter().map(|i| i.obj_num).collect::<Vec<_>>());
        assert_eq!(order.ok(), Some(vec![19, 18, 13, 14]));

        // A loop without a root must still terminate.
        let looped = HashMap::from([(1, vec![2]), (2, vec![1])]);
        assert!(pdf_reading_order(&looped).is_empty());
        let looped_below_root = HashMap::from([(1, vec![2]), (2, vec![3]), (3, vec![2])]);
        assert_eq!(pdf_reading_order(&looped_below_root).len(), 3);
    }

    #[tokio::test]
    async fn pdf_reader_extracts_embedded_jpeg_image_streams_in_page_order() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("test setup failed: dir")
        };
        let pdf_path = dir.path().join("scan.pdf");

        let jpg_a = [0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 1];
        let jpg_b = [0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 2];

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        pdf.extend_from_slice(
            b"1 0 obj << /Resources << /XObject << /Im0 5 0 R >> >> /Type /Page >> endobj\n",
        );
        pdf.extend_from_slice(
            b"2 0 obj << /Type /Page /Resources << /XObject << /Im0 4 0 R >> >> >> endobj\n",
        );
        pdf.extend_from_slice(
            format!(
                "4 0 obj << /Type /XObject /Subtype /Image /Width 10 /Height 10 /Filter /DCTDecode /Length {} >>\nstream\n",
                jpg_b.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&jpg_b);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        pdf.extend_from_slice(
            format!(
                "5 0 obj << /Type /XObject /Subtype /Image /DecodeParms << /Predictor 1 >> /Width 10 /Height 10 /Filter /DCTDecode /Length {} >>\nstream\n",
                jpg_a.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&jpg_a);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

        assert!(tokio::fs::write(&pdf_path, &pdf).await.is_ok());

        assert_eq!(count_pdf_pages(pdf_path.clone()).await.ok(), Some(2));
        // Page 1 (obj 1) referenced XObject 5 (`jpg_a`), Page 2 (obj 2) referenced XObject 4 (`jpg_b`).
        let first = read_pdf_page(pdf_path.clone(), 0).await;
        assert_eq!(first.map(|p| p.bytes.to_vec()).ok(), Some(jpg_a.to_vec()));
        let second = read_pdf_page(pdf_path.clone(), 1).await;
        assert_eq!(second.map(|p| p.bytes.to_vec()).ok(), Some(jpg_b.to_vec()));

        // Replacing the PDF on disk must invalidate the `(len, mtime)` stream-offset cache immediately.
        let jpg_c = [
            0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F', 9, 9, 9,
        ];
        let mut updated_pdf = Vec::new();
        updated_pdf.extend_from_slice(b"%PDF-1.4\n");
        updated_pdf.extend_from_slice(
            b"1 0 obj << /Type /Page /Resources << /XObject << /Im0 2 0 R >> >> >> endobj\n",
        );
        updated_pdf.extend_from_slice(
            format!(
                "2 0 obj << /Type /XObject /Subtype /Image /Width 10 /Height 10 /Filter /DCTDecode /Length {} >>\nstream\n",
                jpg_c.len()
            )
            .as_bytes(),
        );
        updated_pdf.extend_from_slice(&jpg_c);
        updated_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        assert!(tokio::fs::write(&pdf_path, &updated_pdf).await.is_ok());

        assert_eq!(count_pdf_pages(pdf_path.clone()).await.ok(), Some(1));
        let refreshed = read_pdf_page(pdf_path, 0).await;
        assert_eq!(
            refreshed.map(|p| p.bytes.to_vec()).ok(),
            Some(jpg_c.to_vec())
        );
    }
}
