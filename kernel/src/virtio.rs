use alloc::vec;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use virtio_drivers::device::blk::{SECTOR_SIZE, VirtIOBlk};
use virtio_drivers::device::net::VirtIONetRaw;
use virtio_drivers::device::rng::VirtIORng;
use virtio_drivers::transport::mmio::{MmioTransport, VirtIOHeader};
use virtio_drivers::transport::{DeviceStatus, DeviceType, InterruptStatus, Transport};
use virtio_drivers::{BufferDirection, Hal, PAGE_SIZE, PhysAddr, Result as VirtioResult};
use x86_64::PhysAddr as X86PhysAddr;
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::memory;

const IDENTITY_MAP_LIMIT: u64 = 0x1_0000_0000;
const BLK_TEST_SIGNATURE: &[u8] = b"EMBERFS1";
pub const NET_QUEUE_SIZE: usize = 64;
const VIRTIO_MMIO_QUEUE_SEL_OFFSET: u64 = 0x30;
const VIRTIO_MMIO_QUEUE_READY_OFFSET: u64 = 0x44;
const VIRTIO_MMIO_INTERRUPT_STATUS_OFFSET: u64 = 0x60;
const VIRTIO_MMIO_INTERRUPT_ACK_OFFSET: u64 = 0x64;
const VIRTIO_MMIO_STATUS_OFFSET: u64 = 0x70;

/// Thin wrapper over `MmioTransport<'static>` enforcing strict VirtIO Spec §3.1.1 status
/// transitions (`0x0 -> 0x1 (ACKNOWLEDGE) -> 0x3 (ACKNOWLEDGE | DRIVER)`) required by Firecracker.
pub struct StrictMmioTransport(MmioTransport<'static>);

impl StrictMmioTransport {
    pub fn new(inner: MmioTransport<'static>) -> Self {
        Self(inner)
    }
}

impl Transport for StrictMmioTransport {
    fn device_type(&self) -> DeviceType {
        self.0.device_type()
    }

    fn read_device_features(&mut self) -> u64 {
        let features = self.0.read_device_features();
        if self.0.device_type() == DeviceType::Network {
            // Keep only non-offload base features (MAC, STATUS, INDIRECT_DESC, VERSION_1)
            // and mask CSUM/GUEST_CSUM/TSO/UFO/MRG_RXBUF/RING_EVENT_IDX so Firecracker tap0
            // delivers complete frames with 12-byte Modern headers and unconditional IRQs.
            const NET_SAFE_FEATURES: u64 =
                (1 << 5)    // VIRTIO_NET_F_MAC
                | (1 << 16) // VIRTIO_NET_F_STATUS
                | (1 << 28) // VIRTIO_RING_F_INDIRECT_DESC
                | (1 << 32); // VIRTIO_F_VERSION_1
            let masked = features & NET_SAFE_FEATURES;
            NET_OFFERED_FEATURES.store(features, Ordering::Release);
            NET_MASKED_FEATURES.store(masked, Ordering::Release);
            masked
        } else {
            features
        }
    }

    fn write_driver_features(&mut self, driver_features: u64) {
        if self.0.device_type() == DeviceType::Network {
            NET_WRITTEN_FEATURES.store(driver_features, Ordering::Release);
        }
        self.0.write_driver_features(driver_features);
    }

    fn max_queue_size(&mut self, queue: u16) -> u32 {
        self.0.max_queue_size(queue)
    }

    fn notify(&mut self, queue: u16) {
        self.0.notify(queue);
    }

    fn get_status(&self) -> DeviceStatus {
        self.0.get_status()
    }

    fn set_status(&mut self, status: DeviceStatus) {
        if status == (DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER)
            && self.0.get_status().is_empty()
        {
            self.0.set_status(DeviceStatus::ACKNOWLEDGE);
        }
        self.0.set_status(status);
    }

    fn set_guest_page_size(&mut self, guest_page_size: u32) {
        self.0.set_guest_page_size(guest_page_size);
    }

    fn requires_legacy_layout(&self) -> bool {
        self.0.requires_legacy_layout()
    }

    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
    ) {
        if self.0.device_type() == DeviceType::Network {
            if queue == 0 {
                NET_RX_DESC_PA.store(descriptors, Ordering::Release);
                NET_RX_DRIVER_PA.store(driver_area, Ordering::Release);
                NET_RX_DEVICE_PA.store(device_area, Ordering::Release);
                NET_RX_QUEUE_NUM.store(size, Ordering::Release);
            } else if queue == 1 {
                NET_TX_DESC_PA.store(descriptors, Ordering::Release);
                NET_TX_DRIVER_PA.store(driver_area, Ordering::Release);
                NET_TX_DEVICE_PA.store(device_area, Ordering::Release);
                NET_TX_QUEUE_NUM.store(size, Ordering::Release);
            }
        }
        self.0
            .queue_set(queue, size, descriptors, driver_area, device_area);
    }

    fn queue_unset(&mut self, queue: u16) {
        self.0.queue_unset(queue);
    }

    fn queue_used(&mut self, queue: u16) -> bool {
        self.0.queue_used(queue)
    }

    fn ack_interrupt(&mut self) -> InterruptStatus {
        self.0.ack_interrupt()
    }

    fn read_config_generation(&self) -> u32 {
        self.0.read_config_generation()
    }

    fn read_config_space<T: FromBytes + IntoBytes>(&self, offset: usize) -> VirtioResult<T> {
        self.0.read_config_space(offset)
    }

    fn write_config_space<T: IntoBytes + Immutable>(
        &mut self,
        offset: usize,
        value: T,
    ) -> VirtioResult<()> {
        self.0.write_config_space(offset, value)
    }
}

