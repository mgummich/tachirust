//! Clean-room Aidoku `.aix` WASM Package Loader & Host ABI (`DriverKind::WasmAix`).
//!
//! `.aix` archives are ZIP packages containing `Payload/source.json` (or `source.json`) and
//! `Payload/main.wasm` (or `main.wasm`). Guest modules run inside Wasmtime with fuel/memory caps
//! and interact exclusively via `HandleArena` (`std`, `net`, `html`, `json`, `defaults`, `env`).

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tracing::{debug, warn};
use wasmtime::{Caller, ExternType, FuncType, Linker, Module, Store, Val, ValType};
use zip::ZipArchive;

use tachirust_domain::{
    ContentRating, DomainError, DomainResult, DriverKind, FilterFieldKind, FilterOption,
    FilterValue, ImageRequest, ListingKind, MangaDetails, MangaPage, MangaSource, MangaSummary,
    MediaPayload, PageRef, PublicationStatus, RemoteChapter, SourceDescriptor,
    SourceFilterDescriptor, SourceSlug,
};
use tachirust_net::{HardenedHttpClient, MAX_PAYLOAD_BYTES, compute_etag, detect_image_mime};

use crate::html_dom::select_from_document;
use crate::wasm::arena::{HostObject, PendingNetRequest};
use crate::wasm::{
    PluginCallCtx, WasmSandboxRuntime, map_wasm_trap, read_guest_bytes, read_guest_str,
    write_guest_bytes,
};

const MAX_AIX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct AixSourceJson {
    info: AixSourceInfo,
}

#[derive(Debug, Deserialize)]
struct AixSourceInfo {
    id: String,
    name: String,
    #[serde(default = "default_one")]
    version: u32,
    url: Option<String>,
    #[serde(default)]
    nsfw: Option<u8>,
    #[serde(rename = "contentRating", default)]
    content_rating: Option<u8>,
    lang: Option<String>,
    #[serde(default)]
    languages: Vec<String>,
}

const fn default_one() -> u32 {
    1
}

#[derive(Debug, Clone)]
struct AixFilterMeta {
    descriptor: SourceFilterDescriptor,
    aidoku_type_code: i32,
}

struct UnpackedAix {
    manifest: AixSourceJson,
    wasm_bytes: Vec<u8>,
    filters: Vec<AixFilterMeta>,
    settings_schema: serde_json::Value,
    default_settings: serde_json::Map<String, serde_json::Value>,
    icon: Option<MediaPayload>,
}

pub struct AidokuAixSource {
    runtime: Arc<WasmSandboxRuntime>,
    module: Module,
    linker: Arc<Linker<PluginCallCtx>>,
    http: HardenedHttpClient,
    descriptor: SourceDescriptor,
    filters: Vec<AixFilterMeta>,
    settings_schema: serde_json::Value,
    default_settings: serde_json::Map<String, serde_json::Value>,
    icon: Option<MediaPayload>,
    settings: RwLock<serde_json::Value>,
}

impl AidokuAixSource {
    /// Normalizes a raw Aidoku package `info.id` into TachiRust's canonical `aix.<id>` slug.
    pub fn canonical_slug(raw_id: &str) -> DomainResult<SourceSlug> {
        let clean_id: String = raw_id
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
        SourceSlug::parse(format!("aix.{}", clean_id.trim_matches('.')))
    }

    pub fn from_aix_bytes(
        runtime: Arc<WasmSandboxRuntime>,
        http: HardenedHttpClient,
        aix_zip_bytes: &[u8],
        initial_settings: serde_json::Value,
    ) -> DomainResult<Self> {
        let unpacked = unpack_aix_archive(aix_zip_bytes)?;
        let manifest = unpacked.manifest;
        let module = runtime.compile_module(&unpacked.wasm_bytes)?;
        let mut linker = build_aidoku_linker(runtime.engine())?;
        define_safe_fallback_imports(&mut linker, &module)?;

        let slug = Self::canonical_slug(&manifest.info.id)?;

        let lang = manifest
            .info
            .lang
            .or_else(|| manifest.info.languages.first().cloned())
            .unwrap_or_else(|| "multi".to_owned());

        let rating_num = manifest
            .info
            .content_rating
            .or(manifest.info.nsfw)
            .unwrap_or(0);

        let descriptor = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::WasmAix,
            name: manifest.info.name,
            lang,
            version: manifest.info.version,
            base_url: manifest.info.url,
            content_rating: ContentRating::from_i64(i64::from(rating_num)),
            supports_latest: true,
        };

        let merged_settings = merge_settings(&unpacked.default_settings, &initial_settings);

        Ok(Self {
            runtime,
            module,
            linker: Arc::new(linker),
            http,
            descriptor,
            filters: unpacked.filters,
            settings_schema: unpacked.settings_schema,
            default_settings: unpacked.default_settings,
            icon: unpacked.icon,
            settings: RwLock::new(merged_settings),
        })
    }

    pub fn update_settings(&self, new_settings: serde_json::Value) -> DomainResult<()> {
        let merged = merge_settings(&self.default_settings, &new_settings);
        let mut guard = self
            .settings
            .write()
            .map_err(|_| DomainError::Internal("AIX settings lock poisoned".to_owned()))?;
        *guard = merged;
        Ok(())
    }

    async fn instantiate_ready(&self) -> DomainResult<(Store<PluginCallCtx>, wasmtime::Instance)> {
        let slug_str = self.descriptor.slug.as_str().to_owned();
        let settings = self
            .settings
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| json!({}));
        let mut store = self
            .runtime
            .new_store(slug_str.clone(), self.http.clone(), settings)?;
        let instance = self
            .linker
            .instantiate_async(&mut store, &self.module)
            .await
            .map_err(|e| map_wasm_trap(&slug_str, &e))?;

        if let Ok(init_fn) = instance.get_typed_func::<(), ()>(&mut store, "initialize") {
            init_fn
                .call_async(&mut store, ())
                .await
                .map_err(|e| map_wasm_trap(&slug_str, &e))?;
        }

        Ok((store, instance))
    }
}

