//! The disk controller of old PCs (IDE, part of Intel's PIIX3). It has two channels, each with a
//! hard disk or a CD/DVD drive. Every system since DOS can use it.

use super::ahci;
use super::cd_drive::{CdDrive, COMMAND_SIZE};
use super::hard_disk::{Answer, ERROR_ABORTED, HardDisk, Parts, Start};
use super::pci::{ConfigSpace, FIXED_PORTS, Msi, PciDevice};
use crate::memory::GuestMemory;
use std::ops::Range;

const SECTOR: usize = 512;
/// The registers of the first channel, its control register, and the same for the second one
const PORTS: [Range<u16>; 4] = [0x1F0..0x1F8, 0x3F6..0x3F7, 0x170..0x178, 0x376..0x377];
const CHANNEL_PORTS: u32 = 9;
const LINES: [usize; 2] = [14, 15];
const COMMAND: usize = 0x04;
const COMMAND_PORTS: u16 = 1;
/// The ports with which the controller moves data itself, 8 for each channel
const MASTER_BAR: usize = 0x20;
const MASTER_PORTS: u32 = 16;

// Registers of a channel
const DATA: u32 = 0;
const ERROR: u32 = 1;
const COUNT: u32 = 2;
const LOW: u32 = 3;
const MIDDLE: u32 = 4;
const HIGH: u32 = 5;
const DEVICE: u32 = 6;
const STATUS: u32 = 7;
const CONTROL: u32 = 8;

const READY: u8 = 0x50;
const FAILED: u8 = 0x01;
const WANTS_DATA: u8 = 0x08;
const BUSY: u8 = 0x80;
/// Nothing is connected.
const NOBODY: u8 = 0xFF;

const SECOND_DEVICE: u8 = 0x10;
const USES_SECTOR_NUMBERS: u8 = 0x40;
const NO_INTERRUPTS: u8 = 0x02;
const RESET: u8 = 0x04;
const SHOW_PREVIOUS: u8 = 0x80;

// What a disc drive's register for the number of sectors tells about the data
const IS_COMMAND: u8 = 1;
const TO_SYSTEM: u8 = 2;

// Registers with which the controller moves data itself
const MASTER_START: u8 = 1;
const MASTER_ACTIVE: u8 = 1;
const MASTER_FAILED: u8 = 2;
const MASTER_INTERRUPT: u8 = 4;
const MASTER_KEPT: u8 = 0x60;

/// What is connected to a channel.
pub enum Unit {
    Drive(CdDrive),
    Disk(HardDisk),
}

/// What a channel waits for.
enum Phase {
    Idle,
    /// The system reads the data in pieces of this size.
    Reading { data: Vec<u8>, at: usize, piece: usize, piece_end: usize, is_packet: bool },
    /// The system writes sectors from the given one on.
    Writing { first: u64, data: Vec<u8>, size: usize, piece: usize },
    /// The system writes a command for the disc drive.
    Packet { command: Vec<u8>, uses_master: bool },
    /// The controller should move the data of a command.
    Master(Moving),
    /// The disk is at a command, and moves its data itself if it has any.
    Working { uses_master: bool },
}

enum Moving {
    Disk([u8; 20]),
    Drive(Vec<u8>),
}

/// The registers that a command uses. Each has its last two values, for large numbers.
#[derive(Default)]
struct Registers {
    features: [u8; 2],
    count: [u8; 2],
    low: [u8; 2],
    middle: [u8; 2],
    high: [u8; 2],
    device: u8,
}

struct Channel {
    unit: Option<Unit>,
    registers: Registers,
    error: u8,
    status: u8,
    control: u8,
    phase: Phase,
    interrupts: bool,
    /// Heads, and sectors of a track, that the system wants to count with
    geometry: (u8, u8),
    /// How many sectors are moved at once with the commands for that
    multiple: u8,
    /// The speed that the system has chosen
    mode: u8,
    master_command: u8,
    master_status: u8,
    master_list: u32,
}

impl Channel {
    fn new(unit: Option<Unit>) -> Self {
        let mut channel = Self {
            unit,
            registers: Registers::default(),
            error: 0,
            status: 0,
            control: 0,
            phase: Phase::Idle,
            interrupts: false,
            geometry: (16, 63),
            multiple: 0,
            mode: 0,
            master_command: 0,
            master_status: 0,
            master_list: 0,
        };
        channel.reset();
        channel
    }

