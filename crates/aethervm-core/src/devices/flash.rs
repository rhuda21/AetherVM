//! The flash chip with the firmware. It ends at 4 GB, where the processor starts. The first part
//! holds the firmware's settings, such as what to start, and is kept in a file.

use crate::memory::GuestMemory;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use std::ptr::NonNull;
use windows::Win32::System::Memory::*;

const END: u64 = 1 << 32;
const PAGE_SIZE: usize = 0x1000;
/// How much is erased at once
const BLOCK_SIZE: usize = 0x1000;

// Commands, written to any address of the chip
const WRITE_BYTE: u8 = 0x10;
const ERASE_BLOCK: u8 = 0x20;
const CLEAR_STATUS: u8 = 0x50;
const READ_STATUS: u8 = 0x70;
const READ_ID: u8 = 0x90;
const CONFIRM_ERASE: u8 = 0xD0;
const READ_ARRAY: u8 = 0xFF;

const STATUS_READY: u64 = 0;

pub struct Flash {
    memory: NonNull<u8>,
    size: usize,
    /// The size of the part that the guest can change
    settings_size: usize,
    file: File,
    /// The command that waits for its second write
    command: Option<u8>,
    /// Whether the guest sees the contents. Otherwise it reads the status.
    mapped: bool,
    /// What the file does not have yet
    changed: Range<usize>,
}

// The memory belongs to this alone, apart from the guest, which only reads it.
unsafe impl Send for Flash {}

impl Flash {
    /// Places `code` at the end of the first 4 GB, and the settings from a file before it.
    pub fn new(memory: &GuestMemory, code: &[u8], settings: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(settings)?;
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        let settings_size = contents.len();
        contents.extend_from_slice(code);
        let size = contents.len();
        if settings_size == 0 || size > 16 << 20 || [settings_size, size].iter().any(|n| n % PAGE_SIZE != 0) {
            return Err(io::Error::new(ErrorKind::InvalidData, "the firmware files are damaged"));
        }
        let start = unsafe { VirtualAlloc(None, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let start = NonNull::new(start.cast::<u8>()).ok_or_else(io::Error::last_os_error)?;
        unsafe { std::ptr::copy_nonoverlapping(contents.as_ptr(), start.as_ptr(), size) };
        let mut flash = Self {
            memory: start,
            size,
            settings_size,
            file,
            command: None,
            mapped: false,
            changed: 0..0,
        };
        flash.map(memory);
        Ok(flash)
    }

    /// The offset within the chip of a guest address.
    pub fn offset(&self, gpa: u64) -> Option<usize> {
        let offset = gpa.checked_sub(END - self.size as u64)?;
        (offset < self.size as u64).then_some(offset as usize)
    }

    /// Reads that end up here are those of the status.
    pub fn read(&self) -> u64 {
        STATUS_READY
    }

    pub fn write(&mut self, memory: &GuestMemory, offset: usize, val: u8) {
        match self.command.take() {
            Some(WRITE_BYTE) => return self.store(offset..offset + 1, |old| old & val),
            Some(ERASE_BLOCK) if val == CONFIRM_ERASE => {
                let block = offset - offset % BLOCK_SIZE;
                return self.store(block..block + BLOCK_SIZE, |_| 0xFF);
            }
            _ => {}
        }
        match val {
            WRITE_BYTE | ERASE_BLOCK => self.command = Some(val),
            READ_STATUS | READ_ID => {
                if self.mapped {
                    memory.unmap_host_memory(END - self.size as u64, self.size as u64);
                    self.mapped = false;
                }
            }
            READ_ARRAY => {
                self.map(memory);
                self.save();
            }
            CLEAR_STATUS | _ => {}
        }
    }

    fn map(&mut self, memory: &GuestMemory) {
        if self.mapped {
            return;
        }
        let (gpa, address) = (END - self.size as u64, self.memory.as_ptr().cast());
        // The memory lives as long as the machine.
        match unsafe { memory.map_rom(gpa, address, self.size as u64) } {
            Ok(()) => self.mapped = true,
            Err(e) => eprintln!("[AetherVM] The firmware cannot be shown to the guest: {e}"),
        }
    }

    fn store(&mut self, range: Range<usize>, change: impl Fn(u8) -> u8) {
        if range.end > self.settings_size {
            return;
        }
        for offset in range.clone() {
            unsafe {
                let byte = self.memory.as_ptr().add(offset);
                byte.write_volatile(change(byte.read_volatile()));
            }
        }
        self.changed = if self.changed.is_empty() {
            range
        } else {
            self.changed.start.min(range.start)..self.changed.end.max(range.end)
        };
    }

    /// Writes what has changed to the file.
    fn save(&mut self) {
        let range = std::mem::take(&mut self.changed);
        if range.is_empty() {
            return;
        }
        let mut bytes = vec![0; range.len()];
        unsafe {
            let start = self.memory.as_ptr().add(range.start);
            std::ptr::copy_nonoverlapping(start, bytes.as_mut_ptr(), bytes.len());
        }
        let result = self.file.seek(SeekFrom::Start(range.start as u64));
        if let Err(e) = result.and_then(|_| self.file.write_all(&bytes)) {
            eprintln!("[AetherVM] The firmware's settings cannot be saved: {e}");
        }
    }
}

impl Drop for Flash {
    fn drop(&mut self) {
        self.save();
        unsafe {
            let _ = VirtualFree(self.memory.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}
