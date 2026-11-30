#![no_std]

use core::panic::PanicInfo;

const INPUT_CAP: usize = 4096;
const OUTPUT_CAP: usize = 8192;

static mut INPUT_BUF: [u8; INPUT_CAP] = [0; INPUT_CAP];
static mut OUTPUT_BUF: [u8; OUTPUT_CAP] = [0; OUTPUT_CAP];

#[link(wasm_import_module = "ember")]
extern "C" {
    fn ember_uptime_ms() -> u64;
    fn ember_log(ptr: *const u8, len: u32);
    fn ember_random_bytes(ptr: *mut u8, len: u32) -> i32;
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

fn host_log(msg: &str) {
    unsafe {
        ember_log(msg.as_ptr(), msg.len() as u32);
    }
}

struct BufWriter {
    ptr: *mut u8,
    cap: usize,
    pos: usize,
}

impl BufWriter {
    unsafe fn new(ptr: *mut u8, cap: usize) -> Self {
        Self { ptr, cap, pos: 0 }
    }

    fn push_byte(&mut self, b: u8) {
        if self.pos < self.cap {
            unsafe { *self.ptr.add(self.pos) = b };
            self.pos += 1;
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push_byte(b);
        }
    }

    fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    fn push_u64(&mut self, mut n: u64) {
        let mut digits = [0u8; 20];
        let mut idx = digits.len();
        if n == 0 {
            self.push_byte(b'0');
            return;
        }
        while n > 0 {
            idx -= 1;
            digits[idx] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        self.push_bytes(&digits[idx..]);
    }

    fn push_i32(&mut self, n: i32) {
        if n < 0 {
            self.push_byte(b'-');
            self.push_u64(n.wrapping_neg() as u32 as u64);
        } else {
            self.push_u64(n as u64);
        }
    }

    fn push_hex(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push_byte(HEX_LOWER[(b >> 4) as usize]);
            self.push_byte(HEX_LOWER[(b & 0xf) as usize]);
        }
    }

    fn push_json_escaped_upper(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let up = if b.is_ascii_lowercase() { b - 32 } else { b };
            match up {
                b'"' => self.push_str("\\\""),
                b'\\' => self.push_str("\\\\"),
                b'\n' => self.push_str("\\n"),
                b'\r' => self.push_str("\\r"),
                b'\t' => self.push_str("\\t"),
                0x00..=0x1f => {
                    self.push_str("\\u00");
                    self.push_byte(HEX_LOWER[(up >> 4) as usize]);
                    self.push_byte(HEX_LOWER[(up & 0xf) as usize]);
                }
                _ => self.push_byte(up),
            }
        }
    }

    fn len(&self) -> usize {
        self.pos
    }
}

#[no_mangle]
pub extern "C" fn input_ptr() -> i32 {
    core::ptr::addr_of!(INPUT_BUF) as usize as i32
}

#[no_mangle]
pub extern "C" fn input_cap() -> i32 {
    INPUT_CAP as i32
}

#[no_mangle]
pub extern "C" fn output_ptr() -> i32 {
    core::ptr::addr_of!(OUTPUT_BUF) as usize as i32
}

#[no_mangle]
pub extern "C" fn add(a: i32, b: i32) -> i32 {
    a.wrapping_add(b)
}

#[no_mangle]
pub extern "C" fn spin_forever() -> i32 {
    let mut counter: u32 = 0;
    loop {
        let next = core::hint::black_box(counter.wrapping_add(1));
        unsafe { core::ptr::write_volatile(&mut counter, next) };
    }
}

#[no_mangle]
pub extern "C" fn handle_request(_req_id: i32) -> i32 {
    let uptime = unsafe { ember_uptime_ms() };
    host_log("hello-wasm handling GET /wasm");

    let mut w = unsafe { BufWriter::new(core::ptr::addr_of_mut!(OUTPUT_BUF).cast(), OUTPUT_CAP) };
    w.push_str("Hello from Rust-WASM guest on Ember (uptime=");
    w.push_u64(uptime);
    w.push_str("ms)!");
    w.len() as i32
}

#[no_mangle]
pub extern "C" fn handle_post(req_id: i32, input_len: i32) -> i32 {
    let len = if input_len <= 0 {
        0usize
    } else {
        (input_len as usize).min(INPUT_CAP)
    };
    let uptime = unsafe { ember_uptime_ms() };
    let mut nonce_bytes = [0u8; 8];
    let rc = unsafe { ember_random_bytes(nonce_bytes.as_mut_ptr(), nonce_bytes.len() as u32) };
    if rc != nonce_bytes.len() as i32 {
        nonce_bytes.fill(0);
    }
    host_log("hello-wasm handling POST /wasm");

    let input_slice = unsafe { &core::ptr::addr_of!(INPUT_BUF).as_ref().unwrap()[..len] };
    let mut w = unsafe { BufWriter::new(core::ptr::addr_of_mut!(OUTPUT_BUF).cast(), OUTPUT_CAP) };
    w.push_str("{\"guest\":\"hello-wasm\",\"req_id\":");
    w.push_i32(req_id);
    w.push_str(",\"uptime_ms\":");
    w.push_u64(uptime);
    w.push_str(",\"nonce\":\"");
    w.push_hex(&nonce_bytes);
    w.push_str("\",\"input_bytes\":");
    w.push_u64(len as u64);
    w.push_str(",\"echo_upper\":\"");
    w.push_json_escaped_upper(input_slice);
    w.push_str("\"}");
    w.len() as i32
}
