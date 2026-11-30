use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;
use wasmi::errors::LimiterError;
use wasmi::{Config, Engine, Instance, Linker, Module, ResourceLimiter, Store, TrapCode};

use crate::initfs;

pub const MAX_FUEL: u64 = 100_000;
pub const TRAP_TEST_FUEL: u64 = 10_000;
pub const MAX_WASM_MEMORY_BYTES: usize = 2 * 65_536; // 128 KiB (2 Wasm pages)
const MAX_WASM_TABLE_ELEMENTS: usize = 256;

static WASM_RUNTIME: Mutex<Option<WasmRuntime>> = Mutex::new(None);
static WASM_LOADED: AtomicBool = AtomicBool::new(false);
static WASM_INVOCATIONS: AtomicU64 = AtomicU64::new(0);
static WASM_TRAPS: AtomicU64 = AtomicU64::new(0);
static WASM_FUEL_CONSUMED: AtomicU64 = AtomicU64::new(0);

struct WasmRuntime {
    engine: Engine,
    module: Module,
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

/// Result of running the sandboxed WASM HTTP handler.
pub struct WasmExecResult {
    pub body: String,
    pub fuel_consumed: u64,
    pub computed: i32,
}

/// Live telemetry counters for embedded `wasmi` execution.
pub struct WasmStats {
    pub loaded: bool,
    pub invocations: u64,
    pub traps: u64,
    pub total_fuel_consumed: u64,
}

pub fn stats() -> WasmStats {
    WasmStats {
        loaded: WASM_LOADED.load(Ordering::Relaxed),
        invocations: WASM_INVOCATIONS.load(Ordering::Relaxed),
        traps: WASM_TRAPS.load(Ordering::Relaxed),
        total_fuel_consumed: WASM_FUEL_CONSUMED.load(Ordering::Relaxed),
    }
}

/// Validates and pre-compiles `/handler.wasm` from `initfs` once at boot.
pub fn init_from_initfs() {
    let wasm_bytes = initfs::get("handler.wasm").expect("handler.wasm missing from initfs");

    let mut config = Config::default();
    config.consume_fuel(true);
    let engine = Engine::new(&config);
    let module = Module::new(&engine, wasm_bytes).expect("failed to compile /handler.wasm");

    *WASM_RUNTIME.lock() = Some(WasmRuntime { engine, module });
    WASM_LOADED.store(true, Ordering::Relaxed);

    println!(
        "[WASM] Loaded & compiled /handler.wasm ({} bytes, fuel_limit={}, mem_limit={}KiB)",
        wasm_bytes.len(),
        MAX_FUEL,
        MAX_WASM_MEMORY_BYTES / 1024
    );
}

fn instantiate_with_fuel(
    fuel_budget: u64,
) -> Result<(Store<WasmLimiter>, Instance), &'static str> {
    let (engine, module) = {
        let guard = WASM_RUNTIME.lock();
        let rt = guard.as_ref().ok_or("WASM runtime not initialized")?;
        (rt.engine.clone(), rt.module.clone())
    };

    let mut store = Store::new(&engine, WasmLimiter);
    store.limiter(|limiter| limiter);
    store
        .set_fuel(fuel_budget)
        .map_err(|_| "failed to set WASM fuel")?;

    let linker = Linker::<WasmLimiter>::new(&engine);
    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .map_err(|_| "failed to instantiate WASM module")?;
    Ok((store, instance))
}

/// Runs `add(a, b)` and `handle_request(req_id)` inside a fresh sandboxed `Store`.
pub fn run_handler(req_id: u32, a: i32, b: i32) -> Result<WasmExecResult, &'static str> {
    let (mut store, instance) = instantiate_with_fuel(MAX_FUEL)?;

    let add_fn = instance
        .get_typed_func::<(i32, i32), i32>(&store, "add")
        .map_err(|_| "missing exported function 'add'")?;
    let computed = add_fn
        .call(&mut store, (a, b))
        .map_err(|_| "WASM trap during 'add'")?;

    let handle_fn = instance
        .get_typed_func::<i32, i32>(&store, "handle_request")
        .map_err(|_| "missing exported function 'handle_request'")?;
    let out_len_raw = handle_fn
        .call(&mut store, req_id as i32)
        .map_err(|_| "WASM trap during 'handle_request'")?;

    let out_len = usize::try_from(out_len_raw).map_err(|_| "negative WASM response length")?;
    let memory = instance
        .get_memory(&store, "memory")
        .ok_or("missing exported memory 'memory'")?;
    let mem_data = memory.data(&store);
    if out_len > mem_data.len() || out_len > 4096 {
        return Err("WASM response length out of bounds");
    }
    let msg = core::str::from_utf8(&mem_data[..out_len])
        .map_err(|_| "WASM response payload is not valid UTF-8")?;
    let body = String::from(msg);

    let remaining = store.get_fuel().unwrap_or(0);
    let fuel_consumed = MAX_FUEL.saturating_sub(remaining);

    WASM_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
    WASM_FUEL_CONSUMED.fetch_add(fuel_consumed, Ordering::Relaxed);

    Ok(WasmExecResult {
        body,
        fuel_consumed,
        computed,
    })
}

/// Runs `spin_forever()` under a tight fuel budget (`TRAP_TEST_FUEL`) and catches `OutOfFuel`.
pub fn run_fuel_trap_test() -> Result<(), (&'static str, u64)> {
    let (mut store, instance) =
        instantiate_with_fuel(TRAP_TEST_FUEL).map_err(|err| (err, 0))?;

    let spin_fn = instance
        .get_typed_func::<(), i32>(&store, "spin_forever")
        .map_err(|_| ("missing exported function 'spin_forever'", 0))?;

    let res = spin_fn.call(&mut store, ());
    let remaining = store.get_fuel().unwrap_or(0);
    let fuel_consumed = TRAP_TEST_FUEL.saturating_sub(remaining);

    match res {
        Ok(_) => Err(("expected infinite loop trap, function returned", fuel_consumed)),
        Err(err) => {
            WASM_TRAPS.fetch_add(1, Ordering::Relaxed);
            WASM_FUEL_CONSUMED.fetch_add(fuel_consumed, Ordering::Relaxed);
            if matches!(err.as_trap_code(), Some(TrapCode::OutOfFuel)) {
                Err(("out_of_fuel", fuel_consumed))
            } else {
                Err(("wasm_trap", fuel_consumed))
            }
        }
    }
}
