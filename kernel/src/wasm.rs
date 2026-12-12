use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;
use wasmi::errors::LimiterError;
use wasmi::{
    Caller, Config, Engine, Error, Extern, FuncType, Instance, Linker, Module, ResourceLimiter,
    Store, TrapCode, Val, ValType,
};

use crate::{initfs, time};

pub const MAX_FUEL: u64 = 100_000;
pub const MAX_WASI_FUEL: u64 = 500_000;
pub const TRAP_TEST_FUEL: u64 = 10_000;
pub const MAX_WASM_MEMORY_BYTES: usize = 2 * 65_536; // 128 KiB (2 Wasm pages)
pub const MAX_WASI_MEMORY_BYTES: usize = 8 * 65_536; // 512 KiB (8 Wasm pages)
const MAX_WASM_TABLE_ELEMENTS: usize = 256;
const MAX_LOG_BYTES: usize = 256;
const MAX_WASM_RANDOM_BYTES: usize = 256;
const MAX_ASSET_PATH_BYTES: usize = 64;
const MAX_ASSET_OUT_BYTES: usize = 4096;
const MAX_QUERY_KEY_BYTES: usize = 64;
const MAX_QUERY_VAL_BYTES: usize = 1024;
const MAX_OUTPUT_BYTES: usize = 8192;
const MAX_WASI_STDOUT_BYTES: usize = 4096;
const MAX_WASI_STDERR_BYTES: usize = 512;
const MAX_WASI_IOVS: usize = 1024;
const WASM_HEADER: &[u8; 8] = b"\x00asm\x01\x00\x00\x00";

const WASI_ESUCCESS: i32 = 0;
const WASI_EBADF: i32 = 8;
const WASI_EFAULT: i32 = 21;
const WASI_EINVAL: i32 = 28;
const WASI_ESPIPE: i32 = 70;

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
    engine: Option<Engine>,
    linker: Option<Linker<WasmStoreState>>,
    wasi_linked: bool,
    functions: Vec<WasmFunctionEntry>,
}

enum WasmRuntimeState {
    Empty,
    Ready(WasmRegistry),
}

struct WasmLimiter {
    max_memory_bytes: usize,
}

struct WasiState {
    fn_name: String,
    query: String,
    stdin: Vec<u8>,
    stdin_pos: usize,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
}

struct WasmStoreState {
    limiter: WasmLimiter,
    query: String,
    wasi: Option<Box<WasiState>>,
}

impl ResourceLimiter for WasmLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        let within_max = maximum.is_none_or(|m| desired <= m);
        Ok(within_max && desired <= self.max_memory_bytes)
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

    let count = entries.len();

    println!(
        "[WASM] Registered {} handler(s) from EMBERFS1 (shared Engine+Linker, lazy-compile, fuel_limit={}, mem_limit={}KiB)",
        count,
        MAX_FUEL,
        MAX_WASM_MEMORY_BYTES / 1024
    );

    *WASM_STATE.lock() = WasmRuntimeState::Ready(WasmRegistry {
        engine: None,
        linker: None,
        wasi_linked: false,
        functions: entries,
    });
    WASM_FUNCTIONS_REGISTERED.store(count, Ordering::Relaxed);
    WASM_LOADED.store(true, Ordering::Relaxed);
    WASM_COMPILED.store(false, Ordering::Relaxed);
    WASM_COMPILE_US.store(0, Ordering::Relaxed);
}

#[inline(never)]
fn mem_bytes_mut<'a>(caller: &'a mut Caller<'_, WasmStoreState>) -> Option<&'a mut [u8]> {
    let Extern::Memory(mem) = caller.get_export("memory")? else {
        return None;
    };
    Some(mem.data_mut(caller))
}

#[inline(never)]
fn mem_slice(mem: &[u8], ptr: i32, len: usize) -> Option<&[u8]> {
    let start = usize::try_from(ptr).ok()?;
    let end = start.checked_add(len)?;
    mem.get(start..end)
}

