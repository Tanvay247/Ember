use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use lazy_static::lazy_static;
use x86_64::structures::idt::{
    InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode,
};

use crate::{apic, gdt, println, virtio};

static NET_IRQ_PENDING: AtomicBool = AtomicBool::new(false);
static VIRTIO_NET_IRQS: AtomicU64 = AtomicU64::new(0);
static NET_ISR_STATUS_MASK: AtomicU32 = AtomicU32::new(0);
static NET_ISR_ZERO_COUNT: AtomicU64 = AtomicU64::new(0);
static LAPIC_TIMER_IRQS: AtomicU64 = AtomicU64::new(0);
static APIC_SPURIOUS_IRQS: AtomicU64 = AtomicU64::new(0);

/// Hardware IRQ telemetry counters updated lock-free from IDT handlers.
#[derive(Debug, Clone, Copy)]
pub struct IrqStats {
    pub virtio_net_irqs: u64,
    pub isr_status_mask: u32,
    pub isr_zero_count: u64,
    pub lapic_timer_irqs: u64,
    #[allow(dead_code)]
    pub spurious_irqs: u64,
}

/// Returns current hardware IRQ counters.
pub fn irq_stats() -> IrqStats {
    IrqStats {
        virtio_net_irqs: VIRTIO_NET_IRQS.load(Ordering::Relaxed),
        isr_status_mask: NET_ISR_STATUS_MASK.load(Ordering::Relaxed),
        isr_zero_count: NET_ISR_ZERO_COUNT.load(Ordering::Relaxed),
        lapic_timer_irqs: LAPIC_TIMER_IRQS.load(Ordering::Relaxed),
        spurious_irqs: APIC_SPURIOUS_IRQS.load(Ordering::Relaxed),
    }
}

/// Returns whether a VirtIO-Net IRQ is pending without consuming the flag.
pub fn peek_net_irq_pending() -> bool {
    NET_IRQ_PENDING.load(Ordering::Acquire)
}

/// Atomically consumes and clears the pending VirtIO-Net IRQ flag.
pub fn take_net_irq_pending() -> bool {
    NET_IRQ_PENDING.swap(false, Ordering::AcqRel)
}

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();

        idt.breakpoint.set_handler_fn(breakpoint_handler);
        idt.general_protection_fault
            .set_handler_fn(general_protection_fault_handler);

        unsafe {
            idt.double_fault
                .set_handler_fn(double_fault_handler)
                .set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX);
            idt.page_fault
                .set_handler_fn(page_fault_handler)
                .set_stack_index(gdt::PAGE_FAULT_IST_INDEX);
        }

        idt[apic::VIRTIO_NET_VECTOR as usize].set_handler_fn(virtio_net_irq_handler);
        idt[apic::LAPIC_TIMER_VECTOR as usize].set_handler_fn(lapic_timer_irq_handler);
        idt[apic::APIC_SPURIOUS_VECTOR as usize].set_handler_fn(apic_spurious_irq_handler);

        idt
    };
}

/// Loads the kernel Interrupt Descriptor Table.
pub fn init_idt() {
    IDT.load();
}

extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    println!("EXCEPTION: BREAKPOINT\n{:#?}", stack_frame);
}

extern "x86-interrupt" fn general_protection_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    println!(
        "EXCEPTION: GENERAL PROTECTION FAULT (error_code={:#x})\n{:#?}",
        error_code, stack_frame
    );
    crate::halt_forever();
}

extern "x86-interrupt" fn page_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: PageFaultErrorCode,
) {
    use x86_64::registers::control::Cr2;

    let fault_addr = Cr2::read();
    let cr2 = fault_addr.as_u64();
    let (guard_start, guard_end) = crate::boot::boot_stack_guard_range();

    if (guard_start..guard_end).contains(&cr2) {
        println!(
            "[FAULT] STACK OVERFLOW: hit unmapped boot stack guard page (cr2={:#x}, rip={:#x}, rsp={:#x})",
            cr2,
            stack_frame.instruction_pointer.as_u64(),
            stack_frame.stack_pointer.as_u64(),
        );
        crate::halt_forever();
    }

    if error_code.contains(PageFaultErrorCode::INSTRUCTION_FETCH) {
        println!(
            "[FAULT] W^X VIOLATION (NX): attempted instruction fetch from non-executable page (cr2={:#x}, rip={:#x}, err={:?})",
            cr2,
            stack_frame.instruction_pointer.as_u64(),
            error_code,
        );
        crate::halt_forever();
    }

    if error_code.contains(
        PageFaultErrorCode::PROTECTION_VIOLATION | PageFaultErrorCode::CAUSED_BY_WRITE,
    ) {
        println!(
            "[FAULT] W^X VIOLATION (RO): attempted write to read-only page (cr2={:#x}, rip={:#x}, err={:?})",
            cr2,
            stack_frame.instruction_pointer.as_u64(),
            error_code,
        );
        crate::halt_forever();
    }

    println!("EXCEPTION: PAGE FAULT");
    println!("Accessed Address: {:?}", fault_addr);
    println!("Error Code: {:?}", error_code);
    println!("{:#?}", stack_frame);
    crate::halt_forever();
}

extern "x86-interrupt" fn double_fault_handler(
    stack_frame: InterruptStackFrame,
    _error_code: u64,
) -> ! {
    panic!("EXCEPTION: DOUBLE FAULT\n{:#?}", stack_frame);
}

// Lock-free, allocation-free hardware IRQ handlers (no mutexes or serial prints).
extern "x86-interrupt" fn virtio_net_irq_handler(_stack_frame: InterruptStackFrame) {
    let status = virtio::ack_net_interrupt_from_isr();
    NET_ISR_STATUS_MASK.fetch_or(status, Ordering::Relaxed);
    if status == 0 {
        NET_ISR_ZERO_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    NET_IRQ_PENDING.store(true, Ordering::Release);
    VIRTIO_NET_IRQS.fetch_add(1, Ordering::Relaxed);
    apic::eoi();
}

extern "x86-interrupt" fn lapic_timer_irq_handler(_stack_frame: InterruptStackFrame) {
    LAPIC_TIMER_IRQS.fetch_add(1, Ordering::Relaxed);
    apic::eoi();
}

extern "x86-interrupt" fn apic_spurious_irq_handler(_stack_frame: InterruptStackFrame) {
    APIC_SPURIOUS_IRQS.fetch_add(1, Ordering::Relaxed);
    // Spurious interrupts must not send LAPIC EOI (Intel SDM Vol. 3A).
}
