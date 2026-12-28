//! Reads files from guests' disks and discs.

use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;
use std::sync::Arc;

/// The most that is read of one file. Kernels and ramdisks are smaller.
const LONGEST_FILE: u64 = 1 << 30;

/// A filesystem. Paths are absolute, with slashes.
pub trait Volume {
    fn read(&self, path: &str) -> io::Result<Vec<u8>>;
    /// The names in a directory
    fn list(&self, path: &str) -> io::Result<Vec<String>>;
    /// What Linux calls the filesystem's UUID
    fn uuid(&self) -> Option<String>;
}

/// The part of a file that holds a filesystem.
#[derive(Clone)]
pub struct Source {
    pub file: Arc<File>,
    pub start: u64,
}

impl Source {
    pub fn read(&self, offset: u64, length: u64) -> io::Result<Vec<u8>> {
        if length > LONGEST_FILE {
            return Err(invalid("a file is too large"));
        }
        let mut data = vec![0; length as usize];
        self.read_into(offset, &mut data)?;
        Ok(data)
    }

    pub fn read_into(&self, offset: u64, mut data: &mut [u8]) -> io::Result<()> {
        let mut at = self.start.checked_add(offset).ok_or_else(|| invalid("wrong position"))?;
        while !data.is_empty() {
            let count = self.file.seek_read(data, at)?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            data = &mut data[count..];
            at += count as u64;
        }
        Ok(())
    }
}

/// Where the partitions of a disk start, in bytes. The first place is the disk itself, as it may
/// have none.
pub fn partitions(disk: &Source) -> Vec<u64> {
    const SECTOR: u64 = 512;
    let mut places = vec![0];
    let Ok(start) = disk.read(0, 2 * SECTOR) else { return places };
    if &start[512..520] == b"EFI PART" {
        let (first, count, size) = (le64(&start, 584), le32(&start, 592), le32(&start, 596));
        let size = size.clamp(128, 4096) as u64;
        let Some(first) = first.checked_mul(SECTOR) else { return places };
        for i in 0..count.min(128) as u64 {
            let Ok(entry) = disk.read(first + i * size, 128) else { break };
            if entry[..16] != [0; 16] {
                places.extend(le64(&entry, 32).checked_mul(SECTOR));
            }
        }
    } else if start[510..512] == [0x55, 0xAA] {
        let entries = start[446..510].chunks(16).filter(|entry| entry[4] != 0);
        places.extend(entries.map(|entry| le32(entry, 8) as u64 * SECTOR));
    }
    places
}

/// Whether a disk has a partition with a system the firmware can start: a FAT volume with the folder
/// `EFI` in it.
pub fn has_boot_partition(disk: &Source) -> bool {
    let has_folder = |start| {
        let volume = Source { start, ..disk.clone() };
        has_efi_folder(&volume).unwrap_or(false)
    };
    partitions(disk).into_iter().skip(1).any(has_folder)
}

fn has_efi_folder(volume: &Source) -> io::Result<bool> {
    const ENTRY_SIZE: u64 = 32;
    const FOLDER: u8 = 0x10;
    let head = volume.read(0, 512)?;
    let is_fat = &head[82..85] == b"FAT" || &head[54..57] == b"FAT";
    if !is_fat || head[510..] != [0x55, 0xAA] {
        return Ok(false);
    }
    let sector = le16(&head, 11) as u64;
    let cluster = head[13] as u64 * sector;
    let tables = le16(&head, 14) as u64 * sector;
    let (small_table, root_entries) = (le16(&head, 22) as u64, le16(&head, 17) as u64);
    let (root, size) = if small_table != 0 {
        (tables + head[16] as u64 * small_table * sector, root_entries * ENTRY_SIZE)
    } else {
        // FAT32 keeps it among the files. Its first part is enough.
        let files = tables + head[16] as u64 * le32(&head, 36) as u64 * sector;
        (files + (le32(&head, 44) as u64).saturating_sub(2) * cluster, cluster)
    };
    let entries = volume.read(root, size)?;
    let mut entries = entries.chunks_exact(ENTRY_SIZE as usize);
    Ok(entries.any(|entry| &entry[..11] == b"EFI        " && entry[11] & FOLDER != 0))
}

pub fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn not_found(path: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("there is no {path}"))
}

// These expect that the caller has checked the length.
pub fn le16(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}

pub fn le32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

pub fn le64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boot_partition_is_recognised_by_its_folder() {
        const PARTITION: usize = 4 * 512;
        let mut image = vec![0; 32 * 512];
        image[446 + 4] = 0xEF;
        image[446 + 8] = 4;
        image[510..512].copy_from_slice(&[0x55, 0xAA]);
        let fat = &mut image[PARTITION..];
        fat[11..13].copy_from_slice(&512u16.to_le_bytes());
        // One sector per cluster, two reserved, two tables of three sectors; the root is cluster 2.
        (fat[13], fat[14], fat[16], fat[36], fat[44]) = (1, 2, 2, 3, 2);
        fat[82..87].copy_from_slice(b"FAT32");
        fat[510..512].copy_from_slice(&[0x55, 0xAA]);
        let path = std::env::temp_dir().join(format!("aethervm boot {}", std::process::id()));
        let check = |image: &[u8]| {
            std::fs::write(&path, image).unwrap();
            let file = Arc::new(File::open(&path).unwrap());
            has_boot_partition(&Source { file, start: 0 })
        };
        assert!(!check(&image));
        let entry = PARTITION + 8 * 512 + 32;
        image[entry..entry + 12].copy_from_slice(b"EFI        \x10");
        assert!(check(&image));
        std::fs::remove_file(path).unwrap();
    }
}
