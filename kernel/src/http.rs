use alloc::borrow::Cow;
use alloc::format;
use alloc::vec::Vec;
use core::future::poll_fn;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::Poll;

use crate::config::RuntimeConfig;
use crate::executor::Executor;
use crate::net::AsyncTcpSocket;
use crate::{
    allocator, config, executor, initfs, interrupts, net, power, println, rng, time, virtio, wasm,
};

pub const NUM_WORKERS: usize = 4;
const SOCKET_BUF_BYTES: usize = 8192;
const REQ_BUF_BYTES: usize = 8192;
const MAX_HTTP_BODY_BYTES: usize = 4096;

static REQUESTS_SERVED: AtomicU64 = AtomicU64::new(0);
static BOOT_READY_US: AtomicU64 = AtomicU64::new(0);
static HTTP_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

// Pre-formatted static HTTP responses: zero heap allocations on static hot paths.
const RESP_ROOT_CLOSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 42\r\nConnection: close\r\n\r\nHello from Ember async unikernel (ring0)!\n";
const RESP_ROOT_KEEP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 42\r\nConnection: keep-alive\r\n\r\nHello from Ember async unikernel (ring0)!\n";
const RESP_HEALTH_CLOSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 50\r\nConnection: close\r\n\r\n{\"status\":\"ok\",\"runtime\":\"ember\",\"arch\":\"x86_64\"}\n";
const RESP_HEALTH_KEEP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 50\r\nConnection: keep-alive\r\n\r\n{\"status\":\"ok\",\"runtime\":\"ember\",\"arch\":\"x86_64\"}\n";
const RESP_NOT_FOUND_CLOSE: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 14\r\nConnection: close\r\n\r\n404 Not Found\n";
const RESP_NOT_FOUND_KEEP: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 14\r\nConnection: keep-alive\r\n\r\n404 Not Found\n";
const RESP_BAD_REQUEST_CLOSE: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: 16\r\nConnection: close\r\n\r\n400 Bad Request\n";
const RESP_408_CLOSE: &[u8] = b"HTTP/1.1 408 Request Timeout\r\nContent-Type: text/plain\r\nContent-Length: 19\r\nConnection: close\r\n\r\n408 Request Timeout";
const RESP_PAYLOAD_TOO_LARGE_CLOSE: &[u8] = b"HTTP/1.1 413 Payload Too Large\r\nContent-Type: text/plain\r\nContent-Length: 22\r\nConnection: close\r\n\r\n413 Payload Too Large\n";

/// Spawns the concurrent HTTP/1.1 worker tasks onto `executor`.
pub fn spawn_server(executor: &mut Executor, cfg: &RuntimeConfig) {
    // Allocate one primary socket per worker first so `smoltcp`'s `SocketSet` scans
    // `[worker 0..3]` before backup listeners `[0..3]`, preventing starvation and SYN->RST during close.
    let primaries: [AsyncTcpSocket; NUM_WORKERS] =
        core::array::from_fn(|_| AsyncTcpSocket::new(SOCKET_BUF_BYTES, SOCKET_BUF_BYTES));
    let backups: [AsyncTcpSocket; NUM_WORKERS] =
        core::array::from_fn(|_| AsyncTcpSocket::new(SOCKET_BUF_BYTES, SOCKET_BUF_BYTES));

    for (worker_id, (primary, backup)) in primaries.into_iter().zip(backups).enumerate() {
        executor.spawn(http_worker(
            worker_id,
            cfg.http_port,
            cfg.http_timeout_ms,
            [primary, backup],
        ));
    }
    let ready_us = time::now_us();
    BOOT_READY_US.store(ready_us, Ordering::Relaxed);
    let mode = if cfg!(feature = "selftest") {
        "selftest"
    } else {
        "production"
    };
    println!(
        "[BOOT] Cold-start ready in {}.{:03}ms (mode={})",
        ready_us / 1000,
        ready_us % 1000,
        mode
    );
    println!(
        "[HTTP] Async HTTP/1.1 server listening on {}.{}.{}.{}:{} ({} concurrent workers)",
        cfg.ipv4[0], cfg.ipv4[1], cfg.ipv4[2], cfg.ipv4[3], cfg.http_port, NUM_WORKERS
    );
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn parse_request_line(raw: &[u8]) -> Option<(&str, &str)> {
    let text = core::str::from_utf8(raw).ok()?;
    let line = text.lines().next()?.trim_end_matches('\r');
    let mut parts = line.split_ascii_whitespace();
    let method = parts.next()?;
    let path = parts.next()?;
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    Some((method, path))
}

fn request_wants_close(headers: &[u8]) -> bool {
    let Ok(text) = core::str::from_utf8(headers) else {
        return true;
    };
    let mut lines = text.lines();
    let is_http_10 = lines
        .next()
        .is_some_and(|line| line.trim_end_matches('\r').ends_with("HTTP/1.0"));

    let mut saw_keep_alive = false;
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("connection") {
                let val = value.trim();
                if val.eq_ignore_ascii_case("close") {
                    return true;
                }
                if val.eq_ignore_ascii_case("keep-alive") {
                    saw_keep_alive = true;
                }
            }
        }
    }
    is_http_10 && !saw_keep_alive
}

fn select_static(
    close: bool,
    on_close: &'static [u8],
    on_keep: &'static [u8],
) -> Cow<'static, [u8]> {
    Cow::Borrowed(if close { on_close } else { on_keep })
}

