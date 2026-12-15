#![no_main]

use ember_parse::initfs::{
    checked_align_up_sector, parse_dir_entry, parse_initfs_image, parse_superblock,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = parse_superblock(data);
    let _ = parse_dir_entry(data, data.len());
    let _ = checked_align_up_sector(data.len());

    if let Ok((entries, count)) = parse_initfs_image(data) {
        for slot in &entries[..count] {
            let (name, payload) = slot.expect("validated slot must be populated");
            assert!(!name.is_empty());
            assert!(payload.len() <= data.len());
        }
    }
});
