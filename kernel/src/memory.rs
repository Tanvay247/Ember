use spin::Mutex;
use x86_64::structures::paging::{
    FrameAllocator, OffsetPageTable, PageSize, PageTable, PhysFrame, Size4KiB,
};
use x86_64::{align_down, align_up, PhysAddr, VirtAddr};

use crate::println;
use crate::pvh::{HvmMemmapTableEntry, HVM_MEMMAP_TYPE_RAM};

/// Skip low memory below 1 MiB (including the null frame at 0x0 and legacy BIOS/EBDA areas).
const MIN_ALLOCATABLE_ADDR: u64 = 0x10_0000;

/// Bootstrap identity map in `boot.rs` covers the first 4 GiB via 2 MiB huge pages.
const MAX_IDENTITY_MAPPED_ADDR: u64 = 0x1_0000_0000;

const MAX_FREE_DMA_RANGES: usize = 64;

extern "C" {
    static __kernel_end: u8;
}

static GLOBAL_FRAME_ALLOCATOR: Mutex<Option<PvhFrameAllocator>> = Mutex::new(None);
static FREE_DMA_RANGES: Mutex<[Option<(u64, usize)>; MAX_FREE_DMA_RANGES]> =
    Mutex::new([None; MAX_FREE_DMA_RANGES]);

/// Initializes a new `OffsetPageTable` backed by the active level-4 page table.
///
/// # Safety
/// The caller must guarantee that physical memory is identity-mapped (or mapped at
/// `physical_memory_offset`) and that this function is called only once so
/// `&'static mut PageTable` is never aliased.
pub unsafe fn init(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    let level_4_table = active_level_4_table(physical_memory_offset);
    OffsetPageTable::new(level_4_table, physical_memory_offset)
}

/// Returns a mutable reference to the active level-4 page table.
///
/// # Safety
/// Same safety invariants as [`init`].
unsafe fn active_level_4_table(physical_memory_offset: VirtAddr) -> &'static mut PageTable {
    use x86_64::registers::control::Cr3;

    let (level_4_table_frame, _) = Cr3::read();
    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut PageTable = virt.as_mut_ptr();

    &mut *page_table_ptr
}

/// Summary of usable physical RAM regions reported by PVH `hvm_start_info`.
pub struct MemorySummary {
    pub usable_regions: usize,
    pub usable_bytes: u64,
}

/// Computes the number of usable RAM regions and total usable bytes from the PVH memory map.
pub fn summarize_memory(memmap: &[HvmMemmapTableEntry]) -> MemorySummary {
    let mut usable_regions = 0usize;
    let mut usable_bytes = 0u64;

    for entry in memmap {
        if entry.type_ == HVM_MEMMAP_TYPE_RAM {
            usable_regions += 1;
            usable_bytes = usable_bytes.saturating_add(entry.size);
        }
    }

    MemorySummary {
        usable_regions,
        usable_bytes,
    }
}

/// Prints a concise physical memory summary over serial.
pub fn print_memory_summary(memmap: &[HvmMemmapTableEntry]) {
    let summary = summarize_memory(memmap);
    let total_kib = summary.usable_bytes / 1024;
    let total_mib = total_kib / 1024;

    println!(
        "[MEM] Usable regions: {}, total usable RAM: {} MiB ({} KiB)",
        summary.usable_regions, total_mib, total_kib
    );
}

/// A sequential 4 KiB physical frame allocator backed by the PVH memory map.
pub struct PvhFrameAllocator {
    memmap: &'static [HvmMemmapTableEntry],
    min_addr: u64,
    region_index: usize,
    next_addr: u64,
}

