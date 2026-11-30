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
* **Physical Frame Allocator, Paging & 1 MiB Kernel Heap:** `PvhFrameAllocator` allocates contiguous 4 KiB physical frames safely above low memory (< 1 MiB), `__kernel_end`, and PVH metadata; `OffsetPageTable` maps a 1 MiB heap at `0x4444_4444_0000` backed by `linked_list_allocator`, verified with `Box`, `Vec`, and `String`.
* **VirtIO-MMIO Discovery (`virtio-net` & `virtio-blk`):** Parses `virtio_mmio.device=...` entries from the PVH command line (supporting both QEMU byte sizes and Firecracker `K`/`M` sizes), probes each MMIO device via `virtio-drivers`, implements a DMA `Hal` (zero-copy for identity-mapped RAM and safe bounce buffers for heap buffers), logs the `virtio-net` MAC address, and verifies `virtio-blk` sector `0` reads (`EMBER-VIRTIO-BLK-OK`).
* **`smoltcp` IPv4/ARP/ICMP Networking & Live Ping:** Wraps `VirtIONet` in a `smoltcp::phy::Device` adapter (recycling every RX buffer back to the ring), configures IPv4 `10.0.2.15/24` with default gateway `10.0.2.2`, resolves ARP automatically, and verifies 3 live ICMP Echo Request/Reply round-trips (`seq = 1..3`) with `auto-icmp-echo-reply` active.
* **Cooperative `async/await` Executor & Monotonic Timer:** Implements a custom zero-allocation-on-wake intrusive FIFO executor (`Task` nodes linked directly via `RawWakerVTable` and `NonNull<Task>`, with zero external async crates) paired with an `_rdtsc()` monotonic clock (`time::sleep_ms`, `time::poll_timers`, and `executor::yield_now`).
* **Live Async HTTP/1.1 Server:** Runs 4 concurrent async worker tasks on port `80` (`AsyncTcpSocket` backed by `smoltcp` `register_recv_waker`/`register_send_waker`), serving `GET /`, `GET /health`, `GET /metrics` (live `uptime_ms` and `requests_served`), and `404`/`400` responses, then cleanly flushing and recycling sockets.
* **Direct `microvm` Runner (`tools/make_image`):** Builds the PVH ELF with zero external Rust crates, writes a 64 KiB test disk image in `target/virtio-blk-test.img`, and launches QEMU `-M microvm` with `virtio-net-device` (`hostfwd=tcp:127.0.0.1:8080-:80`) and `virtio-blk-device` attached.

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
│       ├── boot.rs             # XEN_ELFNOTE_PHYS32_ENTRY note and 32->64-bit PVH trampoline (_pvh_start)
│       ├── pvh.rs              # PVH hvm_start_info, cmdline, and memory map parser
│       ├── main.rs             # kernel_main(start_info_addr), boot checks, heap/VirtIO/ping/async tests, panic handler
│       ├── gdt.rs              # GDT, TSS, 16-byte aligned IST double-fault stack, and segment reloads
│       ├── interrupts.rs       # IDT handlers for breakpoint, double fault, GPF, and page fault
│       ├── memory.rs           # OffsetPageTable setup, PVH memory summary, PvhFrameAllocator & DMA allocator
│       ├── allocator.rs        # Maps 1 MiB kernel heap and initializes #[global_allocator]
│       ├── virtio.rs           # VirtIO-MMIO cmdline parser, EmberHal DMA bridge, virtio-net & virtio-blk init
│       ├── net.rs              # smoltcp Device adapter, shared NetStack, AsyncTcpSocket, and ICMP ping test
│       ├── http.rs             # 4-worker async HTTP/1.1 server (/, /health, /metrics)
│       ├── time.rs             # Monotonic TSC clock (CPUID/fallback), timer queue, and sleep_ms future
│       ├── executor.rs         # Custom intrusive FIFO async/await executor (run_until_complete & run_forever_with)
│       └── serial.rs           # Interrupt-safe COM1 (0x3F8) print! / println! macros
└── tools/
    └── make_image/
        ├── Cargo.toml          # Zero-dependency host runner crate
        └── src/main.rs         # Builds kernel ELF and boots it in QEMU -M microvm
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

## Verified QEMU `microvm` Boot Output

