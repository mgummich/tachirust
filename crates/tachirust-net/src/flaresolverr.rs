use std::sync::Arc;
use std::time::Duration;

use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use tracing::info;

use tachirust_domain::{DomainError, DomainResult};

use crate::cookies::PersistentCookieJar;
use crate::ssrf::validate_url_target;

#[derive(Debug, Clone)]
pub(crate) struct ClearanceTokens {
    pub(crate) cookie_header: String,
    pub(crate) user_agent: Option<String>,
}

/// Optional FlareSolverr bridge storing solved Cloudflare clearance cookies per hostname.
pub(crate) struct FlareSolverrBridge {
    endpoint_url: String,
    client: reqwest::Client,
    jar: Arc<PersistentCookieJar>,
    allow_private_ips: bool,
}

impl FlareSolverrBridge {
    pub(crate) fn new(
        endpoint_url: impl Into<String>,
        jar: Arc<PersistentCookieJar>,
        allow_private_ips: bool,
    ) -> DomainResult<Self> {
        let endpoint_url = endpoint_url.into().trim().to_owned();
        let parsed = url::Url::parse(&endpoint_url).map_err(|e| {
            DomainError::Validation(format!("invalid network.flaresolverr_url: {e}"))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(DomainError::Validation(
                "flaresolverr_url must use http or https".to_owned(),
            ));
        }

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(70))
            .redirect(Policy::none())
            .build()
            .map_err(|e| {
                DomainError::Network(format!("failed building FlareSolverr client: {e}"))
            })?;

        Ok(Self {
            endpoint_url,
            client,
            jar,
            allow_private_ips,
        })
    }

    #[must_use]
    pub(crate) fn get_clearance(&self, host: &str) -> Option<ClearanceTokens> {
        self.jar.get_clearance(host)
    }

    pub(crate) async fn solve_get(
        &self,
        target_url: &str,
        host: Option<&str>,
    ) -> DomainResult<Vec<u8>> {
        let req_body = FlareRequest {
            cmd: "request.get",
            url: target_url,
            max_timeout: 60_000,
        };

        let resp = self
            .client
            .post(&self.endpoint_url)
            .json(&req_body)
            .send()
            .await
            .map_err(|e| {
                DomainError::Network(format!("FlareSolverr request failed: {}", e.without_url()))
            })?;

        if !resp.status().is_success() {
            return Err(DomainError::Network(format!(
                "FlareSolverr HTTP {}",
                resp.status().as_u16()
            )));
        }

        let parsed: FlareResponse = resp
            .json()
            .await
            .map_err(|e| DomainError::Network(format!("invalid FlareSolverr JSON: {e}")))?;

        if parsed.status != "ok" {
            return Err(DomainError::Network(format!(
                "FlareSolverr solver failed: {}",
                parsed.message
            )));
        }

        let sol = parsed.solution.ok_or_else(|| {
            DomainError::Network("FlareSolverr returned ok without solution".to_owned())
        })?;

        // FlareSolverr's headless browser follows redirects outside our DNS resolver; verify the
        // final resolved URL did not redirect onto a private/loopback SSRF target.
        if let Some(ref resolved_raw) = sol.url {
            let final_url = url::Url::parse(resolved_raw).map_err(|e| {
                DomainError::Validation(format!("FlareSolverr returned invalid final URL: {e}"))
            })?;
            validate_url_target(&final_url, self.allow_private_ips)?;
        }

        if let Some(h) = host
            && !sol.cookies.is_empty()
        {
            let cookie_str = sol
                .cookies
                .iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; ");
            let pairs: Vec<(String, String)> =
                sol.cookies.into_iter().map(|c| (c.name, c.value)).collect();
            self.jar.set_clearance(
                h,
                ClearanceTokens {
                    cookie_header: cookie_str,
                    user_agent: sol.user_agent,
                },
                &pairs,
            );
            info!(host = %h, "cached & persisted Cloudflare clearance cookies via FlareSolverr");
        }

        Ok(sol.response.into_bytes())
    }
}

#[must_use]
pub(crate) fn looks_like_anti_bot_challenge(
    status_code: u16,
    server_hdr: Option<&str>,
    cf_mitigated: bool,
) -> bool {
    if !matches!(status_code, 403 | 503) {
        return false;
    }
    if cf_mitigated {
        return true;
    }
    server_hdr.is_some_and(|s| {
        let lower = s.to_ascii_lowercase();
        lower.contains("cloudflare") || lower.contains("ddos-guard")
    })
}

#[derive(Debug, Serialize)]
struct FlareRequest<'a> {
    cmd: &'static str,
    url: &'a str,
    #[serde(rename = "maxTimeout")]
    max_timeout: u32,
}

#[derive(Debug, Deserialize)]
struct FlareResponse {
    status: String,
    #[serde(default)]
    message: String,
    solution: Option<FlareSolution>,
}

#[derive(Debug, Deserialize)]
struct FlareSolution {
    url: Option<String>,
    #[serde(default)]
    response: String,
    #[serde(default)]
    cookies: Vec<FlareCookie>,
    #[serde(rename = "userAgent")]
    user_agent: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FlareCookie {
    name: String,
    value: String,
}
