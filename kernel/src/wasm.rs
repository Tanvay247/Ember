use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

#[derive(Clone)]
struct CompiledWasm {
    engine: Engine,
    module: Module,
    linker: Linker<WasmLimiter>,
}

enum WasmRuntimeState {
    Empty,
    Uncompiled(&'static [u8]),
    Compiled(CompiledWasm),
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

/// Live telemetry counters for embedded `wasmi` execution.
pub struct WasmStats {
    pub loaded: bool,
    pub compiled: bool,
    pub compile_us: u64,
    pub invocations: u64,
    pub traps: u64,
    pub total_fuel_consumed: u64,
    pub host_calls: u64,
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
    }
}

/// Validates `/handler.wasm`'s 8-byte header from `initfs` in microseconds at boot and
/// defers `wasmi::Module` compilation until the first WASM request arrives.
pub fn init_from_initfs() {
    let wasm_bytes = initfs::get("handler.wasm").expect("handler.wasm missing from initfs");
    assert!(
        wasm_bytes.len() >= WASM_HEADER.len() && &wasm_bytes[..8] == WASM_HEADER,
        "invalid WASM header in /handler.wasm"
    );

    *WASM_STATE.lock() = WasmRuntimeState::Uncompiled(wasm_bytes);
    WASM_LOADED.store(true, Ordering::Relaxed);
    WASM_COMPILED.store(false, Ordering::Relaxed);
    WASM_COMPILE_US.store(0, Ordering::Relaxed);

    println!(
        "[WASM] Registered /handler.wasm ({} bytes, lazy-compile, fuel_limit={}, mem_limit={}KiB)",
        wasm_bytes.len(),
        MAX_FUEL,
        MAX_WASM_MEMORY_BYTES / 1024
    );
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

fn get_or_compile_runtime() -> Result<CompiledWasm, &'static str> {
    let mut guard = WASM_STATE.lock();
    match &*guard {
        WasmRuntimeState::Compiled(compiled) => Ok(compiled.clone()),
        WasmRuntimeState::Empty => Err("WASM runtime not initialized"),
        WasmRuntimeState::Uncompiled(wasm_bytes) => {
            let t0 = time::now_us();
            let mut config = Config::default();
            config.consume_fuel(true);
            let engine = Engine::new(&config);
            let module =
                Module::new(&engine, *wasm_bytes).map_err(|_| "failed to compile /handler.wasm")?;
            let linker = build_host_linker(&engine);
            let compiled = CompiledWasm {
                engine,
                module,
                linker,
            };
            let elapsed_us = time::now_us().saturating_sub(t0);
            WASM_COMPILE_US.store(elapsed_us, Ordering::Relaxed);
            WASM_COMPILED.store(true, Ordering::Relaxed);
            *guard = WasmRuntimeState::Compiled(compiled.clone());
            println!(
                "[WASM] Compiled /handler.wasm in {}.{:03}ms (cached for reuse)",
                elapsed_us / 1000,
                elapsed_us % 1000
            );
            Ok(compiled)
        }
    }
}

fn instantiate_with_fuel(
    fuel_budget: u64,
) -> Result<(Store<WasmLimiter>, Instance), &'static str> {
    let compiled = get_or_compile_runtime()?;

    let mut store = Store::new(&compiled.engine, WasmLimiter);
    store.limiter(|limiter| limiter);
    store
        .set_fuel(fuel_budget)
        .map_err(|_| "failed to set WASM fuel")?;

    let instance = compiled
        .linker
        .instantiate_and_start(&mut store, &compiled.module)
        .map_err(|_| "failed to instantiate WASM module")?;
    Ok((store, instance))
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

    let body = read_guest_output(&mut store, &instance, out_len_raw)?;
    let fuel_consumed = MAX_FUEL.saturating_sub(store.get_fuel().unwrap_or(0));

    WASM_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
    WASM_FUEL_CONSUMED.fetch_add(fuel_consumed, Ordering::Relaxed);

    Ok(WasmExecResult {
        body,
        fuel_consumed,
        computed,
    })
}

/// Copies `body` into the guest's `input_ptr()` buffer and invokes `handle_post(req_id, len)`.
pub fn run_post_handler(req_id: u32, body: &[u8]) -> Result<WasmPostResult, &'static str> {
    let (mut store, instance) = instantiate_with_fuel(MAX_FUEL)?;

    let in_ptr_fn = instance
        .get_typed_func::<(), i32>(&store, "input_ptr")
        .map_err(|_| "missing exported function 'input_ptr'")?;
    let in_cap_fn = instance
        .get_typed_func::<(), i32>(&store, "input_cap")
        .map_err(|_| "missing exported function 'input_cap'")?;
    let in_offset = usize::try_from(
        in_ptr_fn
            .call(&mut store, ())
            .map_err(|_| "WASM trap during 'input_ptr'")?,
    )
    .map_err(|_| "negative WASM input_ptr")?;
    let in_cap = usize::try_from(
        in_cap_fn
            .call(&mut store, ())
            .map_err(|_| "WASM trap during 'input_cap'")?,
    )
    .map_err(|_| "negative WASM input_cap")?;

    if body.len() > in_cap {
        return Err("request body exceeds WASM guest input_cap");
    }

    let memory = instance
        .get_memory(&store, "memory")
        .ok_or("missing exported memory 'memory'")?;
    {
        let mem_data = memory.data_mut(&mut store);
        let end = in_offset
            .checked_add(body.len())
            .ok_or("WASM input range overflow")?;
        let dst = mem_data
            .get_mut(in_offset..end)
            .ok_or("WASM input buffer out of bounds")?;
        dst.copy_from_slice(body);
    }

    let post_fn = instance
        .get_typed_func::<(i32, i32), i32>(&store, "handle_post")
        .map_err(|_| "missing exported function 'handle_post'")?;
    let out_len_raw = post_fn
        .call(&mut store, (req_id as i32, body.len() as i32))
        .map_err(|_| "WASM trap during 'handle_post'")?;

    let json_body = read_guest_output(&mut store, &instance, out_len_raw)?;
    let fuel_consumed = MAX_FUEL.saturating_sub(store.get_fuel().unwrap_or(0));

    WASM_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
    WASM_FUEL_CONSUMED.fetch_add(fuel_consumed, Ordering::Relaxed);

    Ok(WasmPostResult {
        json_body,
        fuel_consumed,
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
    let fuel_consumed = TRAP_TEST_FUEL.saturating_sub(store.get_fuel().unwrap_or(0));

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