pub type EmberVirtioNet = VirtIONetRaw<EmberHal, StrictMmioTransport, NET_QUEUE_SIZE>;
pub type EmberVirtioBlk = VirtIOBlk<EmberHal, StrictMmioTransport>;
pub type EmberVirtioRng = VirtIORng<EmberHal, StrictMmioTransport>;

static DMA_ZERO_COPY_SHARES: AtomicU64 = AtomicU64::new(0);
static DMA_BOUNCE_COPIES: AtomicU64 = AtomicU64::new(0);
static NET_MMIO_BASE: AtomicU64 = AtomicU64::new(0);
static NET_OFFERED_FEATURES: AtomicU64 = AtomicU64::new(0);
static NET_MASKED_FEATURES: AtomicU64 = AtomicU64::new(0);
static NET_WRITTEN_FEATURES: AtomicU64 = AtomicU64::new(0);
static NET_RX_DESC_PA: AtomicU64 = AtomicU64::new(0);
static NET_RX_DRIVER_PA: AtomicU64 = AtomicU64::new(0);
static NET_RX_DEVICE_PA: AtomicU64 = AtomicU64::new(0);
static NET_RX_QUEUE_NUM: AtomicU32 = AtomicU32::new(0);
static NET_TX_DESC_PA: AtomicU64 = AtomicU64::new(0);
static NET_TX_DRIVER_PA: AtomicU64 = AtomicU64::new(0);
static NET_TX_DEVICE_PA: AtomicU64 = AtomicU64::new(0);
static NET_TX_QUEUE_NUM: AtomicU32 = AtomicU32::new(0);

