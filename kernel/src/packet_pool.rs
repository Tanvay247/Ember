use crate::memory;

/// VirtIO spec §5.1.6.3.1 / Firecracker `MAX_BUFFER_SIZE` (65,562 bytes) rounded up to
/// 17 x 4 KiB pages (68 KiB) so every single-descriptor RX slot accommodates maximum TAP
/// frames without `VIRTIO_NET_F_MRG_RXBUF` or DMA bounce copies.
pub const RX_SLOT_SIZE: usize = 17 * 4096;
pub const TX_SLOT_SIZE: usize = 2048;
pub const RX_SLOTS: usize = 32;
pub const TX_SLOTS: usize = 32;
pub const TOTAL_SLOTS: usize = RX_SLOTS + TX_SLOTS;

const PAGE_SIZE: usize = 4096;
const RX_POOL_BYTES: usize = RX_SLOTS * RX_SLOT_SIZE;
const TX_POOL_BYTES: usize = TX_SLOTS * TX_SLOT_SIZE;
const POOL_BYTES: usize = RX_POOL_BYTES + TX_POOL_BYTES;
const POOL_PAGES: usize = POOL_BYTES / PAGE_SIZE;

/// Owned index handle into the fixed DMA-resident `PacketPool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotId(u8);

impl SlotId {
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// Contiguous, 64-byte cache-line-aligned DMA buffer slab inside identity-mapped RAM (< 4 GiB).
///
/// Every slot lives at a pinned physical address (`vaddr == paddr`), eliminating bounce-buffer
/// copies and per-packet heap allocations on the VirtIO network hot path.
pub struct PacketPool {
    base_paddr: u64,
    in_flight: [bool; TOTAL_SLOTS],
    rx_free: [u8; RX_SLOTS],
    rx_free_len: usize,
    tx_free: [u8; TX_SLOTS],
    tx_free_len: usize,
}

impl PacketPool {
    /// Allocates and zeroes the contiguous RX (68 KiB/slot) + TX (2 KiB/slot) DMA slab.
    pub fn new() -> Self {
        let paddr = memory::alloc_contiguous_pages(POOL_PAGES)
            .expect("failed to allocate contiguous DMA pages for PacketPool");
        let base_paddr = paddr.as_u64();

        // 4 KiB alignment guarantees 64-byte cache-line alignment for every 2048-byte slot.
        debug_assert!(base_paddr % 64 == 0);

        // Zero only TX slots and the first cache line of each RX slot (RX payloads beyond
        // hdr_len + pkt_len are never read before device DMA writes them), avoiding a ~2.2 MiB memset at boot.
        unsafe {
            for slot in 0..RX_SLOTS {
                let ptr = (base_paddr as usize + slot * RX_SLOT_SIZE) as *mut u8;
                core::ptr::write_bytes(ptr, 0, 64);
            }
            let tx_base = (base_paddr as usize + RX_POOL_BYTES) as *mut u8;
            core::ptr::write_bytes(tx_base, 0, TX_POOL_BYTES);
        }

        let mut rx_free = [0u8; RX_SLOTS];
        for (i, slot) in rx_free.iter_mut().enumerate() {
            *slot = i as u8;
        }

        let mut tx_free = [0u8; TX_SLOTS];
        for (i, slot) in tx_free.iter_mut().enumerate() {
            *slot = (RX_SLOTS + i) as u8;
        }

        Self {
            base_paddr,
            in_flight: [false; TOTAL_SLOTS],
            rx_free,
            rx_free_len: RX_SLOTS,
            tx_free,
            tx_free_len: TX_SLOTS,
        }
    }

    #[inline]
    pub fn tx_free_count(&self) -> usize {
        self.tx_free_len
    }

    #[inline]
    #[allow(dead_code)]
    pub fn tx_capacity(&self) -> usize {
        TX_SLOTS
    }

    #[inline]
    pub fn acquire_rx(&mut self) -> Option<SlotId> {
        if self.rx_free_len == 0 {
            return None;
        }
        self.rx_free_len -= 1;
        let id = self.rx_free[self.rx_free_len];
        assert!(!self.in_flight[id as usize], "RX slot already in flight");
        self.in_flight[id as usize] = true;
        Some(SlotId(id))
    }

    #[inline]
    pub fn release_rx(&mut self, slot: SlotId) {
        let idx = slot.index();
        assert!(idx < RX_SLOTS, "invalid RX slot index");
        assert!(self.in_flight[idx], "double release of RX slot");
        self.in_flight[idx] = false;
        self.rx_free[self.rx_free_len] = slot.0;
        self.rx_free_len += 1;
    }

    #[inline]
    pub fn acquire_tx(&mut self) -> Option<SlotId> {
        if self.tx_free_len == 0 {
            return None;
        }
        self.tx_free_len -= 1;
        let id = self.tx_free[self.tx_free_len];
        assert!(!self.in_flight[id as usize], "TX slot already in flight");
        self.in_flight[id as usize] = true;
        Some(SlotId(id))
    }

    #[inline]
    pub fn release_tx(&mut self, slot: SlotId) {
        let idx = slot.index();
        assert!((RX_SLOTS..TOTAL_SLOTS).contains(&idx), "invalid TX slot index");
        assert!(self.in_flight[idx], "double release of TX slot");
        self.in_flight[idx] = false;
        self.tx_free[self.tx_free_len] = slot.0;
        self.tx_free_len += 1;
    }

    /// Returns the byte capacity of `slot` (`RX_SLOT_SIZE` for RX, `TX_SLOT_SIZE` for TX).
    #[inline]
    pub const fn slot_len(&self, slot: SlotId) -> usize {
        if (slot.0 as usize) < RX_SLOTS {
            RX_SLOT_SIZE
        } else {
            TX_SLOT_SIZE
        }
    }

    /// Returns the pinned virtual/physical base address of `slot`.
    #[inline]
    pub fn slot_ptr(&self, slot: SlotId) -> *mut u8 {
        let idx = slot.index();
        debug_assert!(idx < TOTAL_SLOTS);
        let offset = if idx < RX_SLOTS {
            idx * RX_SLOT_SIZE
        } else {
            RX_POOL_BYTES + (idx - RX_SLOTS) * TX_SLOT_SIZE
        };
        (self.base_paddr + offset as u64) as *mut u8
    }

    /// Returns an immutable slice for `slot`.
    ///
    /// # Safety
    /// Caller must ensure `slot` is not concurrently mutated by hardware or another reference.
    #[inline]
    pub unsafe fn slot_slice(&self, slot: SlotId) -> &[u8] {
        core::slice::from_raw_parts(self.slot_ptr(slot), self.slot_len(slot))
    }

    /// Returns a mutable slice for `slot`.
    ///
    /// # Safety
    /// Caller must ensure `slot` is exclusively owned and not concurrently accessed by hardware.
    #[inline]
    pub unsafe fn slot_slice_mut(&mut self, slot: SlotId) -> &mut [u8] {
        core::slice::from_raw_parts_mut(self.slot_ptr(slot), self.slot_len(slot))
    }
}
