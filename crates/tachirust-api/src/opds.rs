//! OPDS 1.2 + OPDS-PSE v1.1 (`http://vaemendis.net/opds-pse/ns`) Atom XML catalog & page streaming.

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::BytesMut;
use quick_xml::escape::escape;
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use tachirust_domain::{
    ChapterId, DomainError, ListingKind, Manga, MangaFilter, MangaId, MangaSortField,
};

use crate::rest::{encode_query_component, media_response};
use crate::{ApiError, ApiState};

const ATOM_MIME: &str = "application/atom+xml;profile=opds-catalog;kind=navigation;charset=utf-8";
const ACQ_MIME: &str = "application/atom+xml;profile=opds-catalog;kind=acquisition;charset=utf-8";
const DEFAULT_OPDS_PAGE_SIZE: u32 = 50;
const MAX_OPDS_PAGE_SIZE: u32 = 200;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/", get(root_feed))
        .route("/opensearch.xml", get(opensearch_descriptor))
        .route("/library", get(library_feed))
        .route("/unread", get(unread_feed))
        .route("/latest", get(latest_feed))
        .route("/continue", get(continue_reading_feed))
        .route("/categories", get(categories_feed))
        .route("/categories/{id}", get(category_mangas_feed))
        .route("/sources", get(sources_feed))
        .route("/sources/{slug}", get(source_catalog_feed))
        .route("/mangas/{id}", get(manga_acquisition_feed))
        .route("/chapters/{id}/cbz", get(download_chapter_cbz))
        .route("/chapters/{id}/stream", get(stream_pse_page))
}

async fn root_feed() -> Response {
    let mut xml = feed_header(
        "urn:tachirust:opds:root",
        "TachiRust Catalog",
        "/api/opds/v1.2",
    );
    push_nav_entry(
        &mut xml,
        "urn:tachirust:opds:library",
        "All Library Manga",
        "/api/opds/v1.2/library",
        "Browse every series in your TachiRust library",
    );
    push_nav_entry(
        &mut xml,
        "urn:tachirust:opds:unread",
        "Unread Series",
        "/api/opds/v1.2/unread",
        "Series with unread chapters remaining",
    );
    push_nav_entry(
        &mut xml,
        "urn:tachirust:opds:continue",
        "Continue Reading",
        "/api/opds/v1.2/continue",
        "Recently read series ordered by last reading timestamp",
    );
    push_nav_entry(
        &mut xml,
        "urn:tachirust:opds:latest",
        "Latest Updates",
        "/api/opds/v1.2/latest",
        "Library series ordered by latest chapter upload",
    );
    push_nav_entry(
        &mut xml,
        "urn:tachirust:opds:categories",
        "Categories",
        "/api/opds/v1.2/categories",
        "Browse library organized by category",
    );
    push_nav_entry(
        &mut xml,
        "urn:tachirust:opds:sources",
        "Sources",
        "/api/opds/v1.2/sources",
        "Browse and stream remote or local content sources",
    );
    xml.push_str("</feed>\n");
    xml_response(xml, ATOM_MIME)
}

async fn opensearch_descriptor() -> Response {
    let xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <OpenSearchDescription xmlns=\"http://a9.com/-/spec/opensearch/1.1/\">\n\
           <ShortName>TachiRust</ShortName>\n\
           <Description>Search TachiRust Library</Description>\n\
           <InputEncoding>UTF-8</InputEncoding>\n\
           <OutputEncoding>UTF-8</OutputEncoding>\n\
           <Url type=\"application/atom+xml;profile=opds-catalog;kind=navigation\" \
                template=\"/api/opds/v1.2/library?q={searchTerms}\"/>\n\
         </OpenSearchDescription>\n",
    );
    xml_response(xml, "application/opensearchdescription+xml;charset=utf-8")
}

#[derive(Debug, Default, Deserialize)]
struct OpdsPageQuery {
    q: Option<String>,
    limit: Option<u32>,
    after_id: Option<i64>,
}

async fn library_feed(
    State(state): State<ApiState>,
    Query(query): Query<OpdsPageQuery>,
) -> Result<Response, ApiError> {
    let filter = MangaFilter {
        in_library: Some(true),
        query: query.q.clone(),
        ..MangaFilter::default()
    };
    render_paginated_library_feed(
        &state,
        "urn:tachirust:opds:library",
        "Library",
        "/api/opds/v1.2/library",
        &query,
        filter,
    )
    .await
}

