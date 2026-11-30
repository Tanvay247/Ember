use core::fmt;
use lazy_static::lazy_static;
use spin::Mutex;
use uart_16550::SerialPort;
use x86_64::instructions::port::Port;

const COM1_PORT: u16 = 0x3F8;

lazy_static! {
    pub static ref SERIAL1: Mutex<SerialPort> = {
        let mut serial_port = unsafe { SerialPort::new(COM1_PORT) };
        serial_port.init();

        // uart_16550's init() sets IER (0x3F9) = 0x01 and FCR (0x3FA) = 0xC7 (14-byte trigger).
        // Set a 1-byte RX FIFO trigger (0x07) and explicitly confirm Received Data Available IRQ (0x01).
        unsafe {
            let mut ier: Port<u8> = Port::new(COM1_PORT + 1);
            let mut fcr: Port<u8> = Port::new(COM1_PORT + 2);
            fcr.write(0x07);
            ier.write(0x01);
        }

        Mutex::new(serial_port)
    };
}

/// Drains pending COM1 RX bytes and echoes printable ASCII characters over serial.
pub fn handle_rx_interrupt() {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut serial = SERIAL1.lock();
        while let Ok(byte) = serial.try_receive() {
            match byte {
                b'\r' | b'\n' => serial.send(b'\n'),
                0x08 | 0x7F => serial.send(8),
                b if b.is_ascii_graphic() || b == b' ' => serial.send(b),
                _ => {}
            }
        }
    });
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
