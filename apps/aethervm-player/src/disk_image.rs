//! Builds raw disk images: GPT partition tables and Android sparse image extraction.

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::os::windows::io::AsRawHandle;
use windows::Win32::Foundation::{ERROR_MORE_DATA, HANDLE};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES};

const SECTOR: u64 = 512;
const ALIGNMENT: u64 = 1024 * 1024;
const GPT_ENTRY_SIZE: usize = 128;
const GPT_ENTRIES_BYTES: usize = 128 * GPT_ENTRY_SIZE;
/// Sectors holding the entry array, on each end of the disk.
const GPT_ENTRIES_SECTORS: u64 = GPT_ENTRIES_BYTES as u64 / SECTOR;
/// "Linux filesystem data" partition type, in on-disk byte order.
const PARTITION_TYPE: [u8; 16] = [
    0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4,
];
const DISK_GUID: [u8; 16] = *b"AetherVM disk \x40\x80";

pub struct Partition {
    pub name: String,
    /// Image to copy in, either raw or Android sparse. `None` leaves the partition blank.
    pub image: Option<PathBuf>,
    /// Minimum size in bytes; grows to fit the image.
    pub size: u64,
}

/// Creates a file of `size` zero bytes that only takes up space as it is written.
pub fn create_blank(path: &Path, size: u64) -> io::Result<File> {
    let file = File::options().read(true).write(true).create(true).truncate(true).open(path)?;
    // Best effort: without the sparse flag the file just takes its full size on disk.
    let _ = Command::new("fsutil").args(["sparse", "setflag"]).arg(path).output();
    file.set_len(size)?;
    Ok(file)
}

/// Makes a disk larger. The new part is empty, and a system has to be told to use it.
pub fn enlarge(path: &Path, size: u64) -> io::Result<()> {
    let file = File::options().write(true).open(path)?;
    if size > file.metadata()?.len() { file.set_len(size) } else { Ok(()) }
}

/// Writes a GPT disk holding `partitions`. An interrupted build never leaves `path` behind.
pub fn build_gpt_disk(path: &Path, partitions: &[Partition]) -> io::Result<()> {
    let mut start = ALIGNMENT;
    let mut entries = vec![0u8; GPT_ENTRIES_BYTES];
    let mut starts = Vec::new();
    assert!(partitions.len() <= GPT_ENTRIES_BYTES / GPT_ENTRY_SIZE);
    for (i, part) in partitions.iter().enumerate() {
        let image_size = part.image.as_deref().map(expanded_size).transpose()?.unwrap_or(0);
        let size = part.size.max(image_size).next_multiple_of(SECTOR);
        let entry = &mut entries[i * GPT_ENTRY_SIZE..][..GPT_ENTRY_SIZE];
        entry[0..16].copy_from_slice(&PARTITION_TYPE);
        entry[16..32].copy_from_slice(&DISK_GUID);
        entry[16] = i as u8 + 1; // Unique per partition
        entry[32..40].copy_from_slice(&(start / SECTOR).to_le_bytes());
        entry[40..48].copy_from_slice(&((start + size) / SECTOR - 1).to_le_bytes());
        for (j, unit) in part.name.encode_utf16().take(36).enumerate() {
            entry[56 + j * 2..58 + j * 2].copy_from_slice(&unit.to_le_bytes());
        }
        starts.push(start);
        start = (start + size).next_multiple_of(ALIGNMENT);
    }
    let disk_size = start + ALIGNMENT;
    let last_lba = disk_size / SECTOR - 1;

    let partial = path.with_extension("partial");
    let mut disk = create_blank(&partial, disk_size)?;
    for (part, &start) in partitions.iter().zip(&starts) {
        if let Some(image) = &part.image {
            copy_image(image, &mut disk, start)?;
        }
    }

    let mut mbr = [0u8; SECTOR as usize];
    mbr[446..454].copy_from_slice(&[0x00, 0x00, 0x02, 0x00, 0xEE, 0xFF, 0xFF, 0xFF]);
    mbr[454..458].copy_from_slice(&1u32.to_le_bytes());
    mbr[458..462].copy_from_slice(&(last_lba.min(u32::MAX as u64) as u32).to_le_bytes());
    mbr[510..512].copy_from_slice(&[0x55, 0xAA]);
    write_at(&mut disk, 0, &mbr)?;

    let backup_entries_lba = last_lba - GPT_ENTRIES_SECTORS;
    write_at(&mut disk, SECTOR, &gpt_header(1, last_lba, 2, last_lba, &entries))?;
    write_at(&mut disk, 2 * SECTOR, &entries)?;
    write_at(&mut disk, backup_entries_lba * SECTOR, &entries)?;
    let backup = gpt_header(last_lba, 1, backup_entries_lba, last_lba, &entries);
    write_at(&mut disk, last_lba * SECTOR, &backup)?;
    disk.sync_all()?;
    drop(disk);
    fs::rename(&partial, path)
}

