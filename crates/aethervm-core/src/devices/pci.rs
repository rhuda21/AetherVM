use super::virtio_pci::VirtioPci;
use crate::memory::GuestMemory;
use crate::wake::Waker;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// Start of the guest-physical window BARs are placed in (above guest RAM, below the I/O APIC).
pub const MMIO_BASE: u32 = 0xD000_0000;

pub const MMIO_SIZE: u32 = 0x1000_0000;

/// A second window, far above guest RAM, for the one device that shares host memory.
pub const SHARED_MEMORY_BASE: u64 = 0x4_0000_0000;
pub const SHARED_MEMORY_SIZE: u64 = 0x2_0000_0000;

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;
const SLOT_COUNT: usize = 32;
/// Android's ranchu fstab expects its first disk at 00:03.0 and metadata at 00:06.0.
const FIRST_DEVICE_SLOT: usize = 3;

/// A message-signalled interrupt: the write a device would make to the local APIC.
pub struct Msi {
    pub address: u32,
    pub data: u32,
}

/// Sends an interrupt to the guest's CPUs.
pub type MsiSink = Arc<dyn Fn(&Msi) + Send + Sync>;

/// The first 256 bytes of a function's configuration space, with a per-bit write mask.
pub struct ConfigSpace {
    data: [u8; 256],
    writable: [u8; 256],
}

impl ConfigSpace {
    pub fn new(vendor: u16, device: u16, class: u32) -> Self {
        let mut cfg = Self { data: [0; 256], writable: [0; 256] };
        cfg.set(0x00, &vendor.to_le_bytes());
        cfg.set(0x02, &device.to_le_bytes());
        cfg.set(0x08, &((class << 8) | 1).to_le_bytes()); // Class code + revision 1
        cfg
    }

    pub fn set(&mut self, offset: usize, bytes: &[u8]) {
        self.data[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    pub fn set_writable(&mut self, offset: usize, mask: &[u8]) {
        self.writable[offset..offset + mask.len()].copy_from_slice(mask);
    }

    pub fn read_u16(&self, offset: usize) -> u16 {
        u16::from_le_bytes(self.data[offset..offset + 2].try_into().unwrap())
    }

    pub fn read_u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.data[offset..offset + 4].try_into().unwrap())
    }

    fn read_byte(&self, offset: usize) -> u8 {
        self.data[offset]
    }

    fn write_byte(&mut self, offset: usize, val: u8) {
        let mask = self.writable[offset];
        self.data[offset] = (self.data[offset] & !mask) | (val & mask);
    }
}

/// PCI bus 0, reached through configuration mechanism #1 (ports 0xCF8/0xCFC).
///
/// Each device has its own lock, so CPUs using different devices do not wait for each other.
pub struct PciBus {
    address: AtomicU32,
    host_bridge: Mutex<ConfigSpace>,
    slots: Vec<Slot>,
    sink: MsiSink,
}

struct Slot {
    /// Copy of the device's BAR address, or `UNMAPPED`. Finding the device behind an address
    /// must not wait for devices that are busy.
    bar: AtomicU32,
    device: Mutex<VirtioPci>,
    /// Wakes the thread that handles the device's buffers, if it has its own.
    doorbell: Option<Waker>,
}

const UNMAPPED: u32 = u32::MAX;

impl Slot {
    /// Runs `access`, then sends the interrupts it caused. They are sent before unlocking so
    /// that none arrives after another CPU has masked it.
    fn with_device<T>(&self, sink: &MsiSink, access: impl FnOnce(&mut VirtioPci) -> T) -> T {
        let mut device = self.device.lock().unwrap();
        let result = access(&mut device);
        while let Some(msi) = device.take_msi() {
            sink(&msi);
        }
        result
    }
}

