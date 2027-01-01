//! Wasmtime sandbox for raw-ABI WebAssembly plugins: fuel, epoch wall-clock
//! and linear-memory budgets over the shared ABI (exports `rcad_alloc` /
//! `rcad_dealloc` / `rcad_plugin_info` / `rcad_plugin_invoke`, imports
//! `env.rcad_host_call`).

use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;
use wasm_plugin_abi::host::HostBridge;
use wasm_plugin_abi::{PluginBudget, PluginManifest, ResolvedBudget};
use wasmtime::{
    Caller, Config, Engine, Instance, Memory, Module, OptLevel, Store, StoreLimits,
    StoreLimitsBuilder, Trap, TypedFunc,
};

fn engine_config() -> Config {
    let mut config = Config::default();
    config.cranelift_opt_level(OptLevel::Speed);
    config.consume_fuel(true);
    config.epoch_interruption(true);
    config
}

fn memory_limit_bytes(budget: ResolvedBudget) -> usize {
    budget.memory_mb as usize * 1024 * 1024
}

/// Map a wasmtime call error to a host-facing message; a budget trap gets a
/// dedicated message instead of the generic trap text.
fn describe_call_error(error: wasmtime::Error, what: &str, budget: ResolvedBudget) -> String {
    if let Some(trap) = error.downcast_ref::<Trap>() {
        match trap {
            Trap::OutOfFuel => {
                return format!(
                    "{what}: plugin exceeded its fuel budget ({} units)",
                    budget.fuel
                )
            }
            Trap::Interrupt => {
                return format!(
                    "{what}: plugin exceeded its time budget ({} ms)",
                    budget.timeout_ms
                )
            }
            _ => {}
        }
    }
    format!("{what}: {error}")
}

fn pack(ptr: u32, len: u32) -> u64 {
    (ptr as u64) | ((len as u64) << 32)
}

fn unpack(packed: u64) -> (u32, u32) {
    ((packed & 0xffff_ffff) as u32, (packed >> 32) as u32)
}

fn read_str(memory: &[u8], ptr: u32, len: u32, what: &str) -> Result<String, wasmtime::Error> {
    let start = ptr as usize;
    let end = start.saturating_add(len as usize);
    let bytes = memory
        .get(start..end)
        .ok_or_else(|| wasmtime::Error::msg(format!("{what} is outside guest memory")))?;
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|error| wasmtime::Error::msg(format!("{what} is not UTF-8: {error}")))
}

struct HostState {
    bridge: Box<dyn HostBridge + Send + Sync>,
    limits: StoreLimits,
}

/// A compiled plugin module.
pub struct Plugin {
    engine: Engine,
    module: Module,
}

impl Plugin {
    /// Compile one plugin module from raw wasm bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let engine = Engine::new(&engine_config()).map_err(|error| format!("engine: {error}"))?;
        let module =
            Module::from_binary(&engine, bytes).map_err(|error| format!("module: {error}"))?;
        Ok(Self { engine, module })
    }

    /// Read and compile a plugin from a file.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let bytes =
            std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
        Self::from_bytes(&bytes)
    }

    /// Instantiate the plugin with a host bridge and the host default budget.
    pub fn instantiate(
        &self,
        bridge: impl HostBridge + Send + Sync + 'static,
    ) -> Result<PluginInstance, String> {
        self.instantiate_with_budget(bridge, PluginBudget::default())
    }

    /// Instantiate the plugin with a host bridge and an explicit budget. The
    /// budget is clamped to the host ceiling; the plugin manifest's declared
    /// budget can tighten or relax it (within the ceiling) via
    /// [`PluginInstance::apply_budget`].
    pub fn instantiate_with_budget(
        &self,
        bridge: impl HostBridge + Send + Sync + 'static,
        budget: PluginBudget,
    ) -> Result<PluginInstance, String> {
        let budget = budget.resolved();
        let mut linker = wasmtime::Linker::new(&self.engine);
        linker
            .func_wrap("env", "rcad_host_call", rcad_host_call)
            .map_err(|error| format!("link rcad_host_call: {error}"))?;
        let mut store = Store::new(
            &self.engine,
            HostState {
                bridge: Box::new(bridge),
                limits: StoreLimitsBuilder::new()
                    .memory_size(memory_limit_bytes(budget))
                    .build(),
            },
        );
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(budget.fuel)
            .map_err(|error| format!("fuel: {error}"))?;
        // Hold the epoch deadline off until a call arms it.
        store.set_epoch_deadline(u64::MAX / 2);
        let instance = linker
            .instantiate(&mut store, &self.module)
            .map_err(|error| format!("instantiate: {error}"))?;
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| "plugin does not export memory".to_string())?;
        let info = instance
            .get_typed_func::<(), u64>(&mut store, "rcad_plugin_info")
            .map_err(|error| format!("rcad_plugin_info: {error}"))?;
        let invoke = instance
            .get_typed_func::<(u32, u32, u32, u32), u64>(&mut store, "rcad_plugin_invoke")
            .map_err(|error| format!("rcad_plugin_invoke: {error}"))?;
        let alloc = instance
            .get_typed_func::<u32, u32>(&mut store, "rcad_alloc")
            .map_err(|error| format!("rcad_alloc: {error}"))?;
        let dealloc = instance
            .get_typed_func::<(u32, u32), ()>(&mut store, "rcad_dealloc")
            .map_err(|error| format!("rcad_dealloc: {error}"))?;
        let blob = instance
            .get_typed_func::<(), u64>(&mut store, "rcad_plugin_blob")
            .ok();
        Ok(PluginInstance {
            store,
            memory,
            info,
            invoke,
            alloc,
            dealloc,
            blob,
            _instance: instance,
            budget,
        })
    }
}

