//! Per-invocation bounded handle arena (`Slab`) shared by TachiRust WASM and Aidoku `.aix` hosts.
//!
//! All handles (`rid >= 1`) live strictly inside the ephemeral `wasmtime::Store` and are reclaimed in
//! O(1) when the WASM call finishes, preventing cross-call memory leaks.

use std::collections::BTreeMap;

use slab::Slab;

use tachirust_domain::{MangaDetails, MangaSummary, PageRef, RemoteChapter};

use crate::html_dom::HtmlElementSnap;

pub(crate) const MAX_ARENA_HANDLES: usize = 4_096;
/// Host memory one plugin call may hold through its handles: room for four responses of
/// `MAX_PAYLOAD_BYTES`. The wasmtime memory limit does not see these objects.
const MAX_ARENA_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct PendingNetRequest {
    pub(crate) method: String,
    pub(crate) url: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Option<Vec<u8>>,
    pub(crate) response_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub(crate) enum HostObject {
    Bytes(Vec<u8>),
    Str(String),
    Json(serde_json::Value),
    Array(Vec<i32>),
    HtmlDoc {
        raw_html: String,
        base_uri: Option<String>,
    },
    HtmlElements(Vec<HtmlElementSnap>),
    HtmlElement(HtmlElementSnap),
    NetRequest(PendingNetRequest),
    Manga(MangaDetails),
    MangaResult {
        entries: Vec<MangaSummary>,
        has_more: bool,
    },
    Chapter(RemoteChapter),
    Page(PageRef),
}

impl HostObject {
    /// Rough host memory use, never far below the real one.
    fn approx_bytes(&self) -> usize {
        let content = match self {
            Self::Bytes(b) => b.len(),
            Self::Str(s) => s.len(),
            Self::Json(v) => json_bytes(v),
            Self::Array(v) => size_of_val(v.as_slice()),
            Self::HtmlDoc { raw_html, base_uri } => {
                raw_html.len() + base_uri.as_ref().map_or(0, String::len)
            }
            Self::HtmlElements(els) => els.iter().map(element_bytes).sum(),
            Self::HtmlElement(el) => element_bytes(el),
            Self::NetRequest(r) => {
                r.url.as_ref().map_or(0, String::len)
                    + r.headers
                        .iter()
                        .map(|(k, v)| k.len() + v.len())
                        .sum::<usize>()
                    + r.body.as_ref().map_or(0, Vec::len)
                    + r.response_bytes.as_ref().map_or(0, Vec::len)
            }
            Self::Manga(m) => serialized_bytes(m),
            Self::MangaResult { entries, .. } => serialized_bytes(entries),
            Self::Chapter(c) => serialized_bytes(c),
            Self::Page(p) => serialized_bytes(p),
        };
        size_of::<Self>() + content
    }
}

fn element_bytes(el: &HtmlElementSnap) -> usize {
    size_of::<HtmlElementSnap>()
        + el.text.len()
        + el.html.len()
        + el.outer_html.len()
        + el.base_uri.as_ref().map_or(0, String::len)
        + el.attrs
            .iter()
            .map(|(k, v)| 2 * size_of::<String>() + k.len() + v.len())
            .sum::<usize>()
}

fn json_bytes(value: &serde_json::Value) -> usize {
    size_of::<serde_json::Value>()
        + match value {
            serde_json::Value::String(s) => s.len(),
            serde_json::Value::Array(items) => items.iter().map(json_bytes).sum(),
            serde_json::Value::Object(map) => map
                .iter()
                .map(|(k, v)| size_of::<String>() + k.len() + json_bytes(v))
                .sum(),
            _ => 0,
        }
}

fn serialized_bytes(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(0, |v| v.len())
}

struct Slot {
    obj: HostObject,
    bytes: usize,
}

#[derive(Default)]
pub(crate) struct HandleArena {
    slab: Slab<Slot>,
    bytes: usize,
}

impl HandleArena {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Inserts an object and returns a positive 1-based `rid`, or `-1` if a per-call cap is reached.
    pub(crate) fn insert(&mut self, obj: HostObject) -> i32 {
        let bytes = obj.approx_bytes();
        if self.slab.len() >= MAX_ARENA_HANDLES || self.bytes + bytes > MAX_ARENA_BYTES {
            return -1;
        }
        self.bytes += bytes;
        let idx = self.slab.insert(Slot { obj, bytes });
        i32::try_from(idx.saturating_add(1)).unwrap_or(-1)
    }

    #[must_use]
    pub(crate) fn get(&self, rid: i32) -> Option<&HostObject> {
        if rid <= 0 {
            return None;
        }
        let idx = usize::try_from(rid - 1).ok()?;
        self.slab.get(idx).map(|slot| &slot.obj)
    }

    /// Access for a change that adds up to `added_bytes`; `None` if they no longer fit the cap.
    pub(crate) fn get_mut(&mut self, rid: i32, added_bytes: usize) -> Option<&mut HostObject> {
        if rid <= 0 || self.bytes + added_bytes > MAX_ARENA_BYTES {
            return None;
        }
        let idx = usize::try_from(rid - 1).ok()?;
        let slot = self.slab.get_mut(idx)?;
        slot.bytes += added_bytes;
        self.bytes += added_bytes;
        Some(&mut slot.obj)
    }

    pub(crate) fn remove(&mut self, rid: i32) -> Option<HostObject> {
        if rid <= 0 {
            return None;
        }
        let idx = usize::try_from(rid - 1).ok()?;
        let slot = self.slab.try_remove(idx)?;
        self.bytes -= slot.bytes;
        Some(slot.obj)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_bytes_are_capped_and_freed_on_remove() {
        let mut arena = HandleArena::new();
        let half = || HostObject::Bytes(vec![0; MAX_ARENA_BYTES / 2 - 1024]);
        let first = arena.insert(half());
        let second = arena.insert(half());
        assert!(first > 0 && second > 0);
        assert_eq!(arena.insert(half()), -1);

        // Growing an existing object counts too.
        assert!(arena.get_mut(first, 4096).is_none());
        assert!(arena.get_mut(first, 16).is_some());

        assert!(arena.remove(first).is_some());
        assert!(arena.remove(second).is_some());
        assert_eq!(arena.bytes, 0);
        assert!(arena.insert(half()) > 0);
    }

    #[test]
    fn small_json_text_that_unfolds_into_many_values_is_counted() {
        let zeros = serde_json::Value::Array(vec![serde_json::Value::from(0); 1000]);
        assert!(HostObject::Json(zeros).approx_bytes() >= 1000 * size_of::<serde_json::Value>());
    }
}
