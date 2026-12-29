use async_trait::async_trait;
use serde::Deserialize;

use tachirust_domain::{DomainError, DomainResult, MangaTrack, TrackerSearchItem};
use tachirust_net::HardenedHttpClient;

use crate::{RemoteProgress, TrackerProvider, bearer_headers};

pub struct MyAnimeListTracker {
    pub(crate) http: HardenedHttpClient,
}

#[async_trait]
impl TrackerProvider for MyAnimeListTracker {
    fn id(&self) -> &'static str {
        "myanimelist"
    }
    fn name(&self) -> &'static str {
        "MyAnimeList"
    }
    fn sync_id(&self) -> i32 {
        1
    }

    async fn search(
        &self,
        access_token: &str,
        query: &str,
    ) -> DomainResult<Vec<TrackerSearchItem>> {
        let encoded_q: String =
            url::form_urlencoded::byte_serialize(query.trim().as_bytes()).collect();
        let url = format!(
            "https://api.myanimelist.net/v2/manga?q={encoded_q}&limit=10&fields=num_chapters,status,synopsis"
        );
        let resp: MalSearchResp = self
            .http
            .get_json(&url, &bearer_headers(access_token))
            .await?;

        Ok(resp
            .data
            .into_iter()
            .map(|item| {
                let n = item.node;
                TrackerSearchItem {
                    remote_id: n.id.to_string(),
                    title: n.title,
                    total_chapters: n.num_chapters.unwrap_or(0),
                    status_label: n.status,
                    remote_url: Some(format!("https://myanimelist.net/manga/{}", n.id)),
                    synopsis: n.synopsis,
                }
            })
            .collect())
    }

    async fn fetch_progress(
        &self,
        access_token: &str,
        remote_id: &str,
    ) -> DomainResult<Option<RemoteProgress>> {
        let mal_id: i64 = remote_id.parse().map_err(|_| {
            DomainError::Validation(format!("invalid MAL numeric ID '{remote_id}'"))
        })?;
        let url = format!(
            "https://api.myanimelist.net/v2/manga/{mal_id}?fields=num_chapters,my_list_status"
        );
        let resp: MalEntryResp = self
            .http
            .get_json(&url, &bearer_headers(access_token))
            .await?;
        let total_chapters = resp.num_chapters.unwrap_or(0);
        Ok(resp.my_list_status.map(|s| {
            let status_code = match s.status.as_deref() {
                Some("reading") => 1,
                Some("completed") => 2,
                Some("on_hold") => 3,
                Some("dropped") => 4,
                Some("plan_to_read") => 5,
                _ => 0,
            };
            RemoteProgress {
                chapter: f64::from(s.num_chapters_read),
                status: status_code,
                score: f64::from(s.score),
                total_chapters,
                planned: status_code == 5,
            }
        }))
    }

    async fn push_progress(&self, access_token: &str, track: &MangaTrack) -> DomainResult<()> {
        let mal_id: i64 = track.remote_id.parse().map_err(|_| {
            DomainError::Validation(format!("invalid MAL numeric ID '{}'", track.remote_id))
        })?;
        let chapters_read = track.last_chapter_read.floor().max(0.0) as i32;
        let mal_status = match track.status {
            2 => "completed",
            3 => "on_hold",
            4 => "dropped",
            5 => "plan_to_read",
            _ => "reading",
        };
        let mut fields = vec![("num_chapters_read", chapters_read.to_string())];
        if track.status > 0 {
            fields.push(("status", mal_status.to_owned()));
        }
        if track.score > 0.0 {
            // At least 1: MAL treats 0 as "remove my score".
            let score = track.score.round().clamp(1.0, 10.0) as i32;
            fields.push(("score", score.to_string()));
        }

        let url = format!("https://api.myanimelist.net/v2/manga/{mal_id}/my_list_status");
        let _: serde_json::Value = self
            .http
            .patch_form(&url, &bearer_headers(access_token), &fields)
            .await?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct MalEntryResp {
    num_chapters: Option<i32>,
    my_list_status: Option<MalListStatus>,
}
#[derive(Debug, Deserialize)]
struct MalListStatus {
    #[serde(default)]
    num_chapters_read: i32,
    #[serde(default)]
    score: i32,
    status: Option<String>,
}
#[derive(Debug, Deserialize)]
struct MalSearchResp {
    #[serde(default)]
    data: Vec<MalNodeWrap>,
}
#[derive(Debug, Deserialize)]
struct MalNodeWrap {
    node: MalNode,
}
#[derive(Debug, Deserialize)]
struct MalNode {
    id: i64,
    title: String,
    num_chapters: Option<i32>,
    status: Option<String>,
    synopsis: Option<String>,
}
