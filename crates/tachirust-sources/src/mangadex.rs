use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::Deserialize;

use tachirust_domain::{
    ContentRating, DomainError, DomainResult, DriverKind, FilterFieldKind, FilterOption,
    FilterValue, ImageRequest, ListingKind, MangaDetails, MangaPage, MangaSource, MangaSummary,
    MediaPayload, PageRef, PublicationStatus, RemoteChapter, SourceDescriptor,
    SourceFilterDescriptor, SourceSlug,
};
use tachirust_net::HardenedHttpClient;

const API_BASE: &str = "https://api.mangadex.org";
const UPLOADS_BASE: &str = "https://uploads.mangadex.org";
const LISTING_LIMIT: u32 = 20;

/// Built-in native Rust driver for the public MangaDex REST API v5.
pub struct MangaDexSource {
    http: HardenedHttpClient,
    descriptor: SourceDescriptor,
    lang: String,
    data_saver: bool,
}

impl MangaDexSource {
    pub fn new(http: HardenedHttpClient, lang: impl Into<String>) -> DomainResult<Self> {
        let lang = lang.into();
        let slug = SourceSlug::parse("native.mangadex")?;
        let descriptor = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::Native,
            name: "MangaDex".to_owned(),
            lang: lang.clone(),
            version: 1,
            base_url: Some("https://mangadex.org".to_owned()),
            content_rating: ContentRating::Suggestive,
            supports_latest: true,
        };

        Ok(Self {
            http,
            descriptor,
            lang,
            data_saver: false,
        })
    }
}

