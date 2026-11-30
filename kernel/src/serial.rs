use core::fmt;
use lazy_static::lazy_static;
use spin::Mutex;
use uart_16550::SerialPort;
use x86_64::instructions::port::Port;

const COM1_PORT: u16 = 0x3F8;
const COM1_LSR_PORT: u16 = COM1_PORT + 5;
const COM1_LSR_TEMT: u8 = 0x40;

lazy_static! {
    pub static ref SERIAL1: Mutex<SerialPort> = {
        let mut serial_port = unsafe { SerialPort::new(COM1_PORT) };
        serial_port.init();

        // Keep COM1 interrupts disabled until VirtIO/IRQ support is configured.
        unsafe {
            let mut ier: Port<u8> = Port::new(COM1_PORT + 1);
            ier.write(0x00);
        }

        Mutex::new(serial_port)
    };
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    use x86_64::instructions::interrupts;

    // Disable interrupts while holding SERIAL1 so interrupt handlers cannot deadlock on the spinlock.
    interrupts::without_interrupts(|| {
        SERIAL1
            .lock()
            .write_fmt(args)
            .expect("Printing to serial failed");
    });
}

/// Waits briefly for COM1's TX shift register to drain (`LSR.TEMT`) before VM teardown.
pub fn flush() {
    let mut lsr: Port<u8> = Port::new(COM1_LSR_PORT);
    for _ in 0..100_000 {
        let status = unsafe { lsr.read() };
        if (status & COM1_LSR_TEMT) != 0 {
            break;
        }
        core::hint::spin_loop();
    }
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::serial::_print(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));

    ($fmt:expr) => ($crate::print!(concat!($fmt, "\n")));

    ($fmt:expr, $($arg:tt)*) => (
        $crate::print!(
            concat!($fmt, "\n"),
            $($arg)*
        )
    );
}
