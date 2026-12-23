use crate::memory::GuestMemory;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_MMIO_VERSION: u32 = 2;
const VIRTIO_DEVICE_ID_BLK: u32 = 2;
const VIRTIO_VENDOR_ID: u32 = 0x4145_5448; // "AETH"

const VIRTIO_F_VERSION_1: u64 = 1 << 32;

const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

pub struct VirtioBlk {
    file: Option<File>,
    capacity_sectors: u64,
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    queue_sel: u32,
    queue_num: u32,
    queue_ready: u32,
    queue_desc: u64,
    queue_avail: u64,
    queue_used: u64,
    last_avail_idx: u16,
    interrupt_status: u32,
    status: u32,
}

impl VirtioBlk {
    pub fn new(disk_path: Option<&Path>) -> std::io::Result<Self> {
        let (file, capacity_sectors) = if let Some(path) = disk_path {
            let f = OpenOptions::new().read(true).write(true).open(path)?;
            let len = f.metadata()?.len();
            println!(
                "[AetherVM] Attached virtio-blk disk: {} ({} MB, {} sectors)",
                path.display(),
                len / (1024 * 1024),
                len / 512
            );
            (Some(f), len / 512)
        } else {
            (None, 0)
        };

        Ok(Self {
            file,
            capacity_sectors,
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            queue_sel: 0,
            queue_num: 128,
            queue_ready: 0,
            queue_desc: 0,
            queue_avail: 0,
            queue_used: 0,
            last_avail_idx: 0,
            interrupt_status: 0,
            status: 0,
        })
    }

    pub fn is_attached(&self) -> bool {
        self.file.is_some()
    }

    pub fn has_pending_irq(&self) -> bool {
        (self.interrupt_status & 0x3) != 0
    }

    fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features = 0;
        self.driver_features_sel = 0;
        self.queue_sel = 0;
        self.queue_num = 128;
        self.queue_ready = 0;
        self.queue_desc = 0;
        self.queue_avail = 0;
        self.queue_used = 0;
        self.last_avail_idx = 0;
        self.interrupt_status = 0;
        self.status = 0;
    }

    pub fn mmio_read(&self, offset: u64) -> u32 {
        if !self.is_attached() {
            return 0;
        }
        match offset {
            0x000 => VIRTIO_MMIO_MAGIC,
            0x004 => VIRTIO_MMIO_VERSION,
            0x008 => VIRTIO_DEVICE_ID_BLK,
            0x00C => VIRTIO_VENDOR_ID,
            0x010 => {
                let features = VIRTIO_F_VERSION_1;
                if self.device_features_sel == 0 {
                    features as u32
                } else if self.device_features_sel == 1 {
                    (features >> 32) as u32
                } else {
                    0
                }
            }
            0x034 => {
                if self.queue_sel == 0 {
                    128
                } else {
                    0
                }
            }
            0x044 => self.queue_ready,
            0x060 => self.interrupt_status,
            0x070 => self.status,
            0x0FC => 1, // ConfigGeneration
            0x100 => self.capacity_sectors as u32,
            0x104 => (self.capacity_sectors >> 32) as u32,
            _ => 0,
        }
    }

    pub fn mmio_write(&mut self, offset: u64, val: u32, mem: &GuestMemory) {
        if !self.is_attached() {
            return;
        }
        match offset {
            0x014 => self.device_features_sel = val,
            0x020 => {
                if self.driver_features_sel == 0 {
                    self.driver_features =
                        (self.driver_features & 0xFFFF_FFFF_0000_0000) | (val as u64);
                } else if self.driver_features_sel == 1 {
                    self.driver_features =
                        (self.driver_features & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
                }
            }
            0x024 => self.driver_features_sel = val,
            0x030 => self.queue_sel = val,
            0x038 => {
                if self.queue_sel == 0 {
                    self.queue_num = val.min(128);
                }
            }
            0x044 => {
                if self.queue_sel == 0 {
                    self.queue_ready = val & 1;
                }
            }
            0x050 => {
                if val == 0 && self.queue_ready == 1 {
                    self.process_queue(mem);
                }
            }
            0x064 => {
                self.interrupt_status &= !val;
            }
            0x070 => {
                if val == 0 {
                    self.reset();
                } else {
                    self.status = val;
                }
            }
            0x080 => self.queue_desc = (self.queue_desc & 0xFFFF_FFFF_0000_0000) | (val as u64),
            0x084 => {
                self.queue_desc =
                    (self.queue_desc & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            }
            0x090 => {
                self.queue_avail = (self.queue_avail & 0xFFFF_FFFF_0000_0000) | (val as u64);
            }
            0x094 => {
                self.queue_avail =
                    (self.queue_avail & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            }
            0x0A0 => self.queue_used = (self.queue_used & 0xFFFF_FFFF_0000_0000) | (val as u64),
            0x0A4 => {
                self.queue_used =
                    (self.queue_used & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            }
            _ => {}
        }
    }

    fn read_u16(mem: &GuestMemory, gpa: usize) -> u16 {
        let mut buf = [0u8; 2];
        mem.read_bytes(gpa, &mut buf);
        u16::from_le_bytes(buf)
    }

    fn read_u32(mem: &GuestMemory, gpa: usize) -> u32 {
        let mut buf = [0u8; 4];
        mem.read_bytes(gpa, &mut buf);
        u32::from_le_bytes(buf)
    }

    fn write_u16(mem: &GuestMemory, gpa: usize, val: u16) {
        mem.write_bytes(gpa, &val.to_le_bytes());
    }

    fn process_queue(&mut self, mem: &GuestMemory) {
        let qsize = self.queue_num as u16;
        if qsize == 0 || self.queue_desc == 0 || self.queue_avail == 0 || self.queue_used == 0 {
            return;
        }

        let avail_idx = Self::read_u16(mem, (self.queue_avail + 2) as usize);
        let mut processed_any = false;

        while self.last_avail_idx != avail_idx {
            let ring_slot = (self.last_avail_idx % qsize) as u64;
            let head_desc_idx =
                Self::read_u16(mem, (self.queue_avail + 4 + ring_slot * 2) as usize);

            let bytes_written = self.execute_descriptor_chain(mem, head_desc_idx, qsize);

            let used_idx = Self::read_u16(mem, (self.queue_used + 2) as usize);
            let used_slot = (used_idx % qsize) as u64;
            let elem_gpa = (self.queue_used + 4 + used_slot * 8) as usize;
            mem.write_u32(elem_gpa, head_desc_idx as u32);
            mem.write_u32(elem_gpa + 4, bytes_written);
            Self::write_u16(mem, (self.queue_used + 2) as usize, used_idx.wrapping_add(1));

            self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
            processed_any = true;
        }

        if processed_any {
            self.interrupt_status |= 0x01; // Used Buffer Notification
        }
    }

    fn execute_descriptor_chain(&mut self, mem: &GuestMemory, head_idx: u16, qsize: u16) -> u32 {
        let mut chain = Vec::new();
        let mut idx = head_idx;

        for _ in 0..qsize {
            let desc_gpa = (self.queue_desc + (idx as u64) * 16) as usize;
            let addr = mem.read_u64(desc_gpa).unwrap_or(0);
            let len = Self::read_u32(mem, desc_gpa + 8);
            let flags = Self::read_u16(mem, desc_gpa + 12);
            let next = Self::read_u16(mem, desc_gpa + 14);
            chain.push((addr, len, flags));

            if (flags & VRING_DESC_F_NEXT) != 0 {
                idx = next;
            } else {
                break;
            }
        }

        if chain.len() < 2 {
            return 0;
        }

        // Descriptor 0: 16-byte virtio_blk_req header
        let (hdr_addr, hdr_len, _) = chain[0];
        if hdr_len < 16 {
            return 0;
        }
        let mut hdr = [0u8; 16];
        mem.read_bytes(hdr_addr as usize, &mut hdr);
        let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

        let (status_addr, _, status_flags) = chain[chain.len() - 1];
        let mut status_byte = VIRTIO_BLK_S_OK;
        let mut total_device_written = 0u32;

        if let Some(ref mut file) = self.file {
            match req_type {
                VIRTIO_BLK_T_IN => {
                    let mut byte_offset = sector * 512;
                    for &(buf_addr, buf_len, flags) in &chain[1..chain.len() - 1] {
                        if (flags & VRING_DESC_F_WRITE) == 0 {
                            status_byte = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        if file.seek(SeekFrom::Start(byte_offset)).is_err() {
                            status_byte = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        let mut host_buf = vec![0u8; buf_len as usize];
                        if file.read_exact(&mut host_buf).is_err() {
                            status_byte = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        mem.write_bytes(buf_addr as usize, &host_buf);
                        byte_offset += buf_len as u64;
                        total_device_written += buf_len;
                    }
                }
                VIRTIO_BLK_T_OUT => {
                    let mut byte_offset = sector * 512;
                    for &(buf_addr, buf_len, flags) in &chain[1..chain.len() - 1] {
                        if (flags & VRING_DESC_F_WRITE) != 0 {
                            status_byte = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        if file.seek(SeekFrom::Start(byte_offset)).is_err() {
                            status_byte = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        let mut host_buf = vec![0u8; buf_len as usize];
                        mem.read_bytes(buf_addr as usize, &mut host_buf);
                        if file.write_all(&host_buf).is_err() {
                            status_byte = VIRTIO_BLK_S_IOERR;
                            break;
                        }
                        byte_offset += buf_len as u64;
                    }
                }
                VIRTIO_BLK_T_FLUSH => {
                    if file.flush().is_err() {
                        status_byte = VIRTIO_BLK_S_IOERR;
                    }
                }
                _ => {
                    status_byte = VIRTIO_BLK_S_UNSUPP;
                }
            }
        } else {
            status_byte = VIRTIO_BLK_S_IOERR;
        }

        if (status_flags & VRING_DESC_F_WRITE) != 0 {
            mem.write_bytes(status_addr as usize, &[status_byte]);
            total_device_written += 1;
        }

        total_device_written
    }
}