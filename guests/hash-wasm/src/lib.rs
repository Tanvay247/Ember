#![no_std]

use core::panic::PanicInfo;

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;
const BUF_CAP: usize = 4096;

static mut IN_BUF: [u8; BUF_CAP] = [0; BUF_CAP];
static mut OUT_BUF: [u8; BUF_CAP] = [0; BUF_CAP];
static mut LOG_BUF: [u8; 256] = [0; 256];
static mut LAST_A: i32 = 0;
static mut LAST_B: i32 = 0;

#[link(wasm_import_module = "ember")]
extern "C" {
    fn ember_uptime_ms() -> u64;
    fn ember_log(ptr: u32, len: u32);
    fn ember_random_bytes(ptr: u32, len: u32) -> i32;
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {}
}

struct BufWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> BufWriter<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn push_bytes(&mut self, src: &[u8]) {
        let avail = self.buf.len().saturating_sub(self.pos);
        let n = avail.min(src.len());
        self.buf[self.pos..self.pos + n].copy_from_slice(&src[..n]);
        self.pos += n;
    }

    fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    fn push_u64(&mut self, mut n: u64) {
        let mut tmp = [0u8; 20];
        let mut idx = tmp.len();
        if n == 0 {
            self.push_bytes(b"0");
            return;
        }
        while n > 0 {
            idx -= 1;
            tmp[idx] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        self.push_bytes(&tmp[idx..]);
    }

    fn push_i32(&mut self, n: i32) {
        if n < 0 {
            self.push_bytes(b"-");
            self.push_u64(n.wrapping_neg() as u32 as u64);
        } else {
            self.push_u64(n as u64);
        }
    }

    fn push_hex_bytes(&mut self, bytes: &[u8]) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for &b in bytes {
            self.push_bytes(&[HEX[(b >> 4) as usize], HEX[(b & 0x0f) as usize]]);
        }
    }

    fn push_hex_u64(&mut self, val: u64) {
        self.push_hex_bytes(&val.to_be_bytes());
    }

    fn len(&self) -> usize {
        self.pos
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn count_words(bytes: &[u8]) -> usize {
    let mut words = 0usize;
    let mut in_word = false;
    for &b in bytes {
        if b.is_ascii_whitespace() {
            in_word = false;
        } else if !in_word {
            in_word = true;
            words += 1;
        }
    }
    words
}

fn log_event(tag: &str, req_id: u32, detail_len: usize, hash: u64) {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(LOG_BUF) };
    let mut w = BufWriter::new(buf);
    w.push_str("[hash-wasm] ");
    w.push_str(tag);
    w.push_str(" req=");
    w.push_u64(req_id as u64);
    w.push_str(" len=");
    w.push_u64(detail_len as u64);
    w.push_str(" fnv1a=");
    w.push_hex_u64(hash);
    let len = w.len() as u32;
    unsafe {
        ember_log(core::ptr::addr_of!(LOG_BUF) as u32, len);
    }
}

fn append_token_and_uptime(w: &mut BufWriter<'_>, token: &[u8; 8], rng_rc: i32, uptime: u64) {
    w.push_str("\",\"token\":\"");
    if rng_rc == token.len() as i32 {
        w.push_hex_bytes(token);
    } else {
        w.push_str("0000000000000000");
    }
    w.push_str("\",\"uptime_ms\":");
    w.push_u64(uptime);
    w.push_str("}");
}

#[no_mangle]
pub extern "C" fn input_ptr() -> i32 {
    core::ptr::addr_of!(IN_BUF) as i32
}

#[no_mangle]
pub extern "C" fn input_cap() -> i32 {
    BUF_CAP as i32
}

#[no_mangle]
pub extern "C" fn output_ptr() -> i32 {
    core::ptr::addr_of!(OUT_BUF) as i32
}

#[no_mangle]
pub extern "C" fn add(a: i32, b: i32) -> i32 {
    unsafe {
        LAST_A = a;
        LAST_B = b;
    }
    a.wrapping_add(b)
}

#[no_mangle]
pub extern "C" fn handle_request(req_id: i32) -> i32 {
    let a = unsafe { LAST_A };
    let b = unsafe { LAST_B };
    let uptime = unsafe { ember_uptime_ms() };
    let mut token = [0u8; 8];
    let rng_rc = unsafe { ember_random_bytes(token.as_mut_ptr() as u32, token.len() as u32) };

    let mut seed_buf = [0u8; 48];
    let mut seed_w = BufWriter::new(&mut seed_buf);
    seed_w.push_i32(a);
    seed_w.push_bytes(b":");
    seed_w.push_i32(b);
    let seed_len = seed_w.len();
    let hash = fnv1a_64(&seed_buf[..seed_len]);

    log_event("get", req_id as u32, seed_len, hash);

    let out = unsafe { &mut *core::ptr::addr_of_mut!(OUT_BUF) };
    let mut w = BufWriter::new(out);
    w.push_str("{\"guest\":\"hash-wasm\",\"req_id\":");
    w.push_u64(req_id as u32 as u64);
    w.push_str(",\"a\":");
    w.push_i32(a);
    w.push_str(",\"b\":");
    w.push_i32(b);
    w.push_str(",\"fnv1a_64\":\"");
    w.push_hex_u64(hash);
    append_token_and_uptime(&mut w, &token, rng_rc, uptime);

    w.len() as i32
}

#[no_mangle]
pub extern "C" fn handle_post(req_id: i32, len: i32) -> i32 {
    let clamped_len = (len.max(0) as usize).min(BUF_CAP);
    let input = unsafe { &(&*core::ptr::addr_of!(IN_BUF))[..clamped_len] };

    let hash = fnv1a_64(input);
    let words = count_words(input);
    let uptime = unsafe { ember_uptime_ms() };
    let mut token = [0u8; 8];
    let rng_rc = unsafe { ember_random_bytes(token.as_mut_ptr() as u32, token.len() as u32) };

    log_event("post", req_id as u32, clamped_len, hash);

    let out = unsafe { &mut *core::ptr::addr_of_mut!(OUT_BUF) };
    let mut w = BufWriter::new(out);
    w.push_str("{\"guest\":\"hash-wasm\",\"req_id\":");
    w.push_u64(req_id as u32 as u64);
    w.push_str(",\"bytes\":");
    w.push_u64(clamped_len as u64);
    w.push_str(",\"words\":");
    w.push_u64(words as u64);
    w.push_str(",\"fnv1a_64\":\"");
    w.push_hex_u64(hash);
    append_token_and_uptime(&mut w, &token, rng_rc, uptime);

    w.len() as i32
}
