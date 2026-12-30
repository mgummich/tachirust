use std::path::{Path, PathBuf};

use serde::Deserialize;

use tachirust_domain::{DomainError, DomainResult};

pub(crate) enum CliAction {
    PrintHelp,
    PrintVersion,
    Healthcheck(Box<AppConfig>),
    Run(Box<AppConfig>),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AppConfig {
    pub(crate) server: ServerSection,
    pub(crate) auth: AuthSection,
    pub(crate) storage: StorageSection,
    pub(crate) network: NetworkSection,
    pub(crate) downloads: DownloadsSection,
    pub(crate) wasm: WasmSection,
    pub(crate) updater: UpdaterSection,
    pub(crate) backups: BackupsSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct ServerSection {
    pub(crate) bind_addr: String,
    pub(crate) data_dir: String,
    pub(crate) log_level: String,
    pub(crate) enable_embedded_ui: bool,
    pub(crate) enable_suwayomi_compat: bool,
    pub(crate) allowed_hosts: Vec<String>,
    pub(crate) trusted_proxies: Vec<String>,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:4567".to_owned(),
            data_dir: "./data".to_owned(),
            log_level: "info".to_owned(),
            enable_embedded_ui: true,
            enable_suwayomi_compat: true,
            allowed_hosts: Vec::new(),
            trusted_proxies: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AuthSection {
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct StorageSection {
    pub(crate) sqlite_read_connections: u32,
    pub(crate) page_cache_max_mib: u64,
}

impl Default for StorageSection {
    fn default() -> Self {
        Self {
            sqlite_read_connections: 8,
            page_cache_max_mib: 512,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct NetworkSection {
    pub(crate) user_agent: String,
    pub(crate) request_timeout_secs: u64,
    pub(crate) min_host_interval_ms: u64,
    pub(crate) allow_private_ips: bool,
    pub(crate) flaresolverr_url: Option<String>,
    pub(crate) proxy_url: Option<String>,
}

impl Default for NetworkSection {
    fn default() -> Self {
        Self {
            user_agent: format!("TachiRust/{}", env!("CARGO_PKG_VERSION")),
            request_timeout_secs: 30,
            min_host_interval_ms: 250,
            allow_private_ips: false,
            flaresolverr_url: None,
            proxy_url: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct DownloadsSection {
    pub(crate) concurrent_chapters: usize,
    pub(crate) max_concurrent_per_source: usize,
    pub(crate) delete_after_read: bool,
}

impl Default for DownloadsSection {
    fn default() -> Self {
        Self {
            concurrent_chapters: 2,
            max_concurrent_per_source: 1,
            delete_after_read: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct WasmSection {
    pub(crate) max_memory_mib: usize,
    pub(crate) fuel_budget: u64,
    pub(crate) epoch_deadline_secs: u64,
}

impl Default for WasmSection {
    fn default() -> Self {
        Self {
            max_memory_mib: 32,
            fuel_budget: 50_000_000,
            epoch_deadline_secs: 20,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct UpdaterSection {
    pub(crate) interval_secs: u64,
    pub(crate) skip_completed: bool,
    pub(crate) skip_unread: bool,
    pub(crate) skip_unstarted: bool,
    pub(crate) auto_download_new_chapters: bool,
    pub(crate) auto_download_scanlators: Vec<String>,
    pub(crate) exclude_scanlators: Vec<String>,
}

impl Default for UpdaterSection {
    fn default() -> Self {
        Self {
            interval_secs: 0,
            skip_completed: true,
            skip_unread: false,
            skip_unstarted: false,
            auto_download_new_chapters: false,
            auto_download_scanlators: Vec::new(),
            exclude_scanlators: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct BackupsSection {
    pub(crate) interval_secs: u64,
    pub(crate) max_retained: usize,
}

impl Default for BackupsSection {
    fn default() -> Self {
        Self {
            interval_secs: 0,
            max_retained: 7,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedCliArgs {
    PrintHelp,
    PrintVersion,
    Run {
        config_path: Option<PathBuf>,
        healthcheck: bool,
    },
}

fn parse_cli_args<I, S>(raw_args: I) -> DomainResult<ParsedCliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = raw_args.into_iter();
    let mut explicit_config_path: Option<PathBuf> = None;
    let mut healthcheck = false;

    while let Some(arg) = args.next() {
        match arg.as_ref() {
            "-h" | "--help" => return Ok(ParsedCliArgs::PrintHelp),
            "-V" | "--version" => return Ok(ParsedCliArgs::PrintVersion),
            "--healthcheck" => healthcheck = true,
            "-c" | "--config" => {
                let p = args.next().ok_or_else(|| {
                    DomainError::Validation("missing file path after --config".to_owned())
                })?;
                explicit_config_path = Some(PathBuf::from(p.as_ref()));
            }
            other => {
                return Err(DomainError::Validation(format!(
                    "unrecognized CLI argument '{other}' (try --help)"
                )));
            }
        }
    }

    Ok(ParsedCliArgs::Run {
        config_path: explicit_config_path,
        healthcheck,
    })
}

pub(crate) fn parse_cli_and_load_config() -> DomainResult<CliAction> {
    let (mut explicit_config_path, healthcheck_mode) =
        match parse_cli_args(std::env::args().skip(1))? {
            ParsedCliArgs::PrintHelp => return Ok(CliAction::PrintHelp),
            ParsedCliArgs::PrintVersion => return Ok(CliAction::PrintVersion),
            ParsedCliArgs::Run {
                config_path,
                healthcheck,
            } => (config_path, healthcheck),
        };

    if explicit_config_path.is_none()
        && let Ok(env_cfg) = std::env::var("TACHIRUST_CONFIG")
        && !env_cfg.trim().is_empty()
    {
        explicit_config_path = Some(PathBuf::from(env_cfg));
    }

    let mut cfg = match explicit_config_path {
        Some(ref path) => load_toml_file(path)?,
        None => {
            let default_path = Path::new("config.toml");
            if default_path.is_file() {
                load_toml_file(default_path)?
            } else {
                AppConfig::default()
            }
        }
    };

    apply_env_overrides(&mut cfg, |key| std::env::var(key).ok())?;
    if healthcheck_mode {
        Ok(CliAction::Healthcheck(Box::new(cfg)))
    } else {
        Ok(CliAction::Run(Box::new(cfg)))
    }
}

fn load_toml_file(path: &Path) -> DomainResult<AppConfig> {
    let content = std::fs::read_to_string(path).map_err(|e| {
        DomainError::Validation(format!("failed reading config '{}': {e}", path.display()))
    })?;
    toml::from_str(&content)
        .map_err(|e| DomainError::Validation(format!("invalid TOML in '{}': {e}", path.display())))
}

fn apply_env_overrides<F>(cfg: &mut AppConfig, lookup: F) -> DomainResult<()>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(v) = lookup("TACHIRUST_BIND_ADDR").filter(|v| !v.is_empty()) {
        cfg.server.bind_addr = v;
    }
    if let Some(v) = lookup("TACHIRUST_DATA_DIR").filter(|v| !v.is_empty()) {
        cfg.server.data_dir = v;
    }
    if let Some(v) = lookup("TACHIRUST_LOG_LEVEL").filter(|v| !v.is_empty()) {
        cfg.server.log_level = v;
    }
    if let Some(v) = lookup("TACHIRUST_AUTH_USERNAME") {
        cfg.auth.username = (!v.is_empty()).then_some(v);
    }
    if let Some(v) = lookup("TACHIRUST_AUTH_PASSWORD") {
        cfg.auth.password = (!v.is_empty()).then_some(v);
    }
    if let Some(v) = lookup("TACHIRUST_CONCURRENT_DOWNLOADS").filter(|v| !v.is_empty()) {
        cfg.downloads.concurrent_chapters = v.parse().map_err(|_| {
            DomainError::Validation(format!("invalid TACHIRUST_CONCURRENT_DOWNLOADS='{v}'"))
        })?;
    }
    if let Some(v) = lookup("TACHIRUST_MAX_DOWNLOADS_PER_SOURCE").filter(|v| !v.is_empty()) {
        cfg.downloads.max_concurrent_per_source = v.parse().map_err(|_| {
            DomainError::Validation(format!("invalid TACHIRUST_MAX_DOWNLOADS_PER_SOURCE='{v}'"))
        })?;
    }
    if let Some(v) = lookup("TACHIRUST_ALLOW_PRIVATE_IPS").filter(|v| !v.is_empty()) {
        cfg.network.allow_private_ips = matches!(v.as_str(), "1" | "true" | "TRUE" | "yes");
    }
    if let Some(v) = lookup("TACHIRUST_ENABLE_EMBEDDED_UI").filter(|v| !v.is_empty()) {
        cfg.server.enable_embedded_ui = matches!(v.as_str(), "1" | "true" | "TRUE" | "yes");
    }
    if let Some(v) = lookup("TACHIRUST_ENABLE_SUWAYOMI_COMPAT").filter(|v| !v.is_empty()) {
        cfg.server.enable_suwayomi_compat = matches!(v.as_str(), "1" | "true" | "TRUE" | "yes");
    }
    if let Some(v) = lookup("TACHIRUST_ALLOWED_HOSTS").filter(|v| !v.trim().is_empty()) {
        cfg.server.allowed_hosts = v
            .split(',')
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(v) = lookup("TACHIRUST_TRUSTED_PROXIES") {
        cfg.server.trusted_proxies = v
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(v) = lookup("TACHIRUST_FLARESOLVERR_URL") {
        cfg.network.flaresolverr_url = (!v.trim().is_empty()).then_some(v);
    }
    if let Some(v) = lookup("TACHIRUST_PROXY_URL") {
        cfg.network.proxy_url = (!v.trim().is_empty()).then_some(v);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// With "abort", a panic in one request or plugin call would end the whole server.
    #[test]
    fn release_build_survives_a_panic_in_one_task() {
        let manifest = include_str!("../../../Cargo.toml").parse::<toml::Table>();
        let release = manifest
            .ok()
            .and_then(|m| m.get("profile")?.get("release").cloned());
        assert!(release.is_some());
        let strategy = release.as_ref().and_then(|r| r.get("panic")?.as_str());
        assert_ne!(strategy, Some("abort"));
    }

    #[test]
    fn cli_parses_flags_and_rejects_invalid_arguments() {
        assert_eq!(
            parse_cli_args(["--help"]).ok(),
            Some(ParsedCliArgs::PrintHelp)
        );
        assert_eq!(
            parse_cli_args(["-V"]).ok(),
            Some(ParsedCliArgs::PrintVersion)
        );
        assert_eq!(
            parse_cli_args(["--healthcheck", "--config", "/etc/tachirust.toml"]).ok(),
            Some(ParsedCliArgs::Run {
                config_path: Some(PathBuf::from("/etc/tachirust.toml")),
                healthcheck: true,
            })
        );
        assert!(parse_cli_args(["--config"]).is_err());
        assert!(parse_cli_args(["--unknown-flag"]).is_err());
    }

    #[test]
    fn toml_and_env_overrides_merge_in_expected_precedence() {
        let toml_src = r#"
            [server]
            bind_addr = "127.0.0.1:9000"
            [downloads]
            concurrent_chapters = 4
        "#;
        let parsed = toml::from_str::<AppConfig>(toml_src);
        assert!(parsed.is_ok());
        let Ok(mut cfg) = parsed else {
            panic!("test setup failed: cfg")
        };

        let env_map = HashMap::from([
            ("TACHIRUST_BIND_ADDR", "0.0.0.0:4567".to_owned()),
            (
                "TACHIRUST_ALLOWED_HOSTS",
                "manga.example.com, read.example.org".to_owned(),
            ),
            (
                "TACHIRUST_TRUSTED_PROXIES",
                "127.0.0.1/32, ::1/128, 172.16.0.0/12".to_owned(),
            ),
            ("TACHIRUST_MAX_DOWNLOADS_PER_SOURCE", "2".to_owned()),
            ("TACHIRUST_PROXY_URL", "socks5://127.0.0.1:1080".to_owned()),
        ]);
        assert!(apply_env_overrides(&mut cfg, |k| env_map.get(k).cloned()).is_ok());
        assert_eq!(cfg.server.bind_addr, "0.0.0.0:4567");
        assert_eq!(cfg.downloads.concurrent_chapters, 4);
        assert_eq!(cfg.downloads.max_concurrent_per_source, 2);
        assert_eq!(
            cfg.server.allowed_hosts,
            vec!["manga.example.com", "read.example.org"]
        );
        assert_eq!(
            cfg.server.trusted_proxies,
            vec!["127.0.0.1/32", "::1/128", "172.16.0.0/12"]
        );
        assert_eq!(
            cfg.network.proxy_url.as_deref(),
            Some("socks5://127.0.0.1:1080")
        );

        let bad_env =
            HashMap::from([("TACHIRUST_CONCURRENT_DOWNLOADS", "not-a-number".to_owned())]);
        assert!(apply_env_overrides(&mut cfg, |k| bad_env.get(k).cloned()).is_err());
    }
}
