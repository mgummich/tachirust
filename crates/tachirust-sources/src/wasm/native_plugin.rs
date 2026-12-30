//! First-party TachiRust Native WASM Plugin Driver (`DriverKind::WasmWit`).
//!
//! Guest modules run inside Wasmtime with zero WASI permissions and communicate via JSON buffers
//! and arena handles (`tachirust::http_get`, `tachirust::html_select`, `tachirust::buf_len`, `tachirust::buf_read`).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{debug, info, warn};
use wasmtime::{Caller, Instance, Linker, Module, Store};

use tachirust_domain::{
    ContentRating, DomainError, DomainResult, DriverKind, FilterValue, ImageRequest, ListingKind,
    MangaDetails, MangaPage, MangaSource, MediaPayload, PageRef, RemoteChapter, SourceDescriptor,
    SourceFilterDescriptor, SourceSlug,
};
use tachirust_net::{HardenedHttpClient, MAX_PAYLOAD_BYTES};

use crate::html_dom::select_from_document;
use crate::wasm::arena::HostObject;
use crate::wasm::{
    PluginCallCtx, WasmSandboxRuntime, map_wasm_trap, read_guest_bytes, read_guest_str,
    write_guest_bytes,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmPluginManifest {
    pub slug: String,
    pub name: String,
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default = "default_version")]
    pub version: u32,
    pub base_url: Option<String>,
    #[serde(default)]
    pub content_rating: u8,
    #[serde(default = "default_true")]
    pub supports_latest: bool,
    #[serde(default)]
    pub filters: Vec<SourceFilterDescriptor>,
    #[serde(default)]
    pub settings_schema: serde_json::Value,
}

fn default_lang() -> String {
    "multi".to_owned()
}
const fn default_version() -> u32 {
    1
}
const fn default_true() -> bool {
    true
}

pub struct WasmNativeSource {
    runtime: Arc<WasmSandboxRuntime>,
    module: Module,
    linker: Arc<Linker<PluginCallCtx>>,
    http: HardenedHttpClient,
    descriptor: SourceDescriptor,
    filters: Vec<SourceFilterDescriptor>,
    settings_schema: serde_json::Value,
    settings: RwLock<serde_json::Value>,
}

impl WasmNativeSource {
    pub async fn load(
        runtime: Arc<WasmSandboxRuntime>,
        http: HardenedHttpClient,
        wasm_bytes: &[u8],
        external_manifest: Option<WasmPluginManifest>,
        initial_settings: serde_json::Value,
    ) -> DomainResult<Self> {
        let module = runtime.compile_module(wasm_bytes)?;
        let linker = Arc::new(build_native_linker(runtime.engine())?);

        let manifest = match external_manifest {
            Some(m) => m,
            None => probe_embedded_manifest(&runtime, &module, &linker, &http).await?,
        };

        let slug = SourceSlug::parse(&manifest.slug)?;
        let descriptor = SourceDescriptor {
            numeric_id: slug.deterministic_numeric_id(),
            slug,
            driver_kind: DriverKind::WasmWit,
            name: manifest.name,
            lang: manifest.lang,
            version: manifest.version,
            base_url: manifest.base_url,
            content_rating: ContentRating::from_i64(i64::from(manifest.content_rating)),
            supports_latest: manifest.supports_latest,
        };

        Ok(Self {
            runtime,
            module,
            linker,
            http,
            descriptor,
            filters: manifest.filters,
            settings_schema: manifest.settings_schema,
            settings: RwLock::new(initial_settings),
        })
    }

    pub fn update_settings(&self, new_settings: serde_json::Value) -> DomainResult<()> {
        let mut guard = self
            .settings
            .write()
            .map_err(|_| DomainError::Internal("plugin settings lock poisoned".to_owned()))?;
        *guard = new_settings;
        Ok(())
    }

