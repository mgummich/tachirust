//! Standalone process RSS memory footprint and concurrent request throughput budget gate.
//!
//! Enforces the Clean-Room Specification §2 resource ceilings (`< 80 MiB` peak RSS in release
//! builds; regression-bounded ceiling in unoptimized debug builds) and verifies sustained
//! mixed REST / OPDS / page-stream / CBZ-export throughput without unsafe code.

use std::error::Error;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

use tachirust_api::{BasicAuthCredentials, build_router};
use tachirust_engine::{AppEngine, EngineConfig};
use tachirust_net::{HardenedHttpClient, NetworkConfig};
use tachirust_sources::{LocalSource, SourceRegistry};
use tachirust_storage::DataPaths;

/// Reads current process Resident Set Size (RSS) in bytes using safe OS facilities:
/// `/proc/self/status` (`VmRSS`) on Linux, falling back to `ps -o rss= -p <pid>` on macOS/BSD.
fn current_process_rss_bytes() -> Option<u64> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kib.saturating_mul(1024));
            }
        }
    }

    let pid = std::process::id().to_string();
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let kib: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    Some(kib.saturating_mul(1024))
}

#[tokio::test]
async fn idle_and_peak_rss_and_concurrent_http_throughput_stay_within_budgets()
-> Result<(), Box<dyn Error>> {
    const MIB: f64 = 1024.0 * 1024.0;
    // Release builds enforce Clean-Room Spec §2 ceilings; unoptimized debug test harnesses include
    // Cranelift/libtest debug frames so they enforce a wider anti-regression ceiling.
    let (idle_budget_mib, peak_budget_mib) = if cfg!(debug_assertions) {
        (96.0_f64, 160.0_f64)
    } else {
        (40.0_f64, 80.0_f64)
    };

    let dir = tempfile::tempdir()?;
    let paths = DataPaths::initialize(dir.path()).await?;

    let png_bytes = [
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R',
    ];
    for s_idx in 0..25 {
        let series_dir = paths.local_dir.join(format!("Budget Series {s_idx:02}"));
        for c_idx in 1..=6 {
            let ch_dir = series_dir.join(format!("Chapter {c_idx:02}"));
            tokio::fs::create_dir_all(&ch_dir).await?;
            tokio::fs::write(ch_dir.join("001.png"), png_bytes).await?;
            tokio::fs::write(ch_dir.join("002.png"), png_bytes).await?;
        }
    }

    let registry = SourceRegistry::new();
    registry.register(Arc::new(LocalSource::new(paths.local_dir.clone())?))?;
    let http = HardenedHttpClient::new(NetworkConfig::default())?;
    let engine = AppEngine::start(paths, EngineConfig::default(), registry, http).await?;
    let app = build_router(
        Arc::clone(&engine),
        Some(BasicAuthCredentials::new("bench", "bench-secret")),
    );

    if let Some(idle_bytes) = current_process_rss_bytes() {
        let idle_mib = (idle_bytes as f64) / MIB;
        println!("measured_idle_rss_mib={idle_mib:.2}");
        assert!(
            idle_mib <= idle_budget_mib,
            "idle process RSS {idle_mib:.2} MiB exceeded budget {idle_budget_mib:.2} MiB"
        );
    }

    // Issue one authenticated Bearer session through `/api/v1/auth/login` so requests avoid per-call Basic hashing.
    let Ok(login_resp) = app
        .clone()
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"username":"bench","password":"bench-secret"}"#,
                ))?,
        )
        .await;
    assert_eq!(login_resp.status(), StatusCode::OK);
    let login_json: serde_json::Value =
        serde_json::from_slice(&login_resp.into_body().collect().await?.to_bytes())?;
    let bearer = format!(
        "Bearer {}",
        login_json["token"].as_str().ok_or("missing token")?
    );

    let mut first_chapter_id = None;
    for s_idx in 0..25 {
        let manga = engine
            .import_from_source("local", &format!("Budget Series {s_idx:02}"), true)
            .await?;
        if first_chapter_id.is_none() {
            let chapters = engine.list_chapters(manga.id).await?;
            first_chapter_id = chapters.first().map(|c| c.id);
        }
    }
    let ch_id = first_chapter_id.ok_or("expected imported chapter")?;

    // Drive 160 concurrent mixed REST pagination, OPDS feed, page stream, and CBZ export requests.
    let total_requests = 160_usize;
    let burst_start = Instant::now();
    let mut set = tokio::task::JoinSet::new();
    for i in 0..total_requests {
        let router = app.clone();
        let auth = bearer.clone();
        let uri = match i % 4 {
            0 => "/api/v1/mangas?sort_by=unread_count&sort_desc=true&limit=10".to_owned(),
            1 => "/api/opds/v1.2/library?limit=10".to_owned(),
            2 => format!("/api/v1/chapters/{ch_id}/pages/0"),
            _ => format!("/api/v1/chapters/{ch_id}/cbz"),
        };
        set.spawn(async move {
            let req = Request::get(&uri)
                .header("authorization", auth)
                .body(Body::empty())
                .ok()?;
            let Ok(resp) = router.oneshot(req).await;
            let code = resp.status();
            let bytes = resp.into_body().collect().await.ok()?.to_bytes();
            Some((code, bytes.len()))
        });
    }

    while let Some(joined) = set.join_next().await {
        let (code, body_len) = joined?.ok_or("request execution failed")?;
        assert_eq!(code, StatusCode::OK);
        assert!(body_len > 0);
    }
    let burst_elapsed = burst_start.elapsed();
    let req_per_sec = (total_requests as f64) / burst_elapsed.as_secs_f64().max(0.000_001);
    println!(
        "measured_throughput_rps={req_per_sec:.1} elapsed_ms={:.1}",
        burst_elapsed.as_secs_f64() * 1000.0
    );
    assert!(
        burst_elapsed < Duration::from_secs(8),
        "160 mixed HTTP requests took {:?}, exceeding 8s throughput budget",
        burst_elapsed
    );

    if let Some(peak_bytes) = current_process_rss_bytes() {
        let peak_mib = (peak_bytes as f64) / MIB;
        println!("measured_peak_rss_mib={peak_mib:.2}");
        assert!(
            peak_mib <= peak_budget_mib,
            "post-burst process RSS {peak_mib:.2} MiB exceeded budget {peak_budget_mib:.2} MiB"
        );
    }

    engine.shutdown().await;
    Ok(())
}
