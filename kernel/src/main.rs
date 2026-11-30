#![feature(abi_x86_interrupt)]
#![no_std]
#![no_main]

use bootloader_api::{entry_point, BootInfo};
use core::fmt::Write;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};
use x86_64::instructions::interrupts as x86_interrupts;

mod gdt;
mod interrupts;
#[macro_use]
mod serial;

static PANICKED: AtomicBool = AtomicBool::new(false);

entry_point!(kernel_main);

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

fn kernel_main(_boot_info: &'static mut BootInfo) -> ! {
    println!("[BOOT] Ember starting early init...");

    gdt::init();
    println!("[BOOT] GDT initialized");

    interrupts::init_idt();
    println!("[BOOT] IDT initialized");

    println!("[BOOT OK]");
    println!("Ember kernel initialized");

    x86_interrupts::int3();
    println!("[BOOT] Returned cleanly from int3 breakpoint");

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
