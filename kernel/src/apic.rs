use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use x86_64::instructions::port::Port;
use x86_64::registers::model_specific::Msr;

pub const VIRTIO_NET_VECTOR: u8 = 0x30;
pub const LAPIC_TIMER_VECTOR: u8 = 0x31;
pub const APIC_SPURIOUS_VECTOR: u8 = 0xFF;

const IA32_APIC_BASE_MSR: u32 = 0x1B;
const APIC_BASE_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const APIC_GLOBAL_ENABLE: u64 = 1 << 11;
const APIC_X2APIC_ENABLE: u64 = 1 << 10;

const DEFAULT_LAPIC_BASE: u64 = 0xFEE0_0000;
pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
const IDENTITY_MAP_LIMIT: u64 = 0x1_0000_0000;

// LAPIC MMIO register offsets.
const LAPIC_REG_ID: u64 = 0x020;
const LAPIC_REG_VERSION: u64 = 0x030;
const LAPIC_REG_TPR: u64 = 0x080;
const LAPIC_REG_EOI: u64 = 0x0B0;
const LAPIC_REG_SVR: u64 = 0x0F0;
const LAPIC_REG_LVT_TIMER: u64 = 0x320;
const LAPIC_REG_LVT_LINT0: u64 = 0x350;
const LAPIC_REG_LVT_LINT1: u64 = 0x360;
const LAPIC_REG_LVT_ERROR: u64 = 0x370;
const LAPIC_REG_TIMER_ICR: u64 = 0x380;
const LAPIC_REG_TIMER_DCR: u64 = 0x3E0;

const LAPIC_SVR_SW_ENABLE: u32 = 1 << 8;
const LAPIC_LVT_MASKED: u32 = 1 << 16;
const LAPIC_TIMER_DIV_128: u32 = 0xB;
const APIC_BUS_TICKS_PER_US: u64 = 8; // ~1 GHz / 128 divider = 7.8125 ticks/us

// IOAPIC MMIO registers.
const IOAPIC_REGSEL_OFFSET: u64 = 0x00;
const IOAPIC_IOWIN_OFFSET: u64 = 0x10;
const IOAPIC_REG_VER: u32 = 0x01;
const IOAPIC_REG_REDTBL_BASE: u32 = 0x10;

static LAPIC_BASE_ADDR: AtomicU64 = AtomicU64::new(DEFAULT_LAPIC_BASE);
static LAPIC_INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Metadata read from the Local APIC during initialization.
#[derive(Debug, Clone, Copy)]
pub struct ApicInfo {
    pub lapic_base: u64,
    pub ioapic_base: u64,
    pub lapic_id: u8,
    pub lapic_version: u8,
}

#[inline]
unsafe fn lapic_read(base: u64, offset: u64) -> u32 {
    unsafe { read_volatile((base + offset) as *const u32) }
}

#[inline]
unsafe fn lapic_write(base: u64, offset: u64, val: u32) {
    unsafe { write_volatile((base + offset) as *mut u32, val) }
}

#[inline]
unsafe fn ioapic_read(reg: u32) -> u32 {
    unsafe {
        write_volatile((IOAPIC_BASE + IOAPIC_REGSEL_OFFSET) as *mut u32, reg);
        read_volatile((IOAPIC_BASE + IOAPIC_IOWIN_OFFSET) as *const u32)
    }
}

#[inline]
unsafe fn ioapic_write(reg: u32, val: u32) {
    unsafe {
        write_volatile((IOAPIC_BASE + IOAPIC_REGSEL_OFFSET) as *mut u32, reg);
        write_volatile((IOAPIC_BASE + IOAPIC_IOWIN_OFFSET) as *mut u32, val);
    }
}

