# Ember

[![CI](https://github.com/Tanvay247/Ember/actions/workflows/ci.yml/badge.svg)](https://github.com/Tanvay247/Ember/actions/workflows/ci.yml)

**A tiny `1 MiB` Rust unikernel that boots on AWS Firecracker in ~24–30 ms (`11 ms` from snapshot) and runs each HTTP, WASM, or WASI request inside its own disposable microVM.**

> **`1019.7 KiB` Kernel ELF** · **`24.4–30.1 ms` Firecracker Cold Boot** · **`11.2 ms` Snapshot Clone (`5.02×`)** · **`0.00 ms` Warm-Pool Boot** · **`0` DMA Bounce Copies** · **`14/14` Clean Firecracker Exits**

Traditional containers share a massive Linux kernel, while traditional virtual machines carry a whole OS per workload. **Ember** skips both: the kernel, network stack, async HTTP/1.1 server, and WebAssembly runtime compile straight into a single `#![no_std]` Rust binary (`1019.7 KiB`). Your hypervisor loads it directly into RAM, answers a request inside hardware VM isolation, and tears the VM down cleanly when done—zero reused guest state, zero Linux userland, zero bloat.

---

## Why Ember?

- **Disposable 1-VM-per-request isolation (with optional warm pool):** Boot a fresh microVM per request and tear it down via `POST /shutdown` (`vm_exit=0`), or keep a single-use pre-warmed VM ready (`--warm-pool`) for **`0.00 ms` boot time**—still never reusing a VM across two clients.
- **Run pre-bundled functions or untrusted `.wasm` / WASI uploads (`POST /run`):** Execute both Ember `#![no_std]` guests and standard Rust `std` WASI Preview 1 binaries (`wasm32-wasip1`) inside `wasmi` with fuel caps, memory limits, Bearer auth, and `.wasm` read blocking.
- **Built from scratch in bare-metal Rust:** Custom x86_64 PVH boot trampoline, strict hardware `W^X` + unmapped stack guard page, APIC interrupts, tickless `sti; hlt` idle sleep, zero-copy VirtIO DMA (`dma_bounce_copies = 0`), cooperative async executor, and Slowloris-safe HTTP/1.1.
- **Easy to try on your laptop:** Every command and test runs locally on Apple Silicon Macs, Intel Macs, and Linux via QEMU, and switches to hardware virtualization on Linux with `--vmm firecracker`.

---

## Quick Start (Try It in 60 Seconds)

You don't need any OS-development background to run Ember.

### 1. Run on Your Laptop (macOS or Linux via QEMU)

**Install two prerequisites:**
- **Rust:** [rustup.rs](https://rustup.rs) (Ember's [`rust-toolchain.toml`](rust-toolchain.toml) configures the pinned nightly toolchain and targets automatically).
- **QEMU:** `brew install qemu` (macOS) or `sudo apt install -y qemu-system-x86` (Ubuntu/Debian).

**Run one isolated microVM for a single function call** (auto-boots, executes, prints JSON, and exits cleanly):

```sh
cargo run -- invoke hash --data "Hello from Ember!"
```

*(After the first build, pass `--no-build` so commands skip recompiling and boot straight away.)*

**Or start the local Ephemeral MicroVM Gateway** (each request gets its own isolated microVM, with Bearer auth + optional single-use warm pool + dynamic `POST /run` `.wasm`/WASI uploads):

```sh
cargo run -- serve-ephemeral --port 8080 --warm-pool 1 --auth-token dev-secret --no-build
```

In a second terminal:

```sh
# Check gateway health
curl -s http://127.0.0.1:8080/gateway/health

# Hit a warm single-use microVM
curl -i -H "Authorization: Bearer dev-secret" -X POST -d "hello ember" http://127.0.0.1:8080/fn/hash

# Upload & run a compiled Rust std WASI binary dynamically inside an isolated VM
curl -i -H "Authorization: Bearer dev-secret" \
  -H "X-Ember-Input: hello dynamic wasi" \
  --data-binary @assets/wasi-echo.wasm \
  http://127.0.0.1:8080/run

# Inspect live metrics (boots, warm hits, auth rejections, fallback kills)
curl -s http://127.0.0.1:8080/gateway/metrics
```

**Run the automated local checks:**

```sh
cargo test --workspace                  # Host CLI & no_std parser unit tests (crates/ember-parse)
cargo run -- test-invoke --no-build     # 4-case one-shot microVM lifecycle check
cargo run -- test-gateway --no-build    # 6-case gateway isolation + /shutdown 403 check
cargo run -- test-sandbox --no-build    # Auth (401), magic check (400), POST /run, warm pool, 0 zombies
cargo run -- bench                      # 200-req concurrent HTTP + zero-copy DMA + WASM/WASI benchmark
# Optional: fuzz the kernel's Ring-0 parsers locally with cargo-fuzz
cargo fuzz run --fuzz-dir fuzz fuzz_http_request -- -max_total_time=10
```

### 2. Run on Linux + AWS Firecracker (`/dev/kvm`)

On an `x86_64` Linux machine with `/dev/kvm`, `firecracker`, and a `tap0` device (`172.16.0.1/24`), switch any ephemeral command to real KVM hardware with `--vmm firecracker`:

```sh
cargo run -- invoke wasi-echo --vmm firecracker --data "hello firecracker"
cargo run -- serve-ephemeral --vmm firecracker --warm-pool 1 --no-build
cargo run -- snapshot-create --out dist/snapshot --tap tap0
cargo run -- test-snapshot --dir dist/snapshot --no-build
```

Or generate a standalone deployment bundle (`dist/`) with `cargo run -- package` and run `./dist/run-firecracker.sh`. No Linux KVM box handy? Trigger [`Firecracker KVM Benchmark`](.github/workflows/firecracker-bench.yml) directly from the GitHub Actions tab.

---

## How Ember Works

```mermaid
flowchart TB
    subgraph Host["1. Host Gateway & Control Plane (cargo-unikernel)"]
        direction LR
        CLI["invoke CLI / serve-ephemeral Gateway<br/>Bearer Auth · Concurrency Cap · POST /run"]
        POOL["Single-Use Warm Pool + Snapshot Cloner<br/>QEMU TCG (dev) / Firecracker KVM (prod)"]
        CLI --> POOL
    end

    subgraph Boot["2. Direct MicroVM Boot & Hardware Isolation"]
        direction LR
        PVH["PVH x86_64 ELF (1019.7 KiB)<br/>No BIOS · Direct jump to 0x100000"]
        MEM["Hardware W^X (NX + CR0.WP)<br/>4 KiB Stack Guard Page (#PF IST)"]
        CLK["Zero-Wait kvm-pvclock TSC<br/>(2300 ticks/us on CI KVM)"]
        PVH --> MEM --> CLK
    end

    subgraph Net["3. Zero-Copy Networking & Tickless Async Kernel"]
        direction LR
        DMA["VirtIO-MMIO + 68 KiB PacketPool<br/>(0 DMA bounce copies) + virtio-rng"]
        SLP["LAPIC/IOAPIC IRQs + Tickless sti;hlt<br/>(99.3% halted when idle)"]
        HTTP["Custom Intrusive Async Executor<br/>4 HTTP/1.1 Workers + Slowloris Timeouts"]
        DMA --> SLP --> HTTP
    end

    subgraph Wasm["4. Sandboxed WASM / WASI & Clean Exit"]
        direction LR
        FS["EMBERFS1 Read-Only InitFS<br/>(/user.wasm only on POST /run)"]
        SANDBOX["wasmi 2.0 + Fuel/Memory Caps<br/>Ember Host ABI + wasi_snapshot_preview1"]
        EXIT["POST /shutdown -> i8042 / Triple Fault<br/>Clean vm_exit=0 (0 zombie VMs)"]
        FS --> SANDBOX --> EXIT
    end

    Host --> Boot --> Net --> Wasm
```

1. **Direct PVH Boot & Isolation:** Instead of booting GRUB/BIOS, the hypervisor drops Ember's `1019.7 KiB` ELF straight into memory at `0x100000`. Ember sets up 4 KiB page tables with strict `W^X` (no writable code, no executable heap) plus an unmapped stack guard page so overflows fault cleanly.
2. **Zero-Copy Networking & Tickless Sleep:** Pre-allocated, cache-line-aligned `68 KiB` DMA ring buffers hand packets straight between VirtIO hardware and `smoltcp` with **zero bounce copies**. When idle, Ember drops into `sti; hlt` sleep (`~1%` host CPU) and wakes in microseconds on VirtIO interrupts.
3. **Sandboxed Execution & Instant Reset:** Requests run inside `wasmi` under strict fuel and RAM limits (`128 KiB` for native Ember guests, `512 KiB` for WASI `std`). Ephemeral requests exit immediately afterward with `vm_exit=0`.

---

## Verified Benchmarks (Ember `v1.4.0`)

Measured with **Ember `v1.4.0`** running on the **AWS Firecracker `v1.18.0`** VMM (`ubuntu-24.04` `x86_64` `/dev/kvm`, `1 vCPU`, `128 MiB` RAM) via [`.github/workflows/firecracker-bench.yml`](.github/workflows/firecracker-bench.yml), alongside local **QEMU `microvm` TCG**:

| Metric / Verification | Ember `v1.4.0` on Firecracker KVM | Ember `v1.4.0` on QEMU TCG | Notes |
| :--- | :---: | :---: | :--- |
| **Kernel ELF Size** | **`1019.7 KiB`** (`< 1 MiB`) | **`1019.7 KiB`** | Single PVH ELF (`199p R+X` `.text`) + `69.5 KiB` `initfs.img` (`7` files) |
| **Guest Cold Boot (`boot_ready_us`)** | **`24.41–30.13 ms`** | **`9.566 ms`** | Warm-TAP wall-clock `51.47–70.87 ms`; `2300 ticks/us` via `kvm-pvclock` |
| **Snapshot Restore (`test-snapshot`)** | **`11.20–11.60 ms` (`5.02×` faster)** | — | `3.25–3.51 ms` `PUT /snapshot/load` (`14.4 KiB` `vmstate.snap` + `128 MiB` CoW `mem.snap` from `57.25 ms` cold); `virtio-rng` divergence & CoW `reqs=6 == 6` PASS |
| **Dynamic `POST /run` (`test-sandbox`)** | **`94.04 ms`** (`hash`) / **`95.57 ms`** (`wasi`) | **`101.40 ms`** / **`131.83 ms`** | `boot=54.60 ms` (Firecracker); uploads raw `.wasm` / `60.2 KiB` Rust `std` WASI; enforces `401` auth & `400` bad magic |
| **Single-Use Warm Pool Hit** | **`0.00 ms` boot / `39.16 ms` total** | **`0.00 ms` / `69.07 ms`** | `X-Ember-Warm-Hit: true` on `POST /fn/hash`; fresh replacement booted asynchronously |
| **WASM Lazy Compile (`wasm_compile_us`)** | **`1.660 ms`** | `29.16 ms` | Compiled once on first call and cached (`wasi-echo` + native guests) |
| **Throughput (`GET /` · `GET /wasm`)** | **`1,104.45 req/s` · `524.27 req/s`** | **`10,535.5 req/s`** | Firecracker `wrk -t4 -c4 -d5s` (`p50=3.60 ms`, `p99=3.92 ms` static; `p50=7.61 ms` WASM), `0` errors |
| **Zero-Copy DMA & Lifecycle** | **`0` bounce copies / `14/14` clean exits** | **`0` bounce copies / `0` timeouts** | `16,615` DMA shares, `0` HTTP timeouts (`8,217` reqs), `0` fallback kills, `0` zombies |

---

## Real Hypervisor Bugs We Caught & Fixed

Bringing up a custom kernel on **real AWS Firecracker `/dev/kvm`** (not just QEMU) surfaced six gnarly systems bugs:

1. **Firecracker enters 32-bit PVH boot with `ESP = 0`** ([`kernel/src/boot.rs`](kernel/src/boot.rs), [`kernel/linker.ld`](kernel/linker.ld)): QEMU masks this by leaving a non-zero stack pointer, while Firecracker strictly sets `ESP = 0`—causing the first `push`/`retf` to wrap to `0xfffffff8` MMIO space and triple-fault silently. Fixed by initializing `BOOT_STACK` before the 64-bit far jump and 8-byte aligning `__bss_end`.
2. **Firecracker `no_rx_avail_buffer` silent packet drops** ([`kernel/src/packet_pool.rs`](kernel/src/packet_pool.rs)): Without `VIRTIO_NET_F_MRG_RXBUF`, Firecracker's TAP device refuses any RX descriptor under `65,562` bytes. Sized RX DMA slots to `68 KiB` (`69,632 B`) and zeroed only TX pools + RX header cache lines instead of `2.2 MiB` of slack to keep QEMU TCG cold-start under `10 ms` (`9.566 ms`).
3. **Partial TCP/UDP checksums from Linux TAP** ([`kernel/src/net.rs`](kernel/src/net.rs)): `TUN_F_CSUM` delivers packets flagged `VIRTIO_NET_HDR_F_NEEDS_CSUM` with only pseudo-header partial sums, which `smoltcp` quietly dropped; added `complete_virtio_partial_checksum()` to finalize checksums in place.
4. **Slow guest clocks under KVM** ([`kernel/src/time.rs`](kernel/src/time.rs)): Firecracker omitted CPUID frequency leaves, making our `1000 ticks/us` fallback over-report boot times by `2.3×`+; added a zero-wait read of `MSR_KVM_SYSTEM_TIME_NEW` (`2300 ticks/us`, `source=kvm-pvclock`) and disabled it cleanly right after.
5. **Slowloris worker starvation** ([`kernel/src/net.rs`](kernel/src/net.rs), [`kernel/src/http.rs`](kernel/src/http.rs)): 4 stalled partial HTTP requests could pin all 4 async workers forever; added waker-driven socket deadlines returning `408 Request Timeout` (`305.9 ms`) and silent idle keep-alive cleanup (`601.2 ms`) without breaking `sti; hlt` sleep.
6. **Asynchronous `i8042` vs. triple-fault shutdown race (`exit=1`)** ([`kernel/src/power.rs`](kernel/src/power.rs), [`kernel/src/time.rs`](kernel/src/time.rs)): Writing `0xFE` to port `0x64` wakes Firecracker's main epoll thread asynchronously while vCPU 0 keeps running; our old `10,000`-spin delay occasionally let vCPU 0 outrun VMM teardown under CI load and hit `lidt(0); int3` (`KVM_EXIT_SHUTDOWN -> exit 1`). Added a KVM-aware TSC grace window (up to `200 ms`) while keeping QEMU's fast `20–25 ms` exit.

---

## Reference & Deep Dives

<details>
<summary><strong>Project Folder Structure</strong> — Where kernel, guest WASM modules, assets, and CLI live</summary>

```text
.
├── Cargo.toml                  # Workspace config for cargo-unikernel & ember-parse (excludes kernel, guests, fuzz)
├── rust-toolchain.toml         # Pins nightly toolchain + x86_64-unknown-none, wasm32-unknown-unknown, wasm32-wasip1
├── crates/ember-parse/         # Pure #![no_std] Ring-0 parsers (HTTP/1.1, EMBERFS1, cmdline, WASM/asset guards)
├── fuzz/                       # libFuzzer harnesses (fuzz_http_request, fuzz_initfs_image, fuzz_cmdline_config, fuzz_wasm_guard)
├── assets/                     # Static runtime & compiled WASM/WASI files packed into EMBERFS1 (initfs.img)
│   ├── about.txt, config.json, index.html
│   └── handler.wasm, hash.wasm, config.wasm, wasi-echo.wasm
├── guests/
│   ├── hello-wasm/             # #![no_std] WASM guest SDK (query, POST nonce/echo, trap)
│   ├── hash-wasm/              # #![no_std] FNV-1a 64-bit hash, word count & random token guest
│   ├── config-wasm/            # #![no_std] asset & query inspector (verifies .wasm read isolation)
│   └── wasi-echo/              # Standard Rust std WASI Preview 1 guest (wasm32-wasip1)
├── kernel/
│   ├── linker.ld               # PVH ELF layout at 0x100000 (PT_LOAD + XEN_ELFNOTE_PHYS32_ENTRY PT_NOTE)
│   └── src/
│       ├── boot.rs, pvh.rs     # PVH trampoline, stack guard page setup, hvm_start_info & cmdline parser
│       ├── gdt.rs, interrupts.rs, apic.rs  # GDT/TSS/IST stacks, IDT, xAPIC LAPIC + IOAPIC IRQ routing
│       ├── memory.rs, allocator.rs         # W^X page tables, PvhFrameAllocator, 4 MiB HybridAllocator
│       ├── virtio.rs, packet_pool.rs, rng.rs, initfs.rs  # StrictMmioTransport, 68 KiB DMA pool, virtio-rng, EMBERFS1
│       ├── net.rs, http.rs, wasm.rs        # smoltcp zero-copy driver, 4-worker HTTP/1.1, wasmi + WASI shim
│       ├── time.rs, executor.rs, power.rs, config.rs, serial.rs, main.rs
└── tools/cargo-unikernel/      # Zero-dependency host CLI, ephemeral runner, warm-pool gateway & snapshot driver
```

</details>

<details>
<summary><strong>Full CLI & HTTP Endpoint Reference</strong> — All subcommands, flags, and routes</summary>

**Host CLI (`cargo run -- <command>`):**
- `build [--release] [--selftest]` / `build-guest` — Compile kernel PVH ELF or all 4 WASM/WASI guests
- `run [--release] [--selftest] [--allow-shutdown] [--port 8080] [--guest-ip cidr] [--guest-gw ip] [--guest-port p]` — Boot interactive QEMU microVM
- `bench [--selftest] [--no-guest-build] [--port 8080] [--requests 200] [--concurrency 4]` — Run concurrent HTTP + WASM/WASI + zero-copy DMA benchmark
- `package [--out dist] ...` — Build Firecracker + OCI deployment bundle (`ember.elf`, `initfs.img`, `firecracker.json`, `run-firecracker.sh`, `Containerfile`)
- `invoke [<fn_name> | --list] [-d|--data <text>] [-q|--query <k=v>] [--vmm qemu|firecracker] [--no-build]` — Run one function in a disposable microVM
- `serve-ephemeral [--port 8080] [--warm-pool N] [--auth-token tok] [--max-concurrency N] [--vmm qemu|firecracker]` — Run the 1-VM-per-request HTTP gateway (`POST /run`, `/fn/*`, `/wasm*`)
- `snapshot-create [--out dist/snapshot] [--tap tap0]` — Boot Firecracker, pause via Unix socket API, and emit `vmstate.snap` + `mem.snap`
- Verification suites: `test-guard-page`, `test-wx`, `test-idle`, `test-config`, `test-shutdown`, `test-timeouts`, `test-invoke`, `test-gateway`, `test-sandbox`, `test-snapshot`

**Guest HTTP Endpoints (on port `80` inside the microVM):**
- `GET /`, `GET /health` — Zero-allocation static status checks
- `GET /random` — Live 16-byte hardware entropy (`virtio-rng` with `RDRAND` fallback)
- `GET /fn`, `GET|POST /fn/<name>` — Multi-function WASM/WASI registry & execution (`handler`, `hash`, `config`, `wasi-echo`, or `user` under `POST /run`)
- `GET|POST /wasm`, `GET /wasm/trap` — Backward-compatible `/handler.wasm` routes & fuel-trap test (`429`)
- `GET /static/<file>` — Assets served directly from in-memory `EMBERFS1`
- `GET /metrics`, `GET /metrics/prometheus` — Live JSON & Prometheus telemetry
- `POST /shutdown` — `403 Forbidden` unless booted with `ember.shutdown=1`; triggers graceful microVM exit

</details>

<details>
<summary><strong>Build Roadmap (Phases 1–16 Completed & Verified)</strong></summary>

- [x] **Phases 1–5 (Core Unikernel & Runtime):** x86_64 ring-0 core, PVH direct boot, VirtIO-MMIO, zero-copy `smoltcp` networking (`dma_bounce_copies == 0`), 4 MiB slab+fallback heap, intrusive async executor, `EMBERFS1` initfs, Prometheus metrics, `cargo-unikernel` CLI & `dist/` packager.
- [x] **Phases 6–8 (Sub-10ms Hardening):** Gated `selftest` diagnostics, unmapped boot stack guard page (`test-guard-page`), hardware `W^X` (`EFER.NXE` + `CR0.WP`, `test-wx`), embedded `wasmi 2.0` sandbox, and size/boot optimizations (`< 1 MiB` ELF, `< 10 ms` TCG cold-start).
- [x] **Phases 9–12 (APIC, Idle Sleep, Entropy & Multi-Function WASM):** xAPIC LAPIC/IOAPIC IRQs, tickless `sti; hlt` sleep (`99.3%` halted), dynamic PVH cmdline networking (`test-config`), `i8042` + `panic=1` microVM exit (`test-shutdown`), zero-bounce `virtio-rng` + `RDRAND`, and dynamic `*.wasm` discovery (`/fn/<name>`).
- [x] **Phase 13 (Ephemeral Runner, Gateway & Firecracker Backend):** `invoke`, `serve-ephemeral`, and `--vmm qemu|firecracker` verified across macOS QEMU & Linux/KVM Firecracker.
- [x] **Stage 6A & Phase 14 (KVM Clock, Timeouts, Host ABI & WASI):** Zero-wait `kvm-pvclock` (`2300 ticks/us`), Slowloris `408` + idle timeouts (`test-timeouts`), `ember_read_asset` / `ember_query_param`, and zero-crate `wasi_snapshot_preview1` (`guests/wasi-echo` on `wasm32-wasip1`).
- [x] **Phase 15 (Firecracker Snapshot & Restore):** Zero-dependency Unix socket API client, `snapshot-create`, and `test-snapshot` (`5.02×` speedup to `11.20–11.60 ms` clone ready, verified `virtio-rng` divergence & CoW memory isolation).
- [x] **Phase 16 (Dynamic `.wasm`/WASI Sandbox & Hardened Gateway):** Arbitrary `POST /run` `.wasm`/WASI uploads (`/user.wasm` isolation, `512 KiB` cap, magic check), single-use `--warm-pool`, constant-time Bearer auth (`--auth-token` / `EMBER_AUTH_TOKEN`), `--max-concurrency` guard, zero-zombie `SIGINT`/`SIGTERM` teardown, KVM `i8042` shutdown race fix, and `test-sandbox` verified on QEMU TCG & AWS Firecracker KVM (`14/14` clean exits).
- [x] **Phase 17 (Automatic Push/PR CI & Ring-0 Parser Fuzzing):** Extracted single-source `#![no_std]` parsers into [`crates/ember-parse`](crates/ember-parse), wired `kernel/` directly to them, added 4 `libFuzzer` harnesses under [`fuzz/`](fuzz), and added push/PR CI + 10s fuzz smoke checks in [`.github/workflows/ci.yml`](.github/workflows/ci.yml).
- [ ] **Next Milestone:** OCI container push integration for `dist/Containerfile`.

</details>

---

If you're curious about bare-metal Rust, VirtIO drivers, or how microVM serverless platforms work under the hood, every piece—from [`linker.ld`](kernel/linker.ld) and page tables to the gateway CLI—lives in small, readable Rust files here. Issues, ideas, and PRs are always welcome!