fn parse_content_length(headers: &[u8]) -> Result<usize, ()> {
    let text = core::str::from_utf8(headers).map_err(|_| ())?;
    for line in text.lines().skip(1) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                return value.trim().parse::<usize>().map_err(|_| ());
            }
        }
    }
    Ok(0)
}

fn build_dynamic_status_response(
    status_line: &str,
    content_type: &str,
    body: &[u8],
    req_id: u64,
    extra_header: Option<&str>,
    close: bool,
) -> Vec<u8> {
    let conn = if close { "close" } else { "keep-alive" };
    let extra = extra_header.unwrap_or("");
    let header = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Request-Id: {}\r\n{}Connection: {}\r\n\r\n",
        status_line,
        content_type,
        body.len(),
        req_id,
        extra,
        conn
    );
    let mut out = Vec::with_capacity(header.len() + body.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(body);
    out
}

fn build_dynamic_response(content_type: &str, body: &[u8], req_id: u64, close: bool) -> Vec<u8> {
    build_dynamic_status_response("200 OK", content_type, body, req_id, None, close)
}

fn parse_wasm_args(raw_path: &str) -> (i32, i32) {
    let mut a = 19i32;
    let mut b = 23i32;
    if let Some((_, query)) = raw_path.split_once('?') {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "a" => {
                        if let Ok(parsed) = v.parse::<i32>() {
                            a = parsed;
                        }
                    }
                    "b" => {
                        if let Ok(parsed) = v.parse::<i32>() {
                            b = parsed;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    (a, b)
}

fn build_wasm_error_response(
    err: wasm::WasmError,
    fn_name: &str,
    req_id: u64,
    close: bool,
) -> (&'static str, Vec<u8>) {
    let (status, body) = match err {
        wasm::WasmError::NotFound => (
            "404 Not Found",
            format!("{{\"error\":\"function '{}' not found\"}}\n", fn_name),
        ),
        wasm::WasmError::Exec(msg) => (
            "500 Internal Server Error",
            format!("{{\"error\":\"{}\"}}\n", msg),
        ),
    };
    (
        status,
        build_dynamic_status_response(status, "application/json", body.as_bytes(), req_id, None, close),
    )
}

fn build_named_wasm_get_response(
    name: &str,
    raw_path: &str,
    req_id: u64,
    close: bool,
) -> (&'static str, Vec<u8>) {
    let (a, b) = parse_wasm_args(raw_path);
    let query = raw_path.split_once('?').map(|(_, q)| q).unwrap_or("");
    match wasm::run_named_get(name, req_id as u32, a, b, query) {
        Ok(res) => {
            let body = if res.body.starts_with('{') {
                let mut out = res.body;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out
            } else {
                format!(
                    "{{\"runtime\":\"ember-wasmi\",\"module\":\"/{}.wasm\",\"message\":\"{}\",\"sum\":{},\"fuel_consumed\":{},\"req_id\":{}}}\n",
                    name,
                    res.body.replace('"', "\\\""),
                    res.computed,
                    res.fuel_consumed,
                    req_id
                )
            };
            let fuel_hdr = format!("X-Wasm-Fuel: {}\r\n", res.fuel_consumed);
            (
                "200 OK",
                build_dynamic_status_response(
                    "200 OK",
                    "application/json",
                    body.as_bytes(),
                    req_id,
                    Some(&fuel_hdr),
                    close,
                ),
            )
        }
        Err(err) => build_wasm_error_response(err, name, req_id, close),
    }
}

fn build_named_wasm_post_response(
    name: &str,
    raw_path: &str,
    body_bytes: &[u8],
    req_id: u64,
    close: bool,
) -> (&'static str, Vec<u8>) {
    let query = raw_path.split_once('?').map(|(_, q)| q).unwrap_or("");
    match wasm::run_named_post(name, req_id as u32, query, body_bytes) {
        Ok(res) => {
            let fuel_hdr = format!("X-Wasm-Fuel: {}\r\n", res.fuel_consumed);
            let mut out_body = res.json_body;
            if !out_body.ends_with('\n') {
                out_body.push('\n');
            }
            (
                "200 OK",
                build_dynamic_status_response(
                    "200 OK",
                    "application/json",
                    out_body.as_bytes(),
                    req_id,
                    Some(&fuel_hdr),
                    close,
                ),
            )
        }
        Err(err) => build_wasm_error_response(err, name, req_id, close),
    }
}

fn build_fn_list_response(req_id: u64, close: bool) -> Vec<u8> {
    use core::fmt::Write;
    let fns = wasm::list_functions();
    let mut out = format!("{{\"count\":{},\"functions\":[", fns.len());
    for (idx, f) in fns.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"name\":\"{}\",\"path\":\"/{}\",\"bytes\":{},\"compiled\":{},\"compile_us\":{},\"invocations\":{},\"fuel_consumed\":{}}}",
            f.name, f.path, f.bytes, f.compiled, f.compile_us, f.invocations, f.fuel_consumed
        );
    }
    out.push_str("]}\n");
    build_dynamic_response("application/json", out.as_bytes(), req_id, close)
}

fn build_wasm_trap_response(req_id: u64, close: bool) -> (&'static str, Vec<u8>) {
    match wasm::run_fuel_trap_test() {
        Err((reason, _fuel_consumed)) => {
            let body = format!(
                "{{\"status\":\"trapped\",\"reason\":\"{}\",\"fuel_budget\":{}}}\n",
                reason,
                wasm::TRAP_TEST_FUEL
            );
            (
                "429 Too Many Requests",
                build_dynamic_status_response(
                    "429 Too Many Requests",
                    "application/json",
                    body.as_bytes(),
                    req_id,
                    None,
                    close,
                ),
            )
        }
        Ok(()) => (
            "500 Internal Server Error",
            build_dynamic_status_response(
                "500 Internal Server Error",
                "application/json",
                b"{\"status\":\"unexpected_return\"}\n",
                req_id,
                None,
                close,
            ),
        ),
    }
}

fn content_type_for_path(filename: &str) -> &'static str {
    if filename.ends_with(".html") {
        "text/html"
    } else if filename.ends_with(".json") {
        "application/json"
    } else if filename.ends_with(".txt") {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}

fn build_random_response(req_id: u64, close: bool) -> (&'static str, Vec<u8>) {
    const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0u8; 16];
    match rng::fill_bytes(&mut bytes) {
        Ok(()) => {
            let mut hex = [0u8; 32];
            for (idx, &b) in bytes.iter().enumerate() {
                hex[idx * 2] = HEX_LOWER[(b >> 4) as usize];
                hex[idx * 2 + 1] = HEX_LOWER[(b & 0xf) as usize];
            }
            let hex_str = core::str::from_utf8(&hex).unwrap();
            let rng_stats = rng::stats();
            let body = format!(
                "{{\"source\":\"{}\",\"bytes\":{},\"hex\":\"{}\"}}\n",
                rng_stats.source,
                bytes.len(),
                hex_str
            );
            (
                "200 OK",
                build_dynamic_response("application/json", body.as_bytes(), req_id, close),
            )
        }
        Err(err) => {
            let body = format!("{{\"error\":\"{}\"}}\n", err);
            (
                "500 Internal Server Error",
                build_dynamic_status_response(
                    "500 Internal Server Error",
                    "application/json",
                    body.as_bytes(),
                    req_id,
                    None,
                    close,
                ),
            )
        }
    }
}

