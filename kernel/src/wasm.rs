use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;
use wasmi::errors::LimiterError;
use wasmi::{
    Caller, Config, Engine, Extern, Instance, Linker, Module, ResourceLimiter, Store, TrapCode,
};

use crate::{initfs, time};

pub const MAX_FUEL: u64 = 100_000;
pub const TRAP_TEST_FUEL: u64 = 10_000;
pub const MAX_WASM_MEMORY_BYTES: usize = 2 * 65_536; // 128 KiB (2 Wasm pages)
const MAX_WASM_TABLE_ELEMENTS: usize = 256;
const MAX_LOG_BYTES: usize = 256;
const MAX_WASM_RANDOM_BYTES: usize = 256;
const MAX_OUTPUT_BYTES: usize = 8192;
const WASM_HEADER: &[u8; 8] = b"\x00asm\x01\x00\x00\x00";

static WASM_STATE: Mutex<WasmRuntimeState> = Mutex::new(WasmRuntimeState::Empty);
static WASM_LOADED: AtomicBool = AtomicBool::new(false);
static WASM_COMPILED: AtomicBool = AtomicBool::new(false);
static WASM_COMPILE_US: AtomicU64 = AtomicU64::new(0);
static WASM_INVOCATIONS: AtomicU64 = AtomicU64::new(0);
static WASM_TRAPS: AtomicU64 = AtomicU64::new(0);
static WASM_FUEL_CONSUMED: AtomicU64 = AtomicU64::new(0);
static WASM_HOST_CALLS: AtomicU64 = AtomicU64::new(0);
static WASM_FUNCTIONS_REGISTERED: AtomicUsize = AtomicUsize::new(0);

struct WasmFunctionEntry {
    name: String,
    path: String,
    bytes: &'static [u8],
    module: Option<Module>,
    compile_us: u64,
    invocations: u64,
    fuel_consumed: u64,
}

struct WasmRegistry {
    engine: Engine,
    linker: Linker<WasmLimiter>,
    functions: Vec<WasmFunctionEntry>,
}

enum WasmRuntimeState {
    Empty,
    Ready(WasmRegistry),
}

struct WasmLimiter;

impl ResourceLimiter for WasmLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        let within_max = maximum.is_none_or(|m| desired <= m);
        Ok(within_max && desired <= MAX_WASM_MEMORY_BYTES)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        let within_max = maximum.is_none_or(|m| desired <= m);
        Ok(within_max && desired <= MAX_WASM_TABLE_ELEMENTS)
    }

    fn instances(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        1
    }

    fn memories(&self) -> usize {
        1
    }
}

/// Result of running the sandboxed WASM `GET /wasm` handler.
pub struct WasmExecResult {
    pub body: String,
    pub fuel_consumed: u64,
    pub computed: i32,
}

/// Result of running the sandboxed WASM `POST /wasm` handler.
pub struct WasmPostResult {
    pub json_body: String,
    pub fuel_consumed: u64,
}

/// Error returned by multi-function WASM lookup or execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmError {
    NotFound,
    Exec(&'static str),
}

impl WasmError {
    pub const fn as_str(self) -> &'static str {
        match self {
            WasmError::NotFound => "wasm function not found",
            WasmError::Exec(msg) => msg,
        }
    }
}

/// Metadata and per-function telemetry for a discovered `*.wasm` handler in `EMBERFS1`.
pub struct WasmFunctionInfo {
    pub name: String,
    pub path: String,
    pub bytes: usize,
    pub compiled: bool,
    pub compile_us: u64,
    pub invocations: u64,
    pub fuel_consumed: u64,
}

/// Live telemetry counters for embedded `wasmi` execution.
pub struct WasmStats {
    pub loaded: bool,
    pub compiled: bool,
    pub compile_us: u64,
    pub invocations: u64,
    pub traps: u64,
    pub total_fuel_consumed: u64,
    pub host_calls: u64,
    pub functions_registered: usize,
}

pub fn stats() -> WasmStats {
    WasmStats {
        loaded: WASM_LOADED.load(Ordering::Relaxed),
        compiled: WASM_COMPILED.load(Ordering::Relaxed),
        compile_us: WASM_COMPILE_US.load(Ordering::Relaxed),
        invocations: WASM_INVOCATIONS.load(Ordering::Relaxed),
        traps: WASM_TRAPS.load(Ordering::Relaxed),
        total_fuel_consumed: WASM_FUEL_CONSUMED.load(Ordering::Relaxed),
        host_calls: WASM_HOST_CALLS.load(Ordering::Relaxed),
        functions_registered: WASM_FUNCTIONS_REGISTERED.load(Ordering::Relaxed),
    }
}