/// Reads raw `avail.idx` and `used.idx` for RX (`queue=0`) and TX (`queue=1`) directly
/// from physical ring memory (`driver_area + 2`, `device_area + 2`) via volatile reads.
pub fn net_ring_indices() -> (u16, u16, u16, u16) {
    let rx_drv = NET_RX_DRIVER_PA.load(Ordering::Acquire);
    let rx_dev = NET_RX_DEVICE_PA.load(Ordering::Acquire);
    let tx_drv = NET_TX_DRIVER_PA.load(Ordering::Acquire);
    let tx_dev = NET_TX_DEVICE_PA.load(Ordering::Acquire);
    // SAFETY: Stored physical addresses originate from `EmberHal::dma_alloc` in the < 4 GiB identity map.
    unsafe {
        let rx_avail = if rx_drv != 0 {
            core::ptr::read_volatile((rx_drv + 2) as *const u16)
        } else {
            0
        };
        let rx_used = if rx_dev != 0 {
            core::ptr::read_volatile((rx_dev + 2) as *const u16)
        } else {
            0
        };
        let tx_avail = if tx_drv != 0 {
            core::ptr::read_volatile((tx_drv + 2) as *const u16)
        } else {
            0
        };
        let tx_used = if tx_dev != 0 {
            core::ptr::read_volatile((tx_dev + 2) as *const u16)
        } else {
            0
        };
        (rx_avail, rx_used, tx_avail, tx_used)
    }
}

/// Logs `ember.debug_net=1` feature negotiation, MMIO QueueReady/Status readback, and raw RX ring headers.
pub fn print_net_debug_init() {
    let base = NET_MMIO_BASE.load(Ordering::Acquire);
    let offered = NET_OFFERED_FEATURES.load(Ordering::Acquire);
    let masked = NET_MASKED_FEATURES.load(Ordering::Acquire);
    let written = NET_WRITTEN_FEATURES.load(Ordering::Acquire);
    println!(
        "[CHK-NET-FEAT] offered={:#x} masked={:#x} written={:#x}",
        offered, masked, written
    );

    let rx_desc = NET_RX_DESC_PA.load(Ordering::Acquire);
    let rx_drv = NET_RX_DRIVER_PA.load(Ordering::Acquire);
    let rx_dev = NET_RX_DEVICE_PA.load(Ordering::Acquire);
    let rx_num = NET_RX_QUEUE_NUM.load(Ordering::Acquire);
    let tx_desc = NET_TX_DESC_PA.load(Ordering::Acquire);
    let tx_drv = NET_TX_DRIVER_PA.load(Ordering::Acquire);
    let tx_dev = NET_TX_DEVICE_PA.load(Ordering::Acquire);
    let tx_num = NET_TX_QUEUE_NUM.load(Ordering::Acquire);

    let (status, rx_ready, tx_ready) = if base != 0 {
        unsafe {
            let st = core::ptr::read_volatile((base + VIRTIO_MMIO_STATUS_OFFSET) as *const u32);
            core::ptr::write_volatile((base + VIRTIO_MMIO_QUEUE_SEL_OFFSET) as *mut u32, 0);
            let rx_r =
                core::ptr::read_volatile((base + VIRTIO_MMIO_QUEUE_READY_OFFSET) as *const u32);
            core::ptr::write_volatile((base + VIRTIO_MMIO_QUEUE_SEL_OFFSET) as *mut u32, 1);
            let tx_r =
                core::ptr::read_volatile((base + VIRTIO_MMIO_QUEUE_READY_OFFSET) as *const u32);
            (st, rx_r, tx_r)
        }
    } else {
        (0, 0, 0)
    };
    println!(
        "[CHK-NET-MMIO] status={:#x} rx(num={},ready={},desc={:#x},avail={:#x},used={:#x}) tx(num={},ready={},desc={:#x},avail={:#x},used={:#x})",
        status, rx_num, rx_ready, rx_desc, rx_drv, rx_dev, tx_num, tx_ready, tx_desc, tx_drv, tx_dev
    );

    if rx_desc != 0 && rx_drv != 0 && rx_dev != 0 {
        // SAFETY: Ring memory originates from `EmberHal::dma_alloc` in the < 4 GiB identity map.
        unsafe {
            let d0_addr = core::ptr::read_volatile(rx_desc as *const u64);
            let d0_len = core::ptr::read_volatile((rx_desc + 8) as *const u32);
            let d0_flags = core::ptr::read_volatile((rx_desc + 12) as *const u16);
            let d0_next = core::ptr::read_volatile((rx_desc + 14) as *const u16);
            let a_flags = core::ptr::read_volatile(rx_drv as *const u16);
            let a_idx = core::ptr::read_volatile((rx_drv + 2) as *const u16);
            let a_r0 = core::ptr::read_volatile((rx_drv + 4) as *const u16);
            let a_r1 = core::ptr::read_volatile((rx_drv + 6) as *const u16);
            let u_flags = core::ptr::read_volatile(rx_dev as *const u16);
            let u_idx = core::ptr::read_volatile((rx_dev + 2) as *const u16);
            println!(
                "[CHK-NET-RING] desc0=(addr={:#x},len={},flags={:#x},next={}) avail=(flags={:#x},idx={},r0={},r1={}) used=(flags={:#x},idx={})",
                d0_addr, d0_len, d0_flags, d0_next, a_flags, a_idx, a_r0, a_r1, u_flags, u_idx
            );
        }
    }
}