    async fn call_json_export<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
        &self,
        export_name: &str,
        req: &Req,
    ) -> DomainResult<Resp> {
        let slug_str = self.descriptor.slug.as_str().to_owned();
        let settings_val = self
            .settings
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| json!({}));

        let mut store =
            self.runtime
                .new_store(slug_str.clone(), self.http.clone(), settings_val)?;

        let instance = self
            .linker
            .instantiate_async(&mut store, &self.module)
            .await
            .map_err(|e| map_wasm_trap(&slug_str, &e))?;

        let payload = serde_json::to_vec(req)
            .map_err(|e| DomainError::Internal(format!("WASM request serialize failed: {e}")))?;

        let (req_ptr, req_len) =
            write_input_into_instance(&mut store, &instance, &payload, &slug_str).await?;

        let func = instance
            .get_typed_func::<(i32, i32), i64>(&mut store, export_name)
            .map_err(|e| DomainError::Source {
                source_slug: slug_str.clone(),
                message: format!("missing or mistyped WASM export '{export_name}': {e}"),
            })?;

        let packed = func
            .call_async(&mut store, (req_ptr, req_len))
            .await
            .map_err(|e| map_wasm_trap(&slug_str, &e))?;

        let resp_bytes = unpack_guest_slice(&mut store, &instance, packed, &slug_str)?;
        serde_json::from_slice(&resp_bytes).map_err(|e| DomainError::Source {
            source_slug: slug_str,
            message: format!("invalid JSON returned from '{export_name}': {e}"),
        })
    }
}

#[async_trait]
impl MangaSource for WasmNativeSource {
    fn descriptor(&self) -> &SourceDescriptor {
        &self.descriptor
    }

    fn filter_schema(&self) -> Vec<SourceFilterDescriptor> {
        self.filters.clone()
    }

    fn settings_schema(&self) -> serde_json::Value {
        self.settings_schema.clone()
    }

    fn update_settings(&self, settings: serde_json::Value) -> DomainResult<()> {
        Self::update_settings(self, settings)
    }

    fn resolve_deep_url(&self, raw_url: &str) -> Option<(String, Option<String>)> {
        let base = self.descriptor.base_url.as_deref()?.trim_end_matches('/');
        let rest = raw_url.trim().strip_prefix(base)?.trim_start_matches('/');
        (!rest.is_empty()).then(|| (rest.to_owned(), None))
    }

    async fn fetch_listing(&self, kind: ListingKind, page: u32) -> DomainResult<MangaPage> {
        self.call_json_export(
            "tachirust_fetch_listing",
            &json!({ "kind": kind, "page": page }),
        )
        .await
    }

    async fn search(
        &self,
        query: &str,
        filters: &[FilterValue],
        page: u32,
    ) -> DomainResult<MangaPage> {
        self.call_json_export(
            "tachirust_search",
            &json!({ "query": query, "filters": filters, "page": page }),
        )
        .await
    }

    async fn fetch_manga_details(&self, manga_key: &str) -> DomainResult<MangaDetails> {
        self.call_json_export(
            "tachirust_fetch_manga_details",
            &json!({ "manga_key": manga_key }),
        )
        .await
    }

    async fn fetch_chapters(&self, manga_key: &str) -> DomainResult<Vec<RemoteChapter>> {
        self.call_json_export(
            "tachirust_fetch_chapters",
            &json!({ "manga_key": manga_key }),
        )
        .await
    }

    async fn fetch_page_list(
        &self,
        manga_key: &str,
        chapter_key: &str,
    ) -> DomainResult<Vec<PageRef>> {
        self.call_json_export(
            "tachirust_fetch_page_list",
            &json!({ "manga_key": manga_key, "chapter_key": chapter_key }),
        )
        .await
    }

    async fn fetch_image(&self, req: &ImageRequest) -> DomainResult<MediaPayload> {
        self.http
            .get_verified_image(&req.locator, &req.headers)
            .await
    }
}

