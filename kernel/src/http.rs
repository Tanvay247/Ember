use alloc::borrow::Cow;
use alloc::format;
use alloc::string::String;
use core::future::poll_fn;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::Poll;

use crate::executor::Executor;
use crate::net::AsyncTcpSocket;
use crate::{allocator, net, println, time, virtio};

pub const NUM_WORKERS: usize = 4;
const HTTP_PORT: u16 = 80;
const SOCKET_BUF_BYTES: usize = 4096;

static REQUESTS_SERVED: AtomicU64 = AtomicU64::new(0);

// Pre-formatted static HTTP responses: zero heap allocations on static hot paths.
const RESP_ROOT_CLOSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 42\r\nConnection: close\r\n\r\nHello from Ember async unikernel (ring0)!\n";
const RESP_ROOT_KEEP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 42\r\nConnection: keep-alive\r\n\r\nHello from Ember async unikernel (ring0)!\n";
const RESP_HEALTH_CLOSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 50\r\nConnection: close\r\n\r\n{\"status\":\"ok\",\"runtime\":\"ember\",\"arch\":\"x86_64\"}\n";
const RESP_HEALTH_KEEP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 50\r\nConnection: keep-alive\r\n\r\n{\"status\":\"ok\",\"runtime\":\"ember\",\"arch\":\"x86_64\"}\n";
const RESP_NOT_FOUND_CLOSE: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 14\r\nConnection: close\r\n\r\n404 Not Found\n";
const RESP_NOT_FOUND_KEEP: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 14\r\nConnection: keep-alive\r\n\r\n404 Not Found\n";
const RESP_BAD_REQUEST_CLOSE: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nContent-Length: 16\r\nConnection: close\r\n\r\n400 Bad Request\n";

/// Spawns the concurrent HTTP/1.1 worker tasks onto `executor`.
pub fn spawn_server(executor: &mut Executor) {
    // Allocate one primary socket per worker first so `smoltcp`'s `SocketSet` scans
    // `[worker 0..3]` before backup listeners `[0..3]`, preventing starvation and SYN->RST during close.
    let primaries: [AsyncTcpSocket; NUM_WORKERS] =
        core::array::from_fn(|_| AsyncTcpSocket::new(SOCKET_BUF_BYTES, SOCKET_BUF_BYTES));
    let backups: [AsyncTcpSocket; NUM_WORKERS] =
        core::array::from_fn(|_| AsyncTcpSocket::new(SOCKET_BUF_BYTES, SOCKET_BUF_BYTES));

    for (worker_id, (primary, backup)) in primaries.into_iter().zip(backups).enumerate() {
        executor.spawn(http_worker(worker_id, [primary, backup]));
    }
    println!(
        "[HTTP] Async HTTP/1.1 server listening on 10.0.2.15:{} ({} concurrent workers)",
        HTTP_PORT, NUM_WORKERS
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

fn build_metrics_response(close: bool) -> String {
    let requests = REQUESTS_SERVED.load(Ordering::Relaxed);
    let net_stats = net::stats();
    let (dma_zero_copy_shares, dma_bounce_copies) = virtio::dma_stats();
    let alloc_stats = allocator::stats();

    let body = format!(
        "{{\"uptime_ms\":{},\"requests_served\":{},\"workers\":{},\"rx_packets\":{},\"tx_packets\":{},\"rx_bytes\":{},\"tx_bytes\":{},\"dma_zero_copy_shares\":{},\"dma_bounce_copies\":{},\"tx_pool_free\":{},\"tx_pool_capacity\":{},\"rx_ring_depth\":{},\"slab_allocs\":{},\"fallback_allocs\":{}}}\n",
        time::now_ms(),
        requests,
        NUM_WORKERS,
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
    let conn = if close { "close" } else { "keep-alive" };

    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n{}",
        body.len(),
        conn,
        body
    )
}

async fn accept_any(sockets: &[AsyncTcpSocket; 2]) -> usize {
    poll_fn(|cx| {
        let mut ready_idx = None;
        for (idx, sock) in sockets.iter().enumerate() {
            if sock.poll_accept(HTTP_PORT, cx.waker()) && ready_idx.is_none() {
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

async fn http_worker(worker_id: usize, sockets: [AsyncTcpSocket; 2]) {
    let mut req_buf = [0u8; SOCKET_BUF_BYTES];

    loop {
        let idx = accept_any(&sockets).await;
        let socket = &sockets[idx];

        let mut filled = 0usize;
        loop {
            let mut end = find_headers_end(&req_buf[..filled]);
            while end.is_none() && filled < req_buf.len() {
                let n = socket.read(&mut req_buf[filled..]).await;
                if n == 0 {
                    break;
                }
                filled += n;
                end = find_headers_end(&req_buf[..filled]);
            }

            if filled == 0 {
                break;
            }

            let req_len = end.unwrap_or(filled);
            let req_slice = &req_buf[..req_len];
            let wants_close = end.is_none() || request_wants_close(req_slice);

            let (status, close, resp_bytes, log_method, log_path): (
                &str,
                bool,
                Cow<'static, [u8]>,
                &str,
                &str,
            ) = if end.is_none() {
                (
                    "400 Bad Request",
                    true,
                    Cow::Borrowed(RESP_BAD_REQUEST_CLOSE),
                    "BAD",
                    "-",
                )
            } else {
                match parse_request_line(req_slice) {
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
                            ("GET", "/metrics") => (
                                "200 OK",
                                wants_close,
                                Cow::Owned(build_metrics_response(wants_close).into_bytes()),
                                method,
                                raw_path,
                            ),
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
                }
            };

            let write_ok = socket.write_all(resp_bytes.as_ref()).await.is_ok();
            let total = REQUESTS_SERVED.fetch_add(1, Ordering::Relaxed) + 1;
            println!(
                "[HTTP] worker={} {} {} -> {} ({}B, total={})",
                worker_id,
                log_method,
                log_path,
                status,
                resp_bytes.len(),
                total
            );

            let remaining = filled - req_len;
            if remaining > 0 {
                req_buf.copy_within(req_len..filled, 0);
            }
            filled = remaining;

            if close || !write_ok {
                break;
            }
        }

        socket.flush_and_close().await;
    }
}