/// Returns `(dma_zero_copy_shares, dma_bounce_copies)` observed by `EmberHal::share`.
pub fn dma_stats() -> (u64, u64) {
    (
        DMA_ZERO_COPY_SHARES.load(Ordering::Relaxed),
        DMA_BOUNCE_COPIES.load(Ordering::Relaxed),
    )
}

/// Resets the DMA zero-copy and bounce-copy counters.
pub fn reset_dma_stats() {
    DMA_ZERO_COPY_SHARES.store(0, Ordering::Relaxed);
    DMA_BOUNCE_COPIES.store(0, Ordering::Relaxed);
}

/// Acknowledges any pending `virtio-net` MMIO interrupt directly without taking locks.
///
/// Safe to invoke both from the IDT interrupt handler (`IF=0`) and during pre-enable cleanup.
#[inline]
pub fn ack_net_interrupt_from_isr() -> u32 {
    let base = NET_MMIO_BASE.load(Ordering::Acquire);
    if base == 0 {
        return 0;
    }

    // SAFETY: `NET_MMIO_BASE` is verified to lie inside the 4 GiB identity map before being stored.
    unsafe {
        let status =
            core::ptr::read_volatile((base + VIRTIO_MMIO_INTERRUPT_STATUS_OFFSET) as *const u32);
        if status != 0 {
            core::ptr::write_volatile((base + VIRTIO_MMIO_INTERRUPT_ACK_OFFSET) as *mut u32, status);
        }
        status
    }
}

/// Non-destructively reads the raw `virtio-net` MMIO `InterruptStatus` register (`+0x60`).
#[inline]
pub fn read_net_interrupt_status_raw() -> u32 {
    let base = NET_MMIO_BASE.load(Ordering::Acquire);
    if base == 0 {
        return 0;
    }
    unsafe { core::ptr::read_volatile((base + VIRTIO_MMIO_INTERRUPT_STATUS_OFFSET) as *const u32) }
}

/// Initialized VirtIO devices discovered from the PVH command line.
pub struct VirtioDevices {
    pub net: Option<EmberVirtioNet>,
    pub net_mmio_base: u64,
    pub net_irq: u32,
    pub blk: Option<EmberVirtioBlk>,
    pub rng: Option<EmberVirtioRng>,
}

/// Parsed VirtIO-MMIO device descriptor from the kernel command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioMmioDeviceInfo {
    pub base: u64,
    pub size: usize,
    pub irq: u32,
}

/// Hardware Abstraction Layer for `virtio-drivers` over Ember's 4 GiB identity-mapped RAM.
pub struct EmberHal;

