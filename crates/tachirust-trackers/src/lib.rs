//! Clean-room external manga tracker connectors (AniList, MyAnimeList, MangaUpdates)
//! with non-blocking SQLite outbox progress synchronization.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use tachirust_domain::{
    DomainError, DomainResult, MangaId, MangaTrack, OAuthAuthorizeRequest, OAuthAuthorizeResponse,
    TrackerAccountInfo, TrackerSearchItem, UpsertMangaTrack, unix_timestamp_secs as unix_now_secs,
};
use tachirust_net::HardenedHttpClient;
use tachirust_storage::{SqliteStorage, UpsertTrackerToken};

const OAUTH_STATE_TTL_SECS: i64 = 600;

#[derive(Debug, Clone)]
struct PendingOAuthSession {
    tracker_id: String,
    client_id: String,
    client_secret: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: String,
    expires_at: i64,
}

/// The user's existing list entry on the tracker site.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RemoteProgress {
    pub chapter: f64,
    /// Only planned so far, i.e. reading a chapter should move it to "reading".
    pub planned: bool,
}

#[async_trait]
pub trait TrackerProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn sync_id(&self) -> i32;

    async fn search(&self, access_token: &str, query: &str)
    -> DomainResult<Vec<TrackerSearchItem>>;

    /// Reads the user's current entry; `None` when the series is not on their list yet.
    async fn fetch_progress(
        &self,
        access_token: &str,
        remote_id: &str,
    ) -> DomainResult<Option<RemoteProgress>>;

    /// Writes the entry. A `status` or `score` of 0 means "not set" and must not be sent.
    async fn push_progress(&self, access_token: &str, track: &MangaTrack) -> DomainResult<()>;
}

#[derive(Clone)]
pub struct TrackerHub {
    providers: Arc<BTreeMap<String, Arc<dyn TrackerProvider>>>,
    http: Option<HardenedHttpClient>,
    oauth_sessions: Arc<RwLock<HashMap<String, PendingOAuthSession>>>,
}

