//! Dynamic WASM (`.wasm` / `.aix`) and Declarative (`.toml`) plugin installer, startup loader,
//! SHA-256 package verifier, and remote repository catalog sync.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use url::Url;

use tachirust_domain::{
    ContentRating, DomainError, DomainEvent, DomainResult, DriverKind, MangaSource, PluginRepo,
    RemotePluginEntry, SourceDescriptor, SourceSlug,
};
use tachirust_sources::{
    AidokuAixSource, DeclarativeSource, DeclarativeSourceSpec, WasmNativeSource, WasmPluginManifest,
};
use tachirust_storage::sanitize_filename;

use crate::AppEngine;

const MAX_PLUGIN_PACKAGE_BYTES: usize = 16 * 1024 * 1024;

impl AppEngine {
    pub(crate) async fn ensure_plugin_subdirs(plugins_root: &Path) -> DomainResult<()> {
        for sub in ["wasm", "aix", "declarative"] {
            tokio::fs::create_dir_all(plugins_root.join(sub))
                .await
                .map_err(|e| {
                    DomainError::Storage(format!("failed creating plugins/{sub} directory: {e}"))
                })?;
        }
        Ok(())
    }

    /// Auto-discovers and loads persisted `.toml`, `.aix`, and `.wasm` plugins on server startup.
    pub async fn load_installed_plugins_from_disk(&self) -> DomainResult<usize> {
        let mut loaded = 0_usize;

        // 1. Declarative TOML scrapers
        let decl_dir = self.plugins_dir.join("declarative");
        if let Ok(mut rd) = tokio::fs::read_dir(&decl_dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                    continue;
                }
                match tokio::fs::read_to_string(&path).await {
                    Ok(raw) => match self
                        .register_declarative_from_str(&raw, Some(&path), None)
                        .await
                    {
                        Ok(_) => loaded += 1,
                        Err(err) => {
                            warn!(path = %path.display(), error = %err, "skipping invalid declarative plugin")
                        }
                    },
                    Err(err) => {
                        warn!(path = %path.display(), error = %err, "failed reading declarative plugin")
                    }
                }
            }
        }

        // 2. Aidoku .aix packages
        let aix_dir = self.plugins_dir.join("aix");
        if let Ok(mut rd) = tokio::fs::read_dir(&aix_dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("aix") {
                    continue;
                }
                match tokio::fs::read(&path).await {
                    Ok(bytes) => match self.register_aix_loaded(&bytes, Some(&path), None).await {
                        Ok(_) => loaded += 1,
                        Err(err) => {
                            warn!(path = %path.display(), error = %err, "skipping invalid .aix plugin")
                        }
                    },
                    Err(err) => {
                        warn!(path = %path.display(), error = %err, "failed reading .aix plugin")
                    }
                }
            }
        }

        // 3. TachiRust Native .wasm modules (with optional sidecar `<stem>.manifest.json`)
        let wasm_dir = self.plugins_dir.join("wasm");
        if let Ok(mut rd) = tokio::fs::read_dir(&wasm_dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("wasm") {
                    continue;
                }
                let sidecar = path.with_extension("manifest.json");
                let ext_manifest: Option<WasmPluginManifest> = if sidecar.is_file() {
                    tokio::fs::read(&sidecar)
                        .await
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                } else {
                    None
                };
                match tokio::fs::read(&path).await {
                    Ok(bytes) => {
                        match self
                            .register_wasm_loaded(&bytes, ext_manifest, Some(&path), None)
                            .await
                        {
                            Ok(_) => loaded += 1,
                            Err(err) => {
                                warn!(path = %path.display(), error = %err, "skipping invalid .wasm plugin")
                            }
                        }
                    }
                    Err(err) => {
                        warn!(path = %path.display(), error = %err, "failed reading .wasm plugin")
                    }
                }
            }
        }

        if loaded > 0 {
            info!(
                loaded_plugins = loaded,
                "loaded installed plugins from disk"
            );
        }
        Ok(loaded)
    }

    // -------------------------------------------------------------------------
    // Hot-Installation & Uninstallation
    // -------------------------------------------------------------------------

    pub async fn install_declarative_toml(
        &self,
        toml_raw: &str,
        repo_url: Option<&str>,
    ) -> DomainResult<SourceDescriptor> {
        let spec = DeclarativeSourceSpec::from_toml(toml_raw)?;
        let driver = DeclarativeSource::new(spec, self.http.clone())?;
        let slug_str = driver.descriptor().slug.as_str().to_owned();

        let target_path = self
            .plugins_dir
            .join("declarative")
            .join(format!("{}.toml", sanitize_filename(&slug_str)));
        write_file_atomic(&target_path, toml_raw.as_bytes()).await?;

        let desc = driver.descriptor().clone();
        self.db
            .upsert_installed_source(&desc, Some(&target_path.to_string_lossy()), repo_url)
            .await?;
        self.sources.register(Arc::new(driver))?;
        self.emit(DomainEvent::PluginInstalled {
            slug: desc.slug.clone(),
            driver_kind: desc.driver_kind,
        });
        Ok(desc)
    }

    pub async fn install_madara_preset(
        &self,
        slug: &str,
        name: &str,
        base_url: &str,
        lang: &str,
    ) -> DomainResult<SourceDescriptor> {
        let spec = DeclarativeSourceSpec::madara_preset(slug, name, base_url, lang)?;
        let toml_raw = spec.to_toml()?;
        self.install_declarative_toml(&toml_raw, None).await
    }

    pub async fn install_aix_bytes(
        &self,
        aix_bytes: &[u8],
        expected_sha256: Option<&str>,
        repo_url: Option<&str>,
    ) -> DomainResult<SourceDescriptor> {
        verify_optional_sha256(aix_bytes, expected_sha256)?;

        // Probe first to validate package & extract canonical slug before writing to disk.
        let probe = AidokuAixSource::from_aix_bytes(
            Arc::clone(&self.wasm_runtime),
            self.http.clone(),
            aix_bytes,
            serde_json::json!({}),
        )?;
        let slug_str = probe.descriptor().slug.as_str().to_owned();
        let saved_settings = self.db.get_source_settings(&slug_str).await?;
        probe.update_settings(saved_settings)?;

        let target_path = self
            .plugins_dir
            .join("aix")
            .join(format!("{}.aix", sanitize_filename(&slug_str)));
        write_file_atomic(&target_path, aix_bytes).await?;

        let desc = probe.descriptor().clone();
        self.db
            .upsert_installed_source(&desc, Some(&target_path.to_string_lossy()), repo_url)
            .await?;
        self.sources.register(Arc::new(probe))?;
        self.emit(DomainEvent::PluginInstalled {
            slug: desc.slug.clone(),
            driver_kind: desc.driver_kind,
        });
        Ok(desc)
    }

    pub async fn install_wasm_bytes(
        &self,
        wasm_bytes: &[u8],
        manifest: Option<WasmPluginManifest>,
        expected_sha256: Option<&str>,
        repo_url: Option<&str>,
    ) -> DomainResult<SourceDescriptor> {
        verify_optional_sha256(wasm_bytes, expected_sha256)?;

        let probe = WasmNativeSource::load(
            Arc::clone(&self.wasm_runtime),
            self.http.clone(),
            wasm_bytes,
            manifest.clone(),
            serde_json::json!({}),
        )
        .await?;
        let slug_str = probe.descriptor().slug.as_str().to_owned();
        let saved_settings = self.db.get_source_settings(&slug_str).await?;
        probe.update_settings(saved_settings)?;

        let stem = sanitize_filename(&slug_str);
        let wasm_path = self.plugins_dir.join("wasm").join(format!("{stem}.wasm"));
        write_file_atomic(&wasm_path, wasm_bytes).await?;

        if let Some(ref m) = manifest {
            let sidecar_path = self
                .plugins_dir
                .join("wasm")
                .join(format!("{stem}.manifest.json"));
            let m_bytes = serde_json::to_vec_pretty(m)
                .map_err(|e| DomainError::Internal(format!("manifest serialize error: {e}")))?;
            write_file_atomic(&sidecar_path, &m_bytes).await?;
        }

        let desc = probe.descriptor().clone();
        self.db
            .upsert_installed_source(&desc, Some(&wasm_path.to_string_lossy()), repo_url)
            .await?;
        self.sources.register(Arc::new(probe))?;
        self.emit(DomainEvent::PluginInstalled {
            slug: desc.slug.clone(),
            driver_kind: desc.driver_kind,
        });
        Ok(desc)
    }

    pub async fn install_plugin_from_url(
        &self,
        download_url: &str,
        driver_kind: DriverKind,
        expected_sha256: Option<&str>,
        repo_url: Option<&str>,
    ) -> DomainResult<SourceDescriptor> {
        let bytes = self
            .http
            .get_bytes_bounded(download_url, &BTreeMap::new(), MAX_PLUGIN_PACKAGE_BYTES)
            .await?;
        verify_optional_sha256(&bytes, expected_sha256)?;

        match driver_kind {
            DriverKind::WasmAix => self.install_aix_bytes(&bytes, None, repo_url).await,
            DriverKind::WasmWit => self.install_wasm_bytes(&bytes, None, None, repo_url).await,
            DriverKind::Declarative => {
                let raw = std::str::from_utf8(&bytes).map_err(|e| {
                    DomainError::Validation(format!("declarative TOML is not valid UTF-8: {e}"))
                })?;
                self.install_declarative_toml(raw, repo_url).await
            }
            DriverKind::Local | DriverKind::Native => Err(DomainError::Validation(
                "cannot dynamically install built-in 'local' or 'native' driver kinds".to_owned(),
            )),
        }
    }

    pub async fn uninstall_plugin(&self, slug_raw: &str) -> DomainResult<()> {
        let current = self.sources.get(slug_raw)?;
        let kind = current.descriptor().driver_kind;
        if matches!(kind, DriverKind::Local | DriverKind::Native) {
            return Err(DomainError::Validation(format!(
                "built-in source '{slug_raw}' cannot be uninstalled"
            )));
        }

        let removed_desc = self.sources.unregister(slug_raw)?;
        if let Some(pkg_str) = self.db.remove_or_disable_plugin_source(slug_raw).await? {
            let p = PathBuf::from(&pkg_str);
            if p.starts_with(&self.plugins_dir) && p.is_file() {
                let _ = tokio::fs::remove_file(&p).await;
                let sidecar = p.with_extension("manifest.json");
                if sidecar.is_file() {
                    let _ = tokio::fs::remove_file(sidecar).await;
                }
            }
        }

        self.emit(DomainEvent::PluginRemoved {
            slug: removed_desc.slug,
        });
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Per-Source Settings & Remote Repository Catalog
    // -------------------------------------------------------------------------

    pub async fn get_source_settings(&self, slug: &str) -> DomainResult<serde_json::Value> {
        let _ = self.sources.get(slug)?;
        self.db.get_source_settings(slug).await
    }

    pub async fn put_source_settings(
        &self,
        slug: &str,
        settings: serde_json::Value,
    ) -> DomainResult<serde_json::Value> {
        let _ = self.sources.get(slug)?;
        self.db.set_source_settings(slug, &settings).await?;

        // Hot-reload settings on disk-backed WASM / AIX plugins if present
        if let Ok(Some(pkg_str)) = self.db.get_source_pkg_path(slug).await {
            let path = PathBuf::from(pkg_str);
            if path.extension().and_then(|e| e.to_str()) == Some("aix") {
                if let Ok(bytes) = tokio::fs::read(&path).await {
                    let _ = self.register_aix_loaded(&bytes, Some(&path), None).await;
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("wasm") {
                let sidecar = path.with_extension("manifest.json");
                let ext = if sidecar.is_file() {
                    tokio::fs::read(&sidecar)
                        .await
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                } else {
                    None
                };
                if let Ok(bytes) = tokio::fs::read(&path).await {
                    let _ = self
                        .register_wasm_loaded(&bytes, ext, Some(&path), None)
                        .await;
                }
            }
        }

        self.db.get_source_settings(slug).await
    }

    pub async fn list_plugin_repos(&self) -> DomainResult<Vec<PluginRepo>> {
        self.db.list_plugin_repos().await
    }

    pub async fn add_plugin_repo(&self, url: &str, name: &str) -> DomainResult<PluginRepo> {
        let parsed = Url::parse(url.trim())
            .map_err(|e| DomainError::Validation(format!("invalid repository URL: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(DomainError::Validation(
                "plugin repository URL must use http or https".to_owned(),
            ));
        }
        self.db.upsert_plugin_repo(url, name).await
    }

    pub async fn remove_plugin_repo(&self, url: &str) -> DomainResult<()> {
        self.db.delete_plugin_repo(url).await
    }

    /// Fetches and merges remote plugin catalogs across all configured repositories
    /// (supporting both TachiRust native JSON indexes and Aidoku `index.min.json` repositories).
    pub async fn fetch_plugin_catalog(&self) -> DomainResult<Vec<RemotePluginEntry>> {
        let repos = self.db.list_plugin_repos().await?;
        let installed: HashMap<SourceSlug, u32> = self
            .sources
            .list()?
            .into_iter()
            .map(|d| (d.slug, d.version))
            .collect();

        let mut catalog = Vec::new();
        for repo in repos {
            let bytes = match self
                .http
                .get_bytes_bounded(&repo.url, &BTreeMap::new(), 4 * 1024 * 1024)
                .await
            {
                Ok(b) => b,
                Err(err) => {
                    warn!(repo = %repo.url, error = %err, "failed fetching plugin repo index");
                    continue;
                }
            };

            let entries = parse_repo_index_payload(&bytes, &repo.url, &installed)?;
            catalog.extend(entries);
            let _ = self.db.touch_plugin_repo_synced(&repo.url).await;
        }

        Ok(catalog)
    }

    // -------------------------------------------------------------------------
    // Internal Load Helpers
    // -------------------------------------------------------------------------

    async fn register_declarative_from_str(
        &self,
        raw: &str,
        pkg_path: Option<&Path>,
        repo_url: Option<&str>,
    ) -> DomainResult<SourceDescriptor> {
        let spec = DeclarativeSourceSpec::from_toml(raw)?;
        let driver = DeclarativeSource::new(spec, self.http.clone())?;
        let desc = driver.descriptor().clone();
        let pkg_str = pkg_path.map(|p| p.to_string_lossy().into_owned());
        self.db
            .upsert_installed_source(&desc, pkg_str.as_deref(), repo_url)
            .await?;
        self.sources.register(Arc::new(driver))?;
        Ok(desc)
    }

    async fn register_aix_loaded(
        &self,
        bytes: &[u8],
        pkg_path: Option<&Path>,
        repo_url: Option<&str>,
    ) -> DomainResult<SourceDescriptor> {
        let driver = AidokuAixSource::from_aix_bytes(
            Arc::clone(&self.wasm_runtime),
            self.http.clone(),
            bytes,
            serde_json::json!({}),
        )?;
        let slug_str = driver.descriptor().slug.as_str().to_owned();
        if let Ok(saved) = self.db.get_source_settings(&slug_str).await {
            let _ = driver.update_settings(saved);
        }
        let desc = driver.descriptor().clone();
        let pkg_str = pkg_path.map(|p| p.to_string_lossy().into_owned());
        self.db
            .upsert_installed_source(&desc, pkg_str.as_deref(), repo_url)
            .await?;
        self.sources.register(Arc::new(driver))?;
        Ok(desc)
    }

    async fn register_wasm_loaded(
        &self,
        bytes: &[u8],
        ext_manifest: Option<WasmPluginManifest>,
        pkg_path: Option<&Path>,
        repo_url: Option<&str>,
    ) -> DomainResult<SourceDescriptor> {
        let driver = WasmNativeSource::load(
            Arc::clone(&self.wasm_runtime),
            self.http.clone(),
            bytes,
            ext_manifest,
            serde_json::json!({}),
        )
        .await?;
        let slug_str = driver.descriptor().slug.as_str().to_owned();
        if let Ok(saved) = self.db.get_source_settings(&slug_str).await {
            let _ = driver.update_settings(saved);
        }
        let desc = driver.descriptor().clone();
        let pkg_str = pkg_path.map(|p| p.to_string_lossy().into_owned());
        self.db
            .upsert_installed_source(&desc, pkg_str.as_deref(), repo_url)
            .await?;
        self.sources.register(Arc::new(driver))?;
        Ok(desc)
    }
}

pub fn parse_repo_index_payload(
    json_bytes: &[u8],
    repo_url: &str,
    installed: &HashMap<SourceSlug, u32>,
) -> DomainResult<Vec<RemotePluginEntry>> {
    let raw: CombinedRepoIndex = serde_json::from_slice(json_bytes)
        .map_err(|e| DomainError::Validation(format!("invalid plugin repo index JSON: {e}")))?;

    let base_url = Url::parse(repo_url).ok();
    let mut out = Vec::new();

    // 1. Native TachiRust plugin entries
    for p in raw.plugins {
        let Ok(slug) = SourceSlug::parse(&p.slug) else {
            continue;
        };
        let dl = resolve_repo_asset(&p.download_url, base_url.as_ref());
        let installed_version = installed.get(&slug).copied();
        out.push(RemotePluginEntry {
            slug,
            name: p.name,
            lang: p.lang.unwrap_or_else(|| "multi".to_owned()),
            version: p.version,
            driver_kind: DriverKind::from_db(&p.driver_kind),
            content_rating: ContentRating::from_i64(i64::from(p.content_rating)),
            download_url: dl,
            sha256: p.sha256,
            base_url: p.base_url,
            repo_url: repo_url.to_owned(),
            installed_version,
        });
    }

    // 2. Aidoku `index.min.json` entries (`sources` array)
    for s in raw.sources {
        let clean_id: String = s
            .id
            .to_ascii_lowercase()
            .chars()
            .map(|c| {
                if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let Ok(slug) = SourceSlug::parse(format!("aix.{}", clean_id.trim_matches('.'))) else {
            continue;
        };
        let dl = resolve_repo_asset(&s.file, base_url.as_ref());
        let installed_version = installed.get(&slug).copied();
        out.push(RemotePluginEntry {
            slug,
            name: s.name,
            lang: s.lang.unwrap_or_else(|| "multi".to_owned()),
            version: s.version,
            driver_kind: DriverKind::WasmAix,
            content_rating: ContentRating::from_i64(i64::from(s.nsfw)),
            download_url: dl,
            sha256: None,
            base_url: s.base_url,
            repo_url: repo_url.to_owned(),
            installed_version,
        });
    }

    Ok(out)
}

fn resolve_repo_asset(file_or_url: &str, repo_base: Option<&Url>) -> String {
    if file_or_url.starts_with("http://") || file_or_url.starts_with("https://") {
        return file_or_url.to_owned();
    }
    if let Some(base) = repo_base
        && let Ok(joined) = base.join(file_or_url)
    {
        return joined.to_string();
    }
    file_or_url.to_owned()
}

fn verify_optional_sha256(bytes: &[u8], expected_hex: Option<&str>) -> DomainResult<()> {
    let Some(exp) = expected_hex.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let actual = hex::encode(Sha256::digest(bytes));
    if !actual.eq_ignore_ascii_case(exp) {
        return Err(DomainError::Validation(format!(
            "plugin SHA-256 mismatch: expected {exp}, computed {actual}"
        )));
    }
    Ok(())
}

async fn write_file_atomic(target: &Path, bytes: &[u8]) -> DomainResult<()> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| DomainError::Storage(format!("failed creating plugin dir: {e}")))?;
    }
    let tmp = target.with_extension("tmp");
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| DomainError::Storage(format!("failed writing temp plugin file: {e}")))?;
    tokio::fs::rename(&tmp, target)
        .await
        .map_err(|e| DomainError::Storage(format!("failed renaming plugin file: {e}")))?;
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CombinedRepoIndex {
    plugins: Vec<TachiRustRepoPlugin>,
    sources: Vec<AidokuRepoSource>,
}

#[derive(Debug, Deserialize)]
struct TachiRustRepoPlugin {
    slug: String,
    name: String,
    lang: Option<String>,
    #[serde(default = "default_one")]
    version: u32,
    driver_kind: String,
    #[serde(default)]
    content_rating: u8,
    download_url: String,
    sha256: Option<String>,
    base_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AidokuRepoSource {
    id: String,
    name: String,
    lang: Option<String>,
    #[serde(default = "default_one")]
    version: u32,
    #[serde(default)]
    nsfw: u8,
    file: String,
    #[serde(rename = "baseURL")]
    base_url: Option<String>,
}

const fn default_one() -> u32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_tachirust_and_aidoku_repo_indexes() {
        let idx = br#"{
            "name": "Community Sources",
            "plugins": [
                {
                    "slug": "wasm.alpha",
                    "name": "Alpha WASM",
                    "lang": "en",
                    "version": 2,
                    "driver_kind": "wasm_wit",
                    "download_url": "packages/alpha.wasm",
                    "sha256": "abcd"
                }
            ],
            "sources": [
                {
                    "id": "en.aidokudemo",
                    "name": "Aidoku Demo",
                    "lang": "en",
                    "version": 5,
                    "nsfw": 1,
                    "file": "sources/en.aidokudemo-v5.aix"
                }
            ]
        }"#;

        let mut installed = HashMap::new();
        if let Ok(s) = SourceSlug::parse("wasm.alpha") {
            installed.insert(s, 1);
        }

        let res =
            parse_repo_index_payload(idx, "https://plugins.example.org/index.json", &installed);
        assert!(res.is_ok());
        if let Ok(entries) = res {
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].slug.as_str(), "wasm.alpha");
            assert_eq!(
                entries[0].download_url,
                "https://plugins.example.org/packages/alpha.wasm"
            );
            assert_eq!(entries[0].installed_version, Some(1));
            assert_eq!(entries[1].slug.as_str(), "aix.en.aidokudemo");
            assert_eq!(entries[1].driver_kind, DriverKind::WasmAix);
            assert_eq!(
                entries[1].download_url,
                "https://plugins.example.org/sources/en.aidokudemo-v5.aix"
            );
            assert_eq!(entries[1].installed_version, None);
        }
    }
}