impl PciBus {
    pub fn new(sink: MsiSink) -> Self {
        Self {
            address: AtomicU32::new(0),
            host_bridge: Mutex::new(ConfigSpace::new(0x1B36, 0x0008, 0x06_0000)),
            slots: Vec::new(),
            sink,
        }
    }

    /// Plugs `device` into the next free slot and assigns its BAR.
    /// If there is a `doorbell`, new buffers only ring it, and `poll` handles them.
    pub fn attach(&mut self, mut device: VirtioPci, doorbell: Option<Waker>) {
        let index = self.slots.len();
        assert!(FIRST_DEVICE_SLOT + index < SLOT_COUNT, "PCI bus is full");
        device.set_bar(MMIO_BASE + index as u32 * VirtioPci::BAR_SIZE);
        let (bar, device) = (AtomicU32::new(UNMAPPED), Mutex::new(device));
        self.slots.push(Slot { bar, device, doorbell });
    }

    pub fn device_count(&self) -> usize {
        self.slots.len()
    }

    pub fn claims_port(port: u16) -> bool {
        (CONFIG_ADDRESS..CONFIG_DATA + 4).contains(&port)
    }

    /// Runs `access` on the configuration space and byte offset the address register selects.
    fn with_selected<T>(&self, access: impl FnOnce(&mut ConfigSpace, usize) -> T) -> Option<T> {
        let addr = self.address.load(Ordering::Relaxed);
        let (bus, slot, function) = ((addr >> 16) & 0xFF, (addr >> 11) & 0x1F, (addr >> 8) & 7);
        if (addr & 0x8000_0000) == 0 || bus != 0 || function != 0 {
            return None;
        }
        let offset = (addr & 0xFC) as usize;
        if slot == 0 {
            return Some(access(&mut self.host_bridge.lock().unwrap(), offset));
        }
        let slot = self.slots.get((slot as usize).checked_sub(FIRST_DEVICE_SLOT)?)?;
        Some(slot.with_device(&self.sink, |device| {
            let result = access(&mut device.config, offset);
            slot.bar.store(device.mapped_bar().unwrap_or(UNMAPPED), Ordering::Release);
            result
        }))
    }

    pub fn io_read(&self, port: u16, size: u8) -> u32 {
        let mut bytes = [0xFFu8; 4];
        let count = size.min(4) as usize;
        if port < CONFIG_DATA {
            let address = self.address.load(Ordering::Relaxed).to_le_bytes();
            let first = (port - CONFIG_ADDRESS) as usize;
            for (byte, val) in bytes[..count].iter_mut().zip(&address[first..]) {
                *byte = *val;
            }
        } else {
            let first = (port - CONFIG_DATA) as usize;
            self.with_selected(|config, offset| {
                for i in first..(first + count).min(4) {
                    bytes[i - first] = config.read_byte(offset + i);
                }
            });
        }
        u32::from_le_bytes(bytes)
    }

    pub fn io_write(&self, port: u16, size: u8, val: u32) {
        if port < CONFIG_DATA {
            // Only a full dword write reaches the address register.
            if port == CONFIG_ADDRESS && size == 4 {
                self.address.store(val, Ordering::Relaxed);
            }
            return;
        }
        let first = (port - CONFIG_DATA) as usize;
        self.with_selected(|config, offset| {
            for (i, byte) in val.to_le_bytes().iter().take(size as usize).enumerate() {
                if first + i < 4 {
                    config.write_byte(offset + first + i, *byte);
                }
            }
        });
    }

    fn slot_at(&self, gpa: u64) -> Option<(&Slot, u32)> {
        self.slots.iter().find_map(|slot| {
            let bar = slot.bar.load(Ordering::Acquire);
            let offset = gpa.checked_sub(bar as u64).filter(|_| bar != UNMAPPED)?;
            (offset < VirtioPci::BAR_SIZE as u64).then_some((slot, offset as u32))
        })
    }

