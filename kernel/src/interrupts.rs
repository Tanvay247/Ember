use lazy_static::lazy_static;
use x86_64::structures::idt::{
    InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode,
};

use crate::{gdt, println};

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();

        idt.breakpoint.set_handler_fn(breakpoint_handler);
        idt.general_protection_fault
            .set_handler_fn(general_protection_fault_handler);
        idt.page_fault.set_handler_fn(page_fault_handler);

        unsafe {
            idt.double_fault
                .set_handler_fn(double_fault_handler)
                .set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX);
            idt.page_fault
                .set_handler_fn(page_fault_handler)
                .set_stack_index(gdt::PAGE_FAULT_IST_INDEX);
        }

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
