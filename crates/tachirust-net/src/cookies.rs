//! Crash-atomic, `0600`-protected persistent HTTP cookie & FlareSolverr clearance jar.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_JAR_TMP_ID: AtomicU64 = AtomicU64::new(1);

use reqwest::cookie::CookieStore;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use tachirust_domain::unix_timestamp_secs_u64 as unix_now;
use tracing::warn;
use url::Url;

const MAX_STORED_COOKIES: usize = 2_048;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    expires_at: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct JarSnapshot {
    #[serde(default)]
    cookies: Vec<StoredCookie>,
    #[serde(default)]
    clearances: HashMap<String, PersistedClearance>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedClearance {
    user_agent: Option<String>,
}

pub(crate) struct PersistentCookieJar {
    backing_path: Option<PathBuf>,
    state: RwLock<JarSnapshot>,
}

impl PersistentCookieJar {
    #[must_use]
    pub(crate) fn new(backing_path: Option<PathBuf>) -> Self {
        let mut snapshot = backing_path
            .as_deref()
            .and_then(load_snapshot_from_disk)
            .unwrap_or_default();
        let now = unix_now();
        snapshot
            .cookies
            .retain(|c| c.expires_at.is_none_or(|exp| exp > now));
        Self {
            backing_path,
            state: RwLock::new(snapshot),
        }
    }

    #[must_use]
    pub(crate) fn get_clearance_user_agent(&self, host: &str) -> Option<String> {
        let key = host.trim().to_ascii_lowercase();
        self.state
            .read()
            .ok()
            .and_then(|g| g.clearances.get(&key).and_then(|c| c.user_agent.clone()))
    }

    pub(crate) fn set_clearance(
        &self,
        host: &str,
        user_agent: Option<String>,
        pairs: &[(String, String)],
    ) {
        let key = host.trim().trim_start_matches('.').to_ascii_lowercase();
        if key.is_empty() || !is_registrable_cookie_domain(&key, "") {
            return;
        }
        let clean_ua = user_agent.filter(|ua| ua.bytes().all(|b| (0x20..0x7F).contains(&b)));

        let snapshot_to_save = if let Ok(mut guard) = self.state.write() {
            let mut stored_any = false;
            for (name, value) in pairs {
                if !is_valid_cookie_token(name) || !is_valid_cookie_value(value) {
                    continue;
                }
                upsert_cookie(
                    &mut guard.cookies,
                    StoredCookie {
                        name: name.clone(),
                        value: value.clone(),
                        domain: key.clone(),
                        host_only: false,
                        path: "/".to_owned(),
                        secure: false,
                        expires_at: None,
                    },
                );
                stored_any = true;
            }
            if clean_ua.is_some() || stored_any {
                if guard.clearances.len() >= 512 && !guard.clearances.contains_key(&key) {
                    guard.clearances.clear();
                }
                guard.clearances.insert(
                    key,
                    PersistedClearance {
                        user_agent: clean_ua,
                    },
                );
                self.backing_path.as_ref().map(|_| guard.clone())
            } else {
                None
            }
        } else {
            None
        };

        if let (Some(path), Some(snap)) = (self.backing_path.as_deref(), snapshot_to_save) {
            persist_snapshot_atomic(path, &snap);
        }
    }
}

impl CookieStore for PersistentCookieJar {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let Some(req_host) = url.host_str().map(str::to_ascii_lowercase) else {
            return;
        };
        let now = unix_now();
        let mut parsed_any = false;

        let snapshot_to_save = if let Ok(mut guard) = self.state.write() {
            guard
                .cookies
                .retain(|c| c.expires_at.is_none_or(|exp| exp > now));

            for hdr in cookie_headers {
                let Ok(raw) = hdr.to_str() else {
                    continue;
                };
                match parse_set_cookie(raw, &req_host, url.path(), now) {
                    Some(CookieDirective::Upsert(cookie)) => {
                        upsert_cookie(&mut guard.cookies, cookie);
                        parsed_any = true;
                    }
                    Some(CookieDirective::Delete { name, domain, path }) => {
                        guard
                            .cookies
                            .retain(|c| !(c.name == name && c.domain == domain && c.path == path));
                        parsed_any = true;
                    }
                    None => {}
                }
            }
            if parsed_any {
                self.backing_path.as_ref().map(|_| guard.clone())
            } else {
                None
            }
        } else {
            None
        };

        if let (Some(path), Some(snap)) = (self.backing_path.as_deref(), snapshot_to_save) {
            persist_snapshot_atomic(path, &snap);
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let req_host = url.host_str()?.to_ascii_lowercase();
        let req_path = if url.path().is_empty() {
            "/"
        } else {
            url.path()
        };
        let is_https = url.scheme() == "https";
        let now = unix_now();

        let guard = self.state.read().ok()?;
        let mut matched: Vec<&StoredCookie> = guard
            .cookies
            .iter()
            .filter(|c| {
                c.expires_at.is_none_or(|exp| exp > now)
                    && (!c.secure || is_https)
                    && domain_matches(&req_host, &c.domain, c.host_only)
                    && path_matches(req_path, &c.path)
            })
            .collect();

        if matched.is_empty() {
            return None;
        }
        // RFC 6265 §5.4: cookies with longer paths are listed first.
        matched.sort_by_key(|a| std::cmp::Reverse(a.path.len()));
        let joined = matched
            .into_iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ");
        HeaderValue::from_str(&joined).ok()
    }
}

enum CookieDirective {
    Upsert(StoredCookie),
    Delete {
        name: String,
        domain: String,
        path: String,
    },
}

fn parse_set_cookie(
    raw: &str,
    req_host: &str,
    req_path: &str,
    now: u64,
) -> Option<CookieDirective> {
    let mut segments = raw.split(';');
    let name_val = segments.next()?.trim();
    let (raw_name, raw_val) = name_val.split_once('=')?;
    let name = raw_name.trim();
    if name.is_empty() || !is_valid_cookie_token(name) {
        return None;
    }
    let trimmed_val = raw_val.trim();
    if !is_valid_cookie_value(trimmed_val) {
        return None;
    }
    let value = trimmed_val.to_owned();

    let mut domain: Option<String> = None;
    let mut path: Option<String> = None;
    let mut secure = false;
    let mut max_age: Option<i64> = None;

    for attr in segments {
        let attr = attr.trim();
        if attr.eq_ignore_ascii_case("secure") {
            secure = true;
            continue;
        }
        let Some((k, v)) = attr.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if k.eq_ignore_ascii_case("domain") {
            let clean = v.trim_start_matches('.').to_ascii_lowercase();
            if !clean.is_empty() {
                domain = Some(clean);
            }
        } else if k.eq_ignore_ascii_case("path") && v.starts_with('/') {
            path = Some(v.to_owned());
        } else if k.eq_ignore_ascii_case("max-age")
            && let Ok(secs) = v.parse::<i64>()
        {
            max_age = Some(secs);
        }
    }

    let (eff_domain, host_only) = match domain {
        Some(d) => {
            // Reject cross-origin or bare TLD/country-SLD Domain attributes.
            if !domain_matches(req_host, &d, false) || !is_registrable_cookie_domain(&d, req_host) {
                return None;
            }
            (d, false)
        }
        None => (req_host.to_owned(), true),
    };

    let eff_path = path.unwrap_or_else(|| default_cookie_path(req_path));

    if let Some(secs) = max_age
        && secs <= 0
    {
        return Some(CookieDirective::Delete {
            name: name.to_owned(),
            domain: eff_domain,
            path: eff_path,
        });
    }

    let expires_at = max_age.map(|secs| now.saturating_add(secs.unsigned_abs()));

    Some(CookieDirective::Upsert(StoredCookie {
        name: name.to_owned(),
        value,
        domain: eff_domain,
        host_only,
        path: eff_path,
        secure,
        expires_at,
    }))
}

fn is_valid_cookie_token(name: &str) -> bool {
    name.bytes().all(|b| {
        (0x21..0x7F).contains(&b)
            && !matches!(
                b,
                b'(' | b')'
                    | b'<'
                    | b'>'
                    | b'@'
                    | b','
                    | b';'
                    | b':'
                    | b'\\'
                    | b'"'
                    | b'/'
                    | b'['
                    | b']'
                    | b'?'
                    | b'='
                    | b'{'
                    | b'}'
            )
    })
}

fn is_valid_cookie_value(val: &str) -> bool {
    val.bytes()
        .all(|b| (0x20..0x7F).contains(&b) && b != b';' && b != b'\\')
}

fn is_registrable_cookie_domain(cookie_domain: &str, req_host: &str) -> bool {
    if cookie_domain == req_host {
        return true;
    }
    let labels: Vec<&str> = cookie_domain.split('.').filter(|s| !s.is_empty()).collect();
    if labels.len() < 2 {
        return false;
    }
    // Reject common 2-label country-code public suffixes such as `co.uk`, `com.au`, `co.jp`.
    if labels.len() == 2
        && labels[1].len() == 2
        && matches!(
            labels[0],
            "co" | "com" | "net" | "org" | "gov" | "edu" | "ac" | "ne" | "or"
        )
    {
        return false;
    }
    true
}

fn upsert_cookie(cookies: &mut Vec<StoredCookie>, incoming: StoredCookie) {
    if let Some(existing) = cookies
        .iter_mut()
        .find(|c| c.name == incoming.name && c.domain == incoming.domain && c.path == incoming.path)
    {
        *existing = incoming;
        return;
    }
    if cookies.len() >= MAX_STORED_COOKIES {
        cookies.remove(0);
    }
    cookies.push(incoming);
}

fn domain_matches(req_host: &str, cookie_domain: &str, host_only: bool) -> bool {
    if req_host == cookie_domain {
        return true;
    }
    if host_only {
        return false;
    }
    req_host
        .strip_suffix(cookie_domain)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

fn path_matches(req_path: &str, cookie_path: &str) -> bool {
    if req_path == cookie_path {
        return true;
    }
    if let Some(rest) = req_path.strip_prefix(cookie_path) {
        return cookie_path.ends_with('/') || rest.starts_with('/');
    }
    false
}

fn default_cookie_path(req_path: &str) -> String {
    if !req_path.starts_with('/') || req_path == "/" {
        return "/".to_owned();
    }
    match req_path.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(idx) => req_path[..idx].to_owned(),
    }
}

fn load_snapshot_from_disk(path: &Path) -> Option<JarSnapshot> {
    if !path.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn persist_snapshot_atomic(path: &Path, snapshot: &JarSnapshot) {
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        warn!(error = %e, "failed creating cookie jar directory");
        return;
    }
    let Ok(bytes) = serde_json::to_vec_pretty(snapshot) else {
        return;
    };
    let seq = NEXT_JAR_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("json.tmp.{seq}"));

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let write_res = opts.open(&tmp_path).and_then(|mut f| {
        f.write_all(&bytes)?;
        f.sync_all()
    });
    if let Err(e) = write_res {
        warn!(error = %e, "failed writing persistent cookie jar temp file");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        warn!(error = %e, "failed renaming persistent cookie jar");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_jar_persists_across_restarts_enforces_domain_scope_and_0600_mode() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("test setup failed: dir")
        };
        let jar_path = dir.path().join("cookies.json");

        let jar = PersistentCookieJar::new(Some(jar_path.clone()));
        let Ok(site_url) = Url::parse("https://sub.manga.example.org/series/one") else {
            panic!("test setup failed: site_url")
        };
        let hdrs = [
            HeaderValue::from_static(
                "cf_clearance=tok123; Domain=.manga.example.org; Path=/; Secure; Max-Age=3600",
            ),
            HeaderValue::from_static("evil=spoof; Domain=.other.org; Path=/"),
        ];
        jar.set_cookies(&mut hdrs.iter(), &site_url);
        jar.set_clearance(
            "manga.example.org",
            Some("Mozilla/5.0 Test".to_owned()),
            &[],
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&jar_path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            assert_eq!(mode, 0o600, "cookie jar must be owner-read/write only");
        }

        // Reload from disk into a brand-new instance
        let reloaded = PersistentCookieJar::new(Some(jar_path));
        let sent = reloaded.cookies(&site_url);
        assert_eq!(
            sent.as_ref().and_then(|v| v.to_str().ok()),
            Some("cf_clearance=tok123")
        );

        // Plain HTTP must not receive `Secure` cookie
        if let Ok(insecure_url) = Url::parse("http://sub.manga.example.org/series/one") {
            assert!(reloaded.cookies(&insecure_url).is_none());
        }

        // Unrelated domain must never receive cookies
        if let Ok(other_url) = Url::parse("https://other.org/") {
            assert!(reloaded.cookies(&other_url).is_none());
        }

        // FlareSolverr clearance User-Agent survived restart, and subsequent Set-Cookie rotation updates cookies live
        assert_eq!(
            reloaded
                .get_clearance_user_agent("MANGA.EXAMPLE.ORG")
                .as_deref(),
            Some("Mozilla/5.0 Test")
        );
        let rotated = [HeaderValue::from_static(
            "cf_clearance=rotated456; Domain=manga.example.org; Path=/; Secure",
        )];
        reloaded.set_cookies(&mut rotated.iter(), &site_url);
        assert_eq!(
            reloaded
                .cookies(&site_url)
                .as_ref()
                .and_then(|v| v.to_str().ok()),
            Some("cf_clearance=rotated456")
        );

        // Reject country-code public suffixes (`co.uk`), separator chars in cookie names, and injected FlareSolverr pairs
        if let Ok(uk_url) = Url::parse("https://shop.co.uk/catalog") {
            let bad_hdrs = [
                HeaderValue::from_static("supercookie=1; Domain=.co.uk; Path=/"),
                HeaderValue::from_static("bad@name=1; Path=/"),
            ];
            reloaded.set_cookies(&mut bad_hdrs.iter(), &uk_url);
            reloaded.set_clearance("co.uk", None, &[("super".to_owned(), "1".to_owned())]);
            reloaded.set_clearance(
                "shop.co.uk",
                Some("Bad\x07UA".to_owned()),
                &[
                    ("bad\x07name".to_owned(), "1".to_owned()),
                    ("cf".to_owned(), "val;injected=1".to_owned()),
                ],
            );
            assert!(reloaded.cookies(&uk_url).is_none());
            assert!(reloaded.get_clearance_user_agent("shop.co.uk").is_none());
        }
    }
}
