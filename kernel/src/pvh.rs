use core::mem::size_of;
use core::slice;

pub const HVM_START_MAGIC: u32 = 0x336e_c578;
pub const HVM_MEMMAP_TYPE_RAM: u32 = 1;

const MAX_CMDLINE_BYTES: usize = 4096;

/// Xen PVH v1 start-of-day info structure passed in `EBX` (`RDI` in `kernel_main`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HvmStartInfo {
    pub magic: u32,
    pub version: u32,
    pub flags: u32,
    pub nr_modules: u32,
    pub modlist_paddr: u64,
    pub cmdline_paddr: u64,
    pub rsdp_paddr: u64,
    pub memmap_paddr: u64,
    pub memmap_entries: u32,
    pub reserved: u32,
}

/// Xen PVH v1 memory map entry.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HvmMemmapTableEntry {
    pub addr: u64,
    pub size: u64,
    pub type_: u32,
    pub reserved: u32,
}

/// Validated PVH boot metadata parsed from `HvmStartInfo`.
pub struct PvhBootInfo {
    pub magic: u32,
    pub version: u32,
    pub cmdline: &'static str,
    pub memmap: &'static [HvmMemmapTableEntry],
    pub metadata_end: u64,
}

impl PvhBootInfo {
    /// Parses and validates the PVH `HvmStartInfo` structure at `start_info_addr`.
    ///
    /// # Safety
    /// `start_info_addr` must be a valid physical address pointing to a PVH `HvmStartInfo`
    /// structure and its referenced `cmdline` and `memmap` tables within identity-mapped memory.
    pub unsafe fn parse(start_info_addr: u64) -> Result<Self, &'static str> {
        if start_info_addr == 0 {
            return Err("PVH start_info address is null");
        }

        let start_info = &*(start_info_addr as *const HvmStartInfo);
        if start_info.magic != HVM_START_MAGIC {
            return Err("invalid PVH start_info magic");
        }
        if start_info.version < 1 {
            return Err("unsupported PVH start_info version (< 1)");
        }
        if start_info.memmap_paddr == 0 || start_info.memmap_entries == 0 {
            return Err("PVH memory map missing");
        }

        let mut metadata_end = start_info_addr.saturating_add(size_of::<HvmStartInfo>() as u64);

        let cmdline = if start_info.cmdline_paddr != 0 {
            let ptr = start_info.cmdline_paddr as *const u8;
            let mut len = 0usize;
            while len < MAX_CMDLINE_BYTES && *ptr.add(len) != 0 {
                len += 1;
            }
            let bytes = slice::from_raw_parts(ptr, len);
            metadata_end = metadata_end.max(
                start_info
                    .cmdline_paddr
                    .saturating_add(len as u64 + 1),
            );
            core::str::from_utf8(bytes).unwrap_or("<non-utf8 cmdline>")
        } else {
            ""
        };

        let memmap_len = start_info.memmap_entries as usize;
        let memmap = slice::from_raw_parts(
            start_info.memmap_paddr as *const HvmMemmapTableEntry,
            memmap_len,
        );
        metadata_end = metadata_end.max(
            start_info
                .memmap_paddr
                .saturating_add((memmap_len as u64) * (size_of::<HvmMemmapTableEntry>() as u64)),
        );

        if start_info.nr_modules > 0 && start_info.modlist_paddr != 0 {
            // Each HvmModlistEntry in PVH v1 is 32 bytes.
            metadata_end = metadata_end.max(
                start_info
                    .modlist_paddr
                    .saturating_add((start_info.nr_modules as u64) * 32),
            );
        }

        Ok(Self {
            magic: start_info.magic,
            version: start_info.version,
            cmdline,
            memmap,
            metadata_end,
        })
    }
}