unsafe impl Hal for EmberHal {
    fn dma_alloc(pages: usize, _direction: BufferDirection) -> (PhysAddr, NonNull<u8>) {
        let paddr = memory::alloc_contiguous_pages(pages)
            .expect("virtio DMA allocation failed (out of physical frames)");
        let raw_ptr = paddr.as_u64() as *mut u8;

        // Zero-initialize all allocated DMA pages as required by VirtIO ring/descriptor specs.
        unsafe {
            core::ptr::write_bytes(raw_ptr, 0, pages * PAGE_SIZE);
        }

        let vaddr = NonNull::new(raw_ptr).expect("DMA physical address must be non-null");
        (paddr.as_u64(), vaddr)
    }

    unsafe fn dma_dealloc(paddr: PhysAddr, _vaddr: NonNull<u8>, pages: usize) -> i32 {
        memory::dealloc_contiguous_pages(X86PhysAddr::new(paddr), pages);
        0
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, size: usize) -> NonNull<u8> {
        let end = paddr
            .checked_add(size as u64)
            .expect("MMIO region address overflow");
        assert!(
            end <= IDENTITY_MAP_LIMIT,
            "MMIO region {:#x}..{:#x} exceeds 4 GiB identity map",
            paddr,
            end
        );
        NonNull::new(paddr as *mut u8).expect("MMIO physical address must be non-null")
    }

    unsafe fn share(buffer: NonNull<[u8]>, direction: BufferDirection) -> PhysAddr {
        let len = buffer.len();
        let vaddr = buffer.as_ptr() as *const u8 as u64;

        if vaddr
            .checked_add(len as u64)
            .is_some_and(|end| end <= IDENTITY_MAP_LIMIT)
        {
            DMA_ZERO_COPY_SHARES.fetch_add(1, Ordering::Relaxed);
            return vaddr;
        }

        // Buffer lives outside the 4 GiB identity map (e.g., kernel heap at 0x4444_4444_0000);
        // allocate a temporary contiguous DMA bounce buffer inside identity-mapped physical RAM.
        DMA_BOUNCE_COPIES.fetch_add(1, Ordering::Relaxed);
        let pages = len.div_ceil(PAGE_SIZE).max(1);
        let (paddr, dma_ptr) = Self::dma_alloc(pages, direction);

        if matches!(direction, BufferDirection::DriverToDevice | BufferDirection::Both) && len > 0 {
            core::ptr::copy_nonoverlapping(vaddr as *const u8, dma_ptr.as_ptr(), len);
        }

        paddr
    }

    unsafe fn unshare(paddr: PhysAddr, buffer: NonNull<[u8]>, direction: BufferDirection) {
        let len = buffer.len();
        let vaddr = buffer.as_ptr() as *mut u8 as u64;

        if vaddr
            .checked_add(len as u64)
            .is_some_and(|end| end <= IDENTITY_MAP_LIMIT)
            && paddr == vaddr
        {
            return;
        }

        if matches!(direction, BufferDirection::DeviceToDriver | BufferDirection::Both) && len > 0 {
            core::ptr::copy_nonoverlapping(paddr as *const u8, vaddr as *mut u8, len);
        }

        let pages = len.div_ceil(PAGE_SIZE).max(1);
        let dma_ptr = NonNull::new_unchecked(paddr as *mut u8);
        let _ = Self::dma_dealloc(paddr, dma_ptr, pages);
    }
}

fn parse_size(s: &str) -> Option<usize> {
    if let Some(num) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
        num.parse::<usize>().ok()?.checked_mul(1024)
    } else if let Some(num) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        num.parse::<usize>().ok()?.checked_mul(1024 * 1024)
    } else {
        s.parse::<usize>().ok()
    }
}

