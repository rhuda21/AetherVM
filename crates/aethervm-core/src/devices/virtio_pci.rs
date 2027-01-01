use super::pci::{self, ConfigSpace, Msi, PciDevice};
use super::virtqueue::{Descriptor, Virtqueue, QUEUE_SIZE_MAX};
use crate::memory::GuestMemory;

const VIRTIO_F_VERSION_1: u64 = 1 << 32;

const STATUS_DRIVER_OK: u8 = 0x04;
const STATUS_FEATURES_OK: u8 = 0x08;
const STATUS_NEEDS_RESET: u8 = 0x40;

const ISR_QUEUE: u8 = 1;
const ISR_CONFIG: u8 = 2;

const NO_VECTOR: u16 = 0xFFFF;
const MSIX_CAP: u8 = 0x40;
const MSIX_ENABLE: u16 = 0x8000;
const MSIX_FUNCTION_MASK: u16 = 0x4000;
const MSIX_ENTRY_MASKED: u32 = 1;

// The layout of the window. Each structure has its own page.
const PAGE: u32 = 0x1000;
const COMMON_CFG: u32 = 0x0000;
const ISR_CFG: u32 = 0x1000;
const DEVICE_CFG: u32 = 0x2000;
const NOTIFY_CFG: u32 = 0x3000;
const MSIX_TABLE: u32 = 0x4000;
const MSIX_PBA: u32 = 0x5000;

/// The device-specific half of a virtio device; [`VirtioPci`] provides the transport.
pub trait VirtioDevice: Send {
    /// Virtio device type (1 = network, 2 = block, ...).
    fn device_type(&self) -> u16;
    /// 24-bit PCI class code.
    fn pci_class(&self) -> u32;
    /// Device-specific feature bits.
    fn features(&self) -> u64;
    /// Tells which of the offered features the driver uses.
    fn accept_features(&mut self, _features: u64) {}
    /// Device-specific configuration space.
    fn config(&self) -> &[u8];
    /// Handles a driver write to the device-specific configuration space.
    fn write_config(&mut self, _offset: usize, _bytes: &[u8]) {}
    fn queue_count(&self) -> usize;
    /// Whether the device can handle a buffer on `queue` now. Input queues wait for input.
    fn ready(&self, _queue: usize) -> bool {
        true
    }
    /// Handles one buffer chain and returns the number of bytes written to guest memory. `head`
    /// identifies the chain. If the device needs more time it returns `None`, and reports the
    /// chain through `take_finished` later.
    fn process(
        &mut self,
        queue: usize,
        mem: &GuestMemory,
        head: u16,
        chain: &[Descriptor],
    ) -> Option<u32>;
    /// Takes the chains that were finished late: queue, head and number of bytes written.
    fn take_finished(&mut self, _mem: &GuestMemory) -> Vec<(usize, u16, u32)> {
        Vec::new()
    }
    /// A window through which the guest can access host memory.
    fn shared_memory(&self) -> Option<SharedMemory> {
        None
    }
    /// Tells the address of that window, which the firmware may change.
    fn place_shared_memory(&mut self, _address: u64) {}
    /// Whether the configuration space has changed since the last call, so that the driver has to
    /// look at it.
    fn take_config_change(&mut self) -> bool {
        false
    }
    /// Forgets everything the driver set up, including unfinished chains.
    fn reset(&mut self, _mem: &GuestMemory) {}
}

/// Describes a shared memory window. The size is a power of two of at least 4 GB.
pub struct SharedMemory {
    /// Tells the driver what the window is for.
    pub id: u8,
    pub size: u64,
}

struct Queue {
    ring: Virtqueue,
    vector: u16,
}

impl Queue {
    fn new() -> Self {
        Self { ring: Virtqueue::default(), vector: NO_VECTOR }
    }
}

/// Modern (virtio 1.x) virtio-pci function with MSI-X interrupts. There is no INTx fallback.
pub struct VirtioPci {
    config: ConfigSpace,
    /// Where the address of the window is
    window_at: usize,
    device: Box<dyn VirtioDevice>,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    config_vector: u16,
    status: u8,
    isr: u8,
    queue_sel: u16,
    queues: Vec<Queue>,
    /// MSI-X table entries: address low, address high, data, vector control.
    msix_table: Vec<[u32; 4]>,
    msix_pending: Vec<bool>,
}

impl VirtioPci {
    pub const BAR_SIZE: u32 = 0x8000;

    pub fn new(device: Box<dyn VirtioDevice>) -> Self {
        Self::new_at(device, 0)
    }