/// Initializes the xAPIC Local APIC in flat physical-destination mode.
pub fn init() -> ApicInfo {
    // Mask legacy 8259 PIC IMRs (KVM creates PIC+IOAPIC under KVM_CREATE_IRQCHIP).
    unsafe {
        Port::<u8>::new(0x21).write(0xFF);
        Port::<u8>::new(0xA1).write(0xFF);
    }

    let mut msr = Msr::new(IA32_APIC_BASE_MSR);
    let mut apic_msr = unsafe { msr.read() };

    assert_eq!(
        apic_msr & APIC_X2APIC_ENABLE,
        0,
        "x2APIC mode is active; xAPIC MMIO expected"
    );

    if (apic_msr & APIC_GLOBAL_ENABLE) == 0 {
        apic_msr |= APIC_GLOBAL_ENABLE;
        unsafe { msr.write(apic_msr) };
    }

    let lapic_base = apic_msr & APIC_BASE_ADDR_MASK;
    assert!(
        lapic_base != 0 && lapic_base + 0x1000 <= IDENTITY_MAP_LIMIT,
        "LAPIC base {:#x} outside 4 GiB identity map",
        lapic_base
    );

    LAPIC_BASE_ADDR.store(lapic_base, Ordering::Release);

    let (lapic_id, lapic_version) = unsafe {
        let id = ((lapic_read(lapic_base, LAPIC_REG_ID) >> 24) & 0xFF) as u8;
        let ver = (lapic_read(lapic_base, LAPIC_REG_VERSION) & 0xFF) as u8;

        // Accept all external interrupt priorities.
        lapic_write(lapic_base, LAPIC_REG_TPR, 0);

        // Mask unused local vector table entries cleanly before software enable.
        lapic_write(lapic_base, LAPIC_REG_LVT_TIMER, LAPIC_LVT_MASKED);
        lapic_write(lapic_base, LAPIC_REG_LVT_LINT0, LAPIC_LVT_MASKED);
        lapic_write(lapic_base, LAPIC_REG_LVT_LINT1, LAPIC_LVT_MASKED);
        lapic_write(lapic_base, LAPIC_REG_LVT_ERROR, LAPIC_LVT_MASKED);

        // Software-enable LAPIC with spurious vector 0xFF.
        lapic_write(
            lapic_base,
            LAPIC_REG_SVR,
            LAPIC_SVR_SW_ENABLE | (APIC_SPURIOUS_VECTOR as u32),
        );

        (id, ver)
    };

    LAPIC_INITIALIZED.store(true, Ordering::Release);

    ApicInfo {
        lapic_base,
        ioapic_base: IOAPIC_BASE,
        lapic_id,
        lapic_version,
    }
}

/// Arms the Local APIC timer in tickless one-shot mode for approximately `delay_us`.
pub fn arm_oneshot_timer_us(delay_us: u64) {
    let lapic_base = LAPIC_BASE_ADDR.load(Ordering::Acquire);
    let ticks = delay_us
        .saturating_mul(APIC_BUS_TICKS_PER_US)
        .clamp(1, u32::MAX as u64) as u32;
    unsafe {
        lapic_write(lapic_base, LAPIC_REG_TIMER_DCR, LAPIC_TIMER_DIV_128);
        lapic_write(lapic_base, LAPIC_REG_LVT_TIMER, LAPIC_TIMER_VECTOR as u32);
        lapic_write(lapic_base, LAPIC_REG_TIMER_ICR, ticks);
    }
}

/// Stops and masks the LAPIC timer (safe no-op if `apic::init()` has not yet run).
pub fn stop_timer() {
    if !LAPIC_INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let lapic_base = LAPIC_BASE_ADDR.load(Ordering::Acquire);
    unsafe {
        lapic_write(lapic_base, LAPIC_REG_TIMER_ICR, 0);
        lapic_write(
            lapic_base,
            LAPIC_REG_LVT_TIMER,
            LAPIC_LVT_MASKED | (LAPIC_TIMER_VECTOR as u32),
        );
    }
}

/// Sends an End-Of-Interrupt (EOI) signal to the Local APIC.
///
/// Must be called only for real interrupt vectors (never for the spurious vector).
#[inline]
pub fn eoi() {
    let lapic_base = LAPIC_BASE_ADDR.load(Ordering::Relaxed);
    unsafe {
        lapic_write(lapic_base, LAPIC_REG_EOI, 0);
    }
}

/// Routes an external IOAPIC Global System Interrupt (`gsi`) to `vector` on `dest_apic_id`.
pub fn route_ioapic_irq(gsi: u32, vector: u8, dest_apic_id: u8) {
    unsafe {
        let ver = ioapic_read(IOAPIC_REG_VER);
        let max_redir = (ver >> 16) & 0xFF;
        assert!(
            gsi <= max_redir,
            "IOAPIC GSI {} exceeds max_redir {}",
            gsi,
            max_redir
        );

        let low_reg = IOAPIC_REG_REDTBL_BASE + 2 * gsi;
        let high_reg = low_reg + 1;

        let high = (dest_apic_id as u32) << 24;
        // Fixed delivery (000), Physical destination (0), Active High (0), Edge-triggered (0), Unmasked (0).
        let low = vector as u32;

        // Configure destination before unmasking the redirection entry.
        ioapic_write(high_reg, high);
        ioapic_write(low_reg, low);
    }
}
