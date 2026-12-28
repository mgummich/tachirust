//! Hardened outbound networking (`rustls`, SSRF DNS/IP guard, per-host token bucket,
//! FlareSolverr anti-bot challenge hook, and media header validation).

pub mod cookies;
pub mod flaresolverr;
pub mod media;
pub mod ratelimit;
pub mod ssrf;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use tachirust_domain::{DomainError, DomainResult, MediaPayload};

use crate::cookies::PersistentCookieJar;
use crate::flaresolverr::{FlareSolverrBridge, looks_like_anti_bot_challenge};
use crate::media::detect_image_mime;
use crate::ratelimit::HostRateLimiter;
use crate::ssrf::{HardenedDnsResolver, validate_url_target};

/// Default upper bound for single image or JSON response payloads (32 MiB) to prevent memory exhaustion.
pub const MAX_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct NetworkConfig {
    pub user_agent: String,
    pub request_timeout: Duration,
    pub min_host_interval: Duration,
    pub allow_private_ips: bool,
    pub flaresolverr_url: Option<String>,
    pub proxy_url: Option<String>,
    pub cookie_jar_path: Option<PathBuf>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            user_agent: "TachiRust/0.1".to_owned(),
            request_timeout: Duration::from_secs(30),
            min_host_interval: Duration::from_millis(250),
            allow_private_ips: false,
            flaresolverr_url: None,
            proxy_url: None,
            cookie_jar_path: None,
        }
    }
}

#[derive(Clone)]
pub struct HardenedHttpClient {
    client: reqwest::Client,
    cookie_jar: Arc<PersistentCookieJar>,
    limiter: Arc<HostRateLimiter>,
    allow_private_ips: bool,
    flaresolverr: Option<Arc<FlareSolverrBridge>>,
}