    /// Has the window at the BAR with this number, for a card that needs the first for more.
    pub fn new_at(device: Box<dyn VirtioDevice>, window_bar: u8) -> Self {
        let window_at = 0x10 + window_bar as usize * 4;
        let queue_count = device.queue_count();
        let vectors = queue_count + 1; // One per queue plus configuration changes
        let device_id = 0x1040 + device.device_type();

        let mut config = ConfigSpace::new(0x1AF4, device_id, device.pci_class());
        config.set_writable(0x04, &0x0406u16.to_le_bytes()); // Memory, bus master, INTx disable
        config.set(0x06, &0x0010u16.to_le_bytes()); // Status: has capability list
        config.set_writable(window_at, &(!(Self::BAR_SIZE - 1)).to_le_bytes());
        config.set(0x2C, &0x1AF4u16.to_le_bytes());
        config.set(0x2E, &device_id.to_le_bytes());
        config.set(0x34, &[MSIX_CAP]);
        config.set_writable(0x3C, &[0xFF]);

        config.set(MSIX_CAP as usize, &[0x11, 0x50]);
        config.set(MSIX_CAP as usize + 2, &(vectors as u16 - 1).to_le_bytes());
        config.set_writable(
            MSIX_CAP as usize + 2,
            &(MSIX_ENABLE | MSIX_FUNCTION_MASK).to_le_bytes(),
        );
        config.set(MSIX_CAP as usize + 4, &(MSIX_TABLE | window_bar as u32).to_le_bytes());
        config.set(MSIX_CAP as usize + 8, &(MSIX_PBA | window_bar as u32).to_le_bytes());

        let mut virtio_cap = |at: usize, next: u8, len: u8, kind: u8, offset: u32, size: u32| {
            config.set(at, &[0x09, next, len, kind, window_bar]);
            config.set(at + 8, &offset.to_le_bytes());
            config.set(at + 12, &size.to_le_bytes());
        };
        virtio_cap(0x50, 0x60, 16, 1, COMMON_CFG, PAGE);
        // The notify multiplier after this capability stays 0: all queues share one register.
        virtio_cap(0x60, 0x74, 20, 2, NOTIFY_CFG, PAGE);
        virtio_cap(0x74, 0x84, 16, 3, ISR_CFG, PAGE);
        let shared_memory = device.shared_memory();
        let next = if shared_memory.is_some() { 0x94 } else { 0 };
        virtio_cap(0x84, next, 16, 4, DEVICE_CFG, PAGE);

        if let Some(window) = shared_memory {
            const BAR: u8 = 2;
            assert!(window.size.is_power_of_two() && window.size >= 1 << 32);
            // A 64-bit prefetchable BAR. The size leaves only its upper half writable.
            config.set(0x18, &(pci::SHARED_MEMORY_BASE | 0b1100).to_le_bytes());
            config.set_writable(0x1C, &(!(window.size - 1) >> 32 as u32).to_le_bytes()[..4]);
            config.set(0x94, &[0x09, 0, 24, 8, BAR, window.id]);
            config.set(0x94 + 12, &(window.size as u32).to_le_bytes());
            config.set(0x94 + 20, &((window.size >> 32) as u32).to_le_bytes());
        }

        Self {
            config,
            window_at,
            device,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            config_vector: NO_VECTOR,
            status: 0,
            isr: 0,
            queue_sel: 0,
            queues: (0..queue_count).map(|_| Queue::new()).collect(),
            msix_table: vec![[0, 0, 0, MSIX_ENTRY_MASKED]; vectors],
            msix_pending: vec![false; vectors],
        }
    }

    /// Whether a driver uses the device.
    pub fn has_driver(&self) -> bool {
        self.status & STATUS_DRIVER_OK != 0
    }

    /// Resets the virtio state; MSI-X setup belongs to PCI and survives.
    fn reset(&mut self, mem: &GuestMemory) {
        self.device.reset(mem);
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.config_vector = NO_VECTOR;
        self.status = 0;
        self.isr = 0;
        self.queue_sel = 0;
        self.queues.fill_with(Queue::new);
        self.msix_pending.fill(false);
    }

    fn raise(&mut self, cause: u8, vector: u16) {
        self.isr |= cause;
        if let Some(pending) = self.msix_pending.get_mut(vector as usize) {
            *pending = true;
        }
    }

    fn msix_table_write(&mut self, reg: u32, val: u32) {
        let word = reg as usize / 4;
        if let Some(entry) = self.msix_table.get_mut(word / 4) {
            entry[word % 4] = val;
        }
    }

