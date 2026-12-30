use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use http_body_util::BodyExt;
use tower::ServiceExt;

use tachirust_api::{BasicAuthCredentials, build_router};
use tachirust_engine::{AppEngine, EngineConfig};
use tachirust_net::{HardenedHttpClient, NetworkConfig};
use tachirust_sources::{LocalSource, SourceRegistry};
use tachirust_storage::DataPaths;

#[tokio::test]
async fn end_to_end_rest_opds_pse_basic_auth_and_atomic_cbz_download() {
    let tmp = tempfile::tempdir();
    assert!(tmp.is_ok());
    let Ok(dir) = tmp else {
        panic!("test setup failed: dir")
    };

    let paths_res = DataPaths::initialize(dir.path()).await;
    assert!(paths_res.is_ok());
    let Ok(paths) = paths_res else {
        panic!("test setup failed: paths")
    };

    // Populate a local manga series with 2 PNG pages
    let series_dir = paths.local_dir.join("Clean Room Saga");
    let ch1_dir = series_dir.join("Chapter 01");
    assert!(tokio::fs::create_dir_all(&ch1_dir).await.is_ok());
    let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    assert!(
        tokio::fs::write(series_dir.join("cover.png"), png)
            .await
            .is_ok()
    );
    assert!(tokio::fs::write(ch1_dir.join("01.png"), png).await.is_ok());
    assert!(tokio::fs::write(ch1_dir.join("02.png"), png).await.is_ok());

    let registry = SourceRegistry::new();
    let local_src = LocalSource::new(paths.local_dir.clone());
    assert!(local_src.is_ok());
    if let Ok(src) = local_src {
        assert!(registry.register(Arc::new(src)).is_ok());
    }

    let http_res = HardenedHttpClient::new(NetworkConfig::default());
    assert!(http_res.is_ok());
    let Ok(http) = http_res else {
        panic!("test setup failed: http")
    };

    let engine_res = AppEngine::start(paths, EngineConfig::default(), registry, http).await;
    assert!(engine_res.is_ok());
    let Ok(engine) = engine_res else {
        panic!("test setup failed: engine")
    };

    let creds = BasicAuthCredentials::new("reader", "topsecret");
    let app = build_router(Arc::clone(&engine), Some(creds));
    let auth_hdr = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("reader:topsecret")
    );

    // 1. Unauthenticated request must return 401 + WWW-Authenticate
    let unauth_req = Request::builder().uri("/api/v1/health").body(Body::empty());
    assert!(unauth_req.is_ok());
    if let Ok(req) = unauth_req {
        let Ok(r) = app.clone().oneshot(req).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert!(r.headers().contains_key(header::WWW_AUTHENTICATE));
    }

    // 2. Import local manga into library via POST /api/v1/sources/local/import
    let import_req = Request::builder()
        .method("POST")
        .uri("/api/v1/sources/local/import")
        .header(header::AUTHORIZATION, &auth_hdr)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"source_key":"Clean Room Saga","add_to_library":true}"#,
        ));
    assert!(import_req.is_ok());
    let Ok(import_req) = import_req else {
        panic!("test setup failed: import_req")
    };
    let Ok(import_resp) = app.clone().oneshot(import_req).await;
    assert_eq!(import_resp.status(), StatusCode::CREATED);

    let body_bytes = import_resp
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    let manga_json: serde_json::Value =
        serde_json::from_slice(&body_bytes).unwrap_or(serde_json::Value::Null);
    let manga_id = manga_json["id"].as_i64().unwrap_or(0);
    assert!(manga_id > 0);

    // 3. Query chapters & verify OPDS-PSE acquisition feed + streaming auto-progress
    let ch_list = engine.list_chapters(manga_id.into()).await;
    assert!(ch_list.is_ok());
    let Ok(chapters) = ch_list else {
        panic!("test setup failed: chapters")
    };
    assert_eq!(chapters.len(), 1);
    let chapter_id = chapters[0].id;

    let opds_req = Request::builder()
        .uri(format!("/api/opds/v1.2/mangas/{manga_id}"))
        .header(header::AUTHORIZATION, &auth_hdr)
        .body(Body::empty());
    assert!(opds_req.is_ok());
    if let Ok(req) = opds_req {
        let Ok(resp) = app.clone().oneshot(req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let xml_bytes = resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let xml = String::from_utf8_lossy(&xml_bytes);
        assert!(xml.contains("http://vaemendis.net/opds-pse/stream"));
    }

    // Stream final page (page=1 of 2) via OPDS-PSE -> should return PNG + ETag and mark chapter read!
    let pse_req = Request::builder()
        .uri(format!(
            "/api/opds/v1.2/chapters/{chapter_id}/stream?page=1"
        ))
        .header(header::AUTHORIZATION, &auth_hdr)
        .body(Body::empty());
    assert!(pse_req.is_ok());
    let mut cached_etag = String::new();
    if let Ok(req) = pse_req {
        let Ok(resp) = app.clone().oneshot(req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        if let Some(etag) = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
        {
            cached_etag = etag.to_owned();
        }
    }

    // Conditional If-None-Match request must return 304 Not Modified
    if !cached_etag.is_empty()
        && let Ok(req304) = Request::builder()
            .uri(format!("/api/v1/chapters/{chapter_id}/pages/1"))
            .header(header::AUTHORIZATION, &auth_hdr)
            .header(header::IF_NONE_MATCH, &cached_etag)
            .body(Body::empty())
    {
        let Ok(resp304) = app.clone().oneshot(req304).await;
        assert_eq!(resp304.status(), StatusCode::NOT_MODIFIED);
    }

    let updated_ch = engine.get_chapter(chapter_id).await;
    assert!(
        updated_ch
            .as_ref()
            .is_ok_and(|c| c.is_read && c.last_page_read == 1)
    );

    // 4. Enqueue atomic CBZ download & wait for background worker completion
    assert!(engine.enqueue_downloads(&[chapter_id]).await.is_ok());
    for _ in 0..40 {
        if engine
            .get_chapter(chapter_id)
            .await
            .is_ok_and(|c| c.is_downloaded)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let downloaded_ch = engine.get_chapter(chapter_id).await;
    assert!(downloaded_ch.as_ref().is_ok_and(|c| c.is_downloaded));

    // Download full CBZ via OPDS acquisition endpoint
    if let Ok(cbz_req) = Request::builder()
        .uri(format!("/api/opds/v1.2/chapters/{chapter_id}/cbz"))
        .header(header::AUTHORIZATION, &auth_hdr)
        .body(Body::empty())
    {
        let Ok(cbz_resp) = app.oneshot(cbz_req).await;
        assert_eq!(cbz_resp.status(), StatusCode::OK);
        assert_eq!(
            cbz_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/vnd.comicbook+zip")
        );
    }

    engine.shutdown().await;
}

#[tokio::test]
async fn phase2_hot_install_wasm_and_declarative_plugins_settings_and_persistence() {
    use sha2::{Digest, Sha256};

    let tmp = tempfile::tempdir();
    assert!(tmp.is_ok());
    let Ok(dir) = tmp else {
        panic!("test setup failed: dir")
    };

    let Ok(paths) = DataPaths::initialize(dir.path()).await else {
        panic!("test setup failed: paths")
    };
    let registry = SourceRegistry::new();
    if let Ok(local_src) = LocalSource::new(paths.local_dir.clone()) {
        assert!(registry.register(Arc::new(local_src)).is_ok());
    }
    let Ok(http) = HardenedHttpClient::new(NetworkConfig::default()) else {
        panic!("test setup failed: http")
    };
    let Ok(engine) = AppEngine::start(
        paths.clone(),
        EngineConfig::default(),
        registry,
        http.clone(),
    )
    .await
    else {
        panic!("test setup failed: engine")
    };
    let app = build_router(Arc::clone(&engine), None);

    // Compile a self-describing WASM plugin from WAT
    let wat_src = r#"
    (module
      (memory (export "memory") 2)
      (data (i32.const 64) "{\"slug\":\"wasm.hot\",\"name\":\"Hot WASM\",\"lang\":\"en\",\"version\":1,\"content_rating\":0,\"supports_latest\":true}")
      (data (i32.const 256) "{\"entries\":[{\"source_key\":\"hot-1\",\"title\":\"Hot Loaded Manga\",\"cover_url\":null}],\"has_next_page\":false}")
      (func (export "tachirust_alloc") (param i32) (result i32) i32.const 1024)
      (func (export "tachirust_manifest") (result i64)
        ;; (64 << 32) | 103
        i64.const 274877907047)
      (func (export "tachirust_fetch_listing") (param i32 i32) (result i64)
        ;; (256 << 32) | 102
        i64.const 1099511627878)
    )
    "#;
    let Ok(wasm_bytes) = wat::parse_str(wat_src) else {
        panic!("test setup failed: wasm_bytes")
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(&wasm_bytes);
    let actual_sha = hex::encode(Sha256::digest(&wasm_bytes));

    // 1. Mismatched SHA-256 must be rejected with 400 Bad Request
    if let Ok(bad_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/plugins/install")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(
            r#"{{"driver_kind":"wasm_wit","package_base64":"{b64}","sha256":"0000"}}"#
        )))
    {
        let Ok(bad_resp) = app.clone().oneshot(bad_req).await;
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
    }

    // 2. Valid SHA-256 hot-installs the WASM plugin (201 Created)
    if let Ok(ok_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/plugins/install")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(
            r#"{{"driver_kind":"wasm_wit","package_base64":"{b64}","sha256":"{actual_sha}"}}"#
        )))
    {
        let Ok(ok_resp) = app.clone().oneshot(ok_req).await;
        assert_eq!(ok_resp.status(), StatusCode::CREATED);
    }

    // 3. Query catalog listing directly from the newly hot-loaded WASM plugin
    if let Ok(list_req) = Request::builder()
        .uri("/api/v1/sources/wasm.hot/listings/popular")
        .body(Body::empty())
    {
        let Ok(list_resp) = app.clone().oneshot(list_req).await;
        assert_eq!(list_resp.status(), StatusCode::OK);
        let bytes = list_resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let json_val: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        assert_eq!(json_val["entries"][0]["title"], "Hot Loaded Manga");
    }

    // 4. Update & read back per-source JSON settings
    if let Ok(put_req) = Request::builder()
        .method("PUT")
        .uri("/api/v1/sources/wasm.hot/settings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"mirror":"https://mirror.example.org","data_saver":true}"#,
        ))
    {
        let Ok(put_resp) = app.clone().oneshot(put_req).await;
        assert_eq!(put_resp.status(), StatusCode::OK);
    }

    // 5. Install a WordPress Madara declarative preset in 1 API call
    if let Ok(decl_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/plugins/declarative")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"madara":{"slug":"decl.madara1","name":"Madara Demo","base_url":"https://madara.example.org","lang":"en"}}"#,
        ))
    {
        let Ok(decl_resp) = app.clone().oneshot(decl_req).await;
        assert_eq!(decl_resp.status(), StatusCode::CREATED);
    }

    // 6. Built-in 'local' source must reject uninstallation
    if let Ok(del_local) = Request::builder()
        .method("DELETE")
        .uri("/api/v1/plugins/local")
        .body(Body::empty())
    {
        let Ok(resp) = app.clone().oneshot(del_local).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // 7. Reboot engine on same data_dir -> both `wasm.hot` and `decl.madara1` must auto-load from disk!
    engine.shutdown().await;

    let registry2 = SourceRegistry::new();
    let Ok(engine2) = AppEngine::start(paths, EngineConfig::default(), registry2, http).await
    else {
        panic!("test setup failed: engine2")
    };
    let slugs: Vec<String> = engine2
        .list_sources()
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.slug.to_string())
        .collect();
    assert!(slugs.contains(&"wasm.hot".to_owned()));
    assert!(slugs.contains(&"decl.madara1".to_owned()));

    // 8. Verify Embedded Lightweight WebUI assets & Content-Security-Policy header
    let app2 = build_router(Arc::clone(&engine2), None);
    #[cfg(feature = "embedded-ui")]
    for (route, expected_ct) in [
        ("/", "text/html; charset=utf-8"),
        ("/assets/style.css", "text/css; charset=utf-8"),
        ("/assets/app.js", "application/javascript; charset=utf-8"),
        ("/favicon.svg", "image/svg+xml; charset=utf-8"),
    ] {
        if let Ok(ui_req) = Request::builder().uri(route).body(Body::empty()) {
            let Ok(ui_resp) = app2.clone().oneshot(ui_req).await;
            assert_eq!(ui_resp.status(), StatusCode::OK);
            assert_eq!(
                ui_resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some(expected_ct)
            );
            if route == "/" {
                assert!(
                    ui_resp
                        .headers()
                        .contains_key(header::CONTENT_SECURITY_POLICY)
                );
            }
        }
    }
    #[cfg(not(feature = "embedded-ui"))]
    if let Ok(ui_req) = Request::builder().uri("/").body(Body::empty()) {
        let Ok(ui_resp) = app2.clone().oneshot(ui_req).await;
        assert_eq!(ui_resp.status(), StatusCode::NOT_FOUND);
    }

    // 9. Hot-uninstall `wasm.hot`
    if let Ok(del_wasm) = Request::builder()
        .method("DELETE")
        .uri("/api/v1/plugins/wasm.hot")
        .body(Body::empty())
    {
        let Ok(resp) = app2.oneshot(del_wasm).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    engine2.shutdown().await;
}

