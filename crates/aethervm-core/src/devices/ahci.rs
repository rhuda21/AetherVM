//! A SATA controller (AHCI) with a CD/DVD drive, a hard disk or both. Every system can use one, also
//! the small programs on a disc that start it.

use super::cd_drive::{CdDrive, COMMAND_SIZE};
use super::hard_disk::{write_text, Answer, HardDisk, Parts, Start, ERROR_ABORTED};
use super::pci::{ConfigSpace, Msi, PciDevice};
use crate::memory::GuestMemory;

const MSI_CAP: usize = 0x80;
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

/// Where the ports' registers start, and how many bytes each has
const PORT: u32 = 0x100;
const PORT_SIZE: u32 = 0x80;

// Registers of a port
const LIST: u32 = 0x00;
const LIST_HIGH: u32 = 0x04;
const RECEIVED: u32 = 0x08;
const RECEIVED_HIGH: u32 = 0x0C;
const PORT_STATUS: u32 = 0x10;
const PORT_ENABLE: u32 = 0x14;
const PORT_COMMAND: u32 = 0x18;
const TASK_FILE: u32 = 0x20;
const SIGNATURE: u32 = 0x24;
const LINK_STATUS: u32 = 0x28;
const LINK_CONTROL: u32 = 0x2C;
const ISSUE: u32 = 0x38;

const COMMAND_START: u32 = 1 << 0;
const COMMAND_RECEIVE: u32 = 1 << 4;
const COMMAND_RECEIVES: u32 = 1 << 14;
const COMMAND_RUNS: u32 = 1 << 15;
/// The bits of the command register that are simply kept
const COMMAND_KEPT: u32 = 0x0F00_0017;

const LINK_UP: u32 = 0x133; // A device, 6 Gbit/s, active
const DRIVE_SIGNATURE: u32 = 0xEB14_0101;
const DISK_SIGNATURE: u32 = 0x0000_0101;

// What a port reports
const GOT_REGISTERS: u32 = 1 << 0;
const GOT_DATA: u32 = 1 << 1;
const FAILED: u32 = 1 << 30;

const STATUS_READY: u8 = 0x50;
const STATUS_ERROR: u8 = 0x01;
const STATUS_BUSY: u8 = 0x80;

pub struct Ahci {
    config: ConfigSpace,
    control: u32,
    interrupt_status: u32,
    ports: Vec<Port>,
    has_interrupt: bool,
}

/// What is connected to a port.
pub enum Unit {
    Drive(CdDrive),
    Disk(HardDisk),
}

impl Unit {
    fn signature(&self) -> u32 {
        match self {
            Self::Drive(_) => DRIVE_SIGNATURE,
            Self::Disk(_) => DISK_SIGNATURE,
        }
    }

    /// Begins a command. Fails with the value for the error register.
    fn start(
        &mut self,
        command: &[u8; 20],
        packet: &[u8; COMMAND_SIZE],
        parts: &Parts,
        mem: &GuestMemory,
    ) -> Result<Start, u8> {
        let drive = match self {
            Self::Disk(disk) => return disk.start(command, parts, mem),
            Self::Drive(drive) => drive,
        };
        let answer = match command[2] {
            0xA0 => {
                let result = drive.execute(packet).map(Answer::Data);
                result.map_err(|sense| sense.key << 4 | ERROR_ABORTED)
            }
            0xA1 => Ok(Answer::Data(identity())),
            0xEF | 0x08 | 0xE0..=0xE3 => Ok(Answer::Done(0)), // Settings, reset, sleeping
            _ => Err(ERROR_ABORTED),
        };
        answer.map(Start::Done)
    }
}

struct Port {
    unit: Unit,
    registers: Registers,
}

struct Registers {
    list: u64,
    received: u64,
    status: u32,
    enable: u32,
    command: u32,
    /// Error and status of the last command
    task_file: u32,
    link_control: u32,
    /// The commands that wait, one bit for each slot of the list
    issued: u32,
    /// The slot of the last command
    slot: u32,
    /// After a failure the port waits until the system has stopped and started it.
    has_failed: bool,
    /// The disk is at the command in `slot`.
    is_working: bool,
}

impl Default for Registers {
    fn default() -> Self {
        Self {
            list: 0,
            received: 0,
            status: 0,
            enable: 0,
            command: 0,
            task_file: STATUS_READY as u32,
            link_control: 0,
            issued: 0,
            slot: 0,
            has_failed: false,
            is_working: false,
        }
    }
}

