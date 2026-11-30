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
* **CPU Tables & Exception Handling:** Loads a kernel **GDT** (*Global Descriptor Table* — defines kernel code/data segments), **TSS** (*Task State Segment* — holds a dedicated 20 KiB emergency stack), and **IDT** (*Interrupt Descriptor Table* — routes CPU traps/faults) with handlers for breakpoints (`int3`), double faults, general protection faults, and page faults.
* **Serial Console & Deadlock-Free Panic Handler:** Interrupt-safe `print!` / `println!` over `COM1` (`0x3F8`) and a re-entrancy-guarded `#[panic_handler]` that disables interrupts, forces the serial lock open if needed, prints `[KERNEL PANIC]`, and halts cleanly (`hlt`).
* **Physical Frame Allocator, Paging & 1 MiB Hybrid Slab+Fallback Heap:** `PvhFrameAllocator` allocates contiguous 4 KiB physical frames safely above low memory (< 1 MiB), `__kernel_end`, and PVH metadata; `OffsetPageTable` maps a 1 MiB heap at `0x4444_4444_0000` backed by `HybridAllocator` (fast fixed-size `16..=2048`-byte **slab** free-lists — pre-sliced object buckets for small allocations — paired with `linked_list_allocator::Heap` fallback and lock-free `allocator::stats()` telemetry).
* **VirtIO-MMIO Discovery & Zero-Copy DMA (`VirtIONetRaw` & `virtio-blk`):** Parses `virtio_mmio.device=...` entries from the PVH command line, probes each MMIO device via `virtio-drivers`, and tracks DMA sharing stats (`virtio::dma_stats()`). Network I/O runs over **`VirtIONetRaw`** backed by a 64-byte cache-line-aligned **`PacketPool`** (`32 RX + 32 TX` 2048-byte slots in 128 KiB of contiguous `< 4 GiB` identity-mapped RAM), so **every network packet uses zero-copy DMA (`dma_bounce_copies == 0`)** without bounce-buffer copies. `virtio-blk` still verifies sector `0` reads (`EMBER-VIRTIO-BLK-OK`) using safe bounce buffering for heap buffers.
* **Zero-Copy `smoltcp` IPv4/ARP/ICMP Networking:** `ZeroCopyNetDriver` connects `VirtIONetRaw` + `PacketPool` straight into `smoltcp` (`10.0.2.15/24`, gateway `10.0.2.2`), pre-posts all 32 RX DMA slots, reclaims completed TX slots lock-free, tracks RX/TX packet & byte counters (`net::stats()`), and verifies 3/3 live ICMP echo replies with `dma_bounce_copies == 0`.
* **Cooperative `async/await` Executor & Monotonic Timer:** Implements a custom zero-allocation-on-wake intrusive FIFO executor (`Task` nodes linked directly via `RawWakerVTable` and `NonNull<Task>`, with zero external async crates) paired with an `_rdtsc()` monotonic clock (`time::sleep_ms`, `time::poll_timers`, and `executor::yield_now`).
* **Live Async HTTP/1.1 Server (Keep-Alive & Zero-Alloc Static Routes):** Runs 4 concurrent async workers on port `80` (`AsyncTcpSocket` backed by `smoltcp` recv/send wakers) supporting both persistent `Connection: keep-alive` connections and `Connection: close`. Static routes (`GET /`, `GET /health`, `404`, `400`) return pre-built slices (`Cow::Borrowed`) with zero heap allocations, while `GET /metrics` returns live uptime, request, network, DMA, and allocator JSON counters.
* **Direct `microvm` Runner & Benchmark Harness (`tools/make_image`):** Builds the PVH ELF (with zero external crates in the host runner), creates `target/virtio-blk-test.img`, boots QEMU `-M microvm` (`hostfwd=tcp:127.0.0.1:8080-:80`), and supports `cargo run -- --bench` to run 200 concurrent HTTP/1.1 requests across 4 client threads and assert `200/200` succeeded (`0` errors) with `dma_bounce_copies == 0`.

---

## Project Folder Structure