#[tokio::test]
async fn phase4_argon2_session_auth_tachibk_backup_restore_updater_trackers_and_webp_transcode() {
    let Ok(dir) = tempfile::tempdir() else {
        panic!("test setup failed: dir")
    };
    let Ok(paths) = DataPaths::initialize(dir.path()).await else {
        panic!("test setup failed: paths")
    };

    // Write a valid 120x120 RGB PNG using `image` crate so transcoding & resizing can decode it
    let series_dir = paths.local_dir.join("Phase4 Odyssey");
    let ch1_dir = series_dir.join("Chapter 01");
    assert!(tokio::fs::create_dir_all(&ch1_dir).await.is_ok());

    let rgb_png = build_solid_png_120x120();
    assert!(
        tokio::fs::write(series_dir.join("cover.png"), &rgb_png)
            .await
            .is_ok()
    );
    assert!(
        tokio::fs::write(ch1_dir.join("01.png"), &rgb_png)
            .await
            .is_ok()
    );

    // Second local series without a source cover file to verify custom-cover OPDS link emission
    let nocover_ch1 = paths.local_dir.join("CustomCover Only").join("Chapter 01");
    assert!(tokio::fs::create_dir_all(&nocover_ch1).await.is_ok());
    assert!(
        tokio::fs::write(nocover_ch1.join("01.png"), &rgb_png)
            .await
            .is_ok()
    );

    let registry = SourceRegistry::new();
    if let Ok(local_src) = LocalSource::new(paths.local_dir.clone()) {
        assert!(registry.register(Arc::new(local_src)).is_ok());
    }
    let Ok(http) = HardenedHttpClient::new(NetworkConfig::default()) else {
        panic!("test setup failed: http")
    };
    let Ok(engine) = AppEngine::start(paths, EngineConfig::default(), registry, http).await else {
        panic!("test setup failed: engine")
    };

    let creds = BasicAuthCredentials::new("admin", "strong-phase4-pass");
    let app = build_router(Arc::clone(&engine), Some(creds));

    // 0. Wrong credentials at POST /api/v1/auth/login must return 401 Unauthorized (RFC 9457, no WWW-Authenticate)
    if let Ok(bad_login_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"username":"admin","password":"wrong-pass"}"#,
        ))
    {
        let Ok(bad_login_resp) = app.clone().oneshot(bad_login_req).await;
        assert_eq!(bad_login_resp.status(), StatusCode::UNAUTHORIZED);
        assert!(
            !bad_login_resp
                .headers()
                .contains_key(header::WWW_AUTHENTICATE)
        );
        assert_eq!(
            bad_login_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/problem+json")
        );
    }

    // 1. Exchange credentials at POST /api/v1/auth/login -> receive Argon2-verified Bearer token & Set-Cookie
    let Ok(login_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"username":"admin","password":"strong-phase4-pass"}"#,
        ))
    else {
        panic!("test setup failed: login_req")
    };
    let Ok(login_resp) = app.clone().oneshot(login_req).await;
    assert_eq!(login_resp.status(), StatusCode::OK);
    assert!(login_resp.headers().contains_key(header::SET_COOKIE));
    let login_bytes = login_resp
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    let login_json: serde_json::Value =
        serde_json::from_slice(&login_bytes).unwrap_or(serde_json::Value::Null);
    let token = login_json["token"].as_str().unwrap_or("").to_owned();
    assert!(token.starts_with("tr_"));
    let bearer = format!("Bearer {token}");

    // 2. Import local series using Bearer token authentication
    if let Ok(imp_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/sources/local/import")
        .header(header::AUTHORIZATION, &bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"source_key":"Phase4 Odyssey","add_to_library":true}"#,
        ))
    {
        let Ok(imp_resp) = app.clone().oneshot(imp_req).await;
        assert_eq!(imp_resp.status(), StatusCode::CREATED);
    }

    // 3. Test bounded WebP + max_width=64 on-the-fly page transcoding
    if let Ok(webp_req) = Request::builder()
        .uri("/api/v1/chapters/1/pages/0?max_width=64&format=webp")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
    {
        let Ok(webp_resp) = app.clone().oneshot(webp_req).await;
        assert_eq!(webp_resp.status(), StatusCode::OK);
        assert_eq!(
            webp_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/webp")
        );
    }

    // 4. Trigger automated library updater endpoint
    if let Ok(upd_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/updater/run")
        .header(header::AUTHORIZATION, &bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
    {
        let Ok(upd_resp) = app.clone().oneshot(upd_req).await;
        assert_eq!(upd_resp.status(), StatusCode::OK);
    }

    // 5. Connect AniList tracker account & bind manga track
    if let Ok(trk_req) = Request::builder()
        .method("PUT")
        .uri("/api/v1/trackers/anilist/account")
        .header(header::AUTHORIZATION, &bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"username":"ferris","access_token":"test-anilist-token"}"#,
        ))
    {
        let Ok(trk_resp) = app.clone().oneshot(trk_req).await;
        assert_eq!(trk_resp.status(), StatusCode::NO_CONTENT);
    }

    // 6. Export live `.tachibk` backup and re-import it monotonically
    let mut backup_bytes = bytes::Bytes::new();
    if let Ok(exp_req) = Request::builder()
        .uri("/api/v1/backups/export")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
    {
        let Ok(exp_resp) = app.clone().oneshot(exp_req).await;
        assert_eq!(exp_resp.status(), StatusCode::OK);
        backup_bytes = exp_resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        assert!(backup_bytes.len() > 10);
    }

    if let Ok(rest_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/backups/import")
        .header(header::AUTHORIZATION, &bearer)
        .header(header::CONTENT_TYPE, "application/gzip")
        .body(Body::from(backup_bytes))
    {
        let Ok(rest_resp) = app.clone().oneshot(rest_req).await;
        assert_eq!(rest_resp.status(), StatusCode::OK);
    }

    // 6b. Verify Prometheus metrics, Library sorting, Custom Cover override, OPDS cover/timestamps, History, and OPDS feeds
    if let Ok(met_req) = Request::builder()
        .uri("/api/v1/metrics")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
    {
        let Ok(met_resp) = app.clone().oneshot(met_req).await;
        assert_eq!(met_resp.status(), StatusCode::OK);
        let m_bytes = met_resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        assert!(String::from_utf8_lossy(&m_bytes).contains("tachirust_library_mangas 1"));
    }

    if let Ok(cov_put) = Request::builder()
        .method("PUT")
        .uri("/api/v1/mangas/1/cover")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::from(rgb_png.clone()))
    {
        let Ok(cov_resp) = app.clone().oneshot(cov_put).await;
        assert_eq!(cov_resp.status(), StatusCode::OK);
    }

    // Import series without a source cover, upload custom cover, and verify OPDS emits cover link & real timestamps
    let mut custom_manga_id = 0_i64;
    if let Ok(imp2_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/sources/local/import")
        .header(header::AUTHORIZATION, &bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"source_key":"CustomCover Only","add_to_library":true}"#,
        ))
    {
        let Ok(imp2_resp) = app.clone().oneshot(imp2_req).await;
        assert_eq!(imp2_resp.status(), StatusCode::CREATED);
        let imp2_bytes = imp2_resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let imp2_json: serde_json::Value =
            serde_json::from_slice(&imp2_bytes).unwrap_or(serde_json::Value::Null);
        custom_manga_id = imp2_json["id"].as_i64().unwrap_or(0);
    }
    assert!(custom_manga_id > 0);
    if let Ok(cov2_put) = Request::builder()
        .method("PUT")
        .uri(format!("/api/v1/mangas/{custom_manga_id}/cover"))
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::from(rgb_png.clone()))
    {
        let Ok(cov2_resp) = app.clone().oneshot(cov2_put).await;
        assert_eq!(cov2_resp.status(), StatusCode::OK);
    }
    if let Ok(opds_lib_req) = Request::builder()
        .uri("/api/opds/v1.2/library")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
    {
        let Ok(opds_lib_resp) = app.clone().oneshot(opds_lib_req).await;
        assert_eq!(opds_lib_resp.status(), StatusCode::OK);
        let xml_bytes = opds_lib_resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let xml = String::from_utf8_lossy(&xml_bytes);
        assert!(
            xml.contains(&format!("/api/v1/mangas/{custom_manga_id}/cover")),
            "OPDS library feed must emit cover link for manga with custom cover only"
        );
        assert!(
            !xml.contains("2026-01-01T00:00:00Z"),
            "OPDS feed must emit real RFC 3339 timestamps instead of placeholder date"
        );
    }

    for uri in [
        "/api/v1/mangas?sort_by=unread_count&sort_desc=true",
        "/api/v1/mangas?downloaded_only=false&tracked_only=false&status=unknown",
        "/api/v1/history?limit=10",
        "/api/v1/openapi.json",
        "/api/v1/sources/local/filters",
        "/api/v1/sources/local/icon",
        "/api/opds/v1.2/latest",
        "/api/opds/v1.2/continue",
        "/api/opds/v1.2/sources",
        "/api/opds/v1.2/sources/local",
    ] {
        if let Ok(r) = Request::builder()
            .uri(uri)
            .header(header::AUTHORIZATION, &bearer)
            .body(Body::empty())
        {
            let Ok(resp) = app.clone().oneshot(r).await;
            assert_eq!(resp.status(), StatusCode::OK, "failed route {uri}");
        }
    }

    // 6c. Unauthenticated liveness probe & WebUI XHR 401 behavior + OAuth2 PKCE authorize + mark-previous-read
    if let Ok(live_req) = Request::builder()
        .uri("/api/v1/health/live")
        .body(Body::empty())
    {
        let Ok(live_resp) = app.clone().oneshot(live_req).await;
        assert_eq!(live_resp.status(), StatusCode::OK);
    }
    if let Ok(xhr_req) = Request::builder()
        .uri("/api/v1/health")
        .header("X-Requested-With", "TachiRustWebUI")
        .body(Body::empty())
    {
        let Ok(xhr_resp) = app.clone().oneshot(xhr_req).await;
        assert_eq!(xhr_resp.status(), StatusCode::UNAUTHORIZED);
        assert!(
            !xhr_resp.headers().contains_key(header::WWW_AUTHENTICATE),
            "WebUI XHR must suppress browser Basic Auth popup"
        );
    }
    if let Ok(prev_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/mangas/1/chapters/1/read-previous")
        .header(header::AUTHORIZATION, &bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"is_read":true}"#))
    {
        let Ok(prev_resp) = app.clone().oneshot(prev_req).await;
        assert_eq!(prev_resp.status(), StatusCode::OK);
    }
    if let Ok(oauth_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/trackers/myanimelist/oauth/authorize")
        .header(header::AUTHORIZATION, &bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"client_id":"demo-mal-client"}"#))
    {
        let Ok(oauth_resp) = app.clone().oneshot(oauth_req).await;
        assert_eq!(oauth_resp.status(), StatusCode::OK);
        let bytes = oauth_resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let js: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        assert!(
            js["authorize_url"]
                .as_str()
                .is_some_and(|u| u.contains("code_challenge="))
        );
    }

    if let Ok(cov_del) = Request::builder()
        .method("DELETE")
        .uri("/api/v1/mangas/1/cover")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
    {
        let Ok(cov_resp) = app.clone().oneshot(cov_del).await;
        assert_eq!(cov_resp.status(), StatusCode::OK);
    }

    // 7. Logout revokes Bearer token immediately -> subsequent call returns 401
    if let Ok(out_req) = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/logout")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
    {
        let Ok(out_resp) = app.clone().oneshot(out_req).await;
        assert_eq!(out_resp.status(), StatusCode::NO_CONTENT);
    }
    if let Ok(after_req) = Request::builder()
        .uri("/api/v1/health")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
    {
        let Ok(after_resp) = app.oneshot(after_req).await;
        assert_eq!(after_resp.status(), StatusCode::UNAUTHORIZED);
    }

    engine.shutdown().await;
}

fn build_solid_png_120x120() -> Vec<u8> {
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(120, 120, Rgba([40, 120, 200, 255])));
    let mut cur = std::io::Cursor::new(Vec::new());
    let _ = img.write_to(&mut cur, ImageFormat::Png);
    cur.into_inner()
}