impl PvhFrameAllocator {
    /// Creates a `PvhFrameAllocator` from the PVH memory map, skipping low memory (< 1 MiB),
    /// the loaded kernel image (`__kernel_end`), and PVH boot metadata (`metadata_end`).
    ///
    /// # Safety
    /// The caller must guarantee that `memmap` is valid for `'static`, that all
    /// `HVM_MEMMAP_TYPE_RAM` regions are non-overlapping unused physical memory above
    /// `min_addr`, and that no other allocator or code aliases yielded frames.
    pub unsafe fn init(memmap: &'static [HvmMemmapTableEntry], metadata_end: u64) -> Self {
        let kernel_end = core::ptr::addr_of!(__kernel_end) as u64;
        let min_addr = align_up(
            MIN_ALLOCATABLE_ADDR.max(kernel_end).max(metadata_end),
            Size4KiB::SIZE,
        );

        Self {
            memmap,
            min_addr,
            region_index: 0,
            next_addr: 0,
        }
    }

    pub fn min_allocatable_addr(&self) -> u64 {
        self.min_addr
    }

    /// Allocates `pages` contiguous 4 KiB physical frames within the 4 GiB identity-mapped range.
    pub fn allocate_contiguous(&mut self, pages: usize) -> Option<PhysAddr> {
        if pages == 0 {
            return None;
        }
        let needed_bytes = (pages as u64).checked_mul(Size4KiB::SIZE)?;

        while let Some(entry) = self.memmap.get(self.region_index) {
            if entry.type_ != HVM_MEMMAP_TYPE_RAM {
                self.region_index += 1;
                self.next_addr = 0;
                continue;
            }

            let region_start = align_up(entry.addr.max(self.min_addr), Size4KiB::SIZE);
            let region_end = align_down(
                entry
                    .addr
                    .saturating_add(entry.size)
                    .min(MAX_IDENTITY_MAPPED_ADDR),
                Size4KiB::SIZE,
            );
            if region_start >= region_end {
                self.region_index += 1;
                self.next_addr = 0;
                continue;
            }

            let addr = self.next_addr.max(region_start);
            if let Some(end) = addr.checked_add(needed_bytes) {
                if end <= region_end {
                    self.next_addr = end;
                    return Some(PhysAddr::new(addr));
                }
            }

            self.region_index += 1;
            self.next_addr = 0;
        }

        None
    }
}

unsafe impl FrameAllocator<Size4KiB> for PvhFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame<Size4KiB>> {
        self.allocate_contiguous(1)
            .and_then(|addr| PhysFrame::from_start_address(addr).ok())
    }
}

/// Registers the initialized `PvhFrameAllocator` globally for DMA allocation.
pub fn init_global_frame_allocator(allocator: PvhFrameAllocator) {
    *GLOBAL_FRAME_ALLOCATOR.lock() = Some(allocator);
}

/// Allocates `pages` contiguous 4 KiB physical frames from the DMA free list or global allocator.
pub fn alloc_contiguous_pages(pages: usize) -> Option<PhysAddr> {
    if pages == 0 {
        return None;
    }

    {
        let mut free_list = FREE_DMA_RANGES.lock();
        for slot in free_list.iter_mut() {
            if let Some((addr, avail_pages)) = *slot {
                if avail_pages >= pages {
                    if avail_pages == pages {
                        *slot = None;
                    } else {
                        let remainder_addr = addr + (pages as u64) * Size4KiB::SIZE;
                        *slot = Some((remainder_addr, avail_pages - pages));
                    }
                    return Some(PhysAddr::new(addr));
                }
            }
        }
    }

    let mut guard = GLOBAL_FRAME_ALLOCATOR.lock();
    guard.as_mut()?.allocate_contiguous(pages)
}

/// Returns `pages` contiguous DMA frames starting at `paddr` to the free list.
///
/// # Safety
/// `paddr` and `pages` must match a prior `alloc_contiguous_pages(pages)` call and must no
/// longer be accessed by any driver or hardware device.
pub unsafe fn dealloc_contiguous_pages(paddr: PhysAddr, pages: usize) {
    if pages == 0 {
        return;
    }

    let mut free_list = FREE_DMA_RANGES.lock();
    for slot in free_list.iter_mut() {
        if slot.is_none() {
            *slot = Some((paddr.as_u64(), pages));
            return;
        }
    }
}