#[inline(never)]
fn mem_slice_mut(mem: &mut [u8], ptr: i32, len: usize) -> Option<&mut [u8]> {
    let start = usize::try_from(ptr).ok()?;
    let end = start.checked_add(len)?;
    mem.get_mut(start..end)
}

#[inline(never)]
fn mem_read_u32(mem: &[u8], ptr: i32) -> Option<u32> {
    let s = mem_slice(mem, ptr, 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline(never)]
fn mem_write_u32(mem: &mut [u8], ptr: i32, val: u32) -> bool {
    let Some(dst) = mem_slice_mut(mem, ptr, 4) else {
        return false;
    };
    dst.copy_from_slice(&val.to_le_bytes());
    true
}

#[inline(never)]
fn mem_write_u64(mem: &mut [u8], ptr: i32, val: u64) -> bool {
    let Some(dst) = mem_slice_mut(mem, ptr, 8) else {
        return false;
    };
    dst.copy_from_slice(&val.to_le_bytes());
    true
}

#[inline(never)]
fn read_iov(mem: &[u8], base: i32, idx: usize) -> Option<(i32, usize)> {
    let off = usize::try_from(base)
        .ok()
        .and_then(|b| b.checked_add(idx * 8))
        .and_then(|b| i32::try_from(b).ok())?;
    let ptr = mem_read_u32(mem, off).and_then(|p| i32::try_from(p).ok())?;
    let len = mem_read_u32(mem, off.checked_add(4)?)? as usize;
    Some((ptr, len))
}

#[inline(never)]
fn with_wasi_mem(
    caller: &mut Caller<'_, WasmStoreState>,
    f: impl FnOnce(&mut WasiState, &mut [u8]) -> i32,
) -> i32 {
    let Some(mut wasi) = caller.data_mut().wasi.take() else {
        return WASI_EINVAL;
    };
    let rc = match mem_bytes_mut(caller) {
        Some(mem) => f(&mut wasi, mem),
        None => WASI_EFAULT,
    };
    caller.data_mut().wasi = Some(wasi);
    rc
}

fn read_guest_str<'a>(
    caller: &Caller<'_, WasmStoreState>,
    ptr: i32,
    len: i32,
    max_len: usize,
    scratch: &'a mut [u8],
) -> Option<&'a str> {
    let n = usize::try_from(len).ok()?;
    if n == 0 || n > max_len || n > scratch.len() {
        return None;
    }
    let Extern::Memory(mem) = caller.get_export("memory")? else {
        return None;
    };
    let slice = mem_slice(mem.data(caller), ptr, n)?;
    scratch[..n].copy_from_slice(slice);
    core::str::from_utf8(&scratch[..n]).ok()
}

fn write_guest_bytes(
    caller: &mut Caller<'_, WasmStoreState>,
    out_ptr: i32,
    out_cap: i32,
    max_cap: usize,
    src: &[u8],
) -> Option<i32> {
    let cap = usize::try_from(out_cap).ok()?;
    if cap > max_cap {
        return None;
    }
    let n = src.len().min(cap);
    let mem = mem_bytes_mut(caller)?;
    let dst = mem_slice_mut(mem, out_ptr, n)?;
    dst.copy_from_slice(&src[..n]);
    Some(n as i32)
}

fn is_wasm_asset_path(rel_path: &str) -> bool {
    let bytes = rel_path.as_bytes();
    bytes.len() >= 5 && bytes[bytes.len() - 5..].eq_ignore_ascii_case(b".wasm")
}

fn ember_uptime_ms(_caller: Caller<'_, WasmStoreState>) -> u64 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    time::now_ms()
}

fn ember_log(caller: Caller<'_, WasmStoreState>, ptr: i32, len: i32) {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    let Ok(raw_len) = usize::try_from(len) else {
        return;
    };
    let capped_len = raw_len.min(MAX_LOG_BYTES);
    let Some(Extern::Memory(mem)) = caller.get_export("memory") else {
        return;
    };
    let Some(slice) = mem_slice(mem.data(&caller), ptr, capped_len) else {
        return;
    };
    if let Ok(msg) = core::str::from_utf8(slice) {
        println!("[WASM-GUEST] {}", msg);
    }
}