/// Discovers all `*.wasm` handlers in `EMBERFS1`, verifies their 8-byte `\0asm\x01\0\0\0`
/// binary header, and initializes one shared `wasmi::Engine` + host `Linker` (lazy compile-once).
pub fn init_from_initfs() {
    let mut entries = Vec::new();
    for entry in initfs::entries() {
        let rel = entry.name().trim_start_matches('/');
        if !rel.ends_with(".wasm") {
            continue;
        }
        let data = entry.data();
        if data.len() < WASM_HEADER.len() || &data[..WASM_HEADER.len()] != WASM_HEADER {
            continue;
        }
        let Some(stem) = rel.strip_suffix(".wasm") else {
            continue;
        };
        let fn_name = stem.rsplit('/').next().unwrap_or(stem);
        if fn_name.is_empty() || entries.iter().any(|e: &WasmFunctionEntry| e.name == fn_name) {
            continue;
        }
        entries.push(WasmFunctionEntry {
            name: String::from(fn_name),
            path: String::from(rel),
            bytes: data,
            module: None,
            compile_us: 0,
            invocations: 0,
            fuel_consumed: 0,
        });
    }

    assert!(!entries.is_empty(), "no valid *.wasm handlers found in initfs");

    let mut cfg = Config::default();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg);
    let linker = build_host_linker(&engine);
    let count = entries.len();

    println!(
        "[WASM] Registered {} handler(s) from EMBERFS1 (shared Engine+Linker, lazy-compile, fuel_limit={}, mem_limit={}KiB)",
        count,
        MAX_FUEL,
        MAX_WASM_MEMORY_BYTES / 1024
    );
    for entry in &entries {
        println!(
            "[WASM]   fn '{}' <- /{} ({} bytes)",
            entry.name, entry.path, entry.bytes.len()
        );
    }

    *WASM_STATE.lock() = WasmRuntimeState::Ready(WasmRegistry {
        engine,
        linker,
        functions: entries,
    });
    WASM_FUNCTIONS_REGISTERED.store(count, Ordering::Relaxed);
    WASM_LOADED.store(true, Ordering::Relaxed);
    WASM_COMPILED.store(false, Ordering::Relaxed);
    WASM_COMPILE_US.store(0, Ordering::Relaxed);
}

fn build_host_linker(engine: &Engine) -> Linker<WasmLimiter> {
    let mut linker = Linker::<WasmLimiter>::new(engine);
    linker
        .func_wrap(
            "ember",
            "ember_uptime_ms",
            |_caller: Caller<'_, WasmLimiter>| -> u64 {
                WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
                time::now_ms()
            },
        )
        .expect("failed to register ember_uptime_ms host import");

    linker
        .func_wrap(
            "ember",
            "ember_log",
            |caller: Caller<'_, WasmLimiter>, ptr: i32, len: i32| {
                WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
                let (Ok(start), Ok(raw_len)) = (usize::try_from(ptr), usize::try_from(len)) else {
                    return;
                };
                let capped_len = raw_len.min(MAX_LOG_BYTES);
                let Some(end) = start.checked_add(capped_len) else {
                    return;
                };
                let Some(Extern::Memory(mem)) = caller.get_export("memory") else {
                    return;
                };
                let data = mem.data(&caller);
                let Some(slice) = data.get(start..end) else {
                    return;
                };
                if let Ok(msg) = core::str::from_utf8(slice) {
                    println!("[WASM-GUEST] {}", msg);
                }
            },
        )
        .expect("failed to register ember_log host import");

    linker
        .func_wrap(
            "ember",
            "ember_random_bytes",
            |mut caller: Caller<'_, WasmLimiter>, ptr: i32, len: i32| -> i32 {
                WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
                let (Ok(start), Ok(n)) = (usize::try_from(ptr), usize::try_from(len)) else {
                    return -1;
                };
                if n > MAX_WASM_RANDOM_BYTES {
                    return -1;
                }
                let mut tmp = [0u8; MAX_WASM_RANDOM_BYTES];
                if crate::rng::fill_bytes(&mut tmp[..n]).is_err() {
                    return -1;
                }
                let Some(Extern::Memory(mem)) = caller.get_export("memory") else {
                    return -1;
                };
                let Some(end) = start.checked_add(n) else {
                    return -1;
                };
                let data = mem.data_mut(&mut caller);
                let Some(dst) = data.get_mut(start..end) else {
                    return -1;
                };
                dst.copy_from_slice(&tmp[..n]);
                n as i32
            },
        )
        .expect("failed to register ember_random_bytes host import");

    linker
}

