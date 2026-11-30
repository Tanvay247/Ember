# Ember

## What is Ember?

**Ember** is a **Rust-native, single-address-space microVM cloud runtime (unikernel)** built from scratch for `x86_64` virtual machines, targeting **Firecracker** (Linux/KVM) and **QEMU `microvm`** (locally on macOS).

Unlike a general-purpose desktop OS, a **unikernel** compiles the kernel and runtime directly into one minimal, single-address-space executable (`#![no_std]`, `#![no_main]`) with no user-space process switching overhead, no BIOS firmware, and no legacy PC hardware baggage. Hypervisors boot Ember directly via the **x86/HVM Direct Boot (PVH) ELF ABI** (a lightweight startup protocol where the hypervisor loads the kernel ELF straight into memory at `0x100000` and jumps directly to our entry point).

---

## Why Rust for a MicroVM Unikernel?

* **Memory safety in ring 0:** Everything runs in one privileged address space (**ring 0** — full CPU hardware privilege), so Rust's compile-time borrow checker is our primary safety boundary.
* **No garbage collector:** Zero runtime stop-the-world pauses, keeping microVM latency predictable.
* **Tiny footprint & direct hardware access:** Building with `#![no_std]` (no OS standard library) lets us write compact bare-metal drivers and page tables directly.
* **Safe concurrency primitives:** `spin`, atomics, and interrupt-safe wrappers make low-level hardware synchronization explicit.

---

## What Works Right Now (Verified)

