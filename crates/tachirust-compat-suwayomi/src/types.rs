//! GraphQL wire types translating pure `tachirust-domain` entities into Suwayomi-compatible objects.
//!
//! All legacy/APK-shaped fields live strictly in this optional compatibility crate.

use std::sync::Arc;

use async_graphql::{
    ComplexObject, Context, Enum, InputObject, Object, Result as GqlResult, Scalar, ScalarType,
    SimpleObject, Value,
};
use serde::{Deserialize, Serialize};

use tachirust_domain::{
    Category, CategoryId, Chapter, ContentRating, DownloadJob, DownloadState, DriverKind,
    FilterFieldKind, Manga, MangaFilter, MangaId, PublicationStatus, RemotePluginEntry,
    SourceDescriptor, SourceFilterDescriptor,
};
use tachirust_engine::AppEngine;

/// GraphQL `LongString` scalar accepting both stringified and integer 64-bit values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LongString(pub String);

#[Scalar(name = "LongString")]
impl ScalarType for LongString {
    fn parse(value: Value) -> async_graphql::InputValueResult<Self> {
        match value {
            Value::String(s) => Ok(Self(s)),
            Value::Number(n) => Ok(Self(n.to_string())),
            _ => Err(async_graphql::InputValueError::expected_type(value)),
        }
    }