fn acquire_function(name: &str) -> Result<(Engine, Module, Linker<WasmLimiter>, usize), WasmError> {
    let mut guard = WASM_STATE.lock();
    let WasmRuntimeState::Ready(registry) = &mut *guard else {
        return Err(WasmError::Exec("WASM runtime not initialized"));
    };

    let Some(idx) = registry.functions.iter().position(|f| f.name == name) else {
        return Err(WasmError::NotFound);
    };

    let module = if let Some(cached) = &registry.functions[idx].module {
        cached.clone()
    } else {
        let t0 = time::now_us();
        let entry = &mut registry.functions[idx];
        let compiled = Module::new(&registry.engine, entry.bytes)
            .map_err(|_| WasmError::Exec("failed to compile WASM module"))?;
        let elapsed_us = time::now_us().saturating_sub(t0);
        entry.module = Some(compiled.clone());
        entry.compile_us = elapsed_us;
        WASM_COMPILE_US.fetch_add(elapsed_us, Ordering::Relaxed);
        WASM_COMPILED.store(true, Ordering::Relaxed);
        println!(
            "[WASM] Compiled /{} -> fn '{}' in {}.{:03}ms (cached for reuse)",
            entry.path,
            entry.name,
            elapsed_us / 1000,
            elapsed_us % 1000
        );
        compiled
    };

    Ok((
        registry.engine.clone(),
        module,
        registry.linker.clone(),
        idx,
    ))
}

fn record_function_usage(idx: usize, fuel_consumed: u64, trapped: bool) {
    WASM_FUEL_CONSUMED.fetch_add(fuel_consumed, Ordering::Relaxed);
    if trapped {
        WASM_TRAPS.fetch_add(1, Ordering::Relaxed);
    } else {
        WASM_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
    }

    let mut guard = WASM_STATE.lock();
    if let WasmRuntimeState::Ready(registry) = &mut *guard {
        if let Some(entry) = registry.functions.get_mut(idx) {
            if !trapped {
                entry.invocations += 1;
            }
            entry.fuel_consumed += fuel_consumed;
        }
    }
}

/// Returns a snapshot of all registered `*.wasm` handlers and their execution telemetry.
pub fn list_functions() -> Vec<WasmFunctionInfo> {
    let guard = WASM_STATE.lock();
    let WasmRuntimeState::Ready(registry) = &*guard else {
        return Vec::new();
    };
    registry
        .functions
        .iter()
        .map(|f| WasmFunctionInfo {
            name: f.name.clone(),
            path: f.path.clone(),
            bytes: f.bytes.len(),
            compiled: f.module.is_some(),
            compile_us: f.compile_us,
            invocations: f.invocations,
            fuel_consumed: f.fuel_consumed,
        })
        .collect()
}

fn instantiate_with_fuel(
    name: &str,
    fuel_budget: u64,
) -> Result<(Store<WasmLimiter>, Instance, usize), WasmError> {
    let (engine, module, linker, idx) = acquire_function(name)?;

    let mut store = Store::new(&engine, WasmLimiter);
    store.limiter(|limiter| limiter);
    store
        .set_fuel(fuel_budget)
        .map_err(|_| WasmError::Exec("failed to set WASM fuel"))?;

    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .map_err(|_| WasmError::Exec("failed to instantiate WASM module"))?;
    Ok((store, instance, idx))
}

fn read_guest_output(
    store: &mut Store<WasmLimiter>,
    instance: &Instance,
    out_len_raw: i32,
) -> Result<String, &'static str> {
    let out_len = usize::try_from(out_len_raw).map_err(|_| "negative WASM response length")?;
    if out_len > MAX_OUTPUT_BYTES {
        return Err("WASM response length exceeds cap");
    }

    let out_offset = match instance.get_typed_func::<(), i32>(&*store, "output_ptr") {
        Ok(f) => {
            let ptr = f
                .call(&mut *store, ())
                .map_err(|_| "WASM trap during 'output_ptr'")?;
            usize::try_from(ptr).map_err(|_| "negative WASM output_ptr")?
        }
        Err(_) => 0,
    };

    let memory = instance
        .get_memory(&*store, "memory")
        .ok_or("missing exported memory 'memory'")?;
    let mem_data = memory.data(&*store);
    let end = out_offset
        .checked_add(out_len)
        .ok_or("WASM output range overflow")?;
    let slice = mem_data
        .get(out_offset..end)
        .ok_or("WASM response slice out of bounds")?;

    let msg = core::str::from_utf8(slice).map_err(|_| "WASM response payload is not valid UTF-8")?;
    Ok(String::from(msg))
}