    fn reset(&mut self) {
        self.phase = Phase::Idle;
        if let Some(Unit::Disk(disk)) = &mut self.unit {
            disk.abandon();
        }
        self.interrupts = false;
        (self.error, self.status) = (1, READY);
        self.registers = Registers::default();
        self.sign();
    }

    /// Shows what kind of unit this is.
    fn sign(&mut self) {
        let is_drive = matches!(self.unit, Some(Unit::Drive(_)));
        let registers = &mut self.registers;
        (registers.count[0], registers.low[0]) = (1, 1);
        (registers.middle[0], registers.high[0]) = if is_drive { (0x14, 0xEB) } else { (0, 0) };
        registers.device &= SECOND_DEVICE;
    }

    /// Whether the system talks to a unit that is there.
    fn is_chosen(&self) -> bool {
        self.unit.is_some() && self.registers.device & SECOND_DEVICE == 0
    }

    fn interrupt(&mut self) {
        self.interrupts = true;
        self.master_status |= MASTER_INTERRUPT;
    }

    fn pulls_line(&self) -> bool {
        self.interrupts && self.control & NO_INTERRUPTS == 0
    }

    fn finish(&mut self) {
        self.phase = Phase::Idle;
        self.status = READY;
        if matches!(self.unit, Some(Unit::Drive(_))) {
            self.registers.count[0] = TO_SYSTEM | IS_COMMAND;
        }
        self.interrupt();
    }

    fn fail(&mut self, error: u8) {
        self.finish();
        self.error = error;
        self.status = READY | FAILED;
    }

    fn read(&mut self, register: u32) -> u8 {
        if self.unit.is_none() {
            return NOBODY;
        }
        let previous = (self.control & SHOW_PREVIOUS != 0) as usize;
        let registers = &self.registers;
        let val = match register {
            DEVICE => return registers.device | 0xA0,
            ERROR => self.error,
            COUNT => registers.count[previous],
            LOW => registers.low[previous],
            MIDDLE => registers.middle[previous],
            HIGH => registers.high[previous],
            STATUS => {
                self.interrupts = false;
                self.status
            }
            CONTROL => self.status,
            _ => 0,
        };
        if self.is_chosen() { val } else { 0 }
    }

    fn write(&mut self, register: u32, val: u8, mem: &GuestMemory) {
        let set = |pair: &mut [u8; 2]| *pair = [val, pair[0]];
        let registers = &mut self.registers;
        if register < CONTROL {
            self.control &= !SHOW_PREVIOUS;
        }
        match register {
            ERROR => set(&mut registers.features),
            COUNT => set(&mut registers.count),
            LOW => set(&mut registers.low),
            MIDDLE => set(&mut registers.middle),
            HIGH => set(&mut registers.high),
            DEVICE => registers.device = val & !0xA0,
            STATUS if self.is_chosen() => {
                self.interrupts = false;
                self.error = 0;
                self.phase = Phase::Idle;
                match &self.unit {
                    Some(Unit::Disk(_)) => self.command_disk(val, mem),
                    _ => self.command_drive(val),
                }
                self.move_data(mem);
            }
            CONTROL => {
                let was_reset = self.control & RESET != 0;
                self.control = val;
                if val & RESET != 0 {
                    self.status = BUSY;
                } else if was_reset {
                    self.reset();
                }
            }
            _ => {}
        }
    }

    /// The command as a SATA disk gets it, with the number of the first sector.
    fn frame(&self, command: u8) -> [u8; 20] {
        let registers = &self.registers;
        let mut frame = [0; 20];
        (frame[2], frame[3]) = (command, registers.features[0]);
        (frame[12], frame[13]) = (registers.count[0], registers.count[1]);
        let [low, middle, high] = [registers.low, registers.middle, registers.high];
        if registers.device & USES_SECTOR_NUMBERS != 0 {
            (frame[4], frame[5], frame[6]) = (low[0], middle[0], high[0]);
            frame[7] = registers.device & 0xF;
            (frame[8], frame[9], frame[10]) = (low[1], middle[1], high[1]);
        } else {
            let (heads, track) = (self.geometry.0 as u32, self.geometry.1 as u32);
            let cylinder = u16::from_le_bytes([middle[0], high[0]]) as u32;
            let head = (registers.device & 0xF) as u32;
            // Sectors of a track count from 1. There is no sector 0, nor any with this number.
            let number = (cylinder * heads + head) * track;
            let number = if low[0] == 0 { u32::MAX >> 4 } else { number + low[0] as u32 - 1 };
            frame[4..8].copy_from_slice(&number.to_le_bytes());
        }
        frame
    }