impl Ahci {
    /// Makes a controller with a port for each unit.
    pub fn new(units: Vec<Unit>) -> Self {
        assert!((1..=32).contains(&units.len()));
        let mut config = ConfigSpace::new(0x8086, 0x2922, 0x01_0601);
        config.set_writable(0x04, &0x0406u16.to_le_bytes()); // Memory, bus master, INTx disable
        config.set(0x06, &0x0010u16.to_le_bytes()); // Status: has capability list
        config.set_writable(0x24, &(!(WINDOW_SIZE - 1)).to_le_bytes());
        config.set(0x34, &[MSI_CAP as u8]);
        config.set_writable(0x3C, &[0xFF]);
        config.set(0x3D, &[1]); // Interrupt line A, for systems like Windows Vista that do not use MSI
        config.add_msi(MSI_CAP, 0);
        let ports = units.into_iter().map(|unit| Port { unit, registers: Registers::default() });
        Self {
            config,
            control: CONTROL_AHCI,
            interrupt_status: 0,
            ports: ports.collect(),
            has_interrupt: false,
        }
    }

    fn read_register(&self, register: u32) -> u32 {
        let last_port = self.ports.len() as u32 - 1;
        match register {
            // 64-bit addresses, 6 Gbit/s, AHCI only, 32 commands at once
            CAPABILITIES => 1 << 31 | 3 << 20 | 1 << 18 | 31 << 8 | last_port,
            CONTROL => self.control,
            INTERRUPT_STATUS => self.interrupt_status,
            PORTS => (2 << last_port) - 1,
            VERSION => 0x0001_0300,
            PORT.. => {
                let port = self.ports.get(((register - PORT) / PORT_SIZE) as usize);
                port.map_or(0, |port| port.read(register % PORT_SIZE))
            }
            _ => 0,
        }
    }

    fn write_register(&mut self, register: u32, val: u32, mem: &GuestMemory) {
        match register {
            CONTROL if val & CONTROL_RESET != 0 => {
                self.control = CONTROL_AHCI;
                self.interrupt_status = 0;
                self.ports.iter_mut().for_each(Port::reset);
            }
            CONTROL => self.control = CONTROL_AHCI | val & CONTROL_INTERRUPTS,
            INTERRUPT_STATUS => {
                self.interrupt_status &= !val;
                // A command may have ended after the system looked at the port.
                for index in 0..self.ports.len() {
                    if self.ports[index].has_news() {
                        self.interrupt(index as u32);
                    }
                }
            }
            PORT.. => {
                let index = (register - PORT) / PORT_SIZE;
                let Some(port) = self.ports.get_mut(index as usize) else { return };
                if port.write(register % PORT_SIZE, val, mem) {
                    self.interrupt(index);
                }
                self.poll_port(index, mem);
            }
            _ => {}
        }
    }

    /// Whether interrupts reach the system.
    fn is_heard(&self) -> bool {
        const LINE_OFF: u16 = 1 << 10;
        let has_line = self.config.read_u16(0x04) & LINE_OFF == 0;
        self.control & CONTROL_INTERRUPTS != 0 && (has_line || self.config.msi(MSI_CAP).is_some())
    }

    /// Ends the port's command if the disk is done with it. Windows Vista first looks which commands
    /// have ended and then clears the news, and would miss one that ends in between. So each waits
    /// until the system has cleared the news before it.
    fn poll_port(&mut self, index: u32, mem: &GuestMemory) {
        let must_wait = self.is_heard() && self.ports[index as usize].has_news();
        if !must_wait && self.ports[index as usize].poll(mem) {
            self.interrupt(index);
        }
    }

    fn interrupt(&mut self, port: u32) {
        self.interrupt_status |= 1 << port;
        self.has_interrupt |= self.control & CONTROL_INTERRUPTS != 0;
    }
}