    fn to_value(&self) -> Value {
        Value::String(self.0.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum MangaStatus {
    Unknown,
    Ongoing,
    Completed,
    Licensed,
    PublishingFinished,
    Cancelled,
    OnHiatus,
}

impl From<PublicationStatus> for MangaStatus {
    fn from(s: PublicationStatus) -> Self {
        match s {
            PublicationStatus::Unknown => Self::Unknown,
            PublicationStatus::Ongoing => Self::Ongoing,
            PublicationStatus::Completed => Self::Completed,
            PublicationStatus::Licensed => Self::Licensed,
            PublicationStatus::PublishingFinished => Self::PublishingFinished,
            PublicationStatus::Cancelled => Self::Cancelled,
            PublicationStatus::OnHiatus => Self::OnHiatus,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum IncludeOrExclude {
    Include,
    Exclude,
    Unset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum FetchSourceMangaType {
    Search,
    Popular,
    Latest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum DownloaderState {
    Started,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub(crate) enum DownloadItemState {
    Queued,
    Downloading,
    Finished,
    Error,
}

#[derive(Debug, Clone, Default, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct PageInfo {
    pub(crate) has_next_page: bool,
    pub(crate) has_previous_page: bool,
    pub(crate) start_cursor: Option<String>,
    pub(crate) end_cursor: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct AboutServerPayload {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) build_type: String,
    pub(crate) build_time: LongString,
    pub(crate) github: String,
    pub(crate) discord: String,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct MetaType {
    pub(crate) key: String,
    pub(crate) value: String,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct GlobalMetaNodeList {
    pub(crate) nodes: Vec<MetaType>,
    pub(crate) total_count: usize,
    pub(crate) page_info: PageInfo,
}

// -----------------------------------------------------------------------------
// MangaType
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, SimpleObject)]
#[graphql(complex, rename_fields = "camelCase")]
pub(crate) struct MangaType {
    pub(crate) id: i32,
    pub(crate) source_id: LongString,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) thumbnail_url: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) author: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) genre: Vec<String>,
    pub(crate) status: MangaStatus,
    pub(crate) in_library: bool,
    pub(crate) in_library_at: LongString,
    pub(crate) initialized: bool,
    pub(crate) unread_count: i64,
    pub(crate) download_count: i64,
    pub(crate) chapter_count: i64,
    #[graphql(skip)]
    pub(crate) category_ids: Vec<CategoryId>,
}

impl From<Manga> for MangaType {
    fn from(m: Manga) -> Self {
        let id_i32 = i32::try_from(m.id.get()).unwrap_or(i32::MAX);
        let thumb = if m.cover_url.is_some() || m.has_custom_cover {
            Some(format!("/api/v1/manga/{}/thumbnail", m.id.get()))
        } else {
            None
        };
        Self {
            id: id_i32,
            source_id: LongString(m.source_numeric_id.get().to_string()),
            url: m.source_key,
            title: m.title,
            thumbnail_url: thumb,
            artist: m.artist,
            author: m.author,
            description: m.description,
            genre: m.genres,
            status: m.status.into(),
            in_library: m.in_library,
            in_library_at: LongString(m.in_library_at.unwrap_or(0).to_string()),
            initialized: m.details_initialized,
            unread_count: m.unread_count,
            download_count: m.downloaded_count,
            chapter_count: m.chapter_count,
            category_ids: m.category_ids,
        }
    }
}

#[ComplexObject]
impl MangaType {
    async fn source(&self, ctx: &Context<'_>) -> GqlResult<Option<SourceType>> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        Ok(engine
            .find_source_descriptor(&self.source_id.0)
            .ok()
            .map(SourceType::from))
    }

    async fn chapters(&self, ctx: &Context<'_>) -> GqlResult<ChapterNodeList> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let list = engine
            .list_chapters(MangaId(i64::from(self.id)))
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        Ok(ChapterNodeList::from_vec(list))
    }

    async fn categories(&self, ctx: &Context<'_>) -> GqlResult<CategoryNodeList> {
        if self.category_ids.is_empty() {
            return Ok(CategoryNodeList::from_vec(Vec::new()));
        }
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let all_cats = engine
            .list_categories()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let matched: Vec<Category> = all_cats
            .into_iter()
            .filter(|c| self.category_ids.contains(&c.id))
            .collect();
        Ok(CategoryNodeList::from_vec(matched))
    }

    async fn meta(&self, ctx: &Context<'_>) -> GqlResult<Vec<MetaType>> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        load_meta_vec(engine, "manga", i64::from(self.id)).await
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct MangaNodeList {
    pub(crate) nodes: Vec<MangaType>,
    pub(crate) total_count: usize,
    pub(crate) page_info: PageInfo,
}

impl MangaNodeList {
    #[must_use]
    pub(crate) fn from_vec(items: Vec<Manga>) -> Self {
        let nodes: Vec<MangaType> = items.into_iter().map(MangaType::from).collect();
        let total_count = nodes.len();
        Self {
            nodes,
            total_count,
            page_info: PageInfo::default(),
        }
    }
}

// -----------------------------------------------------------------------------
// ChapterType
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, SimpleObject)]
#[graphql(complex, rename_fields = "camelCase")]
pub(crate) struct ChapterType {
    pub(crate) id: i32,
    pub(crate) url: String,
    pub(crate) name: String,
    pub(crate) upload_date: LongString,
    pub(crate) chapter_number: f64,
    pub(crate) scanlator: Option<String>,
    pub(crate) manga_id: i32,
    pub(crate) is_read: bool,
    pub(crate) is_bookmarked: bool,
    pub(crate) is_downloaded: bool,
    pub(crate) page_count: i32,
    pub(crate) source_order: i64,
    pub(crate) last_page_read: i32,
    pub(crate) last_read_at: LongString,
}

impl From<Chapter> for ChapterType {
    fn from(c: Chapter) -> Self {
        Self {
            id: i32::try_from(c.id.get()).unwrap_or(i32::MAX),
            url: c.url.unwrap_or(c.source_key),
            name: c.title,
            upload_date: LongString(c.uploaded_at.unwrap_or(0).saturating_mul(1000).to_string()),
            chapter_number: c.chapter_number.unwrap_or(-1.0),
            scanlator: c.scanlator,
            manga_id: i32::try_from(c.manga_id.get()).unwrap_or(i32::MAX),
            is_read: c.is_read,
            is_bookmarked: c.is_bookmarked,
            is_downloaded: c.is_downloaded,
            page_count: c
                .page_count
                .and_then(|p| i32::try_from(p).ok())
                .unwrap_or(-1),
            source_order: c.source_order,
            last_page_read: i32::try_from(c.last_page_read).unwrap_or(0),
            last_read_at: LongString(c.last_read_at.unwrap_or(0).to_string()),
        }
    }
}

#[ComplexObject]
impl ChapterType {
    async fn manga(&self, ctx: &Context<'_>) -> GqlResult<MangaType> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let m = engine
            .get_manga(MangaId(i64::from(self.manga_id)))
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        Ok(MangaType::from(m))
    }

    async fn meta(&self, ctx: &Context<'_>) -> GqlResult<Vec<MetaType>> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        load_meta_vec(engine, "chapter", i64::from(self.id)).await
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct ChapterNodeList {
    pub(crate) nodes: Vec<ChapterType>,
    pub(crate) total_count: usize,
    pub(crate) page_info: PageInfo,
}

impl ChapterNodeList {
    #[must_use]
    pub(crate) fn from_vec(items: Vec<Chapter>) -> Self {
        let nodes: Vec<ChapterType> = items.into_iter().map(ChapterType::from).collect();
        let total_count = nodes.len();
        Self {
            nodes,
            total_count,
            page_info: PageInfo::default(),
        }
    }
}

// -----------------------------------------------------------------------------
// CategoryType
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, SimpleObject)]
#[graphql(complex, rename_fields = "camelCase")]
pub(crate) struct CategoryType {
    pub(crate) id: i32,
    pub(crate) order: i64,
    pub(crate) name: String,
    pub(crate) default: bool,
    pub(crate) include_in_update: IncludeOrExclude,
    pub(crate) include_in_download: IncludeOrExclude,
}

impl From<Category> for CategoryType {
    fn from(c: Category) -> Self {
        Self {
            id: i32::try_from(c.id.get()).unwrap_or(i32::MAX),
            order: c.sort_order,
            name: c.name,
            default: c.is_default,
            include_in_update: if c.include_update {
                IncludeOrExclude::Include
            } else {
                IncludeOrExclude::Exclude
            },
            include_in_download: if c.auto_download {
                IncludeOrExclude::Include
            } else {
                IncludeOrExclude::Exclude
            },
        }
    }
}

#[ComplexObject]
impl CategoryType {
    async fn mangas(&self, ctx: &Context<'_>) -> GqlResult<MangaNodeList> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let list = engine
            .list_mangas(&MangaFilter {
                in_library: Some(true),
                category_id: Some(i64::from(self.id)),
                ..MangaFilter::default()
            })
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        Ok(MangaNodeList::from_vec(list))
    }

    async fn meta(&self, ctx: &Context<'_>) -> GqlResult<Vec<MetaType>> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        load_meta_vec(engine, "category", i64::from(self.id)).await
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct CategoryNodeList {
    pub(crate) nodes: Vec<CategoryType>,
    pub(crate) total_count: usize,
    pub(crate) page_info: PageInfo,
}

impl CategoryNodeList {
    #[must_use]
    pub(crate) fn from_vec(items: Vec<Category>) -> Self {
        let nodes: Vec<CategoryType> = items.into_iter().map(CategoryType::from).collect();
        let total_count = nodes.len();
        Self {
            nodes,
            total_count,
            page_info: PageInfo::default(),
        }
    }
}

// -----------------------------------------------------------------------------
// SourceType & Virtual ExtensionType (Mapping WASM / .aix / Native Drivers)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct SourceType {
    pub(crate) desc: SourceDescriptor,
}

impl From<SourceDescriptor> for SourceType {
    fn from(desc: SourceDescriptor) -> Self {
        Self { desc }
    }
}

#[Object(rename_fields = "camelCase")]
impl SourceType {
    async fn id(&self) -> LongString {
        LongString(self.desc.numeric_id.get().to_string())
    }

    async fn name(&self) -> &str {
        &self.desc.name
    }

    async fn display_name(&self) -> String {
        format!("{} ({})", self.desc.name, self.desc.lang.to_uppercase())
    }

    async fn lang(&self) -> &str {
        &self.desc.lang
    }

    async fn icon_url(&self) -> String {
        format!("/api/v1/sources/{}/icon", self.desc.slug)
    }

    async fn home_url(&self) -> Option<&str> {
        self.desc.base_url.as_deref()
    }

    async fn base_url(&self) -> Option<&str> {
        self.desc.base_url.as_deref()
    }

    async fn supports_latest(&self) -> bool {
        self.desc.supports_latest
    }

    async fn is_configurable(&self) -> bool {
        !matches!(self.desc.driver_kind, DriverKind::Local)
    }

    async fn is_nsfw(&self) -> bool {
        matches!(self.desc.content_rating, ContentRating::Nsfw)
    }

    async fn extension(&self) -> ExtensionType {
        ExtensionType::from_installed(&self.desc)
    }

    async fn filters(&self, ctx: &Context<'_>) -> GqlResult<Vec<SourceFilterType>> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let list = engine
            .source_filters(self.desc.slug.as_str())
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        Ok(list.into_iter().map(SourceFilterType::from).collect())
    }

    async fn preferences(&self, ctx: &Context<'_>) -> GqlResult<Vec<SourcePreferenceType>> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let val = engine
            .get_source_settings(self.desc.slug.as_str())
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(obj) = val.as_object() {
            for (k, v) in obj {
                out.push(SourcePreferenceType {
                    key: k.clone(),
                    value: v.to_string(),
                });
            }
        }
        Ok(out)
    }

    async fn meta(&self, ctx: &Context<'_>) -> GqlResult<Vec<MetaType>> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        load_meta_vec(engine, "source", self.desc.numeric_id.get()).await
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SourceNodeList {
    pub(crate) nodes: Vec<SourceType>,
    pub(crate) total_count: usize,
    pub(crate) page_info: PageInfo,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct ExtensionType {
    pub(crate) pkg_name: String,
    pub(crate) name: String,
    pub(crate) lang: String,
    pub(crate) version_code: i32,
    pub(crate) version_code_long: LongString,
    pub(crate) version_name: String,
    pub(crate) icon_url: String,
    pub(crate) repo: Option<String>,
    pub(crate) is_installed: bool,
    pub(crate) has_update: bool,
    pub(crate) is_obsolete: bool,
    pub(crate) is_nsfw: bool,
    pub(crate) apk_name: String,
}

impl ExtensionType {
    #[must_use]
    pub(crate) fn from_installed(d: &SourceDescriptor) -> Self {
        let ext = match d.driver_kind {
            DriverKind::WasmAix => "aix",
            DriverKind::WasmWit => "wasm",
            DriverKind::Declarative => "toml",
            DriverKind::Local | DriverKind::Native => "builtin",
        };
        let v_i32 = i32::try_from(d.version).unwrap_or(1);
        Self {
            pkg_name: d.slug.to_string(),
            name: d.name.clone(),
            lang: d.lang.clone(),
            version_code: v_i32,
            version_code_long: LongString(d.version.to_string()),
            version_name: format!("1.{}.0", d.version),
            icon_url: format!("/api/v1/sources/{}/icon", d.slug),
            repo: None,
            is_installed: true,
            has_update: false,
            is_obsolete: false,
            is_nsfw: matches!(d.content_rating, ContentRating::Nsfw),
            apk_name: format!("{}.{ext}", d.slug),
        }
    }

    #[must_use]
    pub(crate) fn from_remote(r: &RemotePluginEntry) -> Self {
        let ext = match r.driver_kind {
            DriverKind::WasmAix => "aix",
            DriverKind::WasmWit => "wasm",
            _ => "toml",
        };
        let is_installed = r.installed_version.is_some();
        let has_update = r.installed_version.is_some_and(|iv| r.version > iv);
        let v_i32 = i32::try_from(r.version).unwrap_or(1);
        Self {
            pkg_name: r.slug.to_string(),
            name: r.name.clone(),
            lang: r.lang.clone(),
            version_code: v_i32,
            version_code_long: LongString(r.version.to_string()),
            version_name: format!("1.{}.0", r.version),
            icon_url: "/favicon.svg".to_owned(),
            repo: Some(r.repo_url.clone()),
            is_installed,
            has_update,
            is_obsolete: false,
            is_nsfw: matches!(r.content_rating, ContentRating::Nsfw),
            apk_name: format!("{}.{ext}", r.slug),
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct ExtensionNodeList {
    pub(crate) nodes: Vec<ExtensionType>,
    pub(crate) total_count: usize,
    pub(crate) page_info: PageInfo,
}

// -----------------------------------------------------------------------------
// DownloadStatus & DownloadType
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, SimpleObject)]
#[graphql(complex, rename_fields = "camelCase")]
pub(crate) struct DownloadType {
    pub(crate) chapter_id: i32,
    pub(crate) manga_id: i32,
    pub(crate) state: DownloadItemState,
    pub(crate) progress: f64,
    pub(crate) tries: i32,
}

impl From<DownloadJob> for DownloadType {
    fn from(j: DownloadJob) -> Self {
        let state = match j.state {
            DownloadState::Queued => DownloadItemState::Queued,
            DownloadState::Downloading | DownloadState::Packaging => DownloadItemState::Downloading,
            DownloadState::Failed => DownloadItemState::Error,
        };
        let progress = match j.pages_total {
            Some(tot) if tot > 0 => (f64::from(j.pages_done) / f64::from(tot)).clamp(0.0, 1.0),
            _ => 0.0,
        };
        Self {
            chapter_id: i32::try_from(j.chapter_id.get()).unwrap_or(i32::MAX),
            manga_id: i32::try_from(j.manga_id.get()).unwrap_or(i32::MAX),
            state,
            progress,
            tries: i32::try_from(j.retry_count).unwrap_or(0),
        }
    }
}

#[ComplexObject]
impl DownloadType {
    async fn chapter(&self, ctx: &Context<'_>) -> GqlResult<ChapterType> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let ch = engine
            .get_chapter(i64::from(self.chapter_id).into())
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        Ok(ChapterType::from(ch))
    }

    async fn manga(&self, ctx: &Context<'_>) -> GqlResult<MangaType> {
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let m = engine
            .get_manga(MangaId(i64::from(self.manga_id)))
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        Ok(MangaType::from(m))
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct DownloadStatus {
    pub(crate) state: DownloaderState,
    pub(crate) queue: Vec<DownloadType>,
}

// -----------------------------------------------------------------------------
// Query & Mutation Inputs / Payloads
// -----------------------------------------------------------------------------

#[derive(Debug, Default, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct MangaConditionInput {
    pub(crate) in_library: Option<bool>,
    pub(crate) category_id: Option<i32>,
    pub(crate) query: Option<String>,
    pub(crate) unread: Option<bool>,
    pub(crate) downloaded: Option<bool>,
    pub(crate) tracked: Option<bool>,
}

#[derive(Debug, Default, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct ChapterConditionInput {
    pub(crate) manga_id: i32,
    pub(crate) is_read: Option<bool>,
    pub(crate) is_downloaded: Option<bool>,
    pub(crate) is_bookmarked: Option<bool>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SourceFilterChangeInput {
    pub(crate) position: Option<i32>,
    pub(crate) id: Option<String>,
    pub(crate) state: Option<String>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchSourceMangaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) source: LongString,
    #[graphql(name = "type")]
    pub(crate) kind: FetchSourceMangaType,
    pub(crate) page: i32,
    pub(crate) query: Option<String>,
    pub(crate) filters: Option<Vec<SourceFilterChangeInput>>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchSourceMangaPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) mangas: Vec<MangaType>,
    pub(crate) has_next_page: bool,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchMangaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchMangaPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) manga: MangaType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchChaptersInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) manga_id: i32,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchChaptersPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) chapters: Vec<ChapterType>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchMangaAndChaptersPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) manga: MangaType,
    pub(crate) chapters: Vec<ChapterType>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchChapterPagesInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) chapter_id: i32,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct FetchChapterPagesPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) chapter: ChapterType,
    pub(crate) pages: Vec<String>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateMangaPatchInput {
    pub(crate) in_library: Option<bool>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateMangaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
    pub(crate) patch: UpdateMangaPatchInput,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateMangaPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) manga: MangaType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateChapterPatchInput {
    pub(crate) is_read: Option<bool>,
    pub(crate) is_bookmarked: Option<bool>,
    pub(crate) last_page_read: Option<i32>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateChapterInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
    pub(crate) patch: UpdateChapterPatchInput,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateChapterPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) chapter: ChapterType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateChaptersInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) ids: Vec<i32>,
    pub(crate) patch: UpdateChapterPatchInput,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateChaptersPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) chapters: Vec<ChapterType>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct CreateCategoryInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) name: String,
    pub(crate) default: Option<bool>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct CreateCategoryPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) category: CategoryType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct EnqueueChapterDownloadInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct EnqueueChapterDownloadsInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) ids: Vec<i32>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct EnqueueChapterDownloadsPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) download_status: DownloadStatus,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct DownloaderControlInput {
    pub(crate) client_mutation_id: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct TrackerType {
    pub(crate) id: i32,
    pub(crate) name: String,
    pub(crate) icon: &'static str,
    pub(crate) is_logged_in: bool,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct TrackerNodeList {
    pub(crate) nodes: Vec<TrackerType>,
    pub(crate) total_count: usize,
    pub(crate) page_info: PageInfo,
}

#[derive(Debug, Default, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateLibraryMangaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) categories: Option<Vec<i32>>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateLibraryStatusPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) is_running: bool,
    pub(crate) total: usize,
    pub(crate) completed: usize,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct CreateBackupPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) url: String,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateCategoryPatchInput {
    pub(crate) name: Option<String>,
    pub(crate) default: Option<bool>,
    pub(crate) order: Option<i64>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateCategoryInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
    pub(crate) patch: UpdateCategoryPatchInput,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct DeleteCategoryInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) category_id: i32,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct DeleteCategoryPayload {
    pub(crate) client_mutation_id: Option<String>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateMangaCategoriesPatchInput {
    pub(crate) add_to_categories: Option<Vec<i32>>,
    pub(crate) remove_from_categories: Option<Vec<i32>>,
    pub(crate) clear_categories: Option<bool>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateMangaCategoriesInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
    pub(crate) patch: UpdateMangaCategoriesPatchInput,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct DeleteDownloadedChapterInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SourceFilterType {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) filter_type: String,
    pub(crate) options: Vec<String>,
    pub(crate) default_value: String,
}

impl From<SourceFilterDescriptor> for SourceFilterType {
    fn from(d: SourceFilterDescriptor) -> Self {
        let filter_type = match d.kind {
            FilterFieldKind::Text => "Text",
            FilterFieldKind::Select => "Select",
            FilterFieldKind::MultiSelect => "Group",
            FilterFieldKind::TriState => "TriState",
            FilterFieldKind::Sort => "Sort",
            FilterFieldKind::Check => "CheckBox",
        }
        .to_owned();
        Self {
            id: d.id,
            name: d.name,
            filter_type,
            options: d.options.into_iter().map(|o| o.label).collect(),
            default_value: d.default_value.to_string(),
        }
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SourcePreferenceType {
    pub(crate) key: String,
    pub(crate) value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct SettingsType {
    pub(crate) ip: String,
    pub(crate) port: i32,
    pub(crate) socks_proxy_enabled: bool,
    pub(crate) socks_proxy_host: String,
    pub(crate) socks_proxy_port: String,
    #[graphql(name = "webUIFlavor")]
    #[serde(rename = "webUIFlavor")]
    pub(crate) web_ui_flavor: String,
    pub(crate) initial_open_in_browser_enabled: bool,
    #[graphql(name = "webUIInterface")]
    #[serde(rename = "webUIInterface")]
    pub(crate) web_ui_interface: String,
    #[graphql(name = "webUIChannel")]
    #[serde(rename = "webUIChannel")]
    pub(crate) web_ui_channel: String,
    #[graphql(name = "webUIUpdateCheckInterval")]
    #[serde(rename = "webUIUpdateCheckInterval")]
    pub(crate) web_ui_update_check_interval: f64,
    pub(crate) download_as_cbz: bool,
    pub(crate) downloads_path: String,
    pub(crate) auto_download_new_chapters: bool,
    pub(crate) exclude_entry_with_unread_chapters: bool,
    pub(crate) auto_download_new_chapters_limit: i32,
    pub(crate) basic_auth_enabled: bool,
    pub(crate) basic_auth_username: String,
    pub(crate) extension_repos: Vec<String>,
    pub(crate) max_sources_in_parallel: i32,
    pub(crate) local_source_path: String,
    pub(crate) flare_solverr_enabled: bool,
    pub(crate) flare_solverr_url: String,
    pub(crate) flare_solverr_timeout: i32,
    pub(crate) backup_path: String,
    pub(crate) backup_time: String,
    pub(crate) backup_interval: i32,
    #[graphql(name = "backupTTL")]
    #[serde(rename = "backupTTL")]
    pub(crate) backup_ttl: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, InputObject)]
#[graphql(rename_fields = "camelCase")]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct PartialSettingsType {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) port: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) socks_proxy_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) socks_proxy_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) socks_proxy_port: Option<String>,
    #[graphql(name = "webUIFlavor")]
    #[serde(rename = "webUIFlavor", skip_serializing_if = "Option::is_none")]
    pub(crate) web_ui_flavor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) initial_open_in_browser_enabled: Option<bool>,
    #[graphql(name = "webUIInterface")]
    #[serde(rename = "webUIInterface", skip_serializing_if = "Option::is_none")]
    pub(crate) web_ui_interface: Option<String>,
    #[graphql(name = "webUIChannel")]
    #[serde(rename = "webUIChannel", skip_serializing_if = "Option::is_none")]
    pub(crate) web_ui_channel: Option<String>,
    #[graphql(name = "webUIUpdateCheckInterval")]
    #[serde(
        rename = "webUIUpdateCheckInterval",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) web_ui_update_check_interval: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) download_as_cbz: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) downloads_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_download_new_chapters: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exclude_entry_with_unread_chapters: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_download_new_chapters_limit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) basic_auth_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) basic_auth_username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) extension_repos: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_sources_in_parallel: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) local_source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) flare_solverr_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) flare_solverr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) flare_solverr_timeout: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) backup_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) backup_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) backup_interval: Option<i32>,
    #[graphql(name = "backupTTL")]
    #[serde(rename = "backupTTL", skip_serializing_if = "Option::is_none")]
    pub(crate) backup_ttl: Option<i32>,
}

