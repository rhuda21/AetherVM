//! Reads ZIP archives, which APK files and bundles of them are.

use crate::inflate::Inflate;
use std::fs::File;
use std::io::{self, BufReader, ErrorKind, Read, Seek, SeekFrom};

const END_SIZE: usize = 22;
const LOCATOR_SIZE: usize = 20;
const MAX_COMMENT: usize = 0xFFFF;
const ENTRY_SIZE: usize = 46;
const LOCAL_HEADER_SIZE: usize = 30;
/// Far more than any app needs for its list of files.
const MAX_DIRECTORY: u64 = 256 << 20;

const STORED: u16 = 0;
const DEFLATED: u16 = 8;

/// A file in an archive.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    packed_size: u64,
    method: u16,
    encrypted: bool,
    /// Where its local header starts.
    start: u64,
}

/// Lists the files in an archive, or returns `None` if it is not one.
pub fn list(mut archive: impl Read + Seek) -> io::Result<Option<Vec<Entry>>> {
    let size = archive.seek(SeekFrom::End(0))?;
    let tail_start = size.saturating_sub((LOCATOR_SIZE + END_SIZE + MAX_COMMENT) as u64);
    archive.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    archive.read_to_end(&mut tail)?;
    let Some(at) = tail.windows(END_SIZE).rposition(|bytes| bytes.starts_with(b"PK\x05\x06"))
    else {
        return Ok(None);
    };
    let (mut length, mut start) = (le32(&tail, at + 12) as u64, le32(&tail, at + 16) as u64);
    // Large archives have a second end record, with wider numbers.
    let locator = at.checked_sub(LOCATOR_SIZE).map(|at| &tail[at..]);
    if let Some(locator) = locator.filter(|bytes| bytes.starts_with(b"PK\x06\x07")) {
        let mut end = [0; 56];
        archive.seek(SeekFrom::Start(le64(locator, 8)))?;
        archive.read_exact(&mut end)?;
        (length, start) = (le64(&end, 40), le64(&end, 48));
    }
    if start.checked_add(length).is_none_or(|end| end > size) || length > MAX_DIRECTORY {
        return Ok(None);
    }
    let mut directory = vec![0; length as usize];
    archive.seek(SeekFrom::Start(start))?;
    archive.read_exact(&mut directory)?;

    let mut entries = Vec::new();
    let mut rest = &directory[..];
    while rest.len() >= ENTRY_SIZE && rest.starts_with(b"PK\x01\x02") {
        let [name, extra, comment] = [28, 30, 32].map(|at| le16(rest, at) as usize);
        let Some(texts) = rest.get(ENTRY_SIZE..ENTRY_SIZE + name + extra + comment) else { break };
        let mut entry = Entry {
            name: String::from_utf8_lossy(&texts[..name]).into_owned(),
            size: le32(rest, 24) as u64,
            packed_size: le32(rest, 20) as u64,
            method: le16(rest, 10),
            encrypted: le16(rest, 8) & 1 != 0,
            start: le32(rest, 42) as u64,
        };
        widen(&mut entry, &texts[name..name + extra]);
        entries.push(entry);
        rest = &rest[ENTRY_SIZE + texts.len()..];
    }
    Ok(Some(entries))
}

/// Fills in the numbers that need more than 32 bits. An extra field holds just those.
fn widen(entry: &mut Entry, mut extra: &[u8]) {
    const ZIP64: u16 = 1;
    while extra.len() >= 4 {
        let (kind, length) = (le16(extra, 0), le16(extra, 2) as usize);
        let Some(field) = extra.get(4..4 + length) else { return };
        if kind == ZIP64 {
            let mut numbers = field.chunks_exact(8).map(|bytes| le64(bytes, 0));
            for value in [&mut entry.size, &mut entry.packed_size, &mut entry.start] {
                if *value == u32::MAX as u64 {
                    *value = numbers.next().unwrap_or(*value);
                }
            }
        }
        extra = &extra[4 + length..];
    }
}

/// Opens a file in an archive for reading.
pub fn open<'a>(mut archive: &'a File, entry: &Entry) -> io::Result<Box<dyn Read + 'a>> {
    let mut header = [0; LOCAL_HEADER_SIZE];
    archive.seek(SeekFrom::Start(entry.start))?;
    archive.read_exact(&mut header)?;
    if !header.starts_with(b"PK\x03\x04") {
        return Err(ErrorKind::InvalidData.into());
    }
    archive.seek_relative(le16(&header, 26) as i64 + le16(&header, 28) as i64)?;
    let packed = archive.take(entry.packed_size);
    match entry.method {
        _ if entry.encrypted => Err(io::Error::other("it is encrypted")),
        STORED => Ok(Box::new(BufReader::new(packed))),
        DEFLATED => Ok(Box::new(Inflate::new(packed))),
        _ => Err(io::Error::other("it is compressed in an unusual way")),
    }
}

fn le16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn le32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn le64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Cursor;

    /// Builds an archive of uncompressed files.
    pub fn build(files: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut archive, mut directory) = (Vec::new(), Vec::new());
        for (name, data) in files {
            let start = archive.len() as u32;
            let mut sizes = Vec::new();
            sizes.extend((data.len() as u32).to_le_bytes());
            sizes.extend((data.len() as u32).to_le_bytes());
            sizes.extend((name.len() as u32).to_le_bytes()); // No extra field
            archive.extend(b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
            archive.extend(&sizes);
            archive.extend(name.as_bytes());
            archive.extend(*data);
            directory.extend(b"PK\x01\x02\x14\0\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
            directory.extend(&sizes);
            directory.extend([0; 10]);
            directory.extend(start.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let start = archive.len() as u32;
        archive.extend(&directory);
        archive.extend(b"PK\x05\x06\0\0\0\0\0\0\0\0");
        archive.extend((directory.len() as u32).to_le_bytes());
        archive.extend(start.to_le_bytes());
        archive.extend(b"\x02\0hi"); // Comment
        archive
    }

    #[test]
    fn lists_files() {
        let archive = build(&[("a", b"one"), ("dir/b", b"three")]);
        let entries = list(Cursor::new(archive)).unwrap().unwrap();
        let found: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.size, e.start)).collect();
        assert_eq!(found, [("a", 3, 0), ("dir/b", 5, 34)]);
        assert!(list(Cursor::new(b"hello")).unwrap().is_none());
    }

    #[test]
    fn takes_wide_numbers_from_the_extra_field() {
        let wide = u32::MAX as u64;
        let mut entry = Entry {
            name: String::new(),
            size: wide,
            packed_size: 7,
            method: 0,
            encrypted: false,
            start: wide,
        };
        let mut extra = b"\x99\x99\x01\0x\x01\0\x10\0".to_vec();
        extra.extend((5u64 << 32).to_le_bytes());
        extra.extend((6u64 << 32).to_le_bytes());
        widen(&mut entry, &extra);
        assert_eq!((entry.size, entry.packed_size, entry.start), (5 << 32, 7, 6 << 32));
    }
}
