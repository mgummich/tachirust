use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use tachirust_domain::{DomainError, DomainResult, MangaTrack, TrackerSearchItem};
use tachirust_net::HardenedHttpClient;

use crate::{RemoteProgress, TrackerProvider, bearer_headers};

pub struct KitsuTracker {
    pub(crate) http: HardenedHttpClient,
}

impl KitsuTracker {
    fn jsonapi_headers(token: &str) -> BTreeMap<String, String> {
        let mut h = bearer_headers(token);
        h.insert("Accept".to_owned(), "application/vnd.api+json".to_owned());
        h.insert(
            "Content-Type".to_owned(),
            "application/vnd.api+json".to_owned(),
        );
        h
    }

    async fn resolve_self_user_id(&self, access_token: &str) -> DomainResult<String> {
        let resp: KitsuListResp<KitsuIdNode> = self
            .http
            .get_json(
                "https://kitsu.app/api/edge/users?filter[self]=true&fields[users]=id",
                &Self::jsonapi_headers(access_token),
            )
            .await?;
        resp.data.into_iter().next().map(|u| u.id).ok_or_else(|| {
            DomainError::Validation("Kitsu access token resolved no user".to_owned())
        })
    }

    async fn fetch_library_entry(
        &self,
        access_token: &str,
        user_id: &str,
        manga_id: i64,
    ) -> DomainResult<Option<(String, RemoteProgress)>> {
        let url = format!(
            "https://kitsu.app/api/edge/library-entries?filter[user_id]={}&filter[manga_id]={manga_id}&page[limit]=1",
            url::form_urlencoded::byte_serialize(user_id.as_bytes()).collect::<String>()
        );
        let resp: KitsuListResp<KitsuLibraryEntryNode> = self
            .http
            .get_json(&url, &Self::jsonapi_headers(access_token))
            .await?;
        Ok(resp.data.into_iter().next().map(|entry| {
            let status_code = match entry.attributes.status.as_deref() {
                Some("current") => 1,
                Some("completed") => 2,
                Some("on_hold") => 3,
                Some("dropped") => 4,
                Some("planned") => 5,
                _ => 0,
            };
            let score = entry
                .attributes
                .rating_twenty
                .filter(|&r| r > 0)
                .map_or(0.0, |r| f64::from(r) / 2.0);
            (
                entry.id,
                RemoteProgress {
                    chapter: f64::from(entry.attributes.progress.unwrap_or(0)),
                    status: status_code,
                    score,
                    total_chapters: 0,
                    planned: status_code == 5,
                },
            )
        }))
    }
}

#[async_trait]
impl TrackerProvider for KitsuTracker {
    fn id(&self) -> &'static str {
        "kitsu"
    }
    fn name(&self) -> &'static str {
        "Kitsu"
    }
    fn sync_id(&self) -> i32 {
        3
    }

    async fn search(
        &self,
        access_token: &str,
        query: &str,
    ) -> DomainResult<Vec<TrackerSearchItem>> {
        let encoded_q: String =
            url::form_urlencoded::byte_serialize(query.trim().as_bytes()).collect();
        let url =
            format!("https://kitsu.app/api/edge/manga?filter[text]={encoded_q}&page[limit]=10");
        let resp: KitsuListResp<KitsuMangaNode> = self
            .http
            .get_json(&url, &Self::jsonapi_headers(access_token))
            .await?;

        Ok(resp
            .data
            .into_iter()
            .map(|node| {
                let attrs = node.attributes;
                let title = attrs
                    .canonical_title
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| node.id.clone());
                let slug_or_id = attrs
                    .slug
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| node.id.clone());
                TrackerSearchItem {
                    remote_id: node.id,
                    title,
                    total_chapters: attrs.chapter_count.unwrap_or(0),
                    status_label: attrs.status,
                    remote_url: Some(format!("https://kitsu.app/manga/{slug_or_id}")),
                    synopsis: attrs.synopsis,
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
            DomainError::Validation(format!("invalid Kitsu numeric manga ID '{remote_id}'"))
        })?;
        let user_id = self.resolve_self_user_id(access_token).await?;
        Ok(self
            .fetch_library_entry(access_token, &user_id, manga_id)
            .await?
            .map(|(_, progress)| progress))
    }

    async fn push_progress(&self, access_token: &str, track: &MangaTrack) -> DomainResult<()> {
        let manga_id: i64 = track.remote_id.parse().map_err(|_| {
            DomainError::Validation(format!(
                "invalid Kitsu numeric manga ID '{}'",
                track.remote_id
            ))
        })?;
        let user_id = self.resolve_self_user_id(access_token).await?;
        let existing = self
            .fetch_library_entry(access_token, &user_id, manga_id)
            .await?;

        let progress = track.last_chapter_read.floor().max(0.0) as i32;
        let kitsu_status = match track.status {
            2 => "completed",
            3 => "on_hold",
            4 => "dropped",
            5 => "planned",
            _ => "current",
        };
        let mut attributes = json!({ "progress": progress });
        if track.status > 0 || existing.is_none() {
            attributes["status"] = json!(kitsu_status);
        }
        if track.score > 0.0 {
            let rating_twenty = (track.score.clamp(1.0, 10.0) * 2.0).round() as i32;
            attributes["ratingTwenty"] = json!(rating_twenty.clamp(2, 20));
        }

        let headers = Self::jsonapi_headers(access_token);
        if let Some((entry_id, _)) = existing {
            let url = format!("https://kitsu.app/api/edge/library-entries/{entry_id}");
            let _: serde_json::Value = self
                .http
                .patch_json(
                    &url,
                    &headers,
                    &json!({
                        "data": {
                            "id": entry_id,
                            "type": "libraryEntries",
                            "attributes": attributes,
                        }
                    }),
                )
                .await?;
        } else {
            let _: serde_json::Value = self
                .http
                .post_json(
                    "https://kitsu.app/api/edge/library-entries",
                    &headers,
                    &json!({
                        "data": {
                            "type": "libraryEntries",
                            "attributes": attributes,
                            "relationships": {
                                "user": { "data": { "type": "users", "id": user_id } },
                                "manga": { "data": { "type": "manga", "id": manga_id.to_string() } }
                            }
                        }
                    }),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct KitsuListResp<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
}
#[derive(Debug, Deserialize)]
struct KitsuIdNode {
    id: String,
}
#[derive(Debug, Deserialize)]
struct KitsuMangaNode {
    id: String,
    attributes: KitsuMangaAttrs,
}
#[derive(Debug, Deserialize)]
struct KitsuMangaAttrs {
    #[serde(rename = "canonicalTitle")]
    canonical_title: Option<String>,
    slug: Option<String>,
    #[serde(rename = "chapterCount")]
    chapter_count: Option<i32>,
    status: Option<String>,
    synopsis: Option<String>,
}
#[derive(Debug, Deserialize)]
struct KitsuLibraryEntryNode {
    id: String,
    attributes: KitsuLibraryEntryAttrs,
}
#[derive(Debug, Deserialize)]
struct KitsuLibraryEntryAttrs {
    progress: Option<i32>,
    status: Option<String>,
    #[serde(rename = "ratingTwenty")]
    rating_twenty: Option<i32>,
}