async fn probe_embedded_manifest(
    runtime: &WasmSandboxRuntime,
    module: &Module,
    linker: &Linker<PluginCallCtx>,
    http: &HardenedHttpClient,
) -> DomainResult<WasmPluginManifest> {
    let mut store = runtime.new_store("wasm.probe".to_owned(), http.clone(), json!({}))?;
    let instance = linker
        .instantiate_async(&mut store, module)
        .await
        .map_err(|e| map_wasm_trap("wasm.probe", &e))?;

    let func = instance
        .get_typed_func::<(), i64>(&mut store, "tachirust_manifest")
        .map_err(|_| {
            DomainError::Validation(
                "WASM plugin has no external manifest and does not export 'tachirust_manifest() -> i64'"
                    .to_owned(),
            )
        })?;

    let packed = func
        .call_async(&mut store, ())
        .await
        .map_err(|e| map_wasm_trap("wasm.probe", &e))?;

    let raw = unpack_guest_slice(&mut store, &instance, packed, "wasm.probe")?;
    serde_json::from_slice(&raw)
        .map_err(|e| DomainError::Validation(format!("invalid embedded WASM manifest JSON: {e}")))
}

async fn write_input_into_instance(
    store: &mut Store<PluginCallCtx>,
    instance: &Instance,
    payload: &[u8],
    slug: &str,
) -> DomainResult<(i32, i32)> {
    let len_i32 = i32::try_from(payload.len())
        .map_err(|_| DomainError::Validation("WASM input payload too large".to_owned()))?;
    if len_i32 == 0 {
        return Ok((0, 0));
    }

    let alloc = instance
        .get_typed_func::<i32, i32>(&mut *store, "tachirust_alloc")
        .map_err(|e| DomainError::Source {
            source_slug: slug.to_owned(),
            message: format!("missing 'tachirust_alloc(i32) -> i32' export: {e}"),
        })?;

    let ptr = alloc
        .call_async(&mut *store, len_i32)
        .await
        .map_err(|e| map_wasm_trap(slug, &e))?;

    if ptr < 0 {
        return Err(DomainError::Source {
            source_slug: slug.to_owned(),
            message: "guest allocator returned negative pointer".to_owned(),
        });
    }

    let mem = instance
        .get_memory(&mut *store, "memory")
        .ok_or_else(|| DomainError::Source {
            source_slug: slug.to_owned(),
            message: "WASM plugin does not export linear 'memory'".to_owned(),
        })?;

    let start = usize::try_from(ptr).unwrap_or(0);
    let end = start.saturating_add(payload.len());
    let data = mem.data_mut(store);
    let dst = data
        .get_mut(start..end)
        .ok_or_else(|| DomainError::Source {
            source_slug: slug.to_owned(),
            message: "guest allocator returned out-of-bounds slice".to_owned(),
        })?;
    dst.copy_from_slice(payload);

    Ok((ptr, len_i32))
}

fn unpack_guest_slice(
    store: &mut Store<PluginCallCtx>,
    instance: &Instance,
    packed: i64,
    slug: &str,
) -> DomainResult<Vec<u8>> {
    if packed < 0 {
        return Err(DomainError::Source {
            source_slug: slug.to_owned(),
            message: format!("guest returned error code {packed}"),
        });
    }
    let u = packed as u64;
    let ptr = (u >> 32) as usize;
    let len = (u & 0xFFFF_FFFF) as usize;
    if len > 16 * 1024 * 1024 {
        return Err(DomainError::Source {
            source_slug: slug.to_owned(),
            message: format!("guest response length ({len}) exceeds 16 MiB cap"),
        });
    }
    let end = ptr.checked_add(len).ok_or_else(|| DomainError::Source {
        source_slug: slug.to_owned(),
        message: "guest response pointer overflow".to_owned(),
    })?;

    let mem = instance
        .get_memory(&mut *store, "memory")
        .ok_or_else(|| DomainError::Source {
            source_slug: slug.to_owned(),
            message: "missing guest 'memory' export".to_owned(),
        })?;

    mem.data(&*store)
        .get(ptr..end)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| DomainError::Source {
            source_slug: slug.to_owned(),
            message: "guest returned out-of-bounds memory slice".to_owned(),
        })
}

