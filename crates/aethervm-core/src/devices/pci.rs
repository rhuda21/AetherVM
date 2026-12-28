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
const MSI_ENABLE: u16 = 1;
/// Where a PC with Intel's Q35 board keeps the settings of all PCI devices in memory, and how much
/// that is.
const Q35_CONFIG_BASE: u64 = 0xE000_0000;
const Q35_CONFIG_SIZE: u64 = 0x1000_0000;
/// The slot of that board's own devices
const Q35_SLOT: usize = 31;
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

    /// Adds the ability to send one kind of interrupt as a message. `next` is where the next ability
    /// is described, or 0.
    pub fn add_msi(&mut self, at: usize, next: u8) {
        self.set(at, &[0x05, next, 0x80, 0]); // One message with a 64-bit address
        self.set_writable(at + 2, &[MSI_ENABLE as u8]);
        self.set_writable(at + 4, &[0xFC, 0xFF, 0xFF, 0xFF]);
        self.set_writable(at + 8, &[0xFF; 6]);
    }

    /// The interrupt from `add_msi`, if the guest has switched it on.
    pub fn msi(&self, at: usize) -> Option<Msi> {
        (self.read_u16(at + 2) & MSI_ENABLE != 0)
            .then(|| Msi { address: self.read_u32(at + 4), data: self.read_u16(at + 12) as u32 })
    }

    fn read_byte(&self, offset: usize) -> u8 {
        self.data[offset]
    }

    fn write_byte(&mut self, offset: usize, val: u8) {
        let mask = self.writable[offset];
        self.data[offset] = (self.data[offset] & !mask) | (val & mask);
    }
}

/// A device on the bus. It has one window in memory.
pub trait PciDevice: Send {
    fn config(&mut self) -> &mut ConfigSpace;
    fn window_size(&self) -> u32;
    fn set_window(&mut self, address: u32);
    /// The address of the window, if the guest has switched it on.
    fn window(&self) -> Option<u32>;
    fn read(&mut self, offset: u32, size: u8) -> u64;
    fn write(&mut self, offset: u32, size: u8, val: u64, mem: &GuestMemory);
    /// Handles waiting buffers and delivers any new input to the driver.
    fn poll(&mut self, mem: &GuestMemory);
    fn take_msi(&mut self) -> Option<Msi>;
}

/// PCI bus 0, reached through configuration mechanism #1 (ports 0xCF8/0xCFC).
///
/// Each device has its own lock, so CPUs using different devices do not wait for each other.
pub struct PciBus {
    address: AtomicU32,
    host_bridge: Mutex<ConfigSpace>,
    /// The part of a Q35 board that connects old devices, if this is one
    isa_bridge: Option<Mutex<ConfigSpace>>,
    slots: Vec<Slot>,
    /// Where the next device's window can be
    next_window: u32,
    sink: MsiSink,
}

struct Slot {
    /// The slot and function number, as in an address
    location: u32,
    window_size: u32,
    /// Copy of the device's BAR address, or `UNMAPPED`. Finding the device behind an address
    /// must not wait for devices that are busy.
    bar: AtomicU32,
    device: Mutex<Box<dyn PciDevice>>,
    /// Wakes the thread that handles the device's buffers, if it has its own.
    doorbell: Option<Waker>,
}

const UNMAPPED: u32 = u32::MAX;

