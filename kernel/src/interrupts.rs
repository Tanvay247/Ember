use core::sync::atomic::{AtomicU64, Ordering};
use lazy_static::lazy_static;
use pc_keyboard::{layouts, DecodedKey, HandleControl, Keyboard, ScancodeSet1};
use pic8259::ChainedPics;
use spin::Mutex;
use x86_64::instructions::port::Port;
use x86_64::structures::idt::{
    InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode,
};

use crate::{gdt, print, println, serial};

pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

pub static PICS: Mutex<ChainedPics> =
    Mutex::new(unsafe { ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET) });

static TIMER_TICKS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum InterruptIndex {
    Timer = PIC_1_OFFSET,
    Keyboard = PIC_1_OFFSET + 1,
    SerialCom1 = PIC_1_OFFSET + 4,
    SpuriousPic1 = PIC_1_OFFSET + 7,
}

impl InterruptIndex {
    fn as_u8(self) -> u8 {
        self as u8
    }

    fn as_usize(self) -> usize {
        usize::from(self.as_u8())
    }
}

lazy_static! {
    static ref KEYBOARD: Mutex<Keyboard<layouts::Us104Key, ScancodeSet1>> = Mutex::new(
        Keyboard::new(ScancodeSet1::new(), layouts::Us104Key, HandleControl::Ignore)
    );
}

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
        }

        idt[InterruptIndex::Timer.as_usize()].set_handler_fn(timer_interrupt_handler);
        idt[InterruptIndex::Keyboard.as_usize()].set_handler_fn(keyboard_interrupt_handler);
        idt[InterruptIndex::SerialCom1.as_usize()].set_handler_fn(serial_rx_interrupt_handler);
        idt[InterruptIndex::SpuriousPic1.as_usize()]
            .set_handler_fn(spurious_pic1_interrupt_handler);

        idt
    };
}

/// Loads the kernel Interrupt Descriptor Table.
pub fn init_idt() {
    IDT.load();
}

/// Initializes and remaps the chained 8259 PICs, masking all IRQs except
/// IRQ0 (PIT timer), IRQ1 (PS/2 keyboard), and IRQ4 (COM1 serial RX).
pub fn init_pics() {
    let pic1_mask: u8 = !((1 << 0) | (1 << 1) | (1 << 4));
    let pic2_mask: u8 = 0xFF;

    unsafe {
        let mut pics = PICS.lock();
        pics.initialize();
        pics.write_masks(pic1_mask, pic2_mask);
    }
}

unsafe fn send_eoi(index: InterruptIndex) {
    PICS.lock().notify_end_of_interrupt(index.as_u8());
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

    println!("EXCEPTION: PAGE FAULT");
    println!("Accessed Address: {:?}", Cr2::read());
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

extern "x86-interrupt" fn timer_interrupt_handler(_stack_frame: InterruptStackFrame) {
    let tick = TIMER_TICKS.fetch_add(1, Ordering::Relaxed) + 1;

    // Log once per ~1s (18 ticks at ~18.2 Hz) for the first 5 heartbeats to avoid flooding.
    if tick % 18 == 0 && tick <= 90 {
        println!("[TIMER] tick #{}", tick);
    }

    unsafe {
        send_eoi(InterruptIndex::Timer);
    }
}

extern "x86-interrupt" fn keyboard_interrupt_handler(_stack_frame: InterruptStackFrame) {
    let mut port = Port::new(0x60);
    let scancode: u8 = unsafe { port.read() };

    let mut keyboard = KEYBOARD.lock();
    if let Ok(Some(key_event)) = keyboard.add_byte(scancode) {
        if let Some(key) = keyboard.process_keyevent(key_event) {
            match key {
                DecodedKey::Unicode(character) => print!("{}", character),
                DecodedKey::RawKey(key) => print!("{:?}", key),
            }
        }
    }

    unsafe {
        send_eoi(InterruptIndex::Keyboard);
    }
}

extern "x86-interrupt" fn serial_rx_interrupt_handler(_stack_frame: InterruptStackFrame) {
    serial::handle_rx_interrupt();

    unsafe {
        send_eoi(InterruptIndex::SerialCom1);
    }
}

extern "x86-interrupt" fn spurious_pic1_interrupt_handler(_stack_frame: InterruptStackFrame) {
    // Read PIC1 In-Service Register (OCW3 = 0x0B): only send EOI if IRQ7 is genuinely in-service.
    let isr = unsafe {
        let mut cmd: Port<u8> = Port::new(0x20);
        cmd.write(0x0B);
        cmd.read()
    };

    if (isr & (1 << 7)) != 0 {
        unsafe {
            send_eoi(InterruptIndex::SpuriousPic1);
        }
    }
}