    fn common_read(&self, reg: u32) -> u32 {
        match reg {
            0x00 => return self.device_features_sel,
            0x04 => {
                let features = self.device.features() | VIRTIO_F_VERSION_1;
                return match self.device_features_sel {
                    0 => features as u32,
                    1 => (features >> 32) as u32,
                    _ => 0,
                };
            }
            0x08 => return self.driver_features_sel,
            0x0C => {
                return match self.driver_features_sel {
                    0 => self.driver_features as u32,
                    1 => (self.driver_features >> 32) as u32,
                    _ => 0,
                }
            }
            0x10 => return self.config_vector as u32,
            0x12 => return self.queues.len() as u32,
            0x14 => return self.status as u32,
            0x16 => return self.queue_sel as u32,
            _ => {}
        }
        // Everything else describes the selected queue; an absent queue reads as size 0.
        let Some(queue) = self.queues.get(self.queue_sel as usize) else {
            return 0;
        };
        let ring = &queue.ring;
        match reg {
            0x18 => ring.size as u32,
            0x1A => queue.vector as u32,
            0x1C => ring.ready as u32,
            0x20 => ring.desc as u32,
            0x24 => (ring.desc >> 32) as u32,
            0x28 => ring.avail as u32,
            0x2C => (ring.avail >> 32) as u32,
            0x30 => ring.used as u32,
            0x34 => (ring.used >> 32) as u32,
            _ => 0, // Includes queue_notify_off (0x1E)
        }
    }

    fn common_write(&mut self, reg: u32, val: u32, mem: &GuestMemory) {
        // A vector beyond the table reads back as NO_VECTOR, telling the driver it was refused.
        let vector = if (val as usize) < self.msix_table.len() { val as u16 } else { NO_VECTOR };
        match reg {
            0x00 => return self.device_features_sel = val,
            0x08 => return self.driver_features_sel = val,
            0x0C => {
                return match self.driver_features_sel {
                    0 => set_low(&mut self.driver_features, val),
                    1 => set_high(&mut self.driver_features, val),
                    _ => {}
                }
            }
            0x10 => return self.config_vector = vector,
            0x14 => return self.write_status(val as u8, mem),
            0x16 => return self.queue_sel = val as u16,
            _ => {}
        }
        let Some(queue) = self.queues.get_mut(self.queue_sel as usize) else {
            return;
        };
        let ring = &mut queue.ring;
        match reg {
            0x18 => ring.size = (val as u16).min(QUEUE_SIZE_MAX),
            0x1A => queue.vector = vector,
            0x1C => ring.ready = val == 1,
            0x20 => set_low(&mut ring.desc, val),
            0x24 => set_high(&mut ring.desc, val),
            0x28 => set_low(&mut ring.avail, val),
            0x2C => set_high(&mut ring.avail, val),
            0x30 => set_low(&mut ring.used, val),
            0x34 => set_high(&mut ring.used, val),
            _ => {}
        }
    }

    fn write_status(&mut self, val: u8, mem: &GuestMemory) {
        if val == 0 {
            self.reset(mem);
            return;
        }
        self.status = val;
        let shared_memory = self.config.read_u32(0x18) as u64 & !0xF;
        let shared_memory = shared_memory | (self.config.read_u32(0x1C) as u64) << 32;
        self.device.place_shared_memory(shared_memory);
        let offered = self.device.features() | VIRTIO_F_VERSION_1;
        let acceptable = (self.driver_features & !offered) == 0
            && (self.driver_features & VIRTIO_F_VERSION_1) != 0;
        if !acceptable {
            self.status &= !STATUS_FEATURES_OK;
        } else if (val & STATUS_FEATURES_OK) != 0 {
            self.device.accept_features(self.driver_features);
        }
    }

    /// Whether a write to this BAR offset announces new buffers.
    pub fn is_notification(offset: u32) -> bool {
        offset / PAGE == NOTIFY_CFG / PAGE
    }

    fn process_queue(&mut self, index: usize, mem: &GuestMemory) {
        if (self.status & STATUS_NEEDS_RESET) != 0 {
            return;
        }
        let Some(queue) = self.queues.get_mut(index).filter(|q| q.ring.ready) else {
            return;
        };
        let vector = queue.vector;
        let mut completed = false;
        let result = loop {
            if !self.device.ready(index) {
                break Ok(());
            }
            match queue.ring.pop(mem) {
                Ok(Some((head, chain))) => {
                    if let Some(written) = self.device.process(index, mem, head, &chain) {
                        queue.ring.push_used(mem, head, written);
                        completed = true;
                    }
                }
                Ok(None) => break Ok(()),
                Err(reason) => break Err(reason),
            }
        };
        if completed && queue.ring.wants_interrupt(mem) {
            self.raise(ISR_QUEUE, vector);
        }
        if let Err(reason) = result {
            eprintln!("[AetherVM] virtio device stopped: {reason}");
            self.status |= STATUS_NEEDS_RESET;
            self.raise(ISR_CONFIG, self.config_vector);
        }
    }
}

