//! End-to-end checks for failures that once lost data, got stuck, or exposed the server.

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;

use tachirust_api::{
    ApiRouterConfig, BasicAuthCredentials, IpCidr, build_router, build_router_with_config,
};
use tachirust_domain::{
    CategoryId, ContentRating, CreateCategory, DomainError, DomainResult, DriverKind, FilterValue,
    ImageRequest, ListingKind, MaintenanceVerifyOptions, MangaDetails, MangaId, MangaPage,
    MangaSource, MediaPayload, PageRef, PublicationStatus, RemoteChapter, SourceDescriptor,
    SourceSlug,
};
use tachirust_engine::{AppEngine, EngineConfig};
use tachirust_net::{HardenedHttpClient, NetworkConfig};
use tachirust_sources::SourceRegistry;
use tachirust_storage::DataPaths;

type TestResult = Result<(), Box<dyn Error>>;

const PAGES: u32 = 20;

/// Remote source with slow answers that counts its upstream calls.
struct SlowSource {
    desc: SourceDescriptor,
    details_calls: AtomicUsize,
    page_list_calls: AtomicUsize,
    image_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl MangaSource for SlowSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.desc
    }
    async fn fetch_listing(&self, _: ListingKind, _: u32) -> DomainResult<MangaPage> {
        Err(DomainError::Validation("unused".to_owned()))
    }
    async fn search(&self, _: &str, _: &[FilterValue], _: u32) -> DomainResult<MangaPage> {
        Err(DomainError::Validation("unused".to_owned()))
    }
    async fn fetch_manga_details(&self, key: &str) -> DomainResult<MangaDetails> {
        self.details_calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(MangaDetails {
            source_key: key.to_owned(),
            title: key.to_owned(),
            author: None,
            artist: None,
            description: None,
            genres: Vec::new(),
            status: PublicationStatus::Ongoing,
            cover_url: None,
        })
    }
    async fn fetch_chapters(&self, _: &str) -> DomainResult<Vec<RemoteChapter>> {
        Ok(vec![RemoteChapter {
            source_key: "c1".to_owned(),
            url: None,
            title: "Chapter 1".to_owned(),
            chapter_number: Some(1.0),
            volume_number: None,
            scanlator: None,
            uploaded_at: None,
        }])
    }
    async fn fetch_page_list(&self, _: &str, _: &str) -> DomainResult<Vec<PageRef>> {
        self.page_list_calls.fetch_add(1, Ordering::SeqCst);
        Ok((0..PAGES)
            .map(|index| PageRef {
                index,
                locator: index.to_string(),
                headers: BTreeMap::new(),
            })
            .collect())
    }
    async fn fetch_image(&self, req: &ImageRequest) -> DomainResult<MediaPayload> {
        self.image_calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(req.locator.as_bytes());
        Ok(MediaPayload {
            bytes: png.into(),
            content_type: "image/png".to_owned(),
            etag: format!("\"{}\"", req.locator),
        })
    }
}

struct Fixture {
    engine: Arc<AppEngine>,
    source: Arc<SlowSource>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(cfg: EngineConfig) -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let paths = DataPaths::initialize(dir.path()).await?;
        let slug = SourceSlug::parse("test.slow")?;
        let source = Arc::new(SlowSource {
            desc: SourceDescriptor {
                numeric_id: slug.deterministic_numeric_id(),
                slug,
                driver_kind: DriverKind::Native,
                name: "Slow".to_owned(),
                lang: "en".to_owned(),
                version: 1,
                base_url: None,
                content_rating: ContentRating::Safe,
                supports_latest: false,
            },
            details_calls: AtomicUsize::new(0),
            page_list_calls: AtomicUsize::new(0),
            image_calls: AtomicUsize::new(0),
        });
        let registry = SourceRegistry::new();
        registry.register(source.clone())?;
        let http = HardenedHttpClient::new(NetworkConfig::default())?;
        let engine = AppEngine::start(paths, cfg, registry, http).await?;
        Ok(Self {
            engine,
            source,
            _dir: dir,
        })
    }

    async fn import(&self, key: &str) -> DomainResult<MangaId> {
        let manga = self
            .engine
            .import_from_source("test.slow", key, true)
            .await?;
        Ok(manga.id)
    }
}