impl Default for SettingsType {
    fn default() -> Self {
        Self {
            ip: "127.0.0.1".to_owned(),
            port: 4567,
            socks_proxy_enabled: false,
            socks_proxy_host: String::new(),
            socks_proxy_port: String::new(),
            web_ui_flavor: "WebUI".to_owned(),
            initial_open_in_browser_enabled: false,
            web_ui_interface: "browser".to_owned(),
            web_ui_channel: "stable".to_owned(),
            web_ui_update_check_interval: 0.0,
            download_as_cbz: true,
            downloads_path: "./data/downloads".to_owned(),
            auto_download_new_chapters: false,
            exclude_entry_with_unread_chapters: false,
            auto_download_new_chapters_limit: 0,
            basic_auth_enabled: false,
            basic_auth_username: String::new(),
            extension_repos: Vec::new(),
            max_sources_in_parallel: 4,
            local_source_path: "./data/local".to_owned(),
            flare_solverr_enabled: false,
            flare_solverr_url: String::new(),
            flare_solverr_timeout: 60,
            backup_path: "./data/backups".to_owned(),
            backup_time: "00:00".to_owned(),
            backup_interval: 1,
            backup_ttl: 7,
        }
    }
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SetSettingsInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) settings: PartialSettingsType,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SetSettingsPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) settings: SettingsType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SetGlobalMetaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) meta: MetaPairInput,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct MetaPairInput {
    pub(crate) key: String,
    pub(crate) value: String,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct DeleteGlobalMetaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) key: String,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct GlobalMetaPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) meta: Option<MetaType>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SetEntityMetaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
    pub(crate) key: String,
    pub(crate) value: String,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct DeleteEntityMetaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: i32,
    pub(crate) key: String,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SetSourceMetaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) source_id: LongString,
    pub(crate) key: String,
    pub(crate) value: String,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct DeleteSourceMetaInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) source_id: LongString,
    pub(crate) key: String,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct SourceMetaPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) source: SourceType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateSourcePreferenceInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) source: LongString,
    pub(crate) key: String,
    pub(crate) value: serde_json::Value,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateSourcePreferencePayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) source: SourceType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct InstallExternalExtensionInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) extension_file_base64: Option<String>,
    pub(crate) download_url: Option<String>,
    pub(crate) driver_kind: Option<String>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateExtensionInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) id: String,
    pub(crate) install: Option<bool>,
    pub(crate) uninstall: Option<bool>,
    pub(crate) update: Option<bool>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct UpdateExtensionPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) extension: Option<ExtensionType>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct RestoreBackupInput {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) backup_base64: String,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub(crate) struct RestoreBackupPayload {
    pub(crate) client_mutation_id: Option<String>,
    pub(crate) mangas_restored: usize,
    pub(crate) chapters_merged: usize,
    pub(crate) categories_restored: usize,
    pub(crate) missing_sources: Vec<String>,
}

pub(crate) async fn load_meta_vec(
    engine: &AppEngine,
    kind: &str,
    id: i64,
) -> GqlResult<Vec<MetaType>> {
    let pairs = engine
        .list_entity_meta(kind, id)
        .await
        .map_err(|e| async_graphql::Error::new(e.to_string()))?;
    Ok(pairs
        .into_iter()
        .map(|(key, value)| MetaType { key, value })
        .collect())
}
