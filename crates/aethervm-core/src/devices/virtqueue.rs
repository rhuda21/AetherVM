use crate::memory::GuestMemory;
use std::sync::atomic::{fence, Ordering};

pub const QUEUE_SIZE_MAX: u16 = 256;

const AVAIL_F_NO_INTERRUPT: u16 = 1;

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;

/// A guest buffer described by one virtqueue descriptor, already checked to be inside guest RAM.
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    flags: u16,
}

impl Descriptor {
    pub fn device_writable(&self) -> bool {
        (self.flags & DESC_F_WRITE) != 0
    }
}

/// Split virtqueue state, as programmed by the driver.
pub struct Virtqueue {
    pub size: u16,
    pub ready: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    last_avail: u16,
}

impl Default for Virtqueue {
    fn default() -> Self {
        Self {
            size: QUEUE_SIZE_MAX,
            ready: false,
            desc: 0,
            avail: 0,
            used: 0,
            last_avail: 0,
        }
    }
}

impl Virtqueue {
    /// Takes the next available chain and its head index, or `Ok(None)` if the queue is empty.
    pub fn pop(&mut self, mem: &GuestMemory) -> Result<Option<(u16, Vec<Descriptor>)>, &'static str> {
        let entries = self.size as u64;
        if entries == 0
            || self.avail % 2 != 0
            || self.used % 4 != 0
            || !mem.contains(self.desc, entries * 16)
            || !mem.contains(self.avail, 4 + entries * 2)
            || !mem.contains(self.used, 4 + entries * 8)
        {
            return Err("virtqueue is misaligned or outside guest RAM");
        }
        // Acquire: another CPU may be adding entries right now.
        if self.last_avail == mem.load_u16(self.avail as usize + 2) {
            return Ok(None);
        }
        let slot = (self.last_avail % self.size) as usize;
        let head = mem.read_u16(self.avail as usize + 4 + slot * 2);
        let chain = self.read_chain(mem, head).ok_or("malformed descriptor chain")?;
        self.last_avail = self.last_avail.wrapping_add(1);
        Ok(Some((head, chain)))
    }

    /// Returns a chain obtained from [`pop`](Self::pop) to the driver.
    pub fn push_used(&self, mem: &GuestMemory, head: u16, bytes_written: u32) {
        let used = self.used as usize;
        let idx = mem.read_u16(used + 2);
        let elem = used + 4 + (idx % self.size) as usize * 8;
        mem.write_u32(elem, head as u32);
        mem.write_u32(elem + 4, bytes_written);
        // Release: the driver may be watching this index from another CPU.
        mem.store_u16(used + 2, idx.wrapping_add(1));
    }

    /// Whether the driver wants to be interrupted about returned chains.
    pub fn wants_interrupt(&self, mem: &GuestMemory) -> bool {
        // The driver allows interrupts and then looks for returned chains once more. Without the
        // fence, both sides could miss each other.
        fence(Ordering::SeqCst);
        (mem.load_u16(self.avail as usize) & AVAIL_F_NO_INTERRUPT) == 0
    }

    fn read_chain(&self, mem: &GuestMemory, head: u16) -> Option<Vec<Descriptor>> {
        let mut chain = Vec::new();
        let mut idx = head;
        loop {
            if idx >= self.size || chain.len() >= self.size as usize {
                return None;
            }
            let gpa = self.desc as usize + idx as usize * 16;
            let desc = Descriptor {
                addr: mem.read_u64(gpa)?,
                len: mem.read_u32(gpa + 8),
                flags: mem.read_u16(gpa + 12),
            };
            idx = mem.read_u16(gpa + 14);
            if !mem.contains(desc.addr, desc.len as u64) {
                return None;
            }
            let has_next = (desc.flags & DESC_F_NEXT) != 0;
            chain.push(desc);
            if !has_next {
                return Some(chain);
            }
        }
    }
}
