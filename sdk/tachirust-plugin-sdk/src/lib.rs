//! Safe, ergonomic Rust guest SDK for authoring sandboxed TachiRust `.wasm` sources.
//!
//! Target `wasm32-unknown-unknown` with `crate-type = ["cdylib"]` and invoke [`export_plugin!`]
//! on your [`GuestSource`] implementation — zero `unsafe` required in plugin code.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListingKind {
    Popular,
    Latest,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationStatus {
    #[default]
    Unknown,
    Ongoing,
    Completed,
    Licensed,
    PublishingFinished,
    Cancelled,
    OnHiatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterValue {
    pub id: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    pub slug: String,
    pub name: String,
    pub lang: String,
    pub version: u32,
    pub base_url: Option<String>,
    pub content_rating: u8,
    pub supports_latest: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaSummary {
    pub source_key: String,
    pub title: String,
    pub cover_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaPage {
    pub entries: Vec<MangaSummary>,
    pub has_next_page: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaDetails {
    pub source_key: String,
    pub title: String,
    pub author: Option<String>,
    pub artist: Option<String>,
    pub description: Option<String>,
    pub genres: Vec<String>,
    pub status: PublicationStatus,
    pub cover_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteChapter {
    pub source_key: String,
    pub url: Option<String>,
    pub title: String,
    pub chapter_number: Option<f64>,
    pub volume_number: Option<f64>,
    pub scanlator: Option<String>,
    pub uploaded_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageRef {
    pub index: u32,
    pub locator: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HtmlNode {
    pub text: String,
    pub html: String,
    pub outer_html: String,
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
}

impl HtmlNode {
    #[must_use]
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }
}

#[derive(Debug, Deserialize)]
pub struct ListingReq {
    pub kind: ListingKind,
    pub page: u32,
}

#[derive(Debug, Deserialize)]
pub struct SearchReq {
    pub query: String,
    #[serde(default)]
    pub filters: Vec<FilterValue>,
    pub page: u32,
}

#[derive(Debug, Deserialize)]
pub struct KeyReq {
    pub manga_key: String,
}

#[derive(Debug, Deserialize)]
pub struct PageListReq {
    pub manga_key: String,
    pub chapter_key: String,
}

/// Trait implemented by first-party or community `.wasm` plugins.
pub trait GuestSource: Default {
    fn manifest() -> PluginManifest;

    fn fetch_listing(&self, kind: ListingKind, page: u32) -> Result<MangaPage, String>;

    fn search(&self, query: &str, filters: &[FilterValue], page: u32) -> Result<MangaPage, String>;

    fn fetch_manga_details(&self, manga_key: &str) -> Result<MangaDetails, String>;

    fn fetch_chapters(&self, manga_key: &str) -> Result<Vec<RemoteChapter>, String>;

    fn fetch_page_list(&self, manga_key: &str, chapter_key: &str) -> Result<Vec<PageRef>, String>;
}

/// Safe wrappers over TachiRust's sandboxed `"tachirust"` host imports.
pub mod host {
    use std::collections::BTreeMap;

    use crate::HtmlNode;

    #[cfg(target_arch = "wasm32")]
    #[allow(unsafe_code)]
    mod raw {
        #[link(wasm_import_module = "tachirust")]
        unsafe extern "C" {
            pub(super) fn http_get(url_ptr: i32, url_len: i32, hdr_ptr: i32, hdr_len: i32) -> i32;
            pub(super) fn http_post(
                url_ptr: i32,
                url_len: i32,
                hdr_ptr: i32,
                hdr_len: i32,
                body_ptr: i32,
                body_len: i32,
            ) -> i32;
            pub(super) fn html_parse(ptr: i32, len: i32) -> i32;
            pub(super) fn html_select(html_rid: i32, sel_ptr: i32, sel_len: i32) -> i32;
            pub(super) fn settings_json() -> i32;
            pub(super) fn buf_len(rid: i32) -> i32;
            pub(super) fn buf_read(rid: i32, dst_ptr: i32, dst_len: i32) -> i32;
            pub(super) fn free_rid(rid: i32);
            pub(super) fn log(level: i32, ptr: i32, len: i32);
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[allow(unsafe_code)]
    fn read_and_free_rid(rid: i32) -> Result<Vec<u8>, String> {
        if rid <= 0 {
            return Err("host operation failed".to_owned());
        }
        let len = unsafe { raw::buf_len(rid) };
        if len < 0 {
            unsafe { raw::free_rid(rid) };
            return Err("invalid host buffer length".to_owned());
        }
        let cap = usize::try_from(len).unwrap_or(0);
        let mut buf = vec![0_u8; cap];
        if cap > 0 {
            let copied = unsafe { raw::buf_read(rid, buf.as_mut_ptr() as i32, len) };
            if copied < 0 {
                unsafe { raw::free_rid(rid) };
                return Err("failed copying host buffer".to_owned());
            }
        }
        unsafe { raw::free_rid(rid) };
        Ok(buf)
    }

    /// Executes an SSRF-guarded HTTP GET request through the host networking layer.
    pub fn http_get(url: &str, headers: &BTreeMap<String, String>) -> Result<Vec<u8>, String> {
        #[cfg(target_arch = "wasm32")]
        #[allow(unsafe_code)]
        {
            let hdr_json = if headers.is_empty() {
                Vec::new()
            } else {
                serde_json::to_vec(headers).map_err(|e| e.to_string())?
            };
            let rid = unsafe {
                raw::http_get(
                    url.as_ptr() as i32,
                    i32::try_from(url.len()).unwrap_or(0),
                    hdr_json.as_ptr() as i32,
                    i32::try_from(hdr_json.len()).unwrap_or(0),
                )
            };
            read_and_free_rid(rid)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (url, headers);
            Err("host::http_get is only available inside the Wasmtime guest runtime".to_owned())
        }
    }

    /// Executes an SSRF-guarded HTTP POST request through the host networking layer.
    pub fn http_post(
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &[u8],
    ) -> Result<Vec<u8>, String> {
        #[cfg(target_arch = "wasm32")]
        #[allow(unsafe_code)]
        {
            let hdr_json = if headers.is_empty() {
                Vec::new()
            } else {
                serde_json::to_vec(headers).map_err(|e| e.to_string())?
            };
            let rid = unsafe {
                raw::http_post(
                    url.as_ptr() as i32,
                    i32::try_from(url.len()).unwrap_or(0),
                    hdr_json.as_ptr() as i32,
                    i32::try_from(hdr_json.len()).unwrap_or(0),
                    body.as_ptr() as i32,
                    i32::try_from(body.len()).unwrap_or(0),
                )
            };
            read_and_free_rid(rid)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (url, headers, body);
            Err("host::http_post is only available inside the Wasmtime guest runtime".to_owned())
        }
    }

    /// Parses an HTML document on the host (`html5ever`) and evaluates a CSS selector.
    pub fn select_html(html: &str, css_selector: &str) -> Result<Vec<HtmlNode>, String> {
        #[cfg(target_arch = "wasm32")]
        #[allow(unsafe_code)]
        {
            let doc_rid = unsafe {
                raw::html_parse(html.as_ptr() as i32, i32::try_from(html.len()).unwrap_or(0))
            };
            if doc_rid <= 0 {
                return Err("html_parse failed".to_owned());
            }
            let res_rid = unsafe {
                raw::html_select(
                    doc_rid,
                    css_selector.as_ptr() as i32,
                    i32::try_from(css_selector.len()).unwrap_or(0),
                )
            };
            unsafe { raw::free_rid(doc_rid) };
            let json_bytes = read_and_free_rid(res_rid)?;
            serde_json::from_slice(&json_bytes).map_err(|e| e.to_string())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (html, css_selector);
            Ok(Vec::new())
        }
    }

    /// Reads the administrator-configured JSON settings object for this plugin.
    pub fn settings() -> serde_json::Value {
        #[cfg(target_arch = "wasm32")]
        #[allow(unsafe_code)]
        {
            let rid = unsafe { raw::settings_json() };
            read_and_free_rid(rid)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_else(|| serde_json::json!({}))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            serde_json::json!({})
        }
    }

    pub fn log_info(msg: &str) {
        #[cfg(target_arch = "wasm32")]
        #[allow(unsafe_code)]
        unsafe {
            raw::log(
                1,
                msg.as_ptr() as i32,
                i32::try_from(msg.len()).unwrap_or(0),
            );
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = msg;
    }
}

/// Internal ABI helpers invoked by [`export_plugin!`] so guest authors write zero `unsafe`.
#[doc(hidden)]
pub mod abi {
    use std::cell::RefCell;

    use serde::Serialize;
    use serde::de::DeserializeOwned;

    thread_local! {
        pub(crate) static SCRATCH_IN: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
        static SCRATCH_OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    pub fn alloc_input(len: i32) -> i32 {
        let Ok(cap) = usize::try_from(len) else {
            return -1;
        };
        if cap > 16 * 1024 * 1024 {
            return -1;
        }
        SCRATCH_IN.with(|cell| {
            let mut buf = cell.borrow_mut();
            buf.clear();
            buf.resize(cap, 0);
            #[cfg(target_arch = "wasm32")]
            {
                buf.as_mut_ptr() as usize as i32
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                ((buf.as_mut_ptr() as usize) & 0x7FFF_FFFE).max(1) as i32
            }
        })
    }

    pub fn pack_json<T: Serialize>(res: Result<T, String>) -> i64 {
        let Ok(val) = res else {
            return -1;
        };
        let Ok(bytes) = serde_json::to_vec(&val) else {
            return -2;
        };
        SCRATCH_OUT.with(|cell| {
            let mut out = cell.borrow_mut();
            *out = bytes;
            #[cfg(target_arch = "wasm32")]
            let ptr = out.as_ptr() as usize as u64;
            #[cfg(not(target_arch = "wasm32"))]
            let ptr = ((out.as_ptr() as usize) & 0x7FFF_FFFE).max(1) as u64;
            let len = out.len() as u64;
            ((ptr << 32) | (len & 0xFFFF_FFFF)) as i64
        })
    }

    pub fn decode_input<Req: DeserializeOwned>(ptr: i32, len: i32) -> Result<Req, String> {
        let (Ok(p), Ok(l)) = (usize::try_from(ptr), usize::try_from(len)) else {
            return Err("negative guest slice".to_owned());
        };
        SCRATCH_IN.with(|cell| {
            let buf = cell.borrow();
            #[cfg(target_arch = "wasm32")]
            let base = buf.as_ptr() as usize;
            #[cfg(not(target_arch = "wasm32"))]
            let base = ((buf.as_ptr() as usize) & 0x7FFF_FFFE).max(1);
            let offset = p
                .checked_sub(base)
                .ok_or_else(|| "bad input pointer".to_owned())?;
            let end = offset
                .checked_add(l)
                .ok_or_else(|| "input slice overflow".to_owned())?;
            let slice = buf
                .get(offset..end)
                .ok_or_else(|| "input slice out of scratch bounds".to_owned())?;
            serde_json::from_slice(slice).map_err(|e| e.to_string())
        })
    }
}

/// Generates all WASM ABI entrypoints (`tachirust_alloc`, `tachirust_manifest`, etc.) for a [`GuestSource`].
#[macro_export]
macro_rules! export_plugin {
    ($source_ty:ty) => {
        #[cfg(target_arch = "wasm32")]
        #[allow(unsafe_code)]
        const _: () = {
            #[unsafe(no_mangle)]
            pub extern "C" fn tachirust_alloc(len: i32) -> i32 {
                $crate::abi::alloc_input(len)
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn tachirust_manifest() -> i64 {
                $crate::abi::pack_json(Ok(<$source_ty as $crate::GuestSource>::manifest()))
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn tachirust_fetch_listing(ptr: i32, len: i32) -> i64 {
                let res = $crate::abi::decode_input::<$crate::ListingReq>(ptr, len)
                    .and_then(|r| <$source_ty as Default>::default().fetch_listing(r.kind, r.page));
                $crate::abi::pack_json(res)
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn tachirust_search(ptr: i32, len: i32) -> i64 {
                let res = $crate::abi::decode_input::<$crate::SearchReq>(ptr, len).and_then(|r| {
                    <$source_ty as Default>::default().search(&r.query, &r.filters, r.page)
                });
                $crate::abi::pack_json(res)
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn tachirust_fetch_manga_details(ptr: i32, len: i32) -> i64 {
                let res = $crate::abi::decode_input::<$crate::KeyReq>(ptr, len).and_then(|r| {
                    <$source_ty as Default>::default().fetch_manga_details(&r.manga_key)
                });
                $crate::abi::pack_json(res)
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn tachirust_fetch_chapters(ptr: i32, len: i32) -> i64 {
                let res = $crate::abi::decode_input::<$crate::KeyReq>(ptr, len)
                    .and_then(|r| <$source_ty as Default>::default().fetch_chapters(&r.manga_key));
                $crate::abi::pack_json(res)
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn tachirust_fetch_page_list(ptr: i32, len: i32) -> i64 {
                let res =
                    $crate::abi::decode_input::<$crate::PageListReq>(ptr, len).and_then(|r| {
                        <$source_ty as Default>::default()
                            .fetch_page_list(&r.manga_key, &r.chapter_key)
                    });
                $crate::abi::pack_json(res)
            }
        };
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct DemoGuest;

    impl GuestSource for DemoGuest {
        fn manifest() -> PluginManifest {
            PluginManifest {
                slug: "wasm.sdk_demo".to_owned(),
                name: "SDK Demo".to_owned(),
                lang: "en".to_owned(),
                version: 1,
                base_url: Some("https://example.org".to_owned()),
                content_rating: 0,
                supports_latest: true,
            }
        }

        fn fetch_listing(&self, _kind: ListingKind, _page: u32) -> Result<MangaPage, String> {
            Ok(MangaPage {
                entries: vec![MangaSummary {
                    source_key: "demo-1".to_owned(),
                    title: "SDK Comic".to_owned(),
                    cover_url: None,
                }],
                has_next_page: false,
            })
        }

        fn search(
            &self,
            query: &str,
            _filters: &[FilterValue],
            page: u32,
        ) -> Result<MangaPage, String> {
            let _ = query;
            self.fetch_listing(ListingKind::Popular, page)
        }

        fn fetch_manga_details(&self, manga_key: &str) -> Result<MangaDetails, String> {
            Ok(MangaDetails {
                source_key: manga_key.to_owned(),
                title: "SDK Comic".to_owned(),
                author: Some("Ferris".to_owned()),
                artist: None,
                description: None,
                genres: vec!["Rust".to_owned()],
                status: PublicationStatus::Ongoing,
                cover_url: None,
            })
        }

        fn fetch_chapters(&self, _manga_key: &str) -> Result<Vec<RemoteChapter>, String> {
            Ok(Vec::new())
        }

        fn fetch_page_list(&self, _m: &str, _c: &str) -> Result<Vec<PageRef>, String> {
            Ok(Vec::new())
        }
    }

    export_plugin!(DemoGuest);

    #[test]
    fn scratch_allocator_and_json_roundtrip_are_safe() {
        let payload = br#"{"kind":"popular","page":1}"#;
        let ptr = abi::alloc_input(payload.len() as i32);
        assert!(ptr > 0);

        abi::SCRATCH_IN.with(|cell| {
            cell.borrow_mut().copy_from_slice(payload);
        });
        let decoded: Result<ListingReq, String> = abi::decode_input(ptr, payload.len() as i32);
        assert!(decoded.is_ok());
        if let Ok(req) = decoded {
            assert_eq!(req.kind, ListingKind::Popular);
            assert_eq!(req.page, 1);
            let page = DemoGuest.fetch_listing(req.kind, req.page);
            assert!(abi::pack_json(page) > 0);
        }
    }
}