    fn command_disk(&mut self, command: u8, mem: &GuestMemory) {
        let mut frame = self.frame(command);
        let is_long = matches!(command, 0x24 | 0x29 | 0x34 | 0x39);
        let first = if is_long {
            let [a, b, c, _, d, e, f] = frame[4..11] else { unreachable!() };
            u64::from_le_bytes([a, b, c, d, e, f, 0, 0])
        } else {
            u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7] & 0xF]) as u64
        };
        let size = SECTOR
            * match (is_long, frame[12], u16::from_le_bytes([frame[12], frame[13]])) {
                (true, _, 0) => 0x1_0000,
                (true, _, count) => count as usize,
                (false, 0, _) => 256,
                (false, count, _) => count as usize,
            };
        let Some(Unit::Disk(disk)) = &mut self.unit else { return };
        let at_once = SECTOR * self.multiple as usize;
        match command {
            0x20 | 0x21 | 0x24 | 0xC4 | 0x29 => {
                let piece = if matches!(command, 0xC4 | 0x29) { at_once } else { SECTOR };
                if piece == 0 {
                    return self.fail(ERROR_ABORTED);
                }
                match disk.read(first, size) {
                    Ok(data) => self.offer(data, piece, false),
                    Err(error) => self.fail(error),
                }
            }
            0x30 | 0x31 | 0x34 | 0xC5 | 0x39 => {
                let piece = if matches!(command, 0xC5 | 0x39) { at_once } else { SECTOR };
                if piece == 0 {
                    return self.fail(ERROR_ABORTED);
                }
                self.phase = Phase::Writing { first, data: Vec::with_capacity(size), size, piece };
                self.status = READY | WANTS_DATA;
            }
            0xC8 | 0xC9 | 0x25 | 0xCA | 0xCB | 0x35 | 0x3D => {
                frame[2] = match command {
                    0xC9 => 0xC8, // Without trying again
                    0xCB => 0xCA,
                    command => command,
                };
                self.phase = Phase::Master(Moving::Disk(frame));
                self.status = READY | WANTS_DATA;
            }
            0xEC => {
                let identity = self.identity();
                self.offer(identity, SECTOR, false);
            }
            0x91 => {
                self.geometry = ((self.registers.device & 0xF) + 1, self.registers.count[0].max(1));
                self.finish();
            }
            0xC6 => {
                let count = self.registers.count[0];
                if count > 16 || !(count == 0 || count.is_power_of_two()) {
                    return self.fail(ERROR_ABORTED);
                }
                self.multiple = count;
                self.finish();
            }
            0xEF => self.set_feature(),
            0x90 => {
                self.finish();
                self.error = 1; // The test was passed.
            }
            _ => match disk.start(&frame, &Vec::new(), mem) {
                Ok(Start::Running) => self.work(false),
                Ok(Start::Done(answer)) => {
                    self.finish();
                    if let (Answer::Done(count), 0xE5 | 0x98) = (answer, command) {
                        self.registers.count[0] = count;
                    }
                }
                Err(error) => self.fail(error),
            },
        }
    }

    fn command_drive(&mut self, command: u8) {
        match command {
            0xA0 => {
                let uses_master = self.registers.features[0] & 1 != 0;
                self.phase = Phase::Packet { command: Vec::new(), uses_master };
                self.registers.count[0] = IS_COMMAND;
                self.status = READY | WANTS_DATA;
            }
            0xA1 => {
                let mut words = ahci::identity();
                words[76 * 2..77 * 2].fill(0); // Not SATA
                self.note_mode(&mut words);
                self.offer(words, SECTOR, false);
            }
            0x08 => {
                self.reset();
                self.status = 0;
            }
            0x90 => {
                self.finish();
                self.sign();
                self.error = 1;
            }
            0xEF => self.set_feature(),
            0xE0..=0xE3 | 0xE5 | 0xE6 => self.finish(),
            _ => {
                self.fail(ERROR_ABORTED);
                self.sign(); // This is how systems notice that it is no disk.
            }
        }
    }

    fn set_feature(&mut self) {
        const SPEED: u8 = 3;
        if self.registers.features[0] == SPEED {
            self.mode = self.registers.count[0];
        }
        self.finish();
    }

    /// Tells which speed is chosen in what a unit says about itself.
    fn note_mode(&self, words: &mut [u8]) {
        const SLOWER: usize = 63;
        const FASTER: usize = 88;
        words[SLOWER * 2..][..2].copy_from_slice(&[7, 0]);
        words[FASTER * 2..][..2].copy_from_slice(&[0x3F, 0]);
        match self.mode {
            0x20..=0x22 => words[SLOWER * 2 + 1] = 1 << (self.mode & 7),
            0x40..=0x45 => words[FASTER * 2 + 1] = 1 << (self.mode & 7),
            _ => {}
        }
    }

    /// What the disk says about itself, with the differences from one for SATA.
    fn identity(&self) -> Vec<u8> {
        let Some(Unit::Disk(disk)) = &self.unit else { return Vec::new() };
        let (cylinders, heads, track) = disk.geometry();
        let mut words = disk.identity();
        let old_size = cylinders as u32 * heads as u32 * track as u32;
        let changes = [
            (1, cylinders),
            (54, cylinders),
            (57, old_size as u16),
            (58, (old_size >> 16) as u16),
            (59, 0x0100 | self.multiple as u16),
            (76, 0),
            (93, 0x603B), // A cable for the faster speeds
        ];
        for (word, val) in changes {
            words[word * 2..][..2].copy_from_slice(&val.to_le_bytes());
        }
        self.note_mode(&mut words);
        words
    }

    /// Lets the system read data in pieces, which `is_packet` tells it more about.
    fn offer(&mut self, data: Vec<u8>, piece: usize, is_packet: bool) {
        self.phase = Phase::Reading { data, at: 0, piece, piece_end: 0, is_packet };
        self.next_piece();
    }

    fn next_piece(&mut self) {
        let Phase::Reading { data, at, piece, piece_end, is_packet } = &mut self.phase else {
            return;
        };
        let is_packet = *is_packet;
        if *at >= data.len() {
            // A disc drive tells that it is done, but a disk does not.
            if is_packet {
                return self.finish();
            }
            self.phase = Phase::Idle;
            self.status = READY;
            return;
        }
        *piece_end = data.len().min(*at + *piece);
        let size = (*piece_end - *at) as u16;
        if is_packet {
            [self.registers.middle[0], self.registers.high[0]] = size.to_le_bytes();
            self.registers.count[0] = TO_SYSTEM;
        }
        self.status = READY | WANTS_DATA;
        self.interrupt();
    }

    fn read_data(&mut self, target: &mut [u8]) {
        let mut filled = 0;
        while filled < target.len() {
            let Phase::Reading { data, at, piece_end, .. } = &mut self.phase else { break };
            let size = (*piece_end - *at).min(target.len() - filled);
            target[filled..filled + size].copy_from_slice(&data[*at..*at + size]);
            *at += size;
            filled += size;
            if *at < *piece_end {
                break;
            }
            self.next_piece();
        }
        // An odd number of bytes ends in the middle of a word.
        target[filled..].fill(0);
    }

    fn write_data(&mut self, mut source: &[u8], mem: &GuestMemory) {
        while !source.is_empty() {
            match &mut self.phase {
                Phase::Writing { first, data, size, piece } => {
                    let end = (data.len() / *piece + 1) * *piece;
                    let part = (end.min(*size) - data.len()).min(source.len());
                    data.extend_from_slice(&source[..part]);
                    source = &source[part..];
                    if data.len() == *size {
                        let (first, data) = (*first, std::mem::take(data));
                        let Some(Unit::Disk(disk)) = &mut self.unit else { return };
                        match disk.write(first, data) {
                            Ok(()) => self.finish(),
                            Err(error) => self.fail(error),
                        }
                    } else if data.len() == end {
                        self.interrupt();
                    }
                }
                Phase::Packet { command, uses_master } => {
                    const SIZE: usize = 12;
                    let part = (SIZE - command.len()).min(source.len());
                    command.extend_from_slice(&source[..part]);
                    source = &source[part..];
                    if command.len() == SIZE {
                        let mut full = [0; COMMAND_SIZE];
                        full[..SIZE].copy_from_slice(command);
                        let uses_master = *uses_master;
                        self.run_packet(&full, uses_master);
                        self.move_data(mem);
                    }
                }
                _ => return,
            }
        }
    }

    fn run_packet(&mut self, command: &[u8; COMMAND_SIZE], uses_master: bool) {
        let Some(Unit::Drive(drive)) = &mut self.unit else { return };
        match drive.execute(command) {
            Err(sense) => self.fail(sense.key << 4 | ERROR_ABORTED),
            Ok(data) if data.is_empty() => self.finish(),
            Ok(data) if uses_master => {
                self.registers.count[0] = TO_SYSTEM;
                self.status = READY | WANTS_DATA;
                self.phase = Phase::Master(Moving::Drive(data));
            }
            Ok(data) => {
                const MOST: usize = 0xFFFE;
                let limit = [self.registers.middle[0], self.registers.high[0]];
                let limit = u16::from_le_bytes(limit) as usize & !1;
                self.offer(data, if limit == 0 { MOST } else { limit }, true);
            }
        }
    }

    /// Moves the data of a command if both the system and the unit are ready.
    fn move_data(&mut self, mem: &GuestMemory) {
        let is_started = self.master_command & MASTER_START != 0;
        if !is_started || !matches!(self.phase, Phase::Master(_)) {
            return;
        }
        let Phase::Master(moving) = std::mem::replace(&mut self.phase, Phase::Idle) else { return };
        let parts = read_parts(self.master_list, mem);
        let result = match (&mut self.unit, moving) {
            (Some(Unit::Disk(disk)), Moving::Disk(frame)) => {
                match disk.start(&frame, &parts, mem) {
                    Ok(Start::Running) => return self.work(true),
                    Ok(Start::Done(_)) => Ok(()),
                    Err(error) => Err(error),
                }
            }
            (_, Moving::Drive(data)) => {
                let moved = ahci::write_parts(&parts, &data, mem) as usize;
                if moved == data.len() { Ok(()) } else { Err(ERROR_ABORTED) }
            }
            _ => Err(ERROR_ABORTED),
        };
        self.end_moving(result);
    }

    /// Waits for the disk.
    fn work(&mut self, uses_master: bool) {
        self.phase = Phase::Working { uses_master };
        self.status = READY | BUSY;
    }

    /// Ends the disk's command if it is done.
    fn poll(&mut self, mem: &GuestMemory) {
        let Some(Unit::Disk(disk)) = &mut self.unit else { return };
        let Some(result) = disk.finish(mem) else { return };
        match (&self.phase, result) {
            (Phase::Working { uses_master: true }, result) => self.end_moving(result.map(|_| ())),
            (Phase::Working { .. }, Ok(_)) => self.finish(),
            (Phase::Working { .. }, Err(error)) => self.fail(error),
            _ => {}
        }
    }

    fn end_moving(&mut self, result: Result<(), u8>) {
        self.master_status &= !MASTER_ACTIVE;
        match result {
            Ok(()) => self.finish(),
            Err(error) => {
                self.master_status |= MASTER_FAILED;
                self.fail(error);
            }
        }
    }

    fn read_master(&self, register: u32) -> u8 {
        match register {
            0 => self.master_command,
            2 => self.master_status,
            4..8 => self.master_list.to_le_bytes()[register as usize - 4],
            _ => 0,
        }
    }

    fn write_master(&mut self, register: u32, val: u8, mem: &GuestMemory) {
        match register {
            0 => {
                let starts = val & !self.master_command & MASTER_START != 0;
                self.master_command = val & 9;
                if starts {
                    self.master_status |= MASTER_ACTIVE;
                    self.move_data(mem);
                } else if val & MASTER_START == 0 {
                    self.master_status &= !MASTER_ACTIVE;
                }
            }
            2 => {
                let done = val & (MASTER_FAILED | MASTER_INTERRUPT);
                let kept = self.master_status & !done & !MASTER_KEPT;
                self.master_status = kept | val & MASTER_KEPT;
            }
            4..8 => {
                let mut bytes = self.master_list.to_le_bytes();
                bytes[register as usize - 4] = val;
                self.master_list = u32::from_le_bytes(bytes) & !3;
            }
            _ => {}
        }
    }
}

