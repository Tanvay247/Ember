use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Barrier;
use std::time::{Duration, Instant};

const BLK_IMAGE_SIZE: usize = 64 * 1024;
const BLK_TEST_SIGNATURE: &[u8] = b"EMBER-VIRTIO-BLK-OK";
const BENCH_TOTAL_REQUESTS: usize = 200;
const BENCH_THREADS: usize = 4;

fn qemu_binary() -> PathBuf {
    if let Some(qemu) = std::env::var_os("QEMU") {
        return PathBuf::from(qemu);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let homebrew_qemu = Path::new("/opt/homebrew/bin/qemu-system-x86_64");
        if homebrew_qemu.is_file() {
            return homebrew_qemu.to_path_buf();
        }
    }

    PathBuf::from("qemu-system-x86_64")
}

fn ensure_test_block_image(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("failed to create target directory for test disk image");
    }
    let mut image = vec![0u8; BLK_IMAGE_SIZE];
    image[..BLK_TEST_SIGNATURE.len()].copy_from_slice(BLK_TEST_SIGNATURE);
    fs::write(path, image).expect("failed to write virtio-blk test disk image");
}

fn open_bench_stream() -> Result<TcpStream, String> {
    let stream = TcpStream::connect("127.0.0.1:8080")
        .map_err(|e| format!("connect failed: {e}"))?;
    stream
        .set_nodelay(true)
        .map_err(|e| format!("set_nodelay failed: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("set_read_timeout failed: {e}"))?;
    Ok(stream)
}

fn parse_content_length(headers: &str) -> Option<usize> {
    headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    })
}

