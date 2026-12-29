//! Clean-room external manga tracker connectors (AniList, MyAnimeList, Kitsu, Shikimori, MangaUpdates)
//! with two-way pull sync and non-blocking SQLite outbox progress synchronization.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use tachirust_domain::{
    DomainError, DomainResult, MangaId, MangaTrack, OAuthAuthorizeRequest, OAuthAuthorizeResponse,
    TrackerAccountInfo, TrackerPullReport, TrackerSearchItem, UpsertMangaTrack,
    unix_timestamp_secs as unix_now_secs,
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
    pub status: i32,
    pub score: f64,
    pub total_chapters: i32,
    /// Only planned so far, i.e. reading a chapter should move it to "reading".
    pub planned: bool,
}

impl RemoteProgress {
    #[must_use]
    pub const fn chapter_only(chapter: f64, planned: bool) -> Self {
        Self {
            chapter,
            status: 0,
            score: 0.0,
            total_chapters: 0,
            planned,
        }
    }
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
            Arc::new(KitsuTracker { http: http.clone() }) as Arc<dyn TrackerProvider>,
            Arc::new(ShikimoriTracker { http: http.clone() }) as Arc<dyn TrackerProvider>,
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
                oauth_supported: matches!(p.id(), "anilist" | "myanimelist" | "shikimori"),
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
            "shikimori" => {
                let mut u = url::Url::parse("https://shikimori.one/oauth/authorize")
                    .map_err(|e| DomainError::Internal(e.to_string()))?;
                {
                    let mut qp = u.query_pairs_mut();
                    qp.append_pair("client_id", client_id);
                    qp.append_pair("response_type", "code");
                    qp.append_pair("scope", "user_rates");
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
            "shikimori" => {
                let mut form = vec![
                    ("grant_type", "authorization_code".to_owned()),
                    ("client_id", session.client_id.clone()),
                    ("code", code.trim().to_owned()),
                ];
                if let Some(ref sec) = session.client_secret {
                    form.push(("client_secret", sec.clone()));
                }
                if let Some(ref redir) = session.redirect_uri {
                    form.push(("redirect_uri", redir.clone()));
                }
                http.post_form("https://shikimori.one/oauth/token", &BTreeMap::new(), &form)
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
                "shikimori" => {
                    let mut form = vec![
                        ("grant_type", "refresh_token".to_owned()),
                        ("client_id", client_id.to_owned()),
                        ("refresh_token", refresh_tok.to_owned()),
                    ];
                    if let Some(ref sec) = rec.client_secret {
                        form.push(("client_secret", sec.clone()));
                    }
                    http.post_form("https://shikimori.one/oauth/token", &BTreeMap::new(), &form)
                        .await
                }
                "kitsu" => {
                    let mut form = vec![
                        ("grant_type", "refresh_token".to_owned()),
                        ("client_id", client_id.to_owned()),
                        ("refresh_token", refresh_tok.to_owned()),
                    ];
                    if let Some(ref sec) = rec.client_secret {
                        form.push(("client_secret", sec.clone()));
                    }
                    http.post_form("https://kitsu.app/api/oauth/token", &BTreeMap::new(), &form)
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

    /// Pulls remote reading progress, status, and score for all connected trackers bound to `manga_id`,
    /// monotonically updating local `manga_tracks` and optionally marking local chapters `<= remote.chapter` read.
    pub async fn pull_manga_tracks(
        &self,
        db: &SqliteStorage,
        manga_id: MangaId,
        mark_chapters_read: bool,
    ) -> DomainResult<(TrackerPullReport, Vec<(MangaId, String, f64)>)> {
        db.ensure_manga_exists(manga_id).await?;
        let bound = db.list_manga_tracks(manga_id).await?;
        if bound.is_empty() {
            return Ok((
                TrackerPullReport {
                    manga_id,
                    tracks_checked: 0,
                    tracks_updated: 0,
                    chapters_marked_read: 0,
                    tracks: Vec::new(),
                },
                Vec::new(),
            ));
        }

        let mut tracks_checked = 0_usize;
        let mut tracks_updated = 0_usize;
        let mut max_remote_chapter = 0.0_f64;
        let mut synced_events = Vec::new();

        for track in &bound {
            let Ok(provider) = self.provider(&track.tracker_id) else {
                continue;
            };
            let Ok(token) = self.resolve_valid_token(db, &track.tracker_id).await else {
                continue;
            };

            tracks_checked += 1;
            let Some(remote) = provider.fetch_progress(&token, &track.remote_id).await? else {
                continue;
            };

            let updated = db
                .apply_pulled_track_state(
                    track.id,
                    remote.chapter,
                    remote.status,
                    remote.score,
                    remote.total_chapters,
                )
                .await?;

            if (updated.last_chapter_read - track.last_chapter_read).abs() > f64::EPSILON
                || updated.status != track.status
                || (updated.score - track.score).abs() > f64::EPSILON
                || updated.total_chapters != track.total_chapters
            {
                tracks_updated += 1;
            }
            if remote.chapter > max_remote_chapter {
                max_remote_chapter = remote.chapter;
            }
            synced_events.push((
                manga_id,
                updated.tracker_id.clone(),
                updated.last_chapter_read,
            ));
        }

        if tracks_checked == 0 {
            return Err(DomainError::Validation(
                "none of the bound trackers for this manga are currently connected".to_owned(),
            ));
        }

        let chapters_marked_read = if mark_chapters_read && max_remote_chapter > 0.0 {
            db.mark_chapters_read_up_to_number(manga_id, max_remote_chapter)
                .await?
        } else {
            0
        };

        let tracks = db.list_manga_tracks(manga_id).await?;
        Ok((
            TrackerPullReport {
                manga_id,
                tracks_checked,
                tracks_updated,
                chapters_marked_read,
                tracks,
            },
            synced_events,
        ))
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

// -----------------------------------------------------------------------------
// 4. Kitsu Connector (JSON:API Edge v1)
// -----------------------------------------------------------------------------

pub struct KitsuTracker {
    http: HardenedHttpClient,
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

// -----------------------------------------------------------------------------
// 5. Shikimori Connector (REST API v1/v2 + OAuth2)
// -----------------------------------------------------------------------------

pub struct ShikimoriTracker {
    http: HardenedHttpClient,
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
                status: 1,
                score: 9.0,
                total_chapters: 20,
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

    struct MockKitsuPullTracker {
        remote_chapter: AtomicU32,
    }

    #[async_trait]
    impl TrackerProvider for MockKitsuPullTracker {
        fn id(&self) -> &'static str {
            "kitsu"
        }
        fn name(&self) -> &'static str {
            "Kitsu"
        }
        fn sync_id(&self) -> i32 {
            3
        }
        async fn search(&self, _tok: &str, _q: &str) -> DomainResult<Vec<TrackerSearchItem>> {
            Ok(Vec::new())
        }
        async fn fetch_progress(
            &self,
            _tok: &str,
            _remote_id: &str,
        ) -> DomainResult<Option<RemoteProgress>> {
            Ok(Some(RemoteProgress {
                chapter: f64::from(self.remote_chapter.load(Ordering::SeqCst)),
                status: 2,
                score: 9.5,
                total_chapters: 10,
                planned: false,
            }))
        }
        async fn push_progress(&self, _tok: &str, _track: &MangaTrack) -> DomainResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn builtin_providers_include_kitsu_shikimori_and_pull_sync_marks_chapters_read() {
        use tachirust_domain::RemoteChapter;
        use tachirust_net::NetworkConfig;

        let Ok(dir) = tempdir() else { return };
        let Ok(db) = SqliteStorage::open(&dir.path().join("pull.sqlite"), 2).await else {
            return;
        };
        let Ok(http) = HardenedHttpClient::new(NetworkConfig::default()) else {
            return;
        };

        let builtin = TrackerHub::with_builtin_providers(http);
        let accounts = builtin.list_accounts(&db).await.unwrap_or_default();
        let ids: Vec<&str> = accounts.iter().map(|a| a.tracker_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "anilist",
                "kitsu",
                "mangaupdates",
                "myanimelist",
                "shikimori"
            ]
        );
        let shiki_oauth = builtin.begin_oauth(
            "shikimori",
            &OAuthAuthorizeRequest {
                client_id: "demo-client".to_owned(),
                client_secret: Some("demo-secret".to_owned()),
                redirect_uri: Some("http://localhost:4567/cb".to_owned()),
            },
        );
        assert!(shiki_oauth.is_ok());
        if let Ok(resp) = shiki_oauth {
            assert!(
                resp.authorize_url
                    .starts_with("https://shikimori.one/oauth/authorize?")
            );
            assert!(resp.authorize_url.contains("scope=user_rates"));
        }

        // Verify two-way pull sync monotonic merge and chapter mark-read up to remote progress
        let mock_kitsu = Arc::new(MockKitsuPullTracker {
            remote_chapter: AtomicU32::new(3),
        });
        let hub = TrackerHub::from_custom(vec![mock_kitsu.clone()]);
        assert!(
            hub.connect_account(&db, "kitsu", Some("reader"), "kitsu-tok")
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
                    source_key: "pull-series".to_owned(),
                    title: "Pull Sync Saga".to_owned(),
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

        let remote_chapters: Vec<RemoteChapter> = (1..=4)
            .map(|n| RemoteChapter {
                source_key: format!("ch-{n}"),
                url: None,
                title: format!("Chapter {n}"),
                chapter_number: Some(f64::from(n)),
                volume_number: None,
                scanlator: None,
                uploaded_at: None,
            })
            .collect();
        assert!(db.sync_chapters(manga.id, &remote_chapters).await.is_ok());

        assert!(
            hub.bind_track(
                &db,
                manga.id,
                &UpsertMangaTrack {
                    tracker_id: "kitsu".to_owned(),
                    remote_id: "4242".to_owned(),
                    remote_url: None,
                    title: "Pull Sync Saga".to_owned(),
                    last_chapter_read: 0.0,
                    total_chapters: 0,
                    status: 1,
                    score: 0.0,
                },
            )
            .await
            .is_ok()
        );

        let Ok((report, events)) = hub.pull_manga_tracks(&db, manga.id, true).await else {
            panic!("pull_manga_tracks failed");
        };
        assert_eq!(report.tracks_checked, 1);
        assert_eq!(report.tracks_updated, 1);
        assert_eq!(report.chapters_marked_read, 3);
        assert_eq!(events.len(), 1);
        assert_eq!(report.tracks[0].last_chapter_read, 3.0);
        assert_eq!(report.tracks[0].status, 2);
        assert_eq!(report.tracks[0].score, 9.5);
        assert_eq!(report.tracks[0].total_chapters, 10);
        assert!(!report.tracks[0].sync_pending);

        let refreshed_manga = db.get_manga(manga.id).await;
        assert_eq!(refreshed_manga.map(|m| m.unread_count).ok(), Some(1));

        // Advance locally to chapter 4 -> pulling older remote (ch 3) must NOT regress local progress or clear sync_pending!
        assert_eq!(
            db.advance_tracks_for_manga(manga.id, 4.0).await.ok(),
            Some(1)
        );
        let Ok((report2, _)) = hub.pull_manga_tracks(&db, manga.id, true).await else {
            panic!("second pull_manga_tracks failed");
        };
        assert_eq!(report2.tracks[0].last_chapter_read, 4.0);
        assert!(report2.tracks[0].sync_pending);
    }
}