/// Reads where in memory the data goes or comes from.
fn read_parts(list: u32, mem: &GuestMemory) -> Parts {
    const MOST: u64 = 8192;
    const LAST: u32 = 1 << 31;
    let mut parts = Vec::new();
    for i in 0..MOST {
        let at = list as u64 + i * 8;
        if !mem.contains(at, 8) {
            break;
        }
        let (address, size) = (mem.read_u32(at as usize), mem.read_u32(at as usize + 4));
        let count = size & 0xFFFE;
        parts.push((address as u64 & !1, if count == 0 { 0x1_0000 } else { count }));
        if size & LAST != 0 {
            break;
        }
    }
    parts
}

pub struct Ide {
    config: ConfigSpace,
    channels: [Channel; 2],
    lines: [(usize, bool); 2],
}

impl Ide {
    /// Makes the controller, with one unit on each channel.
    pub fn new(units: [Option<Unit>; 2]) -> Self {
        // The channels are where they always were, and it can move data itself.
        let mut config = ConfigSpace::new(0x8086, 0x7010, 0x01_0180);
        config.set_writable(COMMAND, &[0x05]);
        config.set(0x06, &[0x80, 0x02]);
        config.set(MASTER_BAR, &[1]);
        config.set_writable(MASTER_BAR, &[!(MASTER_PORTS as u8 - 1), 0xFF, 0xFF, 0xFF]);
        config.set(0x40, &[0, 0x80, 0, 0x80]); // Both channels are on.
        config.set_writable(0x40, &[0xFF; 4]);
        Self { config, channels: units.map(Channel::new), lines: LINES.map(|line| (line, false)) }
    }