impl PciDevice for VirtioPci {
    fn config(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn window_size(&self) -> u32 {
        Self::BAR_SIZE
    }

    fn set_window(&mut self, address: u32) {
        self.config.set(self.window_at, &address.to_le_bytes());
    }

    fn window(&self) -> Option<u32> {
        ((self.config.read_u16(0x04) & 2) != 0).then(|| self.config.read_u32(self.window_at))
    }

    fn read(&mut self, offset: u32, size: u8) -> u64 {
        let reg = offset % PAGE;
        match offset - reg {
            COMMON_CFG if size == 8 => {
                self.common_read(reg) as u64 | (self.common_read(reg + 4) as u64) << 32
            }
            COMMON_CFG => self.common_read(reg) as u64,
            ISR_CFG if reg == 0 => std::mem::take(&mut self.isr) as u64,
            DEVICE_CFG => read_bytes(self.device.config(), reg, size),
            MSIX_TABLE => {
                let table: Vec<u8> = self
                    .msix_table
                    .iter()
                    .flatten()
                    .flat_map(|word| word.to_le_bytes())
                    .collect();
                read_bytes(&table, reg, size)
            }
            MSIX_PBA => {
                let bits = self
                    .msix_pending
                    .iter()
                    .enumerate()
                    .fold(0u64, |acc, (i, &p)| acc | (p as u64) << i);
                read_bytes(&bits.to_le_bytes(), reg, size)
            }
            _ => 0,
        }
    }

    fn write(&mut self, offset: u32, size: u8, val: u64, mem: &GuestMemory) {
        let reg = offset % PAGE;
        match offset - reg {
            COMMON_CFG => {
                self.common_write(reg, val as u32, mem);
                if size == 8 {
                    self.common_write(reg + 4, (val >> 32) as u32, mem);
                }
            }
            DEVICE_CFG => {
                let bytes = val.to_le_bytes();
                self.device.write_config(reg as usize, &bytes[..size.min(8) as usize]);
            }
            NOTIFY_CFG => self.process_queue(val as u16 as usize, mem),
            MSIX_TABLE => {
                self.msix_table_write(reg, val as u32);
                if size == 8 {
                    self.msix_table_write(reg + 4, (val >> 32) as u32);
                }
            }
            _ => {}
        }
    }

    fn poll(&mut self, mem: &GuestMemory) {
        for (index, head, written) in self.device.take_finished(mem) {
            if let Some(queue) = self.queues.get(index).filter(|q| q.ring.ready) {
                queue.ring.push_used(mem, head, written);
                let vector = queue.vector;
                self.raise(ISR_QUEUE, vector);
            }
        }
        if (self.status & STATUS_DRIVER_OK) != 0 {
            if self.device.take_config_change() {
                self.raise(ISR_CONFIG, self.config_vector);
            }
            for index in 0..self.queues.len() {
                self.process_queue(index, mem);
            }
        }
    }

    fn take_msi(&mut self) -> Option<Msi> {
        let control = self.config.read_u16(MSIX_CAP as usize + 2);
        if (control & (MSIX_ENABLE | MSIX_FUNCTION_MASK)) != MSIX_ENABLE {
            return None;
        }
        let vector = (0..self.msix_table.len())
            .find(|&v| self.msix_pending[v] && (self.msix_table[v][3] & MSIX_ENTRY_MASKED) == 0)?;
        self.msix_pending[vector] = false;
        let [address, _, data, _] = self.msix_table[vector];
        Some(Msi { address, data })
    }
}

fn set_low(target: &mut u64, val: u32) {
    *target = (*target & 0xFFFF_FFFF_0000_0000) | val as u64;
}

fn set_high(target: &mut u64, val: u32) {
    *target = (*target & 0x0000_0000_FFFF_FFFF) | (val as u64) << 32;
}

/// Little-endian read of `size` bytes; bytes past the end read as zero.
fn read_bytes(src: &[u8], offset: u32, size: u8) -> u64 {
    (0..size.min(8) as usize).fold(0, |acc, i| {
        acc | (src.get(offset as usize + i).copied().unwrap_or(0) as u64) << (i * 8)
    })
}
