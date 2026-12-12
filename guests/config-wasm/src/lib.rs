#![no_std]

use core::panic::PanicInfo;

const IN_CAP: usize = 512;
const READ_CAP: usize = 4096;
const OUT_CAP: usize = 4096;

static mut IN_BUF: [u8; IN_CAP] = [0; IN_CAP];
static mut READ_BUF: [u8; READ_CAP] = [0; READ_CAP];
static mut OUT_BUF: [u8; OUT_CAP] = [0; OUT_CAP];
static mut LOG_BUF: [u8; 256] = [0; 256];

#[link(wasm_import_module = "ember")]
extern "C" {
    fn ember_uptime_ms() -> u64;
    fn ember_log(ptr: u32, len: u32);
    fn ember_read_asset(path_ptr: u32, path_len: u32, out_ptr: u32, out_cap: u32) -> i32;
    fn ember_query_param(key_ptr: u32, key_len: u32, out_ptr: u32, out_cap: u32) -> i32;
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

    fn push_json_safe(&mut self, src: &[u8]) {
        for &b in src {
            match b {
                b'"' => self.push_bytes(b"\\\""),
                b'\\' => self.push_bytes(b"\\\\"),
                0x20..=0x7e => self.push_bytes(&[b]),
                _ => self.push_bytes(b" "),
            }
        }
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

    fn len(&self) -> usize {
        self.pos
    }
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

fn read_query_or_default<'a>(key: &[u8], buf: &'a mut [u8], default: &'a [u8]) -> &'a [u8] {
    let rc = unsafe {
        ember_query_param(
            key.as_ptr() as u32,
            key.len() as u32,
            buf.as_mut_ptr() as u32,
            buf.len() as u32,
        )
    };
    if rc > 0 {
        let n = (rc as usize).min(buf.len());
        &buf[..n]
    } else {
        default
    }
}

fn build_config_response(req_id: i32, mode: &str, asset: &[u8], tag: &[u8]) -> i32 {
    let read_buf = unsafe { &mut *core::ptr::addr_of_mut!(READ_BUF) };
    let rc = unsafe {
        ember_read_asset(
            asset.as_ptr() as u32,
            asset.len() as u32,
            read_buf.as_mut_ptr() as u32,
            read_buf.len() as u32,
        )
    };
    let uptime = unsafe { ember_uptime_ms() };

    {
        let log_buf = unsafe { &mut *core::ptr::addr_of_mut!(LOG_BUF) };
        let mut lw = BufWriter::new(log_buf);
        lw.push_str("[config-wasm] ");
        lw.push_str(mode);
        lw.push_str(" req=");
        lw.push_u64(req_id as u32 as u64);
        lw.push_str(" asset=");
        lw.push_bytes(asset);
        lw.push_str(" status=");
        lw.push_i32(rc);
        let log_len = lw.len() as u32;
        unsafe {
            ember_log(core::ptr::addr_of!(LOG_BUF) as u32, log_len);
        }
    }

    let bytes = if rc >= 0 {
        (rc as usize).min(READ_CAP)
    } else {
        0
    };
    let preview = &read_buf[..bytes.min(80)];

    let out = unsafe { &mut *core::ptr::addr_of_mut!(OUT_BUF) };
    let mut w = BufWriter::new(out);
    w.push_str("{\"guest\":\"config-wasm\",\"req_id\":");
    w.push_u64(req_id as u32 as u64);
    w.push_str(",\"asset\":\"");
    w.push_json_safe(asset);
    w.push_str("\",\"tag\":\"");
    w.push_json_safe(tag);
    w.push_str("\",\"status\":");
    w.push_i32(rc);
    w.push_str(",\"bytes\":");
    w.push_u64(bytes as u64);
    w.push_str(",\"preview\":\"");
    w.push_json_safe(preview);
    w.push_str("\",\"uptime_ms\":");
    w.push_u64(uptime);
    w.push_str("}");

    w.len() as i32
}

#[no_mangle]
pub extern "C" fn input_ptr() -> i32 {
    core::ptr::addr_of!(IN_BUF) as i32
}

#[no_mangle]
pub extern "C" fn input_cap() -> i32 {
    IN_CAP as i32
}

#[no_mangle]
pub extern "C" fn output_ptr() -> i32 {
    core::ptr::addr_of!(OUT_BUF) as i32
}

#[no_mangle]
pub extern "C" fn add(a: i32, b: i32) -> i32 {
    a.wrapping_add(b)
}

#[no_mangle]
pub extern "C" fn handle_request(req_id: i32) -> i32 {
    let mut asset_buf = [0u8; 64];
    let mut tag_buf = [0u8; 64];
    let asset = read_query_or_default(b"asset", &mut asset_buf, b"/config.json");
    let tag = read_query_or_default(b"tag", &mut tag_buf, b"default");
    build_config_response(req_id, "get", asset, tag)
}

#[no_mangle]
pub extern "C" fn handle_post(req_id: i32, len: i32) -> i32 {
    let clamped_len = (len.max(0) as usize).min(IN_CAP);
    let raw_in = unsafe { &(&*core::ptr::addr_of!(IN_BUF))[..clamped_len] };
    let trimmed = trim_ascii(raw_in);
    let asset = if trimmed.is_empty() {
        &b"/config.json"[..]
    } else {
        &trimmed[..trimmed.len().min(64)]
    };

    let mut tag_buf = [0u8; 64];
    let tag = read_query_or_default(b"tag", &mut tag_buf, b"default");
    build_config_response(req_id, "post", asset, tag)
}
