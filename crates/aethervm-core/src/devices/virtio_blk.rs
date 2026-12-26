use super::virtio_pci::VirtioDevice;
use super::virtqueue::{Descriptor, QUEUE_SIZE_MAX};
use crate::memory::GuestMemory;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

const SECTOR_SIZE: u64 = 512;
/// Data segments per request: a full queue minus the header and status descriptors.
const SEG_MAX: u32 = QUEUE_SIZE_MAX as u32 - 2;

const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_FLUSH: u64 = 1 << 9;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;
const ID_BYTES: usize = 20;

const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

/// virtio-blk device backed by a raw image file.
pub struct VirtioBlk {
    file: File,
    capacity_sectors: u64,
    read_only: bool,
    id: [u8; ID_BYTES],
    config: [u8; 16],
}

impl VirtioBlk {
    pub fn open(path: &Path, read_only: bool, serial: &str) -> std::io::Result<Self> {
        // Let others read the image but not write it: two writers would corrupt the filesystem.
        const FILE_SHARE_READ: u32 = 1;
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        let len = file.metadata()?.len();
        let capacity_sectors = len / SECTOR_SIZE;
        if capacity_sectors == 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "Disk image is smaller than one 512-byte sector",
            ));
        }
        println!(
            "[AetherVM] Attached virtio-blk disk: {} ({} MB{})",
            path.display(),
            len / (1024 * 1024),
            if read_only { ", read-only" } else { "" }
        );

        let mut id = [0u8; ID_BYTES];
        let serial_len = serial.len().min(ID_BYTES);
        id[..serial_len].copy_from_slice(&serial.as_bytes()[..serial_len]);
        let mut config = [0u8; 16];
        config[0..8].copy_from_slice(&capacity_sectors.to_le_bytes());
        config[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());

        Ok(Self { file, capacity_sectors, read_only, id, config })
    }

    /// Validates a transfer against the disk size and buffer direction, and seeks to its start.
    fn begin_transfer(
        &mut self,
        sector: u64,
        data: &[Descriptor],
        device_writes: bool,
    ) -> std::io::Result<()> {
        let total: u64 = data.iter().map(|d| d.len as u64).sum();
        let in_bounds = total % SECTOR_SIZE == 0
            && sector
                .checked_add(total / SECTOR_SIZE)
                .is_some_and(|end| end <= self.capacity_sectors);
        let direction_ok = data.iter().all(|d| d.device_writable() == device_writes);
        if !in_bounds || !direction_ok {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.file.seek(SeekFrom::Start(sector * SECTOR_SIZE))?;
        Ok(())
    }

    fn read_sectors(
        &mut self,
        mem: &GuestMemory,
        sector: u64,
        data: &[Descriptor],
    ) -> std::io::Result<u32> {
        self.begin_transfer(sector, data, true)?;
        let mut written = 0u32;
        for desc in data {
            let mut host_buf = vec![0u8; desc.len as usize];
            self.file.read_exact(&mut host_buf)?;
            mem.write_bytes(desc.addr as usize, &host_buf);
            written = written.saturating_add(desc.len);
        }
        Ok(written)
    }

    fn write_sectors(
        &mut self,
        mem: &GuestMemory,
        sector: u64,
        data: &[Descriptor],
    ) -> std::io::Result<u32> {
        if self.read_only {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.begin_transfer(sector, data, false)?;
        for desc in data {
            let mut host_buf = vec![0u8; desc.len as usize];
            mem.read_bytes(desc.addr as usize, &mut host_buf);
            self.file.write_all(&host_buf)?;
        }
        Ok(0)
    }

    fn flush(&self) -> std::io::Result<u32> {
        if !self.read_only {
            self.file.sync_data()?;
        }
        Ok(0)
    }

    fn read_id(&self, mem: &GuestMemory, data: &[Descriptor]) -> std::io::Result<u32> {
        match data {
            [d] if d.len as usize >= ID_BYTES && d.device_writable() => {
                mem.write_bytes(d.addr as usize, &self.id);
                Ok(ID_BYTES as u32)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
}

impl VirtioDevice for VirtioBlk {
    fn device_type(&self) -> u16 {
        2
    }

    fn pci_class(&self) -> u32 {
        0x01_0000 // Mass storage
    }

    fn features(&self) -> u64 {
        F_SEG_MAX | F_FLUSH | if self.read_only { F_RO } else { 0 }
    }

    fn config(&self) -> &[u8] {
        &self.config
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn process(
        &mut self,
        _queue: usize,
        mem: &GuestMemory,
        _head: u16,
        chain: &[Descriptor],
    ) -> Option<u32> {
        // A request is a 16-byte header, data buffers, and a writable status byte.
        let [header, data @ .., status] = chain else {
            return Some(0);
        };
        if header.len < 16 || status.len < 1 || !status.device_writable() {
            return Some(0);
        }
        let mut hdr = [0u8; 16];
        mem.read_bytes(header.addr as usize, &mut hdr);
        let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

        let result = match req_type {
            T_IN => self.read_sectors(mem, sector, data),
            T_OUT => self.write_sectors(mem, sector, data),
            T_FLUSH => self.flush(),
            T_GET_ID => self.read_id(mem, data),
            _ => Err(ErrorKind::Unsupported.into()),
        };
        let (code, written) = match result {
            Ok(written) => (S_OK, written),
            Err(e) if e.kind() == ErrorKind::Unsupported => (S_UNSUPP, 0),
            Err(e) => {
                eprintln!("[AetherVM] virtio-blk request type {req_type} at sector {sector} failed: {e}");
                (S_IOERR, 0)
            }
        };
        mem.write_bytes(status.addr as usize, &[code]);
        Some(written.saturating_add(1))
    }
}
