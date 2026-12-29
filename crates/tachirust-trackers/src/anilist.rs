use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use tachirust_domain::{DomainError, DomainResult, MangaTrack, TrackerSearchItem};
use tachirust_net::HardenedHttpClient;

use crate::{RemoteProgress, TrackerProvider, bearer_headers};

pub struct AniListTracker {
    pub(crate) http: HardenedHttpClient,
}

#[async_trait]
impl TrackerProvider for AniListTracker {
    fn id(&self) -> &'static str {
        "anilist"
    }
    fn name(&self) -> &'static str {
        "AniList"
    }
    fn sync_id(&self) -> i32 {
        2
    }

    async fn search(
        &self,
        access_token: &str,
        query: &str,
    ) -> DomainResult<Vec<TrackerSearchItem>> {
        let gql = "query ($q: String) {
            Page(page: 1, perPage: 10) {
                media(search: $q, type: MANGA) {
                    id
                    chapters
                    status
                    siteUrl
                    description(asHtml: false)
                    title { english romaji native }
                }
            }
        }";
        let resp: AniListSearchResp = self
            .http
            .post_json(
                "https://graphql.anilist.co",
                &bearer_headers(access_token),
                &json!({ "query": gql, "variables": { "q": query.trim() } }),
            )
            .await?;

        Ok(resp
            .data
            .page
            .media
            .into_iter()
            .map(|m| {
                let title = m
                    .title
                    .english
                    .or(m.title.romaji)
                    .or(m.title.native)
                    .unwrap_or_else(|| m.id.to_string());
                TrackerSearchItem {
                    remote_id: m.id.to_string(),
                    title,
                    total_chapters: m.chapters.unwrap_or(0),
                    status_label: m.status,
                    remote_url: m.site_url,
                    synopsis: m.description,
                }
            })
            .collect())
    }

    async fn fetch_progress(
        &self,
        access_token: &str,
        remote_id: &str,
    ) -> DomainResult<Option<RemoteProgress>> {
        let media_id: i64 = remote_id.parse().map_err(|_| {
            DomainError::Validation(format!("invalid AniList numeric mediaId '{remote_id}'"))
        })?;
        let gql = "query ($id: Int) {
            Media(id: $id) {
                chapters
                mediaListEntry {
                    progress
                    status
                    score(format: POINT_10_DECIMAL)
                }
            }
        }";
        let resp: AniListEntryResp = self
            .http
            .post_json(
                "https://graphql.anilist.co",
                &bearer_headers(access_token),
                &json!({ "query": gql, "variables": { "id": media_id } }),
            )
            .await?;
        let total_chapters = resp.data.media.chapters.unwrap_or(0);
        Ok(resp.data.media.entry.map(|e| {
            let status_code = match e.status.as_deref() {
                Some("CURRENT") => 1,
                Some("COMPLETED") => 2,
                Some("PAUSED") => 3,
                Some("DROPPED") => 4,
                Some("PLANNING") => 5,
                Some("REPEATING") => 6,
                _ => 0,
            };
            RemoteProgress {
                chapter: f64::from(e.progress.unwrap_or(0)),
                status: status_code,
                score: e.score.unwrap_or(0.0),
                total_chapters,
                planned: status_code == 5,
            }
        }))
    }

    async fn push_progress(&self, access_token: &str, track: &MangaTrack) -> DomainResult<()> {
        let media_id: i64 = track.remote_id.parse().map_err(|_| {
            DomainError::Validation(format!(
                "invalid AniList numeric mediaId '{}'",
                track.remote_id
            ))
        })?;
        let progress = track.last_chapter_read.floor().max(0.0) as i32;
        let status_str = match track.status {
            2 => "COMPLETED",
            3 => "PAUSED",
            4 => "DROPPED",
            5 => "PLANNING",
            6 => "REPEATING",
            _ => "CURRENT",
        };
        let mut variables = json!({ "id": media_id, "progress": progress });
        if track.status > 0 {
            variables["status"] = json!(status_str);
        }
        if track.score > 0.0 {
            variables["scoreRaw"] = json!((track.score.min(10.0) * 10.0).round() as i32);
        }

        let gql = "mutation ($id: Int, $progress: Int, $status: MediaListStatus, $scoreRaw: Int) {
            SaveMediaListEntry(mediaId: $id, progress: $progress, status: $status, scoreRaw: $scoreRaw) {
                id
                progress
            }
        }";
        let _: serde_json::Value = self
            .http
            .post_json(
                "https://graphql.anilist.co",
                &bearer_headers(access_token),
                &json!({
                    "query": gql,
                    "variables": variables,
                }),
            )
            .await?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct AniListEntryResp {
    data: AniListEntryData,
}
#[derive(Debug, Deserialize)]
struct AniListEntryData {
    #[serde(rename = "Media")]
    media: AniListEntryMedia,
}
#[derive(Debug, Deserialize)]
struct AniListEntryMedia {
    chapters: Option<i32>,
    #[serde(rename = "mediaListEntry")]
    entry: Option<AniListEntry>,
}
#[derive(Debug, Deserialize)]
struct AniListEntry {
    progress: Option<i32>,
    status: Option<String>,
    score: Option<f64>,
}
#[derive(Debug, Deserialize)]
struct AniListSearchResp {
    data: AniListPageWrap,
}
#[derive(Debug, Deserialize)]
struct AniListPageWrap {
    #[serde(rename = "Page")]
    page: AniListMediaList,
}
#[derive(Debug, Deserialize)]
struct AniListMediaList {
    #[serde(default)]
    media: Vec<AniListMedia>,
}
#[derive(Debug, Deserialize)]
struct AniListMedia {
    id: i64,
    chapters: Option<i32>,
    status: Option<String>,
    #[serde(rename = "siteUrl")]
    site_url: Option<String>,
    description: Option<String>,
    title: AniListTitle,
}
#[derive(Debug, Deserialize)]
struct AniListTitle {
    english: Option<String>,
    romaji: Option<String>,
    native: Option<String>,
}
