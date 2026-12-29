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

use tachirust_api::{BasicAuthCredentials, build_router, build_router_with_extra};
use tachirust_domain::{
    CategoryId, ContentRating, CreateCategory, DomainError, DomainResult, DriverKind, FilterValue,
    ImageRequest, ListingKind, MangaDetails, MangaId, MangaPage, MangaSource, MediaPayload,
    PageRef, PublicationStatus, RemoteChapter, SourceDescriptor, SourceSlug,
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
    let allowed = ["Manga.Example.com".to_owned()];
    let open = build_router_with_extra(fx.engine.clone(), None, true, Router::new(), &allowed);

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
    use tachirust_api::{IpCidr, build_router_with_proxies};

    let fx = Fixture::new(EngineConfig::default()).await?;
    let trusted = [IpCidr::parse("127.0.0.1/32")?];
    let app = build_router_with_proxies(
        fx.engine.clone(),
        Some(BasicAuthCredentials::new("reader", "secret")),
        false,
        axum::Router::new(),
        &[],
        &trusted,
    );
    let proxy_peer: SocketAddr = "127.0.0.1:44300".parse()?;

    let mk_proxied_login = |xff: &str, pass: &str| {
        Request::post("/api/v1/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", xff)
            .extension(ConnectInfo(proxy_peer))
            .body(Body::from(format!(
                r#"{{"username":"reader","password":"{pass}"}}"#
            )))
    };

    // Attacker (`198.51.100.10`) rotates spoofed leftmost X-Forwarded-For values on each attempt;
    // right-to-left hop resolution pins all 3 requests to `198.51.100.10`'s backoff bucket.
    let att1 = mk_proxied_login("10.0.0.1, 198.51.100.10", "bad-1")?;
    let att2 = mk_proxied_login("10.0.0.2, 198.51.100.10", "bad-2")?;
    let att3 = mk_proxied_login("203.0.113.99, 198.51.100.10", "bad-3")?;
    let legit = mk_proxied_login("203.0.113.99", "secret")?;

    let (a1, a2, a3) = (app.clone(), app.clone(), app.clone());
    let attacker_flood = tokio::spawn(async move {
        let (Ok(r1), Ok(r2), Ok(r3)) =
            tokio::join!(a1.oneshot(att1), a2.oneshot(att2), a3.oneshot(att3));
        (r1.status(), r2.status(), r3.status())
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    let Ok(legit_resp) = app.oneshot(legit).await;
    assert_eq!(legit_resp.status(), StatusCode::OK);
    assert!(
        !attacker_flood.is_finished(),
        "legitimate proxied client must succeed immediately despite attacker rotating leftmost XFF"
    );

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
