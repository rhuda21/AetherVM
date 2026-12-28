//! A SATA controller (AHCI) with a CD/DVD drive. Every system can use one, also the small programs
//! on a disc that start it.

use super::cd_drive::{CdDrive, COMMAND_SIZE};
use super::pci::{ConfigSpace, Msi, PciDevice};
use crate::memory::GuestMemory;

const MSI_CAP: usize = 0x80;
const MSI_ENABLE: u16 = 1;
const WINDOW_SIZE: u32 = 0x1000;

// Registers of the controller
const CAPABILITIES: u32 = 0x00;
const CONTROL: u32 = 0x04;
const INTERRUPT_STATUS: u32 = 0x08;
const PORTS: u32 = 0x0C;
const VERSION: u32 = 0x10;

const CONTROL_RESET: u32 = 1 << 0;
const CONTROL_INTERRUPTS: u32 = 1 << 1;
const CONTROL_AHCI: u32 = 1 << 31;

// Registers of the only port
const PORT: u32 = 0x100;
const LIST: u32 = PORT;
const LIST_HIGH: u32 = PORT + 0x04;
const RECEIVED: u32 = PORT + 0x08;
const RECEIVED_HIGH: u32 = PORT + 0x0C;
const PORT_STATUS: u32 = PORT + 0x10;
const PORT_ENABLE: u32 = PORT + 0x14;
const PORT_COMMAND: u32 = PORT + 0x18;
const TASK_FILE: u32 = PORT + 0x20;
const SIGNATURE: u32 = PORT + 0x24;
const LINK_STATUS: u32 = PORT + 0x28;
const LINK_CONTROL: u32 = PORT + 0x2C;
const LINK_ERROR: u32 = PORT + 0x30;
const ISSUE: u32 = PORT + 0x38;

const COMMAND_START: u32 = 1 << 0;
const COMMAND_RECEIVE: u32 = 1 << 4;
const COMMAND_RECEIVES: u32 = 1 << 14;
const COMMAND_RUNS: u32 = 1 << 15;
/// The bits of the command register that are simply kept
const COMMAND_KEPT: u32 = 0x0F00_0017;

const LINK_UP: u32 = 0x133; // A device, 6 Gbit/s, active
const DRIVE_SIGNATURE: u32 = 0xEB14_0101;

// What a port reports
const GOT_REGISTERS: u32 = 1 << 0;
const GOT_DATA: u32 = 1 << 1;
const FAILED: u32 = 1 << 30;

const STATUS_READY: u8 = 0x50;
const STATUS_ERROR: u8 = 0x01;
const ERROR_ABORTED: u8 = 0x04;

pub struct Ahci {
    config: ConfigSpace,
    drive: CdDrive,
    control: u32,
    interrupt_status: u32,
    port: Port,
    has_interrupt: bool,
}

#[derive(Default)]
struct Port {
    list: u64,
    received: u64,
    status: u32,
    enable: u32,
    command: u32,
    /// Error and status of the last command
    task_file: u32,
    link_control: u32,
}

/// Where a command's data goes: address and size of each part
type Parts = Vec<(u64, u32)>;