fn parse_addr(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

/// Parses all `virtio_mmio.device=<size>@<base>:<irq>[:<id>]` parameters from `cmdline`.
pub fn parse_cmdline_devices(cmdline: &str) -> Vec<VirtioMmioDeviceInfo> {
    let mut devices = Vec::new();

    for token in cmdline.split_ascii_whitespace() {
        let Some(spec) = token.strip_prefix("virtio_mmio.device=") else {
            continue;
        };
        let Some((size_str, rest)) = spec.split_once('@') else {
            continue;
        };
        let Some((base_str, irq_rest)) = rest.split_once(':') else {
            continue;
        };
        let Some(irq_str) = irq_rest.split(':').next() else {
            continue;
        };

        if let (Some(size), Some(base), Ok(irq)) =
            (parse_size(size_str), parse_addr(base_str), irq_str.parse::<u32>())
        {
            devices.push(VirtioMmioDeviceInfo { base, size, irq });
        }
    }

    devices
}

/// Probes all VirtIO-MMIO devices from `cmdline`, initializing `virtio-net` and `virtio-blk`.
pub fn probe_and_init_devices(cmdline: &str) -> VirtioDevices {
    let devices = parse_cmdline_devices(cmdline);
    assert!(
        !devices.is_empty(),
        "no virtio_mmio.device=... entries found in cmdline"
    );

    let mut net_dev = None;
    let mut net_mmio_base = 0u64;
    let mut net_irq = 0u32;
    let mut blk_dev = None;
    let mut rng_dev = None;

    for dev in devices {
        let header = unsafe { EmberHal::mmio_phys_to_virt(dev.base, dev.size) }.cast::<VirtIOHeader>();
        let transport: MmioTransport<'static> = unsafe { MmioTransport::new(header, dev.size) }
            .unwrap_or_else(|err| panic!("failed to open MMIO at {:#x}: {:?}", dev.base, err));

        let version = transport.version();
        let dev_type = transport.device_type();
        let transport = StrictMmioTransport::new(transport);
        println!(
            "[VIRTIO] mmio@{:#x} size={} irq={} version={:?} type={:?}",
            dev.base, dev.size, dev.irq, version, dev_type
        );

        match dev_type {
            DeviceType::Network => {
                let mut net = EmberVirtioNet::new(transport)
                    .expect("failed to initialize virtio-net");
                net.enable_interrupts();
                let mac = net.mac_address();
                println!(
                    "[VIRTIO-NET] MAC = {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                    mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
                );
                NET_MMIO_BASE.store(dev.base, Ordering::Release);
                net_mmio_base = dev.base;
                net_irq = dev.irq;
                net_dev = Some(net);
            }
            DeviceType::Block => {
                let mut blk = EmberVirtioBlk::new(transport)
                    .expect("failed to initialize virtio-blk");
                let sectors = blk.capacity();
                let kib = sectors.saturating_mul(SECTOR_SIZE as u64) / 1024;
                println!("[VIRTIO-BLK] capacity = {} sectors ({} KiB)", sectors, kib);

                // Allocate the read buffer on the heap (0x4444_4444_...) to exercise Hal::share/unshare.
                let mut sector0 = vec![0u8; SECTOR_SIZE];
                blk.read_blocks(0, &mut sector0)
                    .expect("failed to read sector 0 from virtio-blk");

                let sig_len = BLK_TEST_SIGNATURE.len();
                assert_eq!(
                    &sector0[..sig_len],
                    BLK_TEST_SIGNATURE,
                    "virtio-blk sector 0 signature mismatch"
                );
                let sig_str = core::str::from_utf8(&sector0[..sig_len]).unwrap();
                println!("[VIRTIO-BLK] sector 0 signature = \"{}\" (OK)", sig_str);
                blk_dev = Some(blk);
            }
            DeviceType::EntropySource => {
                let rng = EmberVirtioRng::new(transport)
                    .expect("failed to initialize virtio-rng");
                println!("[VIRTIO-RNG] Hardware entropy source ready (irq={})", dev.irq);
                rng_dev = Some(rng);
            }
            other => {
                println!("[VIRTIO] skipping unhandled device type {:?}", other);
            }
        }
    }

    assert!(net_dev.is_some(), "virtio-net device not found");
    assert!(blk_dev.is_some(), "virtio-blk device not found");

    VirtioDevices {
        net: net_dev,
        net_mmio_base,
        net_irq,
        blk: blk_dev,
        rng: rng_dev,
    }
}