#[async_trait]
impl MangaSource for AidokuAixSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    fn filter_schema(&self) -> Vec<SourceFilterDescriptor> {
        self.filters.iter().map(|f| f.descriptor.clone()).collect()
    }

    fn settings_schema(&self) -> serde_json::Value {
        self.settings_schema.clone()
    }

    fn update_settings(&self, settings: serde_json::Value) -> DomainResult<()> {
        Self::update_settings(self, settings)
    }

    fn icon(&self) -> Option<MediaPayload> {
        self.icon.clone()
    }

    fn resolve_deep_url(&self, raw_url: &str) -> Option<(String, Option<String>)> {
        let base = self.descriptor.base_url.as_deref()?.trim_end_matches('/');
        let rest = raw_url.trim().strip_prefix(base)?.trim_start_matches('/');
        (!rest.is_empty()).then(|| (rest.to_owned(), None))
    }

    async fn fetch_listing(&self, kind: ListingKind, page: u32) -> DomainResult<MangaPage> {
        let slug = self.descriptor.slug.as_str();
        let (mut store, instance) = self.instantiate_ready().await?;
        let page_i32 = i32::try_from(page.max(1)).unwrap_or(1);

        let result_rid = if let Ok(listing_fn) =
            instance.get_typed_func::<(i32, i32), i32>(&mut store, "get_manga_listing")
        {
            let name = match kind {
                ListingKind::Popular => "Popular",
                ListingKind::Latest => "Latest",
            };
            let listing_obj = store
                .data_mut()
                .arena
                .insert(HostObject::Json(json!({ "name": name })));
            listing_fn
                .call_async(&mut store, (listing_obj, page_i32))
                .await
                .map_err(|e| map_wasm_trap(slug, &e))?
        } else {
            let list_fn = instance
                .get_typed_func::<(i32, i32), i32>(&mut store, "get_manga_list")
                .map_err(|e| DomainError::Source {
                    source_slug: slug.to_owned(),
                    message: format!("missing AIX listing export: {e}"),
                })?;
            let empty_filters = store.data_mut().arena.insert(HostObject::Array(Vec::new()));
            list_fn
                .call_async(&mut store, (empty_filters, page_i32))
                .await
                .map_err(|e| map_wasm_trap(slug, &e))?
        };

        extract_manga_page(&store, result_rid, slug)
    }

    async fn search(
        &self,
        query: &str,
        filters: &[FilterValue],
        page: u32,
    ) -> DomainResult<MangaPage> {
        let slug = self.descriptor.slug.as_str();
        let (mut store, instance) = self.instantiate_ready().await?;
        let page_i32 = i32::try_from(page.max(1)).unwrap_or(1);

        let list_fn = instance
            .get_typed_func::<(i32, i32), i32>(&mut store, "get_manga_list")
            .map_err(|e| DomainError::Source {
                source_slug: slug.to_owned(),
                message: format!("missing AIX 'get_manga_list' export: {e}"),
            })?;

        let mut filter_rids = Vec::with_capacity(filters.len() + 1);
        if !query.trim().is_empty() || filters.is_empty() {
            // Aidoku type 0 = Title filter object `{ "type": 0, "name": "Title", "value": query }`
            let title_filter = store.data_mut().arena.insert(HostObject::Json(json!({
                "type": 0,
                "name": "Title",
                "value": query
            })));
            filter_rids.push(title_filter);
        }

        for fv in filters {
            let meta = self.filters.iter().find(|m| m.descriptor.id == fv.id);
            let type_code = meta.map_or(2, |m| m.aidoku_type_code);
            let name = meta.map_or_else(|| fv.id.clone(), |m| m.descriptor.name.clone());
            let obj = store.data_mut().arena.insert(HostObject::Json(json!({
                "type": type_code,
                "id": fv.id,
                "name": name,
                "value": fv.value,
            })));
            filter_rids.push(obj);
        }

        let filters_arr = store
            .data_mut()
            .arena
            .insert(HostObject::Array(filter_rids));

        let rid = list_fn
            .call_async(&mut store, (filters_arr, page_i32))
            .await
            .map_err(|e| map_wasm_trap(slug, &e))?;

        extract_manga_page(&store, rid, slug)
    }

    async fn fetch_manga_details(&self, manga_key: &str) -> DomainResult<MangaDetails> {
        let slug = self.descriptor.slug.as_str();
        let (mut store, instance) = self.instantiate_ready().await?;
        let details_fn = instance
            .get_typed_func::<i32, i32>(&mut store, "get_manga_details")
            .map_err(|e| DomainError::Source {
                source_slug: slug.to_owned(),
                message: format!("missing AIX 'get_manga_details' export: {e}"),
            })?;

        let arg = store
            .data_mut()
            .arena
            .insert(HostObject::Json(json!({ "id": manga_key })));
        let rid = details_fn
            .call_async(&mut store, arg)
            .await
            .map_err(|e| map_wasm_trap(slug, &e))?;

        match store.data().arena.get(rid) {
            Some(HostObject::Manga(m)) => Ok(m.clone()),
            _ => Err(DomainError::Source {
                source_slug: slug.to_owned(),
                message: "AIX get_manga_details returned invalid handle".to_owned(),
            }),
        }
    }

    async fn fetch_chapters(&self, manga_key: &str) -> DomainResult<Vec<RemoteChapter>> {
        let slug = self.descriptor.slug.as_str();
        let (mut store, instance) = self.instantiate_ready().await?;
        let ch_fn = instance
            .get_typed_func::<i32, i32>(&mut store, "get_chapter_list")
            .map_err(|e| DomainError::Source {
                source_slug: slug.to_owned(),
                message: format!("missing AIX 'get_chapter_list' export: {e}"),
            })?;

        let arg = store
            .data_mut()
            .arena
            .insert(HostObject::Json(json!({ "id": manga_key })));
        let arr_rid = ch_fn
            .call_async(&mut store, arg)
            .await
            .map_err(|e| map_wasm_trap(slug, &e))?;

        let Some(HostObject::Array(rids)) = store.data().arena.get(arr_rid).cloned() else {
            return Err(DomainError::Source {
                source_slug: slug.to_owned(),
                message: "AIX get_chapter_list did not return an array handle".to_owned(),
            });
        };

        let mut chapters = Vec::with_capacity(rids.len());
        for r in rids {
            if let Some(HostObject::Chapter(ch)) = store.data().arena.get(r) {
                chapters.push(ch.clone());
            }
        }
        // Aidoku sources return newest->oldest; normalize to oldest->newest for sync_chapters.
        chapters.reverse();
        Ok(chapters)
    }

    async fn fetch_page_list(
        &self,
        manga_key: &str,
        chapter_key: &str,
    ) -> DomainResult<Vec<PageRef>> {
        let slug = self.descriptor.slug.as_str();
        let (mut store, instance) = self.instantiate_ready().await?;

        let arr_rid = if let Ok(fn2) =
            instance.get_typed_func::<(i32, i32), i32>(&mut store, "get_page_list")
        {
            let m_obj = store
                .data_mut()
                .arena
                .insert(HostObject::Json(json!({ "id": manga_key })));
            let c_obj = store
                .data_mut()
                .arena
                .insert(HostObject::Json(json!({ "id": chapter_key })));
            fn2.call_async(&mut store, (m_obj, c_obj))
                .await
                .map_err(|e| map_wasm_trap(slug, &e))?
        } else {
            let fn1 = instance
                .get_typed_func::<i32, i32>(&mut store, "get_page_list")
                .map_err(|e| DomainError::Source {
                    source_slug: slug.to_owned(),
                    message: format!("missing AIX 'get_page_list' export: {e}"),
                })?;
            let c_obj = store
                .data_mut()
                .arena
                .insert(HostObject::Json(json!({ "id": chapter_key })));
            fn1.call_async(&mut store, c_obj)
                .await
                .map_err(|e| map_wasm_trap(slug, &e))?
        };

        let Some(HostObject::Array(rids)) = store.data().arena.get(arr_rid).cloned() else {
            return Err(DomainError::Source {
                source_slug: slug.to_owned(),
                message: "AIX get_page_list did not return an array handle".to_owned(),
            });
        };

        let mut pages = Vec::with_capacity(rids.len());
        for r in rids {
            if let Some(HostObject::Page(mut p)) = store.data().arena.get(r).cloned() {
                if let Some(ref base) = self.descriptor.base_url {
                    p.headers
                        .entry("Referer".to_owned())
                        .or_insert_with(|| base.clone());
                }
                pages.push(p);
            }
        }
        Ok(pages)
    }

    async fn fetch_image(&self, req: &ImageRequest) -> DomainResult<MediaPayload> {
        let mut final_url = req.locator.clone();
        let mut final_headers = req.headers.clone();

        // Invoke optional Aidoku `modify_image_request(req_rid)` export when present.
        if self.module.get_export("modify_image_request").is_some()
            && let Ok((mut store, instance)) = self.instantiate_ready().await
            && let Ok(mod_fn) =
                instance.get_typed_func::<i32, ()>(&mut store, "modify_image_request")
        {
            let req_rid =
                store
                    .data_mut()
                    .arena
                    .insert(HostObject::NetRequest(PendingNetRequest {
                        method: "GET".to_owned(),
                        url: Some(final_url.clone()),
                        headers: final_headers.clone(),
                        body: None,
                        response_bytes: None,
                    }));
            if mod_fn.call_async(&mut store, req_rid).await.is_ok()
                && let Some(HostObject::NetRequest(updated)) = store.data().arena.get(req_rid)
            {
                if let Some(ref u) = updated.url {
                    final_url.clone_from(u);
                }
                final_headers.clone_from(&updated.headers);
            }
        }

        self.http
            .get_verified_image(&final_url, &final_headers)
            .await
    }
}

