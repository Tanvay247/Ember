use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use spin::Once;
use virtio_drivers::device::blk::SECTOR_SIZE;

use crate::println;
use crate::virtio::EmberVirtioBlk;

pub const EMBERFS_MAGIC: &[u8; 8] = b"EMBERFS1";
pub const EMBERFS_VERSION: u32 = 1;
pub const MAX_INITFS_FILES: usize = 16;
const DIR_ENTRY_SIZE: usize = 64;
const DIR_NAME_LEN: usize = 48;
const DIR_SECTORS: usize = (MAX_INITFS_FILES * DIR_ENTRY_SIZE) / SECTOR_SIZE;
const DATA_START_OFFSET: usize = (1 + DIR_SECTORS) * SECTOR_SIZE;

pub struct InitFsEntry {
    name: String,
    data: Box<[u8]>,
}

impl InitFsEntry {
    /// Returns the relative filename inside `EMBERFS1` (without leading `/`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the immutable file payload bytes.
    pub fn data(&self) -> &[u8] {
        &self.data
    }
}

struct InitFs {
    entries: Vec<InitFsEntry>,
}

static INITFS: Once<InitFs> = Once::new();

fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn align_up_sector(bytes: usize) -> usize {
    (bytes + SECTOR_SIZE - 1) & !(SECTOR_SIZE - 1)
}

/// Mounts the read-only `EMBERFS1` flat filesystem from `virtio-blk` once at boot.
pub fn mount(blk: &mut EmberVirtioBlk) {
    let mut header = [0u8; SECTOR_SIZE];
    blk.read_blocks(0, &mut header)
        .expect("failed to read EMBERFS1 superblock sector 0");

    assert_eq!(
        &header[0..8], EMBERFS_MAGIC,
        "invalid EMBERFS1 magic on virtio-blk"
    );
    let version = read_u32_le(&header[8..12]);
    assert_eq!(version, EMBERFS_VERSION, "unsupported EMBERFS1 version");

    let file_count = read_u32_le(&header[12..16]) as usize;
    assert!(
        file_count <= MAX_INITFS_FILES,
        "EMBERFS1 file_count {} exceeds max {}",
        file_count,
        MAX_INITFS_FILES
    );

    let total_bytes = read_u32_le(&header[16..20]) as usize;
    assert!(
        total_bytes >= DATA_START_OFFSET && total_bytes.is_multiple_of(SECTOR_SIZE),
        "invalid EMBERFS1 total_bytes {}",
        total_bytes
    );

    let mut dir_buf = [0u8; MAX_INITFS_FILES * DIR_ENTRY_SIZE];
    blk.read_blocks(1, &mut dir_buf)
        .expect("failed to read EMBERFS1 directory sectors");

    let mut entries = Vec::with_capacity(file_count);
    let mut payload_total = 0usize;

    for idx in 0..file_count {
        let entry_raw = &dir_buf[idx * DIR_ENTRY_SIZE..(idx + 1) * DIR_ENTRY_SIZE];
        let name_field = &entry_raw[0..DIR_NAME_LEN];
        let nul_pos = name_field
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(DIR_NAME_LEN);
        let name_str = core::str::from_utf8(&name_field[..nul_pos])
            .expect("invalid UTF-8 filename in EMBERFS1")
            .trim_start_matches('/');
        assert!(!name_str.is_empty(), "empty filename in EMBERFS1");

        let offset = read_u32_le(&entry_raw[48..52]) as usize;
        let size = read_u32_le(&entry_raw[52..56]) as usize;
        let _flags = read_u32_le(&entry_raw[56..60]);
        let _reserved = read_u32_le(&entry_raw[60..64]);

        assert!(
            offset >= DATA_START_OFFSET && offset.is_multiple_of(SECTOR_SIZE),
            "EMBERFS1 file '{}' offset {} is misaligned or overlaps metadata",
            name_str,
            offset
        );
        let end = offset
            .checked_add(size)
            .expect("EMBERFS1 file offset+size overflow");
        assert!(
            end <= total_bytes,
            "EMBERFS1 file '{}' exceeds image bounds ({} > {})",
            name_str,
            end,
            total_bytes
        );

        let data = if size == 0 {
            Box::from(&[][..])
        } else {
            let aligned_size = align_up_sector(size);
            let mut sector_buf = vec![0u8; aligned_size];
            let start_sector = offset / SECTOR_SIZE;
            blk.read_blocks(start_sector, &mut sector_buf)
                .expect("failed to read EMBERFS1 file payload from virtio-blk");
            sector_buf.truncate(size);
            sector_buf.into_boxed_slice()
        };

        payload_total += size;
        entries.push(InitFsEntry {
            name: String::from(name_str),
            data,
        });
    }

    let mounted = INITFS.call_once(|| InitFs { entries });
    println!(
        "[INITFS] Mounted EMBERFS1 ({} files, {} bytes from virtio-blk)",
        mounted.entries.len(),
        payload_total
    );
    for entry in &mounted.entries {
        println!("[INITFS]   /{} ({} bytes)", entry.name, entry.data.len());
    }
}

/// Looks up an immutable `initfs` file payload by relative path (with or without leading `/`).
pub fn get(path: &str) -> Option<&'static [u8]> {
    let normalized = path.trim_start_matches('/');
    let fs = INITFS.get()?;
    fs.entries
        .iter()
        .find(|entry| entry.name == normalized)
        .map(|entry| entry.data.as_ref())
}

/// Returns the number of files currently mounted in `initfs`.
pub fn file_count() -> usize {
    INITFS.get().map_or(0, |fs| fs.entries.len())
}

/// Returns all mounted immutable `initfs` entries in directory order.
pub fn entries() -> &'static [InitFsEntry] {
    INITFS.get().map_or(&[], |fs| fs.entries.as_slice())
}
