//! Hardened outbound networking (`rustls`, SSRF DNS/IP guard, per-host token bucket, media header validation).

pub mod media;
pub mod ratelimit;
pub mod ssrf;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use tachirust_domain::{DomainError, DomainResult, MediaPayload};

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
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            user_agent: "TachiRust/0.1".to_owned(),
            request_timeout: Duration::from_secs(30),
            min_host_interval: Duration::from_millis(250),
            allow_private_ips: false,
        }
    }
}

#[derive(Clone)]
pub struct HardenedHttpClient {
    client: reqwest::Client,
    limiter: Arc<HostRateLimiter>,
    allow_private_ips: bool,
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

        let client = reqwest::Client::builder()
            .user_agent(cfg.user_agent)
            .timeout(cfg.request_timeout)
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(30))
            .cookie_store(true)
            .redirect(redirect_policy)
            .dns_resolver(resolver)
            .build()
            .map_err(|e| DomainError::Network(format!("failed to initialize HTTP client: {e}")))?;

        Ok(Self {
            client,
            limiter: Arc::new(HostRateLimiter::new(cfg.min_host_interval)),
            allow_private_ips: allow_private,
        })
    }

    /// Parses and validates an outbound URL against SSRF policy, then waits on the per-host rate limiter.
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

    pub async fn get_bytes_bounded(
        &self,
        raw_url: &str,
        headers: &BTreeMap<String, String>,
        max_bytes: usize,
    ) -> DomainResult<Bytes> {
        let url = self.prepare_url(raw_url).await?;
        let header_map = to_header_map(headers)?;

        let resp = self
            .client
            .get(url)
            .headers(header_map)
            .send()
            .await
            .map_err(|e| map_reqwest_err(raw_url, &e))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(DomainError::Network(format!(
                "HTTP {} from '{}'",
                status.as_u16(),
                raw_url
            )));
        }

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
