//! Clean-room external manga tracker connectors (AniList, MyAnimeList, Kitsu, Shikimori, MangaUpdates)
//! with two-way pull sync and non-blocking SQLite outbox progress synchronization.

mod anilist;
mod kitsu;
mod mangaupdates;
mod myanimelist;
mod shikimori;

pub use anilist::AniListTracker;
pub use kitsu::KitsuTracker;
pub use mangaupdates::MangaUpdatesTracker;
pub use myanimelist::MyAnimeListTracker;
pub use shikimori::ShikimoriTracker;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tracing::{info, warn};

use tachirust_domain::{
    DomainError, DomainResult, MangaId, MangaTrack, OAuthAuthorizeRequest, OAuthAuthorizeResponse,
    TrackerAccountInfo, TrackerPullReport, TrackerSearchItem, TrackerTokenRecord, UpsertMangaTrack,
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
    /// Trackers accept a refresh token once, so two refreshes at the same time log the user out.
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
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
            refresh_lock: Arc::default(),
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
            refresh_lock: Arc::default(),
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
        let rec = load_token(db, tracker_id).await?;
        if !needs_refresh(&rec) {
            return Ok(rec.access_token);
        }

        // Read again: whoever held the lock before may have refreshed already.
        let _refreshing = self.refresh_lock.lock().await;
        let rec = load_token(db, tracker_id).await?;
        if needs_refresh(&rec)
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

async fn load_token(db: &SqliteStorage, tracker_id: &str) -> DomainResult<TrackerTokenRecord> {
    db.get_tracker_token_record(tracker_id).await?.ok_or_else(|| {
        DomainError::Validation(format!(
            "tracker '{tracker_id}' is not connected; configure an access token or OAuth2 login first"
        ))
    })
}

fn needs_refresh(rec: &TrackerTokenRecord) -> bool {
    rec.expires_at
        .is_some_and(|exp| exp <= unix_now_secs() + 300)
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

pub(crate) fn bearer_headers(token: &str) -> BTreeMap<String, String> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use tachirust_domain::{
        ContentRating, DriverKind, MangaDetails, PublicationStatus, RemoteChapter,
        SourceDescriptor, SourceSlug,
    };
    use tachirust_net::NetworkConfig;
    use tempfile::tempdir;

    #[tokio::test]
    async fn waiting_for_a_token_refresh_uses_its_result() -> DomainResult<()> {
        let dir = tempdir().map_err(|e| DomainError::Internal(e.to_string()))?;
        let db = SqliteStorage::open(&dir.path().join("t.sqlite"), 1).await?;
        let login = |access_token, expires_at| UpsertTrackerToken {
            tracker_id: "anilist",
            username: None,
            access_token,
            refresh_token: Some("used-once"),
            expires_at: Some(expires_at),
            client_id: Some("id"),
            client_secret: None,
        };
        db.upsert_tracker_oauth_tokens(&login("expired", 1)).await?;

        let hub = TrackerHub::from_custom(Vec::new());
        let refreshing = hub.refresh_lock.lock().await;
        let mut waiting = std::pin::pin!(hub.resolve_valid_token(&db, "anilist"));
        let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut waiting).await;
        assert!(early.is_err(), "must wait for the running refresh");

        db.upsert_tracker_oauth_tokens(&login("fresh", unix_now_secs() + 3600))
            .await?;
        drop(refreshing);
        assert_eq!(waiting.await?, "fresh");
        Ok(())
    }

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
        let Ok(dir) = tempdir() else {
            panic!("test setup failed: dir")
        };
        let Ok(db) = SqliteStorage::open(&dir.path().join("trk.sqlite"), 2).await else {
            panic!("test setup failed: db")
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
            panic!("test setup failed: slug")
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
            panic!("test setup failed: manga")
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
        let Ok(dir) = tempdir() else {
            panic!("test setup failed: dir")
        };
        let Ok(db) = SqliteStorage::open(&dir.path().join("pull.sqlite"), 2).await else {
            panic!("test setup failed: db")
        };
        let Ok(http) = HardenedHttpClient::new(NetworkConfig::default()) else {
            panic!("test setup failed: http")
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

        let mock_kitsu = Arc::new(MockKitsuPullTracker {
            remote_chapter: AtomicU32::new(3),
        });
        let hub = TrackerHub::from_custom(vec![mock_kitsu]);
        assert!(
            hub.connect_account(&db, "kitsu", Some("reader"), "kitsu-tok")
                .await
                .is_ok()
        );

        let Ok(slug) = SourceSlug::parse("local") else {
            panic!("test setup failed: slug")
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
            panic!("test setup failed: manga")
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
                    status: 0,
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

        assert_eq!(
            db.advance_tracks_for_manga(manga.id, 4.0).await.ok(),
            Some(1)
        );
        let Ok((report2, _)) = hub.pull_manga_tracks(&db, manga.id, true).await else {
            panic!("second pull_manga_tracks failed");
        };
        assert_eq!(report2.tracks[0].last_chapter_read, 4.0);
        assert!(report2.tracks[0].sync_pending);

        // A new score that is not pushed yet survives a pull of the old remote score.
        let rescored = UpsertMangaTrack {
            tracker_id: "kitsu".to_owned(),
            remote_id: "4242".to_owned(),
            remote_url: None,
            title: "Pull Sync Saga".to_owned(),
            last_chapter_read: 0.0,
            total_chapters: 0,
            status: 0,
            score: 7.0,
        };
        assert!(hub.bind_track(&db, manga.id, &rescored).await.is_ok());
        let Ok((report3, _)) = hub.pull_manga_tracks(&db, manga.id, true).await else {
            panic!("third pull_manga_tracks failed");
        };
        assert_eq!(report3.tracks[0].score, 7.0);
        assert!(report3.tracks[0].sync_pending);
    }
}