impl TrackerHub {
    #[must_use]
    pub fn with_builtin_providers(http: HardenedHttpClient) -> Self {
        let mut map: BTreeMap<String, Arc<dyn TrackerProvider>> = BTreeMap::new();
        for p in [
            Arc::new(AniListTracker { http: http.clone() }) as Arc<dyn TrackerProvider>,
            Arc::new(MyAnimeListTracker { http: http.clone() }) as Arc<dyn TrackerProvider>,
            Arc::new(MangaUpdatesTracker { http: http.clone() }) as Arc<dyn TrackerProvider>,
        ] {
            map.insert(p.id().to_owned(), p);
        }
        Self {
            providers: Arc::new(map),
            http: Some(http),
            oauth_sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    #[must_use]
    pub fn from_custom(list: Vec<Arc<dyn TrackerProvider>>) -> Self {
        let mut map = BTreeMap::new();
        for p in list {
            map.insert(p.id().to_owned(), p);
        }
        Self {
            providers: Arc::new(map),
            http: None,
            oauth_sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn provider(&self, tracker_id: &str) -> DomainResult<&Arc<dyn TrackerProvider>> {
        self.providers.get(tracker_id).ok_or_else(|| {
            DomainError::NotFound(format!("unsupported tracker provider '{tracker_id}'"))
        })
    }

    pub async fn list_accounts(&self, db: &SqliteStorage) -> DomainResult<Vec<TrackerAccountInfo>> {
        let mut out = Vec::with_capacity(self.providers.len());
        for p in self.providers.values() {
            let stored = db.get_tracker_token_record(p.id()).await?;
            out.push(TrackerAccountInfo {
                tracker_id: p.id().to_owned(),
                name: p.name().to_owned(),
                sync_id: p.sync_id(),
                connected: stored.is_some(),
                username: stored.as_ref().and_then(|r| r.username.clone()),
                oauth_supported: matches!(p.id(), "anilist" | "myanimelist"),
                has_refresh_token: stored
                    .as_ref()
                    .and_then(|r| r.refresh_token.as_ref())
                    .is_some(),
                updated_at: stored.map(|r| r.updated_at),
            });
        }
        Ok(out)
    }

    /// Generates an OAuth2 + PKCE authorization redirect URL and stores the ephemeral `state` + `code_verifier`.
    pub fn begin_oauth(
        &self,
        tracker_id: &str,
        req: &OAuthAuthorizeRequest,
    ) -> DomainResult<OAuthAuthorizeResponse> {
        let _ = self.provider(tracker_id)?;
        let client_id = req.client_id.trim();
        if client_id.is_empty() {
            return Err(DomainError::Validation(
                "OAuth2 client_id must not be empty".to_owned(),
            ));
        }

        let state = random_hex(16)?;
        // 64 hex characters satisfies RFC 7636 [43..=128] PKCE verifier length requirements.
        let code_verifier = random_hex(32)?;
        let redirect_clean = req
            .redirect_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let authorize_url = match tracker_id {
            "anilist" => {
                let mut u = url::Url::parse("https://anilist.co/api/v2/oauth/authorize")
                    .map_err(|e| DomainError::Internal(e.to_string()))?;
                {
                    let mut qp = u.query_pairs_mut();
                    qp.append_pair("client_id", client_id);
                    qp.append_pair("response_type", "code");
                    qp.append_pair("state", &state);
                    if let Some(ref redir) = redirect_clean {
                        qp.append_pair("redirect_uri", redir);
                    }
                }
                u.into()
            }
            "myanimelist" => {
                let mut u = url::Url::parse("https://myanimelist.net/v1/oauth2/authorize")
                    .map_err(|e| DomainError::Internal(e.to_string()))?;
                {
                    let mut qp = u.query_pairs_mut();
                    qp.append_pair("response_type", "code");
                    qp.append_pair("client_id", client_id);
                    qp.append_pair("code_challenge", &code_verifier);
                    // MyAnimeList's OAuth2 server only supports PKCE "plain" and rejects "S256".
                    qp.append_pair("code_challenge_method", "plain");
                    qp.append_pair("state", &state);
                    if let Some(ref redir) = redirect_clean {
                        qp.append_pair("redirect_uri", redir);
                    }
                }
                u.into()
            }
            other => {
                return Err(DomainError::Validation(format!(
                    "tracker '{other}' uses direct API token login rather than browser OAuth2"
                )));
            }
        };

        let now = unix_now_secs();
        let mut guard = self
            .oauth_sessions
            .write()
            .map_err(|_| DomainError::Internal("OAuth session lock poisoned".to_owned()))?;
        guard.retain(|_, s| s.expires_at > now);
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(
            state.clone(),
            PendingOAuthSession {
                tracker_id: tracker_id.to_owned(),
                client_id: client_id.to_owned(),
                client_secret: req
                    .client_secret
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
                redirect_uri: redirect_clean,
                code_verifier,
                expires_at: now + OAUTH_STATE_TTL_SECS,
            },
        );

        Ok(OAuthAuthorizeResponse {
            tracker_id: tracker_id.to_owned(),
            authorize_url,
            state,
        })
    }

    /// Completes an OAuth2 + PKCE callback by exchanging `code` for access/refresh tokens.
    pub async fn complete_oauth(
        &self,
        db: &SqliteStorage,
        tracker_id: &str,
        code: &str,
        state: &str,
    ) -> DomainResult<TrackerAccountInfo> {
        let _ = self.provider(tracker_id)?;
        if code.trim().is_empty() {
            return Err(DomainError::Validation(
                "OAuth2 authorization code must not be empty".to_owned(),
            ));
        }
        let now = unix_now_secs();
        let session = {
            let mut guard = self
                .oauth_sessions
                .write()
                .map_err(|_| DomainError::Internal("OAuth session lock poisoned".to_owned()))?;
            guard
                .remove(state.trim())
                .filter(|s| s.tracker_id == tracker_id && s.expires_at > now)
                .ok_or_else(|| {
                    DomainError::Validation("invalid or expired OAuth2 state token".to_owned())
                })?
        };

        let http = self.http.as_ref().ok_or_else(|| {
            DomainError::Internal("TrackerHub initialized without HTTP client".to_owned())
        })?;

        let tok: OAuthTokenResp = match tracker_id {
            "anilist" => {
                http.post_json(
                    "https://anilist.co/api/v2/oauth/token",
                    &BTreeMap::new(),
                    &json!({
                        "grant_type": "authorization_code",
                        "client_id": session.client_id,
                        "client_secret": session.client_secret,
                        "redirect_uri": session.redirect_uri,
                        "code": code.trim(),
                    }),
                )
                .await?
            }
            "myanimelist" => {
                let mut form = vec![
                    ("client_id", session.client_id.clone()),
                    ("grant_type", "authorization_code".to_owned()),
                    ("code", code.trim().to_owned()),
                    ("code_verifier", session.code_verifier.clone()),
                ];
                if let Some(ref sec) = session.client_secret {
                    form.push(("client_secret", sec.clone()));
                }
                if let Some(ref redir) = session.redirect_uri {
                    form.push(("redirect_uri", redir.clone()));
                }
                http.post_form(
                    "https://myanimelist.net/v1/oauth2/token",
                    &BTreeMap::new(),
                    &form,
                )
                .await?
            }
            other => {
                return Err(DomainError::Validation(format!(
                    "OAuth2 callback unsupported for '{other}'"
                )));
            }
        };

        let expires_at = tok
            .expires_in
            .filter(|&secs| secs > 0)
            .map(|secs| unix_now_secs().saturating_add(secs));

        db.upsert_tracker_oauth_tokens(&UpsertTrackerToken {
            tracker_id,
            username: None,
            access_token: &tok.access_token,
            refresh_token: tok.refresh_token.as_deref(),
            expires_at,
            client_id: Some(&session.client_id),
            client_secret: session.client_secret.as_deref(),
        })
        .await?;

        self.list_accounts(db)
            .await?
            .into_iter()
            .find(|a| a.tracker_id == tracker_id)
            .ok_or_else(|| DomainError::NotFound(format!("tracker '{tracker_id}' not found")))
    }

    async fn resolve_valid_token(
        &self,
        db: &SqliteStorage,
        tracker_id: &str,
    ) -> DomainResult<String> {
        let rec = db.get_tracker_token_record(tracker_id).await?.ok_or_else(|| {
            DomainError::Validation(format!(
                "tracker '{tracker_id}' is not connected; configure an access token or OAuth2 login first"
            ))
        })?;

        let now = unix_now_secs();
        let needs_refresh = rec.expires_at.is_some_and(|exp| exp <= now + 300);
        if needs_refresh
            && let (Some(http), Some(refresh_tok), Some(client_id)) = (
                self.http.as_ref(),
                rec.refresh_token.as_deref(),
                rec.client_id.as_deref(),
            )
        {
            let refresh_res: DomainResult<OAuthTokenResp> = match tracker_id {
                "myanimelist" => {
                    let mut form = vec![
                        ("client_id", client_id.to_owned()),
                        ("grant_type", "refresh_token".to_owned()),
                        ("refresh_token", refresh_tok.to_owned()),
                    ];
                    if let Some(ref sec) = rec.client_secret {
                        form.push(("client_secret", sec.clone()));
                    }
                    http.post_form(
                        "https://myanimelist.net/v1/oauth2/token",
                        &BTreeMap::new(),
                        &form,
                    )
                    .await
                }
                "anilist" => {
                    http.post_json(
                        "https://anilist.co/api/v2/oauth/token",
                        &BTreeMap::new(),
                        &json!({
                            "grant_type": "refresh_token",
                            "client_id": client_id,
                            "client_secret": rec.client_secret,
                            "refresh_token": refresh_tok,
                        }),
                    )
                    .await
                }
                _ => Err(DomainError::Validation("no refresh endpoint".to_owned())),
            };

            match refresh_res {
                Ok(fresh) => {
                    let new_exp = fresh
                        .expires_in
                        .filter(|&s| s > 0)
                        .map(|s| unix_now_secs().saturating_add(s));
                    db.upsert_tracker_oauth_tokens(&UpsertTrackerToken {
                        tracker_id,
                        username: rec.username.as_deref(),
                        access_token: &fresh.access_token,
                        refresh_token: fresh.refresh_token.as_deref().or(Some(refresh_tok)),
                        expires_at: new_exp,
                        client_id: Some(client_id),
                        client_secret: rec.client_secret.as_deref(),
                    })
                    .await?;
                    info!(tracker = %tracker_id, "automatically renewed OAuth2 tracker access token");
                    return Ok(fresh.access_token);
                }
                Err(err) => {
                    warn!(tracker = %tracker_id, error = %err, "OAuth2 token refresh failed; trying stored token");
                }
            }
        }

        Ok(rec.access_token)
    }

    pub async fn connect_account(
        &self,
        db: &SqliteStorage,
        tracker_id: &str,
        username: Option<&str>,
        access_token: &str,
    ) -> DomainResult<()> {
        let _ = self.provider(tracker_id)?;
        db.upsert_tracker_account(tracker_id, username, access_token)
            .await
    }

    pub async fn disconnect_account(
        &self,
        db: &SqliteStorage,
        tracker_id: &str,
    ) -> DomainResult<()> {
        let _ = self.provider(tracker_id)?;
        db.delete_tracker_account(tracker_id).await
    }

    pub async fn search(
        &self,
        db: &SqliteStorage,
        tracker_id: &str,
        query: &str,
    ) -> DomainResult<Vec<TrackerSearchItem>> {
        let p = self.provider(tracker_id)?;
        let token = self.resolve_valid_token(db, tracker_id).await?;
        p.search(&token, query).await
    }

    pub async fn bind_track(
        &self,
        db: &SqliteStorage,
        manga_id: MangaId,
        input: &UpsertMangaTrack,
    ) -> DomainResult<MangaTrack> {
        let _ = self.provider(&input.tracker_id)?;
        db.upsert_manga_track(manga_id, input, true).await
    }

    /// Flushes all `sync_pending = 1` tracker bindings; leaves failed rows pending for retry.
    pub async fn flush_pending_outbox(
        &self,
        db: &SqliteStorage,
    ) -> DomainResult<Vec<(MangaId, String, f64)>> {
        let pending = db.list_pending_tracks().await?;
        let mut synced = Vec::new();

        for track in pending {
            let Ok(provider) = self.provider(&track.tracker_id) else {
                continue;
            };
            let Ok(token) = self.resolve_valid_token(db, &track.tracker_id).await else {
                continue;
            };

            match push_merged(provider.as_ref(), &token, &track).await {
                Ok(chapter) => {
                    db.complete_track_sync(&track, chapter).await?;
                    synced.push((track.manga_id, track.tracker_id, chapter));
                }
                Err(err) => {
                    warn!(
                        tracker = %track.tracker_id,
                        manga_id = track.manga_id.get(),
                        error = %err,
                        "tracker progress push failed; retaining in outbox for retry"
                    );
                }
            }
        }

        Ok(synced)
    }
}

/// Pushes local progress without ever lowering what the site already has.
async fn push_merged(
    provider: &dyn TrackerProvider,
    token: &str,
    track: &MangaTrack,
) -> DomainResult<f64> {
    let remote = provider.fetch_progress(token, &track.remote_id).await?;
    let mut merged = track.clone();
    if let Some(r) = remote {
        merged.last_chapter_read = merged.last_chapter_read.max(r.chapter);
    }
    if merged.status == 0 && remote.is_none_or(|r| r.planned && merged.last_chapter_read > 0.0) {
        merged.status = 1;
    }
    provider.push_progress(token, &merged).await?;
    Ok(merged.last_chapter_read)
}

fn bearer_headers(token: &str) -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert(
        "Authorization".to_owned(),
        format!("Bearer {}", token.trim()),
    );
    h
}

#[derive(Debug, Deserialize)]
struct OAuthTokenResp {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

fn random_hex(num_bytes: usize) -> DomainResult<String> {
    let mut buf = vec![0_u8; num_bytes];
    getrandom::fill(&mut buf).map_err(|e| DomainError::Internal(format!("CSPRNG failure: {e}")))?;
    Ok(hex::encode(buf))
}

// -----------------------------------------------------------------------------
// 1. AniList Connector (GraphQL v2)
// -----------------------------------------------------------------------------

pub struct AniListTracker {
    http: HardenedHttpClient,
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
        let gql = "query ($id: Int) { Media(id: $id) { mediaListEntry { progress status } } }";
        let resp: AniListEntryResp = self
            .http
            .post_json(
                "https://graphql.anilist.co",
                &bearer_headers(access_token),
                &json!({ "query": gql, "variables": { "id": media_id } }),
            )
            .await?;
        Ok(resp.data.media.entry.map(|e| RemoteProgress {
            chapter: f64::from(e.progress.unwrap_or(0)),
            planned: e.status.as_deref() == Some("PLANNING"),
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
    #[serde(rename = "mediaListEntry")]
    entry: Option<AniListEntry>,
}
#[derive(Debug, Deserialize)]
struct AniListEntry {
    progress: Option<i32>,
    status: Option<String>,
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

// -----------------------------------------------------------------------------
// 2. MyAnimeList Connector (REST API v2)
// -----------------------------------------------------------------------------

pub struct MyAnimeListTracker {
    http: HardenedHttpClient,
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
        let url = format!("https://api.myanimelist.net/v2/manga/{mal_id}?fields=my_list_status");
        let resp: MalEntryResp = self
            .http
            .get_json(&url, &bearer_headers(access_token))
            .await?;
        Ok(resp.my_list_status.map(|s| RemoteProgress {
            chapter: f64::from(s.num_chapters_read),
            planned: s.status.as_deref() == Some("plan_to_read"),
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
    my_list_status: Option<MalListStatus>,
}
#[derive(Debug, Deserialize)]
struct MalListStatus {
    #[serde(default)]
    num_chapters_read: i32,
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

// -----------------------------------------------------------------------------
// 3. MangaUpdates Connector (REST API v1)
// -----------------------------------------------------------------------------

pub struct MangaUpdatesTracker {
    http: HardenedHttpClient,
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
            Ok(entry) => Ok(Some(RemoteProgress {
                chapter: entry.status.chapter.unwrap_or(0.0),
                planned: false,
            })),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use tachirust_domain::{
        ContentRating, DriverKind, MangaDetails, PublicationStatus, SourceDescriptor, SourceSlug,
    };
    use tempfile::tempdir;

    struct MockFlakyTracker {
        fail_next: AtomicBool,
        pushed_chapter: AtomicU32,
        remote_chapter: AtomicU32,
    }

    #[async_trait]
    impl TrackerProvider for MockFlakyTracker {
        fn id(&self) -> &'static str {
            "anilist"
        }
        fn name(&self) -> &'static str {
            "Mock AniList"
        }
        fn sync_id(&self) -> i32 {
            2
        }
        async fn search(&self, _tok: &str, _q: &str) -> DomainResult<Vec<TrackerSearchItem>> {
            Ok(vec![TrackerSearchItem {
                remote_id: "555".to_owned(),
                title: "Mock Manga".to_owned(),
                total_chapters: 20,
                status_label: None,
                remote_url: None,
                synopsis: None,
            }])
        }
        async fn fetch_progress(
            &self,
            _tok: &str,
            _remote_id: &str,
        ) -> DomainResult<Option<RemoteProgress>> {
            Ok(Some(RemoteProgress {
                chapter: f64::from(self.remote_chapter.load(Ordering::SeqCst)),
                planned: false,
            }))
        }
        async fn push_progress(&self, _tok: &str, track: &MangaTrack) -> DomainResult<()> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(DomainError::Network("transient 503".to_owned()));
            }
            self.pushed_chapter
                .store(track.last_chapter_read as u32, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn resilient_tracker_outbox_retries_after_transient_failure() {
        let Ok(dir) = tempdir() else { return };
        let Ok(db) = SqliteStorage::open(&dir.path().join("trk.sqlite"), 2).await else {
            return;
        };

        let mock = Arc::new(MockFlakyTracker {
            fail_next: AtomicBool::new(true),
            pushed_chapter: AtomicU32::new(0),
            remote_chapter: AtomicU32::new(0),
        });
        let hub = TrackerHub::from_custom(vec![mock.clone()]);

        assert!(
            hub.connect_account(&db, "anilist", Some("ferris"), "secret-token")
                .await
                .is_ok()
        );

        let Ok(slug) = SourceSlug::parse("local") else {
            return;
        };
        let src = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::Local,
            name: "Local".to_owned(),
            lang: "multi".to_owned(),
            version: 1,
            base_url: None,
            content_rating: ContentRating::Safe,
            supports_latest: true,
        };
        assert!(db.upsert_source(&src).await.is_ok());
        let Ok(manga) = db
            .upsert_manga(
                &src,
                &MangaDetails {
                    source_key: "m1".to_owned(),
                    title: "Outbox Test".to_owned(),
                    author: None,
                    artist: None,
                    description: None,
                    genres: Vec::new(),
                    status: PublicationStatus::Ongoing,
                    cover_url: None,
                },
                true,
            )
            .await
        else {
            return;
        };

        assert!(
            hub.bind_track(
                &db,
                manga.id,
                &UpsertMangaTrack {
                    tracker_id: "anilist".to_owned(),
                    remote_id: "555".to_owned(),
                    remote_url: None,
                    title: "Outbox Test".to_owned(),
                    last_chapter_read: 1.0,
                    total_chapters: 20,
                    status: 1,
                    score: 8.0,
                }
            )
            .await
            .is_ok()
        );

        assert_eq!(
            db.advance_tracks_for_manga(manga.id, 7.0).await.ok(),
            Some(1)
        );

        // 1st flush encounters transient 503 -> must NOT lose pending flag!
        let first = hub.flush_pending_outbox(&db).await.unwrap_or_default();
        assert!(first.is_empty());
        assert_eq!(
            db.list_pending_tracks().await.map(|v| v.len()).ok(),
            Some(1)
        );

        // 2nd flush succeeds -> clears sync_pending and pushes chapter 7!
        let second = hub.flush_pending_outbox(&db).await.unwrap_or_default();
        assert_eq!(second.len(), 1);
        assert_eq!(mock.pushed_chapter.load(Ordering::SeqCst), 7);
        assert_eq!(
            db.list_pending_tracks().await.map(|v| v.len()).ok(),
            Some(0)
        );

        // The site is ahead (chapter 80): the next push must not lower it, and we adopt it.
        mock.remote_chapter.store(80, Ordering::SeqCst);
        assert_eq!(
            db.advance_tracks_for_manga(manga.id, 8.0).await.ok(),
            Some(1)
        );
        assert_eq!(
            hub.flush_pending_outbox(&db).await.map(|v| v.len()).ok(),
            Some(1)
        );
        assert_eq!(mock.pushed_chapter.load(Ordering::SeqCst), 80);
        let tracks = db.list_manga_tracks(manga.id).await.unwrap_or_default();
        assert_eq!(tracks[0].last_chapter_read, 80.0);
        assert!(!tracks[0].sync_pending);
    }
}