* **PVH Direct Boot ELF (`XEN_ELFNOTE_PHYS32_ENTRY`):** Custom linker script (`kernel/linker.ld`) emits a `PT_NOTE` program header pointing to `_pvh_start` at physical address `0x100000` (1 MiB). The 32-to-64-bit bootstrap trampoline zeroes `.bss`, builds 2 MiB-page identity-mapped tables for the first 4 GiB (covering RAM and high MMIO addresses like `0xfeb00e00`), enables Long Mode, and calls `kernel_main(start_info_addr)`.
* **PVH `hvm_start_info` Parsing:** Validates the hypervisor boot magic (`0x336ec578`) and version, reads the injected kernel command line (`console=ttyS0 virtio_mmio.device=...`), and parses the physical RAM map while protecting PVH metadata from allocation.
* **CPU Tables, APIC/IOAPIC Hardware Interrupts, Strict W^X & Guard Page (`EFER.NXE` + `CR0.WP`):** Loads a kernel **GDT** (*Global Descriptor Table* — defines kernel code/data segments), **TSS** (*Task State Segment* — holds separate 20 KiB emergency IST stacks for double faults and page faults), and **IDT** (*Interrupt Descriptor Table* — routes CPU traps/faults plus hardware IRQs on vectors `0x30` `virtio-net`, `0x31` tickless one-shot LAPIC timer, and `0xFF` spurious). [`kernel/src/apic.rs`](file:///Users/tanvayturankar/Desktop/Ember/kernel/src/apic.rs) configures the xAPIC Local APIC (`0xfee0_0000`) and IOAPIC (`0xfec0_0000`) so `virtio-net` GSIs deliver lock-free interrupts (`InterruptStatus`/`InterruptACK` + LAPIC EOI) without holding kernel spinlocks. At early boot, [`kernel/src/memory.rs`](file:///Users/tanvayturankar/Desktop/Ember/kernel/src/memory.rs) enables `IA32_EFER.NXE` and `CR0.WP`, splits kernel 2 MiB huge pages into 4 KiB PTEs, and enforces **W^X** (*Write XOR Execute*): `.text` (`R+X`), `.rodata`/`.got`/`.note.Xen` (`R+NX`), `.data`/`.bss`/4 MiB heap (`R+W+NX`), plus an unmapped 4 KiB boot stack **guard page** so stack overflows and W^X violations trap cleanly onto the `#PF` IST stack.
* **Serial Console, TX Flush & `panic=1` / Graceful MicroVM Reset (`reboot=k`):** Interrupt-safe `print!` / `println!` over `COM1` (`0x3F8`) with bounded UART TX flush (`serial::flush()`), a re-entrancy-guarded `#[panic_handler]` that honors `panic=1` auto-exit, and [`kernel/src/power.rs`](file:///Users/tanvayturankar/Desktop/Ember/kernel/src/power.rs) (`i8042` `0x64 <- 0xFE` reset pulse + 0-limit `lidt` triple-fault fallback) so Firecracker and QEMU `-M microvm -no-reboot` exit cleanly with code `0`.
* **Physical Frame Allocator, Paging & 4 MiB Hybrid Slab+Fallback Heap:** `PvhFrameAllocator` allocates contiguous 4 KiB physical frames safely above low memory (< 1 MiB), `__kernel_end`, and PVH metadata; `OffsetPageTable` maps a 4 MiB heap at `0x4444_4444_0000` backed by `HybridAllocator` (fast fixed-size `16..=2048`-byte **slab** free-lists — pre-sliced object buckets for small allocations — paired with `linked_list_allocator::Heap` fallback and lock-free `allocator::stats()` telemetry).
* **VirtIO-MMIO Discovery, Zero-Copy DMA & Hardware Entropy (`VirtIONetRaw`, `virtio-blk`, `virtio-rng`):** Parses `virtio_mmio.device=...` entries from the PVH command line, probes each MMIO device via `virtio-drivers`, and tracks **DMA** (*Direct Memory Access* — hardware reading/writing RAM directly without the CPU copying bytes) stats (`virtio::dma_stats()`). Network I/O runs over **`VirtIONetRaw`** backed by a 64-byte cache-line-aligned **`PacketPool`** (`32 RX + 32 TX` 2048-byte ring slots in 128 KiB of contiguous `< 4 GiB` identity-mapped RAM), so **every network packet uses zero-copy DMA (`dma_bounce_copies == 0`)** without temporary bounce buffers. `virtio-blk` checks the `EMBERFS1` header on sector `0` at boot, while [`kernel/src/rng.rs`](file:///Users/tanvayturankar/Desktop/Ember/kernel/src/rng.rs) drives `virtio-rng` (`DeviceType::EntropySource`) via a pinned identity-mapped 4 KiB DMA page (zero bounce copies) with automatic hardware `RDRAND` fallback.
* **Read-Only `initfs` (`EMBERFS1`) Block Filesystem:** At boot, [`kernel/src/initfs.rs`](file:///Users/tanvayturankar/Desktop/Ember/kernel/src/initfs.rs) reads an immutable flat filesystem (`EMBERFS1` — 512-byte superblock, up to 16 64-byte directory entries, and sector-aligned payloads) from `virtio-blk` into RAM once so `GET /static/<filename>` serves assets with zero disk I/O per request.
* **Embedded `#![no_std]` WebAssembly (`wasmi` 2.0) Workload Runner & Rust Guest SDK:** [`kernel/src/wasm.rs`](file:///Users/tanvayturankar/Desktop/Ember/kernel/src/wasm.rs) checks the `/handler.wasm` magic/version header (`\0asm\x01\0\0\0`) in microseconds at boot and lazily compiles the module once on the first WASM request (`wasmi` `2.0` with `prefer-btree-collections`, `validate`, and `portable-dispatch`), keeping sub-10 ms HTTP cold-starts while wiring Ember's `"ember"` host imports (`ember_uptime_ms`, `ember_log`, `ember_random_bytes`) and executing requests with **fuel metering** and a `128 KiB` `ResourceLimiter`.
* **Dynamic PVH Command-Line Config & `smoltcp` Networking:** [`kernel/src/config.rs`](file:///Users/tanvayturankar/Desktop/Ember/kernel/src/config.rs) parses standard Firecracker/Linux `ip=<client>::<gw>:<netmask>::eth0:off` plus `ember.ip=`, `ember.gw=`, and `ember.port=` flags from the PVH command line (defaulting to `10.0.2.15/24`, `10.0.2.2`, port `80`). `ZeroCopyNetDriver` connects `VirtIONetRaw` + `PacketPool` straight into `smoltcp`, pre-posts all 32 RX DMA slots, reclaims completed TX slots lock-free, tracks RX/TX packet & byte counters (`net::stats()`), and verifies 3/3 live ICMP echo replies with `dma_bounce_copies == 0`.
* **Cooperative `async/await` Executor, Tickless `sti; hlt` Idle Sleep & Monotonic Timer:** Implements a custom zero-allocation-on-wake intrusive FIFO executor (`Task` nodes linked directly via `RawWakerVTable` and `NonNull<Task>`, with zero external async crates) paired with an `_rdtsc()` monotonic clock (`time::sleep_ms`, `time::poll_timers`, and `executor::yield_now`). After a short adaptive spin window (`64` turns), idle loops arm the tickless one-shot LAPIC timer from `min(time::next_timer_delay_us(), net::poll_delay_us())`, re-check pending IRQs/tasks with `IF=0`, and enter atomic `sti; hlt` sleep (`idle_halts`, `idle_halt_us`) — dropping idle QEMU CPU usage to `< 1%` while keeping burst HTTP throughput at `~12k req/s`.
* **Observable Async HTTP/1.1 Server (Keep-Alive, WASM GET/POST, Random, Static Assets, Shutdown & Prometheus):** Logs exact boot-to-ready timing (`[BOOT] Cold-start ready in ...ms`) and runs 4 concurrent async workers on the configured HTTP port. Supports `Connection: keep-alive` and `Connection: close`, zero-allocation static `GET /` and `GET /health` routes, `GET /random` (16-byte hardware RNG hex JSON), `GET /wasm` (with optional `?a=&b=`), `POST /wasm` (passes up to 4 KiB request bodies into guest linear memory and returns guest JSON with hardware `"nonce"` and `X-Wasm-Fuel`), `GET /wasm/trap` (fuel exhaustion containment demo), `GET /static/<filename>`, `POST /shutdown` (`403 Forbidden` by default unless `ember.shutdown=1` is passed), `X-Request-Id` tracing on dynamic responses, `GET /metrics` (JSON including `rng_source`, `rng_bytes_generated`, `ip`, `gateway`, `http_port`, `allow_shutdown`, and `panic_reboot`), and `GET /metrics/prometheus` (`text/plain; version=0.0.4`).
* **`cargo-unikernel` CLI & Firecracker Deployment Bundle (`tools/cargo-unikernel`):** Zero-dependency host CLI supporting `build`, `build-guest`, `run`, `bench`, `package`, `test-guard-page`, `test-wx`, `test-idle`, `test-config`, and `test-shutdown`. Automatically compiles `guests/hello-wasm`, packs `assets/` into `EMBERFS1` (`initfs.img`), boots QEMU `-M microvm` with `virtio-rng-device` (plus `--guest-ip`, `--guest-gw`, `--guest-port`, and `--allow-shutdown`), verifies tickless `sti; hlt` idle residency, dynamic PVH networking, hardware entropy, and `POST /shutdown`/`panic=1` self-exit, benchmarks 200 concurrent HTTP/1.1 requests + WASM routes, and packages `dist/` (`ember.elf`, `initfs.img`, `firecracker.json` with `172.16.0.2/24` TAP config + `"entropy": {}`, `run-firecracker.sh`, `Containerfile`, `bundle-manifest.json`).

---

## Project Folder Structure

```text
.
├── Cargo.toml                  # Workspace config for cargo-unikernel (excludes kernel & guests)
├── rust-toolchain.toml         # Pins nightly-2026-05-22, x86_64-unknown-none, and wasm32-unknown-unknown
├── assets/                     # Static runtime & WASM files packed into EMBERFS1 (initfs.img)
│   ├── about.txt               # Short plain-text runtime description
│   ├── config.json             # Sample service configuration JSON
│   ├── handler.wasm            # Compiled wasm32 Rust guest binary (built by cargo run -- build-guest)
│   └── index.html              # Minimal HTML status page
├── guests/
│   └── hello-wasm/             # Standalone #![no_std] Rust-to-WASM serverless guest SDK example
│       ├── .cargo/config.toml  # Sets wasm32-unknown-unknown target and 16 KiB stack size
│       ├── Cargo.toml          # cdylib config with Opt-z, LTO, and strip=true
│       └── src/lib.rs          # Declares ember host imports & exports add/handle_request/handle_post/spin_forever
├── kernel/
│   ├── .cargo/config.toml      # Sets x86_64-unknown-none, static relocation, and linker.ld
│   ├── Cargo.toml              # Kernel dependencies (uart_16550, x86_64, lazy_static, spin, linked_list_allocator, virtio-drivers, smoltcp, wasmi)
│   ├── build.rs                # Re-links kernel whenever linker.ld changes
│   ├── linker.ld               # Links PVH ELF at 0x100000 with explicit PT_LOAD and PT_NOTE headers
│   └── src/
│       ├── apic.rs             # xAPIC Local APIC, tickless one-shot timer, EOI, and IOAPIC GSI redirection driver
│       ├── boot.rs             # XEN_ELFNOTE_PHYS32_ENTRY note, 4 KiB guard + 512 KiB stack, and 32->64-bit trampoline
│       ├── config.rs           # Dynamic PVH cmdline parser (ip=..., ember.ip/gw/port/shutdown, reboot=k, panic=1)
│       ├── power.rs            # MicroVM clean exit (UART flush, LAPIC timer stop, i8042 reset + triple-fault fallback)
│       ├── pvh.rs              # PVH hvm_start_info, cmdline, and memory map parser
│       ├── main.rs             # kernel_main(start_info_addr), boot checks, initfs/wasm/apic init, panic handler
│       ├── gdt.rs              # GDT, TSS, 16-byte aligned IST stacks (double fault + page fault), and segment reloads
│       ├── interrupts.rs       # IDT handlers for faults and lock-free virtio-net/timer/spurious hardware IRQs
│       ├── memory.rs           # OffsetPageTable setup, 2 MiB huge-page split, PvhFrameAllocator & DMA allocator
│       ├── allocator.rs        # 4 MiB HybridAllocator (16..=2048 B slabs + linked-list fallback) and stats()
│       ├── packet_pool.rs      # Cache-line-aligned 128 KiB DMA PacketPool (32 RX + 32 TX 2048 B slots)
│       ├── virtio.rs           # VirtIO-MMIO cmdline parser, EmberHal DMA stats, VirtIONetRaw, virtio-blk & virtio-rng init
│       ├── rng.rs              # Hardware entropy subsystem (virtio-rng zero-copy DMA page + RDRAND fallback)
│       ├── initfs.rs           # Read-only EMBERFS1 filesystem mounted once at boot from virtio-blk
│       ├── wasm.rs             # Embedded wasmi 2.0 sandbox (fuel metering, 128 KiB ResourceLimiter, ember_random_bytes)
│       ├── net.rs              # ZeroCopyNetDriver (VirtIONetRaw + PacketPool -> smoltcp), NetStats, AsyncTcpSocket
│       ├── http.rs             # 4-worker async HTTP/1.1 server (/, /health, /random, /wasm, /wasm/trap, /shutdown, /metrics, /static/*)
│       ├── time.rs             # Monotonic TSC clock (CPUID/fallback), timer queue, and sleep_ms future
│       ├── executor.rs         # Custom intrusive FIFO async/await executor (run_until_complete & run_forever_with)
│       └── serial.rs           # Interrupt-safe COM1 (0x3F8) print! / println! macros
└── tools/
    └── cargo-unikernel/
        ├── Cargo.toml          # Zero-dependency host CLI crate
        └── src/main.rs         # build, run, bench, and package (EMBERFS1 + Firecracker + OCI bundle) commands
```

---

## How to Run Ember

### Prerequisites

* **Rust (`rustup`):** `rust-toolchain.toml` automatically selects `nightly-2026-05-22` with `x86_64-unknown-none` and `llvm-tools-preview`.
* **QEMU:** Install `qemu-system-x86_64` (e.g., `brew install qemu` on macOS).

### Commands

Run from the repository root:

* **Build and boot in QEMU `-M microvm` (fast production boot by default; packs `assets/` into `target/initfs.img`):**
  ```sh
  cargo run -- run
  # or simply:
  cargo run
  ```
* **Compile only the PVH kernel ELF and verify `PT_NOTE` (`--release` / `--selftest` optional):**
  ```sh
  cargo run -- build --release
  ```
* **Run the automated 4-thread HTTP/1.1 zero-copy benchmark + `initfs` + Prometheus checks:**
  ```sh
  # Fast production build (< 9 ms cold start on QEMU TCG, < 1 MiB ELF)
  cargo run -- bench

  # Full self-test build (adds int3, heap/slab tests, 3x ICMP ping, and 50 ms async timer checks)
  cargo run -- bench --selftest
  ```
  > *Fast Boot vs. `--selftest`:* By default (`production` mode), Ember skips synthetic startup traps, heap allocation smoke loops, ICMP ping waits, and timer tests so HTTP traffic starts in **< 9 ms**. Pass `--selftest` to `build`, `run`, `bench`, or `package` to enable Cargo's `selftest` feature and run all boot diagnostics.
  > *Note on macOS vs. Linux:* On Apple Silicon macOS, QEMU runs `x86_64` code under **TCG** (pure software CPU emulation), while **Firecracker** on Linux runs natively on hardware via **KVM** (*Kernel-based Virtual Machine* — direct hardware virtualization).
* **Compile only the Rust WASM guest into `assets/handler.wasm`:**
  ```sh
  cargo run -- build-guest
  ```
* **Verify boot stack guard-page protection (`guard-page-test` feature):**
  ```sh
  cargo run -- test-guard-page
  ```
* **Verify hardware W^X enforcement (read-only `.rodata` write fault + non-executable heap fault):**
  ```sh
  cargo run -- test-wx
  ```
* **Verify tickless `sti; hlt` idle CPU sleep and instant VirtIO-Net IRQ wakeup:**
  ```sh
  cargo run -- test-idle
  ```
* **Verify dynamic PVH cmdline IP/gateway/port configuration (`10.10.0.42/24`, gw `10.10.0.1`, port `8088`):**
  ```sh
  cargo run -- test-config
  ```
  You can also pass custom network flags directly to `run` or `package`:
  ```sh
  cargo run -- run --guest-ip 10.10.0.42/24 --guest-gw 10.10.0.1 --guest-port 8088 --port 8098
  ```
* **Verify graceful `POST /shutdown`, default `403` protection, and `panic=1` auto-exit:**
  ```sh
  cargo run -- test-shutdown
  ```
  You can also enable `POST /shutdown` during interactive `run`:
  ```sh
  cargo run -- run --allow-shutdown
  curl -i -X POST http://127.0.0.1:8080/shutdown
  ```
* **Package a production Firecracker + OCI deployment bundle into `dist/`:**
  ```sh
  cargo run -- package
  ```
  This builds the WASM guest, creates `dist/ember.elf`, `dist/initfs.img` (`EMBERFS1`), `dist/firecracker.json` (with `ip=172.16.0.2::172.16.0.1:255.255.255.0::eth0:off ember.port=80`), `dist/run-firecracker.sh` (`tap0` configured at `172.16.0.1/24`), `dist/Containerfile`, and `dist/bundle-manifest.json`.
  On a Linux host with KVM + Firecracker installed:
  ```sh
  ./dist/run-firecracker.sh
  # From host: curl -i http://172.16.0.2/health
  ```
* **Type-check all crates standalone (guest + all kernel feature modes):**
  ```sh
  cd guests/hello-wasm && cargo check
  cd kernel && cargo check
  cd kernel && cargo check --features selftest
  cd kernel && cargo check --features guard-page-test
  cd kernel && cargo check --features wx-test
  cd kernel && cargo check --features panic-test
  ```
* **Test HTTP & Rust-WASM endpoints from another terminal while QEMU is running:**
  ```sh
  curl -i http://127.0.0.1:8080/
  curl -i http://127.0.0.1:8080/health
  curl -i http://127.0.0.1:8080/random
  curl -i http://127.0.0.1:8080/metrics
  curl -i http://127.0.0.1:8080/metrics/prometheus
  curl -i "http://127.0.0.1:8080/wasm?a=19&b=23"
  curl -i -X POST -d "hello ember cloud" http://127.0.0.1:8080/wasm
  curl -i http://127.0.0.1:8080/wasm/trap
  curl -i http://127.0.0.1:8080/static/index.html
  curl -i http://127.0.0.1:8080/static/config.json
  ```

> **Exiting QEMU:** Ember puts the vCPU to sleep (`hlt`) after running its startup checks. Press **`Ctrl+C`** in your terminal to stop QEMU.

---

## Phase 8B Before / After Optimization Results (QEMU `microvm` TCG)

| Metric | Phase 8A Baseline | Phase 8B Optimized | Change |
| :--- | :---: | :---: | :---: |
| **`ember.elf` Size** | `2255.6 KiB` | `963.3 KiB` | **-57.3%** (sub-1 MiB) |
| **Executable `.text` Pages** | `287` pages (`R+X`) | `186` pages (`R+X`) | **-35.2%** (`-101` pages) |
| **Production Cold-Start** | `22.447 ms` | `7.048 ms` | **-68.6%** (`3.18x` faster) |
| **WASM Module Compile** | Eager at boot | `17.660 ms` (lazy, cached once) | Moved off critical boot path |
| **HTTP Throughput (200 req, 4 thr)** | `10961.7 req/s` | `11205.5 req/s` | Zero regression (`0` bounce copies) |

---

## Verified QEMU `microvm` Benchmark Output (`cargo run -- bench` & `test-idle`)

```text
[TIME] Monotonic TSC clock initialized (1000 ticks/us)
[MEM] Frame allocator start: 0x28a000
[MEM] W^X enforced (EFER.NXE=1, CR0.WP=1): text=192p R+X, rodata=53p R+NX, data=148p R+W+NX
[MEM] Boot stack guard page unmapped at 0x1fd000..0x1fe000
[HEAP] Initialized 4096 KiB at 0x444444440000
[VIRTIO-RNG] Hardware entropy source ready (irq=10)
[RNG] Initialized hardware entropy (source=virtio-rng, zero-copy DMA page=0x698000)
[INITFS] Mounted EMBERFS1 (4 files, 2635 bytes from virtio-blk)
[INITFS]   /about.txt (108 bytes)
[INITFS]   /config.json (64 bytes)
[INITFS]   /handler.wasm (1911 bytes)
[INITFS]   /index.html (552 bytes)
[WASM] Registered /handler.wasm (1911 bytes, lazy-compile, fuel_limit=100000, mem_limit=128KiB)
[NET] Interface up: ip=10.0.2.15/24 gw=10.0.2.2 mac=52:54:00:12:34:56
[APIC] LAPIC@0xfee00000 (id=0, ver=0x14) + IOAPIC@0xfec00000 ready (virtio-net gsi=12 -> vec=0x30, tickless timer -> vec=0x31)
[BOOT] Stage timings (us): wx=511 heap=359 virtio=4437 initfs=867 wasm=212 net=686 apic=221
[BOOT] Cold-start ready in 8.623ms (mode=production)
[HTTP] Async HTTP/1.1 server listening on 10.0.2.15:80 (4 concurrent workers)

=== WASM Guest Host Import Logs ===
[WASM-GUEST] hello-wasm handling GET /wasm
[WASM-GUEST] hello-wasm handling POST /wasm

=== Phase 11 Benchmark Summary (QEMU microvm TCG, mode=production) ===
ELF size:     991.7 KiB (1015512 bytes)
Cold-start:   8.623 ms (boot_ready_us=8623)
WASM compile: 18.020 ms (lazy first request, wasm_compile_us=18020)
Requests:     200/200 succeeded (0 errors) across 4 threads
Elapsed:      16.08 ms
Throughput:   12434.1 req/s
Latency:      p50=0.26 ms, p99=2.32 ms
IRQs:         virtio_net=261, lapic_timer=1
Idle:         halts=9, halted=8.40 ms
Static OK:    /static/index.html (552B), /static/config.json (64B)
RNG OK:       /random -> 16B (0f16b9e274ea69fb4429f91dca5d9b6d), /random -> 16B (94f98e35c23944d2077c6be4d70045a3), /wasm nonce=c50b8d0ad99c8fea
WASM GET:     /wasm?a=19&b=23 -> {"runtime":"ember-wasmi","module":"/handler.wasm","message":"Hello from Rust-WASM guest on Ember (uptime=68ms)!","sum":42,"fuel_consumed":5056,"req_id":203}
WASM POST:    /wasm -> {"guest":"hello-wasm","req_id":204,"uptime_ms":78,"nonce":"c50b8d0ad99c8fea","input_bytes":17,"echo_upper":"HELLO EMBER CLOUD"}
WASM TRAP:    /wasm/trap -> 429 {"status":"trapped","reason":"out_of_fuel","fuel_budget":10000}
Metrics:      {"ip":"10.0.2.15/24","gateway":"10.0.2.2","http_port":80,"allow_shutdown":false,"panic_reboot":false,"rng_source":"virtio-rng","rng_bytes_generated":40,"rng_calls":3,"uptime_ms":87,"boot_ready_us":8623,"requests_served":210,"workers":4,"initfs_files":4,"wasm_loaded":true,"wasm_compiled":true,"wasm_compile_us":18020,"wasm_invocations":2,"wasm_traps":1,"wasm_fuel_consumed":29261,"wasm_host_calls":5,"virtio_net_irqs":261,"lapic_timer_irqs":1,"idle_halts":9,"idle_halt_us":8404,"rx_packets":271,"tx_packets":251,"rx_bytes":28513,"tx_bytes":43317,"dma_zero_copy_shares":557,"dma_bounce_copies":0,"tx_pool_free":32,"tx_pool_capacity":32,"rx_ring_depth":32,"slab_allocs":340,"fallback_allocs":27}
PASS: 100% zero-copy DMA + hardware entropy + Rust-WASM verified (dma_zero_copy_shares=557, dma_bounce_copies=0, rng_bytes=40, virtio_net_irqs=261, idle_halts=9, wasm_invocations=2, wasm_host_calls=5, wasm_traps=1)
```

```text
=== Phase 9B Idle Sleep Summary (QEMU microvm TCG) ===
ELF size:              971.3 KiB (994600 bytes)
Idle window:           1504 ms
Guest uptime delta:    1517 ms
Guest hlt time:        1506.55 ms (99.3% halted across 137 halts)
IRQs during idle+wake: virtio_net=+6, lapic_timer=+136
Host QEMU CPU delta:   10 ms (0.7% of 1 core)
Post-idle /health:     200 OK {"status":"ok","runtime":"ember","arch":"x86_64"}

PASS: Tickless sti;hlt idle sleep verified (99.3% guest halted, host CPU 0.7%, instant VirtIO IRQ wakeup)!
```

---

## Cloud Unikernel Roadmap (v0.7 Complete)

- [x] **Phase 1 — Ring-0 Core:** GDT/TSS/IST, IDT exception handlers, COM1 serial, frame allocator, `OffsetPageTable`, kernel heap
- [x] **Phase 2A — PVH Direct Boot:** Linker script with `PT_NOTE` (`XEN_ELFNOTE_PHYS32_ENTRY`), 32→64-bit trampoline, `hvm_start_info` parser, QEMU `-M microvm` runner
- [x] **Phase 2B — VirtIO-MMIO Discovery & Drivers:** Parse `virtio_mmio.device=...` from PVH `cmdline`, implement `EmberHal` DMA bridge, initialize `virtio-net` & `virtio-blk`
- [x] **Phase 2C — `smoltcp` Networking & Live Ping:** `VirtioNetDevice` adapter with RX recycling, IPv4 `10.0.2.15/24`, ARP, and 3/3 live ICMP echo replies from `10.0.2.2`
- [x] **Phase 3A — Intrusive `async/await` Executor & Timer:** Custom intrusive FIFO `ReadyQueue`, zero-allocation `RawWakerVTable`, TSC monotonic clock, and `sleep_ms` / `yield_now`
- [x] **Phase 3B — Async HTTP/1.1 Server (`smoltcp` TCP):** 4-worker waker-driven HTTP server forwarded to `127.0.0.1:8080`
- [x] **Phase 4 — Zero-Copy DMA Networking, Hybrid Slab Allocator & Benchmark:** Cache-line-aligned DMA `PacketPool`, `VirtIONetRaw` (`dma_bounce_copies == 0`), `HybridAllocator` (`16..=2048` B slabs + fallback), HTTP/1.1 keep-alive & zero-alloc static routes
- [x] **Phase 5 — Production Cloud Runtime:** Read-only `EMBERFS1` `initfs`, cold-start timing, `X-Request-Id` tracing, Prometheus metrics, `/static/*` routes, and `cargo-unikernel` CLI with Firecracker/OCI `package` bundle
- [x] **Phase 6A — True Sub-10ms Cold-Start Mode:** Gated synthetic boot self-tests (`int3`, heap/slab smoke loops, ICMP ping, 50 ms async timer checks) behind Cargo's `selftest` feature
- [x] **Phase 6B — Boot Stack Guard Page & `#PF` IST Stack:** 4 KiB guard page directly below the 512 KiB boot stack, 2 MiB huge-page split + `CR3` TLB flush, dedicated `PAGE_FAULT_IST_INDEX = 1`, and `cargo run -- test-guard-page` verification
- [x] **Phase 7 — Embedded WASM Workload Runner & Rust Guest SDK:** Embedded `wasmi` `2.0` (`prefer-btree-collections`, `validate`, `portable-dispatch`), 4 MiB heap, fuel metering & 128 KiB `ResourceLimiter`, `"ember"` host imports (`ember_uptime_ms`, `ember_log`), `#![no_std]` `guests/hello-wasm` crate, `GET /wasm`, `POST /wasm`, `GET /wasm/trap`, and `cargo run -- build-guest`
- [x] **Phase 8A — Strict W^X Memory Hardening:** 4 KiB-aligned `.text` (`R+X`), `.rodata`/`.got`/`.note.Xen` (`R+NX`), `.data`/`.bss`/heap (`R+W+NX`), `IA32_EFER.NXE` + `CR0.WP`, and `cargo run -- test-wx` hardware fault verification
- [x] **Phase 8B — Release Binary Shrinking & Sub-10ms Cold-Start:** Fat LTO, `strip = "symbols"`, `opt-level = "z"` for `wasmi*`/`wasmparser`, batched heap & W^X+guard-page TLB flushes, lazy-compile-once WASM loading, and boot-stage microsecond profiling (`963.3 KiB` ELF, `7.048 ms` cold-start)
- [x] **Phase 9A — Local APIC, IOAPIC & VirtIO-Net Hardware Interrupts:** xAPIC LAPIC (`0xfee0_0000`), periodic LAPIC timer (`0x31`), IOAPIC (`0xfec0_0000`) GSI routing (`virtio-net` -> `0x30`), lock-free VirtIO-MMIO `InterruptStatus`/`InterruptACK` + LAPIC EOI, and IRQ telemetry on `/metrics` & `/metrics/prometheus`
- [x] **Phase 9B — Tickless `sti; hlt` Idle Sleep & Idle CPU Verification:** Adaptive spin-then-halt (`cli` -> re-check -> `sti; hlt`), tickless one-shot LAPIC timer (`arm_oneshot_timer_us`), `idle_halts`/`idle_halt_us` telemetry, and `cargo run -- test-idle` (`99.3%` guest halted, `0.7%` host CPU)
- [x] **Phase 10A — Dynamic PVH Command-Line Config:** Firecracker `ip=` and `ember.ip=`/`ember.gw=`/`ember.port=` runtime boot configuration, TAP-ready `dist/firecracker.json` (`172.16.0.2/24` / `172.16.0.1`), and `cargo run -- test-config` live custom-subnet verification (`10.10.0.42/24` port `8088`)
- [x] **Phase 10B — Graceful MicroVM Shutdown & `panic=1` / `reboot=k` Reset:** [`kernel/src/power.rs`](file:///Users/tanvayturankar/Desktop/Ember/kernel/src/power.rs) (`serial::flush()` + `i8042` `0x64 <- 0xFE` + triple-fault reset), opt-in `POST /shutdown` (`ember.shutdown=1`, `403` by default), `panic=1` crash auto-exit, and `cargo run -- test-shutdown` self-exit verification
- [x] **Phase 11 — Hardware Entropy (`virtio-rng` + `RDRAND`) & WASM Host Entropy:** `VirtIORng` over a pinned identity-mapped 4 KiB DMA scratch page (`dma_bounce_copies == 0`) with `RDRAND` fallback, `GET /random`, `ember_random_bytes` WASM host import (`nonce` in `POST /wasm`), `"entropy": {}` in Firecracker bundle, and Prometheus RNG telemetry

## Post-v0.2 Roadmap

- [ ] **Firecracker KVM 1M+ pps Benchmark:** Profile hardware-virtualized KVM throughput and Local APIC interrupt-driven `hlt` idling on Linux
- [ ] **OCI Push Integration:** Automate building and pushing `dist/Containerfile` artifacts directly to OCI container registries
