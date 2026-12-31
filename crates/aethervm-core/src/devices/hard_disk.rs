//! A SATA or IDE hard disk in an image file. Every system has a driver for one, unlike for
//! virtio-blk.

use crate::memory::GuestMemory;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

const SECTOR_SIZE: u64 = 512;

pub const ERROR_ABORTED: u8 = 0x04;
const ERROR_NOT_FOUND: u8 = 0x10;
const ERROR_DATA: u8 = 0x40;

/// Where a command's data goes or comes from: address and size of each part
pub type Parts = Vec<(u64, u32)>;

/// What a command leads to.
pub enum Answer {
    /// How many bytes were moved to or from memory
    Moved(u32),
    /// Data for the system, sent in the old way that announces it
    Data(Vec<u8>),
    /// Nothing but this in the register for the number of sectors
    Done(u8),
}

pub struct HardDisk {
    file: File,
    sectors: u64,
}

impl HardDisk {
    pub fn open(path: &Path) -> io::Result<Self> {
        // Let others read the image but not write it: two writers would corrupt the filesystem.
        const FILE_SHARE_READ: u32 = 1;
        let file =
            OpenOptions::new().read(true).write(true).share_mode(FILE_SHARE_READ).open(path)?;
        let size = file.metadata()?.len();
        let sectors = size / SECTOR_SIZE;
        if sectors == 0 {
            return Err(io::Error::new(ErrorKind::InvalidData, "the disk image is empty"));
        }
        println!("[AetherVM] Attached disk: {} ({} MB)", path.display(), size >> 20);
        Ok(Self { file, sectors })
    }

    /// The largest geometry that old systems understand: cylinders, heads, and sectors of a track.
    pub fn geometry(&self) -> (u16, u16, u16) {
        ((self.sectors / (16 * 63)).clamp(1, 16383) as u16, 16, 63)
    }

    /// Reads sectors into `data`. Fails with the value for the error register.
    pub fn read(&mut self, first: u64, data: &mut [u8]) -> Result<(), u8> {
        self.check(first, data.len() as u64 / SECTOR_SIZE)?;
        let result = self.file.seek(SeekFrom::Start(first * SECTOR_SIZE));
        result.and_then(|_| self.file.read_exact(data)).map_err(|e| {
            eprintln!("[AetherVM] Reading the disk at sector {first} failed: {e}");
            ERROR_DATA
        })
    }

    /// Writes `data` to sectors. Fails with the value for the error register.
    pub fn write(&mut self, first: u64, data: &[u8]) -> Result<(), u8> {
        self.check(first, data.len() as u64 / SECTOR_SIZE)?;
        let result = self.file.seek(SeekFrom::Start(first * SECTOR_SIZE));
        result.and_then(|_| self.file.write_all(data)).map_err(|e| {
            eprintln!("[AetherVM] Writing the disk at sector {first} failed: {e}");
            ERROR_DATA
        })
    }