impl Ahci {
    pub fn new(drive: CdDrive) -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x2922, 0x01_0601);
        config.set_writable(0x04, &0x0406u16.to_le_bytes()); // Memory, bus master, INTx disable
        config.set(0x06, &0x0010u16.to_le_bytes()); // Status: has capability list
        config.set_writable(0x24, &(!(WINDOW_SIZE - 1)).to_le_bytes());
        config.set(0x34, &[MSI_CAP as u8]);
        config.set_writable(0x3C, &[0xFF]);
        config.set(MSI_CAP, &[0x05, 0, 0x80, 0]); // One message with a 64-bit address
        config.set_writable(MSI_CAP + 2, &[MSI_ENABLE as u8]);
        config.set_writable(MSI_CAP + 4, &[0xFC, 0xFF, 0xFF, 0xFF]);
        config.set_writable(MSI_CAP + 8, &[0xFF; 6]);
        Self {
            config,
            drive,
            control: CONTROL_AHCI,
            interrupt_status: 0,
            port: Port { task_file: STATUS_READY as u32, ..Port::default() },
            has_interrupt: false,
        }
    }

    fn read_register(&self, register: u32) -> u32 {
        let port = &self.port;
        match register {
            // 64-bit addresses, 6 Gbit/s, AHCI only, 32 commands at once, 1 port
            CAPABILITIES => 1 << 31 | 3 << 20 | 1 << 18 | 31 << 8,
            CONTROL => self.control,
            INTERRUPT_STATUS => self.interrupt_status,
            PORTS => 1,
            VERSION => 0x0001_0300,
            LIST => port.list as u32,
            LIST_HIGH => (port.list >> 32) as u32,
            RECEIVED => port.received as u32,
            RECEIVED_HIGH => (port.received >> 32) as u32,
            PORT_STATUS => port.status,
            PORT_ENABLE => port.enable,
            PORT_COMMAND => {
                let starts = port.command & COMMAND_START != 0;
                let receives = port.command & COMMAND_RECEIVE != 0;
                port.command
                    | if starts { COMMAND_RUNS } else { 0 }
                    | if receives { COMMAND_RECEIVES } else { 0 }
            }
            TASK_FILE => port.task_file,
            SIGNATURE => DRIVE_SIGNATURE,
            LINK_STATUS if port.link_control & 0xF == 0 => LINK_UP,
            LINK_CONTROL => port.link_control,
            _ => 0, // Includes the commands under way: each is finished at once
        }
    }

    fn write_register(&mut self, register: u32, val: u32, mem: &GuestMemory) {
        let low = |old: u64, val: u32| old & !0xFFFF_FFFF | val as u64;
        let high = |old: u64, val: u32| old & 0xFFFF_FFFF | (val as u64) << 32;
        let port = &mut self.port;
        match register {
            CONTROL if val & CONTROL_RESET != 0 => {
                self.control = CONTROL_AHCI;
                self.interrupt_status = 0;
                self.port = Port { task_file: STATUS_READY as u32, ..Port::default() };
            }
            CONTROL => self.control = CONTROL_AHCI | val & CONTROL_INTERRUPTS,
            INTERRUPT_STATUS => self.interrupt_status &= !val,
            LIST => port.list = low(port.list, val & !0x3FF),
            LIST_HIGH => port.list = high(port.list, val),
            RECEIVED => port.received = low(port.received, val & !0xFF),
            RECEIVED_HIGH => port.received = high(port.received, val),
            PORT_STATUS => port.status &= !val,
            PORT_ENABLE => port.enable = val,
            PORT_COMMAND => port.command = val & COMMAND_KEPT,
            LINK_CONTROL => {
                if port.link_control & 0xF != 0 && val & 0xF == 0 {
                    port.task_file = STATUS_READY as u32;
                }
                port.link_control = val;
            }
            LINK_ERROR => {}
            ISSUE if port.command & COMMAND_START != 0 => {
                for slot in (0..32).filter(|slot| val & 1 << slot != 0) {
                    self.run(slot, mem);
                }
            }
            _ => {}
        }
    }

    /// Carries out the command in a slot of the list.
    fn run(&mut self, slot: u64, mem: &GuestMemory) {
        let header = self.port.list + slot * 32;
        let Some((command, packet, parts)) = read_command(header, mem) else {
            eprintln!("[AetherVM] A command for the disc drive is not in memory.");
            return self.report(FAILED);
        };
        const IS_COMMAND: u8 = 0x80;
        if command[1] & IS_COMMAND == 0 {
            // Only used to reset the drive, which then introduces itself.
            return self.finish(mem, 1, 0);
        }
        // The error register, or the data
        let result = match command[2] {
            0xA0 => {
                self.drive.execute(&packet).map_err(|sense| sense.key << 4 | ERROR_ABORTED)
            }
            0xA1 => Ok(identity()),
            0xEF | 0x08 | 0xE0..=0xE3 => Ok(Vec::new()), // Settings, reset, sleeping
            _ => Err(ERROR_ABORTED),
        };
        match result {
            Ok(data) => {
                let count = write_parts(&parts, &data, mem);
                mem.write_u32(header as usize + 4, count);
                if !data.is_empty() {
                    self.send_data_setup(mem, count);
                }
                self.finish(mem, 0, 0);
            }
            Err(error) => {
                mem.write_u32(header as usize + 4, 0);
                self.finish(mem, error, STATUS_ERROR);
            }
        }
    }

    /// Tells that data has come.
    fn send_data_setup(&mut self, mem: &GuestMemory, count: u32) {
        let mut message = [0; 20];
        (message[0], message[1], message[2]) = (0x5F, 0x60, STATUS_READY | 0x08);
        message[15] = STATUS_READY;
        message[16..18].copy_from_slice(&(count as u16).to_le_bytes());
        self.send(mem, 0x20, &message);
        self.report(GOT_DATA);
    }

    /// Tells that a command has ended.
    fn finish(&mut self, mem: &GuestMemory, error: u8, status: u8) {
        let status = STATUS_READY | status;
        self.port.task_file = (error as u32) << 8 | status as u32;
        let mut message = [0; 20];
        (message[0], message[1], message[2], message[3]) = (0x34, 0x40, status, error);
        let [count, low, middle, high] = DRIVE_SIGNATURE.to_le_bytes();
        (message[4], message[5], message[6]) = (low, middle, high);
        message[12] = if error == 0 { 3 } else { count }; // 3: no more data
        self.send(mem, 0x40, &message);
        self.report(GOT_REGISTERS | if status & STATUS_ERROR != 0 { FAILED } else { 0 });
    }

    fn send(&self, mem: &GuestMemory, offset: u64, message: &[u8]) {
        let address = self.port.received + offset;
        let receives = self.port.command & COMMAND_RECEIVE != 0;
        if receives && mem.contains(address, message.len() as u64) {
            mem.write_bytes(address as usize, message);
        }
    }

    fn report(&mut self, events: u32) {
        self.port.status |= events;
        if events & self.port.enable != 0 {
            self.interrupt_status |= 1;
            self.has_interrupt |= self.control & CONTROL_INTERRUPTS != 0;
        }
    }
}