impl Slot {
    /// Runs `access`, then sends the interrupts it caused. They are sent before unlocking so
    /// that none arrives after another CPU has masked it.
    fn with_device<T>(&self, sink: &MsiSink, access: impl FnOnce(&mut dyn PciDevice) -> T) -> T {
        let mut device = self.device.lock().unwrap();
        let result = access(&mut **device);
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
            isa_bridge: None,
            slots: Vec::new(),
            next_window: MMIO_BASE,
            sink,
        }
    }

    /// Makes this the bus of a Q35 board, the kind of PC that the firmware knows.
    pub fn become_q35(&mut self) {
        let mut host_bridge = ConfigSpace::new(0x8086, 0x29C0, 0x06_0000);
        // Memory window for these settings, and the write protection of the old BIOS area. They are
        // kept, but change nothing here.
        host_bridge.set_writable(0x60, &[0xFF; 8]);
        host_bridge.set_writable(0x90, &[0xFF; 7]);
        let mut isa_bridge = ConfigSpace::new(0x8086, 0x2918, 0x06_0100);
        isa_bridge.set(0x0E, &[0x80]); // The slot has several functions
        isa_bridge.set_writable(0x04, &[0x07]);
        isa_bridge.set(0x40, &[1]); // Port of the power management: see acpi.rs
        isa_bridge.set_writable(0x40, &[0x80, 0xFF, 0, 0, 0xFF]);
        for (start, len) in [(0x60, 4), (0x68, 4), (0x80, 16), (0xF0, 4)] {
            isa_bridge.set_writable(start, &[0xFF; 16][..len]);
        }
        self.host_bridge = Mutex::new(host_bridge);
        self.isa_bridge = Some(Mutex::new(isa_bridge));
    }

    /// Plugs `device` into the next free slot, whose number it returns, and assigns its BAR.
    /// If there is a `doorbell`, new virtio buffers only ring it, and `poll` handles them.
    pub fn attach(
        &mut self,
        device: impl PciDevice + 'static,
        doorbell: Option<Waker>,
    ) -> usize {
        let slot = FIRST_DEVICE_SLOT + self.slots.len();
        let end = if self.isa_bridge.is_some() { Q35_SLOT } else { SLOT_COUNT };
        assert!(slot < end, "PCI bus is full");
        self.attach_at((slot << 3) as u32, device, doorbell);
        slot
    }

    /// Adds a device that belongs to the Q35 board, as `function` of its slot.
    pub fn attach_to_board(&mut self, function: u32, device: impl PciDevice + 'static) {
        assert!(self.isa_bridge.is_some());
        self.attach_at((Q35_SLOT << 3) as u32 | function, device, None);
    }

    fn attach_at(
        &mut self,
        location: u32,
        mut device: impl PciDevice + 'static,
        doorbell: Option<Waker>,
    ) {
        let window_size = device.window_size();
        let window = self.next_window.next_multiple_of(window_size);
        self.next_window = window + window_size;
        device.set_window(window);
        let device: Mutex<Box<dyn PciDevice>> = Mutex::new(Box::new(device));
        let bar = AtomicU32::new(UNMAPPED);
        self.slots.push(Slot { location, window_size, bar, device, doorbell });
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
        if (addr & 0x8000_0000) == 0 {
            return None;
        }
        self.with_config((addr >> 8) & 0xFFFF, |config| access(config, (addr & 0xFC) as usize))
    }

    /// Runs `access` on the configuration space of the device at `location`: its bus, slot and
    /// function number.
    fn with_config<T>(
        &self,
        location: u32,
        access: impl FnOnce(&mut ConfigSpace) -> T,
    ) -> Option<T> {
        if location == 0 {
            return Some(access(&mut self.host_bridge.lock().unwrap()));
        }
        if let (Some(bridge), true) = (&self.isa_bridge, location == (Q35_SLOT << 3) as u32) {
            return Some(access(&mut bridge.lock().unwrap()));
        }
        let slot = self.slots.iter().find(|slot| slot.location == location)?;
        Some(slot.with_device(&self.sink, |device| {
            let result = access(device.config());
            slot.bar.store(device.window().unwrap_or(UNMAPPED), Ordering::Release);
            result
        }))
    }

    /// Splits an address in the memory window of all settings into the device and the offset.
    fn q35_config(&self, gpa: u64) -> Option<(u32, usize)> {
        let offset = gpa.checked_sub(Q35_CONFIG_BASE).filter(|&offset| offset < Q35_CONFIG_SIZE)?;
        self.isa_bridge.is_some().then_some(((offset >> 12) as u32, offset as usize & 0xFFF))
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
            (offset < slot.window_size as u64).then_some((slot, offset as u32))
        })
    }

    /// Returns `None` if no device decodes `gpa`.
    pub fn mmio_read(&self, gpa: u64, size: u8) -> Option<u64> {
        if let Some((location, offset)) = self.q35_config(gpa) {
            return self.with_config(location, |config| {
                let bytes = (offset..offset + size as usize).rev();
                // Beyond the first 256 bytes nothing is there.
                bytes.fold(0, |val, i| val << 8 | config.data.get(i).copied().unwrap_or(0) as u64)
            });
        }
        let (slot, offset) = self.slot_at(gpa)?;
        Some(slot.with_device(&self.sink, |device| device.read(offset, size)))
    }

    /// Writes to an address no device decodes are dropped.
    pub fn mmio_write(&self, gpa: u64, size: u8, val: u64, mem: &GuestMemory) {
        if let Some((location, offset)) = self.q35_config(gpa) {
            self.with_config(location, |config| {
                for (i, byte) in val.to_le_bytes().iter().take(size as usize).enumerate() {
                    if offset + i < config.data.len() {
                        config.write_byte(offset + i, *byte);
                    }
                }
            });
        } else if let Some((slot, offset)) = self.slot_at(gpa) {
            match &slot.doorbell {
                Some(doorbell) if VirtioPci::is_notification(offset) => return doorbell.wake(),
                _ => {}
            }
            slot.with_device(&self.sink, |device| device.write(offset, size, val, mem));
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

    #[test]
    fn q35_settings_are_in_memory_too() {
        let mut bus = PciBus::new(Arc::new(|_: &Msi| {}));
        bus.become_q35();
        bus.attach(VirtioPci::new(Box::new(Dummy)), None);
        let read = |slot: u64, offset, size| bus.mmio_read(0xE000_0000 | slot << 15 | offset, size);
        assert_eq!(read(0, 0, 4), Some(0x29C0_8086));
        assert_eq!((read(31, 2, 2), read(31, 0x40, 4)), (Some(0x2918), Some(1)));
        assert_eq!((read(3, 0, 4), read(3, 0x100, 4), read(4, 0, 4)), (Some(0x1042_1AF4), Some(0), None));
        let mem = GuestMemory::for_tests(0x1000);
        bus.mmio_write(0xE000_0000 | 3 << 15 | 4, 2, 6, &mem);
        assert_eq!(bus.mmio_read(MMIO_BASE as u64 + 0x2000, 4), Some(0x0403_0201));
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
