//! Per-invocation bounded handle arena (`Slab`) shared by TachiRust WASM and Aidoku `.aix` hosts.
//!
//! All handles (`rid >= 1`) live strictly inside the ephemeral `wasmtime::Store` and are reclaimed in
//! O(1) when the WASM call finishes, preventing cross-call memory leaks.

use std::collections::BTreeMap;

use slab::Slab;

use tachirust_domain::{MangaDetails, MangaSummary, PageRef, RemoteChapter};

use crate::html_dom::HtmlElementSnap;

pub(crate) const MAX_ARENA_HANDLES: usize = 4_096;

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

#[derive(Default)]
pub(crate) struct HandleArena {
    slab: Slab<HostObject>,
}

impl HandleArena {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self { slab: Slab::new() }
    }

    /// Inserts an object and returns a positive 1-based `rid`, or `-1` if the per-call cap is reached.
    pub(crate) fn insert(&mut self, obj: HostObject) -> i32 {
        if self.slab.len() >= MAX_ARENA_HANDLES {
            return -1;
        }
        let idx = self.slab.insert(obj);
        i32::try_from(idx.saturating_add(1)).unwrap_or(-1)
    }

    #[must_use]
    pub(crate) fn get(&self, rid: i32) -> Option<&HostObject> {
        if rid <= 0 {
            return None;
        }
        let idx = usize::try_from(rid - 1).ok()?;
        self.slab.get(idx)
    }

    pub(crate) fn get_mut(&mut self, rid: i32) -> Option<&mut HostObject> {
        if rid <= 0 {
            return None;
        }
        let idx = usize::try_from(rid - 1).ok()?;
        self.slab.get_mut(idx)
    }

    pub(crate) fn remove(&mut self, rid: i32) -> Option<HostObject> {
        if rid <= 0 {
            return None;
        }
        let idx = usize::try_from(rid - 1).ok()?;
        if self.slab.contains(idx) {
            Some(self.slab.remove(idx))
        } else {
            None
        }
    }
}