impl HardenedHttpClient {
    pub fn new(cfg: NetworkConfig) -> DomainResult<Self> {
        let allow_private = cfg.allow_private_ips;
        let redirect_policy = Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many HTTP redirects (max 5)");
            }
            if let Err(err) = validate_url_target(attempt.url(), allow_private) {
                return attempt.error(err.to_string());
            }
            attempt.follow()
        });

        let resolver = Arc::new(HardenedDnsResolver::new(allow_private));
        let cookie_jar = Arc::new(PersistentCookieJar::new(cfg.cookie_jar_path));

        let mut builder = reqwest::Client::builder()
            .user_agent(cfg.user_agent)
            .timeout(cfg.request_timeout)
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(30))
            .cookie_provider(Arc::clone(&cookie_jar))
            .redirect(redirect_policy)
            .dns_resolver(resolver);

        if let Some(proxy_raw) = cfg
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let proxy = reqwest::Proxy::all(proxy_raw)
                .map_err(|e| DomainError::Validation(format!("invalid network.proxy_url: {e}")))?;
            builder = builder.proxy(proxy);
        }

        let client = builder
            .build()
            .map_err(|e| DomainError::Network(format!("failed to initialize HTTP client: {e}")))?;

        let flaresolverr = match cfg
            .flaresolverr_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(url) => Some(Arc::new(FlareSolverrBridge::new(
                url,
                Arc::clone(&cookie_jar),
                allow_private,
            )?)),
            None => None,
        };

        Ok(Self {
            client,
            cookie_jar,
            limiter: Arc::new(HostRateLimiter::new(cfg.min_host_interval)),
            allow_private_ips: allow_private,
            flaresolverr,
        })
    }

    #[must_use]
    pub fn cookie_jar(&self) -> &Arc<PersistentCookieJar> {
        &self.cookie_jar
    }

    async fn prepare_url(&self, raw_url: &str) -> DomainResult<url::Url> {
        let parsed = url::Url::parse(raw_url)
            .map_err(|e| DomainError::Validation(format!("invalid URL '{raw_url}': {e}")))?;
        validate_url_target(&parsed, self.allow_private_ips)?;
        if let Some(host) = parsed.host_str() {
            self.limiter.acquire(host).await;
        }
        Ok(parsed)
    }

    pub async fn get_json<T: DeserializeOwned>(
        &self,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
    ) -> DomainResult<T> {
        let bytes = self
            .get_bytes_bounded(raw_url, headers, MAX_PAYLOAD_BYTES)
            .await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| DomainError::Network(format!("JSON decode error from '{raw_url}': {e}")))
    }

    pub async fn post_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
        payload: &Req,
    ) -> DomainResult<Resp> {
        let url = self.prepare_url(raw_url).await?;
        let header_map = to_header_map(headers)?;

        let resp = self
            .client
            .post(url)
            .headers(header_map)
            .json(payload)
            .send()
            .await
            .map_err(|e| map_reqwest_err(raw_url, &e))?;

        let status = resp.status();
        let bytes = read_bounded_body(raw_url, resp, MAX_PAYLOAD_BYTES).await?;
        if !status.is_success() {
            let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
            return Err(DomainError::Network(format!(
                "HTTP {} from '{}': {preview}",
                status.as_u16(),
                raw_url
            )));
        }

        serde_json::from_slice(&bytes)
            .map_err(|e| DomainError::Network(format!("JSON decode error from '{raw_url}': {e}")))
    }

    pub async fn post_form<Resp: DeserializeOwned>(
        &self,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
        form_fields: &[(&str, String)],
    ) -> DomainResult<Resp> {
        self.send_form(reqwest::Method::POST, raw_url, headers, form_fields)
            .await
    }

    pub async fn patch_form<Resp: DeserializeOwned>(
        &self,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
        form_fields: &[(&str, String)],
    ) -> DomainResult<Resp> {
        self.send_form(reqwest::Method::PATCH, raw_url, headers, form_fields)
            .await
    }

    pub async fn send_form<Resp: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
        form_fields: &[(&str, String)],
    ) -> DomainResult<Resp> {
        let url = self.prepare_url(raw_url).await?;
        let mut header_map = to_header_map(headers)?;
        header_map.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );

        let encoded_body = {
            let mut serializer = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in form_fields {
                serializer.append_pair(k, v);
            }
            serializer.finish()
        };

        let resp = self
            .client
            .request(method, url)
            .headers(header_map)
            .body(encoded_body)
            .send()
            .await
            .map_err(|e| map_reqwest_err(raw_url, &e))?;

        let status = resp.status();
        let bytes = read_bounded_body(raw_url, resp, MAX_PAYLOAD_BYTES).await?;
        if !status.is_success() {
            let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
            return Err(DomainError::Network(format!(
                "HTTP {} from '{}': {preview}",
                status.as_u16(),
                raw_url
            )));
        }

        serde_json::from_slice(&bytes)
            .map_err(|e| DomainError::Network(format!("JSON decode error from '{raw_url}': {e}")))
    }

    pub async fn send_raw_bounded(
        &self,
        method_raw: &str,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
        body: Option<Vec<u8>>,
        max_bytes: usize,
    ) -> DomainResult<Bytes> {
        let method = reqwest::Method::from_bytes(method_raw.trim().as_bytes()).map_err(|e| {
            DomainError::Validation(format!("invalid HTTP method '{method_raw}': {e}"))
        })?;
        if method == reqwest::Method::GET && body.is_none() {
            return self.get_bytes_bounded(raw_url, headers, max_bytes).await;
        }

        let url = self.prepare_url(raw_url).await?;
        let host = url.host_str().map(ToOwned::to_owned);
        let mut merged_headers = headers.clone();

        if let (Some(fs), Some(h)) = (&self.flaresolverr, host.as_deref())
            && let Some(clearance) = fs.get_clearance(h)
        {
            merged_headers
                .entry("Cookie".to_owned())
                .or_insert(clearance.cookie_header);
            if let Some(ua) = clearance.user_agent {
                merged_headers.entry("User-Agent".to_owned()).or_insert(ua);
            }
        }

        let header_map = to_header_map(&merged_headers)?;
        let mut req = self.client.request(method, url).headers(header_map);
        if let Some(payload) = body {
            req = req.body(payload);
        }

        let resp = req.send().await.map_err(|e| map_reqwest_err(raw_url, &e))?;
        let status = resp.status();
        let bytes = read_bounded_body(raw_url, resp, max_bytes).await?;
        if !status.is_success() {
            let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
            return Err(DomainError::Network(format!(
                "HTTP {} from '{}': {preview}",
                status.as_u16(),
                raw_url
            )));
        }
        Ok(bytes)
    }

    pub async fn get_bytes_bounded(
        &self,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
        max_bytes: usize,
    ) -> DomainResult<Bytes> {
        let url = self.prepare_url(raw_url).await?;
        let host = url.host_str().map(ToOwned::to_owned);
        let mut merged_headers = headers.clone();

        if let (Some(fs), Some(h)) = (&self.flaresolverr, host.as_deref())
            && let Some(clearance) = fs.get_clearance(h)
        {
            merged_headers
                .entry("Cookie".to_owned())
                .or_insert(clearance.cookie_header);
            if let Some(ua) = clearance.user_agent {
                merged_headers.entry("User-Agent".to_owned()).or_insert(ua);
            }
        }

        let header_map = to_header_map(&merged_headers)?;
        let resp = self
            .client
            .get(url)
            .headers(header_map)
            .send()
            .await
            .map_err(|e| map_reqwest_err(raw_url, &e))?;

        let status = resp.status();
        if !status.is_success() {
            let server_hdr = resp
                .headers()
                .get(reqwest::header::SERVER)
                .and_then(|v| v.to_str().ok());
            let cf_mitigated = resp.headers().contains_key("cf-mitigated");

            if let Some(ref fs) = self.flaresolverr
                && looks_like_anti_bot_challenge(status.as_u16(), server_hdr, cf_mitigated)
            {
                let solved = fs.solve_get(raw_url, host.as_deref()).await?;
                if solved.len() > max_bytes {
                    return Err(DomainError::Validation(format!(
                        "FlareSolverr response exceeded limit ({max_bytes} bytes)"
                    )));
                }
                return Ok(Bytes::from(solved));
            }

            return Err(DomainError::Network(format!(
                "HTTP {} from '{}'",
                status.as_u16(),
                raw_url
            )));
        }

        read_bounded_body(raw_url, resp, max_bytes).await
    }

    /// Fetches a remote image, enforces size bounds, and verifies image magic bytes (blocking HTML/error pages).
    pub async fn get_verified_image(
        &self,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
    ) -> DomainResult<MediaPayload> {
        let bytes = self
            .get_bytes_bounded(raw_url, headers, MAX_PAYLOAD_BYTES)
            .await?;
        let mime = detect_image_mime(&bytes)?;
        let etag = compute_etag(&bytes);
        Ok(MediaPayload {
            bytes,
            content_type: mime.to_owned(),
            etag,
        })
    }
}