async fn eventually(mut done: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..200 {
        if done().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

async fn status(app: &Router, req: Request<Body>) -> StatusCode {
    let Ok(resp) = app.clone().oneshot(req).await;
    resp.status()
}

#[tokio::test]
async fn foreign_websites_cannot_drive_the_server() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    let pause = |host: &str, origin: Option<&str>| {
        let mut req = Request::post("/api/v1/downloads/pause").header(header::HOST, host);
        if let Some(o) = origin {
            req = req.header(header::ORIGIN, o);
        }
        req.body(Body::empty())
    };
    let allowed = vec!["Manga.Example.com".to_owned()];
    let open = build_router_with_config(
        fx.engine.clone(),
        ApiRouterConfig::new().with_allowed_hosts(allowed),
    );

    for (host, origin, expected) in [
        ("localhost:4567", None, StatusCode::NO_CONTENT),
        (
            "[::1]:4567",
            Some("http://[::1]:4567"),
            StatusCode::NO_CONTENT,
        ),
        (
            "192.168.1.5:4567",
            Some("http://192.168.1.5:4567"),
            StatusCode::NO_CONTENT,
        ),
        (
            "nas.local",
            Some("https://nas.local"),
            StatusCode::NO_CONTENT,
        ),
        (
            "manga.example.com",
            Some("https://manga.example.com"),
            StatusCode::NO_CONTENT,
        ),
        // CSRF: page of another site, sandboxed page
        (
            "localhost:4567",
            Some("https://evil.example"),
            StatusCode::FORBIDDEN,
        ),
        ("localhost:4567", Some("null"), StatusCode::FORBIDDEN),
        // DNS rebinding: attacker's own domain resolves to this server
        (
            "evil.example:4567",
            Some("http://evil.example:4567"),
            StatusCode::FORBIDDEN,
        ),
        ("evil.example", None, StatusCode::FORBIDDEN),
    ] {
        let got = status(&open, pause(host, origin)?).await;
        assert_eq!(got, expected, "host {host}, origin {origin:?}");
    }

    // With credentials any host name works, but missing credentials still give 401.
    let creds = BasicAuthCredentials::new("reader", "secret");
    let locked = build_router(fx.engine.clone(), Some(creds));
    let got = status(&locked, pause("other.example", None)?).await;
    assert_eq!(got, StatusCode::UNAUTHORIZED);
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn large_uploads_reach_their_handlers() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    let id = fx.import("m").await?;
    let app = build_router(fx.engine.clone(), None);

    let mut cover = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    cover.resize(3 * 1024 * 1024, 0);
    let req = Request::put(format!("/api/v1/mangas/{id}/cover")).body(Body::from(cover))?;
    assert_eq!(status(&app, req).await, StatusCode::OK);

    let garbage = vec![0xFF_u8; 3 * 1024 * 1024];
    let req = Request::post("/api/v1/backups/import").body(Body::from(garbage))?;
    assert_eq!(status(&app, req).await, StatusCode::BAD_REQUEST);

    let json = format!(
        r#"{{"driver_kind":"wasm_wit","package_base64":"{}"}}"#,
        "A".repeat(3 * 1024 * 1024)
    );
    let req = Request::post("/api/v1/plugins/install")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json))?;
    assert_ne!(status(&app, req).await, StatusCode::PAYLOAD_TOO_LARGE);
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn library_update_finishes_after_the_client_disconnects() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    for n in 0..5 {
        fx.import(&format!("m{n}")).await?;
    }
    let app = build_router(fx.engine.clone(), None);
    let req = Request::post("/api/v1/updater/run").body(Body::empty())?;
    let cut_off = tokio::time::timeout(Duration::from_millis(30), app.oneshot(req)).await;
    assert!(cut_off.is_err(), "update must still be running here");

    let finished = eventually(async || {
        let st = fx.engine.updater_status().await;
        !st.running && st.completed == 5 && st.last_finished_at.is_some()
    });
    assert!(finished.await);
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn event_stream_ends_on_shutdown() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    let app = build_router(fx.engine.clone(), None);
    let Ok(resp) = app
        .oneshot(Request::get("/api/v1/events").body(Body::empty())?)
        .await;
    let body = tokio::spawn(resp.into_body().collect());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!body.is_finished());
    fx.engine.begin_shutdown();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), body)
            .await
            .is_ok()
    );
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn refresh_respects_removed_default_category() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    let cat = fx
        .engine
        .create_category(&CreateCategory {
            name: "Default".to_owned(),
            is_default: true,
            include_update: true,
            auto_download: false,
        })
        .await?;
    let id = fx.import("m").await?;
    assert_eq!(fx.engine.get_manga(id).await?.category_ids, [cat.id]);

    fx.engine.set_manga_categories(id, &[]).await?;
    let none: [CategoryId; 0] = [];
    let refreshed = fx.engine.refresh_manga(id).await?;
    assert_eq!(refreshed.category_ids, none);
    assert!(refreshed.in_library);
    // Importing it again is not a first-time add either.
    fx.import("m").await?;
    assert_eq!(fx.engine.get_manga(id).await?.category_ids, none);
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn cancelled_download_stops_and_stays_cancelled() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    let id = fx.import("m").await?;
    let chapter = fx.engine.list_chapters(id).await?[0].id;
    let job = fx.engine.enqueue_downloads(&[chapter]).await?[0].id;
    assert!(eventually(async || fx.source.image_calls.load(Ordering::SeqCst) > 0).await);

    // A running job must not be handed to a second worker.
    assert!(fx.engine.retry_download(job).await.is_err());
    fx.engine.cancel_download(job).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(fx.source.image_calls.load(Ordering::SeqCst) < PAGES as usize);
    assert!(!fx.engine.get_chapter(chapter).await?.is_downloaded);
    assert!(fx.engine.list_downloads().await?.is_empty());
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reading_a_chapter_asks_for_its_page_list_once() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    let id = fx.import("m").await?;
    let chapter = fx.engine.list_chapters(id).await?[0].id;
    let (a, b, c) = tokio::join!(
        fx.engine.stream_chapter_page(chapter, 0, false),
        fx.engine.stream_chapter_page(chapter, 1, false),
        fx.engine.stream_chapter_page(chapter, 2, false),
    );
    assert!(a.is_ok() && b.is_ok() && c.is_ok());
    assert_eq!(fx.source.page_list_calls.load(Ordering::SeqCst), 1);
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn delete_after_read_covers_batch_and_streaming_and_cbz_streams_fully() -> TestResult {
    let fx = Fixture::new(EngineConfig {
        delete_after_read: true,
        ..EngineConfig::default()
    })
    .await?;
    let id = fx.import("m").await?;
    let chapter = fx.engine.list_chapters(id).await?[0].id;
    let app = build_router(fx.engine.clone(), None);

    for way in ["batch", "stream"] {
        fx.engine.enqueue_downloads(&[chapter]).await?;
        let downloaded = eventually(async || {
            let ch = fx.engine.get_chapter(chapter).await;
            ch.is_ok_and(|c| c.is_downloaded)
        });
        assert!(downloaded.await, "{way}: download");
        let size = fx.engine.get_chapter(chapter).await?.archive_size_bytes;

        let uri = format!("/api/opds/v1.2/chapters/{chapter}/cbz");
        let Ok(resp) = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty())?)
            .await;
        let body = resp.into_body().collect().await?.to_bytes();
        assert_eq!(i64::try_from(body.len()).ok(), size);
        assert!(body.starts_with(b"PK"));

        if way == "batch" {
            fx.engine
                .batch_update_chapters(&[chapter], Some(true), None)
                .await?;
        } else {
            fx.engine
                .stream_chapter_page(chapter, PAGES - 1, true)
                .await?;
        }
        let after = fx.engine.get_chapter(chapter).await?;
        assert!(after.is_read && !after.is_downloaded, "{way}: delete");
    }
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn wrong_passwords_are_slowed_down() {
    let creds = BasicAuthCredentials::new("reader", "secret");
    let start = std::time::Instant::now();
    let (a, b) = tokio::join!(
        creds.login_and_issue_token("reader", "guess-1"),
        creds.login_and_issue_token("reader", "guess-2"),
    );
    assert!(a.is_err() && b.is_err());
    assert!(start.elapsed() >= Duration::from_secs(1), "one at a time");
    assert!(
        creds
            .login_and_issue_token("reader", "secret")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn wrong_passwords_are_sharded_per_client_subnet_without_blocking_other_clients() -> TestResult
{
    use axum::extract::connect_info::ConnectInfo;
    use std::net::{IpAddr, SocketAddr};

    // 1. Two distinct addresses inside the same IPv6 /64 subnet share one backoff bucket.
    let creds = BasicAuthCredentials::new("reader", "secret");
    let v6_a: IpAddr = "2001:db8:abcd:1234::1".parse()?;
    let v6_b: IpAddr = "2001:db8:abcd:1234::9999".parse()?;
    let subnet_start = std::time::Instant::now();
    let (ra, rb) = tokio::join!(
        creds.login_and_issue_token_for_client("reader", "wrong-a", Some(v6_a)),
        creds.login_and_issue_token_for_client("reader", "wrong-b", Some(v6_b)),
    );
    assert!(ra.is_err() && rb.is_err());
    assert!(
        subnet_start.elapsed() >= Duration::from_secs(1),
        "hosts within the same IPv6 /64 must share backoff serialization"
    );

    // 2. Through the HTTP router, an attacker flooding wrong logins from one IP must not stall another IP.
    let fx = Fixture::new(EngineConfig::default()).await?;
    let app = build_router(
        fx.engine.clone(),
        Some(BasicAuthCredentials::new("reader", "secret")),
    );
    let attacker_addr: SocketAddr = "198.51.100.10:50000".parse()?;
    let legit_addr: SocketAddr = "203.0.113.7:50001".parse()?;

    let mk_login = |addr: SocketAddr, pass: &str| {
        Request::post("/api/v1/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ConnectInfo(addr))
            .body(Body::from(format!(
                r#"{{"username":"reader","password":"{pass}"}}"#
            )))
    };

    let attacker_req1 = mk_login(attacker_addr, "bad-1")?;
    let attacker_req2 = mk_login(attacker_addr, "bad-2")?;
    let attacker_req3 = mk_login(attacker_addr, "bad-3")?;
    let legit_req = mk_login(legit_addr, "secret")?;

    let app_att1 = app.clone();
    let app_att2 = app.clone();
    let app_att3 = app.clone();
    let attacker_flood = tokio::spawn(async move {
        let (Ok(r1), Ok(r2), Ok(r3)) = tokio::join!(
            app_att1.oneshot(attacker_req1),
            app_att2.oneshot(attacker_req2),
            app_att3.oneshot(attacker_req3)
        );
        (r1.status(), r2.status(), r3.status())
    });

    // Give attacker tasks time to enter their per-IP backoff queue (>= 1.5s across 3 failed attempts)
    tokio::time::sleep(Duration::from_millis(60)).await;
    let Ok(legit_resp) = app.oneshot(legit_req).await;
    assert_eq!(legit_resp.status(), StatusCode::OK);
    assert!(
        !attacker_flood.is_finished(),
        "legitimate client IP must complete while attacker IP is still throttled in backoff"
    );

    let (s1, s2, s3) = attacker_flood.await?;
    assert_eq!(s1, StatusCode::UNAUTHORIZED);
    assert_eq!(s2, StatusCode::UNAUTHORIZED);
    assert_eq!(s3, StatusCode::UNAUTHORIZED);
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn trusted_proxy_extracts_rightmost_untrusted_xff_and_rejects_spoofing() -> TestResult {
    use axum::extract::connect_info::ConnectInfo;
    use std::net::SocketAddr;

    let fx = Fixture::new(EngineConfig::default()).await?;
    let trusted = vec![IpCidr::parse("127.0.0.1/32")?];
    let app = build_router_with_config(
        fx.engine.clone(),
        ApiRouterConfig::new()
            .with_auth(Some(BasicAuthCredentials::new("reader", "secret")))
            .with_embedded_ui(false)
            .with_trusted_proxies(trusted),
    );
    let proxy_peer: SocketAddr = "127.0.0.1:44300".parse()?;

    let mk_proxied_login = |xff: &str, proto: Option<&str>, pass: &str| {
        let mut builder = Request::post("/api/v1/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", xff)
            .extension(ConnectInfo(proxy_peer));
        if let Some(p) = proto {
            builder = builder.header("x-forwarded-proto", p);
        }
        builder.body(Body::from(format!(
            r#"{{"username":"reader","password":"{pass}"}}"#
        )))
    };

    // Attacker (`198.51.100.10`) rotates spoofed leftmost X-Forwarded-For values on each attempt;
    // right-to-left hop resolution pins all 3 requests to `198.51.100.10`'s backoff bucket.
    let att1 = mk_proxied_login("10.0.0.1, 198.51.100.10", None, "bad-1")?;
    let att2 = mk_proxied_login("10.0.0.2, 198.51.100.10", None, "bad-2")?;
    let att3 = mk_proxied_login("203.0.113.99, 198.51.100.10", None, "bad-3")?;
    let legit = mk_proxied_login("203.0.113.99", Some("https"), "secret")?;

    let (a1, a2, a3) = (app.clone(), app.clone(), app.clone());
    let attacker_flood = tokio::spawn(async move {
        let (Ok(r1), Ok(r2), Ok(r3)) =
            tokio::join!(a1.oneshot(att1), a2.oneshot(att2), a3.oneshot(att3));
        (r1.status(), r2.status(), r3.status())
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    let Ok(legit_resp) = app.clone().oneshot(legit).await;
    assert_eq!(legit_resp.status(), StatusCode::OK);
    let set_cookie = legit_resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        set_cookie.contains("; Secure"),
        "HTTPS reverse-proxy login must set `; Secure` cookie attribute: {set_cookie}"
    );
    assert!(
        !attacker_flood.is_finished(),
        "legitimate proxied client must succeed immediately despite attacker rotating leftmost XFF"
    );

    // Plain HTTP login omits `; Secure` so LAN HTTP deployments remain functional.
    let plain_http_req = mk_proxied_login("203.0.113.99", Some("http"), "secret")?;
    let Ok(plain_resp) = app.oneshot(plain_http_req).await;
    let plain_cookie = plain_resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(!plain_cookie.contains("; Secure"));

    let (s1, s2, s3) = attacker_flood.await?;
    assert_eq!(s1, StatusCode::UNAUTHORIZED);
    assert_eq!(s2, StatusCode::UNAUTHORIZED);
    assert_eq!(s3, StatusCode::UNAUTHORIZED);
    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn rest_and_opds_keyset_pagination_walk_library_without_duplicates_or_gaps() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    for title in ["Series C", "Series A", "Series E", "Series B", "Series D"] {
        fx.import(title).await?;
    }
    let app = build_router(fx.engine.clone(), None);

    // 1. Walk REST /api/v1/mangas via RFC 8288 Link + X-Next-Cursor + X-Has-More headers
    let mut rest_titles = Vec::new();
    let mut next_uri = Some("/api/v1/mangas?sort_by=title&limit=2".to_owned());
    let mut pages = 0_usize;
    while let Some(uri) = next_uri.take() {
        pages += 1;
        let Ok(resp) = app
            .clone()
            .oneshot(Request::get(&uri).body(Body::empty())?)
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let has_more = resp
            .headers()
            .get("x-has-more")
            .and_then(|v| v.to_str().ok())
            == Some("true");
        let link_hdr = resp
            .headers()
            .get(header::LINK)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);

        let body = resp.into_body().collect().await?.to_bytes();
        let items: Vec<serde_json::Value> = serde_json::from_slice(&body)?;
        assert!(items.len() <= 2);
        for item in &items {
            if let Some(t) = item["title"].as_str() {
                rest_titles.push(t.to_owned());
            }
        }

        if has_more {
            let raw_link = link_hdr.as_deref().unwrap_or("");
            let extracted = raw_link
                .strip_prefix('<')
                .and_then(|s| s.split_once(">; rel=\"next\""))
                .map(|(href, _)| href.to_owned());
            assert!(extracted.is_some(), "missing rel=next Link header");
            next_uri = extracted;
        } else {
            assert!(link_hdr.is_none());
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(
        rest_titles,
        vec!["Series A", "Series B", "Series C", "Series D", "Series E"]
    );

    // 2. Walk OPDS /api/opds/v1.2/library?limit=2 via Atom <link rel="next" href="..."/>
    let mut opds_titles = Vec::new();
    let mut opds_uri = Some("/api/opds/v1.2/library?limit=2".to_owned());
    let mut opds_pages = 0_usize;
    while let Some(uri) = opds_uri.take() {
        opds_pages += 1;
        let Ok(resp) = app
            .clone()
            .oneshot(Request::get(&uri).body(Body::empty())?)
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let xml_bytes = resp.into_body().collect().await?.to_bytes();
        let xml = String::from_utf8_lossy(&xml_bytes);

        for chunk in xml.split("<entry>").skip(1) {
            if let Some((_, rest)) = chunk.split_once("<title>")
                && let Some((title, _)) = rest.split_once("</title>")
            {
                opds_titles.push(title.to_owned());
            }
        }

        opds_uri = xml
            .split("<link rel=\"next\" href=\"")
            .nth(1)
            .and_then(|s| s.split_once('"'))
            .map(|(href, _)| href.replace("&amp;", "&"));
    }
    assert_eq!(opds_pages, 3);
    assert_eq!(
        opds_titles,
        vec!["Series A", "Series B", "Series C", "Series D", "Series E"]
    );

    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn persisted_auth_sessions_survive_restart_invalidate_on_password_rotation_and_honor_logout()
-> TestResult {
    let dir = tempfile::tempdir()?;
    let paths = DataPaths::initialize(dir.path()).await?;
    let http = HardenedHttpClient::new(NetworkConfig::default())?;

    // 1. First server boot: issue a session token via POST /api/v1/auth/login.
    let engine1 = AppEngine::start(
        paths.clone(),
        EngineConfig::default(),
        SourceRegistry::new(),
        http.clone(),
    )
    .await?;
    let app1 = build_router(
        engine1.clone(),
        Some(BasicAuthCredentials::new("reader", "secret-v1")),
    );
    let Ok(login_resp) = app1
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"username":"reader","password":"secret-v1"}"#,
                ))?,
        )
        .await;
    assert_eq!(login_resp.status(), StatusCode::OK);
    let login_json: serde_json::Value =
        serde_json::from_slice(&login_resp.into_body().collect().await?.to_bytes())?;
    let token_v1 = login_json["token"]
        .as_str()
        .ok_or("missing session token")?
        .to_owned();
    engine1.shutdown().await;

    // 2. Second server boot (fresh in-memory cache, same credentials): Bearer & Cookie must survive.
    let engine2 = AppEngine::start(
        paths.clone(),
        EngineConfig::default(),
        SourceRegistry::new(),
        http,
    )
    .await?;
    let app2 = build_router(
        engine2.clone(),
        Some(BasicAuthCredentials::new("reader", "secret-v1")),
    );
    assert_eq!(
        status(
            &app2,
            Request::get("/api/v1/health")
                .header(header::AUTHORIZATION, format!("Bearer {token_v1}"))
                .body(Body::empty())?
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        status(
            &app2,
            Request::get("/api/v1/health")
                .header(header::COOKIE, format!("tachirust_session={token_v1}"))
                .body(Body::empty())?
        )
        .await,
        StatusCode::OK
    );

    // 3. Credential rotation (`secret-v2-rotated`): tokens issued under `secret-v1` must be rejected.
    let app_rotated = build_router(
        engine2.clone(),
        Some(BasicAuthCredentials::new("reader", "secret-v2-rotated")),
    );
    assert_eq!(
        status(
            &app_rotated,
            Request::get("/api/v1/health")
                .header(header::AUTHORIZATION, format!("Bearer {token_v1}"))
                .body(Body::empty())?
        )
        .await,
        StatusCode::UNAUTHORIZED
    );

    // 4. Login under rotated password, then logout -> fresh credential instance must reject revoked token.
    let Ok(login_v2_resp) = app_rotated
        .clone()
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"username":"reader","password":"secret-v2-rotated"}"#,
                ))?,
        )
        .await;
    assert_eq!(login_v2_resp.status(), StatusCode::OK);
    let v2_json: serde_json::Value =
        serde_json::from_slice(&login_v2_resp.into_body().collect().await?.to_bytes())?;
    let token_v2 = v2_json["token"]
        .as_str()
        .ok_or("missing v2 token")?
        .to_owned();

    assert_eq!(
        status(
            &app_rotated,
            Request::post("/api/v1/auth/logout")
                .header(header::AUTHORIZATION, format!("Bearer {token_v2}"))
                .body(Body::empty())?
        )
        .await,
        StatusCode::NO_CONTENT
    );

    let app_after_logout = build_router(
        engine2.clone(),
        Some(BasicAuthCredentials::new("reader", "secret-v2-rotated")),
    );
    assert_eq!(
        status(
            &app_after_logout,
            Request::get("/api/v1/health")
                .header(header::AUTHORIZATION, format!("Bearer {token_v2}"))
                .body(Body::empty())?
        )
        .await,
        StatusCode::UNAUTHORIZED
    );

    // 5. Sliding renewal: a session with < 6 days remaining renews SQLite + Set-Cookie once, then debounces for 24h.
    let sliding_creds = BasicAuthCredentials::new("reader", "secret-v2-rotated");
    let fp = sliding_creds.credential_fingerprint_hex().to_owned();
    let aged_token = "tr_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let aged_hash_hex = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
        aged_token.as_bytes(),
    ));
    let now = tachirust_domain::unix_timestamp_secs_u64();
    engine2
        .store_auth_session(&aged_hash_hex, &fp, now + 2 * 86_400)
        .await?;

    let app_sliding = build_router(engine2.clone(), Some(sliding_creds));
    let Ok(first_resp) = app_sliding
        .clone()
        .oneshot(
            Request::get("/api/v1/health")
                .header(header::COOKIE, format!("tachirust_session={aged_token}"))
                .body(Body::empty())?,
        )
        .await;
    assert_eq!(first_resp.status(), StatusCode::OK);
    let renewed_cookie = first_resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        renewed_cookie.contains("Max-Age=604800"),
        "aged cookie session must emit refreshed Set-Cookie header: {renewed_cookie}"
    );
    let updated_db_exp = engine2
        .verify_auth_session(&aged_hash_hex, &fp)
        .await?
        .unwrap_or(0);
    assert!(
        updated_db_exp >= now + 6 * 86_400,
        "SQLite auth_sessions expires_at must advance to full 7-day window"
    );

    let Ok(second_resp) = app_sliding
        .oneshot(
            Request::get("/api/v1/health")
                .header(header::COOKIE, format!("tachirust_session={aged_token}"))
                .body(Body::empty())?,
        )
        .await;
    assert_eq!(second_resp.status(), StatusCode::OK);
    assert!(
        second_resp.headers().get(header::SET_COOKIE).is_none(),
        "subsequent requests within 24h must not re-write SQLite or emit Set-Cookie"
    );

    engine2.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn logout_all_revokes_every_active_session_and_rejects_unauthenticated_callers() -> TestResult
{
    let fx = Fixture::new(EngineConfig::default()).await?;
    let app = build_router(
        fx.engine.clone(),
        Some(BasicAuthCredentials::new("reader", "secret-pass")),
    );

    // Unauthenticated callers cannot trigger global session revocation.
    assert_eq!(
        status(
            &app,
            Request::post("/api/v1/auth/logout-all").body(Body::empty())?
        )
        .await,
        StatusCode::UNAUTHORIZED
    );

    let mut tokens = Vec::new();
    for _ in 0..3 {
        let Ok(resp) = app
            .clone()
            .oneshot(
                Request::post("/api/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"username":"reader","password":"secret-pass"}"#,
                    ))?,
            )
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        let tok = body["token"].as_str().ok_or("missing token")?.to_owned();
        tokens.push(tok);
    }

    for tok in &tokens {
        assert_eq!(
            status(
                &app,
                Request::get("/api/v1/health")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::empty())?
            )
            .await,
            StatusCode::OK
        );
    }

    let Ok(logout_all_resp) = app
        .clone()
        .oneshot(
            Request::post("/api/v1/auth/logout-all")
                .header(header::AUTHORIZATION, format!("Bearer {}", tokens[0]))
                .body(Body::empty())?,
        )
        .await;
    assert_eq!(logout_all_resp.status(), StatusCode::OK);
    let clear_cookie = logout_all_resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(clear_cookie.contains("Max-Age=0"));
    let payload: serde_json::Value =
        serde_json::from_slice(&logout_all_resp.into_body().collect().await?.to_bytes())?;
    assert_eq!(payload["revoked_sessions"].as_u64(), Some(3));

    // Every issued token must now fail both in-memory and against a cold SQLite-backed verifier.
    let fresh_app = build_router(
        fx.engine.clone(),
        Some(BasicAuthCredentials::new("reader", "secret-pass")),
    );
    for tok in &tokens {
        for router in [&app, &fresh_app] {
            assert_eq!(
                status(
                    router,
                    Request::get("/api/v1/health")
                        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                        .body(Body::empty())?
                )
                .await,
                StatusCode::UNAUTHORIZED
            );
        }
    }

    fx.engine.shutdown().await;
    Ok(())
}