async fn unread_feed(
    State(state): State<ApiState>,
    Query(query): Query<OpdsPageQuery>,
) -> Result<Response, ApiError> {
    let filter = MangaFilter {
        in_library: Some(true),
        unread_only: true,
        ..MangaFilter::default()
    };
    render_paginated_library_feed(
        &state,
        "urn:tachirust:opds:unread",
        "Unread Series",
        "/api/opds/v1.2/unread",
        &query,
        filter,
    )
    .await
}

async fn latest_feed(
    State(state): State<ApiState>,
    Query(query): Query<OpdsPageQuery>,
) -> Result<Response, ApiError> {
    let filter = MangaFilter {
        in_library: Some(true),
        sort_by: Some(MangaSortField::LatestUpload),
        sort_desc: true,
        ..MangaFilter::default()
    };
    render_paginated_library_feed(
        &state,
        "urn:tachirust:opds:latest",
        "Latest Updates",
        "/api/opds/v1.2/latest",
        &query,
        filter,
    )
    .await
}

async fn continue_reading_feed(
    State(state): State<ApiState>,
    Query(query): Query<OpdsPageQuery>,
) -> Result<Response, ApiError> {
    let filter = MangaFilter {
        in_library: Some(true),
        sort_by: Some(MangaSortField::LastRead),
        sort_desc: true,
        ..MangaFilter::default()
    };
    render_paginated_library_feed(
        &state,
        "urn:tachirust:opds:continue",
        "Continue Reading",
        "/api/opds/v1.2/continue",
        &query,
        filter,
    )
    .await
}

async fn categories_feed(State(state): State<ApiState>) -> Result<Response, ApiError> {
    let categories = state.engine.list_categories().await?;
    let mut xml = feed_header(
        "urn:tachirust:opds:categories",
        "Categories",
        "/api/opds/v1.2/categories",
    );

    for cat in categories {
        push_nav_entry(
            &mut xml,
            &format!("urn:tachirust:opds:category:{}", cat.id),
            &cat.name,
            &format!("/api/opds/v1.2/categories/{}", cat.id),
            &format!("{} manga(s)", cat.manga_count),
        );
    }
    push_nav_entry(
        &mut xml,
        "urn:tachirust:opds:category:0",
        "Uncategorized",
        "/api/opds/v1.2/categories/0",
        "Library series without any assigned category",
    );

    xml.push_str("</feed>\n");
    Ok(xml_response(xml, ATOM_MIME))
}

async fn sources_feed(State(state): State<ApiState>) -> Result<Response, ApiError> {
    let sources = state.engine.list_sources()?;
    let mut xml = feed_header(
        "urn:tachirust:opds:sources",
        "Content Sources",
        "/api/opds/v1.2/sources",
    );
    for src in sources {
        push_nav_entry(
            &mut xml,
            &format!("urn:tachirust:opds:source:{}", src.slug),
            &format!("{} [{}]", src.name, src.lang),
            &format!("/api/opds/v1.2/sources/{}", src.slug),
            &format!("Driver: {}", src.driver_kind.as_str()),
        );
    }
    xml.push_str("</feed>\n");
    Ok(xml_response(xml, ATOM_MIME))
}

#[derive(Debug, Deserialize)]
struct OpdsSourceQuery {
    q: Option<String>,
    #[serde(default = "default_one")]
    page: u32,
}

const fn default_one() -> u32 {
    1
}

async fn source_catalog_feed(
    State(state): State<ApiState>,
    Path(slug): Path<String>,
    Query(query): Query<OpdsSourceQuery>,
) -> Result<Response, ApiError> {
    let search_q = query.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let listing = if search_q.is_some() {
        None
    } else {
        Some(ListingKind::Popular)
    };
    let page = query.page.max(1);
    let (mangas, has_next) = state
        .engine
        .browse_and_persist_catalog(&slug, listing, search_q, &[], page)
        .await?;

    let base_href = format!("/api/opds/v1.2/sources/{}", encode_query_component(&slug));
    let next_href = has_next.then(|| match search_q {
        Some(q) => format!(
            "{base_href}?q={}&page={}",
            encode_query_component(q),
            page.saturating_add(1)
        ),
        None => format!("{base_href}?page={}", page.saturating_add(1)),
    });

    Ok(render_manga_list_feed(
        &format!("urn:tachirust:opds:source:{slug}"),
        &format!("Source: {slug}"),
        &base_href,
        next_href.as_deref(),
        &mangas,
    ))
}