async fn read_bounded_body(
    raw_url: &str,
    resp: reqwest::Response,
    max_bytes: usize,
) -> DomainResult<Bytes> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(DomainError::Validation(format!(
            "remote response size ({len} bytes) exceeds limit ({max_bytes} bytes)"
        )));
    }

    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| map_reqwest_err(raw_url, &e))?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(DomainError::Validation(format!(
                "streaming body exceeded maximum allowed size ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(Bytes::from(buf))
}

#[must_use]
pub fn compute_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!("\"{}\"", hex::encode(&digest[..16]))
}

fn to_header_map(headers: &BTreeMap<String, String>) -> DomainResult<HeaderMap> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| DomainError::Validation(format!("invalid HTTP header name '{k}': {e}")))?;
        let val = HeaderValue::from_str(v).map_err(|e| {
            DomainError::Validation(format!("invalid HTTP header value for '{k}': {e}"))
        })?;
        map.insert(name, val);
    }
    Ok(map)
}

fn map_reqwest_err(url: &str, err: &reqwest::Error) -> DomainError {
    let msg = err.to_string();
    if msg.contains("SSRF policy blocked") {
        DomainError::SsrfBlocked(format!("{url}: {msg}"))
    } else {
        DomainError::Network(format!("{url}: {msg}"))
    }
}