fn extract_manga_page(
    store: &Store<PluginCallCtx>,
    rid: i32,
    slug: &str,
) -> DomainResult<MangaPage> {
    match store.data().arena.get(rid) {
        Some(HostObject::MangaResult { entries, has_more }) => Ok(MangaPage {
            entries: entries.clone(),
            has_next_page: *has_more,
        }),
        _ => Err(DomainError::Source {
            source_slug: slug.to_owned(),
            message: "AIX listing returned invalid MangaPageResult handle".to_owned(),
        }),
    }
}

fn unpack_aix_archive(aix_bytes: &[u8]) -> DomainResult<UnpackedAix> {
    let reader = Cursor::new(aix_bytes);
    let mut zip = ZipArchive::new(reader)
        .map_err(|e| DomainError::Validation(format!("invalid .aix ZIP archive: {e}")))?;

    let mut source_json_bytes = None;
    let mut wasm_bytes = None;
    let mut filters_json_bytes = None;
    let mut settings_json_bytes = None;
    let mut icon_bytes = None;

    for i in 0..zip.len() {
        let entry = zip
            .by_index(i)
            .map_err(|e| DomainError::Validation(format!("corrupt .aix entry: {e}")))?;
        if entry.is_dir() {
            continue;
        }
        if entry.size() > MAX_AIX_ENTRY_BYTES {
            return Err(DomainError::Validation(
                ".aix entry exceeds 16 MiB safety cap".to_owned(),
            ));
        }
        let name = entry
            .name()
            .map_err(|e| DomainError::Validation(format!("corrupt .aix entry name: {e}")))?
            .into_owned();
        let base_name = name.rsplit('/').next().unwrap_or(&name);
        let is_manifest = base_name.eq_ignore_ascii_case("source.json");
        let is_wasm = base_name.eq_ignore_ascii_case("main.wasm") || base_name.ends_with(".wasm");
        let is_filters = base_name.eq_ignore_ascii_case("filters.json");
        let is_settings = base_name.eq_ignore_ascii_case("settings.json");
        let is_icon = base_name.eq_ignore_ascii_case("icon.png")
            || base_name.eq_ignore_ascii_case("icon@2x.png");

        if is_manifest || is_wasm || is_filters || is_settings || is_icon {
            let mut buf = Vec::with_capacity(entry.size().min(1024 * 1024) as usize);
            entry
                .take(MAX_AIX_ENTRY_BYTES + 1)
                .read_to_end(&mut buf)
                .map_err(|e| DomainError::Validation(format!("failed reading .aix entry: {e}")))?;
            if buf.len() as u64 > MAX_AIX_ENTRY_BYTES {
                return Err(DomainError::Validation(
                    ".aix uncompressed entry exceeded 16 MiB cap".to_owned(),
                ));
            }
            if is_manifest {
                source_json_bytes = Some(buf);
            } else if is_wasm && wasm_bytes.is_none() {
                wasm_bytes = Some(buf);
            } else if is_filters {
                filters_json_bytes = Some(buf);
            } else if is_settings {
                settings_json_bytes = Some(buf);
            } else if is_icon && icon_bytes.is_none() {
                icon_bytes = Some(buf);
            }
        }
    }

    let manifest_raw = source_json_bytes
        .ok_or_else(|| DomainError::Validation(".aix missing source.json".to_owned()))?;
    let wasm =
        wasm_bytes.ok_or_else(|| DomainError::Validation(".aix missing main.wasm".to_owned()))?;
    let manifest: AixSourceJson = serde_json::from_slice(&manifest_raw)
        .map_err(|e| DomainError::Validation(format!("invalid .aix source.json: {e}")))?;

    let filters = filters_json_bytes
        .as_deref()
        .map(parse_aix_filters_json)
        .unwrap_or_default();
    let (settings_schema, default_settings) = settings_json_bytes
        .as_deref()
        .map(parse_aix_settings_json)
        .unwrap_or_else(|| (serde_json::Value::Array(Vec::new()), serde_json::Map::new()));
    let icon = icon_bytes.and_then(|raw| {
        let mime = detect_image_mime(&raw).ok()?;
        let etag = compute_etag(&raw);
        Some(MediaPayload {
            bytes: bytes::Bytes::from(raw),
            content_type: mime.to_owned(),
            etag,
        })
    });

    Ok(UnpackedAix {
        manifest,
        wasm_bytes: wasm,
        filters,
        settings_schema,
        default_settings,
        icon,
    })
}

