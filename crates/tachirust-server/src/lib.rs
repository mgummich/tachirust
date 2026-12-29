//! TachiRust server bootstrap, CLI/TOML/environment configuration, and container liveness probe.

mod config;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use tachirust_api::{ApiRouterConfig, BasicAuthCredentials, IpCidr, build_router_with_config};
use tachirust_domain::{DomainError, DomainResult};
use tachirust_engine::{AppEngine, BackupConfig, EngineConfig, UpdaterConfig};
use tachirust_net::{HardenedHttpClient, NetworkConfig};
use tachirust_sources::{LocalSource, MangaDexSource, SourceRegistry, WasmSandboxLimits};
use tachirust_storage::DataPaths;

use crate::config::{CliAction, parse_cli_and_load_config};

/// Parses CLI arguments and configuration, runs `--healthcheck` or starts the HTTP/OPDS server,
/// and flushes background workers + SQLite WAL cleanly on `SIGINT` / `SIGTERM`.
pub async fn run() -> DomainResult<()> {
    let cfg = match parse_cli_and_load_config()? {
        CliAction::PrintHelp => {
            println!(
                "tachirust {}\n\
                 100% safe-Rust, JVM-free manga library & OPDS-PSE server\n\n\
                 USAGE:\n  \
                   tachirust [--config <PATH>]\n  \
                   tachirust --healthcheck [--config <PATH>]\n\n\
                 OPTIONS:\n  \
                   -c, --config <PATH>   Path to TOML configuration file (default: ./config.toml if present)\n  \
                   --healthcheck         Probe local HTTP liveness endpoint and exit 0/1 (for containers)\n  \
                   -V, --version         Print version information\n  \
                   -h, --help            Print help",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        CliAction::PrintVersion => {
            println!("tachirust {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        CliAction::Healthcheck(cfg) => {
            return run_healthcheck(&cfg).await;
        }
        CliAction::Run(cfg) => *cfg,
    };

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&cfg.server.log_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    let bind_addr: SocketAddr = cfg.server.bind_addr.parse().map_err(|e| {
        DomainError::Validation(format!(
            "invalid server.bind_addr '{}': {e}",
            cfg.server.bind_addr
        ))
    })?;

    let trusted_proxies: Vec<IpCidr> = cfg
        .server
        .trusted_proxies
        .iter()
        .map(|raw| IpCidr::parse(raw))
        .collect::<DomainResult<Vec<_>>>()?;

    let basic_auth = match (
        cfg.auth.username.as_deref().filter(|s| !s.is_empty()),
        cfg.auth.password.as_deref().filter(|s| !s.is_empty()),
    ) {
        (Some(u), Some(p)) => Some(BasicAuthCredentials::new(u, p)),
        (Some(_), None) | (None, Some(_)) => {
            return Err(DomainError::Validation(
                "both auth.username and auth.password must be set when enabling Basic Auth"
                    .to_owned(),
            ));
        }
        (None, None) => None,
    };

    if !bind_addr.ip().is_loopback() && basic_auth.is_none() {
        warn!(
            %bind_addr,
            "binding to non-loopback address without authentication enabled; set [auth] credentials or reverse-proxy auth"
        );
    }

    let paths = DataPaths::initialize(&cfg.server.data_dir).await?;

    let http = HardenedHttpClient::new(NetworkConfig {
        user_agent: cfg.network.user_agent,
        request_timeout: Duration::from_secs(cfg.network.request_timeout_secs),
        min_host_interval: Duration::from_millis(cfg.network.min_host_interval_ms),
        allow_private_ips: cfg.network.allow_private_ips,
        flaresolverr_url: cfg.network.flaresolverr_url,
        proxy_url: cfg.network.proxy_url,
        cookie_jar_path: Some(paths.root.join("cookies.json")),
    })?;

    let registry = SourceRegistry::new();
    registry.register(Arc::new(LocalSource::new(paths.local_dir.clone())?))?;
    registry.register(Arc::new(MangaDexSource::new(http.clone(), "en")?))?;

    let engine = AppEngine::start(
        paths,
        EngineConfig {
            sqlite_read_connections: cfg.storage.sqlite_read_connections,
            page_cache_max_mib: cfg.storage.page_cache_max_mib,
            concurrent_downloads: cfg.downloads.concurrent_chapters,
            max_concurrent_per_source: cfg.downloads.max_concurrent_per_source,
            delete_after_read: cfg.downloads.delete_after_read,
            wasm_limits: WasmSandboxLimits {
                max_memory_bytes: cfg.wasm.max_memory_mib.saturating_mul(1024 * 1024),
                fuel_budget: cfg.wasm.fuel_budget,
                epoch_deadline_secs: cfg.wasm.epoch_deadline_secs,
            },
            updater: UpdaterConfig {
                interval_secs: cfg.updater.interval_secs,
                skip_completed: cfg.updater.skip_completed,
                skip_unread: cfg.updater.skip_unread,
                skip_unstarted: cfg.updater.skip_unstarted,
                auto_download_new_chapters: cfg.updater.auto_download_new_chapters,
                auto_download_scanlators: cfg.updater.auto_download_scanlators,
                exclude_scanlators: cfg.updater.exclude_scanlators,
            },
            backup: BackupConfig {
                interval_secs: cfg.backups.interval_secs,
                max_retained: cfg.backups.max_retained,
            },
            // One decoded page may take 128 MiB.
            max_concurrent_transcodes: 1,
        },
        registry,
        http,
    )
    .await?;

    let compat_routes = build_optional_compat_router(&engine, cfg.server.enable_suwayomi_compat);
    let router = build_router_with_config(
        Arc::clone(&engine),
        ApiRouterConfig::new()
            .with_auth(basic_auth)
            .with_embedded_ui(cfg.server.enable_embedded_ui)
            .with_extra_routes(compat_routes)
            .with_allowed_hosts(cfg.server.allowed_hosts)
            .with_trusted_proxies(trusted_proxies),
    );
    let listener = TcpListener::bind(bind_addr).await.map_err(|e| {
        DomainError::Network(format!("failed binding TCP listener on {bind_addr}: {e}"))
    })?;

    info!(
        version = env!("CARGO_PKG_VERSION"),
        %bind_addr,
        data_dir = %cfg.server.data_dir,
        web_ui = %format!("http://{bind_addr}/"),
        rest_api = %format!("http://{bind_addr}/api/v1/health"),
        opds_feed = %format!("http://{bind_addr}/api/opds/v1.2"),
        suwayomi_graphql = cfg.server.enable_suwayomi_compat && cfg!(feature = "compat-suwayomi"),
        "TachiRust server listening"
    );

    let stopping = Arc::clone(&engine);
    let serve_res = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        stopping.begin_shutdown();
    })
    .await;

    info!("shutting down workers and flushing SQLite WAL...");
    engine.shutdown().await;

    if let Err(err) = serve_res {
        error!(error = %err, "HTTP server exited with error");
        return Err(DomainError::Network(err.to_string()));
    }

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

fn build_optional_compat_router(engine: &Arc<AppEngine>, enabled: bool) -> axum::Router {
    #[cfg(feature = "compat-suwayomi")]
    if enabled {
        return tachirust_compat_suwayomi::build_compat_router(Arc::clone(engine));
    }
    #[cfg(not(feature = "compat-suwayomi"))]
    let _ = (engine, enabled);
    axum::Router::new()
}

async fn run_healthcheck(cfg: &crate::config::AppConfig) -> DomainResult<()> {
    let configured: SocketAddr = cfg.server.bind_addr.parse().map_err(|e| {
        DomainError::Validation(format!(
            "invalid server.bind_addr '{}': {e}",
            cfg.server.bind_addr
        ))
    })?;
    let target_ip = if configured.ip().is_unspecified() {
        match configured.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        }
    } else {
        configured.ip()
    };
    let addr = SocketAddr::new(target_ip, configured.port());

    let probe = async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|e| DomainError::Network(format!("healthcheck connect {addr} failed: {e}")))?;
        stream
            .write_all(
                b"GET /api/v1/health/live HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .map_err(|e| DomainError::Network(format!("healthcheck write failed: {e}")))?;
        let mut buf = [0_u8; 512];
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| DomainError::Network(format!("healthcheck read failed: {e}")))?;
        let head = String::from_utf8_lossy(&buf[..n]);
        if head.starts_with("HTTP/1.1 200 ") || head.starts_with("HTTP/1.0 200 ") {
            Ok(())
        } else {
            let status_line = head.lines().next().unwrap_or("<empty>");
            Err(DomainError::Network(format!(
                "unhealthy HTTP response: {status_line}"
            )))
        }
    };

    tokio::time::timeout(Duration::from_secs(4), probe)
        .await
        .map_err(|_| DomainError::Network(format!("healthcheck against {addr} timed out")))?
}
