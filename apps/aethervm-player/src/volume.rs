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
