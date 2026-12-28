//! `Send + Sync` HTML DOM snapshot helper powered by `scraper`.
//!
//! Because `scraper::Html` uses non-atomic tendrils internally (`!Send`), all CSS selector queries
//! execute synchronously and produce owned `HtmlElementSnap` trees safe to hold across async `.await` points.

use std::collections::BTreeMap;

use scraper::{ElementRef, Html, Selector};
use serde::Serialize;
use url::Url;

use tachirust_domain::{DomainError, DomainResult};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct HtmlElementSnap {
    pub(crate) text: String,
    pub(crate) html: String,
    pub(crate) outer_html: String,
    pub(crate) attrs: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) base_uri: Option<String>,
}

impl HtmlElementSnap {
    /// Extracts an attribute value, supporting `abs:<attr>` relative URL resolution against `base_uri`.
    #[must_use]
    pub(crate) fn attr(&self, name: &str) -> Option<String> {
        if let Some(real_attr) = name.strip_prefix("abs:") {
            let raw = self.attrs.get(real_attr)?.trim();
            if raw.is_empty() {
                return None;
            }
            return Some(resolve_against_base(raw, self.base_uri.as_deref()));
        }
        self.attrs
            .get(name)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// Runs a nested CSS selector query inside this element's HTML subtree.
    pub(crate) fn select(&self, css: &str) -> DomainResult<Vec<Self>> {
        select_from_html_fragment(&self.outer_html, css, self.base_uri.as_deref())
    }
}

pub(crate) fn select_from_document(
    raw_html: &str,
    css: &str,
    base_uri: Option<&str>,
) -> DomainResult<Vec<HtmlElementSnap>> {
    let selector = Selector::parse(css)
        .map_err(|e| DomainError::Validation(format!("invalid CSS selector '{css}': {e:?}")))?;
    let doc = Html::parse_document(raw_html);
    Ok(doc
        .select(&selector)
        .map(|el| snapshot_element(el, base_uri))
        .collect())
}

pub(crate) fn select_from_html_fragment(
    fragment_html: &str,
    css: &str,
    base_uri: Option<&str>,
) -> DomainResult<Vec<HtmlElementSnap>> {
    let selector = Selector::parse(css)
        .map_err(|e| DomainError::Validation(format!("invalid CSS selector '{css}': {e:?}")))?;
    let frag = Html::parse_fragment(fragment_html);
    Ok(frag
        .select(&selector)
        .map(|el| snapshot_element(el, base_uri))
        .collect())
}

fn snapshot_element(el: ElementRef<'_>, base_uri: Option<&str>) -> HtmlElementSnap {
    let text = collapse_whitespace(&el.text().collect::<Vec<_>>().join(" "));
    let attrs = el
        .value()
        .attrs()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();

    HtmlElementSnap {
        text,
        html: el.inner_html(),
        outer_html: el.html(),
        attrs,
        base_uri: base_uri.map(ToOwned::to_owned),
    }
}

#[must_use]
pub(crate) fn resolve_against_base(href: &str, base_uri: Option<&str>) -> String {
    let trimmed = href.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_owned();
    }
    if let Some(base) = base_uri
        && let Ok(base_url) = Url::parse(base)
        && let Ok(joined) = base_url.join(trimmed)
    {
        return joined.to_string();
    }
    trimmed.to_owned()
}

fn collapse_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}
