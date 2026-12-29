use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use tachirust_domain::{DomainError, DomainResult, MangaTrack, TrackerSearchItem};
use tachirust_net::HardenedHttpClient;

use crate::{RemoteProgress, TrackerProvider, bearer_headers};

pub struct MangaUpdatesTracker {
    pub(crate) http: HardenedHttpClient,
}

#[async_trait]
impl TrackerProvider for MangaUpdatesTracker {
    fn id(&self) -> &'static str {
        "mangaupdates"
    }
    fn name(&self) -> &'static str {
        "MangaUpdates"
    }
    fn sync_id(&self) -> i32 {
        7
    }

    async fn search(
        &self,
        access_token: &str,
        query: &str,
    ) -> DomainResult<Vec<TrackerSearchItem>> {
        let resp: MuSearchResp = self
            .http
            .post_json(
                "https://api.mangaupdates.com/v1/series/search",
                &bearer_headers(access_token),
                &json!({ "search": query.trim(), "perpage": 10 }),
            )
            .await?;

        Ok(resp
            .results
            .into_iter()
            .map(|r| TrackerSearchItem {
                remote_id: r.record.series_id.to_string(),
                title: r.record.title,
                total_chapters: 0,
                status_label: None,
                remote_url: r.record.url,
                synopsis: r.record.description,
            })
            .collect())
    }

    async fn fetch_progress(
        &self,
        access_token: &str,
        remote_id: &str,
    ) -> DomainResult<Option<RemoteProgress>> {
        let series_id: i64 = remote_id.parse().map_err(|_| {
            DomainError::Validation(format!("invalid MangaUpdates series_id '{remote_id}'"))
        })?;
        let url = format!("https://api.mangaupdates.com/v1/lists/series/{series_id}");
        let resp: DomainResult<MuEntryResp> = self
            .http
            .get_json(&url, &bearer_headers(access_token))
            .await;
        match resp {
            Ok(entry) => Ok(Some(RemoteProgress::chapter_only(
                entry.status.chapter.unwrap_or(0.0),
                false,
            ))),
            // The site answers 404 for a series that is on none of the user's lists.
            Err(DomainError::Network(msg)) if msg.starts_with("HTTP 404 ") => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn push_progress(&self, access_token: &str, track: &MangaTrack) -> DomainResult<()> {
        let series_id: i64 = track.remote_id.parse().map_err(|_| {
            DomainError::Validation(format!(
                "invalid MangaUpdates series_id '{}'",
                track.remote_id
            ))
        })?;
        let ch = track.last_chapter_read.floor().max(0.0) as i32;
        let _: serde_json::Value = self
            .http
            .post_json(
                "https://api.mangaupdates.com/v1/lists/series/update",
                &bearer_headers(access_token),
                &json!([{
                    "series": { "id": series_id },
                    "status": { "chapter": ch }
                }]),
            )
            .await?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct MuEntryResp {
    status: MuEntryStatus,
}
#[derive(Debug, Deserialize)]
struct MuEntryStatus {
    chapter: Option<f64>,
}
#[derive(Debug, Deserialize)]
struct MuSearchResp {
    #[serde(default)]
    results: Vec<MuResultWrap>,
}
#[derive(Debug, Deserialize)]
struct MuResultWrap {
    record: MuRecord,
}
#[derive(Debug, Deserialize)]
struct MuRecord {
    series_id: i64,
    title: String,
    url: Option<String>,
    description: Option<String>,
}