fn ember_random_bytes(mut caller: Caller<'_, WasmStoreState>, ptr: i32, len: i32) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    let Ok(n) = usize::try_from(len) else {
        return -1;
    };
    if n > MAX_WASM_RANDOM_BYTES {
        return -1;
    }
    let mut tmp = [0u8; MAX_WASM_RANDOM_BYTES];
    if crate::rng::fill_bytes(&mut tmp[..n]).is_err() {
        return -1;
    }
    write_guest_bytes(&mut caller, ptr, len, MAX_WASM_RANDOM_BYTES, &tmp[..n]).unwrap_or(-1)
}

fn ember_read_asset(
    mut caller: Caller<'_, WasmStoreState>,
    path_ptr: i32,
    path_len: i32,
    out_ptr: i32,
    out_cap: i32,
) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    if usize::try_from(out_ptr).is_err()
        || usize::try_from(out_cap).is_err()
        || out_cap as usize > MAX_ASSET_OUT_BYTES
    {
        return -1;
    }
    let mut path_buf = [0u8; MAX_ASSET_PATH_BYTES];
    let Some(path) =
        read_guest_str(&caller, path_ptr, path_len, MAX_ASSET_PATH_BYTES, &mut path_buf)
    else {
        return -1;
    };
    let rel = path.trim_start_matches('/');
    if rel.is_empty() {
        return -1;
    }
    if is_wasm_asset_path(rel) {
        return -2;
    }
    let Some(asset) = initfs::get(rel) else {
        return -1;
    };
    write_guest_bytes(&mut caller, out_ptr, out_cap, MAX_ASSET_OUT_BYTES, asset).unwrap_or(-1)
}

fn ember_query_param(
    mut caller: Caller<'_, WasmStoreState>,
    key_ptr: i32,
    key_len: i32,
    out_ptr: i32,
    out_cap: i32,
) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    let Ok(cap) = usize::try_from(out_cap) else {
        return -1;
    };
    if usize::try_from(out_ptr).is_err() || cap > MAX_QUERY_VAL_BYTES {
        return -1;
    }
    let mut key_buf = [0u8; MAX_QUERY_KEY_BYTES];
    let Some(key) = read_guest_str(&caller, key_ptr, key_len, MAX_QUERY_KEY_BYTES, &mut key_buf)
    else {
        return -1;
    };
    let mut val_buf = [0u8; MAX_QUERY_VAL_BYTES];
    let copy_len = {
        let Some(val) = caller.data().query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == key).then_some(v)
        }) else {
            return -1;
        };
        let n = val.len().min(cap);
        val_buf[..n].copy_from_slice(&val.as_bytes()[..n]);
        n
    };
    write_guest_bytes(
        &mut caller,
        out_ptr,
        out_cap,
        MAX_QUERY_VAL_BYTES,
        &val_buf[..copy_len],
    )
    .unwrap_or(-1)
}

fn wasi_fd_write(
    mut caller: Caller<'_, WasmStoreState>,
    fd: i32,
    iovs_ptr: i32,
    iovs_len: i32,
    nwritten_ptr: i32,
) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    if fd != 1 && fd != 2 {
        return WASI_EBADF;
    }
    let Ok(iov_count) = usize::try_from(iovs_len) else {
        return WASI_EINVAL;
    };
    if iov_count > MAX_WASI_IOVS {
        return WASI_EINVAL;
    }
    with_wasi_mem(&mut caller, |wasi, mem| {
        let (out_buf, cap) = if fd == 1 {
            (&mut wasi.stdout, MAX_WASI_STDOUT_BYTES)
        } else {
            (&mut wasi.stderr, MAX_WASI_STDERR_BYTES)
        };
        let mut total = 0usize;
        for idx in 0..iov_count {
            let Some((ptr, len)) = read_iov(mem, iovs_ptr, idx) else {
                return WASI_EFAULT;
            };
            let Some(slice) = mem_slice(mem, ptr, len) else {
                return WASI_EFAULT;
            };
            let take = slice.len().min(cap.saturating_sub(out_buf.len()));
            out_buf.extend_from_slice(&slice[..take]);
            total = total.saturating_add(slice.len());
        }
        if mem_write_u32(mem, nwritten_ptr, total.min(u32::MAX as usize) as u32) {
            WASI_ESUCCESS
        } else {
            WASI_EFAULT
        }
    })
}