impl Port {
    fn read(&self, register: u32) -> u32 {
        let port = &self.registers;
        match register {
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
                    | port.slot << 8
                    | if starts { COMMAND_RUNS } else { 0 }
                    | if receives { COMMAND_RECEIVES } else { 0 }
            }
            TASK_FILE => port.task_file,
            SIGNATURE => self.unit.signature(),
            LINK_STATUS if port.link_control & 0xF == 0 => LINK_UP,
            LINK_CONTROL => port.link_control,
            ISSUE => port.issued,
            _ => 0,
        }
    }

    fn has_news(&self) -> bool {
        self.registers.status & self.registers.enable != 0
    }

    /// Returns whether there is something the system wants to be interrupted for.
    fn write(&mut self, register: u32, val: u32, mem: &GuestMemory) -> bool {
        let low = |old: u64, val: u32| old & !0xFFFF_FFFF | val as u64;
        let high = |old: u64, val: u32| old & 0xFFFF_FFFF | (val as u64) << 32;
        let port = &mut self.registers;
        match register {
            LIST => port.list = low(port.list, val & !0x3FF),
            LIST_HIGH => port.list = high(port.list, val),
            RECEIVED => port.received = low(port.received, val & !0xFF),
            RECEIVED_HIGH => port.received = high(port.received, val),
            PORT_STATUS => port.status &= !val,
            PORT_ENABLE => {
                port.enable = val;
                return self.has_news();
            }
            PORT_COMMAND => {
                port.command = val & COMMAND_KEPT;
                if val & COMMAND_START == 0 {
                    (port.issued, port.slot, port.has_failed) = (0, 0, false);
                    self.abandon();
                }
            }
            LINK_CONTROL => {
                if port.link_control & 0xF != 0 && val & 0xF == 0 {
                    port.task_file = STATUS_READY as u32;
                }
                port.link_control = val;
            }
            ISSUE if port.command & COMMAND_START != 0 => {
                port.issued |= val;
                let events = self.go_on(mem);
                return events & self.registers.enable != 0;
            }
            _ => {}
        }
        false
    }

    fn reset(&mut self) {
        self.abandon();
        self.registers = Registers::default();
    }

    /// Forgets the command that the disk is at.
    fn abandon(&mut self) {
        if let (true, Unit::Disk(disk)) = (self.registers.is_working, &mut self.unit) {
            disk.abandon();
            self.registers.is_working = false;
            self.registers.task_file = STATUS_READY as u32;
        }
    }

    /// Carries out the commands that wait, until the disk needs time for one. Returns what there is
    /// to report.
    fn go_on(&mut self, mem: &GuestMemory) -> u32 {
        let mut all = 0;
        while self.registers.issued != 0 && !self.registers.has_failed && !self.registers.is_working {
            self.registers.slot = self.registers.issued.trailing_zeros();
            match self.run(self.registers.slot, mem) {
                Some(events) => all |= self.end(events),
                None => {
                    self.registers.is_working = true;
                    self.registers.task_file = (STATUS_READY | STATUS_BUSY) as u32;
                }
            }
        }
        all
    }

    /// Notes that the command in `slot` has ended.
    fn end(&mut self, events: u32) -> u32 {
        if events & FAILED != 0 {
            self.registers.has_failed = true;
        } else {
            self.registers.issued &= !(1 << self.registers.slot);
        }
        self.registers.status |= events;
        events
    }

    /// Ends the disk's command if it is done, and goes on. Returns whether there is something the
    /// system wants to be interrupted for.
    fn poll(&mut self, mem: &GuestMemory) -> bool {
        let Unit::Disk(disk) = &mut self.unit else { return false };
        let Some(result) = disk.finish(mem) else { return false };
        self.registers.is_working = false;
        let header = self.registers.list + self.registers.slot as u64 * 32;
        let events = self.report(result, header, &Vec::new(), mem);
        let events = self.end(events) | self.go_on(mem);
        events & self.registers.enable != 0
    }

    /// Carries out the command in a slot of the list, and returns what there is to report, or
    /// nothing if the disk is still at it.
    fn run(&mut self, slot: u32, mem: &GuestMemory) -> Option<u32> {
        let header = self.registers.list + slot as u64 * 32;
        let Some((command, packet, parts)) = read_command(header, mem) else {
            eprintln!("[AetherVM] A command for a SATA drive is not in memory.");
            return Some(FAILED);
        };
        const IS_COMMAND: u8 = 0x80;
        if command[1] & IS_COMMAND == 0 {
            // Only used to reset the drive, which then introduces itself.
            return Some(self.finish(mem, 1, 0, None));
        }
        let result = match self.unit.start(&command, &packet, &parts, mem) {
            Ok(Start::Running) => return None,
            Ok(Start::Done(answer)) => Ok(answer),
            Err(error) => Err(error),
        };
        Some(self.report(result, header, &parts, mem))
    }

    /// Tells the system how a command went, whose header is there.
    fn report(
        &mut self,
        result: Result<Answer, u8>,
        header: u64,
        parts: &Parts,
        mem: &GuestMemory,
    ) -> u32 {
        // The system may have moved the list since the command began.
        let moved = |count: u32| {
            if mem.contains(header, 32) {
                mem.write_u32(header as usize + 4, count);
            }
        };
        match result {
            Ok(Answer::Data(data)) => {
                let count = write_parts(parts, &data, mem);
                moved(count);
                let events = if data.is_empty() { 0 } else { self.send_data_setup(mem, count) };
                events | self.finish(mem, 0, 0, Some(0))
            }
            Ok(Answer::Moved(count)) => {
                moved(count);
                self.finish(mem, 0, 0, Some(0))
            }
            Ok(Answer::Done(sectors)) => {
                moved(0);
                self.finish(mem, 0, 0, Some(sectors))
            }
            Err(error) => {
                moved(0);
                self.finish(mem, error, STATUS_ERROR, Some(0))
            }
        }
    }

    /// Tells that data has come.
    fn send_data_setup(&self, mem: &GuestMemory, count: u32) -> u32 {
        let mut message = [0; 20];
        (message[0], message[1], message[2]) = (0x5F, 0x60, STATUS_READY | 0x08);
        message[15] = STATUS_READY;
        message[16..18].copy_from_slice(&(count as u16).to_le_bytes());
        self.send(mem, 0x20, &message);
        GOT_DATA
    }

    /// Tells that a command has ended, with a value for the number of sectors, or that the drive
    /// was reset.
    fn finish(&mut self, mem: &GuestMemory, error: u8, status: u8, sectors: Option<u8>) -> u32 {
        let status = STATUS_READY | status;
        self.registers.task_file = (error as u32) << 8 | status as u32;
        let mut message = [0; 20];
        (message[0], message[1], message[2], message[3]) = (0x34, 0x40, status, error);
        let [count, low, middle, high] = self.unit.signature().to_le_bytes();
        let is_drive = matches!(self.unit, Unit::Drive(_));
        if is_drive || sectors.is_none() {
            (message[4], message[5], message[6]) = (low, middle, high);
        }
        message[12] = match sectors {
            Some(_) if is_drive => 3, // No more data
            Some(sectors) => sectors,
            None => count,
        };
        self.send(mem, 0x40, &message);
        GOT_REGISTERS | if status & STATUS_ERROR != 0 { FAILED } else { 0 }
    }

    fn send(&self, mem: &GuestMemory, offset: u64, message: &[u8]) {
        let address = self.registers.received + offset;
        let receives = self.registers.command & COMMAND_RECEIVE != 0;
        if receives && mem.contains(address, message.len() as u64) {
            mem.write_bytes(address as usize, message);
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
pub(super) fn write_parts(parts: &Parts, data: &[u8], mem: &GuestMemory) -> u32 {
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

/// What the disc drive says about itself.
pub(super) fn identity() -> Vec<u8> {
    let mut words = [0u16; 256];
    write_text(&mut words[10..20], "1");
    write_text(&mut words[23..27], "1.0");
    write_text(&mut words[27..47], "AetherVM DVD Drive");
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

    fn poll(&mut self, mem: &GuestMemory) {
        for index in 0..self.ports.len() {
            self.poll_port(index as u32, mem);
        }
    }

    fn take_msi(&mut self) -> Option<Msi> {
        std::mem::take(&mut self.has_interrupt).then(|| self.config.msi(MSI_CAP)).flatten()
    }

    fn pulls_line(&self) -> bool {
        self.interrupt_status != 0 && self.is_heard() && self.config.msi(MSI_CAP).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_brings_data_and_an_interrupt() {
        let image = std::env::temp_dir().join(format!("aethervm sata {}", std::process::id()));
        std::fs::write(&image, vec![7; 4096]).unwrap();
        let mut ahci = Ahci::new(vec![Unit::Drive(CdDrive::new(Some(&image)).unwrap())]);
        let mem = GuestMemory::for_tests(0x10000);
        let mut set = |register, val| ahci.write(register, 4, val, &mem);
        set(PORT + LIST, 0x1000);
        set(PORT + RECEIVED, 0x2000);
        set(PORT + PORT_ENABLE, GOT_REGISTERS as u64);
        set(CONTROL, CONTROL_INTERRUPTS as u64);
        set(PORT + PORT_COMMAND, (COMMAND_START | COMMAND_RECEIVE) as u64);
        // Slot 1: read one sector from the disc into two places.
        mem.write_u32(0x1020, 2 << 16 | 1 << 5 | 5);
        mem.write_u64(0x1028, 0x3000);
        mem.write_bytes(0x3000, &[0x27, 0x80, 0xA0]);
        mem.write_bytes(0x3040, &[0x28, 0, 0, 0, 0, 1, 0, 0, 1]);
        for (part, address, size) in [(0x3080, 0x4000, 512), (0x3090, 0x5000, 1536)] {
            mem.write_u64(part, address);
            mem.write_u32(part + 12, size - 1);
        }
        set(PORT + ISSUE, 2);
        assert_eq!((mem.read_u32(0x1024), mem.read_u32(0x51FC)), (2048, 0x0707_0707));
        assert_eq!((mem.read_u32(0x4200), mem.read_u16(0x2040)), (0, 0x4034));
        assert!(ahci.has_interrupt && ahci.pulls_line());
        ahci.write(INTERRUPT_STATUS, 4, 1, &mem);
        assert!(ahci.pulls_line()); // The port still has news.
        ahci.write(PORT + PORT_STATUS, 4, u32::MAX as u64, &mem);
        ahci.write(INTERRUPT_STATUS, 4, 1, &mem);
        assert!(!ahci.pulls_line());
        assert_eq!(ahci.read(PORT + ISSUE, 4), 0);
        assert_eq!(ahci.read(PORT + TASK_FILE, 1) as u8, STATUS_READY);
        std::fs::remove_file(image).unwrap();
    }

    #[test]
    fn a_disk_keeps_what_is_written_and_stops_after_a_failure() {
        let image = std::env::temp_dir().join(format!("aethervm disk {}", std::process::id()));
        std::fs::write(&image, vec![0; 512 * 8]).unwrap();
        let mut ahci = Ahci::new(vec![Unit::Disk(HardDisk::open(&image, || {}).unwrap())]);
        let mem = GuestMemory::for_tests(0x10000);
        ahci.write(PORT + LIST, 4, 0x1000, &mem);
        ahci.write(PORT + PORT_COMMAND, 4, COMMAND_START as u64, &mem);
        // Slot 0 writes sector 2, slot 1 reads it, slot 2 reads behind the end.
        for (slot, command, sector, address) in
            [(0, 0x35, 2, 0x8000), (1, 0x25, 2, 0x9000), (2, 0x25, 8, 0x9000)]
        {
            let (header, table) = (0x1000 + slot * 32, 0x3000 + slot * 0x100);
            mem.write_u32(header, 1 << 16 | 5);
            mem.write_u64(header + 8, table as u64);
            mem.write_bytes(table, &[0x27, 0x80, command, 0, sector, 0, 0, 0x40, 0, 0, 0, 0, 1, 0]);
            mem.write_u64(table + 0x80, address);
            mem.write_u32(table + 0x8C, 511);
        }
        mem.write_bytes(0x8000, &[9; 512]);
        ahci.write(PORT + ISSUE, 4, 0b111, &mem);
        assert_eq!((ahci.read(PORT + ISSUE, 4), ahci.read(PORT + TASK_FILE, 4)), (0b111, 0xD0));
        while ahci.read(PORT + TASK_FILE, 4) & STATUS_BUSY as u64 != 0 {
            std::thread::yield_now();
            ahci.poll(&mem);
        }
        assert_eq!((mem.read_u32(0x91FC), mem.read_u32(0x1024)), (0x0909_0909, 512));
        assert_eq!(ahci.read(PORT + ISSUE, 4), 0b100);
        assert_eq!(ahci.read(PORT + TASK_FILE, 4), 0x1051);
        ahci.write(PORT + PORT_COMMAND, 4, 0, &mem);
        assert_eq!(ahci.read(PORT + ISSUE, 4), 0);

        // A command does not end before the system has cleared the news of the last one.
        ahci.write(PORT + PORT_ENABLE, 4, GOT_REGISTERS as u64, &mem);
        ahci.write(CONTROL, 4, CONTROL_INTERRUPTS as u64, &mem);
        ahci.write(PORT + PORT_COMMAND, 4, COMMAND_START as u64, &mem);
        ahci.write(PORT + ISSUE, 4, 0b10, &mem);
        std::thread::sleep(std::time::Duration::from_millis(50));
        ahci.poll(&mem);
        assert_eq!(ahci.read(PORT + ISSUE, 4), 0b10);
        ahci.write(PORT + PORT_STATUS, 4, u32::MAX as u64, &mem);
        assert_eq!(ahci.read(PORT + ISSUE, 4), 0);
        ahci.write(INTERRUPT_STATUS, 4, 1, &mem);
        assert!(ahci.pulls_line());
        drop(ahci);
        assert_eq!(std::fs::read(&image).unwrap()[1024..1536], [9; 512]);
        std::fs::remove_file(image).unwrap();
    }
}
