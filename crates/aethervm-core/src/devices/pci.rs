use super::ioapic::IoApic;
use super::virtio_pci::VirtioPci;
use crate::memory::GuestMemory;
use crate::wake::Waker;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// Start of the guest-physical window BARs are placed in (above guest RAM, below the I/O APIC).
pub const MMIO_BASE: u32 = 0xD000_0000;

pub const MMIO_SIZE: u32 = 0x1000_0000;

/// The ports PCI devices can have: from the first up to, not including, the second
pub const PORTS: (u32, u32) = (0x6000, 0x1_0000);
/// Where the ports of the first device are unless the firmware moves them
const FIRST_PORT: u16 = 0xC000;
/// How many ports a device with ports has
pub const PORT_COUNT: u32 = 64;
/// The offset of the first port that never moves. See `PciDevice::fixed_ports`.
pub const FIXED_PORTS: u32 = PORT_COUNT;

/// A second window, far above guest RAM, for the one device that shares host memory.
pub const SHARED_MEMORY_BASE: u64 = 0x4_0000_0000;
pub const SHARED_MEMORY_SIZE: u64 = 0x2_0000_0000;

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;
const SLOT_COUNT: usize = 32;
const MSI_ENABLE: u16 = 1;
const COMMAND: usize = 0x04;
const COMMAND_MEMORY: u16 = 1 << 1;
const ROM_ADDRESS: usize = 0x30;
const ROM_ENABLE: u32 = 1;
const INTERRUPT_PIN: usize = 0x3D;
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
    /// The size of memory that the guest reaches directly, not through `read` and `write`.
    fn memory_size(&self) -> u32 {
        0
    }
    fn set_memory(&mut self, _address: u32) {}
    /// The guest may have changed the configuration space.
    fn config_changed(&mut self) {}
    /// Whether the device pulls its interrupt line, if its configuration space tells of one.
    fn pulls_line(&self) -> bool {
        false
    }
    /// The first of its ports, if it has any and the guest has switched them on.
    fn ports(&self) -> Option<u16> {
        None
    }
    fn set_ports(&mut self, _first: u16) {}
    /// Ports that never move, for something from the time before PCI. Reading and writing count
    /// them from `FIXED_PORTS` on.
    fn fixed_ports(&self) -> Range<u16> {
        0..0
    }
    fn read_port(&mut self, _offset: u32, _size: u8) -> u32 {
        u32::MAX
    }
    fn write_port(&mut self, _offset: u32, _size: u8, _val: u32, _mem: &GuestMemory) {}
}

/// The input of the I/O APIC that the interrupt line of a slot leads to. ACPI tells the guest.
pub fn interrupt_input(slot: usize) -> usize {
    16 + slot % 8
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
    io_apic: Arc<Mutex<IoApic>>,
}

struct Slot {
    /// The slot and function number, as in an address
    location: u32,
    window_size: u32,
    /// Copy of the device's BAR address, or `UNMAPPED`. Finding the device behind an address
    /// must not wait for devices that are busy.
    bar: AtomicU32,
    /// The same for its ports
    ports: AtomicU32,
    fixed_ports: Range<u16>,
    /// Whether it has an interrupt line, and whether it pulls it
    has_line: bool,
    line: AtomicBool,
    device: Mutex<Box<dyn PciDevice>>,
    /// A program for the firmware that comes with the device, and where the guest has put it or
    /// `UNMAPPED`
    rom: Vec<u8>,
    rom_address: AtomicU32,
    /// Wakes the thread that handles the device's buffers, if it has its own.
    doorbell: Option<Waker>,
}

const UNMAPPED: u32 = u32::MAX;

impl Slot {
    /// Runs `access`, then sends the interrupts it caused. They are sent before unlocking so
    /// that none arrives after another CPU has masked it.
    fn with_device<T>(&self, bus: &PciBus, access: impl FnOnce(&mut dyn PciDevice) -> T) -> T {
        let mut device = self.device.lock().unwrap();
        let result = access(&mut **device);
        while let Some(msi) = device.take_msi() {
            (bus.sink)(&msi);
        }
        if self.has_line {
            bus.set_line(self, device.pulls_line());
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
            io_apic: Arc::new(Mutex::new(IoApic::new(Arc::clone(&sink)))),
            sink,
        }
    }

    pub fn io_apic(&self) -> Arc<Mutex<IoApic>> {
        Arc::clone(&self.io_apic)
    }