#[async_trait]
impl MangaSource for MangaDexSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    fn filter_schema(&self) -> Vec<SourceFilterDescriptor> {
        vec![
            SourceFilterDescriptor {
                id: "sort".to_owned(),
                name: "Sort Order".to_owned(),
                kind: FilterFieldKind::Select,
                options: vec![
                    FilterOption {
                        value: "followedCount".to_owned(),
                        label: "Most Followed".to_owned(),
                    },
                    FilterOption {
                        value: "latestUploadedChapter".to_owned(),
                        label: "Latest Upload".to_owned(),
                    },
                    FilterOption {
                        value: "relevance".to_owned(),
                        label: "Best Match".to_owned(),
                    },
                    FilterOption {
                        value: "rating".to_owned(),
                        label: "Highest Rated".to_owned(),
                    },
                    FilterOption {
                        value: "createdAt".to_owned(),
                        label: "Recently Added".to_owned(),
                    },
                ],
                default_value: serde_json::json!("relevance"),
            },
            SourceFilterDescriptor {
                id: "status".to_owned(),
                name: "Publication Status".to_owned(),
                kind: FilterFieldKind::Select,
                options: vec![
                    FilterOption {
                        value: String::new(),
                        label: "Any".to_owned(),
                    },
                    FilterOption {
                        value: "ongoing".to_owned(),
                        label: "Ongoing".to_owned(),
                    },
                    FilterOption {
                        value: "completed".to_owned(),
                        label: "Completed".to_owned(),
                    },
                    FilterOption {
                        value: "hiatus".to_owned(),
                        label: "Hiatus".to_owned(),
                    },
                    FilterOption {
                        value: "cancelled".to_owned(),
                        label: "Cancelled".to_owned(),
                    },
                ],
                default_value: serde_json::json!(""),
            },
            SourceFilterDescriptor {
                id: "demographic".to_owned(),
                name: "Demographic".to_owned(),
                kind: FilterFieldKind::Select,
                options: vec![
                    FilterOption {
                        value: String::new(),
                        label: "Any".to_owned(),
                    },
                    FilterOption {
                        value: "shounen".to_owned(),
                        label: "Shounen".to_owned(),
                    },
                    FilterOption {
                        value: "shoujo".to_owned(),
                        label: "Shoujo".to_owned(),
                    },
                    FilterOption {
                        value: "seinen".to_owned(),
                        label: "Seinen".to_owned(),
                    },
                    FilterOption {
                        value: "josei".to_owned(),
                        label: "Josei".to_owned(),
                    },
                ],
                default_value: serde_json::json!(""),
            },
            SourceFilterDescriptor {
                id: "content_rating".to_owned(),
                name: "Content Rating".to_owned(),
                kind: FilterFieldKind::MultiSelect,
                options: vec![
                    FilterOption {
                        value: "safe".to_owned(),
                        label: "Safe".to_owned(),
                    },
                    FilterOption {
                        value: "suggestive".to_owned(),
                        label: "Suggestive".to_owned(),
                    },
                    FilterOption {
                        value: "erotica".to_owned(),
                        label: "Erotica".to_owned(),
                    },
                ],
                default_value: serde_json::json!(["safe", "suggestive"]),
            },
            SourceFilterDescriptor {
                id: "original_lang".to_owned(),
                name: "Original Language".to_owned(),
                kind: FilterFieldKind::Select,
                options: vec![
                    FilterOption {
                        value: String::new(),
                        label: "Any".to_owned(),
                    },
                    FilterOption {
                        value: "ja".to_owned(),
                        label: "Japanese".to_owned(),
                    },
                    FilterOption {
                        value: "ko".to_owned(),
                        label: "Korean".to_owned(),
                    },
                    FilterOption {
                        value: "zh".to_owned(),
                        label: "Chinese".to_owned(),
                    },
                ],
                default_value: serde_json::json!(""),
            },
        ]
    }

    fn resolve_deep_url(&self, raw_url: &str) -> Option<(String, Option<String>)> {
        let parsed = url::Url::parse(raw_url.trim()).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if host != "mangadex.org" && host != "www.mangadex.org" {
            return None;
        }
        let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        match segs.as_slice() {
            ["title" | "manga", uuid, ..] if validate_md_id(uuid).is_ok() => {
                Some(((*uuid).to_owned(), None))
            }
            _ => None,
        }
    }

    async fn fetch_listing(&self, kind: ListingKind, page: u32) -> DomainResult<MangaPage> {
        let offset = page.saturating_sub(1).saturating_mul(LISTING_LIMIT);
        let order_param = match kind {
            ListingKind::Popular => "order[followedCount]=desc",
            ListingKind::Latest => "order[latestUploadedChapter]=desc",
        };
        let url = format!(
            "{API_BASE}/manga?limit={LISTING_LIMIT}&offset={offset}&includes[]=cover_art\
             &contentRating[]=safe&contentRating[]=suggestive&{order_param}"
        );
        let resp: MdCollection<MdMangaData> = self.http.get_json(&url, &BTreeMap::new()).await?;
        Ok(to_manga_page(resp, &self.lang))
    }

    async fn search(
        &self,
        query: &str,
        filters: &[FilterValue],
        page: u32,
    ) -> DomainResult<MangaPage> {
        let offset = page.saturating_sub(1).saturating_mul(LISTING_LIMIT);
        let mut qs =
            format!("{API_BASE}/manga?limit={LISTING_LIMIT}&offset={offset}&includes[]=cover_art");

        let trimmed_q = query.trim();
        if !trimmed_q.is_empty() {
            let encoded_q: String =
                url::form_urlencoded::byte_serialize(trimmed_q.as_bytes()).collect();
            qs.push_str(&format!("&title={encoded_q}"));
        }

        let mut ratings: Vec<String> = Vec::new();
        let mut sort_field: Option<String> = None;

        for f in filters {
            match f.id.as_str() {
                "status" => {
                    if let Some(s) = f
                        .value
                        .as_str()
                        .filter(|v| matches!(*v, "ongoing" | "completed" | "hiatus" | "cancelled"))
                    {
                        qs.push_str(&format!("&status[]={s}"));
                    }
                }
                "demographic" => {
                    if let Some(d) = f.value.as_str().filter(|v| {
                        matches!(*v, "shounen" | "shoujo" | "seinen" | "josei" | "none")
                    }) {
                        qs.push_str(&format!("&publicationDemographic[]={d}"));
                    }
                }
                "original_lang" => {
                    if let Some(lang) = f.value.as_str().filter(|v| {
                        !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-')
                    }) {
                        qs.push_str(&format!("&originalLanguage[]={lang}"));
                    }
                }
                "sort" => {
                    if let Some(ord) = f.value.as_str().filter(|v| {
                        matches!(
                            *v,
                            "followedCount"
                                | "latestUploadedChapter"
                                | "relevance"
                                | "rating"
                                | "createdAt"
                                | "title"
                        )
                    }) {
                        sort_field = Some(ord.to_owned());
                    }
                }
                "content_rating" => {
                    if let Some(arr) = f.value.as_array() {
                        for v in arr.iter().filter_map(serde_json::Value::as_str) {
                            if matches!(v, "safe" | "suggestive" | "erotica" | "pornographic") {
                                ratings.push(v.to_owned());
                            }
                        }
                    } else if let Some(s) = f.value.as_str() {
                        for v in s.split(',').map(str::trim) {
                            if matches!(v, "safe" | "suggestive" | "erotica" | "pornographic") {
                                ratings.push(v.to_owned());
                            }
                        }
                    }
                }
                "included_tags" => {
                    if let Some(arr) = f.value.as_array() {
                        for tag_id in arr.iter().filter_map(serde_json::Value::as_str) {
                            if validate_md_id(tag_id).is_ok() {
                                qs.push_str(&format!("&includedTags[]={tag_id}"));
                            }
                        }
                    }
                }
                "excluded_tags" => {
                    if let Some(arr) = f.value.as_array() {
                        for tag_id in arr.iter().filter_map(serde_json::Value::as_str) {
                            if validate_md_id(tag_id).is_ok() {
                                qs.push_str(&format!("&excludedTags[]={tag_id}"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if ratings.is_empty() {
            qs.push_str("&contentRating[]=safe&contentRating[]=suggestive");
        } else {
            for r in ratings {
                qs.push_str(&format!("&contentRating[]={r}"));
            }
        }

        if let Some(ord) = sort_field {
            let dir = if ord == "title" { "asc" } else { "desc" };
            qs.push_str(&format!("&order[{ord}]={dir}"));
        }

        let resp: MdCollection<MdMangaData> = self.http.get_json(&qs, &BTreeMap::new()).await?;
        Ok(to_manga_page(resp, &self.lang))
    }

    async fn fetch_manga_details(&self, manga_key: &str) -> DomainResult<MangaDetails> {
        validate_md_id(manga_key)?;
        let url = format!(
            "{API_BASE}/manga/{manga_key}?includes[]=author&includes[]=artist&includes[]=cover_art"
        );
        let resp: MdEntityResponse<MdMangaData> =
            self.http.get_json(&url, &BTreeMap::new()).await?;
        let d = resp.data;

        let title = pick_localized(&d.attributes.title, &self.lang).unwrap_or_else(|| d.id.clone());
        let description = pick_localized(&d.attributes.description, &self.lang);

        let mut authors = Vec::new();
        let mut artists = Vec::new();
        let mut cover_file = None;

        for rel in &d.relationships {
            match rel.rel_type.as_str() {
                "author" => {
                    if let Some(name) = rel.attributes.as_ref().and_then(|a| a.name.clone()) {
                        authors.push(name);
                    }
                }
                "artist" => {
                    if let Some(name) = rel.attributes.as_ref().and_then(|a| a.name.clone()) {
                        artists.push(name);
                    }
                }
                "cover_art" if cover_file.is_none() => {
                    cover_file = rel.attributes.as_ref().and_then(|a| a.file_name.clone());
                }
                _ => {}
            }
        }

        let genres = d
            .attributes
            .tags
            .iter()
            .filter_map(|t| pick_localized(&t.attributes.name, "en"))
            .collect();

        let status = match d.attributes.status.as_deref() {
            Some("ongoing") => PublicationStatus::Ongoing,
            Some("completed") => PublicationStatus::Completed,
            Some("cancelled") => PublicationStatus::Cancelled,
            Some("hiatus") => PublicationStatus::OnHiatus,
            _ => PublicationStatus::Unknown,
        };

        let cover_url = cover_file.map(|f| format!("{UPLOADS_BASE}/covers/{}/{f}.512.jpg", d.id));

        Ok(MangaDetails {
            source_key: d.id,
            title,
            author: (!authors.is_empty()).then(|| authors.join(", ")),
            artist: (!artists.is_empty()).then(|| artists.join(", ")),
            description,
            genres,
            status,
            cover_url,
        })
    }

    async fn fetch_chapters(&self, manga_key: &str) -> DomainResult<Vec<RemoteChapter>> {
        validate_md_id(manga_key)?;
        let mut out = Vec::new();
        let mut offset = 0_u32;
        let page_limit = 500_u32;

        // 20 full pages reach 10,000 entries, the highest offset the MangaDex API accepts.
        for _ in 0..20 {
            let url = chapter_feed_url(manga_key, &self.lang, page_limit, offset);
            let feed: MdCollection<MdChapterData> =
                self.http.get_json(&url, &BTreeMap::new()).await?;

            let count = feed.data.len() as u32;
            for ch in feed.data {
                if ch.attributes.external_url.is_some() {
                    continue;
                }
                let ch_num = ch
                    .attributes
                    .chapter
                    .as_deref()
                    .and_then(|s| s.parse::<f64>().ok());
                let vol_num = ch
                    .attributes
                    .volume
                    .as_deref()
                    .and_then(|s| s.parse::<f64>().ok());

                let label = match (&ch.attributes.chapter, &ch.attributes.title) {
                    (Some(num), Some(t)) if !t.trim().is_empty() => format!("Ch. {num} - {t}"),
                    (Some(num), _) => format!("Chapter {num}"),
                    (None, Some(t)) if !t.trim().is_empty() => t.clone(),
                    (None, _) => "Oneshot".to_owned(),
                };

                let groups: Vec<String> = ch
                    .relationships
                    .iter()
                    .filter(|r| r.rel_type == "scanlation_group")
                    .filter_map(|r| r.attributes.as_ref().and_then(|a| a.name.clone()))
                    .collect();

                out.push(RemoteChapter {
                    source_key: ch.id.clone(),
                    url: Some(format!("https://mangadex.org/chapter/{}", ch.id)),
                    title: label,
                    chapter_number: ch_num,
                    volume_number: vol_num,
                    scanlator: (!groups.is_empty()).then(|| groups.join(", ")),
                    uploaded_at: None,
                });
            }

            offset = offset.saturating_add(count);
            if count < page_limit || offset >= feed.total {
                break;
            }
        }

        Ok(out)
    }

    async fn fetch_page_list(
        &self,
        _manga_key: &str,
        chapter_key: &str,
    ) -> DomainResult<Vec<PageRef>> {
        validate_md_id(chapter_key)?;
        let url = format!("{API_BASE}/at-home/server/{chapter_key}");
        let resp: MdAtHomeResponse = self.http.get_json(&url, &BTreeMap::new()).await?;

        let (quality_segment, files) = if self.data_saver && !resp.chapter.data_saver.is_empty() {
            ("data-saver", resp.chapter.data_saver)
        } else {
            ("data", resp.chapter.data)
        };

        let base = resp.base_url.trim_end_matches('/');
        let hash = resp.chapter.hash;
        Ok(files
            .into_iter()
            .enumerate()
            .map(|(idx, file)| PageRef {
                index: idx as u32,
                locator: format!("{base}/{quality_segment}/{hash}/{file}"),
                headers: BTreeMap::new(),
            })
            .collect())
    }

    async fn fetch_image(&self, req: &ImageRequest) -> DomainResult<MediaPayload> {
        self.http
            .get_verified_image(&req.locator, &req.headers)
            .await
    }
}

/// Asks for every rating: the user already picked this manga, and MangaDex silently leaves out
/// the chapters of ratings that are not listed.
fn chapter_feed_url(manga_key: &str, lang: &str, limit: u32, offset: u32) -> String {
    format!(
        "{API_BASE}/manga/{manga_key}/feed?limit={limit}&offset={offset}\
         &translatedLanguage[]={lang}&includes[]=scanlation_group\
         &contentRating[]=safe&contentRating[]=suggestive\
         &contentRating[]=erotica&contentRating[]=pornographic\
         &order[volume]=asc&order[chapter]=asc"
    )
}

fn validate_md_id(id: &str) -> DomainResult<()> {
    let ok =
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    if !ok {
        return Err(DomainError::Validation(format!(
            "invalid MangaDex identifier '{id}'"
        )));
    }
    Ok(())
}

fn pick_localized(map: &BTreeMap<String, String>, preferred: &str) -> Option<String> {
    map.get(preferred)
        .or_else(|| map.get("en"))
        .or_else(|| map.values().next())
        .cloned()
}

fn to_manga_page(resp: MdCollection<MdMangaData>, lang: &str) -> MangaPage {
    let has_next_page = resp.offset.saturating_add(resp.limit) < resp.total;
    let entries = resp
        .data
        .into_iter()
        .map(|d| {
            let title = pick_localized(&d.attributes.title, lang).unwrap_or_else(|| d.id.clone());
            let cover_url = d
                .relationships
                .iter()
                .find(|r| r.rel_type == "cover_art")
                .and_then(|r| r.attributes.as_ref().and_then(|a| a.file_name.as_ref()))
                .map(|file| format!("{UPLOADS_BASE}/covers/{}/{file}.256.jpg", d.id));
            MangaSummary {
                source_key: d.id,
                title,
                cover_url,
            }
        })
        .collect();
    MangaPage {
        entries,
        has_next_page,
    }
}

#[derive(Debug, Deserialize)]
struct MdCollection<T> {
    data: Vec<T>,
    #[serde(default)]
    limit: u32,
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    total: u32,
}

#[derive(Debug, Deserialize)]
struct MdEntityResponse<T> {
    data: T,
}

#[derive(Debug, Deserialize)]
struct MdMangaData {
    id: String,
    attributes: MdMangaAttributes,
    #[serde(default)]
    relationships: Vec<MdRelationship>,
}

#[derive(Debug, Deserialize)]
struct MdMangaAttributes {
    #[serde(default)]
    title: BTreeMap<String, String>,
    #[serde(default)]
    description: BTreeMap<String, String>,
    status: Option<String>,
    #[serde(default)]
    tags: Vec<MdTag>,
}

#[derive(Debug, Deserialize)]
struct MdTag {
    attributes: MdTagAttributes,
}

#[derive(Debug, Deserialize)]
struct MdTagAttributes {
    #[serde(default)]
    name: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct MdRelationship {
    #[serde(rename = "type")]
    rel_type: String,
    attributes: Option<MdRelAttributes>,
}

#[derive(Debug, Deserialize)]
struct MdRelAttributes {
    name: Option<String>,
    #[serde(rename = "fileName")]
    file_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MdChapterData {
    id: String,
    attributes: MdChapterAttributes,
    #[serde(default)]
    relationships: Vec<MdRelationship>,
}

#[derive(Debug, Deserialize)]
struct MdChapterAttributes {
    title: Option<String>,
    volume: Option<String>,
    chapter: Option<String>,
    #[serde(rename = "externalUrl")]
    external_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MdAtHomeResponse {
    #[serde(rename = "baseUrl")]
    base_url: String,
    chapter: MdAtHomeChapter,
}

#[derive(Debug, Deserialize)]
struct MdAtHomeChapter {
    hash: String,
    #[serde(default)]
    data: Vec<String>,
    #[serde(rename = "dataSaver", default)]
    data_saver: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chapter_feed_asks_for_every_content_rating() {
        let url = chapter_feed_url("abc", "en", 500, 0);
        for rating in ["safe", "suggestive", "erotica", "pornographic"] {
            assert!(url.contains(&format!("&contentRating[]={rating}&")));
        }
    }
}