struct MockSearchSource {
    desc: SourceDescriptor,
    delay: Duration,
    fail: bool,
}

#[async_trait::async_trait]
impl MangaSource for MockSearchSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.desc
    }
    async fn fetch_listing(&self, _: ListingKind, _: u32) -> DomainResult<MangaPage> {
        Ok(MangaPage {
            entries: Vec::new(),
            has_next_page: false,
        })
    }
    async fn search(&self, query: &str, _: &[FilterValue], _: u32) -> DomainResult<MangaPage> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        if self.fail {
            return Err(DomainError::Network("upstream 502 bad gateway".to_owned()));
        }
        Ok(MangaPage {
            entries: vec![tachirust_domain::MangaSummary {
                source_key: format!("{}:{query}", self.desc.slug),
                title: format!("{} Match for {query}", self.desc.name),
                cover_url: None,
            }],
            has_next_page: false,
        })
    }
    async fn fetch_manga_details(&self, key: &str) -> DomainResult<MangaDetails> {
        Ok(MangaDetails {
            source_key: key.to_owned(),
            title: key.to_owned(),
            author: None,
            artist: None,
            description: None,
            genres: Vec::new(),
            status: PublicationStatus::Ongoing,
            cover_url: None,
        })
    }
    async fn fetch_chapters(&self, _: &str) -> DomainResult<Vec<RemoteChapter>> {
        Ok(Vec::new())
    }
    async fn fetch_page_list(&self, _: &str, _: &str) -> DomainResult<Vec<PageRef>> {
        Ok(Vec::new())
    }
    async fn fetch_image(&self, _: &ImageRequest) -> DomainResult<MediaPayload> {
        Err(DomainError::NotFound("no image".to_owned()))
    }
}