fn parse_aix_filters_json(bytes: &[u8]) -> Vec<AixFilterMeta> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_slice::<serde_json::Value>(bytes)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_aix_filter_items(&items, &mut out);
    out
}

fn collect_aix_filter_items(items: &[serde_json::Value], out: &mut Vec<AixFilterMeta>) {
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_type = obj
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if raw_type.eq_ignore_ascii_case("group") {
            if let Some(children) = obj.get("filters").and_then(serde_json::Value::as_array) {
                collect_aix_filter_items(children, out);
            }
            continue;
        }
        let name = obj
            .get("name")
            .or_else(|| obj.get("title"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim();
        let id = obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(name)
            .trim();
        if id.is_empty() {
            continue;
        }

        let (kind, code) = match raw_type.to_ascii_lowercase().as_str() {
            "text" | "title" | "author" => (FilterFieldKind::Text, 0),
            "sort" => (FilterFieldKind::Sort, 2),
            "check" => (FilterFieldKind::Check, 3),
            "select" => (FilterFieldKind::Select, 4),
            "genre" | "multi-select" => {
                let can_exclude = obj
                    .get("canExclude")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if can_exclude {
                    (FilterFieldKind::TriState, 7)
                } else {
                    (FilterFieldKind::MultiSelect, 7)
                }
            }
            _ => continue,
        };

        let mut options = Vec::new();
        if let Some(opts) = obj.get("options").and_then(serde_json::Value::as_array) {
            let ids = obj.get("ids").and_then(serde_json::Value::as_array);
            for (idx, opt) in opts.iter().enumerate() {
                if let Some(label) = opt.as_str() {
                    let val = ids
                        .and_then(|arr| arr.get(idx))
                        .and_then(serde_json::Value::as_str)
                        .map_or_else(|| idx.to_string(), ToOwned::to_owned);
                    options.push(FilterOption {
                        value: val,
                        label: label.to_owned(),
                    });
                }
            }
        }

        let default_value = obj
            .get("default")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        out.push(AixFilterMeta {
            descriptor: SourceFilterDescriptor {
                id: id.to_owned(),
                name: if name.is_empty() {
                    id.to_owned()
                } else {
                    name.to_owned()
                },
                kind,
                options,
                default_value,
            },
            aidoku_type_code: code,
        });
    }
}

fn parse_aix_settings_json(
    bytes: &[u8],
) -> (
    serde_json::Value,
    serde_json::Map<String, serde_json::Value>,
) {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return (serde_json::Value::Array(Vec::new()), serde_json::Map::new());
    };
    let mut defaults = serde_json::Map::new();
    if let Some(arr) = val.as_array() {
        collect_aix_setting_defaults(arr, &mut defaults);
    }
    (val, defaults)
}

fn collect_aix_setting_defaults(
    items: &[serde_json::Value],
    defaults: &mut serde_json::Map<String, serde_json::Value>,
) {
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if let Some(children) = obj.get("items").and_then(serde_json::Value::as_array) {
            collect_aix_setting_defaults(children, defaults);
        }
        if let (Some(key), Some(def)) = (
            obj.get("key").and_then(serde_json::Value::as_str),
            obj.get("default"),
        ) && !key.trim().is_empty()
        {
            defaults.insert(key.to_owned(), def.clone());
        }
    }
}

fn merge_settings(
    defaults: &serde_json::Map<String, serde_json::Value>,
    overrides: &serde_json::Value,
) -> serde_json::Value {
    let mut merged = defaults.clone();
    if let Some(obj) = overrides.as_object() {
        for (k, v) in obj {
            merged.insert(k.clone(), v.clone());
        }
    }
    serde_json::Value::Object(merged)
}

fn build_aidoku_linker(engine: &wasmtime::Engine) -> DomainResult<Linker<PluginCallCtx>> {
    let mut linker = Linker::new(engine);
    register_env_and_std_collections(&mut linker)?;
    register_std_domain_constructors(engine, &mut linker)?;
    register_json_and_defaults_imports(&mut linker)?;
    register_net_imports(&mut linker)?;
    register_html_imports(&mut linker)?;
    Ok(linker)
}

