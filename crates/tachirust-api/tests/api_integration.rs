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
    let Ok(dir) = tmp else { return };

    let paths_res = DataPaths::initialize(dir.path()).await;
    assert!(paths_res.is_ok());
    let Ok(paths) = paths_res else { return };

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
    let Ok(http) = http_res else { return };

    let engine_res = AppEngine::start(paths, EngineConfig::default(), registry, http).await;
    assert!(engine_res.is_ok());
    let Ok(engine) = engine_res else { return };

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
    let Ok(import_req) = import_req else { return };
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
    let Ok(chapters) = ch_list else { return };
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