/// One instantiated plugin, bound to one host bridge.
pub struct PluginInstance {
    store: Store<HostState>,
    memory: Memory,
    info: TypedFunc<(), u64>,
    invoke: TypedFunc<(u32, u32, u32, u32), u64>,
    alloc: TypedFunc<u32, u32>,
    dealloc: TypedFunc<(u32, u32), ()>,
    blob: Option<TypedFunc<(), u64>>,
    _instance: Instance,
    budget: ResolvedBudget,
}

impl PluginInstance {
    /// The active resolved budget.
    pub fn budget(&self) -> ResolvedBudget {
        self.budget
    }

    /// Apply a plugin-declared budget on top of the current one, clamped to
    /// the host ceiling. Rejects a memory budget smaller than the memory the
    /// plugin already holds.
    pub fn apply_budget(&mut self, budget: PluginBudget) -> Result<(), String> {
        let resolved = budget.resolved();
        let bytes = memory_limit_bytes(resolved);
        let current = self.memory.data_size(&self.store);
        if current > bytes {
            return Err(format!(
                "plugin memory ({current} bytes) already exceeds its budget ({bytes} bytes)"
            ));
        }
        self.store.data_mut().limits = StoreLimitsBuilder::new().memory_size(bytes).build();
        self.budget = resolved;
        Ok(())
    }

    /// Run `call` under the fuel and wall-clock budget; a watchdog increments
    /// the engine epoch on overrun.
    fn guarded<T>(
        store: &mut Store<HostState>,
        engine: &Engine,
        budget: ResolvedBudget,
        what: &str,
        call: impl FnOnce(&mut Store<HostState>) -> Result<T, wasmtime::Error>,
    ) -> Result<T, String> {
        store
            .set_fuel(budget.fuel)
            .map_err(|error| format!("{what}: fuel: {error}"))?;
        store.set_epoch_deadline(1);
        let (tx, rx) = mpsc::channel::<()>();
        let timer_engine = engine.clone();
        let watchdog = std::thread::Builder::new()
            .name("wasm-plugin-watchdog".to_string())
            .spawn(move || {
                if rx
                    .recv_timeout(Duration::from_millis(u64::from(budget.timeout_ms)))
                    .is_err()
                {
                    timer_engine.increment_epoch();
                }
            })
            .ok();
        let result = call(store);
        let _ = tx.send(());
        if let Some(watchdog) = watchdog {
            let _ = watchdog.join();
        }
        result.map_err(|error| describe_call_error(error, what, budget))
    }