fn wasi_fd_read(
    mut caller: Caller<'_, WasmStoreState>,
    fd: i32,
    iovs_ptr: i32,
    iovs_len: i32,
    nread_ptr: i32,
) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    if fd != 0 {
        return WASI_EBADF;
    }
    let Ok(iov_count) = usize::try_from(iovs_len) else {
        return WASI_EINVAL;
    };
    if iov_count > MAX_WASI_IOVS {
        return WASI_EINVAL;
    }
    with_wasi_mem(&mut caller, |wasi, mem| {
        let mut total = 0usize;
        for idx in 0..iov_count {
            let Some((ptr, len)) = read_iov(mem, iovs_ptr, idx) else {
                return WASI_EFAULT;
            };
            let Some(dst) = mem_slice_mut(mem, ptr, len) else {
                return WASI_EFAULT;
            };
            let avail = wasi.stdin.len().saturating_sub(wasi.stdin_pos);
            let take = avail.min(dst.len());
            if take > 0 {
                dst[..take].copy_from_slice(&wasi.stdin[wasi.stdin_pos..wasi.stdin_pos + take]);
                wasi.stdin_pos += take;
                total += take;
            }
            if take < dst.len() {
                break;
            }
        }
        if mem_write_u32(mem, nread_ptr, total.min(u32::MAX as usize) as u32) {
            WASI_ESUCCESS
        } else {
            WASI_EFAULT
        }
    })
}

fn wasi_fd_fdstat_get(mut caller: Caller<'_, WasmStoreState>, fd: i32, buf_ptr: i32) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    if !(0..=2).contains(&fd) {
        return WASI_EBADF;
    }
    let Some(mem) = mem_bytes_mut(&mut caller) else {
        return WASI_EFAULT;
    };
    let Some(dst) = mem_slice_mut(mem, buf_ptr, 24) else {
        return WASI_EFAULT;
    };
    dst.fill(0);
    dst[0] = 2; // character device
    let rights: u64 = if fd == 0 { 1 << 1 } else { 1 << 6 };
    dst[8..16].copy_from_slice(&rights.to_le_bytes());
    WASI_ESUCCESS
}

fn wasi_ebadf2(_caller: Caller<'_, WasmStoreState>, _fd: i32, _buf_ptr: i32) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    WASI_EBADF
}

fn wasi_args_sizes_get(
    mut caller: Caller<'_, WasmStoreState>,
    argc_ptr: i32,
    argv_buf_size_ptr: i32,
) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    with_wasi_mem(&mut caller, |wasi, mem| {
        let mut argc = 0u32;
        let mut buf_size = 0usize;
        for s in [&wasi.fn_name, &wasi.query] {
            if !s.is_empty() {
                argc += 1;
                buf_size += s.len() + 1;
            }
        }
        if mem_write_u32(mem, argc_ptr, argc)
            && mem_write_u32(mem, argv_buf_size_ptr, buf_size as u32)
        {
            WASI_ESUCCESS
        } else {
            WASI_EFAULT
        }
    })
}