```text
Hello from ring0 (Ember microVM unikernel)
[BOOT] GDT initialized
[BOOT] IDT initialized
EXCEPTION: BREAKPOINT
InterruptStackFrame {
    instruction_pointer: VirtAddr(
        0x10da41,
    ),
    code_segment: 8,
    cpu_flags: 0x2,
    stack_pointer: VirtAddr(
        0x138c68,
    ),
    stack_segment: 16,
}
[BOOT] Returned cleanly from int3 breakpoint
[PVH] magic=0x336ec578 version=1 memmap_entries=6
[PVH] cmdline = "console=ttyS0 virtio_mmio.device=512@0xfeb00e00:12 virtio_mmio.device=512@0xfeb00c00:11"
[MEM] Usable regions: 2, total usable RAM: 127 MiB (130687 KiB)
[MEM] Frame allocator start: 0x165000
[HEAP] Initialized 1024 KiB at 0x444444440000
[HEAP] Box<u64> = 42 at 0x444444440000
[HEAP] Vec<usize> len=500 sum=124750
[HEAP] String = "Ember microVM heap ready (1048576 bytes)"
[HEAP] Heap allocation tests passed
[VIRTIO] mmio@0xfeb00e00 size=512 irq=12 version=Legacy type=Network
[VIRTIO-NET] MAC = 52:54:00:12:34:56
[VIRTIO] mmio@0xfeb00c00 size=512 irq=11 version=Legacy type=Block
[VIRTIO-BLK] capacity = 128 sectors (64 KiB)
[VIRTIO-BLK] sector 0 signature = "EMBER-VIRTIO-BLK-OK" (OK)
[NET] Interface up: ip=10.0.2.15/24 gw=10.0.2.2 mac=52:54:00:12:34:56
[NET] ICMP echo reply from 10.0.2.2: seq=1 bytes=10 (OK)
[NET] ICMP echo reply from 10.0.2.2: seq=2 bytes=10 (OK)
[NET] ICMP echo reply from 10.0.2.2: seq=3 bytes=10 (OK)
[NET] Phase 2 network ping test passed (3/3 replies)
[ASYNC] task=timer_30ms started at 59ms
[ASYNC] task=timer_10ms started at 59ms
[ASYNC] task=yield step=1
[ASYNC] task=yield step=2
[ASYNC] task=yield step=3
[ASYNC] task=timer_10ms woke at 70ms (finished before timer_30ms)
[ASYNC] task=timer_30ms woke at 89ms
[ASYNC] task=timer_30ms completed at 98ms
[ASYNC] Phase 3A intrusive executor tests passed (3/3 tasks completed)
[HTTP] Async HTTP/1.1 server listening on 10.0.2.15:80 (4 concurrent workers)
[HTTP] worker=0 GET / -> 200 OK (126B, total=1)
[HTTP] worker=0 GET /health -> 200 OK (140B, total=2)
[HTTP] worker=0 GET /metrics -> 200 OK (140B, total=3)
[HTTP] worker=0 GET /unknown -> 404 Not Found (105B, total=4)
```

---

## Cloud Unikernel Roadmap

- [x] **Phase 1 — Ring-0 Core:** GDT/TSS/IST, IDT exception handlers, COM1 serial, frame allocator, `OffsetPageTable`, kernel heap
- [x] **Phase 2A — PVH Direct Boot:** Linker script with `PT_NOTE` (`XEN_ELFNOTE_PHYS32_ENTRY`), 32→64-bit trampoline, `hvm_start_info` parser, QEMU `-M microvm` runner
- [x] **Phase 2B — VirtIO-MMIO Discovery & Drivers:** Parse `virtio_mmio.device=...` from PVH `cmdline`, implement `EmberHal` DMA bridge, initialize `virtio-net` & `virtio-blk`
- [x] **Phase 2C — `smoltcp` Networking & Live Ping:** `VirtioNetDevice` adapter with RX recycling, IPv4 `10.0.2.15/24`, ARP, and 3/3 live ICMP echo replies from `10.0.2.2`
- [x] **Phase 3A — Intrusive `async/await` Executor & Timer:** Custom intrusive FIFO `ReadyQueue`, zero-allocation `RawWakerVTable`, TSC monotonic clock, and `sleep_ms` / `yield_now`
- [x] **Phase 3B — Async HTTP/1.1 Server (`smoltcp` TCP):** 4-worker waker-driven HTTP server forwarded to `127.0.0.1:8080`
- [ ] **Phase 4 — Local APIC & Interrupt-Driven I/O:** Local APIC timer/EOI, VirtIO IRQ notifications, `hlt`-idling event loop, and zero-copy DMA pools
- [ ] **Phase 5 — Firecracker Production Deployment:** Linux/KVM Firecracker boot verification, sub-10 ms cold boot profiling, and snapshot/restore
