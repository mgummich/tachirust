use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use tachirust_domain::{DomainError, DomainResult, MangaTrack, TrackerSearchItem};
use tachirust_net::HardenedHttpClient;

use crate::{RemoteProgress, TrackerProvider, bearer_headers};

pub struct ShikimoriTracker {
    pub(crate) http: HardenedHttpClient,
}

impl ShikimoriTracker {
    async fn resolve_whoami_id(&self, access_token: &str) -> DomainResult<i64> {
        let resp: ShikimoriWhoamiResp = self
            .http
            .get_json(
                "https://shikimori.one/api/users/whoami",
                &bearer_headers(access_token),
            )
            .await?;
        Ok(resp.id)
    }

    async fn fetch_user_rate(
        &self,
        access_token: &str,
        user_id: i64,
        manga_id: i64,
    ) -> DomainResult<Option<ShikimoriUserRate>> {
        let url = format!(
            "https://shikimori.one/api/v2/user_rates?user_id={user_id}&target_id={manga_id}&target_type=Manga"
        );
        let rates: Vec<ShikimoriUserRate> = self
            .http
            .get_json(&url, &bearer_headers(access_token))
            .await?;
        Ok(rates.into_iter().next())
    }
}

#[async_trait]
impl TrackerProvider for ShikimoriTracker {
    fn id(&self) -> &'static str {
        "shikimori"
    }
    fn name(&self) -> &'static str {
        "Shikimori"
    }
    fn sync_id(&self) -> i32 {
        4
    }

    async fn search(
        &self,
        access_token: &str,
        query: &str,
    ) -> DomainResult<Vec<TrackerSearchItem>> {
        let encoded_q: String =
            url::form_urlencoded::byte_serialize(query.trim().as_bytes()).collect();
        let url = format!("https://shikimori.one/api/mangas?search={encoded_q}&limit=10");
        let items: Vec<ShikimoriMangaItem> = self
            .http
            .get_json(&url, &bearer_headers(access_token))
            .await?;

        Ok(items
            .into_iter()
            .map(|item| {
                let title = if item.name.trim().is_empty() {
                    item.russian.unwrap_or_else(|| item.id.to_string())
                } else {
                    item.name
                };
                let remote_url = item.url.map(|u| {
                    if u.starts_with("http") {
                        u
                    } else {
                        format!("https://shikimori.one{u}")
                    }
                });
                TrackerSearchItem {
                    remote_id: item.id.to_string(),
                    title,
                    total_chapters: item.chapters.unwrap_or(0),
                    status_label: item.status,
                    remote_url,
                    synopsis: None,
                }
            })
            .collect())
    }

    async fn fetch_progress(
        &self,
        access_token: &str,
        remote_id: &str,
    ) -> DomainResult<Option<RemoteProgress>> {
        let manga_id: i64 = remote_id.parse().map_err(|_| {
            DomainError::Validation(format!("invalid Shikimori numeric manga ID '{remote_id}'"))
        })?;
        let user_id = self.resolve_whoami_id(access_token).await?;
        Ok(self
            .fetch_user_rate(access_token, user_id, manga_id)
            .await?
            .map(|rate| {
                let status_code = match rate.status.as_deref() {
                    Some("watching") => 1,
                    Some("completed") => 2,
                    Some("on_hold") => 3,
                    Some("dropped") => 4,
                    Some("planned") => 5,
                    Some("rewatching") => 6,
                    _ => 0,
                };
                RemoteProgress {
                    chapter: f64::from(rate.chapters.unwrap_or(0)),
                    status: status_code,
                    score: f64::from(rate.score.unwrap_or(0)),
                    total_chapters: 0,
                    planned: status_code == 5,
                }
            }))
    }

    async fn push_progress(&self, access_token: &str, track: &MangaTrack) -> DomainResult<()> {
        let manga_id: i64 = track.remote_id.parse().map_err(|_| {
            DomainError::Validation(format!(
                "invalid Shikimori numeric manga ID '{}'",
                track.remote_id
            ))
        })?;
        let user_id = self.resolve_whoami_id(access_token).await?;
        let existing = self
            .fetch_user_rate(access_token, user_id, manga_id)
            .await?;

        let chapters = track.last_chapter_read.floor().max(0.0) as i32;
        let shiki_status = match track.status {
            2 => "completed",
            3 => "on_hold",
            4 => "dropped",
            5 => "planned",
            6 => "rewatching",
            _ => "watching",
        };
        let mut user_rate = json!({ "chapters": chapters });
        if track.status > 0 || existing.is_none() {
            user_rate["status"] = json!(shiki_status);
        }
        if track.score > 0.0 {
            user_rate["score"] = json!(track.score.round().clamp(1.0, 10.0) as i32);
        }

        let headers = bearer_headers(access_token);
        if let Some(rate) = existing {
            let url = format!("https://shikimori.one/api/v2/user_rates/{}", rate.id);
            let _: serde_json::Value = self
                .http
                .patch_json(&url, &headers, &json!({ "user_rate": user_rate }))
                .await?;
        } else {
            user_rate["user_id"] = json!(user_id);
            user_rate["target_id"] = json!(manga_id);
            user_rate["target_type"] = json!("Manga");
            let _: serde_json::Value = self
                .http
                .post_json(
                    "https://shikimori.one/api/v2/user_rates",
                    &headers,
                    &json!({ "user_rate": user_rate }),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct ShikimoriWhoamiResp {
    id: i64,
}
#[derive(Debug, Deserialize)]
struct ShikimoriMangaItem {
    id: i64,
    #[serde(default)]
    name: String,
    russian: Option<String>,
    chapters: Option<i32>,
    status: Option<String>,
    url: Option<String>,
}
#[derive(Debug, Deserialize)]
struct ShikimoriUserRate {
    id: i64,
    chapters: Option<i32>,
    score: Option<i32>,
    status: Option<String>,
}