fn wasi_args_get(
    mut caller: Caller<'_, WasmStoreState>,
    argv_ptr: i32,
    argv_buf_ptr: i32,
) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    with_wasi_mem(&mut caller, |wasi, mem| {
        let Ok(mut str_off) = usize::try_from(argv_buf_ptr) else {
            return WASI_EFAULT;
        };
        let mut idx = 0usize;
        for arg in [&wasi.fn_name, &wasi.query] {
            if arg.is_empty() {
                continue;
            }
            let Some(argv_slot) = usize::try_from(argv_ptr)
                .ok()
                .and_then(|b| b.checked_add(idx * 4))
                .and_then(|b| i32::try_from(b).ok())
            else {
                return WASI_EFAULT;
            };
            if !mem_write_u32(mem, argv_slot, str_off as u32) {
                return WASI_EFAULT;
            }
            let Ok(str_i32) = i32::try_from(str_off) else {
                return WASI_EFAULT;
            };
            let Some(dst) = mem_slice_mut(mem, str_i32, arg.len() + 1) else {
                return WASI_EFAULT;
            };
            dst[..arg.len()].copy_from_slice(arg.as_bytes());
            dst[arg.len()] = 0;
            str_off = str_off.saturating_add(arg.len() + 1);
            idx += 1;
        }
        WASI_ESUCCESS
    })
}

fn wasi_environ_sizes_get(
    mut caller: Caller<'_, WasmStoreState>,
    count_ptr: i32,
    buf_size_ptr: i32,
) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    let Some(mem) = mem_bytes_mut(&mut caller) else {
        return WASI_EFAULT;
    };
    if !mem_write_u32(mem, count_ptr, 0) || !mem_write_u32(mem, buf_size_ptr, 0) {
        return WASI_EFAULT;
    }
    WASI_ESUCCESS
}

fn wasi_ok2(_caller: Caller<'_, WasmStoreState>, _a: i32, _b: i32) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    WASI_ESUCCESS
}

fn wasi_random_get(mut caller: Caller<'_, WasmStoreState>, buf_ptr: i32, buf_len: i32) -> i32 {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    let Ok(len) = usize::try_from(buf_len) else {
        return WASI_EINVAL;
    };
    if len > MAX_WASI_MEMORY_BYTES {
        return WASI_EINVAL;
    }
    let Some(mem) = mem_bytes_mut(&mut caller) else {
        return WASI_EFAULT;
    };
    let Some(dst) = mem_slice_mut(mem, buf_ptr, len) else {
        return WASI_EFAULT;
    };
    if crate::rng::fill_bytes(dst).is_err() {
        return WASI_EINVAL;
    }
    WASI_ESUCCESS
}

fn dyn_wasi_ok(
    _caller: Caller<'_, WasmStoreState>,
    _params: &[Val],
    results: &mut [Val],
) -> Result<(), Error> {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    results[0] = Val::I32(WASI_ESUCCESS);
    Ok(())
}

fn dyn_wasi_ebadf(
    _caller: Caller<'_, WasmStoreState>,
    _params: &[Val],
    results: &mut [Val],
) -> Result<(), Error> {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    results[0] = Val::I32(WASI_EBADF);
    Ok(())
}

fn dyn_wasi_espipe(
    _caller: Caller<'_, WasmStoreState>,
    _params: &[Val],
    results: &mut [Val],
) -> Result<(), Error> {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    results[0] = Val::I32(WASI_ESPIPE);
    Ok(())
}

fn dyn_wasi_clock_time_get(
    mut caller: Caller<'_, WasmStoreState>,
    params: &[Val],
    results: &mut [Val],
) -> Result<(), Error> {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    let Some(time_ptr) = params.get(2).and_then(Val::i32) else {
        results[0] = Val::I32(WASI_EINVAL);
        return Ok(());
    };
    let ns = time::now_us().saturating_mul(1000);
    let ok = mem_bytes_mut(&mut caller).is_some_and(|mem| mem_write_u64(mem, time_ptr, ns));
    results[0] = Val::I32(if ok { WASI_ESUCCESS } else { WASI_EFAULT });
    Ok(())
}

fn dyn_wasi_proc_exit(
    mut caller: Caller<'_, WasmStoreState>,
    params: &[Val],
    _results: &mut [Val],
) -> Result<(), Error> {
    WASM_HOST_CALLS.fetch_add(1, Ordering::Relaxed);
    let code = params.first().and_then(Val::i32).unwrap_or(1);
    if let Some(wasi) = caller.data_mut().wasi.as_mut() {
        wasi.exit_code = Some(code);
    }
    Err(Error::from(TrapCode::UnreachableCodeReached))
}