fn build_metrics_response(req_id: u64, close: bool) -> Vec<u8> {
    let cfg = config::get();
    let net_stats = net::stats();
    let (dma_zero_copy_shares, dma_bounce_copies) = virtio::dma_stats();
    let alloc_stats = allocator::stats();
    let wasm_stats = wasm::stats();
    let irq_stats = interrupts::irq_stats();
    let idle_stats = executor::idle_stats();
    let rng_stats = rng::stats();
    let boot_ready_us = BOOT_READY_US.load(Ordering::Relaxed);
    let http_timeouts = HTTP_TIMEOUTS.load(Ordering::Relaxed);
    let initfs_files = initfs::file_count();

    let body = format!(
        "{{\"ip\":\"{}.{}.{}.{}/{}\",\"gateway\":\"{}.{}.{}.{}\",\"http_port\":{},\"allow_shutdown\":{},\"panic_reboot\":{},\"rng_source\":\"{}\",\"rng_bytes_generated\":{},\"rng_calls\":{},\"uptime_ms\":{},\"boot_ready_us\":{},\"requests_served\":{},\"http_timeouts\":{},\"workers\":{},\"initfs_files\":{},\"wasm_functions\":{},\"wasm_loaded\":{},\"wasm_compiled\":{},\"wasm_compile_us\":{},\"wasm_invocations\":{},\"wasm_traps\":{},\"wasm_fuel_consumed\":{},\"wasm_host_calls\":{},\"virtio_net_irqs\":{},\"lapic_timer_irqs\":{},\"idle_halts\":{},\"idle_halt_us\":{},\"rx_packets\":{},\"tx_packets\":{},\"rx_bytes\":{},\"tx_bytes\":{},\"dma_zero_copy_shares\":{},\"dma_bounce_copies\":{},\"tx_pool_free\":{},\"tx_pool_capacity\":{},\"rx_ring_depth\":{},\"slab_allocs\":{},\"fallback_allocs\":{}}}\n",
        cfg.ipv4[0],
        cfg.ipv4[1],
        cfg.ipv4[2],
        cfg.ipv4[3],
        cfg.prefix_len,
        cfg.gateway[0],
        cfg.gateway[1],
        cfg.gateway[2],
        cfg.gateway[3],
        cfg.http_port,
        cfg.allow_shutdown,
        cfg.panic_reboot,
        rng_stats.source,
        rng_stats.bytes_generated,
        rng_stats.calls,
        time::now_ms(),
        boot_ready_us,
        req_id,
        http_timeouts,
        NUM_WORKERS,
        initfs_files,
        wasm_stats.functions_registered,
        wasm_stats.loaded,
        wasm_stats.compiled,
        wasm_stats.compile_us,
        wasm_stats.invocations,
        wasm_stats.traps,
        wasm_stats.total_fuel_consumed,
        wasm_stats.host_calls,
        irq_stats.virtio_net_irqs,
        irq_stats.lapic_timer_irqs,
        idle_stats.idle_halts,
        idle_stats.idle_halt_us,
        net_stats.rx_packets,
        net_stats.tx_packets,
        net_stats.rx_bytes,
        net_stats.tx_bytes,
        dma_zero_copy_shares,
        dma_bounce_copies,
        net_stats.tx_pool_free,
        net_stats.tx_pool_capacity,
        net_stats.rx_ring_depth,
        alloc_stats.slab_allocs,
        alloc_stats.fallback_allocs
    );
    build_dynamic_response("application/json", body.as_bytes(), req_id, close)
}

