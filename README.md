# Ember

A bare-metal Rust `x86_64` unikernel built on `bootloader_api` `0.11`, focused on clean early-boot safety, minimal overhead, and fast iteration in QEMU.

## Workspace Layout

```text
.
├── Cargo.toml                  # Host workspace (tools/make_image, excludes kernel)
├── rust-toolchain.toml         # Pinned nightly-2026-05-22 + x86_64-unknown-none + llvm-tools-preview
├── kernel/
│   ├── .cargo/config.toml      # Sets default target = "x86_64-unknown-none"
│   ├── Cargo.toml              # ember kernel crate (#![no_std], #![no_main])
│   └── src/
│       ├── main.rs             # Entry point, boot checkpoints, panic handler, hlt loops
│       ├── gdt.rs              # GDT (code/data/TSS), IST double-fault stack, segment reloads
│       ├── interrupts.rs       # IDT (breakpoint, double fault, GPF, page fault)
│       └── serial.rs           # Interrupt-safe COM1 (0x3F8) serial macros
└── tools/
    └── make_image/             # Host tool: builds kernel, writes boot-bios.img, runs QEMU
```

## Toolchain & Build

Ember targets Rust's built-in `x86_64-unknown-none` target and pins `nightly-2026-05-22` (with `x86_64-unknown-none` and `llvm-tools-preview`) in `rust-toolchain.toml`.

Build the kernel, generate `boot-bios.img`, and boot in QEMU (`-serial stdio -display none -no-reboot`):

```sh
cargo run
```

Additional commands:

```sh
cargo run -- --image-only   # Build kernel and boot-bios.img without launching QEMU
cargo run -- --release      # Build kernel in release mode and boot
cd kernel && cargo check    # Type-check the kernel crate standalone
```

## Current Status

- [x] Bare-metal `x86_64-unknown-none` kernel foundation (`bootloader_api` 0.11)
- [x] Isolated host `make_image` builder and single-command QEMU BIOS boot
- [x] GDT + TSS + IST double-fault stack with full segment register reloads (`CS`, `SS`, `DS`, `ES`)
- [x] IDT handlers for breakpoint (`int3`), double fault, general protection fault, and page fault
- [x] Deadlock-free COM1 serial output (`without_interrupts`) and panic handler
- [ ] Physical memory map & frame allocator
- [ ] Heap allocator
- [ ] Async executor
- [ ] Virtio networking
