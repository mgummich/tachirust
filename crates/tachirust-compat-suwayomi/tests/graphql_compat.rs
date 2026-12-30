use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use tachirust_api::{ApiRouterConfig, build_router_with_config};
use tachirust_compat_suwayomi::{build_compat_router, build_schema};
use tachirust_engine::{AppEngine, EngineConfig};
use tachirust_net::{HardenedHttpClient, NetworkConfig};
use tachirust_sources::{LocalSource, SourceRegistry};
use tachirust_storage::DataPaths;

async fn post_gql(app: &axum::Router, query: &str) -> Value {
    let Ok(req) = Request::builder()
        .method("POST")
        .uri("/api/graphql")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "query": query }).to_string()))
    else {
        return Value::Null;
    };
    let Ok(resp) = app.clone().oneshot(req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

#[tokio::test]
async fn suwayomi_graphql_queries_mutations_subscriptions_and_legacy_media_routes() {
    let Ok(dir) = tempfile::tempdir() else {
        panic!("test setup failed: dir")
    };
    let Ok(paths) = DataPaths::initialize(dir.path()).await else {
        panic!("test setup failed: paths")
    };

    // Seed local series + 2 pages
    let series_dir = paths.local_dir.join("Compat Manga");
    let ch_dir = series_dir.join("Chapter 01");
    assert!(tokio::fs::create_dir_all(&ch_dir).await.is_ok());
    let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 7, 7, 7, 7];
    assert!(
        tokio::fs::write(series_dir.join("cover.png"), png)
            .await
            .is_ok()
    );
    assert!(tokio::fs::write(ch_dir.join("01.png"), png).await.is_ok());
    assert!(tokio::fs::write(ch_dir.join("02.png"), png).await.is_ok());

    let registry = SourceRegistry::new();
    if let Ok(src) = LocalSource::new(paths.local_dir.clone()) {
        assert!(registry.register(Arc::new(src)).is_ok());
    }
    let Ok(http) = HardenedHttpClient::new(NetworkConfig::default()) else {
        panic!("test setup failed: http")
    };
    let Ok(engine) = AppEngine::start(paths, EngineConfig::default(), registry, http).await else {
        panic!("test setup failed: engine")
    };

    let compat = build_compat_router(Arc::clone(&engine));
    let app = build_router_with_config(
        Arc::clone(&engine),
        ApiRouterConfig::new().with_extra_routes(compat),
    );

    // 1. GraphiQL explorer on GET /api/graphql
    if let Ok(get_req) = Request::builder().uri("/api/graphql").body(Body::empty()) {
        let Ok(get_resp) = app.clone().oneshot(get_req).await;
        assert_eq!(get_resp.status(), StatusCode::OK);
    }

    // 2. Query aboutServer, sources, and virtual extensions
    let info = post_gql(
        &app,
        "query {
            aboutServer { name version buildType }
            sources { totalCount nodes { id name extension { pkgName isInstalled apkName } } }
            extensions { totalCount nodes { pkgName isInstalled } }
        }",
    )
    .await;
    assert_eq!(info["data"]["aboutServer"]["name"], "TachiRust");
    assert_eq!(info["data"]["sources"]["totalCount"], 1);
    assert_eq!(info["data"]["sources"]["nodes"][0]["id"], "0");
    assert_eq!(
        info["data"]["sources"]["nodes"][0]["extension"]["pkgName"],
        "local"
    );

    // 3. Browse source via fetchSourceManga -> persists catalog stub with integer MangaId
    let browse = post_gql(
        &app,
        r#"mutation {
            fetchSourceManga(input: { source: "0", type: POPULAR, page: 1 }) {
                hasNextPage
                mangas { id title sourceId inLibrary }
            }
        }"#,
    )
    .await;
    let manga_id = browse["data"]["fetchSourceManga"]["mangas"][0]["id"]
        .as_i64()
        .unwrap_or(0);
    assert!(manga_id > 0);
    assert_eq!(
        browse["data"]["fetchSourceManga"]["mangas"][0]["title"],
        "Compat Manga"
    );

    // 4. Add to library via updateManga & sync chapters via fetchMangaAndChapters
    let upd = post_gql(
        &app,
        &format!(
            "mutation {{
                updateManga(input: {{ id: {manga_id}, patch: {{ inLibrary: true }} }}) {{
                    manga {{ id inLibrary }}
                }}
                fetchMangaAndChapters(input: {{ id: {manga_id} }}) {{
                    manga {{ title chapterCount unreadCount }}
                    chapters {{ id name chapterNumber }}
                }}
            }}"
        ),
    )
    .await;
    assert_eq!(upd["data"]["updateManga"]["manga"]["inLibrary"], true);
    let chapter_id = upd["data"]["fetchMangaAndChapters"]["chapters"][0]["id"]
        .as_i64()
        .unwrap_or(0);
    assert!(chapter_id > 0);

    // 5. Resolve chapter pages via fetchChapterPages & update progress via updateChapter
    let pages_res = post_gql(
        &app,
        &format!(
            "mutation {{
                fetchChapterPages(input: {{ chapterId: {chapter_id} }}) {{
                    pages
                    chapter {{ id }}
                }}
                updateChapter(input: {{ id: {chapter_id}, patch: {{ isRead: true, lastPageRead: 1, isBookmarked: true }} }}) {{
                    chapter {{ isRead lastPageRead isBookmarked }}
                }}
            }}"
        ),
    )
    .await;
    assert_eq!(
        pages_res["data"]["fetchChapterPages"]["pages"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        pages_res["data"]["updateChapter"]["chapter"]["isRead"],
        true
    );
    assert_eq!(
        pages_res["data"]["updateChapter"]["chapter"]["isBookmarked"],
        true
    );

    // 6. Legacy media routes: /api/v1/settings/about, /api/v1/manga/{id}/thumbnail, /api/v1/manga/{id}/chapter/1/page/0
    for uri in [
        "/api/v1/settings/about".to_owned(),
        format!("/api/v1/manga/{manga_id}/thumbnail"),
        format!("/api/v1/manga/{manga_id}/chapter/1/page/0"),
    ] {
        if let Ok(req) = Request::builder().uri(&uri).body(Body::empty()) {
            let Ok(resp) = app.clone().oneshot(req).await;
            assert_eq!(resp.status(), StatusCode::OK, "failed legacy route {uri}");
        }
    }

    // 7. Verify live GraphQL Subscription stream (`downloadChanged`) emits initial snapshot + state update
    let schema = build_schema(Arc::clone(&engine));
    let mut sub_stream =
        schema.execute_stream("subscription { downloadChanged { state queue { chapterId } } }");

    let first_ev = sub_stream.next().await;
    assert!(first_ev.is_some());
    if let Some(resp) = first_ev {
        let json_ev = serde_json::to_value(resp).unwrap_or(Value::Null);
        assert_eq!(json_ev["data"]["downloadChanged"]["state"], "STARTED");
    }

    engine.pause_downloads();
    let second_ev = sub_stream.next().await;
    assert!(second_ev.is_some());
    if let Some(resp) = second_ev {
        let json_ev = serde_json::to_value(resp).unwrap_or(Value::Null);
        assert_eq!(json_ev["data"]["downloadChanged"]["state"], "STOPPED");
    }
    drop(sub_stream);

    // 8. Verify upstream Suwayomi-WebUI parity queries/mutations: settings, setSettings, *.meta, source.filters, updateStatusChanged
    let settings_res = post_gql(
        &app,
        r#"mutation {
            setSettings(input: { settings: { webUIFlavor: "Custom", maxSourcesInParallel: 6 } }) {
                settings { webUIFlavor maxSourcesInParallel downloadAsCbz }
            }
            setGlobalMeta(input: { meta: { key: "theme", value: "oled-dark" } }) {
                meta { key value }
            }
        }"#,
    )
    .await;
    assert_eq!(
        settings_res["data"]["setSettings"]["settings"]["webUIFlavor"],
        "Custom"
    );
    assert_eq!(
        settings_res["data"]["setSettings"]["settings"]["maxSourcesInParallel"],
        6
    );
    assert_eq!(
        settings_res["data"]["setGlobalMeta"]["meta"]["value"],
        "oled-dark"
    );

    let meta_res = post_gql(
        &app,
        &format!(
            "mutation {{
                setMangaMeta(input: {{ id: {manga_id}, key: \"readerMode\", value: \"rtl\" }}) {{
                    manga {{ id meta {{ key value }} }}
                }}
            }}"
        ),
    )
    .await;
    assert_eq!(
        meta_res["data"]["setMangaMeta"]["manga"]["meta"][0]["value"],
        "rtl"
    );

    let boot_query = post_gql(
        &app,
        "query {
            settings { webUIFlavor downloadAsCbz }
            metas { totalCount nodes { key value } }
            updateStatus { isRunning total completed }
            sources { nodes { iconUrl filters { id name } preferences { key value } } }
        }",
    )
    .await;
    assert_eq!(boot_query["data"]["settings"]["webUIFlavor"], "Custom");
    assert_eq!(boot_query["data"]["metas"]["totalCount"], 1);
    assert_eq!(boot_query["data"]["updateStatus"]["isRunning"], false);

    let mut upd_sub =
        schema.execute_stream("subscription { updateStatusChanged { isRunning total completed } }");
    let first_upd = upd_sub.next().await;
    assert!(first_upd.is_some());
    drop(upd_sub);

    engine.shutdown().await;
}
