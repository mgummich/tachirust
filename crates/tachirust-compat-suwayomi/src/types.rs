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
    Category, Chapter, ContentRating, DownloadJob, DownloadState, DriverKind, Manga, MangaFilter,
    MangaId, PublicationStatus, RemotePluginEntry, SourceDescriptor,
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
pub enum MangaStatus {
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
pub enum IncludeOrExclude {
    Include,
    Exclude,
    Unset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum FetchSourceMangaType {
    Search,
    Popular,
    Latest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum DownloaderState {
    Started,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum DownloadItemState {
    Queued,
    Downloading,
    Finished,
    Error,
}

#[derive(Debug, Clone, Default, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct PageInfo {
    pub has_next_page: bool,
    pub has_previous_page: bool,
    pub start_cursor: Option<String>,
    pub end_cursor: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct AboutServerPayload {
    pub name: String,
    pub version: String,
    pub build_type: String,
    pub build_time: LongString,
    pub github: String,
    pub discord: String,
}

// -----------------------------------------------------------------------------
// MangaType
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, SimpleObject)]
#[graphql(complex, rename_fields = "camelCase")]
pub struct MangaType {
    pub id: i32,
    pub source_id: LongString,
    pub url: String,
    pub title: String,
    pub thumbnail_url: Option<String>,
    pub artist: Option<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub genre: Vec<String>,
    pub status: MangaStatus,
    pub in_library: bool,
    pub in_library_at: LongString,
    pub initialized: bool,
    pub unread_count: i64,
    pub download_count: i64,
    pub chapter_count: i64,
}

impl From<Manga> for MangaType {
    fn from(m: Manga) -> Self {
        let id_i32 = i32::try_from(m.id.get()).unwrap_or(i32::MAX);
        let thumb = m
            .cover_url
            .as_ref()
            .map(|_| format!("/api/v1/manga/{}/thumbnail", m.id.get()));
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
        let engine = ctx.data::<Arc<AppEngine>>()?;
        let manga = engine
            .get_manga(MangaId(i64::from(self.id)))
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let all_cats = engine
            .list_categories()
            .await
            .map_err(|e| async_graphql::Error::new(e.to_string()))?;
        let matched: Vec<Category> = all_cats
            .into_iter()
            .filter(|c| manga.category_ids.contains(&c.id))
            .collect();
        Ok(CategoryNodeList::from_vec(matched))
    }
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct MangaNodeList {
    pub nodes: Vec<MangaType>,
    pub total_count: usize,
    pub page_info: PageInfo,
}

impl MangaNodeList {
    #[must_use]
    pub fn from_vec(items: Vec<Manga>) -> Self {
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
pub struct ChapterType {
    pub id: i32,
    pub url: String,
    pub name: String,
    pub upload_date: LongString,
    pub chapter_number: f64,
    pub scanlator: Option<String>,
    pub manga_id: i32,
    pub is_read: bool,
    pub is_bookmarked: bool,
    pub is_downloaded: bool,
    pub page_count: i32,
    pub source_order: i64,
    pub last_page_read: i32,
    pub last_read_at: LongString,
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
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct ChapterNodeList {
    pub nodes: Vec<ChapterType>,
    pub total_count: usize,
    pub page_info: PageInfo,
}

impl ChapterNodeList {
    #[must_use]
    pub fn from_vec(items: Vec<Chapter>) -> Self {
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
pub struct CategoryType {
    pub id: i32,
    pub order: i64,
    pub name: String,
    pub default: bool,
    pub include_in_update: IncludeOrExclude,
    pub include_in_download: IncludeOrExclude,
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
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct CategoryNodeList {
    pub nodes: Vec<CategoryType>,
    pub total_count: usize,
    pub page_info: PageInfo,
}

impl CategoryNodeList {
    #[must_use]
    pub fn from_vec(items: Vec<Category>) -> Self {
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
pub struct SourceType {
    pub desc: SourceDescriptor,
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

    async fn icon_url(&self) -> &'static str {
        "/favicon.svg"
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
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct SourceNodeList {
    pub nodes: Vec<SourceType>,
    pub total_count: usize,
    pub page_info: PageInfo,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct ExtensionType {
    pub pkg_name: String,
    pub name: String,
    pub lang: String,
    pub version_code: i32,
    pub version_code_long: LongString,
    pub version_name: String,
    pub icon_url: String,
    pub repo: Option<String>,
    pub is_installed: bool,
    pub has_update: bool,
    pub is_obsolete: bool,
    pub is_nsfw: bool,
    pub apk_name: String,
}

impl ExtensionType {
    #[must_use]
    pub fn from_installed(d: &SourceDescriptor) -> Self {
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
            icon_url: "/favicon.svg".to_owned(),
            repo: None,
            is_installed: true,
            has_update: false,
            is_obsolete: false,
            is_nsfw: matches!(d.content_rating, ContentRating::Nsfw),
            apk_name: format!("{}.{ext}", d.slug),
        }
    }

    #[must_use]
    pub fn from_remote(r: &RemotePluginEntry) -> Self {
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
pub struct ExtensionNodeList {
    pub nodes: Vec<ExtensionType>,
    pub total_count: usize,
    pub page_info: PageInfo,
}

// -----------------------------------------------------------------------------
// DownloadStatus & DownloadType
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, SimpleObject)]
#[graphql(complex, rename_fields = "camelCase")]
pub struct DownloadType {
    pub chapter_id: i32,
    pub manga_id: i32,
    pub state: DownloadItemState,
    pub progress: f64,
    pub tries: i32,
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
pub struct DownloadStatus {
    pub state: DownloaderState,
    pub queue: Vec<DownloadType>,
}

// -----------------------------------------------------------------------------
// Query & Mutation Inputs / Payloads
// -----------------------------------------------------------------------------

#[derive(Debug, Default, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct MangaConditionInput {
    pub in_library: Option<bool>,
    pub category_id: Option<i32>,
    pub query: Option<String>,
}

#[derive(Debug, Default, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct ChapterConditionInput {
    pub manga_id: i32,
    pub is_read: Option<bool>,
    pub is_downloaded: Option<bool>,
    pub is_bookmarked: Option<bool>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchSourceMangaInput {
    pub client_mutation_id: Option<String>,
    pub source: LongString,
    #[graphql(name = "type")]
    pub kind: FetchSourceMangaType,
    pub page: i32,
    pub query: Option<String>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchSourceMangaPayload {
    pub client_mutation_id: Option<String>,
    pub mangas: Vec<MangaType>,
    pub has_next_page: bool,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchMangaInput {
    pub client_mutation_id: Option<String>,
    pub id: i32,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchMangaPayload {
    pub client_mutation_id: Option<String>,
    pub manga: MangaType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchChaptersInput {
    pub client_mutation_id: Option<String>,
    pub manga_id: i32,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchChaptersPayload {
    pub client_mutation_id: Option<String>,
    pub chapters: Vec<ChapterType>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchMangaAndChaptersPayload {
    pub client_mutation_id: Option<String>,
    pub manga: MangaType,
    pub chapters: Vec<ChapterType>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchChapterPagesInput {
    pub client_mutation_id: Option<String>,
    pub chapter_id: i32,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct FetchChapterPagesPayload {
    pub client_mutation_id: Option<String>,
    pub chapter: ChapterType,
    pub pages: Vec<String>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateMangaPatchInput {
    pub in_library: Option<bool>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateMangaInput {
    pub client_mutation_id: Option<String>,
    pub id: i32,
    pub patch: UpdateMangaPatchInput,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateMangaPayload {
    pub client_mutation_id: Option<String>,
    pub manga: MangaType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateChapterPatchInput {
    pub is_read: Option<bool>,
    pub is_bookmarked: Option<bool>,
    pub last_page_read: Option<i32>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateChapterInput {
    pub client_mutation_id: Option<String>,
    pub id: i32,
    pub patch: UpdateChapterPatchInput,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateChapterPayload {
    pub client_mutation_id: Option<String>,
    pub chapter: ChapterType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateChaptersInput {
    pub client_mutation_id: Option<String>,
    pub ids: Vec<i32>,
    pub patch: UpdateChapterPatchInput,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateChaptersPayload {
    pub client_mutation_id: Option<String>,
    pub chapters: Vec<ChapterType>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct CreateCategoryInput {
    pub client_mutation_id: Option<String>,
    pub name: String,
    pub default: Option<bool>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct CreateCategoryPayload {
    pub client_mutation_id: Option<String>,
    pub category: CategoryType,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct EnqueueChapterDownloadInput {
    pub client_mutation_id: Option<String>,
    pub id: i32,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct EnqueueChapterDownloadsInput {
    pub client_mutation_id: Option<String>,
    pub ids: Vec<i32>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct EnqueueChapterDownloadsPayload {
    pub client_mutation_id: Option<String>,
    pub download_status: DownloadStatus,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct DownloaderControlInput {
    pub client_mutation_id: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct TrackerType {
    pub id: i32,
    pub name: String,
    pub icon: &'static str,
    pub is_logged_in: bool,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct TrackerNodeList {
    pub nodes: Vec<TrackerType>,
    pub total_count: usize,
    pub page_info: PageInfo,
}

#[derive(Debug, Default, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateLibraryMangaInput {
    pub client_mutation_id: Option<String>,
    pub categories: Option<Vec<i32>>,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateLibraryStatusPayload {
    pub client_mutation_id: Option<String>,
    pub is_running: bool,
    pub total: usize,
    pub completed: usize,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct CreateBackupPayload {
    pub client_mutation_id: Option<String>,
    pub url: String,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateCategoryPatchInput {
    pub name: Option<String>,
    pub default: Option<bool>,
    pub order: Option<i64>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateCategoryInput {
    pub client_mutation_id: Option<String>,
    pub id: i32,
    pub patch: UpdateCategoryPatchInput,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct DeleteCategoryInput {
    pub client_mutation_id: Option<String>,
    pub category_id: i32,
}

#[derive(Debug, SimpleObject)]
#[graphql(rename_fields = "camelCase")]
pub struct DeleteCategoryPayload {
    pub client_mutation_id: Option<String>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateMangaCategoriesPatchInput {
    pub add_to_categories: Option<Vec<i32>>,
    pub remove_from_categories: Option<Vec<i32>>,
    pub clear_categories: Option<bool>,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct UpdateMangaCategoriesInput {
    pub client_mutation_id: Option<String>,
    pub id: i32,
    pub patch: UpdateMangaCategoriesPatchInput,
}

#[derive(Debug, InputObject)]
#[graphql(rename_fields = "camelCase")]
pub struct DeleteDownloadedChapterInput {
    pub client_mutation_id: Option<String>,
    pub id: i32,
}
