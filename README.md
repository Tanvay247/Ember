# Ember

## What is Ember?

**Ember** is a small, early-stage operating system **kernel** (the core program that controls a computer's hardware) written from scratch in Rust for `x86_64` PCs.

Unlike normal apps that run inside Windows, macOS, or Linux, Ember runs **bare-metal** — directly on the computer's hardware with no underlying operating system beneath it. Right now, Ember boots cleanly in **QEMU** (a program that pretends to be a real PC so we can safely test our OS), sets up core CPU safety tables, prints diagnostic messages, and tests physical memory allocation.

---

## Why Rust?

* **Memory safety without guesswork:** Rust catches whole classes of memory bugs at compile time, before the kernel ever runs.
* **No garbage collector:** There is no background runtime pausing the system to clean up memory, which keeps behavior predictable.
* **Direct hardware control:** Rust lets us talk directly to CPU registers and hardware ports when needed (`unsafe` blocks stay small and isolated).
* **`no_std` support:** **`no_std`** means building without Rust's standard library (which expects an existing OS for files, threads, and heap memory), so our code can run straight on bare metal.

---

## What Works Right Now (Verified)

Every item below is built and verified in the current codebase:

* **Booting in QEMU via a Bootloader:** Uses a **bootloader** (a small startup program that loads our kernel into memory when the PC turns on — specifically `bootloader` `0.11`) to package a bootable disk image (`boot-bios.img`) and launch it in **QEMU** (a virtual PC emulator).
* **CPU Setup with GDT and TSS:** Initializes the **GDT** (*Global Descriptor Table* — a table that tells the CPU which memory segments hold kernel code and data) and **TSS** (*Task State Segment* — a CPU structure holding a dedicated emergency stack so a severe crash doesn't overflow the main stack), and cleanly reloads CPU segment registers (`CS`, `SS`, `DS`, `ES`).
* **Catching CPU Errors with the IDT:** Sets up the **IDT** (*Interrupt Descriptor Table* — a lookup table telling the CPU which function to run when an event or error happens) with handlers for:
  * **Breakpoints (`int3`):** Intentional pause/test traps triggered by the CPU.
  * **Double faults:** Critical backup errors caught on a separate emergency stack.
  * **General protection faults & page faults:** Illegal CPU or memory access errors that print diagnostic details and halt safely.
* **Printing Logs over Serial (UART):** Sends text logs over the **serial/UART** port (a simple, reliable hardware text port at `COM1` / `0x3F8` that QEMU prints straight to your terminal). Writes temporarily pause **interrupts** (signals that pause the CPU to handle urgent events) so two parts of the kernel never get stuck waiting on the same lock.
* **Safe Crash Handling (`#[panic_handler]`):** If the kernel panics, it disables interrupts, avoids recursive panic loops, safely breaks any held serial lock, prints `[KERNEL PANIC]` with the error details, and puts the CPU to sleep (`hlt`).
* **Physical Memory Map & Frame Allocation:** Reads the hardware memory map passed by the bootloader, prints how much usable RAM is available, and allocates 4 KiB physical memory **frames** (fixed 4,096-byte chunks of physical RAM) sequentially via `BootInfoFrameAllocator` (skipping low memory below 1 MiB).
* **Virtual Memory Paging & Kernel Heap (`Box`, `Vec`, `String`):** Uses **paging** (a CPU system that translates fake "virtual" addresses into real "physical" RAM addresses) via `OffsetPageTable` (`bootloader_api` maps all physical RAM at a dynamic offset), maps a 100 KiB heap at `0x4444_4444_0000`, and enables Rust's `alloc` types (`Box`, `Vec`, `String`) using `linked_list_allocator`. Crash and interrupt handlers stay heap-free so they can never deadlock on the heap lock.
* **Hardware Interrupts (8259 PIC, PIT Timer, PS/2 Keyboard & Live Serial Input):** Configures the **8259 PIC** (*Programmable Interrupt Controller* — the chip that forwards hardware signals from timers, keyboards, and ports to the CPU) to listen only to the system timer (**IRQ0**), PS/2 keyboard (**IRQ1**), and COM1 serial input (**IRQ4**), while safely handling spurious IRQ7 signals. Live timer ticks beat quietly while the CPU sleeps in `hlt`, PS/2 scancodes are decoded with `pc-keyboard`, and typing in the terminal echoes live over COM1 serial RX.

---

## Project Folder Structure

```text
.
├── Cargo.toml                  # Workspace config for host tools (keeps the bare-metal kernel separate)
├── rust-toolchain.toml         # Pins the exact nightly Rust compiler, target, and tools needed to build
├── kernel/
│   ├── .cargo/config.toml      # Tells Cargo to compile the kernel for bare-metal x86_64 (`x86_64-unknown-none`)
│   ├── Cargo.toml              # Kernel dependencies (`bootloader_api`, `x86_64`, `uart_16550`, `spin`, `lazy_static`, `linked_list_allocator`, `pic8259`, `pc-keyboard`)
│   └── src/
│       ├── main.rs             # Kernel entry point, bootloader config, boot checkpoints, heap tests, IRQ startup, panic handler
│       ├── allocator.rs        # Maps the 100 KiB kernel heap and sets up the global `#[global_allocator]`
│       ├── gdt.rs              # Sets up the GDT, TSS, and emergency double-fault stack
│       ├── interrupts.rs       # Sets up the IDT, 8259 PIC, CPU exception handlers, PIT timer, PS/2 keyboard, and COM1 RX IRQs
│       ├── memory.rs           # Initializes `OffsetPageTable`, summarizes RAM, and implements `BootInfoFrameAllocator`
│       └── serial.rs           # Provides `print!` / `println!` and COM1 serial RX interrupt handling
└── tools/
    └── make_image/
        ├── Cargo.toml          # Dependencies for the host disk-image builder (`bootloader` 0.11)
        └── src/main.rs         # Builds the kernel, creates `boot-bios.img`, and launches QEMU
```

---

## How to Run Ember

### Prerequisites

* **Rust (`rustup`):** Install Rust via [rustup.rs](https://rustup.rs/). The included `rust-toolchain.toml` file automatically installs and selects the exact pinned nightly compiler (`nightly-2026-05-22`), the bare-metal `x86_64-unknown-none` target, and `llvm-tools-preview`.
* **QEMU:** Install `qemu-system-x86_64` (for example, `brew install qemu` on macOS or your Linux distro's QEMU package).

### Commands

Run these from the root of the repository:

* **Build the kernel, create `boot-bios.img`, and boot it in QEMU:**
  ```sh
  cargo run
  ```
* **Build and boot in QEMU with a graphical window (great for testing PS/2 keyboard input):**
  ```sh
  cargo run -- --gui
  ```
* **Only build the kernel and `boot-bios.img` (without starting QEMU):**
  ```sh
  cargo run -- --image-only
  ```
* **Build in release (optimized) mode and boot in QEMU:**
  ```sh
  cargo run -- --release
  ```
* **Quickly type-check just the kernel code for errors:**
  ```sh
  cd kernel && cargo check
  ```

> **Exiting QEMU:** Once Ember finishes its startup checks, it puts the virtual CPU to sleep to save host CPU. Press **`Ctrl+C`** in your terminal to stop QEMU and return to the prompt.

---

## What You Will See When It Boots

After the bootloader finishes loading Ember, you will see serial output like this in your terminal:

```text
[BOOT] Ember starting early init...
[BOOT] GDT initialized
[BOOT] IDT initialized
[BOOT OK]
Ember kernel initialized
EXCEPTION: BREAKPOINT
InterruptStackFrame {
    instruction_pointer: VirtAddr(
        0x1000000a3c1,
    ),
    code_segment: 8,
    cpu_flags: 0x6,
    stack_pointer: VirtAddr(
        0x18000014d18,
    ),
    stack_segment: 16,
}
[BOOT] Returned cleanly from int3 breakpoint
[MEM] Usable regions: 3, total usable RAM: 119 MiB (122371 KiB)
[MEM] Physical memory offset: 0x28000000000
[HEAP] Initialized 100 KiB at 0x444444440000
[HEAP] Box<u64> = 42 at 0x444444440000
[HEAP] Vec<usize> len=500 sum=124750
[HEAP] String = "Ember heap ready (102400 bytes)"
[HEAP] Heap allocation tests passed
[IRQ] Hardware interrupts enabled (PIT timer, PS/2 keyboard, COM1 serial RX)
[INPUT] Type in terminal to test live serial RX interrupts:
hello
[TIMER] tick #18
[TIMER] tick #36
[TIMER] tick #54
```

**What this output proves:**
* **Early CPU setup worked:** The kernel initialized serial logging, loaded its GDT and IDT, and printed `[BOOT OK]` without crashing or reboot-looping.
* **Interrupt handling works end-to-end:** Triggering a test `int3` breakpoint jumped into our IDT handler, printed the CPU register state, and returned cleanly back to `kernel_main`.
* **Paging and heap allocation work:** Ember read the bootloader's physical memory map and dynamic physical memory offset (`0x28000000000`), mapped a 100 KiB heap at `0x444444440000`, and successfully allocated a `Box<u64>`, a 500-element `Vec<usize>`, and a formatted `String`.
* **Live hardware interrupts work:** While the CPU rests in `hlt`, the hardware timer wakes it up cleanly every second (`[TIMER] tick #...`), and typing `hello` in the terminal triggers COM1 IRQ4 to echo characters back live without deadlocking.

---

## Roadmap (What We Plan to Build Next)

Everything below is **Planned / Not Yet Built**:

- [ ] **Multitasking / async executor** *(Planned — switch between or cooperatively run multiple tasks)*
- [ ] **Basic shell or text UI** *(Planned — an interactive prompt over serial or screen output)*
- [ ] **Filesystem & Virtio storage/networking** *(Planned — read/write files and talk to virtual disk/network devices)*
