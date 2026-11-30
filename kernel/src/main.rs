#![feature(abi_x86_interrupt)]
#![no_std]
#![no_main]

extern crate alloc;

use alloc::{boxed::Box, format, string::String, vec::Vec};
use bootloader_api::config::Mapping;
use bootloader_api::{entry_point, BootInfo, BootloaderConfig};
use core::fmt::Write;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};
use x86_64::instructions::interrupts as x86_interrupts;
use x86_64::VirtAddr;

mod allocator;
mod gdt;
mod interrupts;
mod memory;
#[macro_use]
mod serial;

static PANICKED: AtomicBool = AtomicBool::new(false);

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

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

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    println!("[BOOT] Ember starting early init...");

    gdt::init();
    println!("[BOOT] GDT initialized");

    interrupts::init_idt();
    println!("[BOOT] IDT initialized");

    println!("[BOOT OK]");
    println!("Ember kernel initialized");

    x86_interrupts::int3();
    println!("[BOOT] Returned cleanly from int3 breakpoint");

    memory::print_memory_summary(&boot_info.memory_regions);

    let phys_mem_offset = VirtAddr::new(
        boot_info
            .physical_memory_offset
            .into_option()
            .expect("bootloader did not map physical memory"),
    );
    println!(
        "[MEM] Physical memory offset: {:#x}",
        phys_mem_offset.as_u64()
    );

    let mut mapper = unsafe { memory::init(phys_mem_offset) };
    let mut frame_allocator =
        unsafe { memory::BootInfoFrameAllocator::init(&boot_info.memory_regions) };

    allocator::init_heap(&mut mapper, &mut frame_allocator).expect("heap initialization failed");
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

    let greeting: String = format!("Ember heap ready ({} bytes)", allocator::HEAP_SIZE);
    println!("[HEAP] String = \"{}\"", greeting);

    println!("[HEAP] Heap allocation tests passed");

    interrupts::init_pics();
    x86_interrupts::enable();
    println!("[IRQ] Hardware interrupts enabled (PIT timer, PS/2 keyboard, COM1 serial RX)");
    println!("[INPUT] Type in terminal to test live serial RX interrupts:");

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
