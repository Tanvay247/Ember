pub const SECTOR_SIZE: usize = 512;
pub const EMBERFS_MAGIC: &[u8; 8] = b"EMBERFS1";
pub const EMBERFS_VERSION: u32 = 1;
pub const MAX_INITFS_FILES: usize = 16;
pub const DIR_ENTRY_SIZE: usize = 64;
pub const DIR_NAME_LEN: usize = 48;
pub const DIR_SECTORS: usize = (MAX_INITFS_FILES * DIR_ENTRY_SIZE) / SECTOR_SIZE;
pub const DATA_START_OFFSET: usize = (1 + DIR_SECTORS) * SECTOR_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitFsSuperblock {
    pub version: u32,
    pub file_count: usize,
    pub total_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitFsDirEntry<'a> {
    pub name: &'a str,
    pub offset: usize,
    pub size: usize,
    pub flags: u32,
    pub reserved: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitFsError {
    HeaderTooSmall,
    InvalidMagic,
    UnsupportedVersion,
    TooManyFiles,
    InvalidTotalBytes,
    EntryTooSmall,
    InvalidUtf8Name,
    EmptyName,
    PathTraversal,
    DuplicateName,
    InvalidOffset,
    SizeOverflow,
    OutOfBounds,
    ImageTruncated,
}

#[inline]
pub fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Aligns `bytes` up to a 512-byte sector boundary without integer overflow.
pub const fn checked_align_up_sector(bytes: usize) -> Option<usize> {
    let Some(added) = bytes.checked_add(SECTOR_SIZE - 1) else {
        return None;
    };
    Some(added & !(SECTOR_SIZE - 1))
}

/// Validates and parses the 512-byte `EMBERFS1` superblock (sector 0).
pub fn parse_superblock(header: &[u8]) -> Result<InitFsSuperblock, InitFsError> {
    if header.len() < SECTOR_SIZE {
        return Err(InitFsError::HeaderTooSmall);
    }
    if &header[0..8] != EMBERFS_MAGIC {
        return Err(InitFsError::InvalidMagic);
    }
    let version = read_u32_le(&header[8..12]);
    if version != EMBERFS_VERSION {
        return Err(InitFsError::UnsupportedVersion);
    }
    let file_count = read_u32_le(&header[12..16]) as usize;
    if file_count > MAX_INITFS_FILES {
        return Err(InitFsError::TooManyFiles);
    }
    let total_bytes = read_u32_le(&header[16..20]) as usize;
    if total_bytes < DATA_START_OFFSET || !total_bytes.is_multiple_of(SECTOR_SIZE) {
        return Err(InitFsError::InvalidTotalBytes);
    }
    Ok(InitFsSuperblock {
        version,
        file_count,
        total_bytes,
    })
}

/// Validates and parses one 64-byte directory table entry against `total_bytes`.
pub fn parse_dir_entry(entry_raw: &[u8], total_bytes: usize) -> Result<InitFsDirEntry<'_>, InitFsError> {
    if entry_raw.len() < DIR_ENTRY_SIZE {
        return Err(InitFsError::EntryTooSmall);
    }
    let name_field = &entry_raw[0..DIR_NAME_LEN];
    let nul_pos = name_field
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(DIR_NAME_LEN);
    let raw_name =
        core::str::from_utf8(&name_field[..nul_pos]).map_err(|_| InitFsError::InvalidUtf8Name)?;
    let name = raw_name.trim_start_matches('/');
    if name.is_empty() {
        return Err(InitFsError::EmptyName);
    }
    if name.contains('\\')
        || name
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(InitFsError::PathTraversal);
    }

    let offset = read_u32_le(&entry_raw[48..52]) as usize;
    let size = read_u32_le(&entry_raw[52..56]) as usize;
    let flags = read_u32_le(&entry_raw[56..60]);
    let reserved = read_u32_le(&entry_raw[60..64]);

    if offset < DATA_START_OFFSET || !offset.is_multiple_of(SECTOR_SIZE) {
        return Err(InitFsError::InvalidOffset);
    }
    let _ = checked_align_up_sector(size).ok_or(InitFsError::SizeOverflow)?;
    let end = offset.checked_add(size).ok_or(InitFsError::SizeOverflow)?;
    if end > total_bytes {
        return Err(InitFsError::OutOfBounds);
    }

    Ok(InitFsDirEntry {
        name,
        offset,
        size,
        flags,
        reserved,
    })
}

