use alloc::format;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::executor::Executor;
use crate::net::AsyncTcpSocket;
use crate::{println, time};

pub const NUM_WORKERS: usize = 4;
const HTTP_PORT: u16 = 80;
const SOCKET_BUF_BYTES: usize = 4096;

static REQUESTS_SERVED: AtomicU64 = AtomicU64::new(0);

/// Spawns the concurrent HTTP/1.1 worker tasks onto `executor`.
pub fn spawn_server(executor: &mut Executor) {
    for worker_id in 0..NUM_WORKERS {
        executor.spawn(http_worker(worker_id));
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

async fn http_worker(worker_id: usize) {
    let socket = AsyncTcpSocket::new(SOCKET_BUF_BYTES, SOCKET_BUF_BYTES);
    let mut req_buf = [0u8; SOCKET_BUF_BYTES];

    loop {
        socket.accept(HTTP_PORT).await;

        let mut filled = 0usize;
        while filled < req_buf.len() {
            let n = socket.read(&mut req_buf[filled..]).await;
            if n == 0 {
                break;
            }
            filled += n;
            if find_headers_end(&req_buf[..filled]).is_some() {
                break;
            }
        }

        if filled == 0 {
            socket.flush_and_close().await;
            continue;
        }

        let (status, content_type, body, log_method, log_path) =
            match parse_request_line(&req_buf[..filled]) {
                Some((method, raw_path)) => {
                    let path = raw_path.split('?').next().unwrap_or(raw_path);
                    match (method, path) {
                        ("GET", "/") => (
                            "200 OK",
                            "text/plain",
                            format!("Hello from Ember async unikernel (ring0)!\n"),
                            method,
                            raw_path,
                        ),
                        ("GET", "/health") => (
                            "200 OK",
                            "application/json",
                            format!(
                                "{{\"status\":\"ok\",\"runtime\":\"ember\",\"arch\":\"x86_64\"}}\n"
                            ),
                            method,
                            raw_path,
                        ),
                        ("GET", "/metrics") => {
                            let current = REQUESTS_SERVED.load(Ordering::Relaxed);
                            (
                                "200 OK",
                                "application/json",
                                format!(
                                    "{{\"uptime_ms\":{},\"requests_served\":{},\"workers\":{}}}\n",
                                    time::now_ms(),
                                    current,
                                    NUM_WORKERS
                                ),
                                method,
                                raw_path,
                            )
                        }
                        _ => (
                            "404 Not Found",
                            "text/plain",
                            format!("404 Not Found\n"),
                            method,
                            raw_path,
                        ),
                    }
                }
                None => (
                    "400 Bad Request",
                    "text/plain",
                    format!("400 Bad Request\n"),
                    "BAD",
                    "-",
                ),
            };

        let response = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            status,
            content_type,
            body.len(),
            body
        );

        let _ = socket.write_all(response.as_bytes()).await;
        socket.flush_and_close().await;

        let total = REQUESTS_SERVED.fetch_add(1, Ordering::Relaxed) + 1;
        println!(
            "[HTTP] worker={} {} {} -> {} ({}B, total={})",
            worker_id,
            log_method,
            log_path,
            status,
            response.len(),
            total
        );
    }
}