    /// The plugin manifest.
    pub fn info(&mut self) -> Result<PluginManifest, String> {
        let budget = self.budget;
        let engine = self.engine();
        let Self {
            store,
            memory,
            info,
            ..
        } = self;
        let bytes = Self::guarded(store, &engine, budget, "rcad_plugin_info", |store| {
            let packed = info.call(&mut *store, ())?;
            let (ptr, len) = unpack(packed);
            memory
                .data(&*store)
                .get(ptr as usize..ptr as usize + len as usize)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| wasmtime::Error::msg("plugin reply is outside guest memory"))
        })?;
        serde_json::from_slice(&bytes).map_err(|error| format!("manifest: {error}"))
    }

    fn engine(&self) -> Engine {
        self.store.engine().clone()
    }

    /// Run one command, JSON in / JSON out.
    pub fn invoke(&mut self, command: &str, args: &str) -> Result<Value, String> {
        let budget = self.budget;
        let engine = self.engine();
        let Self {
            store,
            memory,
            invoke,
            alloc,
            dealloc,
            ..
        } = self;
        let bytes = Self::guarded(store, &engine, budget, "rcad_plugin_invoke", |store| {
            let alloc_len = |store: &mut Store<HostState>,
                             bytes: &[u8]|
             -> Result<u32, wasmtime::Error> {
                let ptr = alloc.call(&mut *store, bytes.len() as u32)?;
                let start = ptr as usize;
                let end = start
                    .checked_add(bytes.len())
                    .ok_or_else(|| wasmtime::Error::msg("plugin alloc is outside guest memory"))?;
                memory
                    .data_mut(&mut *store)
                    .get_mut(start..end)
                    .ok_or_else(|| wasmtime::Error::msg("plugin alloc is outside guest memory"))?
                    .copy_from_slice(bytes);
                Ok(ptr)
            };
            let command_ptr = alloc_len(store, command.as_bytes())?;
            let args_ptr = alloc_len(store, args.as_bytes())?;
            let packed = invoke.call(
                &mut *store,
                (
                    command_ptr,
                    command.len() as u32,
                    args_ptr,
                    args.len() as u32,
                ),
            )?;
            let (ptr, len) = unpack(packed);
            let bytes = memory
                .data(&*store)
                .get(ptr as usize..ptr as usize + len as usize)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| wasmtime::Error::msg("plugin reply is outside guest memory"))?;
            let _ = dealloc.call(&mut *store, (command_ptr, command.len() as u32));
            let _ = dealloc.call(&mut *store, (args_ptr, args.len() as u32));
            Ok(bytes)
        })?;
        serde_json::from_slice(&bytes).map_err(|error| format!("envelope: {error}"))
    }

    /// The binary payload produced by the last command, when the plugin
    /// exports `rcad_plugin_blob`; empty otherwise.
    pub fn take_blob(&mut self) -> Result<Vec<u8>, String> {
        let budget = self.budget;
        let engine = self.engine();
        let Self {
            store,
            memory,
            blob,
            ..
        } = self;
        let Some(blob_fn) = blob.as_ref() else {
            return Ok(Vec::new());
        };
        Self::guarded(store, &engine, budget, "rcad_plugin_blob", |store| {
            let packed = blob_fn.call(&mut *store, ())?;
            let (ptr, len) = unpack(packed);
            if len == 0 {
                return Ok(Vec::new());
            }
            memory
                .data(&*store)
                .get(ptr as usize..ptr as usize + len as usize)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| wasmtime::Error::msg("plugin blob is outside guest memory"))
        })
    }
}