    fn update_lines(&mut self) {
        for (line, channel) in self.lines.iter_mut().zip(&self.channels) {
            line.1 = channel.pulls_line();
        }
    }
}

/// Splits the number of a port that never moves into the channel and its register.
fn channel_register(offset: u32) -> (usize, u32) {
    let offset = offset - FIXED_PORTS;
    ((offset / CHANNEL_PORTS) as usize, offset % CHANNEL_PORTS)
}

impl PciDevice for Ide {
    fn config(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn window_size(&self) -> u32 {
        0
    }

    fn set_window(&mut self, _address: u32) {}

    fn window(&self) -> Option<u32> {
        None
    }

    fn read(&mut self, _offset: u32, _size: u8) -> u64 {
        u64::MAX
    }

    fn write(&mut self, _offset: u32, _size: u8, _val: u64, _mem: &GuestMemory) {}

    fn poll(&mut self, mem: &GuestMemory) {
        self.channels.iter_mut().for_each(|channel| channel.poll(mem));
        self.update_lines();
    }

    fn take_msi(&mut self) -> Option<Msi> {
        None
    }

    fn ports(&self) -> Option<u16> {
        let is_on = self.config.read_u16(COMMAND) & COMMAND_PORTS != 0;
        is_on.then(|| self.config.read_u16(MASTER_BAR) & !1)
    }

    fn set_ports(&mut self, first: u16) {
        self.config.set(MASTER_BAR, &(first | 1).to_le_bytes());
    }

    fn port_count(&self) -> u32 {
        MASTER_PORTS
    }

    fn fixed_ports(&self) -> &'static [Range<u16>] {
        &PORTS
    }