#[tokio::test]
async fn global_multi_source_search_isolates_slow_failing_and_nsfw_sources() -> TestResult {
    let dir = tempfile::tempdir()?;
    let paths = DataPaths::initialize(dir.path()).await?;
    let registry = SourceRegistry::new();

    let mk_src = |slug_raw: &str,
                  name: &str,
                  rating: ContentRating,
                  delay_ms: u64,
                  fail: bool|
     -> DomainResult<Arc<MockSearchSource>> {
        let slug = SourceSlug::parse(slug_raw)?;
        Ok(Arc::new(MockSearchSource {
            desc: SourceDescriptor {
                numeric_id: slug.deterministic_numeric_id(),
                slug,
                driver_kind: DriverKind::Native,
                name: name.to_owned(),
                lang: "en".to_owned(),
                version: 1,
                base_url: None,
                content_rating: rating,
                supports_latest: true,
            },
            delay: Duration::from_millis(delay_ms),
            fail,
        }))
    };

    registry.register(mk_src(
        "test.alpha",
        "Alpha",
        ContentRating::Safe,
        0,
        false,
    )?)?;
    registry.register(mk_src(
        "test.broken",
        "Broken",
        ContentRating::Safe,
        0,
        true,
    )?)?;
    registry.register(mk_src("test.nsfw", "Adult", ContentRating::Nsfw, 0, false)?)?;
    registry.register(mk_src(
        "test.stalled",
        "Stalled",
        ContentRating::Safe,
        900,
        false,
    )?)?;

    let http = HardenedHttpClient::new(NetworkConfig::default())?;
    let engine = AppEngine::start(paths, EngineConfig::default(), registry, http).await?;
    let app = build_router(engine.clone(), None);

    let Ok(resp) = app
        .clone()
        .oneshot(
            Request::post("/api/v1/sources/search-all")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"query":"crab","include_nsfw":false,"per_source_timeout_ms":250}"#,
                ))?,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
    assert_eq!(body["total_entries"].as_u64(), Some(1));
    assert_eq!(body["succeeded_sources"].as_u64(), Some(1));
    assert_eq!(body["failed_sources"].as_u64(), Some(2));
    let results = body["results"].as_array().ok_or("missing results array")?;
    assert_eq!(results.len(), 3, "NSFW source must be filtered out");
    assert_eq!(results[0]["source"]["slug"].as_str(), Some("test.alpha"));
    assert!(results[0]["error"].is_null());
    assert_eq!(results[1]["source"]["slug"].as_str(), Some("test.broken"));
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap_or("")
            .contains("502 bad gateway")
    );
    assert_eq!(results[2]["source"]["slug"].as_str(), Some("test.stalled"));
    assert!(
        results[2]["error"]
            .as_str()
            .unwrap_or("")
            .contains("timed out")
    );

    // Explicit GET subset query
    let Ok(subset_resp) = app
        .oneshot(
            Request::get("/api/v1/sources/search-all?q=rust&sources=test.alpha")
                .body(Body::empty())?,
        )
        .await;
    assert_eq!(subset_resp.status(), StatusCode::OK);
    let subset_json: serde_json::Value =
        serde_json::from_slice(&subset_resp.into_body().collect().await?.to_bytes())?;
    assert_eq!(subset_json["results"].as_array().map(Vec::len), Some(1));
    assert_eq!(subset_json["total_entries"].as_u64(), Some(1));

    engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn on_demand_cbz_export_and_maintenance_verify_repair_and_gc() -> TestResult {
    let dir = tempfile::tempdir()?;
    let paths = DataPaths::initialize(dir.path()).await?;
    let slug = SourceSlug::parse("test.slow")?;
    let source = Arc::new(SlowSource {
        desc: SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::Native,
            name: "Slow".to_owned(),
            lang: "en".to_owned(),
            version: 1,
            base_url: None,
            content_rating: ContentRating::Safe,
            supports_latest: false,
        },
        details_calls: AtomicUsize::new(0),
        page_list_calls: AtomicUsize::new(0),
        image_calls: AtomicUsize::new(0),
    });
    let registry = SourceRegistry::new();
    registry.register(source)?;
    let http = HardenedHttpClient::new(NetworkConfig::default())?;
    let engine = AppEngine::start(paths.clone(), EngineConfig::default(), registry, http).await?;
    let app = build_router(engine.clone(), None);

    let manga = engine
        .import_from_source("test.slow", "Export Saga", true)
        .await?;
    let chapter = engine.list_chapters(manga.id).await?[0].clone();
    assert!(!chapter.is_downloaded);

    // 1. Export un-downloaded chapter on demand via GET /api/v1/chapters/{id}/cbz
    let Ok(export_resp) = app
        .clone()
        .oneshot(Request::get(format!("/api/v1/chapters/{}/cbz", chapter.id)).body(Body::empty())?)
        .await;
    assert_eq!(export_resp.status(), StatusCode::OK);
    assert_eq!(
        export_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.comicbook+zip")
    );
    let cbz_bytes = export_resp.into_body().collect().await?.to_bytes();
    assert!(cbz_bytes.starts_with(b"PK"));

    let exported_file = paths.root.join("verify_export.cbz");
    tokio::fs::write(&exported_file, &cbz_bytes).await?;
    assert_eq!(
        tachirust_storage::count_cbz_pages(exported_file.clone()).await?,
        PAGES
    );
    let comic_info = tachirust_storage::read_cbz_comic_info(exported_file).await?;
    assert_eq!(
        comic_info.as_ref().and_then(|c| c.series.as_deref()),
        Some("Export Saga")
    );

    // Ephemeral export `.cbz.tmp` in `.staging` must have been unlinked on stream drop.
    let mut staging_rd = tokio::fs::read_dir(paths.downloads_dir.join(".staging")).await?;
    let mut leftover_exports = 0_usize;
    while let Some(ent) = staging_rd.next_entry().await? {
        if ent.file_name().to_string_lossy().starts_with("export_") {
            leftover_exports += 1;
        }
    }
    assert_eq!(leftover_exports, 0);

    // 2. Download chapter permanently, then corrupt/remove it and plant an orphan CBZ + expired session.
    engine.enqueue_downloads(&[chapter.id]).await?;
    let done = eventually(async || {
        engine
            .get_chapter(chapter.id)
            .await
            .is_ok_and(|c| c.is_downloaded)
    });
    assert!(done.await);

    let dl_ch = engine.get_chapter(chapter.id).await?;
    let rel = dl_ch.archive_rel_path.ok_or("missing archive_rel_path")?;
    tokio::fs::remove_file(paths.downloads_dir.join(&rel)).await?;

    let orphan_dir = paths.downloads_dir.join("orphan_src").join("stale_series");
    tokio::fs::create_dir_all(&orphan_dir).await?;
    let orphan_file = orphan_dir.join("stale.cbz");
    tokio::fs::write(&orphan_file, b"PK-stale-orphan").await?;
    // GC only removes files that nobody touched for an hour.
    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&orphan_file)?
        .set_modified(two_hours_ago)?;
    let fresh_file = paths.downloads_dir.join("still_being_written.cbz");
    tokio::fs::write(&fresh_file, b"PK-fresh").await?;

    engine.store_auth_session("expired_hash_1", "fp", 1).await?;

    // Audit without repair detects missing archive + orphan file.
    let Ok(audit_resp) = app
        .clone()
        .oneshot(
            Request::post("/api/v1/maintenance/verify")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"repair":false}"#))?,
        )
        .await;
    assert_eq!(audit_resp.status(), StatusCode::OK);
    let audit_json: serde_json::Value =
        serde_json::from_slice(&audit_resp.into_body().collect().await?.to_bytes())?;
    assert_eq!(audit_json["checked_downloaded_chapters"].as_u64(), Some(1));
    assert_eq!(audit_json["valid_downloaded_chapters"].as_u64(), Some(0));
    assert_eq!(
        audit_json["missing_or_corrupt_chapters"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(audit_json["orphan_archive_files"].as_u64(), Some(2));

    // Audit WITH repair clears stale download flag and reconciles manga downloaded_count to 0.
    let Ok(repair_resp) = app
        .clone()
        .oneshot(
            Request::post("/api/v1/maintenance/verify")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"repair":true}"#))?,
        )
        .await;
    assert_eq!(repair_resp.status(), StatusCode::OK);
    assert!(!engine.get_chapter(chapter.id).await?.is_downloaded);
    assert_eq!(engine.get_manga(manga.id).await?.downloaded_count, 0);

    // Storage GC removes orphan CBZ + empty directory tree and prunes expired session.
    let Ok(gc_resp) = app
        .oneshot(
            Request::post("/api/v1/maintenance/gc")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"remove_orphan_archives":true,"clear_page_cache":true,"prune_expired_sessions":true}"#,
                ))?,
        )
        .await;
    assert_eq!(gc_resp.status(), StatusCode::OK);
    let gc_json: serde_json::Value =
        serde_json::from_slice(&gc_resp.into_body().collect().await?.to_bytes())?;
    assert_eq!(gc_json["orphan_archives_removed"].as_u64(), Some(1));
    assert!(!orphan_file.exists());
    assert!(!paths.downloads_dir.join("orphan_src").exists());
    assert!(fresh_file.exists());

    engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn updater_skips_a_manga_whose_chapter_list_cannot_be_read() -> TestResult {
    use sqlx::Connection;

    let fx = Fixture::new(EngineConfig::default()).await?;
    fx.import("Unreadable Saga").await?;
    let calls_before = fx.source.details_calls.load(Ordering::SeqCst);

    // Mangas stay readable, their chapters do not.
    let db_file = DataPaths::initialize(fx._dir.path()).await?.db_file;
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(db_file);
    let mut conn = sqlx::SqliteConnection::connect_with(&options).await?;
    sqlx::query("ALTER TABLE chapters RENAME TO chapters_away")
        .execute(&mut conn)
        .await?;

    let update = fx.engine.run_library_update(None).await?;
    assert_eq!((update.total, update.completed), (1, 1));
    assert_eq!(update.new_chapters_found, 0);
    // Refreshing without the old list would report every chapter as new.
    assert_eq!(fx.source.details_calls.load(Ordering::SeqCst), calls_before);

    fx.engine.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn one_broken_plugin_repo_does_not_hide_the_others() -> TestResult {
    let good = r#"{"sources":[{"id":"en.demo","name":"Demo","file":"demo.aix"}]}"#;
    let repos = Router::new()
        .route(
            "/a.json",
            axum::routing::get(|| async { "<html>oops</html>" }),
        )
        .route("/b.json", axum::routing::get(move || async move { good }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, repos).await });

    let dir = tempfile::tempdir()?;
    let paths = DataPaths::initialize(dir.path()).await?;
    let http = HardenedHttpClient::new(NetworkConfig {
        allow_private_ips: true,
        ..NetworkConfig::default()
    })?;
    let engine =
        AppEngine::start(paths, EngineConfig::default(), SourceRegistry::new(), http).await?;
    for file in ["a.json", "b.json"] {
        engine
            .add_plugin_repo(&format!("{base}/{file}"), file)
            .await?;
    }

    let catalog = engine.fetch_plugin_catalog().await?;
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].name, "Demo");

    engine.shutdown().await;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn logout_reports_a_session_it_could_not_delete() -> TestResult {
    let fx = Fixture::new(EngineConfig::default()).await?;
    let creds = BasicAuthCredentials::new("reader", "right");
    let (token, _) = creds
        .login_and_persist_for_client(&fx.engine, "reader", "right", None)
        .await?;
    let app = build_router(fx.engine.clone(), Some(creds));
    fx.engine.shutdown().await; // closes the database

    let logout = Request::post("/api/v1/auth/logout")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())?;
    assert_eq!(
        status(&app, logout).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn repair_keeps_downloads_it_cannot_read_and_refuses_an_unmounted_folder() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new(EngineConfig::default()).await?;
    let engine = &fx.engine;
    let paths = DataPaths::initialize(fx._dir.path()).await?;
    let manga_id = fx.import("Kept Saga").await?;
    let chapter = engine.list_chapters(manga_id).await?[0].clone();
    engine.enqueue_downloads(&[chapter.id]).await?;
    let is_downloaded = async || {
        engine
            .get_chapter(chapter.id)
            .await
            .is_ok_and(|c| c.is_downloaded)
    };
    assert!(eventually(is_downloaded).await);

    let repair = MaintenanceVerifyOptions {
        repair: true,
        deep_verify_archives: true,
    };
    let rel = engine
        .get_chapter(chapter.id)
        .await?
        .archive_rel_path
        .ok_or("missing archive_rel_path")?;
    let archive = paths.downloads_dir.join(&rel);

    // Root ignores file modes, so there this step would only see a healthy archive.
    std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o000))?;
    let report = engine.verify_library_integrity(repair).await?;
    if std::fs::File::open(&archive).is_err() {
        assert_eq!(report.missing_or_corrupt_chapters, vec![chapter.id]);
    }
    assert!(archive.exists());
    assert!(is_downloaded().await);
    std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o644))?;

    // The drive is gone: the mount point is still there, but empty.
    let away = fx._dir.path().join("away");
    std::fs::rename(&paths.downloads_dir, &away)?;
    std::fs::create_dir(&paths.downloads_dir)?;
    assert!(engine.verify_library_integrity(repair).await.is_err());
    assert!(is_downloaded().await);
    std::fs::remove_dir(&paths.downloads_dir)?;
    std::fs::rename(&away, &paths.downloads_dir)?;

    // A really broken archive is still cleaned up.
    std::fs::write(&archive, b"not a zip")?;
    engine.verify_library_integrity(repair).await?;
    assert!(!archive.exists());
    assert!(!is_downloaded().await);

    engine.shutdown().await;
    Ok(())
}
