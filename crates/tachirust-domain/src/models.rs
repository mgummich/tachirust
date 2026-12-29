use std::collections::BTreeMap;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::ids::{CategoryId, ChapterId, DownloadJobId, MangaId, SourceNumericId, SourceSlug};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    Local,
    Native,
    Declarative,
    WasmWit,
    WasmAix,
}

impl DriverKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Native => "native",
            Self::Declarative => "declarative",
            Self::WasmWit => "wasm_wit",
            Self::WasmAix => "wasm_aix",
        }
    }

    #[must_use]
    pub fn from_db(raw: &str) -> Self {
        match raw {
            "local" => Self::Local,
            "declarative" => Self::Declarative,
            "wasm_wit" => Self::WasmWit,
            "wasm_aix" => Self::WasmAix,
            _ => Self::Native,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentRating {
    Safe = 0,
    Suggestive = 1,
    Nsfw = 2,
}

impl ContentRating {
    #[must_use]
    pub const fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::Suggestive,
            2 => Self::Nsfw,
            _ => Self::Safe,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceDescriptor {
    pub slug: SourceSlug,
    pub numeric_id: SourceNumericId,
    pub driver_kind: DriverKind,
    pub name: String,
    pub lang: String,
    pub version: u32,
    pub base_url: Option<String>,
    pub content_rating: ContentRating,
    pub supports_latest: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListingKind {
    Popular,
    Latest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterValue {
    pub id: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterFieldKind {
    Text,
    Select,
    MultiSelect,
    TriState,
    Sort,
    Check,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceFilterDescriptor {
    pub id: String,
    pub name: String,
    pub kind: FilterFieldKind,
    #[serde(default)]
    pub options: Vec<FilterOption>,
    #[serde(default)]
    pub default_value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepUrlMatch {
    pub source_slug: SourceSlug,
    pub manga_key: String,
    pub chapter_key: Option<String>,
    pub manga: Option<Manga>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationStatus {
    Unknown = 0,
    Ongoing = 1,
    Completed = 2,
    Licensed = 3,
    PublishingFinished = 4,
    Cancelled = 5,
    OnHiatus = 6,
}

impl PublicationStatus {
    #[must_use]
    pub const fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::Ongoing,
            2 => Self::Completed,
            3 => Self::Licensed,
            4 => Self::PublishingFinished,
            5 => Self::Cancelled,
            6 => Self::OnHiatus,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStrategy {
    AlwaysUpdate = 0,
    OnlyFetchOnce = 1,
}

impl UpdateStrategy {
    #[must_use]
    pub const fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::OnlyFetchOnce,
            _ => Self::AlwaysUpdate,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaSummary {
    pub source_key: String,
    pub title: String,
    pub cover_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaPage {
    pub entries: Vec<MangaSummary>,
    pub has_next_page: bool,
}

const fn default_one_u32() -> u32 {
    1
}

const fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalSearchRequest {
    #[serde(alias = "q")]
    pub query: String,
    #[serde(default = "default_one_u32")]
    pub page: u32,
    #[serde(default)]
    pub source_slugs: Vec<String>,
    #[serde(default = "default_true_bool")]
    pub include_nsfw: bool,
    pub per_source_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceSearchOutcome {
    pub source: SourceDescriptor,
    pub entries: Vec<MangaSummary>,
    pub has_next_page: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalSearchResponse {
    pub query: String,
    pub page: u32,
    pub total_entries: usize,
    pub succeeded_sources: usize,
    pub failed_sources: usize,
    pub results: Vec<SourceSearchOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaDetails {
    pub source_key: String,
    pub title: String,
    pub author: Option<String>,
    pub artist: Option<String>,
    pub description: Option<String>,
    pub genres: Vec<String>,
    pub status: PublicationStatus,
    pub cover_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manga {
    pub id: MangaId,
    pub source_slug: SourceSlug,
    pub source_numeric_id: SourceNumericId,
    pub source_key: String,
    pub title: String,
    pub author: Option<String>,
    pub artist: Option<String>,
    pub description: Option<String>,
    pub genres: Vec<String>,
    pub status: PublicationStatus,
    pub cover_url: Option<String>,
    pub has_custom_cover: bool,
    pub in_library: bool,
    pub in_library_at: Option<i64>,
    pub update_strategy: UpdateStrategy,
    pub reader_flags: i64,
    pub chapter_flags: i64,
    pub details_initialized: bool,
    pub chapters_last_fetched_at: Option<i64>,
    pub updated_at: i64,
    pub unread_count: i64,
    pub downloaded_count: i64,
    pub chapter_count: i64,
    pub category_ids: Vec<CategoryId>,
    pub scanlator_filter: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MangaSortField {
    #[default]
    Title,
    UnreadCount,
    LastRead,
    LatestUpload,
    DateAdded,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MangaFilter {
    pub in_library: Option<bool>,
    pub query: Option<String>,
    pub category_id: Option<i64>,
    #[serde(default)]
    pub unread_only: bool,
    #[serde(default)]
    pub downloaded_only: bool,
    pub status: Option<PublicationStatus>,
    #[serde(default)]
    pub tracked_only: bool,
    pub sort_by: Option<MangaSortField>,
    #[serde(default)]
    pub sort_desc: bool,
    /// Maximum number of records to return (`None` returns the full unpaginated result set).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Keyset cursor: resume strictly after this `MangaId` in the active sort order.
    #[serde(default)]
    pub after_id: Option<MangaId>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MangaPatch {
    pub in_library: Option<bool>,
    pub update_strategy: Option<UpdateStrategy>,
    pub reader_flags: Option<i64>,
    pub chapter_flags: Option<i64>,
    pub scanlator_filter: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteChapter {
    pub source_key: String,
    pub url: Option<String>,
    pub title: String,
    pub chapter_number: Option<f64>,
    pub volume_number: Option<f64>,
    pub scanlator: Option<String>,
    pub uploaded_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chapter {
    pub id: ChapterId,
    pub manga_id: MangaId,
    pub source_key: String,
    pub url: Option<String>,
    pub title: String,
    pub chapter_number: Option<f64>,
    pub volume_number: Option<f64>,
    pub source_order: i64,
    pub scanlator: Option<String>,
    pub uploaded_at: Option<i64>,
    pub fetched_at: i64,
    pub page_count: Option<u32>,
    pub is_read: bool,
    pub last_page_read: u32,
    pub last_read_at: Option<i64>,
    pub is_bookmarked: bool,
    pub is_downloaded: bool,
    pub archive_rel_path: Option<String>,
    pub archive_size_bytes: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChapterPatch {
    pub is_read: Option<bool>,
    pub last_page_read: Option<u32>,
    pub is_bookmarked: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Category {
    pub id: CategoryId,
    pub name: String,
    pub sort_order: i64,
    pub is_default: bool,
    pub include_update: bool,
    pub auto_download: bool,
    pub manga_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateCategory {
    pub name: String,
    pub is_default: bool,
    pub include_update: bool,
    pub auto_download: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CategoryPatch {
    pub name: Option<String>,
    pub sort_order: Option<i64>,
    pub is_default: Option<bool>,
    pub include_update: Option<bool>,
    pub auto_download: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageRef {
    pub index: u32,
    /// Either a remote HTTP(S) URL or a local source relative locator.
    pub locator: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ImageRequest {
    pub locator: String,
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct MediaPayload {
    pub bytes: Bytes,
    pub content_type: String,
    pub etag: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    Queued,
    Downloading,
    Packaging,
    Failed,
}

impl DownloadState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Packaging => "packaging",
            Self::Failed => "failed",
        }
    }

    #[must_use]
    pub fn from_db(raw: &str) -> Self {
        match raw {
            "downloading" => Self::Downloading,
            "packaging" => Self::Packaging,
            "failed" => Self::Failed,
            _ => Self::Queued,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJob {
    pub id: DownloadJobId,
    pub chapter_id: ChapterId,
    pub manga_id: MangaId,
    pub manga_title: String,
    pub chapter_title: String,
    pub priority: i64,
    pub state: DownloadState,
    pub pages_total: Option<u32>,
    pub pages_done: u32,
    pub retry_count: u32,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRepo {
    pub url: String,
    pub name: String,
    pub etag: Option<String>,
    pub last_synced_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemotePluginEntry {
    pub slug: SourceSlug,
    pub name: String,
    pub lang: String,
    pub version: u32,
    pub driver_kind: DriverKind,
    pub content_rating: ContentRating,
    pub download_url: String,
    pub sha256: Option<String>,
    pub base_url: Option<String>,
    pub repo_url: String,
    pub installed_version: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputImageFormat {
    Webp,
    Jpeg,
    Png,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageTransform {
    pub max_width: Option<u32>,
    pub format: Option<OutputImageFormat>,
}

impl ImageTransform {
    #[must_use]
    pub const fn is_identity(self) -> bool {
        self.max_width.is_none() && self.format.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerAccountInfo {
    pub tracker_id: String,
    pub name: String,
    pub sync_id: i32,
    pub connected: bool,
    pub username: Option<String>,
    pub oauth_supported: bool,
    pub has_refresh_token: bool,
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerTokenRecord {
    pub tracker_id: String,
    pub username: Option<String>,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthAuthorizeRequest {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub redirect_uri: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthAuthorizeResponse {
    pub tracker_id: String,
    pub authorize_url: String,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerSearchItem {
    pub remote_id: String,
    pub title: String,
    pub total_chapters: i32,
    pub status_label: Option<String>,
    pub remote_url: Option<String>,
    pub synopsis: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaTrack {
    pub id: i64,
    pub manga_id: MangaId,
    pub tracker_id: String,
    pub remote_id: String,
    pub remote_url: Option<String>,
    pub title: String,
    pub last_chapter_read: f64,
    pub total_chapters: i32,
    pub status: i32,
    pub score: f64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub sync_pending: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertMangaTrack {
    pub tracker_id: String,
    pub remote_id: String,
    pub remote_url: Option<String>,
    pub title: String,
    #[serde(default)]
    pub last_chapter_read: f64,
    #[serde(default)]
    pub total_chapters: i32,
    #[serde(default)]
    pub status: i32,
    #[serde(default)]
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupFileInfo {
    pub filename: String,
    pub size_bytes: u64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnmappedBackupSource {
    pub numeric_id: SourceNumericId,
    pub name: String,
    pub manga_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupImportReport {
    pub categories_restored: usize,
    pub mangas_restored: usize,
    pub chapters_merged: usize,
    pub tracks_restored: usize,
    pub unmapped_sources: Vec<UnmappedBackupSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdaterStatus {
    pub running: bool,
    pub total: usize,
    pub completed: usize,
    pub new_chapters_found: usize,
    pub last_finished_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadingHistoryEntry {
    pub chapter_id: ChapterId,
    pub manga_id: MangaId,
    pub manga_title: String,
    pub chapter_title: String,
    pub chapter_number: Option<f64>,
    pub last_page_read: u32,
    pub page_count: Option<u32>,
    pub is_read: bool,
    pub last_read_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerHealth {
    pub status: &'static str,
    pub version: &'static str,
    pub registered_sources: usize,
    pub library_mangas: i64,
    pub queued_downloads: usize,
    pub downloads_paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerPullReport {
    pub manga_id: MangaId,
    pub tracks_checked: usize,
    pub tracks_updated: usize,
    pub chapters_marked_read: u64,
    pub tracks: Vec<MangaTrack>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MaintenanceVerifyOptions {
    #[serde(default)]
    pub repair: bool,
    #[serde(default = "default_true_bool")]
    pub deep_verify_archives: bool,
}

impl Default for MaintenanceVerifyOptions {
    fn default() -> Self {
        Self {
            repair: false,
            deep_verify_archives: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceVerifyReport {
    pub checked_downloaded_chapters: usize,
    pub valid_downloaded_chapters: usize,
    pub missing_or_corrupt_chapters: Vec<ChapterId>,
    pub missing_custom_covers: Vec<MangaId>,
    pub orphan_archive_files: usize,
    pub orphan_archive_bytes: u64,
    pub drifted_manga_rollups: u64,
    pub repaired: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MaintenanceGcOptions {
    #[serde(default = "default_true_bool")]
    pub remove_orphan_archives: bool,
    #[serde(default)]
    pub clear_page_cache: bool,
    #[serde(default = "default_true_bool")]
    pub prune_expired_sessions: bool,
}

impl Default for MaintenanceGcOptions {
    fn default() -> Self {
        Self {
            remove_orphan_archives: true,
            clear_page_cache: false,
            prune_expired_sessions: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceGcReport {
    pub expired_sessions_pruned: u64,
    pub orphan_archives_removed: usize,
    pub orphan_archive_bytes_freed: u64,
    pub cache_files_removed: usize,
    pub cache_bytes_freed: u64,
    pub staging_files_removed: usize,
}