fn build_prometheus_response(req_id: u64, close: bool) -> Vec<u8> {
    let net_stats = net::stats();
    let (dma_zero_copy_shares, dma_bounce_copies) = virtio::dma_stats();
    let alloc_stats = allocator::stats();
    let wasm_stats = wasm::stats();
    let irq_stats = interrupts::irq_stats();
    let idle_stats = executor::idle_stats();
    let rng_stats = rng::stats();
    let boot_ready_us = BOOT_READY_US.load(Ordering::Relaxed);
    let http_timeouts = HTTP_TIMEOUTS.load(Ordering::Relaxed);
    let initfs_files = initfs::file_count();

    let body = format!(
        "# TYPE ember_uptime_ms gauge\nember_uptime_ms {}\n\
         # TYPE ember_boot_ready_us gauge\nember_boot_ready_us {}\n\
         # TYPE ember_http_requests_total counter\nember_http_requests_total {}\n\
         # TYPE ember_http_timeouts_total counter\nember_http_timeouts_total {}\n\
         # TYPE ember_virtio_net_irqs_total counter\nember_virtio_net_irqs_total {}\n\
         # TYPE ember_lapic_timer_irqs_total counter\nember_lapic_timer_irqs_total {}\n\
         # TYPE ember_idle_halts_total counter\nember_idle_halts_total {}\n\
         # TYPE ember_idle_halt_us_total counter\nember_idle_halt_us_total {}\n\
         # TYPE ember_rng_bytes_total counter\nember_rng_bytes_total {}\n\
         # TYPE ember_rng_calls_total counter\nember_rng_calls_total {}\n\
         # TYPE ember_net_rx_packets_total counter\nember_net_rx_packets_total {}\n\
         # TYPE ember_net_tx_packets_total counter\nember_net_tx_packets_total {}\n\
         # TYPE ember_dma_zero_copy_shares_total counter\nember_dma_zero_copy_shares_total {}\n\
         # TYPE ember_dma_bounce_copies_total counter\nember_dma_bounce_copies_total {}\n\
         # TYPE ember_slab_allocs_total counter\nember_slab_allocs_total {}\n\
         # TYPE ember_initfs_files gauge\nember_initfs_files {}\n\
         # TYPE ember_wasm_functions gauge\nember_wasm_functions {}\n\
         # TYPE ember_wasm_compile_us gauge\nember_wasm_compile_us {}\n\
         # TYPE ember_wasm_invocations_total counter\nember_wasm_invocations_total {}\n\
         # TYPE ember_wasm_traps_total counter\nember_wasm_traps_total {}\n\
         # TYPE ember_wasm_fuel_consumed_total counter\nember_wasm_fuel_consumed_total {}\n\
         # TYPE ember_wasm_host_calls_total counter\nember_wasm_host_calls_total {}\n",
        time::now_ms(),
        boot_ready_us,
        req_id,
        http_timeouts,
        irq_stats.virtio_net_irqs,
        irq_stats.lapic_timer_irqs,
        idle_stats.idle_halts,
        idle_stats.idle_halt_us,
        rng_stats.bytes_generated,
        rng_stats.calls,
        net_stats.rx_packets,
        net_stats.tx_packets,
        dma_zero_copy_shares,
        dma_bounce_copies,
        alloc_stats.slab_allocs,
        initfs_files,
        wasm_stats.functions_registered,
        wasm_stats.compile_us,
        wasm_stats.invocations,
        wasm_stats.traps,
        wasm_stats.total_fuel_consumed,
        wasm_stats.host_calls
    );
    build_dynamic_response("text/plain; version=0.0.4", body.as_bytes(), req_id, close)
}