    fn old_lines(&self) -> &[(usize, bool)] {
        &self.lines
    }

    fn read_port(&mut self, offset: u32, size: u8) -> u32 {
        if offset < FIXED_PORTS {
            let bytes = (offset..(offset + size as u32).min(MASTER_PORTS)).rev();
            return bytes.fold(0, |val, at| {
                val << 8 | self.channels[at as usize / 8].read_master(at % 8) as u32
            });
        }
        let (channel, register) = channel_register(offset);
        let channel = &mut self.channels[channel];
        let val = if register == DATA {
            let mut bytes = [0; 4];
            channel.read_data(&mut bytes[..size as usize]);
            u32::from_le_bytes(bytes)
        } else {
            channel.read(register) as u32
        };
        self.update_lines();
        val
    }

    fn write_port(&mut self, offset: u32, size: u8, val: u32, mem: &GuestMemory) {
        let bytes = val.to_le_bytes();
        if offset < FIXED_PORTS {
            for (at, &val) in (offset..MASTER_PORTS).zip(&bytes[..size as usize]) {
                self.channels[at as usize / 8].write_master(at % 8, val, mem);
            }
        } else {
            let (channel, register) = channel_register(offset);
            if register == DATA {
                self.channels[channel].write_data(&bytes[..size as usize], mem);
            } else {
                self.channels[channel].write(register, val as u8, mem);
            }
        }
        self.update_lines();
    }