/// Copies a disk without the parts that were never written. `progress` gets the share that is done,
/// and says whether to go on.
pub fn copy_disk(
    source: &Path,
    target: &Path,
    mut progress: impl FnMut(f32) -> bool,
) -> io::Result<()> {
    let mut source = File::open(source)?;
    let size = source.metadata()?.len();
    let ranges = written_ranges(&source, size)?;
    let total: u64 = ranges.iter().map(|(_, length)| length).sum();
    let mut target = create_blank(target, size)?;
    let mut buffer = vec![0; 4 << 20];
    let mut done = 0;
    for (start, length) in ranges {
        source.seek(SeekFrom::Start(start))?;
        target.seek(SeekFrom::Start(start))?;
        let mut left = length;
        while left > 0 {
            let part = &mut buffer[..left.min(4 << 20) as usize];
            source.read_exact(part)?;
            target.write_all(part)?;
            left -= part.len() as u64;
            done += part.len() as u64;
            if !progress(done as f32 / total as f32) {
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
    }
    target.sync_all()
}

/// The parts of a file that take space on the host's disk, as start and length.
fn written_ranges(file: &File, size: u64) -> io::Result<Vec<(u64, u64)>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < size {
        let rest = FILE_ALLOCATED_RANGE_BUFFER {
            FileOffset: start as i64,
            Length: (size - start) as i64,
        };
        let mut found = [FILE_ALLOCATED_RANGE_BUFFER::default(); 512];
        let mut returned = 0;
        let result = unsafe {
            DeviceIoControl(
                HANDLE(file.as_raw_handle()),
                FSCTL_QUERY_ALLOCATED_RANGES,
                Some(&rest as *const _ as *const _),
                size_of_val(&rest) as u32,
                Some(found.as_mut_ptr().cast()),
                size_of_val(&found) as u32,
                Some(&mut returned),
                None,
            )
        };
        let more = match result {
            Ok(()) => false,
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => true,
            Err(e) => return Err(e.into()),
        };
        let count = returned as usize / size_of::<FILE_ALLOCATED_RANGE_BUFFER>();
        for range in &found[..count] {
            let (from, length) = (range.FileOffset as u64, range.Length as u64);
            ranges.push((from, length.min(size - from)));
            start = from + length;
        }
        if !more || count == 0 {
            break;
        }
    }
    Ok(ranges)
}

/// Overwrites the start of the partition called `name` on an existing GPT disk.
pub fn write_partition(disk: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let mut disk = File::options().read(true).write(true).open(disk)?;
    let mut entries = vec![0; GPT_ENTRIES_BYTES];
    disk.seek(SeekFrom::Start(2 * SECTOR))?;
    disk.read_exact(&mut entries)?;
    let mut encoded: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    encoded.resize(72, 0);
    let entry = entries
        .chunks(GPT_ENTRY_SIZE)
        .find(|entry| entry[56..] == encoded)
        .ok_or_else(|| invalid(&format!("the disk has no partition {name}")))?;
    let lba = |at: usize| u64::from_le_bytes(entry[at..at + 8].try_into().unwrap());
    if data.len() as u64 > (lba(40) + 1 - lba(32)) * SECTOR {
        return Err(invalid(&format!("the partition {name} is too small")));
    }
    write_at(&mut disk, lba(32) * SECTOR, data)
}

fn gpt_header(lba: u64, other_lba: u64, entries_lba: u64, last_lba: u64, entries: &[u8]) -> Vec<u8> {
    let mut header = vec![0u8; SECTOR as usize];
    header[0..8].copy_from_slice(b"EFI PART");
    header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // Revision 1.0
    header[12..16].copy_from_slice(&92u32.to_le_bytes()); // Header size
    header[24..32].copy_from_slice(&lba.to_le_bytes());
    header[32..40].copy_from_slice(&other_lba.to_le_bytes());
    header[40..48].copy_from_slice(&(2 + GPT_ENTRIES_SECTORS).to_le_bytes()); // First usable
    header[48..56].copy_from_slice(&(last_lba - GPT_ENTRIES_SECTORS - 1).to_le_bytes());
    header[56..72].copy_from_slice(&DISK_GUID);
    header[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    header[80..84].copy_from_slice(&((entries.len() / GPT_ENTRY_SIZE) as u32).to_le_bytes());
    header[84..88].copy_from_slice(&(GPT_ENTRY_SIZE as u32).to_le_bytes());
    header[88..92].copy_from_slice(&crc32(entries).to_le_bytes());
    let crc = crc32(&header[..92]);
    header[16..20].copy_from_slice(&crc.to_le_bytes());
    header
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |crc, &byte| {
        (0..8).fold(crc ^ byte as u32, |c, _| (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg()))
    })
}

fn write_at(file: &mut File, offset: u64, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}

/// Header of an Android sparse image.
struct SparseHeader {
    file_header_size: u16,
    chunk_header_size: u16,
    block_size: u32,
    total_blocks: u32,
    total_chunks: u32,
}

/// Reads a sparse header, or returns `None` if the file is a plain raw image.
fn read_sparse_header(reader: &mut impl Read) -> io::Result<Option<SparseHeader>> {
    let mut h = Vec::new();
    reader.take(28).read_to_end(&mut h)?;
    if h.len() < 28 || h[0..4] != 0xED26_FF3Au32.to_le_bytes() {
        return Ok(None);
    }
    let u16_at = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
    let header = SparseHeader {
        file_header_size: u16_at(8),
        chunk_header_size: u16_at(10),
        block_size: u32_at(12),
        total_blocks: u32_at(16),
        total_chunks: u32_at(20),
    };
    if header.file_header_size < 28 || header.chunk_header_size < 12 {
        return Err(invalid("bad sparse image header"));
    }
    Ok(Some(header))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

fn expanded_size(path: &Path) -> io::Result<u64> {
    let mut file = File::open(path)?;
    Ok(match read_sparse_header(&mut file)? {
        Some(h) => h.block_size as u64 * h.total_blocks as u64,
        None => file.metadata()?.len(),
    })
}

/// Copies a raw or sparse image to `offset`. Blank areas are skipped: the target is all zeros.
fn copy_image(path: &Path, disk: &mut File, offset: u64) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(1 << 20, File::open(path)?);
    let Some(header) = read_sparse_header(&mut reader)? else {
        reader.seek(SeekFrom::Start(0))?;
        disk.seek(SeekFrom::Start(offset))?;
        io::copy(&mut reader, disk)?;
        return Ok(());
    };
    reader.seek_relative(header.file_header_size as i64 - 28)?;

    let mut position = offset;
    let end = offset + header.block_size as u64 * header.total_blocks as u64;
    for _ in 0..header.total_chunks {
        let mut chunk = vec![0u8; header.chunk_header_size as usize];
        reader.read_exact(&mut chunk)?;
        let kind = u16::from_le_bytes([chunk[0], chunk[1]]);
        let blocks = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
        let len = blocks as u64 * header.block_size as u64;
        if kind != 0xCAC4 && position + len > end {
            return Err(invalid("sparse image chunk exceeds the image size"));
        }
        match kind {
            0xCAC1 => {
                disk.seek(SeekFrom::Start(position))?;
                if io::copy(&mut reader.by_ref().take(len), disk)? != len {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            }
            0xCAC2 => {
                let mut pattern = [0u8; 4];
                reader.read_exact(&mut pattern)?;
                if pattern != [0; 4] {
                    disk.seek(SeekFrom::Start(position))?;
                    let block = pattern.repeat(header.block_size as usize / 4);
                    for _ in 0..blocks {
                        disk.write_all(&block)?;
                    }
                }
            }
            0xCAC3 => {}
            0xCAC4 => {
                reader.seek_relative(4)?; // Checksum
                continue;
            }
            _ => return Err(invalid("unknown sparse image chunk")),
        }
        position += len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_reference() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn builds_disk_from_raw_and_sparse_images() {
        let dir = std::env::temp_dir().join(format!("aethervm-gpt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("raw"), [7u8; 1000]).unwrap();
        // Sparse: one raw block, one skipped block, one block filled with 0x01020304.
        let mut sparse = Vec::new();
        sparse.extend(0xED26_FF3Au32.to_le_bytes());
        for v in [1u16, 0, 28, 12] {
            sparse.extend(v.to_le_bytes());
        }
        for v in [4096u32, 3, 3, 0] {
            sparse.extend(v.to_le_bytes());
        }
        let mut chunk = |kind: u16, data: &[u8]| {
            sparse.extend(kind.to_le_bytes());
            sparse.extend([0, 0]);
            sparse.extend(1u32.to_le_bytes());
            sparse.extend((12 + data.len() as u32).to_le_bytes());
            sparse.extend(data);
        };
        chunk(0xCAC1, &[9; 4096]);
        chunk(0xCAC3, &[]);
        chunk(0xCAC2, &[4, 3, 2, 1]);
        fs::write(dir.join("sparse"), sparse).unwrap();

        let part = |name: &str, image: Option<&str>, size| Partition {
            name: name.into(),
            image: image.map(|i| dir.join(i)),
            size,
        };
        let path = dir.join("disk.img");
        let parts = [part("a", Some("raw"), 0), part("b", Some("sparse"), 0), part("c", None, 4096)];
        build_gpt_disk(&path, &parts).unwrap();
        write_partition(&path, "c", &[5; 4096]).unwrap();
        assert!(write_partition(&path, "c", &[5; 4097]).is_err());
        assert!(write_partition(&path, "d", &[5]).is_err());
        let disk = fs::read(&path).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        let mb = ALIGNMENT as usize;
        assert_eq!(disk.len(), 5 * mb);
        assert_eq!(&disk[512..520], b"EFI PART");
        assert_eq!(&disk[disk.len() - 512..][..8], b"EFI PART");
        assert_eq!(disk[mb..mb + 1000], [7u8; 1000]);
        assert_eq!(disk[2 * mb..2 * mb + 4096], [9u8; 4096]);
        assert_eq!(disk[2 * mb + 4096..2 * mb + 8192], [0u8; 4096]);
        assert_eq!(disk[2 * mb + 8192..2 * mb + 8196], [4, 3, 2, 1]);
        assert_eq!(disk[3 * mb..3 * mb + 4097], [&[5; 4096][..], &[0]].concat());
        assert_eq!(disk[1024 + 56], b'a');
        assert_eq!(disk[1024 + 128 + 40..][..8], ((2 * mb as u64 + 12288) / 512 - 1).to_le_bytes());
    }
}
