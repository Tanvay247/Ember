#![feature(abi_x86_interrupt)]
#![no_std]
#![no_main]

extern crate alloc;

use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::fmt::Write;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};
use x86_64::instructions::interrupts as x86_interrupts;
use x86_64::VirtAddr;

mod allocator;
mod boot;
mod gdt;
mod interrupts;
mod memory;
mod net;
mod pvh;
#[macro_use]
mod serial;
mod virtio;

static PANICKED: AtomicBool = AtomicBool::new(false);

/// Halts the CPU between interrupts in an idle loop.
pub fn halt_loop() -> ! {
    loop {
        x86_64::instructions::hlt();
    }
}

/// Disables interrupts and halts the CPU permanently after a fatal fault or panic.
pub fn halt_forever() -> ! {
    x86_interrupts::disable();
    halt_loop();
}

#[no_mangle]
pub extern "C" fn kernel_main(start_info_addr: u64) -> ! {
    println!("Hello from ring0 (Ember microVM unikernel)");

    gdt::init();
    println!("[BOOT] GDT initialized");

    interrupts::init_idt();
    println!("[BOOT] IDT initialized");

    x86_interrupts::int3();
    println!("[BOOT] Returned cleanly from int3 breakpoint");

    let pvh_info = unsafe { pvh::PvhBootInfo::parse(start_info_addr) }
        .expect("failed to parse PVH hvm_start_info");
    println!(
        "[PVH] magic={:#x} version={} memmap_entries={}",
        pvh_info.magic,
        pvh_info.version,
        pvh_info.memmap.len()
    );
    println!("[PVH] cmdline = \"{}\"", pvh_info.cmdline);

    memory::print_memory_summary(pvh_info.memmap);

    // Physical memory [0, 4 GiB) is identity-mapped at virtual offset 0 by `_pvh_start`.
    let mut mapper = unsafe { memory::init(VirtAddr::new(0)) };
    let mut frame_allocator =
        unsafe { memory::PvhFrameAllocator::init(pvh_info.memmap, pvh_info.metadata_end) };
    println!(
        "[MEM] Frame allocator start: {:#x}",
        frame_allocator.min_allocatable_addr()
    );

    allocator::init_heap(&mut mapper, &mut frame_allocator).expect("heap initialization failed");
    memory::init_global_frame_allocator(frame_allocator);
    println!(
        "[HEAP] Initialized {} KiB at {:#x}",
        allocator::HEAP_SIZE / 1024,
        allocator::HEAP_START
    );

    let heap_value = Box::new(42u64);
    println!("[HEAP] Box<u64> = {} at {:p}", *heap_value, heap_value);

    let mut numbers = Vec::with_capacity(500);
    for i in 0..500usize {
        numbers.push(i);
    }
    let sum: usize = numbers.iter().sum();
    assert_eq!(sum, 499 * 500 / 2);
    println!("[HEAP] Vec<usize> len={} sum={}", numbers.len(), sum);

    let greeting: String = format!("Ember microVM heap ready ({} bytes)", allocator::HEAP_SIZE);
    println!("[HEAP] String = \"{}\"", greeting);

    println!("[HEAP] Heap allocation tests passed");

    let devices = virtio::probe_and_init_devices(pvh_info.cmdline);
    let _virtio_blk = devices.blk.expect("virtio-blk device missing");
    let virtio_net = devices.net.expect("virtio-net device missing");
    net::run_ping_test(virtio_net);

    halt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    x86_interrupts::disable();

    if PANICKED.swap(true, Ordering::SeqCst) {
        halt_forever();
    }

    // SAFETY: Sound here because Ember runs single-core with interrupts disabled,
    // guarded against re-entrancy by PANICKED (AtomicBool), and halts permanently below,
    // preventing a deadlock if the panic fired while SERIAL1 was locked.
    unsafe {
        serial::SERIAL1.force_unlock();
    }
    let _ = writeln!(serial::SERIAL1.lock(), "[KERNEL PANIC] {info}");

    halt_forever();
}