fn build_host_linker(engine: &Engine) -> Linker<WasmStoreState> {
    let mut linker = Linker::<WasmStoreState>::new(engine);

    let _ = linker.func_wrap(
        "ember",
        "ember_uptime_ms",
        ember_uptime_ms as fn(Caller<'_, WasmStoreState>) -> u64,
    );
    let _ = linker.func_wrap(
        "ember",
        "ember_log",
        ember_log as fn(Caller<'_, WasmStoreState>, i32, i32),
    );
    let _ = linker.func_wrap(
        "ember",
        "ember_random_bytes",
        ember_random_bytes as fn(Caller<'_, WasmStoreState>, i32, i32) -> i32,
    );

    let ember_i32x4: [(&str, fn(Caller<'_, WasmStoreState>, i32, i32, i32, i32) -> i32); 2] = [
        ("ember_read_asset", ember_read_asset),
        ("ember_query_param", ember_query_param),
    ];
    for (name, func) in ember_i32x4 {
        let _ = linker.func_wrap("ember", name, func);
    }

    linker
}

#[inline(never)]
fn register_wasi_imports(linker: &mut Linker<WasmStoreState>) {
    let wasi_i32x4: [(&str, fn(Caller<'_, WasmStoreState>, i32, i32, i32, i32) -> i32); 2] =
        [("fd_write", wasi_fd_write), ("fd_read", wasi_fd_read)];
    for (name, func) in wasi_i32x4 {
        let _ = linker.func_wrap("wasi_snapshot_preview1", name, func);
    }

    let wasi_i32x2: [(&str, fn(Caller<'_, WasmStoreState>, i32, i32) -> i32); 7] = [
        ("fd_fdstat_get", wasi_fd_fdstat_get),
        ("fd_prestat_get", wasi_ebadf2),
        ("args_sizes_get", wasi_args_sizes_get),
        ("args_get", wasi_args_get),
        ("environ_sizes_get", wasi_environ_sizes_get),
        ("environ_get", wasi_ok2),
        ("random_get", wasi_random_get),
    ];
    for (name, func) in wasi_i32x2 {
        let _ = linker.func_wrap("wasi_snapshot_preview1", name, func);
    }

    type DynWasiFn = fn(Caller<'_, WasmStoreState>, &[Val], &mut [Val]) -> Result<(), Error>;
    const I32_1: &[ValType] = &[ValType::I32];
    const I32_3: &[ValType] = &[ValType::I32, ValType::I32, ValType::I32];
    const SEEK_P: &[ValType] = &[ValType::I32, ValType::I64, ValType::I32, ValType::I32];
    const CLK_P: &[ValType] = &[ValType::I32, ValType::I64, ValType::I32];

    let dyn_fns: [(&str, &[ValType], &[ValType], DynWasiFn); 6] = [
        ("fd_prestat_dir_name", I32_3, I32_1, dyn_wasi_ebadf),
        ("fd_close", I32_1, I32_1, dyn_wasi_ok),
        ("fd_seek", SEEK_P, I32_1, dyn_wasi_espipe),
        ("clock_time_get", CLK_P, I32_1, dyn_wasi_clock_time_get),
        ("proc_exit", I32_1, &[], dyn_wasi_proc_exit),
        ("sched_yield", &[], I32_1, dyn_wasi_ok),
    ];
    for (name, params, results, func) in dyn_fns {
        let ty = FuncType::new(params.iter().copied(), results.iter().copied());
        let _ = linker.func_new("wasi_snapshot_preview1", name, ty, func);
    }
}

fn acquire_function(name: &str) -> Result<(Engine, Module, Linker<WasmStoreState>, usize), WasmError> {
    let mut guard = WASM_STATE.lock();
    let WasmRuntimeState::Ready(registry) = &mut *guard else {
        return Err(WasmError::Exec("WASM runtime not initialized"));
    };

    let Some(idx) = registry.functions.iter().position(|f| f.name == name) else {
        return Err(WasmError::NotFound);
    };

    if registry.engine.is_none() {
        let mut cfg = Config::default();
        cfg.consume_fuel(true);
        let engine = Engine::new(&cfg);
        registry.linker = Some(build_host_linker(&engine));
        registry.engine = Some(engine);
    }

    let engine = registry.engine.as_ref().unwrap().clone();
    let module = if let Some(cached) = &registry.functions[idx].module {
        cached.clone()
    } else {
        let t0 = time::now_us();
        let entry = &mut registry.functions[idx];
        let compiled = Module::new(&engine, entry.bytes)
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

    let linker = registry.linker.as_mut().unwrap();
    if !registry.wasi_linked
        && module
            .imports()
            .any(|imp| imp.module() == "wasi_snapshot_preview1")
    {
        register_wasi_imports(linker);
        registry.wasi_linked = true;
    }

    Ok((engine, module, linker.clone(), idx))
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

#[inline(never)]
fn instantiate_with_fuel(
    name: &str,
    fuel_override: Option<u64>,
    query: &str,
    stdin_bytes: &[u8],
) -> Result<(Store<WasmStoreState>, Instance, usize, u64), WasmError> {
    let (engine, module, linker, idx) = acquire_function(name)?;
    let is_wasi = module.get_export("_start").is_some();
    let fuel_budget = fuel_override.unwrap_or(if is_wasi { MAX_WASI_FUEL } else { MAX_FUEL });
    let max_memory_bytes = if is_wasi {
        MAX_WASI_MEMORY_BYTES
    } else {
        MAX_WASM_MEMORY_BYTES
    };
    let wasi = is_wasi.then(|| {
        Box::new(WasiState {
            fn_name: String::from(name),
            query: String::from(query),
            stdin: stdin_bytes.to_vec(),
            stdin_pos: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_code: None,
        })
    });

    let state = WasmStoreState {
        limiter: WasmLimiter { max_memory_bytes },
        query: String::from(query),
        wasi,
    };
    let mut store = Store::new(&engine, state);
    store.limiter(|s| &mut s.limiter);
    store
        .set_fuel(fuel_budget)
        .map_err(|_| WasmError::Exec("failed to set WASM fuel"))?;

    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .map_err(|_| WasmError::Exec("failed to instantiate WASM module"))?;
    Ok((store, instance, idx, fuel_budget))
}

#[inline(never)]
fn finish_wasi_start(
    store: &mut Store<WasmStoreState>,
    call_res: Result<(), Error>,
    idx: usize,
    fuel_budget: u64,
) -> Result<(String, u64), WasmError> {
    let fuel_consumed = fuel_budget.saturating_sub(store.get_fuel().unwrap_or(0));
    let mut wasi = store
        .data_mut()
        .wasi
        .take()
        .ok_or(WasmError::Exec("missing WASI state"))?;

    match call_res {
        Ok(()) => {
            if wasi.exit_code.unwrap_or(0) != 0 {
                record_function_usage(idx, fuel_consumed, true);
                return Err(WasmError::Exec("WASI non-zero exit"));
            }
        }
        Err(err) => {
            if wasi.exit_code != Some(0) {
                record_function_usage(idx, fuel_consumed, true);
                if matches!(err.as_trap_code(), Some(TrapCode::OutOfFuel)) {
                    return Err(WasmError::Exec("WASI out of fuel"));
                }
                return Err(WasmError::Exec("WASI trap or non-zero exit"));
            }
        }
    }

    if !wasi.stderr.is_empty() {
        if let Ok(msg) = core::str::from_utf8(&wasi.stderr) {
            println!("[WASM-STDERR] {}", msg.trim_end());
        }
    }

    let stdout = core::mem::take(&mut wasi.stdout);
    let body = String::from_utf8(stdout)
        .map_err(|_| WasmError::Exec("WASI stdout is not valid UTF-8"))?;
    record_function_usage(idx, fuel_consumed, false);
    Ok((body, fuel_consumed))
}

fn read_guest_output(
    store: &mut Store<WasmStoreState>,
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
    let slice = mem_slice(
        mem_data,
        i32::try_from(out_offset).map_err(|_| "WASM output range overflow")?,
        out_len,
    )
    .ok_or("WASM response slice out of bounds")?;

    let msg = core::str::from_utf8(slice).map_err(|_| "WASM response payload is not valid UTF-8")?;
    Ok(String::from(msg))
}

/// Runs a registered WASI `_start` or Ember native (`add`/`handle_request`) WASM function.
pub fn run_named_get(
    name: &str,
    req_id: u32,
    a: i32,
    b: i32,
    query: &str,
) -> Result<WasmExecResult, WasmError> {
    let (mut store, instance, idx, fuel_budget) =
        instantiate_with_fuel(name, None, query, query.as_bytes())?;

    if let Ok(start_fn) = instance.get_typed_func::<(), ()>(&store, "_start") {
        let res = start_fn.call(&mut store, ());
        let (body, fuel_consumed) = finish_wasi_start(&mut store, res, idx, fuel_budget)?;
        return Ok(WasmExecResult {
            body,
            fuel_consumed,
            computed: 0,
        });
    }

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
    let fuel_consumed = fuel_budget.saturating_sub(store.get_fuel().unwrap_or(0));

    record_function_usage(idx, fuel_consumed, false);

    Ok(WasmExecResult {
        body,
        fuel_consumed,
        computed,
    })
}

/// Runs a registered WASI `_start` (with `stdin`) or Ember native `handle_post(req_id, len)` function.
pub fn run_named_post(
    name: &str,
    req_id: u32,
    query: &str,
    body: &[u8],
) -> Result<WasmPostResult, WasmError> {
    let (mut store, instance, idx, fuel_budget) =
        instantiate_with_fuel(name, None, query, body)?;

    if let Ok(start_fn) = instance.get_typed_func::<(), ()>(&store, "_start") {
        let res = start_fn.call(&mut store, ());
        let (json_body, fuel_consumed) = finish_wasi_start(&mut store, res, idx, fuel_budget)?;
        return Ok(WasmPostResult {
            json_body,
            fuel_consumed,
        });
    }

    let in_ptr_fn = instance
        .get_typed_func::<(), i32>(&store, "input_ptr")
        .map_err(|_| WasmError::Exec("missing exported function 'input_ptr'"))?;
    let in_cap_fn = instance
        .get_typed_func::<(), i32>(&store, "input_cap")
        .map_err(|_| WasmError::Exec("missing exported function 'input_cap'"))?;
    let in_offset = in_ptr_fn
        .call(&mut store, ())
        .map_err(|_| WasmError::Exec("WASM trap during 'input_ptr'"))?;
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
        let dst = mem_slice_mut(mem_data, in_offset, body.len())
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
    let fuel_consumed = fuel_budget.saturating_sub(store.get_fuel().unwrap_or(0));

    record_function_usage(idx, fuel_consumed, false);

    Ok(WasmPostResult {
        json_body,
        fuel_consumed,
    })
}

/// Runs `spin_forever()` under a tight fuel budget (`TRAP_TEST_FUEL`) and catches `OutOfFuel`.
pub fn run_fuel_trap_test() -> Result<(), (&'static str, u64)> {
    let (mut store, instance, idx, fuel_budget) =
        instantiate_with_fuel("handler", Some(TRAP_TEST_FUEL), "", &[])
            .map_err(|err| (err.as_str(), 0))?;

    let spin_fn = instance
        .get_typed_func::<(), i32>(&store, "spin_forever")
        .map_err(|_| ("missing exported function 'spin_forever'", 0))?;

    let res = spin_fn.call(&mut store, ());
    let fuel_consumed = fuel_budget.saturating_sub(store.get_fuel().unwrap_or(0));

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