    fn read_port_often(&mut self, offset: u32, size: u8, data: &mut [u8]) {
        if offset >= FIXED_PORTS && channel_register(offset).1 == DATA {
            self.channels[channel_register(offset).0].read_data(data);
            return self.update_lines();
        }
        for part in data.chunks_mut(size as usize) {
            part.copy_from_slice(&self.read_port(offset, size).to_le_bytes()[..part.len()]);
        }
    }

    fn write_port_often(&mut self, offset: u32, size: u8, data: &[u8], mem: &GuestMemory) {
        if offset >= FIXED_PORTS && channel_register(offset).1 == DATA {
            self.channels[channel_register(offset).0].write_data(data, mem);
            return self.update_lines();
        }
        for part in data.chunks(size as usize) {
            let mut val = [0; 4];
            val[..part.len()].copy_from_slice(part);
            self.write_port(offset, size, u32::from_le_bytes(val), mem);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const FIRST: u32 = FIXED_PORTS;
    const SECOND: u32 = FIXED_PORTS + CHANNEL_PORTS;

    fn controller(name: &str) -> (Ide, GuestMemory, [PathBuf; 2]) {
        let file = |kind| std::env::temp_dir().join(format!("aethervm ide {name} {kind} {}", std::process::id()));
        let images = ["disk", "disc"].map(file);
        let sectors = |size: usize| (0..64).flat_map(|i| vec![i as u8; size]).collect::<Vec<_>>();
        std::fs::write(&images[0], sectors(512)).unwrap();
        std::fs::write(&images[1], sectors(2048)).unwrap();
        let disk = Unit::Disk(HardDisk::open(&images[0], || {}).unwrap());
        let drive = Unit::Drive(CdDrive::new(Some(&images[1])).unwrap());
        (Ide::new([Some(disk), Some(drive)]), GuestMemory::for_tests(0x10000), images)
    }

    fn command(ide: &mut Ide, first: u32, registers: [u8; 7], mem: &GuestMemory) {
        for (register, val) in (1..).zip(registers) {
            ide.write_port(first + register, 1, val as u32, mem);
        }
    }

    #[test]
    fn a_disk_is_read_and_written_in_pieces() {
        let (mut ide, mem, images) = controller("pieces");
        // Two sectors from cylinder 0, head 0, sector 6
        command(&mut ide, FIRST, [0, 2, 6, 0, 0, 0xA0, 0x20], &mem);
        assert!(ide.old_lines()[0].1);
        assert_eq!(ide.read_port(FIRST + STATUS, 1), 0x58);
        assert!(!ide.old_lines()[0].1);
        let mut data = [0; 512];
        ide.read_port_often(FIRST, 2, &mut data);
        assert_eq!((data, ide.old_lines()[0].1), ([5; 512], true));
        assert_eq!(ide.read_port(FIRST, 4), 0x0606_0606);
        ide.read_port_often(FIRST, 2, &mut data[4..]);
        assert_eq!(ide.read_port(FIRST + STATUS, 1), 0x50);
        // Write sector 9 by its number, and one that does not exist.
        for (sector, status) in [(9, 0x50), (64, 0x51)] {
            command(&mut ide, FIRST, [0, 1, sector, 0, 0, 0xE0, 0x30], &mem);
            assert!(!ide.old_lines()[0].1);
            ide.write_port_often(FIRST, 2, &[7; 512], &mem);
            assert!(ide.old_lines()[0].1);
            assert_eq!(ide.read_port(FIRST + STATUS, 1), status);
        }
        // There is no second disk.
        ide.write_port(FIRST + DEVICE, 1, 0xB0, &mem);
        assert_eq!(ide.read_port(FIRST + STATUS, 1), 0);
        drop(ide);
        assert_eq!(std::fs::read(&images[0]).unwrap()[9 * 512..][..512], [7; 512]);
        images.iter().for_each(|image| std::fs::remove_file(image).unwrap());
    }

    #[test]
    fn the_controller_moves_data_itself() {
        let (mut ide, mem, images) = controller("master");
        for (at, val) in [(0, 0x4000), (4, 512), (8, 0x6000), (12, 1 << 31 | 1536)] {
            mem.write_u32(0x1000 + at, val);
        }
        for (first, master) in [(FIRST, 0), (SECOND, 8)] {
            ide.write_port(master + 4, 4, 0x1000, &mem);
            if first == FIRST {
                command(&mut ide, first, [0, 4, 3, 0, 0, 0xE0, 0xC8], &mem);
            } else {
                command(&mut ide, first, [1, 0, 0, 0, 0, 0xA0, 0xA0], &mem);
                assert_eq!(ide.read_port(first + COUNT, 1), IS_COMMAND as u32);
                ide.write_port_often(first, 2, &[0x28, 0, 0, 0, 0, 3, 0, 0, 1, 0, 0, 0], &mem);
            }
            assert_eq!(ide.read_port(master + 2, 1) & 4, 0);
            ide.write_port(master, 1, 9, &mem);
            while ide.read_port(master + 2, 1) & 1 != 0 {
                assert_eq!(ide.read_port(first + STATUS, 1) & 0x80, 0x80);
                std::thread::yield_now();
                ide.poll(&mem);
            }
            assert_eq!(ide.read_port(master + 2, 1), 4);
            assert!(ide.old_lines()[(master / 8) as usize].1);
            assert_eq!(ide.read_port(first + STATUS, 1), 0x50);
            ide.write_port(master + 2, 1, 4, &mem);
            assert_eq!(ide.read_port(master + 2, 1), 0);
            let last = if first == FIRST { 0x0606_0606 } else { 0x0303_0303 };
            assert_eq!((mem.read_u32(0x41FC), mem.read_u32(0x65FC)), (0x0303_0303, last));
        }
        // What the system gives up is never announced, but the next command is.
        ide.write_port(4, 4, 0x1000, &mem);
        ide.write_port(0, 1, 0, &mem);
        command(&mut ide, FIRST, [0, 4, 3, 0, 0, 0xE0, 0xC8], &mem);
        ide.write_port(0, 1, 9, &mem);
        ide.write_port(FIRST + CONTROL, 1, RESET as u32, &mem);
        ide.write_port(FIRST + CONTROL, 1, 0, &mem);
        std::thread::sleep(std::time::Duration::from_millis(50));
        ide.poll(&mem);
        assert_eq!((ide.read_port(FIRST + STATUS, 1), ide.old_lines()[0].1), (0x50, false));
        command(&mut ide, FIRST, [0, 0, 0, 0, 0, 0xE0, 0xE7], &mem);
        while !ide.old_lines()[0].1 {
            ide.poll(&mem);
        }
        assert_eq!(ide.read_port(FIRST + STATUS, 1), 0x50);
        drop(ide);
        images.iter().for_each(|image| std::fs::remove_file(image).unwrap());
    }

    #[test]
    fn a_disc_drive_sends_as_much_as_wanted() {
        let (mut ide, mem, images) = controller("packet");
        assert_eq!(ide.read_port(SECOND + HIGH, 1), 0xEB);
        command(&mut ide, SECOND, [0, 0, 0, 0, 0, 0xA0, 0xEC], &mem);
        assert_eq!((ide.read_port(SECOND + STATUS, 1), ide.read_port(SECOND + MIDDLE, 1)), (0x51, 0x14));
        command(&mut ide, SECOND, [0, 0, 0, 0x00, 0x06, 0xA0, 0xA0], &mem); // 1536 bytes at once
        ide.write_port_often(SECOND, 2, &[0x28, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0], &mem);
        for (size, count) in [(1536, 2), (512, 2), (0, 3)] {
            assert!(ide.old_lines()[1].1);
            assert_eq!(ide.read_port(SECOND + COUNT, 1), count);
            let status = if size > 0 { 0x58 } else { 0x50 };
            assert_eq!(ide.read_port(SECOND + STATUS, 1), status);
            if size > 0 {
                assert_eq!(ide.read_port(SECOND + HIGH, 1), size >> 8);
                let mut data = vec![0; size as usize];
                ide.read_port_often(SECOND, 2, &mut data);
                assert_eq!(data, vec![1; size as usize]);
            }
        }
        drop(ide);
        images.iter().for_each(|image| std::fs::remove_file(image).unwrap());
    }
}