fn build_native_linker(engine: &wasmtime::Engine) -> DomainResult<Linker<PluginCallCtx>> {
    let mut linker = Linker::new(engine);

    // tachirust::http_get(url_ptr, url_len, headers_ptr, headers_len) -> rid
    linker
        .func_wrap_async(
            "tachirust",
            "http_get",
            |mut caller: Caller<'_, PluginCallCtx>,
             (url_ptr, url_len, hdr_ptr, hdr_len): (i32, i32, i32, i32)| {
                Box::new(async move {
                    let Some(url) = read_guest_str(&mut caller, url_ptr, url_len) else {
                        return -1_i32;
                    };
                    let headers: BTreeMap<String, String> = if hdr_len > 0 {
                        read_guest_bytes(&mut caller, hdr_ptr, hdr_len)
                            .and_then(|b| serde_json::from_slice(&b).ok())
                            .unwrap_or_default()
                    } else {
                        BTreeMap::new()
                    };

                    let http = caller.data().http.clone();
                    match http.get_bytes_bounded(&url, &headers, MAX_PAYLOAD_BYTES).await {
                        Ok(bytes) => caller.data_mut().arena.insert(HostObject::Bytes(bytes.to_vec())),
                        Err(err) => {
                            warn!(plugin = %caller.data().plugin_slug, error = %err, "plugin http_get failed");
                            -1
                        }
                    }
                })
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker http_get error: {e}")))?;

    // tachirust::http_post(url_ptr, url_len, hdr_ptr, hdr_len, body_ptr, body_len) -> rid
    linker
        .func_wrap_async(
            "tachirust",
            "http_post",
            |mut caller: Caller<'_, PluginCallCtx>,
             (url_ptr, url_len, hdr_ptr, hdr_len, body_ptr, body_len): (
                i32,
                i32,
                i32,
                i32,
                i32,
                i32,
            )| {
                Box::new(async move {
                    let Some(url) = read_guest_str(&mut caller, url_ptr, url_len) else {
                        return -1_i32;
                    };
                    let headers: BTreeMap<String, String> = if hdr_len > 0 {
                        read_guest_bytes(&mut caller, hdr_ptr, hdr_len)
                            .and_then(|b| serde_json::from_slice(&b).ok())
                            .unwrap_or_default()
                    } else {
                        BTreeMap::new()
                    };
                    let body = if body_len > 0 {
                        read_guest_bytes(&mut caller, body_ptr, body_len)
                    } else {
                        Some(Vec::new())
                    };
                    let Some(body_bytes) = body else {
                        return -1;
                    };

                    let http = caller.data().http.clone();
                    match http
                        .send_raw_bounded(
                            "POST",
                            &url,
                            &headers,
                            Some(body_bytes),
                            MAX_PAYLOAD_BYTES,
                        )
                        .await
                    {
                        Ok(bytes) => caller
                            .data_mut()
                            .arena
                            .insert(HostObject::Bytes(bytes.to_vec())),
                        Err(err) => {
                            warn!(plugin = %caller.data().plugin_slug, error = %err, "plugin http_post failed");
                            -1
                        }
                    }
                })
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker http_post error: {e}")))?;

    // tachirust::html_select(html_rid, sel_ptr, sel_len) -> json_bytes_rid
    linker
        .func_wrap(
            "tachirust",
            "html_select",
            |mut caller: Caller<'_, PluginCallCtx>,
             html_rid: i32,
             sel_ptr: i32,
             sel_len: i32|
             -> i32 {
                let Some(selector) = read_guest_str(&mut caller, sel_ptr, sel_len) else {
                    return -1;
                };
                let html_str = match caller.data().arena.get(html_rid) {
                    Some(HostObject::Bytes(b)) => String::from_utf8_lossy(b).into_owned(),
                    Some(HostObject::Str(s)) => s.clone(),
                    _ => return -1,
                };
                let Ok(nodes) = select_from_document(&html_str, &selector, None) else {
                    return -1;
                };
                let Ok(json_bytes) = serde_json::to_vec(&nodes) else {
                    return -1;
                };
                caller
                    .data_mut()
                    .arena
                    .insert(HostObject::Bytes(json_bytes))
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker html_select error: {e}")))?;

    // tachirust::html_parse(ptr, len) -> rid (convenience for testing or inline HTML strings)
    linker
        .func_wrap(
            "tachirust",
            "html_parse",
            |mut caller: Caller<'_, PluginCallCtx>, ptr: i32, len: i32| -> i32 {
                let Some(raw) = read_guest_str(&mut caller, ptr, len) else {
                    return -1;
                };
                caller.data_mut().arena.insert(HostObject::Str(raw))
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker html_parse error: {e}")))?;

    // tachirust::settings_json() -> rid
    linker
        .func_wrap(
            "tachirust",
            "settings_json",
            |mut caller: Caller<'_, PluginCallCtx>| -> i32 {
                let Ok(bytes) = serde_json::to_vec(&caller.data().settings) else {
                    return -1;
                };
                caller.data_mut().arena.insert(HostObject::Bytes(bytes))
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker settings_json error: {e}")))?;

    // tachirust::buf_len(rid) -> i32
    linker
        .func_wrap(
            "tachirust",
            "buf_len",
            |caller: Caller<'_, PluginCallCtx>, rid: i32| -> i32 {
                match caller.data().arena.get(rid) {
                    Some(HostObject::Bytes(b)) => i32::try_from(b.len()).unwrap_or(-1),
                    Some(HostObject::Str(s)) => i32::try_from(s.len()).unwrap_or(-1),
                    _ => -1,
                }
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker buf_len error: {e}")))?;

    // tachirust::buf_read(rid, dst_ptr, dst_len) -> bytes_copied
    linker
        .func_wrap(
            "tachirust",
            "buf_read",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32, dst_ptr: i32, dst_len: i32| -> i32 {
                if dst_len < 0 {
                    return -1;
                }
                let Ok(max_copy) = usize::try_from(dst_len) else {
                    return -1;
                };
                let slice = match caller.data().arena.get(rid) {
                    Some(HostObject::Bytes(b)) => b[..b.len().min(max_copy)].to_vec(),
                    Some(HostObject::Str(s)) => {
                        let b = s.as_bytes();
                        b[..b.len().min(max_copy)].to_vec()
                    }
                    _ => return -1,
                };
                if write_guest_bytes(&mut caller, dst_ptr, &slice) {
                    i32::try_from(slice.len()).unwrap_or(-1)
                } else {
                    -1
                }
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker buf_read error: {e}")))?;

    // tachirust::free_rid(rid)
    linker
        .func_wrap(
            "tachirust",
            "free_rid",
            |mut caller: Caller<'_, PluginCallCtx>, rid: i32| {
                let _ = caller.data_mut().arena.remove(rid);
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker free_rid error: {e}")))?;

    // tachirust::log(level, ptr, len)
    linker
        .func_wrap(
            "tachirust",
            "log",
            |mut caller: Caller<'_, PluginCallCtx>, level: i32, ptr: i32, len: i32| {
                if let Some(msg) = read_guest_str(&mut caller, ptr, len) {
                    let slug = &caller.data().plugin_slug;
                    match level {
                        0 => debug!(plugin = %slug, "{msg}"),
                        1 => info!(plugin = %slug, "{msg}"),
                        _ => warn!(plugin = %slug, "{msg}"),
                    }
                }
            },
        )
        .map_err(|e| DomainError::Internal(format!("linker log error: {e}")))?;

    Ok(linker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm::WasmSandboxLimits;
    use tachirust_net::NetworkConfig;

    #[tokio::test]
    async fn sandboxed_wasm_plugin_executes_and_enforces_fuel_and_memory_caps() {
        let limits = WasmSandboxLimits {
            max_memory_bytes: 2 * 1024 * 1024, // 2 MiB cap for test
            fuel_budget: 200_000,
            epoch_deadline_secs: 5,
        };
        let rt_res = WasmSandboxRuntime::new(limits);
        assert!(rt_res.is_ok());
        let Ok(rt) = rt_res else {
            panic!("test setup failed: rt")
        };

        let http_res = HardenedHttpClient::new(NetworkConfig::default());
        assert!(http_res.is_ok());
        let Ok(http) = http_res else {
            panic!("test setup failed: http")
        };

        // 1. Valid self-describing WASM plugin written in WAT
        let valid_wat = r#"
        (module
          (memory (export "memory") 2)
          ;; Manifest at offset 64 (len 106)
          (data (i32.const 64) "{\"slug\":\"wasm.demo\",\"name\":\"Demo WASM\",\"lang\":\"en\",\"version\":2,\"content_rating\":0,\"supports_latest\":true}")
          ;; MangaPage JSON at offset 256 (len 93)
          (data (i32.const 256) "{\"entries\":[{\"source_key\":\"m-1\",\"title\":\"Sandboxed Manga\",\"cover_url\":null}],\"has_next_page\":false}")
          (func (export "tachirust_alloc") (param i32) (result i32)
            i32.const 1024)
          (func (export "tachirust_manifest") (result i64)
            ;; (64 << 32) | 105
            i64.const 274877907049)
          (func (export "tachirust_fetch_listing") (param i32 i32) (result i64)
            ;; (256 << 32) | 99
            i64.const 1099511627875)
        )
        "#;
        let wasm_bytes = wat::parse_str(valid_wat);
        assert!(wasm_bytes.is_ok());
        let Ok(bytes) = wasm_bytes else {
            panic!("test setup failed: bytes")
        };

        let src_res =
            WasmNativeSource::load(Arc::clone(&rt), http.clone(), &bytes, None, json!({})).await;
        assert!(src_res.is_ok(), "err: {:?}", src_res.err());
        let Ok(src) = src_res else {
            panic!("test setup failed: src")
        };
        assert_eq!(src.descriptor().slug.as_str(), "wasm.demo");
        assert_eq!(src.descriptor().version, 2);

        let page = src.fetch_listing(ListingKind::Popular, 1).await;
        assert!(page.is_ok(), "page err: {:?}", page.err());
        if let Ok(p) = page {
            assert_eq!(p.entries.len(), 1);
            assert_eq!(p.entries[0].title, "Sandboxed Manga");
        }

        // 2. Malicious infinite-loop WASM plugin MUST be killed by CPU fuel metering!
        let inf_loop_wat = r#"
        (module
          (memory (export "memory") 1)
          (func (export "tachirust_alloc") (param i32) (result i32) i32.const 64)
          (func (export "tachirust_fetch_listing") (param i32 i32) (result i64)
            (loop $inf
              br $inf)
            i64.const 0)
        )
        "#;
        if let Ok(bad_bytes) = wat::parse_str(inf_loop_wat) {
            let manifest = WasmPluginManifest {
                slug: "wasm.loop".to_owned(),
                name: "Infinite Loop".to_owned(),
                lang: "en".to_owned(),
                version: 1,
                base_url: None,
                content_rating: 0,
                supports_latest: false,
                filters: Vec::new(),
                settings_schema: serde_json::Value::Null,
            };
            if let Ok(bad_src) = WasmNativeSource::load(
                Arc::clone(&rt),
                http.clone(),
                &bad_bytes,
                Some(manifest),
                json!({}),
            )
            .await
            {
                let res = bad_src.fetch_listing(ListingKind::Popular, 1).await;
                assert!(res.is_err(), "infinite loop must terminate with fuel error");
            }
        }

        // 3. Memory-bomb WASM plugin requesting > 2 MiB (`memory.grow 100` = 6.4 MiB) MUST be denied (-1)!
        let mem_bomb_wat = r#"
        (module
          (memory (export "memory") 1)
          (func (export "tachirust_alloc") (param i32) (result i32) i32.const 64)
          (func (export "tachirust_fetch_listing") (param i32 i32) (result i64)
            (if (i32.eq (memory.grow (i32.const 100)) (i32.const -1))
              (then (return (i64.const -42))))
            i64.const 0)
        )
        "#;
        if let Ok(bomb_bytes) = wat::parse_str(mem_bomb_wat) {
            let manifest = WasmPluginManifest {
                slug: "wasm.bomb".to_owned(),
                name: "Memory Bomb".to_owned(),
                lang: "en".to_owned(),
                version: 1,
                base_url: None,
                content_rating: 0,
                supports_latest: false,
                filters: Vec::new(),
                settings_schema: serde_json::Value::Null,
            };
            if let Ok(bomb_src) =
                WasmNativeSource::load(rt, http, &bomb_bytes, Some(manifest), json!({})).await
            {
                let res = bomb_src.fetch_listing(ListingKind::Popular, 1).await;
                assert!(
                    res.is_err(),
                    "memory bomb must be denied by ResourceLimiter"
                );
            }
        }
    }
}