    /// Notes whether a device pulls its interrupt line, which it may share with others.
    fn set_line(&self, slot: &Slot, pulled: bool) {
        if slot.line.load(Ordering::Relaxed) == pulled {
            return;
        }
        let input = |slot: &Slot| interrupt_input((slot.location >> 3) as usize);
        let mut io_apic = self.io_apic.lock().unwrap();
        slot.line.store(pulled, Ordering::Relaxed);
        let mut sharing = self.slots.iter().filter(|other| input(other) == input(slot));
        io_apic.set_line(input(slot), sharing.any(|other| other.line.load(Ordering::Relaxed)));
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
        if device.memory_size() > 0 {
            let memory = self.next_window.next_multiple_of(device.memory_size());
            self.next_window = memory + device.memory_size();
            device.set_memory(memory);
        }
        device.set_ports(FIRST_PORT + (self.slots.len() as u32 * PORT_COUNT) as u16);
        let has_line = device.config().read_byte(INTERRUPT_PIN) != 0;
        let fixed_ports = device.fixed_ports();
        let device: Mutex<Box<dyn PciDevice>> = Mutex::new(Box::new(device));
        let bar = AtomicU32::new(UNMAPPED);
        let (rom, rom_address) = (Vec::new(), AtomicU32::new(UNMAPPED));
        self.slots.push(Slot {
            location,
            window_size,
            bar,
            ports: AtomicU32::new(UNMAPPED),
            fixed_ports,
            has_line,
            line: AtomicBool::new(false),
            device,
            rom,
            rom_address,
            doorbell,
        });
    }

    /// Adds a program for the firmware, such as a driver, to the device attached last.
    pub fn add_rom(&mut self, mut rom: Vec<u8>) {
        const SMALLEST: usize = 0x800;
        let slot = self.slots.last_mut().expect("no device");
        rom.resize(rom.len().next_power_of_two().max(SMALLEST), 0xFF);
        let mask = !(rom.len() as u32 - 1) | ROM_ENABLE;
        let device = slot.device.get_mut().unwrap();
        device.config().set_writable(ROM_ADDRESS, &mask.to_le_bytes());
        slot.rom = rom;
    }

    pub fn detach_all(&mut self) {
        self.slots.clear();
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
        Some(slot.with_device(self, |device| {
            let result = access(device.config());
            device.config_changed();
            slot.bar.store(device.window().unwrap_or(UNMAPPED), Ordering::Release);
            slot.ports.store(device.ports().map_or(UNMAPPED, u32::from), Ordering::Release);
            if !slot.rom.is_empty() {
                let config = device.config();
                let address = config.read_u32(ROM_ADDRESS);
                let is_on = address & ROM_ENABLE != 0
                    && config.read_u16(COMMAND) & COMMAND_MEMORY != 0;
                let address = if is_on { address & !ROM_ENABLE } else { UNMAPPED };
                slot.rom_address.store(address, Ordering::Release);
            }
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

    fn slot_with_port(&self, port: u16) -> Option<(&Slot, u32)> {
        self.slots.iter().find_map(|slot| {
            if slot.fixed_ports.contains(&port) {
                return Some((slot, FIXED_PORTS + (port - slot.fixed_ports.start) as u32));
            }
            let offset = (port as u32).checked_sub(slot.ports.load(Ordering::Acquire))?;
            (offset < PORT_COUNT).then_some((slot, offset))
        })
    }

    /// Returns `None` if no device has this port.
    pub fn read_port(&self, port: u16, size: u8) -> Option<u32> {
        let (slot, offset) = self.slot_with_port(port)?;
        Some(slot.with_device(self, |device| device.read_port(offset, size)))
    }

    /// Returns whether a device has this port.
    pub fn write_port(&self, port: u16, size: u8, val: u32, mem: &GuestMemory) -> bool {
        let Some((slot, offset)) = self.slot_with_port(port) else { return false };
        slot.with_device(self, |device| device.write_port(offset, size, val, mem));
        true
    }

    /// Reads from a device's program for the firmware.
    fn read_rom(&self, gpa: u64, size: u8) -> Option<u64> {
        self.slots.iter().find_map(|slot| {
            let address = slot.rom_address.load(Ordering::Acquire);
            let offset = gpa.checked_sub(address as u64).filter(|_| address != UNMAPPED)?;
            let bytes = slot.rom.get(offset as usize..)?.get(..size as usize)?;
            Some(bytes.iter().rev().fold(0, |val, &byte| val << 8 | byte as u64))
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
        let Some((slot, offset)) = self.slot_at(gpa) else { return self.read_rom(gpa, size) };
        Some(slot.with_device(self, |device| device.read(offset, size)))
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
            slot.with_device(self, |device| device.write(offset, size, val, mem));
        }
    }

    /// Lets device number `index` deliver new input to the guest.
    pub fn poll(&self, index: usize, mem: &GuestMemory) {
        if let Some(slot) = self.slots.get(index) {
            slot.with_device(self, |device| device.poll(mem));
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
    fn a_rom_is_there_once_it_has_an_address() {
        let mut bus = bus();
        bus.add_rom([&[0x55, 0xAA, 1, 2], &[7; 0x1000][..]].concat());
        select(&bus, 3, 0x30);
        bus.io_write(0xCFC, 4, 0xFFFF_FFFE);
        assert_eq!(bus.io_read(0xCFC, 4), 0xFFFF_E000);
        bus.io_write(0xCFC, 4, 0xD800_0001);
        assert_eq!(bus.mmio_read(0xD800_0000, 4), None);
        select(&bus, 3, 0x04);
        bus.io_write(0xCFC, 2, 0x0002);
        assert_eq!(bus.mmio_read(0xD800_0000, 4), Some(0x0201_AA55));
        assert_eq!(bus.mmio_read(0xD800_1FFE, 2), Some(0xFFFF));
        assert_eq!(bus.mmio_read(0xD800_2000, 1), None);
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