    /// Returns `None` if no device decodes `gpa`.
    pub fn mmio_read(&self, gpa: u64, size: u8) -> Option<u64> {
        let (slot, offset) = self.slot_at(gpa)?;
        Some(slot.with_device(&self.sink, |device| device.bar_read(offset, size)))
    }

    /// Writes to an address no device decodes are dropped.
    pub fn mmio_write(&self, gpa: u64, size: u8, val: u64, mem: &GuestMemory) {
        if let Some((slot, offset)) = self.slot_at(gpa) {
            match &slot.doorbell {
                Some(doorbell) if VirtioPci::is_notification(offset) => return doorbell.wake(),
                _ => {}
            }
            slot.with_device(&self.sink, |device| device.bar_write(offset, size, val, mem));
        }
    }

    /// Lets device number `index` deliver new input to the guest.
    pub fn poll(&self, index: usize, mem: &GuestMemory) {
        if let Some(slot) = self.slots.get(index) {
            slot.with_device(&self.sink, |device| device.poll(mem));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio_pci::VirtioDevice;
    use crate::devices::virtqueue::Descriptor;

    struct Dummy;
    impl VirtioDevice for Dummy {
        fn device_type(&self) -> u16 {
            2
        }
        fn pci_class(&self) -> u32 {
            0x01_0000
        }
        fn features(&self) -> u64 {
            0
        }
        fn config(&self) -> &[u8] {
            &[1, 2, 3, 4]
        }
        fn queue_count(&self) -> usize {
            1
        }
        fn process(
            &mut self,
            _: usize,
            _: &GuestMemory,
            _: u16,
            _: &[Descriptor],
        ) -> Option<u32> {
            Some(0)
        }
    }

    fn bus() -> PciBus {
        let mut bus = PciBus::new(Arc::new(|_: &Msi| {}));
        bus.attach(VirtioPci::new(Box::new(Dummy)), None);
        bus
    }

    fn select(bus: &PciBus, slot: u32, reg: u32) {
        bus.io_write(0xCF8, 4, 0x8000_0000 | (slot << 11) | reg);
    }

    #[test]
    fn enumerates_devices_and_reports_empty_slots() {
        let bus = bus();
        select(&bus, 3, 0);
        assert_eq!(bus.io_read(0xCFC, 4), 0x1042_1AF4);
        assert_eq!(bus.io_read(0xCFE, 2) & 0xFFFF, 0x1042);
        select(&bus, 4, 0);
        assert_eq!(bus.io_read(0xCFC, 4), 0xFFFF_FFFF);
    }

    #[test]
    fn bar_sizing_relocation_and_enable() {
        let bus = bus();
        assert_eq!(bus.mmio_read(MMIO_BASE as u64 + 0x2000, 4), None);
        select(&bus, 3, 0x04);
        bus.io_write(0xCFC, 2, 0x0006);
        assert_eq!(bus.mmio_read(MMIO_BASE as u64 + 0x2000, 4), Some(0x0403_0201));

        select(&bus, 3, 0x10);
        bus.io_write(0xCFC, 4, 0xFFFF_FFFF);
        assert_eq!(bus.io_read(0xCFC, 4), !(VirtioPci::BAR_SIZE - 1));
        bus.io_write(0xCFC, 4, 0xE000_0000);
        assert_eq!(bus.mmio_read(0xE000_2002, 2), Some(0x0403));
    }

    #[test]
    fn capability_list_terminates() {
        let bus = bus();
        select(&bus, 3, 0x34);
        let mut ptr = bus.io_read(0xCFC, 1) & 0xFF;
        let mut ids = Vec::new();
        while ptr != 0 {
            select(&bus, 3, ptr);
            let cap = bus.io_read(0xCFC, 4);
            ids.push(cap & 0xFF);
            ptr = (cap >> 8) & 0xFF;
            assert!(ids.len() < 10);
        }
        assert_eq!(ids, [0x11, 9, 9, 9, 9]);
    }
}