async fn category_mangas_feed(
    State(state): State<ApiState>,
    Path(cat_id): Path<i64>,
    Query(query): Query<OpdsPageQuery>,
) -> Result<Response, ApiError> {
    let filter = MangaFilter {
        in_library: Some(true),
        category_id: Some(cat_id),
        ..MangaFilter::default()
    };
    render_paginated_library_feed(
        &state,
        &format!("urn:tachirust:opds:category:{cat_id}"),
        &format!("Category {cat_id}"),
        &format!("/api/opds/v1.2/categories/{cat_id}"),
        &query,
        filter,
    )
    .await
}

async fn render_paginated_library_feed(
    state: &ApiState,
    feed_id: &str,
    title: &str,
    base_href: &str,
    page_q: &OpdsPageQuery,
    mut filter: MangaFilter,
) -> Result<Response, ApiError> {
    let limit = page_q.limit.unwrap_or(DEFAULT_OPDS_PAGE_SIZE);
    if !(1..=MAX_OPDS_PAGE_SIZE).contains(&limit) {
        return Err(ApiError(DomainError::Validation(format!(
            "OPDS limit must be between 1 and {MAX_OPDS_PAGE_SIZE}"
        ))));
    }
    let after_id = match page_q.after_id {
        Some(id) if id <= 0 => {
            return Err(ApiError(DomainError::Validation(
                "after_id must be a positive manga ID".to_owned(),
            )));
        }
        Some(id) => Some(MangaId(id)),
        None => None,
    };

    filter.limit = Some(limit.saturating_add(1));
    filter.after_id = after_id;

    let mut mangas = state.engine.list_mangas(&filter).await?;
    let cap = limit as usize;
    let has_more = mangas.len() > cap;
    if has_more {
        mangas.truncate(cap);
    }

    let self_href = build_opds_feed_href(base_href, page_q.q.as_deref(), page_q.limit, after_id);
    let next_href = if has_more {
        mangas
            .last()
            .map(|m| build_opds_feed_href(base_href, page_q.q.as_deref(), Some(limit), Some(m.id)))
    } else {
        None
    };

    Ok(render_manga_list_feed(
        feed_id,
        title,
        &self_href,
        next_href.as_deref(),
        &mangas,
    ))
}

fn build_opds_feed_href(
    base_href: &str,
    q: Option<&str>,
    limit: Option<u32>,
    after_id: Option<MangaId>,
) -> String {
    let mut params = Vec::with_capacity(3);
    if let Some(search) = q
        && !search.is_empty()
    {
        params.push(format!("q={}", encode_query_component(search)));
    }
    if let Some(lim) = limit {
        params.push(format!("limit={lim}"));
    }
    if let Some(cursor) = after_id {
        params.push(format!("after_id={cursor}"));
    }
    if params.is_empty() {
        base_href.to_owned()
    } else {
        format!("{base_href}?{}", params.join("&"))
    }
}