```text
.
├── Cargo.toml                  # Workspace config for the host microvm launcher (excludes kernel)
├── rust-toolchain.toml         # Pins nightly-2026-05-22, x86_64-unknown-none, and llvm-tools-preview
├── kernel/
│   ├── .cargo/config.toml      # Sets x86_64-unknown-none, static relocation, small code model, and linker.ld
│   ├── Cargo.toml              # Kernel dependencies (uart_16550, x86_64, lazy_static, spin, linked_list_allocator, virtio-drivers, smoltcp)
│   ├── build.rs                # Re-links kernel whenever linker.ld changes
│   ├── linker.ld               # Links PVH ELF at 0x100000 with explicit PT_LOAD and PT_NOTE headers
│   └── src/
│       ├── boot.rs             # XEN_ELFNOTE_PHYS32_ENTRY note, 512 KiB stack, and 32->64-bit trampoline (_pvh_start)
│       ├── pvh.rs              # PVH hvm_start_info, cmdline, and memory map parser
│       ├── main.rs             # kernel_main(start_info_addr), boot checks, slab/DMA/ping/async tests, panic handler
│       ├── gdt.rs              # GDT, TSS, 16-byte aligned IST double-fault stack, and segment reloads
│       ├── interrupts.rs       # IDT handlers for breakpoint, double fault, GPF, and page fault
│       ├── memory.rs           # OffsetPageTable setup, PVH memory summary, PvhFrameAllocator & DMA allocator
│       ├── allocator.rs        # 1 MiB HybridAllocator (16..=2048 B slabs + linked-list fallback) and stats()
│       ├── packet_pool.rs      # Cache-line-aligned 128 KiB DMA PacketPool (32 RX + 32 TX 2048 B slots)
│       ├── virtio.rs           # VirtIO-MMIO cmdline parser, EmberHal DMA stats, VirtIONetRaw & virtio-blk init
│       ├── net.rs              # ZeroCopyNetDriver (VirtIONetRaw + PacketPool -> smoltcp), NetStats, AsyncTcpSocket
│       ├── http.rs             # 4-worker async HTTP/1.1 server (keep-alive + close, zero-alloc static routes, /metrics)
│       ├── time.rs             # Monotonic TSC clock (CPUID/fallback), timer queue, and sleep_ms future
│       ├── executor.rs         # Custom intrusive FIFO async/await executor (run_until_complete & run_forever_with)
│       └── serial.rs           # Interrupt-safe COM1 (0x3F8) print! / println! macros
└── tools/
    └── make_image/
        ├── Cargo.toml          # Zero-dependency host runner crate
        └── src/main.rs         # Builds kernel ELF, boots QEMU -M microvm, and runs --bench load tests
```

---

## How to Run Ember

### Prerequisites

* **Rust (`rustup`):** `rust-toolchain.toml` automatically selects `nightly-2026-05-22` with `x86_64-unknown-none` and `llvm-tools-preview`.
* **QEMU:** Install `qemu-system-x86_64` (e.g., `brew install qemu` on macOS).

### Commands

Run from the repository root:

* **Build the PVH kernel ELF and boot it in QEMU `-M microvm`:**
  ```sh
  cargo run
  ```
* **Build only the Firecracker/QEMU-ready ELF without launching QEMU:**
  ```sh
  cargo run -- --elf-only
  ```
* **Build and boot in release mode:**
  ```sh
  cargo run -- --release
  ```
* **Run the automated 4-thread HTTP/1.1 zero-copy benchmark (200 requests, release mode):**
  ```sh
  cargo run -- --bench
  ```
  > *Note on macOS vs. Linux:* On Apple Silicon macOS, QEMU runs `x86_64` code under **TCG** (pure software CPU emulation), while **Firecracker** on Linux runs natively on hardware via **KVM** (*Kernel-based Virtual Machine* — direct hardware virtualization).
* **Type-check the kernel crate standalone:**
  ```sh
  cd kernel && cargo check
  ```
* **Test the live HTTP server from another terminal while QEMU is running:**
  ```sh
  curl -i http://127.0.0.1:8080/
  curl -i http://127.0.0.1:8080/health
  curl -i http://127.0.0.1:8080/metrics
  ```

> **Exiting QEMU:** Ember puts the vCPU to sleep (`hlt`) after running its startup checks. Press **`Ctrl+C`** in your terminal to stop QEMU.

---

## Verified QEMU `microvm` Benchmark Output (`cargo run -- --bench`)