fn http_request_on_stream(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    path: &str,
    close: bool,
) -> Result<String, String> {
    let conn = if close { "close" } else { "keep-alive" };
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nConnection: {conn}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write failed: {e}"))?;

    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while reading HTTP headers".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let total_len = match parse_content_length(&headers) {
        Some(len) => {
            let needed = header_end + len;
            while buf.len() < needed {
                let n = stream
                    .read(&mut chunk)
                    .map_err(|e| format!("read failed: {e}"))?;
                if n == 0 {
                    return Err("unexpected EOF while reading HTTP body".to_string());
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            needed
        }
        None => {
            loop {
                let n = stream
                    .read(&mut chunk)
                    .map_err(|e| format!("read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            buf.len()
        }
    };

    let resp = String::from_utf8_lossy(&buf[..total_len]).into_owned();
    buf.drain(..total_len);
    Ok(resp)
}

fn http_get(path: &str) -> Result<String, String> {
    let mut stream = open_bench_stream()?;
    let mut buf = Vec::new();
    http_request_on_stream(&mut stream, &mut buf, path, true)
}

fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let pattern = format!("\"{key}\":");
    let start = json.find(&pattern)? + pattern.len();
    let rest = &json[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<u64>().ok()
}

fn run_benchmark(kernel_elf: &Path, blk_image: &Path) {
    let mut child = Command::new(qemu_binary())
        .arg("-M")
        .arg("microvm,x-option-roms=off,pit=off,pic=off,rtc=off,acpi=off,isa-serial=on,auto-kernel-cmdline=on")
        .arg("-m")
        .arg("128M")
        .arg("-kernel")
        .arg(kernel_elf)
        .arg("-append")
        .arg("console=ttyS0")
        .arg("-netdev")
        .arg("user,id=net0,hostfwd=tcp:127.0.0.1:8080-:80")
        .arg("-device")
        .arg("virtio-net-device,netdev=net0")
        .arg("-drive")
        .arg(format!("id=blk0,file={},format=raw,if=none", blk_image.display()))
        .arg("-device")
        .arg("virtio-blk-device,drive=blk0")
        .arg("-serial")
        .arg("stdio")
        .arg("-display")
        .arg("none")
        .arg("-no-reboot")
        .arg("-nodefaults")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("failed to launch qemu-system-x86_64");

    let stdout = child.stdout.take().expect("failed to capture QEMU stdout");
    let mut reader = BufReader::new(stdout);
    let mut startup_log = Vec::new();
    let mut server_ready = false;

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
                let is_ready = trimmed.contains("[HTTP] Async HTTP/1.1 server listening");
                let is_fatal = trimmed.contains("[KERNEL PANIC]")
                    || trimmed.contains("EXCEPTION: DOUBLE FAULT")
                    || trimmed.contains("EXCEPTION: PAGE FAULT")
                    || trimmed.contains("EXCEPTION: GENERAL PROTECTION FAULT");
                startup_log.push(trimmed);
                if is_ready {
                    server_ready = true;
                    break;
                }
                if is_fatal {
                    break;
                }
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("error reading QEMU startup output: {err}");
            }
        }
    }

    if !server_ready {
        let _ = child.kill();
        let _ = child.wait();
        for l in &startup_log {
            println!("{l}");
        }
        panic!("QEMU exited before HTTP server became ready");
    }

    // Drain subsequent QEMU stdout in the background so the serial pipe never fills during the bench.
    let drain_handle = std::thread::spawn(move || {
        let mut drained = String::new();
        let _ = reader.read_to_string(&mut drained);
        drained
    });

    println!("=== QEMU Startup Log ===");
    for line in &startup_log {
        println!("{line}");
    }

    let reqs_per_thread = BENCH_TOTAL_REQUESTS / BENCH_THREADS;
    // Open the 4 persistent HTTP/1.1 worker connections one at a time so macOS libslirp's
    // listen(1) backlog never drops initial SYNs, then run all 4 threads concurrently via Barrier.
    let mut streams: Vec<TcpStream> = Vec::with_capacity(BENCH_THREADS);
    for _ in 0..BENCH_THREADS {
        let s = open_bench_stream().expect("failed to connect benchmark worker stream");
        streams.push(s);
        std::thread::sleep(Duration::from_millis(2));
    }

    let barrier = Barrier::new(BENCH_THREADS);
    let barrier_ref = &barrier;
    let bench_start = Instant::now();

    let mut latencies_us: Vec<u64> = Vec::with_capacity(BENCH_TOTAL_REQUESTS);
    let mut errors = 0usize;

    std::thread::scope(|s| {
        let handles: Vec<_> = streams
            .into_iter()
            .map(|mut stream| {
                s.spawn(move || {
                    let mut local_lat = Vec::with_capacity(reqs_per_thread);
                    let mut local_err = 0usize;
                    let mut read_buf = Vec::with_capacity(512);
                    barrier_ref.wait();

                    for i in 0..reqs_per_thread {
                        let is_last = i + 1 == reqs_per_thread;
                        let t0 = Instant::now();
                        match http_request_on_stream(&mut stream, &mut read_buf, "/", is_last) {
                            Ok(resp)
                                if resp.starts_with("HTTP/1.1 200 OK")
                                    && resp.contains("Hello from Ember async unikernel") =>
                            {
                                local_lat.push(t0.elapsed().as_micros() as u64);
                            }
                            Ok(resp) => {
                                eprintln!("unexpected HTTP response: {resp:?}");
                                local_err += 1;
                            }
                            Err(err) => {
                                eprintln!("HTTP request error: {err}");
                                local_err += 1;
                            }
                        }
                    }
                    (local_lat, local_err)
                })
            })
            .collect();

        for h in handles {
            let (l, e) = h.join().expect("benchmark worker thread panicked");
            latencies_us.extend(l);
            errors += e;
        }
    });

    let elapsed = bench_start.elapsed();
    let metrics_resp = http_get("/metrics").expect("failed to fetch /metrics after benchmark");
    let metrics_body = metrics_resp
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.trim())
        .unwrap_or(metrics_resp.trim());

    let _ = child.kill();
    let _ = child.wait();
    let drained_log = drain_handle.join().unwrap_or_default();

    latencies_us.sort_unstable();
    let succeeded = latencies_us.len();
    let p50_ms = if succeeded > 0 {
        latencies_us[succeeded / 2] as f64 / 1000.0
    } else {
        0.0
    };
    let p99_ms = if succeeded > 0 {
        latencies_us[(succeeded * 99) / 100] as f64 / 1000.0
    } else {
        0.0
    };
    let elapsed_secs = elapsed.as_secs_f64();
    let rps = if elapsed_secs > 0.0 {
        succeeded as f64 / elapsed_secs
    } else {
        0.0
    };

    let dma_zc = extract_json_u64(metrics_body, "dma_zero_copy_shares").unwrap_or(0);
    let dma_bounce = extract_json_u64(metrics_body, "dma_bounce_copies").unwrap_or(u64::MAX);

    println!("\n=== Phase 4 Benchmark Summary (QEMU microvm TCG) ===");
    println!("Requests:    {succeeded}/{BENCH_TOTAL_REQUESTS} succeeded ({errors} errors) across {BENCH_THREADS} threads");
    println!("Elapsed:     {:.2} ms", elapsed_secs * 1000.0);
    println!("Throughput:  {:.1} req/s", rps);
    println!("Latency:     p50={p50_ms:.2} ms, p99={p99_ms:.2} ms");
    println!("Metrics:     {metrics_body}");

    if errors > 0 || succeeded != BENCH_TOTAL_REQUESTS {
        let lines: Vec<_> = drained_log.lines().collect();
        eprintln!("Drained QEMU lines: {}", lines.len());
        for line in lines.iter().rev().take(25).rev() {
            eprintln!("QEMU: {line}");
        }
        eprintln!("FAIL: benchmark had {errors} errors ({succeeded}/{BENCH_TOTAL_REQUESTS})");
        std::process::exit(1);
    }
    if dma_zc == 0 || dma_bounce != 0 {
        eprintln!(
            "FAIL: expected dma_zero_copy_shares > 0 and dma_bounce_copies == 0, got ({dma_zc}, {dma_bounce})"
        );
        std::process::exit(1);
    }
    println!("PASS: 100% zero-copy DMA verified (dma_zero_copy_shares={dma_zc}, dma_bounce_copies=0)");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let elf_only = args.iter().any(|arg| arg == "--elf-only");
    let bench = args.iter().any(|arg| arg == "--bench");
    let release = bench || args.iter().any(|arg| arg == "--release");

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("failed to locate repository root");
    let kernel_dir = repo_root.join("kernel");

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build_cmd = Command::new(cargo);
    build_cmd
        .current_dir(&kernel_dir)
        .arg("build")
        .arg("--target")
        .arg("x86_64-unknown-none");
    if release {
        build_cmd.arg("--release");
    }

    let build_status = build_cmd
        .status()
        .expect("failed to run cargo build for kernel");
    if !build_status.success() {
        std::process::exit(build_status.code().unwrap_or(1));
    }

    let profile = if release { "release" } else { "debug" };
    let kernel_elf = kernel_dir
        .join("target")
        .join("x86_64-unknown-none")
        .join(profile)
        .join("ember");
    assert!(
        kernel_elf.is_file(),
        "compiled kernel ELF not found at {}",
        kernel_elf.display()
    );

    println!("Kernel ELF ready (PVH): {}", kernel_elf.display());

    if elf_only {
        return;
    }

    let blk_image = repo_root.join("target").join("virtio-blk-test.img");
    ensure_test_block_image(&blk_image);

    if bench {
        run_benchmark(&kernel_elf, &blk_image);
        return;
    }

    println!("[HOST] HTTP forwarded at http://127.0.0.1:8080/ (Ctrl+C to stop)");

    let qemu_status = Command::new(qemu_binary())
        .arg("-M")
        .arg("microvm,x-option-roms=off,pit=off,pic=off,rtc=off,acpi=off,isa-serial=on,auto-kernel-cmdline=on")
        .arg("-m")
        .arg("128M")
        .arg("-kernel")
        .arg(&kernel_elf)
        .arg("-append")
        .arg("console=ttyS0")
        .arg("-netdev")
        .arg("user,id=net0,hostfwd=tcp:127.0.0.1:8080-:80")
        .arg("-device")
        .arg("virtio-net-device,netdev=net0")
        .arg("-drive")
        .arg(format!("id=blk0,file={},format=raw,if=none", blk_image.display()))
        .arg("-device")
        .arg("virtio-blk-device,drive=blk0")
        .arg("-serial")
        .arg("stdio")
        .arg("-display")
        .arg("none")
        .arg("-no-reboot")
        .arg("-nodefaults")
        .status()
        .expect("failed to launch qemu-system-x86_64");

    if !qemu_status.success() {
        std::process::exit(qemu_status.code().unwrap_or(1));
    }
}