/// The host call: read the request from guest memory, call the bridge, write
/// the reply into a guest allocation, and return it packed.
fn rcad_host_call(
    mut caller: Caller<'_, HostState>,
    service_ptr: u32,
    service_len: u32,
    method_ptr: u32,
    method_len: u32,
    payload_ptr: u32,
    payload_len: u32,
) -> wasmtime::Result<i64> {
    let memory = caller
        .get_export("memory")
        .and_then(|export| export.into_memory())
        .ok_or_else(|| wasmtime::Error::msg("plugin does not export memory"))?;
    let (service, method, payload) = {
        let data = memory.data(&caller);
        (
            read_str(data, service_ptr, service_len, "service")?,
            read_str(data, method_ptr, method_len, "method")?,
            read_str(data, payload_ptr, payload_len, "payload")?,
        )
    };
    let reply = caller
        .data()
        .bridge
        .call(&service, &method, &payload)
        .map_err(wasmtime::Error::msg)?;
    let bytes = reply.to_json().into_bytes();
    let alloc = caller
        .get_export("rcad_alloc")
        .and_then(|export| export.into_func())
        .ok_or_else(|| wasmtime::Error::msg("plugin does not export rcad_alloc"))?
        .typed::<u32, u32>(&caller)?;
    let ptr = alloc.call(&mut caller, bytes.len() as u32)?;
    let start = ptr as usize;
    let end = start
        .checked_add(bytes.len())
        .ok_or_else(|| wasmtime::Error::msg("plugin alloc is outside guest memory"))?;
    memory
        .data_mut(&mut caller)
        .get_mut(start..end)
        .ok_or_else(|| wasmtime::Error::msg("plugin alloc is outside guest memory"))?
        .copy_from_slice(&bytes);
    Ok(pack(ptr, bytes.len() as u32) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_plugin_abi::host::HostReply;

    struct NoHost;

    impl HostBridge for NoHost {
        fn call(&self, _s: &str, _m: &str, _p: &str) -> Result<HostReply, String> {
            Ok(HostReply::err("no host"))
        }
    }

    fn from_wat(wat: &str) -> Plugin {
        let engine = Engine::new(&engine_config()).expect("engine");
        let module = Module::new(&engine, wat).expect("wat module");
        Plugin { engine, module }
    }

    fn spin_plugin() -> Plugin {
        from_wat(
            r#"(module
                (memory (export "memory") 1)
                (func (export "rcad_alloc") (param i32) (result i32) i32.const 0)
                (func (export "rcad_dealloc") (param i32 i32))
                (func (export "rcad_plugin_info") (result i64) (i64.const 0))
                (func (export "rcad_plugin_invoke") (param i32 i32 i32 i32) (result i64)
                    (loop $spin (br $spin))
                    (i64.const 0))
            )"#,
        )
    }

    #[test]
    fn a_plugin_over_its_fuel_budget_is_stopped() {
        let plugin = spin_plugin();
        let mut instance = plugin
            .instantiate_with_budget(
                NoHost,
                PluginBudget {
                    fuel: Some(10_000),
                    memory_mb: None,
                    timeout_ms: Some(5_000),
                },
            )
            .expect("instantiate");
        assert_eq!(instance.budget().fuel, 10_000);
        let error = instance.invoke("spin", "{}").expect_err("fuel trap");
        assert!(error.contains("fuel budget"), "{error}");
    }

    #[test]
    fn a_plugin_over_its_time_budget_is_interrupted() {
        let plugin = spin_plugin();
        let mut instance = plugin
            .instantiate_with_budget(
                NoHost,
                PluginBudget {
                    fuel: Some(PluginBudget::MAX_FUEL),
                    memory_mb: None,
                    timeout_ms: Some(20),
                },
            )
            .expect("instantiate");
        let started = std::time::Instant::now();
        let error = instance.invoke("spin", "{}").expect_err("timeout trap");
        assert!(error.contains("time budget"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn a_plugin_over_its_memory_budget_is_rejected() {
        let plugin = from_wat(
            r#"(module
                (memory (export "memory") 32)
                (func (export "rcad_alloc") (param i32) (result i32) i32.const 0)
                (func (export "rcad_dealloc") (param i32 i32))
                (func (export "rcad_plugin_info") (result i64) (i64.const 0))
                (func (export "rcad_plugin_invoke") (param i32 i32 i32 i32) (result i64)
                    (i64.const 0))
            )"#,
        );
        let error = match plugin.instantiate_with_budget(
            NoHost,
            PluginBudget {
                fuel: None,
                memory_mb: Some(1),
                timeout_ms: None,
            },
        ) {
            Ok(_) => panic!("32 pages must not fit a 1 MiB budget"),
            Err(error) => error,
        };
        assert!(error.to_lowercase().contains("memory"), "{error}");
    }

    #[test]
    fn an_out_of_range_allocator_is_an_error_not_a_host_panic() {
        let plugin = from_wat(
            r#"(module
                (memory (export "memory") 1)
                (func (export "rcad_alloc") (param i32) (result i32) i32.const 65536)
                (func (export "rcad_dealloc") (param i32 i32))
                (func (export "rcad_plugin_info") (result i64) (i64.const 0))
                (func (export "rcad_plugin_invoke") (param i32 i32 i32 i32) (result i64)
                    (i64.const 0))
            )"#,
        );
        let mut instance = plugin
            .instantiate_with_budget(NoHost, PluginBudget::default())
            .expect("instantiate");
        let error = instance.invoke("echo", "{}").expect_err("bad alloc");
        assert!(error.contains("outside guest memory"), "{error}");
    }

    #[test]
    fn applying_a_manifest_budget_updates_the_instance() {
        let plugin = spin_plugin();
        let mut instance = plugin
            .instantiate_with_budget(NoHost, PluginBudget::default())
            .expect("instantiate");
        instance
            .apply_budget(PluginBudget {
                fuel: Some(12_345),
                memory_mb: Some(2),
                timeout_ms: Some(50),
            })
            .expect("apply budget");
        let budget = instance.budget();
        assert_eq!(budget.fuel, 12_345);
        assert_eq!(budget.memory_mb, 2);
        assert_eq!(budget.timeout_ms, 50);
    }
}