```text
Hello from ring0 (Ember microVM unikernel)
[BOOT] GDT initialized
[BOOT] IDT initialized
...
[MEM] Usable regions: 2, total usable RAM: 127 MiB (130687 KiB)
[MEM] Frame allocator start: 0x14e000
[TIME] Monotonic TSC clock initialized (1000 ticks/us)
[HEAP] Initialized 1024 KiB at 0x444444440000
[HEAP] Box<u64> = 42 at 0x444444440000
[HEAP] Vec<usize> len=500 sum=124750
[HEAP] String = "Ember microVM heap ready (1048576 bytes)"
[HEAP] Hybrid slab+fallback tests passed (slab_allocs=10, slab_deallocs=8, fallback_allocs=1)
[VIRTIO] mmio@0xfeb00e00 size=512 irq=12 version=Legacy type=Network
[VIRTIO-NET] MAC = 52:54:00:12:34:56
[VIRTIO] mmio@0xfeb00c00 size=512 irq=11 version=Legacy type=Block
[VIRTIO-BLK] capacity = 128 sectors (64 KiB)
[VIRTIO-BLK] sector 0 signature = "EMBER-VIRTIO-BLK-OK" (OK)
[NET] Interface up: ip=10.0.2.15/24 gw=10.0.2.2 mac=52:54:00:12:34:56
[NET] ICMP echo reply from 10.0.2.2: seq=1 bytes=10 (OK)
[NET] ICMP echo reply from 10.0.2.2: seq=2 bytes=10 (OK)
[NET] ICMP echo reply from 10.0.2.2: seq=3 bytes=10 (OK)
[NET] Phase 2/4 zero-copy ping test passed (3/3 replies, dma_zero_copy_shares=40, dma_bounce_copies=0)
[ASYNC] task=timer_30ms started at 9ms
[ASYNC] task=timer_10ms started at 9ms
[ASYNC] task=yield step=1
[ASYNC] task=yield step=2
[ASYNC] task=yield step=3
[ASYNC] task=timer_10ms woke at 19ms (finished before timer_30ms)
[ASYNC] task=timer_30ms woke at 39ms
[ASYNC] task=timer_30ms completed at 59ms
[ASYNC] Phase 3A intrusive executor tests passed (3/3 tasks completed)
[HTTP] Async HTTP/1.1 server listening on 10.0.2.15:80 (4 concurrent workers)

=== Phase 4 Benchmark Summary (QEMU microvm TCG) ===
Requests:    200/200 succeeded (0 errors) across 4 threads
Elapsed:     19.09 ms
Throughput:  10475.2 req/s
Latency:     p50=0.33 ms, p99=1.96 ms
Metrics:     {"uptime_ms":89,"requests_served":200,"workers":4,"rx_packets":230,"tx_packets":217,"rx_bytes":25444,"tx_bytes":37900,"dma_zero_copy_shares":479,"dma_bounce_copies":0,"tx_pool_free":32,"tx_pool_capacity":32,"rx_ring_depth":32,"slab_allocs":38,"fallback_allocs":22}
PASS: 100% zero-copy DMA verified (dma_zero_copy_shares=479, dma_bounce_copies=0)
```

---

## Cloud Unikernel Roadmap

- [x] **Phase 1 — Ring-0 Core:** GDT/TSS/IST, IDT exception handlers, COM1 serial, frame allocator, `OffsetPageTable`, kernel heap
- [x] **Phase 2A — PVH Direct Boot:** Linker script with `PT_NOTE` (`XEN_ELFNOTE_PHYS32_ENTRY`), 32→64-bit trampoline, `hvm_start_info` parser, QEMU `-M microvm` runner
- [x] **Phase 2B — VirtIO-MMIO Discovery & Drivers:** Parse `virtio_mmio.device=...` from PVH `cmdline`, implement `EmberHal` DMA bridge, initialize `virtio-net` & `virtio-blk`
- [x] **Phase 2C — `smoltcp` Networking & Live Ping:** `VirtioNetDevice` adapter with RX recycling, IPv4 `10.0.2.15/24`, ARP, and 3/3 live ICMP echo replies from `10.0.2.2`
- [x] **Phase 3A — Intrusive `async/await` Executor & Timer:** Custom intrusive FIFO `ReadyQueue`, zero-allocation `RawWakerVTable`, TSC monotonic clock, and `sleep_ms` / `yield_now`
- [x] **Phase 3B — Async HTTP/1.1 Server (`smoltcp` TCP):** 4-worker waker-driven HTTP server forwarded to `127.0.0.1:8080`
- [x] **Phase 4 — Zero-Copy DMA Networking, Hybrid Slab Allocator & Benchmark:** Cache-line-aligned DMA `PacketPool`, `VirtIONetRaw` (`dma_bounce_copies == 0`), `HybridAllocator` (`16..=2048` B slabs + fallback), HTTP/1.1 keep-alive & zero-alloc static routes, and `cargo run -- --bench`
- [ ] **Phase 5 — Interrupt-Driven I/O & Firecracker Production Deployment:** Local APIC timer/EOI, VirtIO IRQ-driven `hlt` idling, Linux/KVM Firecracker boot verification, and sub-10 ms cold boot profiling