async fn manga_acquisition_feed(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let mid = MangaId(id);
    let manga = state.engine.get_manga(mid).await?;
    let chapters = state.engine.list_chapters(mid).await?;

    let feed_updated = unix_to_rfc3339_utc(manga.updated_at);
    let mut xml = feed_header_with_links(
        &format!("urn:tachirust:opds:manga:{id}"),
        &manga.title,
        &format!("/api/opds/v1.2/mangas/{id}"),
        None,
        &feed_updated,
    );

    for ch in chapters {
        let count_attr = ch
            .page_count
            .map_or_else(String::new, |c| format!(" pse:count=\"{c}\""));
        let entry_updated = unix_to_rfc3339_utc(ch.uploaded_at.unwrap_or(ch.fetched_at));

        xml.push_str("  <entry>\n");
        xml.push_str(&format!(
            "    <id>urn:tachirust:opds:chapter:{}</id>\n",
            ch.id
        ));
        xml.push_str(&format!("    <title>{}</title>\n", escape(&ch.title)));
        xml.push_str(&format!("    <updated>{entry_updated}</updated>\n"));
        if let Some(ref author) = manga.author {
            xml.push_str(&format!(
                "    <author><name>{}</name></author>\n",
                escape(author)
            ));
        }
        if manga.cover_url.is_some() || manga.has_custom_cover {
            xml.push_str(&format!(
                "    <link rel=\"http://opds-spec.org/image\" href=\"/api/v1/mangas/{id}/cover\" type=\"image/jpeg\"/>\n"
            ));
        }

        // Full CBZ acquisition link when downloaded on disk.
        if ch.is_downloaded {
            xml.push_str(&format!(
                "    <link rel=\"http://opds-spec.org/acquisition\" \
                 href=\"/api/opds/v1.2/chapters/{}/cbz\" \
                 type=\"application/vnd.comicbook+zip\"/>\n",
                ch.id
            ));
        }

        // OPDS-PSE v1.1 on-demand page streaming link (supports optional `{maxWidth}` resizing).
        let last_read_date_attr = ch
            .last_read_at
            .map(unix_to_rfc3339_utc)
            .map_or_else(String::new, |iso| format!(" pse:lastReadDate=\"{iso}\""));
        xml.push_str(&format!(
            "    <link rel=\"http://vaemendis.net/opds-pse/stream\" \
             href=\"/api/opds/v1.2/chapters/{}/stream?page={{pageNumber}}&amp;width={{maxWidth}}\" \
             type=\"image/jpeg\"{count_attr} pse:lastRead=\"{}\"{last_read_date_attr}/>\n",
            ch.id, ch.last_page_read
        ));
        xml.push_str("  </entry>\n");
    }

    xml.push_str("</feed>\n");
    Ok(xml_response(xml, ACQ_MIME))
}

async fn download_chapter_cbz(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let (file_name, file, size) = state.engine.open_downloaded_cbz(ChapterId(id)).await?;
    let chunks = futures_util::stream::try_unfold(file, |mut file| async move {
        let mut buf = BytesMut::with_capacity(64 * 1024);
        let read = file.read_buf(&mut buf).await?;
        Ok::<_, std::io::Error>((read > 0).then(|| (buf.freeze(), file)))
    });
    let mut resp = Body::from_stream(chunks).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.comicbook+zip"),
    );
    let safe_disp = format!("attachment; filename=\"{}\"", file_name.replace('"', "_"));
    if let Ok(hv) = HeaderValue::from_str(&safe_disp) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
    }
    Ok(resp)
}

#[derive(Debug, Deserialize)]
struct PseStreamQuery {
    page: u32,
    width: Option<String>,
    #[serde(default = "default_track")]
    track: bool,
}

const fn default_track() -> bool {
    true
}

async fn stream_pse_page(
    State(state): State<ApiState>,
    Path(id): Path<i64>,
    Query(q): Query<PseStreamQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // OPDS-PSE clients may omit `{maxWidth}` or leave literal `"{maxWidth}"` if unused.
    let max_width = q
        .width
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&w| w > 0);
    let payload = state
        .engine
        .stream_chapter_page_transformed(
            ChapterId(id),
            q.page,
            q.track,
            tachirust_domain::ImageTransform {
                max_width,
                format: None,
            },
        )
        .await?;
    Ok(media_response(payload, &headers))
}

