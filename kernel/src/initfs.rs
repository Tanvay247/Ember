use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use ember_parse::initfs::{checked_align_up_sector, parse_dir_entry, parse_superblock, DIR_ENTRY_SIZE};
use spin::Once;
use virtio_drivers::device::blk::SECTOR_SIZE;

use crate::println;
use crate::virtio::EmberVirtioBlk;

pub use ember_parse::initfs::MAX_INITFS_FILES;

const _: () = assert!(SECTOR_SIZE == ember_parse::initfs::SECTOR_SIZE);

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

/// Mounts the read-only `EMBERFS1` flat filesystem from `virtio-blk` once at boot.
pub fn mount(blk: &mut EmberVirtioBlk) {
    let mut header = [0u8; SECTOR_SIZE];
    blk.read_blocks(0, &mut header)
        .expect("failed to read EMBERFS1 superblock sector 0");

    let sb = parse_superblock(&header)
        .unwrap_or_else(|e| panic!("invalid EMBERFS1 superblock: {:?}", e));

    let mut dir_buf = [0u8; MAX_INITFS_FILES * DIR_ENTRY_SIZE];
    blk.read_blocks(1, &mut dir_buf)
        .expect("failed to read EMBERFS1 directory sectors");

    let mut entries = Vec::with_capacity(sb.file_count);
    let mut payload_total = 0usize;

    for idx in 0..sb.file_count {
        let entry_raw = &dir_buf[idx * DIR_ENTRY_SIZE..(idx + 1) * DIR_ENTRY_SIZE];
        let entry = parse_dir_entry(entry_raw, sb.total_bytes)
            .unwrap_or_else(|e| panic!("invalid EMBERFS1 dir entry {}: {:?}", idx, e));

        let data = if entry.size == 0 {
            Box::from(&[][..])
        } else {
            let aligned_size = checked_align_up_sector(entry.size)
                .expect("EMBERFS1 sector align overflow");
            let mut sector_buf = vec![0u8; aligned_size];
            let start_sector = entry.offset / SECTOR_SIZE;
            blk.read_blocks(start_sector, &mut sector_buf)
                .expect("failed to read EMBERFS1 file payload from virtio-blk");
            sector_buf.truncate(entry.size);
            sector_buf.into_boxed_slice()
        };

        payload_total += entry.size;
        entries.push(InitFsEntry {
            name: String::from(entry.name),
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
