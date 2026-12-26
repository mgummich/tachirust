//! Capability-free Wasmtime sandbox engine with 32 MiB memory cap, CPU fuel metering, and epoch deadlines.

pub mod aix_plugin;
pub mod arena;
pub mod native_plugin;

use std::sync::Arc;
use std::time::Duration;

use tokio::task::AbortHandle;
use wasmtime::{Caller, Config, Engine, Extern, Module, Store, StoreLimits, StoreLimitsBuilder};

use tachirust_domain::{DomainError, DomainResult};
use tachirust_net::HardenedHttpClient;

use crate::wasm::arena::HandleArena;

/// Default maximum linear memory per WASM invocation (32 MiB).
pub const DEFAULT_MAX_WASM_MEMORY_BYTES: usize = 32 * 1024 * 1024;
/// Default CPU instruction fuel budget per WASM invocation.
pub const DEFAULT_FUEL_BUDGET: u64 = 50_000_000;
/// Default wall-clock epoch deadline ticks (1 tick = 1 second -> 20s timeout).
pub const DEFAULT_EPOCH_DEADLINE_SECS: u64 = 20;

#[derive(Debug, Clone)]
pub struct WasmSandboxLimits {
    pub max_memory_bytes: usize,
    pub fuel_budget: u64,
    pub epoch_deadline_secs: u64,
}

impl Default for WasmSandboxLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_MAX_WASM_MEMORY_BYTES,
            fuel_budget: DEFAULT_FUEL_BUDGET,
            epoch_deadline_secs: DEFAULT_EPOCH_DEADLINE_SECS,
        }
    }
}

pub struct PluginCallCtx {
    pub plugin_slug: String,
    pub http: HardenedHttpClient,
    pub settings: serde_json::Value,
    pub arena: HandleArena,
    pub limits: StoreLimits,
}

/// Shared Wasmtime JIT engine with background 1Hz epoch ticker for wall-clock deadline enforcement.
pub struct WasmSandboxRuntime {
    engine: Engine,
    limits: WasmSandboxLimits,
    ticker_abort: AbortHandle,
}

impl WasmSandboxRuntime {
    pub fn new(limits: WasmSandboxLimits) -> DomainResult<Arc<Self>> {
        let mut cfg = Config::new();
        cfg.async_support(true);
        cfg.consume_fuel(true);
        cfg.epoch_interruption(true);
        cfg.wasm_bulk_memory(true);
        cfg.wasm_multi_value(true);
        cfg.max_wasm_stack(1024 * 1024);

        let engine = Engine::new(&cfg).map_err(|e| {
            DomainError::Internal(format!("failed initializing Wasmtime engine: {e}"))
        })?;

        let ticker_engine = engine.clone();
        let ticker = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                ticker_engine.increment_epoch();
            }
        });

        Ok(Arc::new(Self {
            engine,
            limits,
            ticker_abort: ticker.abort_handle(),
        }))
    }

    #[must_use]
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn compile_module(&self, wasm_bytes: &[u8]) -> DomainResult<Module> {
        Module::new(&self.engine, wasm_bytes).map_err(|e| {
            DomainError::Validation(format!("invalid or unsupported WASM module: {e}"))
        })
    }

    pub fn new_store(
        &self,
        plugin_slug: String,
        http: HardenedHttpClient,
        settings: serde_json::Value,
    ) -> DomainResult<Store<PluginCallCtx>> {
        let store_limits = StoreLimitsBuilder::new()
            .memory_size(self.limits.max_memory_bytes)
            .table_elements(16_384)
            .instances(4)
            .tables(4)
            .memories(2)
            .build();

        let ctx = PluginCallCtx {
            plugin_slug,
            http,
            settings,
            arena: HandleArena::new(),
            limits: store_limits,
        };

        let mut store = Store::new(&self.engine, ctx);
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(self.limits.fuel_budget)
            .map_err(|e| DomainError::Internal(format!("failed setting WASM fuel: {e}")))?;
        store.set_epoch_deadline(self.limits.epoch_deadline_secs);
        Ok(store)
    }
}

impl Drop for WasmSandboxRuntime {
    fn drop(&mut self) {
        self.ticker_abort.abort();
    }
}

/// Safely reads UTF-8 string bytes from guest WASM linear memory `memory` at `[ptr..ptr+len]`.
pub(crate) fn read_guest_str(
    caller: &mut Caller<'_, PluginCallCtx>,
    ptr: i32,
    len: i32,
) -> Option<String> {
    let bytes = read_guest_bytes(caller, ptr, len)?;
    String::from_utf8(bytes).ok()
}

/// Safely copies `[ptr..ptr+len]` out of guest WASM linear memory with strict bounds checks.
pub(crate) fn read_guest_bytes(
    caller: &mut Caller<'_, PluginCallCtx>,
    ptr: i32,
    len: i32,
) -> Option<Vec<u8>> {
    if ptr < 0 || len < 0 {
        return None;
    }
    let start = usize::try_from(ptr).ok()?;
    let size = usize::try_from(len).ok()?;
    if size > 16 * 1024 * 1024 {
        return None;
    }
    let end = start.checked_add(size)?;
    let mem = match caller.get_export("memory") {
        Some(Extern::Memory(m)) => m,
        _ => return None,
    };
    let data = mem.data(&*caller);
    data.get(start..end).map(<[u8]>::to_vec)
}

/// Safely writes `src` into guest WASM linear memory `[dst_ptr..dst_ptr+src.len()]`.
pub(crate) fn write_guest_bytes(
    caller: &mut Caller<'_, PluginCallCtx>,
    dst_ptr: i32,
    src: &[u8],
) -> bool {
    if dst_ptr < 0 {
        return false;
    }
    let Ok(start) = usize::try_from(dst_ptr) else {
        return false;
    };
    let Some(end) = start.checked_add(src.len()) else {
        return false;
    };
    let mem = match caller.get_export("memory") {
        Some(Extern::Memory(m)) => m,
        _ => return false,
    };
    let data = mem.data_mut(caller);
    let Some(slice) = data.get_mut(start..end) else {
        return false;
    };
    slice.copy_from_slice(src);
    true
}

pub(crate) fn map_wasm_trap(slug: &str, err: &wasmtime::Error) -> DomainError {
    let msg = err.to_string();
    if msg.contains("fuel") || msg.contains("epoch") || msg.contains("interrupt") {
        DomainError::Source {
            source_slug: slug.to_owned(),
            message: format!("WASM plugin execution budget exceeded (fuel/timeout): {msg}"),
        }
    } else {
        DomainError::Source {
            source_slug: slug.to_owned(),
            message: format!("WASM sandbox trap: {msg}"),
        }
    }
}