/// Reads a command, the one inside it for the drive, and where the data goes.
fn read_command(
    header: u64,
    mem: &GuestMemory,
) -> Option<([u8; 20], [u8; COMMAND_SIZE], Parts)> {
    const PACKET: u64 = 0x40;
    const PARTS: u64 = 0x80;
    let header = mem.contains(header, 32).then_some(header as usize)?;
    let part_count = (mem.read_u32(header) >> 16) as u64;
    let table = mem.read_u64(header + 8)?;
    if !mem.contains(table, PARTS + part_count * 16) {
        return None;
    }
    let mut command = [0; 20];
    mem.read_bytes(table as usize, &mut command);
    let mut packet = [0; COMMAND_SIZE];
    mem.read_bytes((table + PACKET) as usize, &mut packet);
    let parts = (0..part_count).map(|i| {
        let part = (table + PARTS + i * 16) as usize;
        Some((mem.read_u64(part)?, (mem.read_u32(part + 12) & 0x3F_FFFF) + 1))
    });
    Some((command, packet, parts.collect::<Option<_>>()?))
}

/// Returns how much of the data had a place.
fn write_parts(parts: &Parts, data: &[u8], mem: &GuestMemory) -> u32 {
    let mut rest = data;
    for &(address, size) in parts {
        let (part, after) = rest.split_at(rest.len().min(size as usize));
        if !mem.contains(address, part.len() as u64) {
            break;
        }
        mem.write_bytes(address as usize, part);
        rest = after;
    }
    (data.len() - rest.len()) as u32
}