async fn accept_any(sockets: &[AsyncTcpSocket; 2], http_port: u16) -> usize {
    poll_fn(|cx| {
        let mut ready_idx = None;
        for (idx, sock) in sockets.iter().enumerate() {
            if sock.poll_accept(http_port, cx.waker()) && ready_idx.is_none() {
                ready_idx = Some(idx);
            }
        }
        match ready_idx {
            Some(idx) => Poll::Ready(idx),
            None => Poll::Pending,
        }
    })
    .await
}

async fn http_worker(
    worker_id: usize,
    http_port: u16,
    http_timeout_ms: u64,
    sockets: [AsyncTcpSocket; 2],
) {
    let mut req_buf = [0u8; REQ_BUF_BYTES];
    let idle_timeout_ms = (http_timeout_ms.saturating_mul(2)).min(5000);

    loop {
        let idx = accept_any(&sockets, http_port).await;
        let socket = &sockets[idx];

        let mut filled = 0usize;
        let mut is_keepalive_idle = false;
        loop {
            if is_keepalive_idle && filled == 0 {
                match socket.read_with_timeout(&mut req_buf, idle_timeout_ms).await {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(net::ReadTimeout) => {
                        HTTP_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
                        println!(
                            "[HTTP] worker={} keep-alive idle timeout ({}ms) -> closed",
                            worker_id, idle_timeout_ms
                        );
                        break;
                    }
                }
            }

            let req_deadline_us =
                time::now_us().saturating_add(http_timeout_ms.saturating_mul(1000));
            let mut timed_out = false;
            let mut end = find_headers_end(&req_buf[..filled]);
            while end.is_none() && filled < req_buf.len() {
                match socket
                    .read_until_deadline(&mut req_buf[filled..], req_deadline_us)
                    .await
                {
                    Ok(0) => break,
                    Ok(n) => {
                        filled += n;
                        end = find_headers_end(&req_buf[..filled]);
                    }
                    Err(net::ReadTimeout) => {
                        timed_out = true;
                        break;
                    }
                }
            }

            if timed_out {
                HTTP_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
                let _ = socket.write_all(RESP_408_CLOSE).await;
                println!(
                    "[HTTP] worker={} SLOWLORIS - -> 408 Request Timeout ({}B)",
                    worker_id,
                    RESP_408_CLOSE.len()
                );
                break;
            }

            if filled == 0 {
                break;
            }

            let Some(headers_end) = end else {
                let req_id = REQUESTS_SERVED.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = socket.write_all(RESP_BAD_REQUEST_CLOSE).await;
                println!(
                    "[HTTP] worker={} id={} BAD - -> 400 Bad Request ({}B)",
                    worker_id,
                    req_id,
                    RESP_BAD_REQUEST_CLOSE.len()
                );
                break;
            };

            let Ok(content_length) = parse_content_length(&req_buf[..headers_end]) else {
                let req_id = REQUESTS_SERVED.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = socket.write_all(RESP_BAD_REQUEST_CLOSE).await;
                println!(
                    "[HTTP] worker={} id={} BAD - -> 400 Bad Request ({}B)",
                    worker_id,
                    req_id,
                    RESP_BAD_REQUEST_CLOSE.len()
                );
                break;
            };

            if content_length > MAX_HTTP_BODY_BYTES {
                let req_id = REQUESTS_SERVED.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = socket.write_all(RESP_PAYLOAD_TOO_LARGE_CLOSE).await;
                println!(
                    "[HTTP] worker={} id={} POST - -> 413 Payload Too Large ({}B)",
                    worker_id,
                    req_id,
                    RESP_PAYLOAD_TOO_LARGE_CLOSE.len()
                );
                break;
            }

            let total_req_len = headers_end + content_length;
            while filled < total_req_len {
                match socket
                    .read_until_deadline(&mut req_buf[filled..], req_deadline_us)
                    .await
                {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(net::ReadTimeout) => {
                        timed_out = true;
                        break;
                    }
                }
            }
            if timed_out {
                HTTP_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
                let _ = socket.write_all(RESP_408_CLOSE).await;
                println!(
                    "[HTTP] worker={} BODY_TIMEOUT - -> 408 Request Timeout ({}B)",
                    worker_id,
                    RESP_408_CLOSE.len()
                );
                break;
            }
            if filled < total_req_len {
                break;
            }

            let header_slice = &req_buf[..headers_end];
            let body_slice = &req_buf[headers_end..total_req_len];
            let wants_close = request_wants_close(header_slice);
            let req_id = REQUESTS_SERVED.fetch_add(1, Ordering::Relaxed) + 1;
            let mut trigger_shutdown = false;

            let (status, close, resp_bytes, log_method, log_path): (
                &str,
                bool,
                Cow<'static, [u8]>,
                &str,
                &str,
            ) = match parse_request_line(header_slice) {
                Some((method, raw_path)) => {
                    let path = raw_path.split('?').next().unwrap_or(raw_path);
                    match (method, path) {
                        ("GET", "/") => (
                            "200 OK",
                            wants_close,
                            select_static(wants_close, RESP_ROOT_CLOSE, RESP_ROOT_KEEP),
                            method,
                            raw_path,
                        ),
                        ("GET", "/health") => (
                            "200 OK",
                            wants_close,
                            select_static(wants_close, RESP_HEALTH_CLOSE, RESP_HEALTH_KEEP),
                            method,
                            raw_path,
                        ),
                        ("GET", "/random") => {
                            let (status, body) = build_random_response(req_id, wants_close);
                            (status, wants_close, Cow::Owned(body), method, raw_path)
                        }
                        ("GET", "/metrics") => (
                            "200 OK",
                            wants_close,
                            Cow::Owned(build_metrics_response(req_id, wants_close)),
                            method,
                            raw_path,
                        ),
                        ("GET", "/metrics/prometheus") => (
                            "200 OK",
                            wants_close,
                            Cow::Owned(build_prometheus_response(req_id, wants_close)),
                            method,
                            raw_path,
                        ),
                        ("GET", "/fn") => (
                            "200 OK",
                            wants_close,
                            Cow::Owned(build_fn_list_response(req_id, wants_close)),
                            method,
                            raw_path,
                        ),
                        ("GET", p) if p.starts_with("/fn/") => {
                            let name = &p["/fn/".len()..];
                            let (status, body) = if name.is_empty() || name.contains('/') {
                                build_wasm_error_response(
                                    wasm::WasmError::NotFound,
                                    name,
                                    req_id,
                                    wants_close,
                                )
                            } else {
                                build_named_wasm_get_response(name, raw_path, req_id, wants_close)
                            };
                            (status, wants_close, Cow::Owned(body), method, raw_path)
                        }
                        ("POST", p) if p.starts_with("/fn/") => {
                            let name = &p["/fn/".len()..];
                            let (status, body) = if name.is_empty() || name.contains('/') {
                                build_wasm_error_response(
                                    wasm::WasmError::NotFound,
                                    name,
                                    req_id,
                                    wants_close,
                                )
                            } else {
                                build_named_wasm_post_response(
                                    name,
                                    raw_path,
                                    body_slice,
                                    req_id,
                                    wants_close,
                                )
                            };
                            (status, wants_close, Cow::Owned(body), method, raw_path)
                        }
                        ("GET", "/wasm") => {
                            let (status, body) =
                                build_named_wasm_get_response("handler", raw_path, req_id, wants_close);
                            (status, wants_close, Cow::Owned(body), method, raw_path)
                        }
                        ("POST", "/wasm") => {
                            let (status, body) = build_named_wasm_post_response(
                                "handler",
                                raw_path,
                                body_slice,
                                req_id,
                                wants_close,
                            );
                            (status, wants_close, Cow::Owned(body), method, raw_path)
                        }
                        ("GET", "/wasm/trap") => {
                            let (status, body) = build_wasm_trap_response(req_id, wants_close);
                            (status, wants_close, Cow::Owned(body), method, raw_path)
                        }
                        ("POST", "/shutdown") => {
                            if config::get().allow_shutdown {
                                trigger_shutdown = true;
                                (
                                    "200 OK",
                                    true,
                                    Cow::Owned(build_dynamic_status_response(
                                        "200 OK",
                                        "application/json",
                                        b"{\"status\":\"shutting_down\",\"method\":\"microvm_reset\"}\n",
                                        req_id,
                                        None,
                                        true,
                                    )),
                                    method,
                                    raw_path,
                                )
                            } else {
                                (
                                    "403 Forbidden",
                                    wants_close,
                                    Cow::Owned(build_dynamic_status_response(
                                        "403 Forbidden",
                                        "application/json",
                                        b"{\"error\":\"shutdown_disabled\",\"hint\":\"pass ember.shutdown=1 on PVH cmdline\"}\n",
                                        req_id,
                                        None,
                                        wants_close,
                                    )),
                                    method,
                                    raw_path,
                                )
                            }
                        }
                        ("GET", p) if p.starts_with("/static/") => {
                            let filename = &p["/static/".len()..];
                            match (!filename.is_empty())
                                .then(|| initfs::get(filename))
                                .flatten()
                            {
                                Some(payload) => (
                                    "200 OK",
                                    wants_close,
                                    Cow::Owned(build_dynamic_response(
                                        content_type_for_path(filename),
                                        payload,
                                        req_id,
                                        wants_close,
                                    )),
                                    method,
                                    raw_path,
                                ),
                                None => (
                                    "404 Not Found",
                                    wants_close,
                                    select_static(
                                        wants_close,
                                        RESP_NOT_FOUND_CLOSE,
                                        RESP_NOT_FOUND_KEEP,
                                    ),
                                    method,
                                    raw_path,
                                ),
                            }
                        }
                        _ => (
                            "404 Not Found",
                            wants_close,
                            select_static(
                                wants_close,
                                RESP_NOT_FOUND_CLOSE,
                                RESP_NOT_FOUND_KEEP,
                            ),
                            method,
                            raw_path,
                        ),
                    }
                }
                None => (
                    "400 Bad Request",
                    true,
                    Cow::Borrowed(RESP_BAD_REQUEST_CLOSE),
                    "BAD",
                    "-",
                ),
            };

            let write_ok = socket.write_all(resp_bytes.as_ref()).await.is_ok();
            println!(
                "[HTTP] worker={} id={} {} {} -> {} ({}B)",
                worker_id,
                req_id,
                log_method,
                log_path,
                status,
                resp_bytes.len()
            );

            if trigger_shutdown {
                println!("[POWER] Graceful shutdown requested via POST /shutdown");
                socket.flush_and_close().await;
                time::sleep_ms(15).await;
                power::shutdown_vm("http_post_shutdown");
            }

            let remaining = filled - total_req_len;
            if remaining > 0 {
                req_buf.copy_within(total_req_len..filled, 0);
            }
            filled = remaining;
            is_keepalive_idle = true;

            if close || !write_ok {
                break;
            }
        }

        socket.flush_and_close().await;
    }
}