/// Runs optional `add(a, b)` and `handle_request(req_id)` on a registered WASM function `name`.
pub fn run_named_get(name: &str, req_id: u32, a: i32, b: i32) -> Result<WasmExecResult, WasmError> {
    let (mut store, instance, idx) = instantiate_with_fuel(name, MAX_FUEL)?;

    let computed = match instance.get_typed_func::<(i32, i32), i32>(&store, "add") {
        Ok(add_fn) => add_fn
            .call(&mut store, (a, b))
            .map_err(|_| WasmError::Exec("WASM trap during 'add'"))?,
        Err(_) => 0,
    };

    let handle_fn = instance
        .get_typed_func::<i32, i32>(&store, "handle_request")
        .map_err(|_| WasmError::Exec("missing exported function 'handle_request'"))?;
    let out_len_raw = handle_fn
        .call(&mut store, req_id as i32)
        .map_err(|_| WasmError::Exec("WASM trap during 'handle_request'"))?;

    let body = read_guest_output(&mut store, &instance, out_len_raw).map_err(WasmError::Exec)?;
    let fuel_consumed = MAX_FUEL.saturating_sub(store.get_fuel().unwrap_or(0));

    record_function_usage(idx, fuel_consumed, false);

    Ok(WasmExecResult {
        body,
        fuel_consumed,
        computed,
    })
}

/// Copies `body` into `input_ptr()` and invokes `handle_post(req_id, len)` on function `name`.
pub fn run_named_post(name: &str, req_id: u32, body: &[u8]) -> Result<WasmPostResult, WasmError> {
    let (mut store, instance, idx) = instantiate_with_fuel(name, MAX_FUEL)?;

    let in_ptr_fn = instance
        .get_typed_func::<(), i32>(&store, "input_ptr")
        .map_err(|_| WasmError::Exec("missing exported function 'input_ptr'"))?;
    let in_cap_fn = instance
        .get_typed_func::<(), i32>(&store, "input_cap")
        .map_err(|_| WasmError::Exec("missing exported function 'input_cap'"))?;
    let in_offset = usize::try_from(
        in_ptr_fn
            .call(&mut store, ())
            .map_err(|_| WasmError::Exec("WASM trap during 'input_ptr'"))?,
    )
    .map_err(|_| WasmError::Exec("negative WASM input_ptr"))?;
    let in_cap = usize::try_from(
        in_cap_fn
            .call(&mut store, ())
            .map_err(|_| WasmError::Exec("WASM trap during 'input_cap'"))?,
    )
    .map_err(|_| WasmError::Exec("negative WASM input_cap"))?;

    if body.len() > in_cap {
        return Err(WasmError::Exec("request body exceeds WASM guest input_cap"));
    }

    let memory = instance
        .get_memory(&store, "memory")
        .ok_or(WasmError::Exec("missing exported memory 'memory'"))?;
    {
        let mem_data = memory.data_mut(&mut store);
        let end = in_offset
            .checked_add(body.len())
            .ok_or(WasmError::Exec("WASM input range overflow"))?;
        let dst = mem_data
            .get_mut(in_offset..end)
            .ok_or(WasmError::Exec("WASM input buffer out of bounds"))?;
        dst.copy_from_slice(body);
    }

    let post_fn = instance
        .get_typed_func::<(i32, i32), i32>(&store, "handle_post")
        .map_err(|_| WasmError::Exec("missing exported function 'handle_post'"))?;
    let out_len_raw = post_fn
        .call(&mut store, (req_id as i32, body.len() as i32))
        .map_err(|_| WasmError::Exec("WASM trap during 'handle_post'"))?;

    let json_body = read_guest_output(&mut store, &instance, out_len_raw).map_err(WasmError::Exec)?;
    let fuel_consumed = MAX_FUEL.saturating_sub(store.get_fuel().unwrap_or(0));

    record_function_usage(idx, fuel_consumed, false);

    Ok(WasmPostResult {
        json_body,
        fuel_consumed,
    })
}

/// Runs `spin_forever()` under a tight fuel budget (`TRAP_TEST_FUEL`) and catches `OutOfFuel`.
pub fn run_fuel_trap_test() -> Result<(), (&'static str, u64)> {
    let (mut store, instance, idx) =
        instantiate_with_fuel("handler", TRAP_TEST_FUEL).map_err(|err| (err.as_str(), 0))?;

    let spin_fn = instance
        .get_typed_func::<(), i32>(&store, "spin_forever")
        .map_err(|_| ("missing exported function 'spin_forever'", 0))?;

    let res = spin_fn.call(&mut store, ());
    let fuel_consumed = TRAP_TEST_FUEL.saturating_sub(store.get_fuel().unwrap_or(0));

    match res {
        Ok(_) => Err(("expected infinite loop trap, function returned", fuel_consumed)),
        Err(err) => {
            record_function_usage(idx, fuel_consumed, true);
            if matches!(err.as_trap_code(), Some(TrapCode::OutOfFuel)) {
                Err(("out_of_fuel", fuel_consumed))
            } else {
                Err(("wasm_trap", fuel_consumed))
            }
        }
    }
}