fn render_manga_list_feed(
    id: &str,
    title: &str,
    self_href: &str,
    next_href: Option<&str>,
    mangas: &[Manga],
) -> Response {
    let latest_ts = mangas
        .iter()
        .map(|m| m.updated_at)
        .max()
        .unwrap_or_else(current_unix_secs);
    let feed_updated = unix_to_rfc3339_utc(latest_ts);
    let mut xml = feed_header_with_links(id, title, self_href, next_href, &feed_updated);
    for m in mangas {
        let entry_updated = unix_to_rfc3339_utc(m.updated_at);
        xml.push_str("  <entry>\n");
        xml.push_str(&format!("    <id>urn:tachirust:opds:manga:{}</id>\n", m.id));
        xml.push_str(&format!("    <title>{}</title>\n", escape(&m.title)));
        xml.push_str(&format!("    <updated>{entry_updated}</updated>\n"));
        if let Some(ref author) = m.author {
            xml.push_str(&format!(
                "    <author><name>{}</name></author>\n",
                escape(author)
            ));
        }
        if let Some(ref desc) = m.description {
            xml.push_str(&format!(
                "    <summary type=\"text\">{}</summary>\n",
                escape(desc)
            ));
        }
        if m.cover_url.is_some() || m.has_custom_cover {
            xml.push_str(&format!(
                "    <link rel=\"http://opds-spec.org/image\" href=\"/api/v1/mangas/{}/cover\" type=\"image/jpeg\"/>\n\
                 <link rel=\"http://opds-spec.org/image/thumbnail\" href=\"/api/v1/mangas/{}/cover\" type=\"image/jpeg\"/>\n",
                m.id, m.id
            ));
        }
        xml.push_str(&format!(
            "    <link rel=\"subsection\" href=\"/api/opds/v1.2/mangas/{}\" \
             type=\"application/atom+xml;profile=opds-catalog;kind=acquisition\"/>\n",
            m.id
        ));
        xml.push_str("  </entry>\n");
    }
    xml.push_str("</feed>\n");
    xml_response(xml, ATOM_MIME)
}

fn feed_header(id: &str, title: &str, self_href: &str) -> String {
    let now_iso = unix_to_rfc3339_utc(current_unix_secs());
    feed_header_with_links(id, title, self_href, None, &now_iso)
}

fn feed_header_with_links(
    id: &str,
    title: &str,
    self_href: &str,
    next_href: Option<&str>,
    updated_iso: &str,
) -> String {
    let mut header = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <feed xmlns=\"http://www.w3.org/2005/Atom\" \
               xmlns:dcterms=\"http://purl.org/dc/terms/\" \
               xmlns:opds=\"http://opds-spec.org/2010/catalog\" \
               xmlns:pse=\"http://vaemendis.net/opds-pse/ns\">\n\
           <id>{}</id>\n\
           <title>{}</title>\n\
           <updated>{}</updated>\n\
           <link rel=\"self\" href=\"{}\" type=\"{ATOM_MIME}\"/>\n\
           <link rel=\"start\" href=\"/api/opds/v1.2\" type=\"{ATOM_MIME}\"/>\n\
           <link rel=\"search\" href=\"/api/opds/v1.2/opensearch.xml\" \
                 type=\"application/opensearchdescription+xml\"/>\n",
        escape(id),
        escape(title),
        escape(updated_iso),
        escape(self_href)
    );
    if let Some(next) = next_href {
        header.push_str(&format!(
            "  <link rel=\"next\" href=\"{}\" type=\"{ATOM_MIME}\"/>\n",
            escape(next)
        ));
    }
    header
}

fn push_nav_entry(xml: &mut String, id: &str, title: &str, href: &str, summary: &str) {
    let now_iso = unix_to_rfc3339_utc(current_unix_secs());
    xml.push_str("  <entry>\n");
    xml.push_str(&format!("    <id>{}</id>\n", escape(id)));
    xml.push_str(&format!("    <title>{}</title>\n", escape(title)));
    xml.push_str(&format!("    <updated>{now_iso}</updated>\n"));
    xml.push_str(&format!(
        "    <content type=\"text\">{}</content>\n",
        escape(summary)
    ));
    xml.push_str(&format!(
        "    <link rel=\"subsection\" href=\"{}\" type=\"{ATOM_MIME}\"/>\n",
        escape(href)
    ));
    xml.push_str("  </entry>\n");
}

fn current_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn xml_response(xml: String, content_type: &'static str) -> Response {
    let mut resp = (StatusCode::OK, xml).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp
}

/// Formats a Unix epoch timestamp in seconds as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
fn unix_to_rfc3339_utc(secs: i64) -> String {
    let clamped = secs.max(0);
    let days = clamped.div_euclid(86_400);
    let sod = clamped.rem_euclid(86_400);
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;

    // Howard Hinnant civil_from_days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}