    /// Carries out a command from its frame. Fails with the value for the error register.
    pub fn execute(
        &mut self,
        frame: &[u8; 20],
        parts: &Parts,
        mem: &GuestMemory,
    ) -> Result<Answer, u8> {
        let short = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7] & 0x0F]) as u64;
        let long = u64::from_le_bytes([
            frame[4], frame[5], frame[6], frame[8], frame[9], frame[10], 0, 0,
        ]);
        // Zero stands for one more than fits.
        let few = if frame[12] == 0 { 256 } else { frame[12] as u64 };
        let many = match u16::from_le_bytes([frame[12], frame[13]]) {
            0 => 0x1_0000,
            count => count as u64,
        };
        match frame[2] {
            // Old and new, and with or without DMA, which makes no difference here
            0x20 | 0x21 | 0xC4 | 0xC8 => self.transfer(short, few, parts, mem, false),
            0x24 | 0x25 | 0x29 => self.transfer(long, many, parts, mem, false),
            0x30 | 0x31 | 0xC5 | 0xCA => self.transfer(short, few, parts, mem, true),
            0x34 | 0x35 | 0x39 | 0x3D => {
                let answer = self.transfer(long, many, parts, mem, true)?;
                const WRITE_THROUGH: u8 = 0x3D;
                if frame[2] == WRITE_THROUGH {
                    self.flush()?;
                }
                Ok(answer)
            }
            0x40 | 0x41 => self.check(short, few).map(|_| Answer::Done(0)),
            0x42 => self.check(long, many).map(|_| Answer::Done(0)),
            0xE7 | 0xEA => self.flush().map(|_| Answer::Done(0)),
            0xEC => Ok(Answer::Data(self.identity())),
            0xE5 | 0x98 => Ok(Answer::Done(0xFF)), // Not asleep
            // Settings, old geometry, sectors at once, sleeping
            0xEF | 0x91 | 0xC6 | 0x10 | 0xE0..=0xE3 | 0xE6 => Ok(Answer::Done(0)),
            _ => Err(ERROR_ABORTED),
        }
    }

    fn check(&self, first: u64, count: u64) -> Result<(), u8> {
        let fits = first.checked_add(count).is_some_and(|end| end <= self.sectors);
        if fits { Ok(()) } else { Err(ERROR_NOT_FOUND) }
    }

    fn transfer(
        &mut self,
        first: u64,
        count: u64,
        parts: &Parts,
        mem: &GuestMemory,
        to_disk: bool,
    ) -> Result<Answer, u8> {
        self.check(first, count)?;
        let failed = |e: io::Error| {
            let what = if to_disk { "Writing" } else { "Reading" };
            eprintln!("[AetherVM] {what} the disk at sector {first} failed: {e}");
            ERROR_DATA
        };
        self.file.seek(SeekFrom::Start(first * SECTOR_SIZE)).map_err(failed)?;
        let size = count * SECTOR_SIZE;
        let mut left = size;
        let mut buffer = Vec::new();
        for &(address, len) in parts {
            let len = left.min(len as u64);
            if !mem.contains(address, len) {
                return Err(ERROR_ABORTED);
            }
            buffer.resize(len as usize, 0);
            if to_disk {
                mem.read_bytes(address as usize, &mut buffer);
                self.file.write_all(&buffer).map_err(failed)?;
            } else {
                self.file.read_exact(&mut buffer).map_err(failed)?;
                mem.write_bytes(address as usize, &buffer);
            }
            left -= len;
            if left == 0 {
                return Ok(Answer::Moved(size as u32));
            }
        }
        Err(ERROR_ABORTED) // Not enough room
    }

    fn flush(&mut self) -> Result<(), u8> {
        self.file.sync_data().map_err(|e| {
            eprintln!("[AetherVM] Saving the disk failed: {e}");
            ERROR_DATA
        })
    }

    /// What the disk says about itself.
    fn identity(&self) -> Vec<u8> {
        let mut words = [0u16; 256];
        write_text(&mut words[10..20], "AETHERVM-DISK-1");
        write_text(&mut words[23..27], "1.0");
        write_text(&mut words[27..47], "AetherVM Hard Disk");
        words[0] = 0x0040; // Not removable
        (words[1], words[3], words[6]) = (16383, 16, 63); // The largest old geometry
        words[47] = 0x8010;
        words[49] = 0x0F00; // Sector numbers, and can write to memory itself
        words[50] = 0x4000;
        words[53] = 0x0007;
        (words[54], words[55], words[56]) = (16383, 16, 63);
        let old_size = 16383u32 * 16 * 63;
        (words[57], words[58]) = (old_size as u16, (old_size >> 16) as u16);
        words[59] = 0x0110;
        let short = self.sectors.min(0x0FFF_FFFF) as u32;
        (words[60], words[61]) = (short as u16, (short >> 16) as u16);
        words[63] = 0x0007;
        words[64] = 0x0003;
        words[65..69].fill(120);
        words[76] = 0x000E; // All SATA speeds, one command at a time
        words[80] = 0x01F0;
        // Write cache and sleeping; long sector numbers and saving the cache
        (words[82], words[83], words[84]) = (0x0028, 0x7400, 0x4000);
        (words[85], words[86], words[87]) = (0x0028, 0x3400, 0x4000);
        words[88] = 0x407F;
        for (i, word) in words[100..104].iter_mut().enumerate() {
            *word = (self.sectors >> (16 * i)) as u16;
        }
        words[217] = 1; // Does not turn, so nobody needs to defragment it
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }
}

/// Writes a text the way drives do: filled up with spaces, and with the letters of each pair
/// swapped.
pub fn write_text(words: &mut [u16], text: &str) {
    let padded = format!("{text:len$}", len = words.len() * 2);
    for (word, pair) in words.iter_mut().zip(padded.as_bytes().chunks(2)) {
        *word = u16::from_be_bytes([pair[0], pair[1]]);
    }
}
