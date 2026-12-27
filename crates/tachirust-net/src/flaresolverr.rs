use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use tachirust_domain::{DomainError, DomainResult};

#[derive(Debug, Clone)]
pub struct ClearanceTokens {
    pub cookie_header: String,
    pub user_agent: Option<String>,
}

/// Optional FlareSolverr bridge storing solved Cloudflare clearance cookies per hostname.
pub struct FlareSolverrBridge {
    endpoint_url: String,
    client: reqwest::Client,
    clearances: RwLock<HashMap<String, ClearanceTokens>>,
}

impl FlareSolverrBridge {
    pub fn new(endpoint_url: impl Into<String>) -> DomainResult<Self> {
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
            .build()
            .map_err(|e| {
                DomainError::Network(format!("failed building FlareSolverr client: {e}"))
            })?;

        Ok(Self {
            endpoint_url,
            client,
            clearances: RwLock::new(HashMap::new()),
        })
    }

    #[must_use]
    pub fn get_clearance(&self, host: &str) -> Option<ClearanceTokens> {
        self.clearances
            .read()
            .ok()
            .and_then(|g| g.get(&host.to_ascii_lowercase()).cloned())
    }

    pub async fn solve_get(&self, target_url: &str, host: Option<&str>) -> DomainResult<Vec<u8>> {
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
            .map_err(|e| DomainError::Network(format!("FlareSolverr request failed: {e}")))?;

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

        if let Some(h) = host
            && !sol.cookies.is_empty()
        {
            let cookie_str = sol
                .cookies
                .iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; ");
            if let Ok(mut guard) = self.clearances.write() {
                if guard.len() > 512 {
                    guard.clear();
                }
                guard.insert(
                    h.to_ascii_lowercase(),
                    ClearanceTokens {
                        cookie_header: cookie_str,
                        user_agent: sol.user_agent,
                    },
                );
                info!(host = %h, "cached Cloudflare clearance cookies via FlareSolverr");
            } else {
                warn!("FlareSolverr clearance cache lock poisoned");
            }
        }

        Ok(sol.response.into_bytes())
    }
}

#[must_use]
pub fn looks_like_anti_bot_challenge(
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
