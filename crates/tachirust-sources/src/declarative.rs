//! Zero-code Declarative TOML/JSON + CSS Scraper Engine (`DriverKind::Declarative`).
//!
//! Enables configuring hundreds of Madara, WP-Manga, MangaStream, and MangaBox sites safely
//! via validated TOML descriptors without executing arbitrary native code.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use tachirust_domain::{
    ContentRating, DomainError, DomainResult, DriverKind, FilterFieldKind, FilterOption,
    FilterValue, ImageRequest, ListingKind, MangaDetails, MangaPage, MangaSource, MangaSummary,
    MediaPayload, PageRef, PublicationStatus, RemoteChapter, SourceDescriptor,
    SourceFilterDescriptor, SourceSlug,
};
use tachirust_net::{HardenedHttpClient, MAX_PAYLOAD_BYTES};

use crate::html_dom::{HtmlElementSnap, select_from_document};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeclarativeFilterSpec {
    pub id: String,
    pub name: String,
    #[serde(default = "default_select_kind")]
    pub kind: FilterFieldKind,
    pub query_param: Option<String>,
    #[serde(default)]
    pub options: Vec<FilterOption>,
    #[serde(default)]
    pub default_value: serde_json::Value,
}

const fn default_select_kind() -> FilterFieldKind {
    FilterFieldKind::Select
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeclarativeSourceSpec {
    pub source: DeclarativeMeta,
    #[serde(default)]
    pub filters: Vec<DeclarativeFilterSpec>,
    pub popular: ListingRule,
    pub latest: Option<ListingRule>,
    pub search: ListingRule,
    pub details: DetailsRule,
    pub chapters: ChaptersRule,
    pub pages: PagesRule,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeclarativeMeta {
    pub slug: String,
    pub name: String,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default = "default_version")]
    pub version: u32,
    pub base_url: String,
    #[serde(default)]
    pub content_rating: u8,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListingRule {
    pub url_template: String,
    pub item_selector: String,
    pub title_selector: String,
    pub title_attr: Option<String>,
    pub key_selector: String,
    #[serde(default = "default_href")]
    pub key_attr: String,
    pub cover_selector: Option<String>,
    #[serde(default = "default_image_attrs")]
    pub cover_attrs: Vec<String>,
    pub next_page_selector: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailsRule {
    #[serde(default = "default_key_url")]
    pub url_template: String,
    pub title_selector: String,
    pub author_selector: Option<String>,
    pub artist_selector: Option<String>,
    pub description_selector: Option<String>,
    pub genre_selector: Option<String>,
    pub status_selector: Option<String>,
    pub cover_selector: Option<String>,
    #[serde(default = "default_image_attrs")]
    pub cover_attrs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChaptersRule {
    #[serde(default = "default_key_url")]
    pub url_template: String,
    pub item_selector: String,
    #[serde(default = "default_anchor")]
    pub title_selector: String,
    #[serde(default = "default_anchor")]
    pub key_selector: String,
    #[serde(default = "default_href")]
    pub key_attr: String,
    pub scanlator_selector: Option<String>,
    #[serde(default = "default_true")]
    pub reverse_order: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PagesRule {
    #[serde(default = "default_key_url")]
    pub url_template: String,
    pub image_selector: String,
    #[serde(default = "default_image_attrs")]
    pub image_attrs: Vec<String>,
    #[serde(default = "default_true")]
    pub inject_referer: bool,
}

fn default_lang() -> String {
    "en".to_owned()
}
const fn default_version() -> u32 {
    1
}
fn default_href() -> String {
    "href".to_owned()
}
fn default_anchor() -> String {
    "a".to_owned()
}
fn default_key_url() -> String {
    "{base_url}/{key}".to_owned()
}
const fn default_true() -> bool {
    true
}
fn default_image_attrs() -> Vec<String> {
    vec![
        "abs:data-src".to_owned(),
        "abs:data-lazy-src".to_owned(),
        "abs:data-cfsrc".to_owned(),
        "abs:src".to_owned(),
    ]
}

impl DeclarativeSourceSpec {
    pub fn from_toml(raw: &str) -> DomainResult<Self> {
        toml::from_str(raw).map_err(|e| {
            DomainError::Validation(format!("invalid declarative source TOML spec: {e}"))
        })
    }

    pub fn to_toml(&self) -> DomainResult<String> {
        toml::to_string_pretty(self).map_err(|e| {
            DomainError::Internal(format!("failed serializing declarative spec to TOML: {e}"))
        })
    }

    /// Generates a ready-to-use WordPress Madara theme scraper preset for a given domain.
    pub fn madara_preset(slug: &str, name: &str, base_url: &str, lang: &str) -> DomainResult<Self> {
        let _ = SourceSlug::parse(slug)?;
        let clean_base = base_url.trim_end_matches('/').to_owned();
        Ok(Self {
            source: DeclarativeMeta {
                slug: slug.to_owned(),
                name: name.to_owned(),
                lang: lang.to_owned(),
                version: 1,
                base_url: clean_base,
                content_rating: 0,
                headers: BTreeMap::new(),
            },
            filters: vec![
                DeclarativeFilterSpec {
                    id: "orderby".to_owned(),
                    name: "Order By".to_owned(),
                    kind: FilterFieldKind::Select,
                    query_param: Some("m_orderby".to_owned()),
                    options: vec![
                        FilterOption {
                            value: String::new(),
                            label: "Relevance".to_owned(),
                        },
                        FilterOption {
                            value: "views".to_owned(),
                            label: "Most Views".to_owned(),
                        },
                        FilterOption {
                            value: "latest".to_owned(),
                            label: "Latest".to_owned(),
                        },
                        FilterOption {
                            value: "alphabet".to_owned(),
                            label: "A-Z".to_owned(),
                        },
                        FilterOption {
                            value: "rating".to_owned(),
                            label: "Rating".to_owned(),
                        },
                    ],
                    default_value: serde_json::json!(""),
                },
                DeclarativeFilterSpec {
                    id: "status".to_owned(),
                    name: "Status".to_owned(),
                    kind: FilterFieldKind::Select,
                    query_param: Some("status[]".to_owned()),
                    options: vec![
                        FilterOption {
                            value: String::new(),
                            label: "Any".to_owned(),
                        },
                        FilterOption {
                            value: "on-going".to_owned(),
                            label: "Ongoing".to_owned(),
                        },
                        FilterOption {
                            value: "end".to_owned(),
                            label: "Completed".to_owned(),
                        },
                        FilterOption {
                            value: "on-hold".to_owned(),
                            label: "On Hold".to_owned(),
                        },
                    ],
                    default_value: serde_json::json!(""),
                },
            ],
            popular: ListingRule {
                url_template: "{base_url}/manga/page/{page}/?m_orderby=views".to_owned(),
                item_selector: "div.page-item-detail, div.c-tabs-item__content".to_owned(),
                title_selector: "div.post-title h3 a, div.post-title h4 a".to_owned(),
                title_attr: None,
                key_selector: "div.post-title h3 a, div.post-title h4 a".to_owned(),
                key_attr: "href".to_owned(),
                cover_selector: Some("div.item-thumb img, div.tab-thumb img".to_owned()),
                cover_attrs: default_image_attrs(),
                next_page_selector: Some("a.nextpostslink, div.nav-previous a".to_owned()),
            },
            latest: Some(ListingRule {
                url_template: "{base_url}/manga/page/{page}/?m_orderby=latest".to_owned(),
                item_selector: "div.page-item-detail, div.c-tabs-item__content".to_owned(),
                title_selector: "div.post-title h3 a, div.post-title h4 a".to_owned(),
                title_attr: None,
                key_selector: "div.post-title h3 a, div.post-title h4 a".to_owned(),
                key_attr: "href".to_owned(),
                cover_selector: Some("div.item-thumb img, div.tab-thumb img".to_owned()),
                cover_attrs: default_image_attrs(),
                next_page_selector: Some("a.nextpostslink, div.nav-previous a".to_owned()),
            }),
            search: ListingRule {
                url_template: "{base_url}/page/{page}/?s={query}&post_type=wp-manga".to_owned(),
                item_selector: "div.c-tabs-item__content, div.page-item-detail".to_owned(),
                title_selector: "div.post-title h3 a, div.post-title h4 a".to_owned(),
                title_attr: None,
                key_selector: "div.post-title h3 a, div.post-title h4 a".to_owned(),
                key_attr: "href".to_owned(),
                cover_selector: Some("div.tab-thumb img, div.item-thumb img".to_owned()),
                cover_attrs: default_image_attrs(),
                next_page_selector: Some("a.nextpostslink, div.nav-previous a".to_owned()),
            },
            details: DetailsRule {
                url_template: "{base_url}/{key}".to_owned(),
                title_selector: "div.post-title h1".to_owned(),
                author_selector: Some("div.author-content a".to_owned()),
                artist_selector: Some("div.artist-content a".to_owned()),
                description_selector: Some(
                    "div.summary__content p, div.description-summary".to_owned(),
                ),
                genre_selector: Some("div.genres-content a".to_owned()),
                status_selector: Some("div.post-status div.summary-content".to_owned()),
                cover_selector: Some("div.summary_image img".to_owned()),
                cover_attrs: default_image_attrs(),
            },
            chapters: ChaptersRule {
                url_template: "{base_url}/{key}".to_owned(),
                item_selector: "li.wp-manga-chapter".to_owned(),
                title_selector: "a".to_owned(),
                key_selector: "a".to_owned(),
                key_attr: "href".to_owned(),
                scanlator_selector: None,
                reverse_order: true,
            },
            pages: PagesRule {
                url_template: "{base_url}/{key}".to_owned(),
                image_selector: "div.reading-content img.wp-manga-chapter-img, div.page-break img"
                    .to_owned(),
                image_attrs: default_image_attrs(),
                inject_referer: true,
            },
        })
    }
}

pub struct DeclarativeSource {
    spec: DeclarativeSourceSpec,
    http: HardenedHttpClient,
    descriptor: SourceDescriptor,
}

impl DeclarativeSource {
    pub fn new(spec: DeclarativeSourceSpec, http: HardenedHttpClient) -> DomainResult<Self> {
        let slug = SourceSlug::parse(&spec.source.slug)?;
        let parsed_base = url::Url::parse(&spec.source.base_url).map_err(|e| {
            DomainError::Validation(format!(
                "invalid base_url '{}' in declarative source '{}': {e}",
                spec.source.base_url, spec.source.slug
            ))
        })?;
        if !matches!(parsed_base.scheme(), "http" | "https") {
            return Err(DomainError::Validation(
                "declarative source base_url must use http or https".to_owned(),
            ));
        }

        let descriptor = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::Declarative,
            name: spec.source.name.clone(),
            lang: spec.source.lang.clone(),
            version: spec.source.version,
            base_url: Some(spec.source.base_url.trim_end_matches('/').to_owned()),
            content_rating: ContentRating::from_i64(i64::from(spec.source.content_rating)),
            supports_latest: spec.latest.is_some(),
        };

        Ok(Self {
            spec,
            http,
            descriptor,
        })
    }

    #[must_use]
    pub fn spec(&self) -> &DeclarativeSourceSpec {
        &self.spec
    }

    fn base_url(&self) -> &str {
        self.spec.source.base_url.trim_end_matches('/')
    }

    fn expand_url(&self, template: &str, page: u32, query: &str, key: &str) -> String {
        let encoded_q: String =
            url::form_urlencoded::byte_serialize(query.trim().as_bytes()).collect();
        let clean_key = key.trim_start_matches('/');
        template
            .replace("{base_url}", self.base_url())
            .replace("{page}", &page.max(1).to_string())
            .replace("{query}", &encoded_q)
            .replace("{key}", clean_key)
    }

    fn expand_search_url(&self, page: u32, query: &str, filters: &[FilterValue]) -> String {
        let mut url = self.expand_url(&self.spec.search.url_template, page, query, "");
        let mut extra_params: Vec<(String, String)> = Vec::new();

        for f_spec in &self.spec.filters {
            let val = filters
                .iter()
                .find(|fv| fv.id == f_spec.id)
                .map(|fv| &fv.value)
                .unwrap_or(&f_spec.default_value);

            let placeholder = format!("{{filter:{}}}", f_spec.id);
            let scalar_str = match val {
                serde_json::Value::String(s) => s.trim().to_owned(),
                serde_json::Value::Bool(b) => {
                    if *b {
                        "1".to_owned()
                    } else {
                        String::new()
                    }
                }
                serde_json::Value::Number(n) => n.to_string(),
                _ => String::new(),
            };

            if url.contains(&placeholder) {
                let enc: String =
                    url::form_urlencoded::byte_serialize(scalar_str.as_bytes()).collect();
                url = url.replace(&placeholder, &enc);
                continue;
            }

            if let Some(ref qp) = f_spec.query_param {
                if let Some(arr) = val.as_array() {
                    for item in arr.iter().filter_map(serde_json::Value::as_str) {
                        let t = item.trim();
                        if !t.is_empty() {
                            extra_params.push((qp.clone(), t.to_owned()));
                        }
                    }
                } else if !scalar_str.is_empty() {
                    extra_params.push((qp.clone(), scalar_str));
                }
            }
        }

        if !extra_params.is_empty() {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in extra_params {
                ser.append_pair(&k, &v);
            }
            let encoded = ser.finish();
            let sep = if url.contains('?') { '&' } else { '?' };
            url.push(sep);
            url.push_str(&encoded);
        }
        url
    }

    fn normalize_key(&self, raw_href: &str) -> String {
        let trimmed = raw_href.trim();
        strip_site(trimmed, self.base_url())
            .unwrap_or(trimmed)
            .trim_start_matches('/')
            .to_owned()
    }

    async fn get_html(&self, url: &str) -> DomainResult<String> {
        let bytes = self
            .http
            .get_bytes_bounded(url, &self.spec.source.headers, MAX_PAYLOAD_BYTES)
            .await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn parse_listing_html(
        &self,
        html: &str,
        page_url: &str,
        rule: &ListingRule,
    ) -> DomainResult<MangaPage> {
        let items = select_from_document(html, &rule.item_selector, Some(page_url))?;
        let mut entries = Vec::with_capacity(items.len());

        for item in items {
            let title_nodes = item.select(&rule.title_selector)?;
            let Some(t_node) = title_nodes.first() else {
                continue;
            };
            let title = match rule.title_attr.as_deref() {
                Some(attr) => t_node.attr(attr).unwrap_or_default(),
                None => t_node.text.clone(),
            };
            if title.is_empty() {
                continue;
            }

            let key_nodes = item.select(&rule.key_selector)?;
            let Some(k_node) = key_nodes.first() else {
                continue;
            };
            let Some(raw_href) = k_node
                .attr(&format!("abs:{}", rule.key_attr))
                .or_else(|| k_node.attr(&rule.key_attr))
            else {
                continue;
            };
            let source_key = self.normalize_key(&raw_href);
            if source_key.is_empty() {
                continue;
            }

            let cover_url = rule
                .cover_selector
                .as_deref()
                .and_then(|sel| item.select(sel).ok())
                .and_then(|nodes| nodes.first().cloned())
                .and_then(|img| pick_first_attr(&img, &rule.cover_attrs));

            entries.push(MangaSummary {
                source_key,
                title,
                cover_url,
            });
        }

        let has_next_page = match rule.next_page_selector.as_deref() {
            Some(sel) => {
                select_from_document(html, sel, Some(page_url)).is_ok_and(|n| !n.is_empty())
            }
            None => !entries.is_empty(),
        };

        Ok(MangaPage {
            entries,
            has_next_page,
        })
    }

    pub fn parse_details_html(
        &self,
        manga_key: &str,
        html: &str,
        page_url: &str,
    ) -> DomainResult<MangaDetails> {
        let r = &self.spec.details;
        let title = select_from_document(html, &r.title_selector, Some(page_url))?
            .first()
            .map(|n| n.text.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| manga_key.to_owned());

        let author = extract_joined_text(html, r.author_selector.as_deref(), page_url, ", ");
        let artist = extract_joined_text(html, r.artist_selector.as_deref(), page_url, ", ");
        let description =
            extract_joined_text(html, r.description_selector.as_deref(), page_url, "\n");

        let genres = r
            .genre_selector
            .as_deref()
            .and_then(|sel| select_from_document(html, sel, Some(page_url)).ok())
            .map(|nodes| {
                nodes
                    .into_iter()
                    .map(|n| n.text)
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let status = match extract_joined_text(html, r.status_selector.as_deref(), page_url, " ")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            s if s.contains("ongoing") || s.contains("releasing") => PublicationStatus::Ongoing,
            s if s.contains("completed") || s.contains("finished") => PublicationStatus::Completed,
            s if s.contains("hiatus") => PublicationStatus::OnHiatus,
            s if s.contains("cancel") || s.contains("drop") => PublicationStatus::Cancelled,
            _ => PublicationStatus::Unknown,
        };

        let cover_url = r
            .cover_selector
            .as_deref()
            .and_then(|sel| select_from_document(html, sel, Some(page_url)).ok())
            .and_then(|nodes| nodes.first().cloned())
            .and_then(|img| pick_first_attr(&img, &r.cover_attrs));

        Ok(MangaDetails {
            source_key: manga_key.to_owned(),
            title,
            author,
            artist,
            description,
            genres,
            status,
            cover_url,
        })
    }

    pub fn parse_chapters_html(
        &self,
        html: &str,
        page_url: &str,
    ) -> DomainResult<Vec<RemoteChapter>> {
        let r = &self.spec.chapters;
        let items = select_from_document(html, &r.item_selector, Some(page_url))?;
        let mut out = Vec::with_capacity(items.len());

        for item in items {
            let t_node = item.select(&r.title_selector)?.into_iter().next();
            let k_node = item.select(&r.key_selector)?.into_iter().next();
            let (Some(tn), Some(kn)) = (t_node, k_node) else {
                continue;
            };
            let title = tn.text;
            if title.is_empty() {
                continue;
            }
            let Some(full_url) = kn
                .attr(&format!("abs:{}", r.key_attr))
                .or_else(|| kn.attr(&r.key_attr))
            else {
                continue;
            };
            let source_key = self.normalize_key(&full_url);
            if source_key.is_empty() {
                continue;
            }

            let scanlator = r
                .scanlator_selector
                .as_deref()
                .and_then(|sel| item.select(sel).ok())
                .and_then(|nodes| nodes.first().map(|n| n.text.clone()))
                .filter(|s| !s.is_empty());

            let ch_num = parse_chapter_num_from_title(&title);

            out.push(RemoteChapter {
                source_key,
                url: Some(full_url),
                title,
                chapter_number: ch_num,
                volume_number: None,
                scanlator,
                uploaded_at: None,
            });
        }

        if r.reverse_order {
            out.reverse();
        }
        Ok(out)
    }

    pub fn parse_pages_html(&self, html: &str, page_url: &str) -> DomainResult<Vec<PageRef>> {
        let r = &self.spec.pages;
        let imgs = select_from_document(html, &r.image_selector, Some(page_url))?;
        let mut headers = self.spec.source.headers.clone();
        if r.inject_referer {
            headers.insert("Referer".to_owned(), format!("{}/", self.base_url()));
        }

        let mut out = Vec::with_capacity(imgs.len());
        for img in imgs {
            let Some(src_url) = pick_first_attr(&img, &r.image_attrs) else {
                continue;
            };
            let idx = out.len() as u32;
            out.push(PageRef {
                index: idx,
                locator: src_url,
                headers: headers.clone(),
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl MangaSource for DeclarativeSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    fn filter_schema(&self) -> Vec<SourceFilterDescriptor> {
        self.spec
            .filters
            .iter()
            .map(|f| SourceFilterDescriptor {
                id: f.id.clone(),
                name: f.name.clone(),
                kind: f.kind,
                options: f.options.clone(),
                default_value: f.default_value.clone(),
            })
            .collect()
    }

    fn resolve_deep_url(&self, raw_url: &str) -> Option<(String, Option<String>)> {
        let trimmed = raw_url.trim();
        let rest = strip_site(trimmed, self.base_url())?
            .split(['?', '#'])
            .next()?
            .trim_start_matches('/');
        if rest.is_empty() {
            return None;
        }
        let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        match segs.as_slice() {
            [prefix, slug, ch, ..] if matches!(*prefix, "manga" | "comic" | "series" | "title") => {
                let trailing = if rest.ends_with('/') { "/" } else { "" };
                let manga_key = format!("{prefix}/{slug}/");
                let chapter_key = format!("{prefix}/{slug}/{ch}{trailing}");
                Some((manga_key, Some(chapter_key)))
            }
            _ => Some((rest.to_owned(), None)),
        }
    }

    async fn fetch_listing(&self, kind: ListingKind, page: u32) -> DomainResult<MangaPage> {
        let rule = match kind {
            ListingKind::Popular => &self.spec.popular,
            ListingKind::Latest => self.spec.latest.as_ref().unwrap_or(&self.spec.popular),
        };
        let url = self.expand_url(&rule.url_template, page, "", "");
        let html = self.get_html(&url).await?;
        self.parse_listing_html(&html, &url, rule)
    }

    async fn search(
        &self,
        query: &str,
        filters: &[FilterValue],
        page: u32,
    ) -> DomainResult<MangaPage> {
        let url = self.expand_search_url(page, query, filters);
        let html = self.get_html(&url).await?;
        self.parse_listing_html(&html, &url, &self.spec.search)
    }

    async fn fetch_manga_details(&self, manga_key: &str) -> DomainResult<MangaDetails> {
        let url = self.expand_url(&self.spec.details.url_template, 1, "", manga_key);
        let html = self.get_html(&url).await?;
        self.parse_details_html(manga_key, &html, &url)
    }

    async fn fetch_chapters(&self, manga_key: &str) -> DomainResult<Vec<RemoteChapter>> {
        let url = self.expand_url(&self.spec.chapters.url_template, 1, "", manga_key);
        let html = self.get_html(&url).await?;
        self.parse_chapters_html(&html, &url)
    }

    async fn fetch_page_list(
        &self,
        _manga_key: &str,
        chapter_key: &str,
    ) -> DomainResult<Vec<PageRef>> {
        let url = self.expand_url(&self.spec.pages.url_template, 1, "", chapter_key);
        let html = self.get_html(&url).await?;
        self.parse_pages_html(&html, &url)
    }

    async fn fetch_image(&self, req: &ImageRequest) -> DomainResult<MediaPayload> {
        self.http
            .get_verified_image(&req.locator, &req.headers)
            .await
    }
}

fn pick_first_attr(el: &HtmlElementSnap, candidates: &[String]) -> Option<String> {
    for c in candidates {
        if let Some(val) = el.attr(c)
            && !val.starts_with("data:image/")
        {
            return Some(val);
        }
    }
    None
}

fn extract_joined_text(
    html: &str,
    selector: Option<&str>,
    base_uri: &str,
    sep: &str,
) -> Option<String> {
    let sel = selector?;
    let nodes = select_from_document(html, sel, Some(base_uri)).ok()?;
    let parts: Vec<String> = nodes
        .into_iter()
        .map(|n| n.text)
        .filter(|s| !s.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(sep))
}

/// The part of `url` after `base`, if both are on the same site. Sites mix `http`/`https` and
/// `www.`/no `www.` in their own links, so those differences are ignored.
fn strip_site<'a>(url: &'a str, base: &str) -> Option<&'a str> {
    fn bare(url: &str) -> Option<&str> {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        Some(rest.strip_prefix("www.").unwrap_or(rest))
    }
    let rest = bare(url)?.strip_prefix(bare(base)?)?;
    (rest.is_empty() || rest.starts_with(['/', '?', '#'])).then_some(rest)
}

fn parse_chapter_num_from_title(title: &str) -> Option<f64> {
    title
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter(|tok| !tok.is_empty() && tok.chars().any(|c| c.is_ascii_digit()))
        .find_map(|tok| tok.parse::<f64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tachirust_net::NetworkConfig;

    #[test]
    fn strip_site_ignores_scheme_and_www_but_not_other_hosts() {
        let base = "https://manga.example.org";
        for url in [
            "https://manga.example.org/m/1/?a=b",
            "http://manga.example.org/m/1/?a=b",
            "https://www.manga.example.org/m/1/?a=b",
        ] {
            assert_eq!(strip_site(url, base), Some("/m/1/?a=b"));
            assert_eq!(
                strip_site(url, "http://www.manga.example.org"),
                Some("/m/1/?a=b")
            );
        }
        assert_eq!(
            strip_site("https://x.org/en/m/1", "https://x.org/en"),
            Some("/m/1")
        );
        assert_eq!(
            strip_site("https://manga.example.org.evil.com/m", base),
            None
        );
        assert_eq!(strip_site("https://cdn.example.org/m", base), None);
        assert_eq!(strip_site("/m/1", base), None);
    }

    #[test]
    fn madara_declarative_preset_parses_listings_details_chapters_and_lazy_pages() {
        let spec_res = DeclarativeSourceSpec::madara_preset(
            "decl.demo",
            "Demo Madara",
            "https://manga.example.org",
            "en",
        );
        assert!(spec_res.is_ok());
        let Ok(spec) = spec_res else {
            panic!("test setup failed: spec")
        };

        // Roundtrip through TOML
        let toml_str = spec.to_toml();
        assert!(toml_str.is_ok());
        if let Ok(ref raw) = toml_str {
            assert!(DeclarativeSourceSpec::from_toml(raw).is_ok());
        }

        let Ok(http) = HardenedHttpClient::new(NetworkConfig::default()) else {
            panic!("test setup failed: http")
        };
        let Ok(driver) = DeclarativeSource::new(spec.clone(), http) else {
            panic!("test setup failed: driver")
        };

        // 1. Listing HTML with lazy-loaded cover and pagination
        let listing_html = r#"
        <html><body>
          <div class="page-item-detail">
            <div class="item-thumb"><img data-src="/wp-content/uploads/rust.webp" src="data:image/gif;base64,R0lG"/></div>
            <div class="post-title"><h3><a href="https://manga.example.org/manga/rust-saga/">Rust Saga</a></h3></div>
          </div>
          <a class="nextpostslink" href="/manga/page/2/">Next</a>
        </body></html>
        "#;
        let listing = driver.parse_listing_html(
            listing_html,
            "https://manga.example.org/manga/page/1/",
            &spec.popular,
        );
        assert!(listing.is_ok());
        if let Ok(p) = listing {
            assert!(p.has_next_page);
            assert_eq!(p.entries.len(), 1);
            assert_eq!(p.entries[0].source_key, "manga/rust-saga/");
            assert_eq!(
                p.entries[0].cover_url.as_deref(),
                Some("https://manga.example.org/wp-content/uploads/rust.webp")
            );
        }

        // 2. Details + newest-first chapters normalized to oldest-first
        let detail_html = r#"
        <html><body>
          <div class="post-title"><h1>Rust Saga</h1></div>
          <div class="author-content"><a>Ferris</a></div>
          <div class="genres-content"><a>Action</a><a>Systems</a></div>
          <div class="post-status"><div class="summary-content">OnGoing</div></div>
          <ul>
            <li class="wp-manga-chapter"><a href="https://manga.example.org/manga/rust-saga/chapter-2/">Chapter 2</a></li>
            <li class="wp-manga-chapter"><a href="https://manga.example.org/manga/rust-saga/chapter-1/">Chapter 1</a></li>
          </ul>
        </body></html>
        "#;
        let details = driver.parse_details_html(
            "manga/rust-saga/",
            detail_html,
            "https://manga.example.org/manga/rust-saga/",
        );
        assert!(details.is_ok());
        if let Ok(d) = details {
            assert_eq!(d.author.as_deref(), Some("Ferris"));
            assert_eq!(d.genres, vec!["Action", "Systems"]);
            assert_eq!(d.status, PublicationStatus::Ongoing);
        }

        let chapters =
            driver.parse_chapters_html(detail_html, "https://manga.example.org/manga/rust-saga/");
        assert!(chapters.is_ok());
        if let Ok(chs) = chapters {
            assert_eq!(chs.len(), 2);
            // Reversed so Chapter 1 is first (oldest->newest)
            assert_eq!(chs[0].chapter_number, Some(1.0));
            assert_eq!(chs[1].chapter_number, Some(2.0));
        }

        // 3. Chapter pages with Referer header injection
        let pages_html = r#"
        <div class="reading-content">
          <img class="wp-manga-chapter-img" data-lazy-src=" https://cdn.example.org/ch1/001.jpg " />
          <img class="wp-manga-chapter-img" src="/cdn/ch1/002.jpg" />
        </div>
        "#;
        let pages = driver.parse_pages_html(
            pages_html,
            "https://manga.example.org/manga/rust-saga/chapter-1/",
        );
        assert!(pages.is_ok());
        if let Ok(ps) = pages {
            assert_eq!(ps.len(), 2);
            assert_eq!(ps[0].locator, "https://cdn.example.org/ch1/001.jpg");
            assert_eq!(ps[1].locator, "https://manga.example.org/cdn/ch1/002.jpg");
            assert_eq!(
                ps[0].headers.get("Referer").map(String::as_str),
                Some("https://manga.example.org/")
            );
        }

        // 4. Filter query expansion & deep URL lookup
        assert_eq!(driver.filter_schema().len(), 2);
        let search_url = driver.expand_search_url(
            2,
            "rust",
            &[FilterValue {
                id: "orderby".to_owned(),
                value: serde_json::json!("views"),
            }],
        );
        assert!(search_url.contains("m_orderby=views"));
        assert_eq!(
            driver.resolve_deep_url("https://manga.example.org/manga/rust-saga/chapter-2/"),
            Some((
                "manga/rust-saga/".to_owned(),
                Some("manga/rust-saga/chapter-2/".to_owned())
            ))
        );
    }
}