/// What the drive says about itself. Texts have the letters of each pair swapped.
fn identity() -> Vec<u8> {
    let mut words = [0u16; 256];
    let mut text = |at: usize, text: &str, len: usize| {
        let padded = format!("{text:len$}");
        for (word, pair) in words[at..].iter_mut().zip(padded.as_bytes().chunks(2)) {
            *word = u16::from_be_bytes([pair[0], pair[1]]);
        }
    };
    text(10, "1", 20);
    text(23, "1.0", 8);
    text(27, "AetherVM DVD Drive", 40);
    words[0] = 0x8580; // A disc drive with removable discs, 12-byte commands
    words[49] = 0x0300; // Can write to memory itself
    words[53] = 0x0006;
    words[63] = 0x0407; // Its speeds
    words[64] = 0x0003;
    (words[65], words[66], words[67], words[68]) = (120, 120, 120, 120);
    words[76] = 0x000E;
    words[80] = 0x01F0;
    words[82] = 0x0210;
    words[83] = 0x4000;
    words[84] = 0x4000;
    words[85] = 0x0210;
    words[87] = 0x4000;
    words[88] = 0x203F;
    words[93] = 0;
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

impl PciDevice for Ahci {
    fn config(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn window_size(&self) -> u32 {
        WINDOW_SIZE
    }

    fn set_window(&mut self, address: u32) {
        self.config.set(0x24, &address.to_le_bytes());
    }

    fn window(&self) -> Option<u32> {
        ((self.config.read_u16(0x04) & 2) != 0).then(|| self.config.read_u32(0x24))
    }

    fn read(&mut self, offset: u32, size: u8) -> u64 {
        let register = offset & !3;
        let mut val = self.read_register(register) as u64;
        if size == 8 {
            val |= (self.read_register(register + 4) as u64) << 32;
        }
        val >> ((offset & 3) * 8)
    }

    fn write(&mut self, offset: u32, size: u8, val: u64, mem: &GuestMemory) {
        self.write_register(offset & !3, val as u32, mem);
        if size == 8 {
            self.write_register((offset & !3) + 4, (val >> 32) as u32, mem);
        }
    }

    fn poll(&mut self, _mem: &GuestMemory) {}

    fn take_msi(&mut self) -> Option<Msi> {
        if !std::mem::take(&mut self.has_interrupt) {
            return None;
        }
        let is_on = self.config.read_u16(MSI_CAP + 2) & MSI_ENABLE != 0;
        is_on.then(|| Msi {
            address: self.config.read_u32(MSI_CAP + 4),
            data: self.config.read_u16(MSI_CAP + 12) as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_brings_data_and_an_interrupt() {
        let image = std::env::temp_dir().join(format!("aethervm sata {}", std::process::id()));
        std::fs::write(&image, vec![7; 4096]).unwrap();
        let mut ahci = Ahci::new(CdDrive::new(Some(&image)).unwrap());
        let mem = GuestMemory::for_tests(0x10000);
        let mut set = |register, val| ahci.write(register, 4, val, &mem);
        set(LIST, 0x1000);
        set(RECEIVED, 0x2000);
        set(PORT_ENABLE, GOT_REGISTERS as u64);
        set(CONTROL, CONTROL_INTERRUPTS as u64);
        set(PORT_COMMAND, (COMMAND_START | COMMAND_RECEIVE) as u64);
        // Slot 1: read one sector from the disc into two places.
        mem.write_u32(0x1020, 2 << 16 | 1 << 5 | 5);
        mem.write_u64(0x1028, 0x3000);
        mem.write_bytes(0x3000, &[0x27, 0x80, 0xA0]);
        mem.write_bytes(0x3040, &[0x28, 0, 0, 0, 0, 1, 0, 0, 1]);
        for (part, address, size) in [(0x3080, 0x4000, 512), (0x3090, 0x5000, 1536)] {
            mem.write_u64(part, address);
            mem.write_u32(part + 12, size - 1);
        }
        set(ISSUE, 2);
        assert_eq!((mem.read_u32(0x1024), mem.read_u32(0x51FC)), (2048, 0x0707_0707));
        assert_eq!((mem.read_u32(0x4200), mem.read_u16(0x2040)), (0, 0x4034));
        assert!(ahci.has_interrupt);
        assert_eq!(ahci.read(ISSUE, 4), 0);
        assert_eq!(ahci.read(TASK_FILE, 1) as u8, STATUS_READY);
        std::fs::remove_file(image).unwrap();
    }
}
