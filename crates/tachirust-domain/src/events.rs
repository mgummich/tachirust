use serde::{Deserialize, Serialize};

use crate::ids::{ChapterId, DownloadJobId, MangaId, SourceSlug};
use crate::models::DriverKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", content = "data")]
pub enum DomainEvent {
    #[serde(rename = "library.updated")]
    LibraryUpdated { manga_id: MangaId, in_library: bool },
    #[serde(rename = "chapters.refreshed")]
    ChaptersRefreshed {
        manga_id: MangaId,
        total_chapters: usize,
    },
    #[serde(rename = "download.queued")]
    DownloadQueued {
        job_id: DownloadJobId,
        chapter_id: ChapterId,
    },
    #[serde(rename = "download.progress")]
    DownloadProgress {
        job_id: DownloadJobId,
        chapter_id: ChapterId,
        pages_done: u32,
        pages_total: u32,
    },
    #[serde(rename = "download.completed")]
    DownloadCompleted {
        job_id: DownloadJobId,
        chapter_id: ChapterId,
    },
    #[serde(rename = "download.failed")]
    DownloadFailed {
        job_id: DownloadJobId,
        chapter_id: ChapterId,
        error: String,
    },
    #[serde(rename = "download.queue_state")]
    DownloadQueueState { paused: bool },
    #[serde(rename = "plugin.installed")]
    PluginInstalled {
        slug: SourceSlug,
        driver_kind: DriverKind,
    },
    #[serde(rename = "plugin.removed")]
    PluginRemoved { slug: SourceSlug },
}

impl DomainEvent {
    #[must_use]
    pub const fn event_name(&self) -> &'static str {
        match self {
            Self::LibraryUpdated { .. } => "library.updated",
            Self::ChaptersRefreshed { .. } => "chapters.refreshed",
            Self::DownloadQueued { .. } => "download.queued",
            Self::DownloadProgress { .. } => "download.progress",
            Self::DownloadCompleted { .. } => "download.completed",
            Self::DownloadFailed { .. } => "download.failed",
            Self::DownloadQueueState { .. } => "download.queue_state",
            Self::PluginInstalled { .. } => "plugin.installed",
            Self::PluginRemoved { .. } => "plugin.removed",
        }
    }
}
