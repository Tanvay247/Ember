use x86_64::instructions::port::PortWriteOnly;
use x86_64::instructions::tables::lidt;
use x86_64::structures::DescriptorTablePointer;
use x86_64::VirtAddr;

use crate::{apic, config, println, serial, time};

const I8042_CMD_PORT: u16 = 0x64;
const I8042_CMD_RESET_CPU: u8 = 0xFE;

fn wait_after_i8042_reset() {
    if time::is_kvm() {
        // Give Firecracker's main epoll thread (~200 ms) to handle i8042 `reset_evt`
        // and exit with status 0 before hitting the KVM_EXIT_SHUTDOWN fallback (exit 1).
        let wait_ticks = 200_000u64.saturating_mul(time::ticks_per_us());
        let start_tsc = time::read_tsc();
        for _ in 0..500_000_000u32 {
            if time::read_tsc().wrapping_sub(start_tsc) >= wait_ticks {
                break;
            }
            core::hint::spin_loop();
        }
    } else {
        for _ in 0..10_000u32 {
            core::hint::spin_loop();
        }
    }
}

/// Gracefully flushes serial logs and terminates the microVM cleanly (`i8042` + triple fault).
pub fn shutdown_vm(reason: &str) -> ! {
    println!(
        "[POWER] MicroVM shutdown initiated (reason={}, path=i8042+triple_fault)",
        reason
    );
    serial::flush();

    x86_64::instructions::interrupts::disable();
    apic::stop_timer();

    // Path 1: AWS Firecracker canonical `reboot=k` reset via the i8042 controller.
    let use_i8042 = config::try_get().is_none_or(|cfg| cfg.reboot_on_reset);
    if use_i8042 {
        let mut i8042_cmd: PortWriteOnly<u8> = PortWriteOnly::new(I8042_CMD_PORT);
        unsafe {
            i8042_cmd.write(I8042_CMD_RESET_CPU);
        }
        wait_after_i8042_reset();
    }

    // Path 2: Universal QEMU `-M microvm -no-reboot` / KVM guest-reset fallback via triple fault.
    let null_idt = DescriptorTablePointer {
        limit: 0,
        base: VirtAddr::new(0),
    };
    unsafe {
        lidt(&null_idt);
        core::arch::asm!("int3", options(nomem, nostack));
    }

    loop {
        x86_64::instructions::hlt();
    }
}