/// Parses and validates an entire in-memory `EMBERFS1` image without heap allocation.
pub fn parse_initfs_image(
    image: &[u8],
) -> Result<([Option<(&str, &[u8])>; MAX_INITFS_FILES], usize), InitFsError> {
    if image.len() < DATA_START_OFFSET {
        return Err(InitFsError::ImageTruncated);
    }
    let sb = parse_superblock(&image[..SECTOR_SIZE])?;
    if image.len() < sb.total_bytes {
        return Err(InitFsError::ImageTruncated);
    }

    let mut entries: [Option<(&str, &[u8])>; MAX_INITFS_FILES] = [None; MAX_INITFS_FILES];
    for idx in 0..sb.file_count {
        let dir_start = SECTOR_SIZE + idx * DIR_ENTRY_SIZE;
        let entry = parse_dir_entry(&image[dir_start..dir_start + DIR_ENTRY_SIZE], sb.total_bytes)?;
        if entries[..idx]
            .iter()
            .flatten()
            .any(|(existing, _)| *existing == entry.name)
        {
            return Err(InitFsError::DuplicateName);
        }
        let end = entry.offset + entry.size;
        let payload = image
            .get(entry.offset..end)
            .ok_or(InitFsError::ImageTruncated)?;
        entries[idx] = Some((entry.name, payload));
    }

    Ok((entries, sb.file_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_sample_image(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut img = vec![0u8; DATA_START_OFFSET];
        for (idx, (name, data)) in files.iter().enumerate() {
            let offset = img.len();
            let padded = checked_align_up_sector(data.len()).unwrap();
            img.extend_from_slice(data);
            img.resize(offset + padded, 0);

            let dir = SECTOR_SIZE + idx * DIR_ENTRY_SIZE;
            img[dir..dir + name.len()].copy_from_slice(name.as_bytes());
            img[dir + 48..dir + 52].copy_from_slice(&(offset as u32).to_le_bytes());
            img[dir + 52..dir + 56].copy_from_slice(&(data.len() as u32).to_le_bytes());
        }
        let total = img.len() as u32;
        img[0..8].copy_from_slice(EMBERFS_MAGIC);
        img[8..12].copy_from_slice(&EMBERFS_VERSION.to_le_bytes());
        img[12..16].copy_from_slice(&(files.len() as u32).to_le_bytes());
        img[16..20].copy_from_slice(&total.to_le_bytes());
        img
    }

    #[test]
    fn parses_valid_initfs_image() {
        let img = build_sample_image(&[("about.txt", b"hello ember"), ("empty.txt", b"")]);
        let (entries, count) = parse_initfs_image(&img).unwrap();
        assert_eq!(count, 2);
        assert_eq!(entries[0], Some(("about.txt", &b"hello ember"[..])));
        assert_eq!(entries[1], Some(("empty.txt", &b""[..])));
    }

    #[test]
    fn rejects_corrupt_and_adversarial_initfs_images() {
        let mut bad_magic = build_sample_image(&[]);
        bad_magic[0] = b'X';
        assert_eq!(parse_initfs_image(&bad_magic), Err(InitFsError::InvalidMagic));

        let mut bad_count = build_sample_image(&[]);
        bad_count[12..16].copy_from_slice(&(99u32).to_le_bytes());
        assert_eq!(parse_initfs_image(&bad_count), Err(InitFsError::TooManyFiles));

        let mut bad_offset = build_sample_image(&[("a.txt", b"hi")]);
        bad_offset[SECTOR_SIZE + 48..SECTOR_SIZE + 52].copy_from_slice(&(512u32).to_le_bytes());
        assert_eq!(parse_initfs_image(&bad_offset), Err(InitFsError::InvalidOffset));

        let mut overflow = build_sample_image(&[("a.txt", b"hi")]);
        overflow[SECTOR_SIZE + 52..SECTOR_SIZE + 56].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_initfs_image(&overflow), Err(InitFsError::OutOfBounds));

        let mut traversal = build_sample_image(&[("../secret", b"no")]);
        traversal[SECTOR_SIZE + 48..SECTOR_SIZE + 52]
            .copy_from_slice(&(DATA_START_OFFSET as u32).to_le_bytes());
        assert_eq!(parse_initfs_image(&traversal), Err(InitFsError::PathTraversal));

        let mut bad_utf8 = build_sample_image(&[("ok", b"x")]);
        bad_utf8[SECTOR_SIZE] = 0xff;
        assert_eq!(parse_initfs_image(&bad_utf8), Err(InitFsError::InvalidUtf8Name));

        let truncated = build_sample_image(&[("a.txt", b"hello")]);
        assert_eq!(
            parse_initfs_image(&truncated[..truncated.len() - 10]),
            Err(InitFsError::ImageTruncated)
        );

        let dup = build_sample_image(&[("dup.txt", b"a"), ("dup.txt", b"b")]);
        assert_eq!(parse_initfs_image(&dup), Err(InitFsError::DuplicateName));
    }
}
