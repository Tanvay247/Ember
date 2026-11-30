use bootloader_api::info::{MemoryRegion, MemoryRegionKind, MemoryRegions};
use x86_64::structures::paging::{
    FrameAllocator, OffsetPageTable, PageSize, PageTable, PhysFrame, Size4KiB,
};
use x86_64::{align_down, align_up, PhysAddr, VirtAddr};

use crate::println;

/// Skip low memory below 1 MiB (including the null frame at 0x0 and legacy BIOS IVT/BDA areas).
const MIN_ALLOCATABLE_ADDR: u64 = 0x100000;

/// Initializes a new `OffsetPageTable` backed by the active level-4 page table.
///
/// # Safety
/// The caller must guarantee that the complete physical memory is mapped to virtual
/// memory at `physical_memory_offset`, and that this function is called only once
/// so `&'static mut PageTable` is never aliased.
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

/// Summary of usable physical memory regions reported by the bootloader.
pub struct MemorySummary {
    pub usable_regions: usize,
    pub usable_bytes: u64,
}

/// Computes the number of usable regions and total usable bytes from the memory map.
pub fn summarize_memory(memory_regions: &MemoryRegions) -> MemorySummary {
    let mut usable_regions = 0usize;
    let mut usable_bytes = 0u64;

    for region in memory_regions.iter() {
        if region.kind == MemoryRegionKind::Usable {
            usable_regions += 1;
            usable_bytes = usable_bytes.saturating_add(region.end.saturating_sub(region.start));
        }
    }

    MemorySummary {
        usable_regions,
        usable_bytes,
    }
}

/// Prints a concise physical memory summary over serial.
pub fn print_memory_summary(memory_regions: &MemoryRegions) {
    let summary = summarize_memory(memory_regions);
    let total_kib = summary.usable_bytes / 1024;
    let total_mib = total_kib / 1024;

    println!(
        "[MEM] Usable regions: {}, total usable RAM: {} MiB ({} KiB)",
        summary.usable_regions, total_mib, total_kib
    );
}

/// A sequential 4 KiB physical frame allocator backed by the bootloader memory map.
pub struct BootInfoFrameAllocator {
    memory_regions: &'static [MemoryRegion],
    region_index: usize,
    next_addr: u64,
}

impl BootInfoFrameAllocator {
    /// Creates a `BootInfoFrameAllocator` from the bootloader's physical memory map.
    ///
    /// # Safety
    /// The caller must guarantee that the passed `memory_regions` map is valid for `'static`,
    /// that all `MemoryRegionKind::Usable` regions are non-overlapping and actually unused
    /// physical memory, and that no other allocator or code aliases frames yielded by this
    /// instance.
    pub unsafe fn init(memory_regions: &'static MemoryRegions) -> Self {
        Self {
            memory_regions,
            region_index: 0,
            next_addr: 0,
        }
    }
}

unsafe impl FrameAllocator<Size4KiB> for BootInfoFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame<Size4KiB>> {
        while let Some(region) = self.memory_regions.get(self.region_index) {
            if region.kind != MemoryRegionKind::Usable {
                self.region_index += 1;
                self.next_addr = 0;
                continue;
            }

            let region_start = align_up(region.start.max(MIN_ALLOCATABLE_ADDR), Size4KiB::SIZE);
            let region_end = align_down(region.end, Size4KiB::SIZE);
            if region_start >= region_end {
                self.region_index += 1;
                self.next_addr = 0;
                continue;
            }

            let addr = self.next_addr.max(region_start);

            if addr < region_end {
                self.next_addr = addr + Size4KiB::SIZE;
                return PhysFrame::from_start_address(PhysAddr::new(addr)).ok();
            }

            self.region_index += 1;
            self.next_addr = 0;
        }

        None
    }
}