fn register_env_and_std_collections(linker: &mut Linker<PluginCallCtx>) -> DomainResult<()> {
    // env::print(ptr, len) & env::abort(...)
    linker
        .func_wrap(
            "env",
            "print",
            |mut caller: Caller<'_, PluginCallCtx>, ptr: i32, len: i32| {
                if let Some(msg) = read_guest_str(&mut caller, ptr, len) {
                    debug!(plugin = %caller.data().plugin_slug, "{msg}");
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::destroy(rid)
    linker
        .func_wrap(
            "std",
            "destroy",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32| {
                let _ = caller.data_mut().arena.remove(rid);
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::create_string(ptr, len) -> rid
    linker
        .func_wrap(
            "std",
            "create_string",
            |mut caller: Caller<'_, PluginCallCtx>, ptr: i32, len: i32| -> i32 {
                let Some(s) = read_guest_str(&mut caller, ptr, len) else {
                    return -1;
                };
                caller.data_mut().arena.insert(HostObject::Str(s))
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::string_len(rid) -> i32
    linker
        .func_wrap(
            "std",
            "string_len",
            |caller: Caller<'_, PluginCallCtx>, rid: i32| -> i32 {
                match caller.data().arena.get(rid) {
                    Some(HostObject::Str(s)) => i32::try_from(s.len()).unwrap_or(-1),
                    Some(HostObject::Bytes(b)) => i32::try_from(b.len()).unwrap_or(-1),
                    Some(HostObject::Json(serde_json::Value::String(s))) => {
                        i32::try_from(s.len()).unwrap_or(-1)
                    }
                    _ => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::read_string(rid, ptr, len)
    linker
        .func_wrap(
            "std",
            "read_string",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32, ptr: i32, len: i32| {
                let Ok(max_len) = usize::try_from(len) else {
                    return;
                };
                let bytes = match caller.data().arena.get(rid) {
                    Some(HostObject::Str(s)) => s.as_bytes()[..s.len().min(max_len)].to_vec(),
                    Some(HostObject::Bytes(b)) => b[..b.len().min(max_len)].to_vec(),
                    Some(HostObject::Json(serde_json::Value::String(s))) => {
                        s.as_bytes()[..s.len().min(max_len)].to_vec()
                    }
                    _ => return,
                };
                let _ = write_guest_bytes(&mut caller, ptr, &bytes);
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::create_array() -> rid, array_len(rid) -> i32, array_get(rid, idx) -> rid, array_append(rid, val_rid)
    linker
        .func_wrap(
            "std",
            "create_array",
            |mut caller: Caller<'_, PluginCallCtx>| -> i32 {
                caller
                    .data_mut()
                    .arena
                    .insert(HostObject::Array(Vec::new()))
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "std",
            "array_len",
            |caller: Caller<'_, PluginCallCtx>, rid: i32| -> i32 {
                match caller.data().arena.get(rid) {
                    Some(HostObject::Array(v)) => i32::try_from(v.len()).unwrap_or(0),
                    Some(HostObject::HtmlElements(els)) => i32::try_from(els.len()).unwrap_or(0),
                    Some(HostObject::Json(serde_json::Value::Array(arr))) => {
                        i32::try_from(arr.len()).unwrap_or(0)
                    }
                    _ => 0,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "std",
            "array_get",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32, idx: i32| -> i32 {
                let Ok(i) = usize::try_from(idx) else {
                    return -1;
                };
                let cloned_child = match caller.data().arena.get(rid) {
                    Some(HostObject::Array(v)) => return v.get(i).copied().unwrap_or(-1),
                    Some(HostObject::HtmlElements(els)) => {
                        els.get(i).cloned().map(HostObject::HtmlElement)
                    }
                    Some(HostObject::Json(serde_json::Value::Array(arr))) => {
                        arr.get(i).cloned().map(HostObject::Json)
                    }
                    _ => None,
                };
                match cloned_child {
                    Some(obj) => caller.data_mut().arena.insert(obj),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "std",
            "array_append",
            |mut caller: Caller<'_, PluginCallCtx>, arr_rid: i32, val_rid: i32| {
                if let Some(HostObject::Array(v)) =
                    caller.data_mut().arena.get_mut(arr_rid, size_of::<i32>())
                    && v.len() < 4096
                {
                    v.push(val_rid);
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::object_get(rid, key_ptr, key_len) -> rid
    linker
        .func_wrap(
            "std",
            "object_get",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32, key_ptr: i32, key_len: i32| -> i32 {
                let Some(key) = read_guest_str(&mut caller, key_ptr, key_len) else {
                    return -1;
                };
                let val = match caller.data().arena.get(rid) {
                    Some(HostObject::Json(serde_json::Value::Object(map))) => {
                        map.get(&key).cloned()
                    }
                    _ => None,
                };
                match val {
                    Some(serde_json::Value::String(s)) => {
                        caller.data_mut().arena.insert(HostObject::Str(s))
                    }
                    Some(other) => caller.data_mut().arena.insert(HostObject::Json(other)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    Ok(())
}

fn register_std_domain_constructors(
    engine: &wasmtime::Engine,
    linker: &mut Linker<PluginCallCtx>,
) -> DomainResult<()> {
    // std::create_manga(...) -> rid (20 i32 parameters via FuncType::new)
    let create_manga_ty = FuncType::new(engine, (0..20).map(|_| ValType::I32), [ValType::I32]);
    linker
        .func_new(
            "std",
            "create_manga",
            create_manga_ty,
            |mut caller, params, results| {
                let p = |idx: usize| -> i32 { params.get(idx).and_then(Val::i32).unwrap_or(0) };
                let Some(source_key) = read_guest_str(&mut caller, p(0), p(1)) else {
                    results[0] = Val::I32(-1);
                    return Ok(());
                };
                let cover_url = non_empty(read_guest_str(&mut caller, p(2), p(3)));
                let title =
                    read_guest_str(&mut caller, p(4), p(5)).unwrap_or_else(|| source_key.clone());
                let author = non_empty(read_guest_str(&mut caller, p(6), p(7)));
                let artist = non_empty(read_guest_str(&mut caller, p(8), p(9)));
                let description = non_empty(read_guest_str(&mut caller, p(10), p(11)));
                let pub_status = match p(17) {
                    1 => PublicationStatus::Ongoing,
                    2 => PublicationStatus::Completed,
                    3 => PublicationStatus::Cancelled,
                    4 => PublicationStatus::OnHiatus,
                    _ => PublicationStatus::Unknown,
                };

                let rid = caller
                    .data_mut()
                    .arena
                    .insert(HostObject::Manga(MangaDetails {
                        source_key,
                        title,
                        author,
                        artist,
                        description,
                        genres: Vec::new(),
                        status: pub_status,
                        cover_url,
                    }));
                results[0] = Val::I32(rid);
                Ok(())
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::create_manga_result(manga_arr_rid, has_more) -> rid
    linker
        .func_wrap(
            "std",
            "create_manga_result",
            |mut caller: Caller<'_, PluginCallCtx>, arr_rid: i32, has_more: i32| -> i32 {
                let item_rids = match caller.data().arena.get(arr_rid) {
                    Some(HostObject::Array(v)) => v.clone(),
                    _ => Vec::new(),
                };
                let mut entries = Vec::with_capacity(item_rids.len());
                for r in item_rids {
                    if let Some(HostObject::Manga(m)) = caller.data().arena.get(r) {
                        entries.push(MangaSummary {
                            source_key: m.source_key.clone(),
                            title: m.title.clone(),
                            cover_url: m.cover_url.clone(),
                        });
                    }
                }
                caller.data_mut().arena.insert(HostObject::MangaResult {
                    entries,
                    has_more: has_more != 0,
                })
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::create_chapter(...) -> rid
    linker
        .func_wrap(
            "std",
            "create_chapter",
            |mut caller: Caller<'_, PluginCallCtx>,
             id_ptr: i32,
             id_len: i32,
             title_ptr: i32,
             title_len: i32,
             vol: f32,
             ch_num: f32,
             date_uploaded: f64,
             scan_ptr: i32,
             scan_len: i32,
             url_ptr: i32,
             url_len: i32,
             _lang_ptr: i32,
             _lang_len: i32|
             -> i32 {
                let Some(source_key) = read_guest_str(&mut caller, id_ptr, id_len) else {
                    return -1;
                };
                let raw_title = non_empty(read_guest_str(&mut caller, title_ptr, title_len));
                let chapter_number = (ch_num >= 0.0).then(|| f64::from(ch_num));
                let volume_number = (vol >= 0.0).then(|| f64::from(vol));
                let title = raw_title.unwrap_or_else(|| match chapter_number {
                    Some(n) => format!("Chapter {n}"),
                    None => source_key.clone(),
                });
                let scanlator = non_empty(read_guest_str(&mut caller, scan_ptr, scan_len));
                let url = non_empty(read_guest_str(&mut caller, url_ptr, url_len));
                let uploaded_at = (date_uploaded > 0.0).then_some(date_uploaded as i64);

                caller
                    .data_mut()
                    .arena
                    .insert(HostObject::Chapter(RemoteChapter {
                        source_key,
                        url,
                        title,
                        chapter_number,
                        volume_number,
                        scanlator,
                        uploaded_at,
                    }))
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // std::create_page(index, url_ptr, url_len, base64_ptr, base64_len, text_ptr, text_len) -> rid
    linker
        .func_wrap(
            "std",
            "create_page",
            |mut caller: Caller<'_, PluginCallCtx>,
             index: i32,
             url_ptr: i32,
             url_len: i32,
             _b64_ptr: i32,
             _b64_len: i32,
             _txt_ptr: i32,
             _txt_len: i32|
             -> i32 {
                let Some(locator) = read_guest_str(&mut caller, url_ptr, url_len) else {
                    return -1;
                };
                let idx = u32::try_from(index.max(0)).unwrap_or(0);
                caller.data_mut().arena.insert(HostObject::Page(PageRef {
                    index: idx,
                    locator,
                    headers: BTreeMap::new(),
                }))
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    Ok(())
}

fn register_json_and_defaults_imports(linker: &mut Linker<PluginCallCtx>) -> DomainResult<()> {
    // json::parse(ptr, len) -> rid
    linker
        .func_wrap(
            "json",
            "parse",
            |mut caller: Caller<'_, PluginCallCtx>, ptr: i32, len: i32| -> i32 {
                let Some(bytes) = read_guest_bytes(&mut caller, ptr, len) else {
                    return -1;
                };
                let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                    return -1;
                };
                caller.data_mut().arena.insert(HostObject::Json(val))
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // defaults::get(key_ptr, key_len) -> rid
    linker
        .func_wrap(
            "defaults",
            "get",
            |mut caller: Caller<'_, PluginCallCtx>, key_ptr: i32, key_len: i32| -> i32 {
                let Some(key) = read_guest_str(&mut caller, key_ptr, key_len) else {
                    return -1;
                };
                let val = caller.data().settings.get(&key).cloned();
                match val {
                    Some(serde_json::Value::String(s)) => {
                        caller.data_mut().arena.insert(HostObject::Str(s))
                    }
                    Some(v) => caller.data_mut().arena.insert(HostObject::Json(v)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    // defaults::set(key_ptr, key_len, val_rid)
    linker
        .func_wrap(
            "defaults",
            "set",
            |mut caller: Caller<'_, PluginCallCtx>, key_ptr: i32, key_len: i32, val_rid: i32| {
                let Some(key) = read_guest_str(&mut caller, key_ptr, key_len) else {
                    return;
                };
                let json_val = match caller.data().arena.get(val_rid) {
                    Some(HostObject::Str(s)) => serde_json::Value::String(s.clone()),
                    Some(HostObject::Json(v)) => v.clone(),
                    _ => return,
                };
                if let Some(obj) = caller.data_mut().settings.as_object_mut()
                    && obj.len() < 256
                {
                    obj.insert(key, json_val);
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    Ok(())
}

fn register_net_imports(linker: &mut Linker<PluginCallCtx>) -> DomainResult<()> {
    // net::init(method), net::set_url, net::set_header, net::set_body, net::send (async!), net::string, net::json, net::html
    linker
        .func_wrap(
            "net",
            "init",
            |mut caller: Caller<'_, PluginCallCtx>, method: i32| -> i32 {
                let m = match method {
                    1 => "POST",
                    2 => "PUT",
                    3 => "HEAD",
                    4 => "DELETE",
                    5 => "PATCH",
                    _ => "GET",
                };
                caller
                    .data_mut()
                    .arena
                    .insert(HostObject::NetRequest(PendingNetRequest {
                        method: m.to_owned(),
                        url: None,
                        headers: BTreeMap::new(),
                        body: None,
                        response_bytes: None,
                    }))
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "net",
            "set_url",
            |mut caller: Caller<'_, PluginCallCtx>, req_rid: i32, url_ptr: i32, url_len: i32| {
                let Some(u) = read_guest_str(&mut caller, url_ptr, url_len) else {
                    return;
                };
                if let Some(HostObject::NetRequest(req)) =
                    caller.data_mut().arena.get_mut(req_rid, u.len())
                {
                    req.url = Some(u);
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "net",
            "set_header",
            |mut caller: Caller<'_, PluginCallCtx>,
             req_rid: i32,
             k_ptr: i32,
             k_len: i32,
             v_ptr: i32,
             v_len: i32| {
                let (Some(k), Some(v)) = (
                    read_guest_str(&mut caller, k_ptr, k_len),
                    read_guest_str(&mut caller, v_ptr, v_len),
                ) else {
                    return;
                };
                if let Some(HostObject::NetRequest(req)) =
                    caller.data_mut().arena.get_mut(req_rid, k.len() + v.len())
                {
                    req.headers.insert(k, v);
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "net",
            "set_body",
            |mut caller: Caller<'_, PluginCallCtx>, req_rid: i32, ptr: i32, len: i32| {
                let Some(bytes) = read_guest_bytes(&mut caller, ptr, len) else {
                    return;
                };
                if let Some(HostObject::NetRequest(req)) =
                    caller.data_mut().arena.get_mut(req_rid, bytes.len())
                {
                    req.body = Some(bytes);
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap_async(
            "net",
            "send",
            |mut caller: Caller<'_, PluginCallCtx>, (req_rid,): (i32,)| {
                Box::new(async move {
                    let (method_str, url_opt, headers, body) =
                        match caller.data().arena.get(req_rid) {
                            Some(HostObject::NetRequest(r)) => (
                                r.method.clone(),
                                r.url.clone(),
                                r.headers.clone(),
                                r.body.clone(),
                            ),
                            _ => return,
                        };
                    let Some(url) = url_opt else { return };
                    let http = caller.data().http.clone();
                    match http
                        .send_raw_bounded(&method_str, &url, &headers, body, MAX_PAYLOAD_BYTES)
                        .await
                    {
                        Ok(bytes) => {
                            if let Some(HostObject::NetRequest(r)) =
                                caller.data_mut().arena.get_mut(req_rid, bytes.len())
                            {
                                r.response_bytes = Some(bytes.to_vec());
                            }
                        }
                        Err(err) => {
                            warn!(plugin = %caller.data().plugin_slug, error = %err, "AIX net::send failed");
                        }
                    }
                })
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "net",
            "string",
            |mut caller: Caller<'_, PluginCallCtx>, req_rid: i32| -> i32 {
                let s = match caller.data().arena.get(req_rid) {
                    Some(HostObject::NetRequest(r)) => r
                        .response_bytes
                        .as_ref()
                        .map(|b| String::from_utf8_lossy(b).into_owned()),
                    _ => None,
                };
                match s {
                    Some(val) => caller.data_mut().arena.insert(HostObject::Str(val)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "net",
            "json",
            |mut caller: Caller<'_, PluginCallCtx>, req_rid: i32| -> i32 {
                let parsed = match caller.data().arena.get(req_rid) {
                    Some(HostObject::NetRequest(r)) => r
                        .response_bytes
                        .as_ref()
                        .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok()),
                    _ => None,
                };
                match parsed {
                    Some(v) => caller.data_mut().arena.insert(HostObject::Json(v)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "net",
            "html",
            |mut caller: Caller<'_, PluginCallCtx>, req_rid: i32| -> i32 {
                let doc = match caller.data().arena.get(req_rid) {
                    Some(HostObject::NetRequest(r)) => {
                        r.response_bytes.as_ref().map(|b| HostObject::HtmlDoc {
                            raw_html: String::from_utf8_lossy(b).into_owned(),
                            base_uri: r.url.clone(),
                        })
                    }
                    _ => None,
                };
                match doc {
                    Some(d) => caller.data_mut().arena.insert(d),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    Ok(())
}

fn register_html_imports(linker: &mut Linker<PluginCallCtx>) -> DomainResult<()> {
    // html::parse, html::select, html::text, html::attr, html::first, html::last
    linker
        .func_wrap(
            "html",
            "parse",
            |mut caller: Caller<'_, PluginCallCtx>, ptr: i32, len: i32| -> i32 {
                let Some(raw_html) = read_guest_str(&mut caller, ptr, len) else {
                    return -1;
                };
                caller.data_mut().arena.insert(HostObject::HtmlDoc {
                    raw_html,
                    base_uri: None,
                })
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "html",
            "select",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32, sel_ptr: i32, sel_len: i32| -> i32 {
                let Some(css) = read_guest_str(&mut caller, sel_ptr, sel_len) else {
                    return -1;
                };
                let selected = match caller.data().arena.get(rid) {
                    Some(HostObject::HtmlDoc { raw_html, base_uri }) => {
                        select_from_document(raw_html, &css, base_uri.as_deref()).ok()
                    }
                    Some(HostObject::HtmlElement(el)) => el.select(&css).ok(),
                    Some(HostObject::HtmlElements(els)) => {
                        let mut acc = Vec::new();
                        for e in els {
                            if let Ok(mut sub) = e.select(&css) {
                                acc.append(&mut sub);
                            }
                        }
                        Some(acc)
                    }
                    _ => None,
                };
                match selected {
                    Some(els) => caller
                        .data_mut()
                        .arena
                        .insert(HostObject::HtmlElements(els)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "html",
            "first",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32| -> i32 {
                let el = match caller.data().arena.get(rid) {
                    Some(HostObject::HtmlElements(els)) => els.first().cloned(),
                    Some(HostObject::HtmlElement(e)) => Some(e.clone()),
                    _ => None,
                };
                match el {
                    Some(e) => caller.data_mut().arena.insert(HostObject::HtmlElement(e)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "html",
            "last",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32| -> i32 {
                let el = match caller.data().arena.get(rid) {
                    Some(HostObject::HtmlElements(els)) => els.last().cloned(),
                    Some(HostObject::HtmlElement(e)) => Some(e.clone()),
                    _ => None,
                };
                match el {
                    Some(e) => caller.data_mut().arena.insert(HostObject::HtmlElement(e)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "html",
            "text",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32| -> i32 {
                let txt = match caller.data().arena.get(rid) {
                    Some(HostObject::HtmlElement(el)) => Some(el.text.clone()),
                    Some(HostObject::HtmlElements(els)) => Some(
                        els.iter()
                            .map(|e| e.text.as_str())
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    _ => None,
                };
                match txt {
                    Some(s) => caller.data_mut().arena.insert(HostObject::Str(s)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    linker
        .func_wrap(
            "html",
            "attr",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32, a_ptr: i32, a_len: i32| -> i32 {
                let Some(attr_name) = read_guest_str(&mut caller, a_ptr, a_len) else {
                    return -1;
                };
                let val = match caller.data().arena.get(rid) {
                    Some(HostObject::HtmlElement(el)) => el.attr(&attr_name),
                    Some(HostObject::HtmlElements(els)) => {
                        els.first().and_then(|el| el.attr(&attr_name))
                    }
                    _ => None,
                };
                match val {
                    Some(s) => caller.data_mut().arena.insert(HostObject::Str(s)),
                    None => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(e.to_string()))?;

    Ok(())
}

/// Automatically defines trap-free `-1` / zero default stubs for unused optional SDK imports
/// (such as iOS `canvas` drawing routines) so compiled `.aix` binaries instantiate cleanly.
fn define_safe_fallback_imports(
    linker: &mut Linker<PluginCallCtx>,
    module: &Module,
) -> DomainResult<()> {
    for import in module.imports() {
        let ExternType::Func(func_ty) = import.ty() else {
            continue;
        };
        let mod_name = import.module().to_owned();
        let fn_name = import.name().to_owned();
        // `allow_shadowing(false)` is active, so already-registered host imports remain untouched.
        let _ = linker.func_new(
            &mod_name,
            &fn_name,
            func_ty.clone(),
            move |_, _, results| {
                for (dst, ty) in results.iter_mut().zip(func_ty.results()) {
                    *dst = match ty {
                        ValType::I32 => Val::I32(-1),
                        ValType::I64 => Val::I64(-1),
                        ValType::F32 => Val::F32(0),
                        ValType::F64 => Val::F64(0),
                        _ => Val::I32(0),
                    };
                }
                Ok(())
            },
        );
    }
    Ok(())
}

fn non_empty(opt: Option<String>) -> Option<String> {
    opt.filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm::WasmSandboxLimits;
    use std::io::Write;
    use tachirust_net::NetworkConfig;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    #[tokio::test]
    async fn loads_aix_package_parses_html_via_host_abi_and_handles_unused_imports() {
        let rt_res = WasmSandboxRuntime::new(WasmSandboxLimits::default());
        assert!(rt_res.is_ok());
        let Ok(rt) = rt_res else {
            panic!("test setup failed: rt")
        };

        let http_res = HardenedHttpClient::new(NetworkConfig::default());
        assert!(http_res.is_ok());
        let Ok(http) = http_res else {
            panic!("test setup failed: http")
        };

        // WAT mimicking an Aidoku .aix binary that imports `html::parse`, `html::select`,
        // `html::first`, `html::text`, `std::read_string`, `std::create_array`, `std::array_append`,
        // `std::create_manga`, `std::create_manga_result`, PLUS an unimplemented `canvas::new_context`!
        let aix_wat = r#"
        (module
          (import "html" "parse" (func $html_parse (param i32 i32) (result i32)))
          (import "html" "select" (func $html_select (param i32 i32 i32) (result i32)))
          (import "html" "first" (func $html_first (param i32) (result i32)))
          (import "html" "text" (func $html_text (param i32) (result i32)))
          (import "std" "string_len" (func $str_len (param i32) (result i32)))
          (import "std" "read_string" (func $read_str (param i32 i32 i32)))
          (import "std" "create_array" (func $create_array (result i32)))
          (import "std" "array_append" (func $array_append (param i32 i32)))
          (import "std" "create_manga" (func $create_manga
            (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32)
            (result i32)))
          (import "std" "create_manga_result" (func $create_manga_result (param i32 i32) (result i32)))
          (import "canvas" "new_context" (func $unused_canvas (param i32) (result i32)))

          (memory (export "memory") 2)
          (data (i32.const 32) "<div class=\"card\"><h3>Aidoku Clean Room</h3></div>")
          (data (i32.const 128) "div.card h3")
          (data (i32.const 160) "slug-42")

          (func (export "get_manga_list") (param $filters i32) (param $page i32) (result i32)
            (local $doc i32)
            (local $els i32)
            (local $el i32)
            (local $txt_rid i32)
            (local $tlen i32)
            (local $manga_rid i32)
            (local $arr_rid i32)

            ;; Parse HTML & select "div.card h3"
            (local.set $doc (call $html_parse (i32.const 32) (i32.const 50)))
            (local.set $els (call $html_select (local.get $doc) (i32.const 128) (i32.const 11)))
            (local.set $el (call $html_first (local.get $els)))
            (local.set $txt_rid (call $html_text (local.get $el)))
            (local.set $tlen (call $str_len (local.get $txt_rid)))
            (call $read_str (local.get $txt_rid) (i32.const 512) (local.get $tlen))

            (local.set $manga_rid (call $create_manga
              (i32.const 160) (i32.const 7)   ;; id = "slug-42"
              (i32.const 0) (i32.const 0)     ;; cover
              (i32.const 512) (local.get $tlen) ;; title read via html::text
              (i32.const 0) (i32.const 0)
              (i32.const 0) (i32.const 0)
              (i32.const 0) (i32.const 0)
              (i32.const 0) (i32.const 0)
              (i32.const 0) (i32.const 0) (i32.const 0)
              (i32.const 1) (i32.const 0) (i32.const 0)))

            (local.set $arr_rid (call $create_array))
            (call $array_append (local.get $arr_rid) (local.get $manga_rid))
            (call $create_manga_result (local.get $arr_rid) (i32.const 0)))
        )
        "#;

        let wasm_res = wat::parse_str(aix_wat);
        assert!(wasm_res.is_ok());
        let Ok(wasm_bytes) = wasm_res else {
            panic!("test setup failed: wasm_bytes")
        };

        // Build an in-memory .aix ZIP archive
        let mut zip_buf = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut zip_buf);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            assert!(zw.start_file("Payload/source.json", opts).is_ok());
            assert!(
                zw.write_all(
                    br#"{"info":{"id":"en.testcomic","name":"TestComic","version":3,"url":"https://example.com","contentRating":0,"languages":["en"]}}"#
                )
                .is_ok()
            );
            assert!(zw.start_file("Payload/main.wasm", opts).is_ok());
            assert!(zw.write_all(&wasm_bytes).is_ok());
            assert!(zw.start_file("Payload/filters.json", opts).is_ok());
            assert!(
                zw.write_all(
                    br#"[{"type":"select","id":"sort","name":"Sort","options":["Popular","Latest"],"default":0}]"#
                )
                .is_ok()
            );
            assert!(zw.start_file("Payload/settings.json", opts).is_ok());
            assert!(
                zw.write_all(
                    br#"[{"type":"group","items":[{"key":"data_saver","default":true}]}]"#
                )
                .is_ok()
            );
            assert!(zw.start_file("Payload/icon.png", opts).is_ok());
            assert!(
                zw.write_all(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2])
                    .is_ok()
            );
            assert!(zw.finish().is_ok());
        }

        let aix_src = AidokuAixSource::from_aix_bytes(rt, http, &zip_buf.into_inner(), json!({}));
        assert!(aix_src.is_ok(), "aix err: {:?}", aix_src.err());
        let Ok(src) = aix_src else {
            panic!("test setup failed: src")
        };

        assert_eq!(src.descriptor().slug.as_str(), "aix.en.testcomic");
        assert_eq!(src.descriptor().version, 3);
        assert_eq!(src.filter_schema().len(), 1);
        assert!(src.icon().is_some());
        assert_eq!(
            src.resolve_deep_url("https://example.com/series/slug-42"),
            Some(("series/slug-42".to_owned(), None))
        );

        let res = src.fetch_listing(ListingKind::Popular, 1).await;
        assert!(res.is_ok(), "listing err: {:?}", res.err());
        if let Ok(page) = res {
            assert_eq!(page.entries.len(), 1);
            assert_eq!(page.entries[0].source_key, "slug-42");
            assert_eq!(page.entries[0].title, "Aidoku Clean Room");
        }
    }
}
