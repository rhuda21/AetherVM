//! Intel's Gigabit Ethernet cards 82574L and 82540EM. Windows and Linux have drivers for them.
//!
//! Both work nearly the same. The 82574L sends from two queues, which Windows uses when it has
//! several CPUs, and can send its interrupts as messages. The older 82540EM has one queue and
//! only a line, and is also reached through ports. All received frames go to the first queue. Splitting
//! them over several kinds of buffers, spreading them over CPUs and time stamps are left out.

use super::pci::{ConfigSpace, Msi, PciDevice};
use super::virtio_net::Cable;
use crate::clock;
use crate::memory::GuestMemory;
use crate::network::offload;
use crate::wake::{Alarm, Waker};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WINDOW_SIZE: u32 = 0x2_0000;

/// The Intel cards
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Model {
    I82574,
    I82540,
}

/// Bits of the command register in the configuration space
const COMMAND_PORTS: u16 = 1 << 0;
const COMMAND_NO_LINE: u16 = 1 << 10;
const PORTS_BAR: usize = 0x18;

const POWER_CAP: usize = 0xC8;
const MSI_CAP: usize = 0xD0;
const EXPRESS_CAP: usize = 0xE0;

// Registers
const CONTROL: u32 = 0x0000;
const STATUS: u32 = 0x0008;
const EEPROM_CONTROL: u32 = 0x0010;
const EEPROM_READ: u32 = 0x0014;
const EXTENDED_CONTROL: u32 = 0x0018;
const PHY_ACCESS: u32 = 0x0020;
const CAUSE: u32 = 0x00C0;
const CAUSE_SET: u32 = 0x00C8;
const MASK_SET: u32 = 0x00D0;
const MASK_CLEAR: u32 = 0x00D8;
const AUTO_MASK: u32 = 0x00E0;
const RECEIVE_CONTROL: u32 = 0x0100;
const TRANSMIT_CONTROL: u32 = 0x0400;
const PACKET_BUFFER: u32 = 0x1000;
const RECEIVE_RING: u32 = 0x2800;
/// Only the 82574L has the second one.
const TRANSMIT_RINGS: [u32; 2] = [0x3800, 0x3900];
const COUNTERS: std::ops::Range<u32> = 0x4000..0x4128;
const RECEIVE_FILTER: u32 = 0x5008;
const MULTICAST_TABLE: u32 = 0x5200;
const ADDRESSES: u32 = 0x5400;
const SEMAPHORE: u32 = 0x5B50;
const FIRMWARE_SEMAPHORE: u32 = 0x5B54;

// Offsets of a ring's registers
const RING_LOW: u32 = 0x00;
const RING_HIGH: u32 = 0x04;
const RING_SIZE: u32 = 0x08;
const RING_HEAD: u32 = 0x10;
const RING_TAIL: u32 = 0x18;

const CONTROL_NO_MASTER: u32 = 1 << 2;
const CONTROL_LINK_UP: u32 = 1 << 6;
const CONTROL_RESET: u32 = 1 << 26;
const CONTROL_PHY_RESET: u32 = 1 << 31;

const STATUS_LINK_UP: u32 = 1 << 1;
/// Full duplex, 1000 Mbit/s
const STATUS_FIXED: u32 = 1 | 2 << 6 | 2 << 8;
const STATUS_MASTER: u32 = 1 << 19;

const EEPROM_CLOCK: u32 = 1 << 0;
const EEPROM_SELECT: u32 = 1 << 1;
const EEPROM_IN: u32 = 1 << 2;
const EEPROM_OUT: u32 = 1 << 3;
const EEPROM_PRESENT: u32 = 1 << 8;
/// The 82574L has read its EEPROM. For the 82540EM this bit means a larger one.
const EEPROM_LOADED: u32 = 1 << 9;
const EEPROM_REQUEST: u32 = 1 << 6;
const EEPROM_GRANTED: u32 = 1 << 7;

const EXTENDED_EEPROM_RESET: u32 = 1 << 13;
const EXTENDED_AUTO_MASK: u32 = 1 << 27;

const CAUSE_SENT: u32 = 1 << 0;
const CAUSE_ALL_SENT: u32 = 1 << 1;
const CAUSE_LINK: u32 = 1 << 2;
const CAUSE_RECEIVED: u32 = 1 << 7;
const CAUSE_ASSERTED: u32 = 1 << 31;

const RECEIVE_ON: u32 = 1 << 1;
const RECEIVE_ALL: u32 = 1 << 3;
const RECEIVE_ALL_MULTICAST: u32 = 1 << 4;
const RECEIVE_BROADCAST: u32 = 1 << 15;
const RECEIVE_NO_CHECKSUM: u32 = 1 << 26;
const FILTER_EXTENDED: u32 = 1 << 15;
const TRANSMIT_ON: u32 = 1 << 1;

const DESCRIPTOR_SIZE: u32 = 16;
/// Done, last part, and "do not rely on the checksums"
const RECEIVED: u32 = 1 | 1 << 1 | 1 << 2;

// The second half of what is sent
const SEND_LAST: u32 = 1 << 24;
const SEND_REPORT: u32 = 1 << 27;
const SEND_SEGMENTS: u32 = 1 << 26;
const SEND_EXTENDED: u32 = 1 << 29;
const SEND_DONE: u32 = 1;

const SHORTEST_FRAME: usize = 60;
/// An Ethernet header and more than the largest IP packet
const LONGEST_FRAME: usize = 0x1_1000;

// The chip that drives the cable
const PHY_ADDRESS: u32 = 1;
const PHY_PAGE: usize = 22;
const PHY_CONTROL: usize = 0;
const PHY_RESET: u16 = 1 << 15;
const PHY_RESTART: u16 = 1 << 9;

const EEPROM_WORDS: usize = 64;

/// How long the line stays low after the driver allows an interrupt that already waits. Intel's
/// drivers note only after allowing them that they expect interrupts. One that comes before the
/// note is taken for another device's, so it stays unanswered and comes again without end.
const LINE_DELAY: Duration = Duration::from_micros(50);
/// When an interrupt is not answered for this long, that has happened all the same. The line then
/// goes low for a moment, which lets the driver get to its note.
const LONGEST_WAIT: Duration = Duration::from_millis(10);

pub struct E1000e {
    model: Model,
    config: ConfigSpace,
    /// The registers that are only remembered, and the values of some others
    registers: Vec<u32>,
    eeprom: [u16; EEPROM_WORDS],
    eeprom_wires: EepromWires,
    /// The register that the 82540EM's data port leads to
    selected: u32,
    phy: [[u16; 32]; 8],
    phy_page: usize,
    cable: Arc<Cable>,
    /// Whether the driver has been told that the cable is plugged in
    is_linked: bool,
    /// Has the frames handled by the device's own thread
    waker: Waker,
    /// For each transmit ring
    sending: [Sending; TRANSMIT_RINGS.len()],
    has_interrupt: bool,
    /// Until when the line stays low although there is an interrupt. In real time, which also goes on
    /// while the machine is paused.
    line_held: Option<Instant>,
    /// Until when the driver should have answered the interrupt
    answer_due: Option<Instant>,
    alarm: Alarm,
}

/// The state of the EEPROM's wires, with which drivers read the 82540EM's bit by bit.
#[derive(Default)]
struct EepromWires {
    /// What has come in since the EEPROM was selected, and how many bits
    received: u32,
    count: u32,
    /// The word that goes out, and how many of its bits have gone
    word: Option<u16>,
    sent: u32,
}

impl EepromWires {
    /// Handles a change of the wires.
    fn change(&mut self, before: u32, now: u32, eeprom: &[u16; EEPROM_WORDS]) {
        if now & EEPROM_SELECT == 0 || before & EEPROM_SELECT == 0 {
            *self = Self::default();
            return;
        }
        if before & EEPROM_CLOCK != 0 || now & EEPROM_CLOCK == 0 {
            return; // Everything happens when the clock rises.
        }
        if self.word.is_some() {
            self.sent += 1;
            return;
        }
        self.received = self.received << 1 | (now & EEPROM_IN != 0) as u32;
        self.count += 1;
        const READ: u32 = 0b110;
        if self.count == 9 && self.received >> 6 == READ {
            self.word = Some(eeprom[(self.received & 0x3F) as usize]);
        }
    }

    /// The wire on which the EEPROM answers. First comes a zero, then the word's highest bit.
    fn output(&self) -> bool {
        match (self.word, self.sent) {
            (Some(word), 1..=16) => word >> (16 - self.sent) & 1 != 0,
            (Some(_), 0) => false,
            _ => true,
        }
    }
}

/// The frame that is being put together.
#[derive(Default)]
struct Sending {
    frame: Vec<u8>,
    /// Whether to add checksums, and to cut the frame up
    checksums: bool,
    segments: bool,
    /// From the last description of a frame's headers: the most data in a segment
    most_data: usize,
}

impl E1000e {
    pub fn new(model: Model, mac: [u8; 6], cable: Arc<Cable>, waker: Waker) -> Self {
        let id = if model == Model::I82574 { 0x10D3 } else { 0x100E };
        let mut config = ConfigSpace::new(0x8086, id, 0x02_0000);
        config.set_writable(0x04, &0x0406u16.to_le_bytes()); // Memory, bus master, INTx disable
        config.set(0x06, &0x0010u16.to_le_bytes()); // Status: has capability list
        config.set_writable(0x10, &(!(WINDOW_SIZE - 1)).to_le_bytes());
        config.set(0x2C, &0x8086u16.to_le_bytes());
        config.set(0x34, &[POWER_CAP as u8]);
        config.set_writable(0x3C, &[0xFF]);
        config.set(0x3D, &[1]); // Interrupt line A
        config.set(POWER_CAP, &[0x01, 0, 0x22, 0xC8]);
        config.set_writable(POWER_CAP + 4, &[0x03, 0x1F]);
        match model {
            Model::I82574 => {
                config.set(POWER_CAP + 1, &[MSI_CAP as u8]);
                config.add_msi(MSI_CAP, EXPRESS_CAP as u8);
                config.set(EXPRESS_CAP, &[0x10, 0, 0x91, 0]); // PCI Express, built into the board
                config.set(EXPRESS_CAP + 4, &0x8000u32.to_le_bytes());
                config.set_writable(EXPRESS_CAP + 8, &[0xFF, 0x7F]);
                config.set(EXPRESS_CAP + 12, &0x11u32.to_le_bytes()); // One lane, 2.5 GT/s
                config.set(EXPRESS_CAP + 18, &0x11u16.to_le_bytes());
            }
            Model::I82540 => {
                config.set(0x2E, &0x001Eu16.to_le_bytes()); // PRO/1000 MT Desktop Adapter
                config.set_writable(0x04, &0x0407u16.to_le_bytes()); // Ports too
                config.set(PORTS_BAR, &[1]);
                // A BIOS needs to see the size in all bits.
                config.set_writable(PORTS_BAR, &[0xC0, 0xFF, 0xFF, 0xFF]);
            }
        }

        let mut card = Self {
            model,
            config,
            registers: vec![0; (WINDOW_SIZE / 4) as usize],
            eeprom: eeprom(mac, id),
            eeprom_wires: EepromWires::default(),
            selected: 0,
            phy: [[0; 32]; 8],
            phy_page: 0,
            is_linked: cable.is_plugged(),
            cable,
            alarm: Alarm::new(waker.clone()),
            waker,
            sending: Default::default(),
            has_interrupt: false,
            line_held: None,
            answer_due: None,
        };
        card.reset();
        card.reset_phy();
        card
    }

    /// The message to send for an interrupt, if the driver has chosen that way.
    fn msi(&self) -> Option<Msi> {
        (self.model == Model::I82574).then(|| self.config.msi(MSI_CAP)).flatten()
    }

    fn get(&self, register: u32) -> u32 {
        self.registers[(register / 4) as usize]
    }

    fn set(&mut self, register: u32, val: u32) {
        self.registers[(register / 4) as usize] = val;
    }

    fn reset(&mut self) {
        self.registers.fill(0);
        self.sending = Default::default();
        self.has_interrupt = false;
        (self.line_held, self.answer_due) = (None, None);
        self.eeprom_wires = EepromWires::default();
        self.set(EEPROM_CONTROL, self.eeprom_state());
        self.set(PACKET_BUFFER, 0x0014_0014); // Half of the memory for each direction
        // The card loads its address from the EEPROM.
        let word = |at: usize| self.eeprom[at] as u32;
        let (low, high) = (word(0) | word(1) << 16, word(2) | 1 << 31);
        self.set(ADDRESSES, low);
        self.set(ADDRESSES + 4, high);
    }

    /// What the register for the EEPROM always tells
    fn eeprom_state(&self) -> u32 {
        EEPROM_PRESENT | if self.model == Model::I82574 { EEPROM_LOADED } else { 0 }
    }

    fn reset_phy(&mut self) {
        self.phy = [[0; 32]; 8];
        self.phy_page = 0;
        let page = &mut self.phy[0];
        page[PHY_CONTROL] = 0x1140; // Finds out the speed, 1000 Mbit/s
        // Who made it, and which one it is
        (page[2], page[3]) = (0x0141, if self.model == Model::I82574 { 0x0CB1 } else { 0x0C20 });
        page[4] = 0x0DE1; // What it can do, and what the other side can
        page[9] = 0x0300;
        page[15] = 0x3000;
        page[16] = 0x0360;
        page[20] = 0x0D60;
        self.show_link();
    }

    /// Tells through the chip that drives the cable what is at its other end.
    fn show_link(&mut self) {
        let page = &mut self.phy[0];
        (page[1], page[5], page[6], page[10], page[17]) = match self.is_linked {
            true => (0x796D, 0xCDE1, 0x000F, 0x7C00, 0xAC00),
            false => (0x7949, 0, 0, 0, 0),
        };
    }

    /// Lets the driver know if the cable was plugged in or unplugged.
    fn check_link(&mut self) {
        let is_linked = self.cable.is_plugged();
        if is_linked != self.is_linked {
            self.is_linked = is_linked;
            self.show_link();
            self.raise(CAUSE_LINK);
        }
    }

    /// Notes reasons for an interrupt, and sends it if the driver wants to know one of them.
    fn raise(&mut self, causes: u32) {
        let causes = self.get(CAUSE) | causes;
        self.set(CAUSE, causes);
        self.has_interrupt |= causes & self.get(MASK_SET) != 0;
    }

    fn has_wanted_cause(&self) -> bool {
        self.get(CAUSE) & self.get(MASK_SET) != 0
    }

    /// Keeps the line low for a moment.
    fn hold_line(&mut self) {
        self.answer_due = None;
        self.line_held = Some(Instant::now() + LINE_DELAY);
        self.waker.wake();
    }

    /// Lets go of the line in time, and looks whether the driver answers.
    fn check_line(&mut self) {
        if self.msi().is_some() || !self.has_wanted_cause() {
            (self.line_held, self.answer_due) = (None, None);
            return;
        }
        let now = clock::now();
        match (self.line_held, self.answer_due) {
            (Some(end), _) if Instant::now() < end => return self.waker.wake(),
            (None, Some(due)) if now >= due => return self.hold_line(),
            (None, Some(_)) => return,
            _ => self.line_held = None,
        }
        self.answer_due = Some(now + LONGEST_WAIT);
        self.alarm.set(now + LONGEST_WAIT);
    }

    /// Reading the reasons also forgets them.
    fn take_causes(&mut self) -> u32 {
        self.answer_due = None;
        let (causes, mask) = (self.get(CAUSE), self.get(MASK_SET));
        if self.model == Model::I82540 {
            self.set(CAUSE, 0);
            return causes;
        }
        let is_asserted = causes & mask != 0;
        if is_asserted || mask == 0 {
            self.set(CAUSE, 0);
        }
        if !is_asserted {
            return causes;
        }
        if self.get(EXTENDED_CONTROL) & EXTENDED_AUTO_MASK != 0 {
            self.set(MASK_SET, mask & !self.get(AUTO_MASK));
        }
        causes | CAUSE_ASSERTED
    }

    fn read_register(&mut self, register: u32) -> u32 {
        match register {
            STATUS => {
                let link = if self.is_linked { STATUS_LINK_UP } else { 0 };
                let may_access = self.get(CONTROL) & CONTROL_NO_MASTER == 0;
                STATUS_FIXED | link | if may_access { STATUS_MASTER } else { 0 }
            }
            CAUSE => self.take_causes(),
            EEPROM_CONTROL => {
                let output = if self.eeprom_wires.output() { EEPROM_OUT } else { 0 };
                self.get(EEPROM_CONTROL) & !EEPROM_OUT | output
            }
            CAUSE_SET | MASK_CLEAR => 0,
            SEMAPHORE => {
                // Whoever reads it first owns it.
                let val = self.get(SEMAPHORE);
                self.set(SEMAPHORE, val | 1);
                val
            }
            FIRMWARE_SEMAPHORE => 0,
            _ if COUNTERS.contains(&register) => 0,
            _ => self.get(register),
        }
    }

    fn write_register(&mut self, register: u32, val: u32) {
        match register {
            CONTROL => {
                if val & CONTROL_PHY_RESET != 0 {
                    self.reset_phy();
                }
                if val & CONTROL_RESET != 0 {
                    return self.reset();
                }
                let before = self.get(CONTROL);
                self.set(CONTROL, val & !CONTROL_PHY_RESET);
                if val & !before & CONTROL_LINK_UP != 0 {
                    self.raise(CAUSE_LINK);
                }
            }
            STATUS | FIRMWARE_SEMAPHORE => {}
            EEPROM_CONTROL => {
                let granted = if val & EEPROM_REQUEST != 0 { EEPROM_GRANTED } else { 0 };
                self.eeprom_wires.change(self.get(EEPROM_CONTROL), val, &self.eeprom);
                let fixed = EEPROM_GRANTED | EEPROM_PRESENT | EEPROM_LOADED;
                self.set(EEPROM_CONTROL, val & !fixed | self.eeprom_state() | granted);
            }
            EEPROM_READ => {
                const START: u32 = 1 << 0;
                let (done, shift) = match self.model {
                    Model::I82574 => (1 << 1, 2),
                    Model::I82540 => (1 << 4, 8),
                };
                let at = val >> shift & (0xFFFF >> shift);
                let word = self.eeprom.get(at as usize).copied().unwrap_or(0xFFFF);
                let is_read = val & START != 0;
                let answer = (word as u32) << 16 | at << shift | done;
                self.set(register, if is_read { answer } else { val });
            }
            EXTENDED_CONTROL => self.set(register, val & !EXTENDED_EEPROM_RESET),
            PHY_ACCESS => {
                let result = self.access_phy(val);
                self.set(register, result);
            }
            CAUSE => {
                let left = self.get(CAUSE) & !val;
                self.set(CAUSE, left);
            }
            CAUSE_SET => self.raise(val & !CAUSE_ASSERTED),
            MASK_SET => {
                let was_pulled = self.has_wanted_cause();
                let mask = self.get(MASK_SET) | val;
                self.set(MASK_SET, mask);
                self.raise(0);
                if !was_pulled && self.has_wanted_cause() && self.msi().is_none() {
                    self.hold_line();
                }
            }
            MASK_CLEAR => {
                let mask = self.get(MASK_SET) & !val;
                self.set(MASK_SET, mask);
            }
            _ => {
                self.set(register, val);
                const RECEIVE_TAIL: u32 = RECEIVE_RING + RING_TAIL;
                let has_work = [RECEIVE_TAIL, RECEIVE_CONTROL, TRANSMIT_CONTROL];
                let is_tail = TRANSMIT_RINGS.iter().any(|ring| ring + RING_TAIL == register);
                if is_tail || has_work.contains(&register) {
                    self.waker.wake();
                }
            }
        }
    }

    /// Reads or writes a register of the chip that drives the cable.
    fn access_phy(&mut self, request: u32) -> u32 {
        const WRITE: u32 = 1;
        const READ: u32 = 2;
        const READY: u32 = 1 << 28;
        const WANTS_INTERRUPT: u32 = 1 << 29;
        const FAILED: u32 = 1 << 30;
        let register = (request >> 16 & 31) as usize;
        // These are the same on every page.
        let page = if register == PHY_PAGE { 0 } else { self.phy_page };
        let mut result = request | READY;
        if request >> 21 & 31 != PHY_ADDRESS {
            result |= FAILED;
        } else if request >> 26 & 3 == READ {
            result = result & !0xFFFF | self.phy[page][register] as u32;
        } else if request >> 26 & 3 == WRITE {
            let val = request as u16;
            match (page, register) {
                (_, PHY_PAGE) => {
                    self.phy_page = (val & 7) as usize;
                    self.phy[0][PHY_PAGE] = val;
                }
                (0, PHY_CONTROL) => {
                    if val & PHY_RESET != 0 {
                        self.reset_phy();
                    } else {
                        self.phy[0][PHY_CONTROL] = val & !PHY_RESTART;
                    }
                    if val & (PHY_RESET | PHY_RESTART) != 0 && self.is_linked {
                        self.raise(CAUSE_LINK);
                    }
                }
                // What it is and what it found
                (0, 1 | 2 | 3 | 5 | 6 | 10 | 15 | 17) => {}
                _ => self.phy[page][register] = val,
            }
        }
        if request & WANTS_INTERRUPT != 0 {
            const CAUSE_PHY_ACCESS: u32 = 1 << 9;
            self.raise(CAUSE_PHY_ACCESS);
        }
        result
    }

    /// The address and the number of descriptors of a ring, if it makes sense.
    fn ring(&self, ring: u32, mem: &GuestMemory) -> Option<(u64, u32)> {
        let low = self.get(ring + RING_LOW) & !0xF;
        let base = (self.get(ring + RING_HIGH) as u64) << 32 | low as u64;
        let size = self.get(ring + RING_SIZE) & 0xF_FF80;
        (size > 0 && mem.contains(base, size as u64)).then_some((base, size / DESCRIPTOR_SIZE))
    }

    fn transmit(&mut self, mem: &GuestMemory) {
        if self.get(TRANSMIT_CONTROL) & TRANSMIT_ON == 0 {
            return;
        }
        let count = if self.model == Model::I82574 { 2 } else { 1 };
        (0..count).for_each(|queue| self.transmit_queue(queue, mem));
    }

    fn transmit_queue(&mut self, queue: usize, mem: &GuestMemory) {
        let ring = TRANSMIT_RINGS[queue];
        let Some((base, count)) = self.ring(ring, mem) else { return };
        let tail = self.get(ring + RING_TAIL) & 0xFFFF;
        let mut head = self.get(ring + RING_HEAD) & 0xFFFF;
        if head >= count || tail >= count || head == tail {
            return;
        }
        let mut causes = CAUSE_ALL_SENT;
        while head != tail {
            let at = (base + (head * DESCRIPTOR_SIZE) as u64) as usize;
            let address = mem.read_u64(at).unwrap_or(0);
            let (command, options) = (mem.read_u32(at + 8), mem.read_u32(at + 12));
            self.take_descriptor(queue, address, command, options, mem);
            if command & SEND_REPORT != 0 {
                mem.write_u32(at + 12, options | SEND_DONE);
                causes |= CAUSE_SENT;
            }
            head = (head + 1) % count;
        }
        self.set(ring + RING_HEAD, head);
        self.raise(causes);
    }

    /// Handles a part of a frame, or the description of what to do with the next ones.
    fn take_descriptor(
        &mut self,
        queue: usize,
        address: u64,
        command: u32,
        options: u32,
        mem: &GuestMemory,
    ) {
        let sending = &mut self.sending[queue];
        let is_extended = command & SEND_EXTENDED != 0;
        if is_extended && command >> 20 & 0xF == 0 {
            sending.most_data = (options >> 16) as usize;
            return;
        }
        let len = if is_extended { command & 0xF_FFFF } else { command & 0xFFFF } as usize;
        if sending.frame.is_empty() {
            const ADD_CHECKSUMS: u32 = 3 << 8;
            const OLD_ADD_CHECKSUM: u32 = 1 << 26;
            sending.segments = is_extended && command & SEND_SEGMENTS != 0;
            sending.checksums = match is_extended {
                true => options & ADD_CHECKSUMS != 0,
                false => command & OLD_ADD_CHECKSUM != 0,
            };
        }
        let start = sending.frame.len();
        if start + len <= LONGEST_FRAME && mem.contains(address, len as u64) {
            sending.frame.resize(start + len, 0);
            mem.read_bytes(address as usize, &mut sending.frame[start..]);
        }
        if command & SEND_LAST == 0 {
            return;
        }
        let mut frame = std::mem::take(&mut sending.frame);
        let Some(network) = self.cable.network() else { return };
        if frame.len() < 14 {
            return;
        }
        if sending.segments || sending.checksums {
            if network.finishes_frames() {
                offload::fill_in_size(&mut frame);
            } else {
                let most_data = sending.segments.then_some(sending.most_data);
                return offload::finish(frame, most_data, |frame| network.receive(frame));
            }
        }
        network.receive(frame);
    }

    /// Hands waiting frames to the driver as long as it has room.
    fn receive(&mut self, mem: &GuestMemory) {
        let control = self.get(RECEIVE_CONTROL);
        if control & RECEIVE_ON == 0 {
            return;
        }
        let Some((base, count)) = self.ring(RECEIVE_RING, mem) else { return };
        let tail = self.get(RECEIVE_RING + RING_TAIL) & 0xFFFF;
        let mut head = self.get(RECEIVE_RING + RING_HEAD) & 0xFFFF;
        if head >= count || tail >= count {
            return;
        }
        let buffer = match (control >> 25 & 1, control >> 16 & 3) {
            (0, size) => 2048 >> size,
            (_, 0) => 2048,
            (_, size) => 32768usize >> size,
        };
        let mut has_received = false;
        while head != tail {
            // A frame can take several buffers.
            let room = (tail + count - head) % count;
            let Some(mut frame) = self.cable.take() else { break };
            if !self.wants(&frame) {
                continue;
            }
            frame.resize(frame.len().max(SHORTEST_FRAME), 0);
            if control & RECEIVE_NO_CHECKSUM == 0 {
                frame.extend([0; 4]); // The driver removes it unseen.
            }
            if frame.len().div_ceil(buffer) > room as usize {
                break; // Lost, as on a real card
            }
            let parts = frame.len().div_ceil(buffer);
            for (i, part) in frame.chunks(buffer).enumerate() {
                let at = (base + (head * DESCRIPTOR_SIZE) as u64) as usize;
                let address = mem.read_u64(at).unwrap_or(0);
                if mem.contains(address, part.len() as u64) {
                    mem.write_bytes(address as usize, part);
                }
                let is_last = i + 1 == parts;
                let status = if is_last { RECEIVED } else { 1 };
                let len = part.len() as u32;
                let filter = self.get(RECEIVE_FILTER);
                if self.model == Model::I82574 && filter & FILTER_EXTENDED != 0 {
                    // The status tells that it is done, so it comes last.
                    mem.write_u64(at, 0);
                    mem.write_u32(at + 12, len);
                    mem.write_u32(at + 8, status);
                } else {
                    mem.write_u32(at + 8, len);
                    mem.write_u32(at + 12, status);
                }
                head = (head + 1) % count;
            }
            has_received = true;
        }
        self.set(RECEIVE_RING + RING_HEAD, head);
        if has_received {
            self.raise(CAUSE_RECEIVED);
        }
    }

    /// Whether the driver has asked for frames to this address.
    fn wants(&self, frame: &[u8]) -> bool {
        let control = self.get(RECEIVE_CONTROL);
        if frame.len() < 14 {
            return false;
        }
        if control & RECEIVE_ALL != 0 {
            return true;
        }
        let low = u32::from_le_bytes(frame[..4].try_into().unwrap());
        let high = u16::from_le_bytes([frame[4], frame[5]]) as u32;
        if frame[..6] == [0xFF; 6] {
            return control & RECEIVE_BROADCAST != 0;
        }
        let is_known = (0..16).any(|i| {
            let known = ADDRESSES + i * 8;
            let known_high = self.get(known + 4);
            known_high >> 31 == 1 && (self.get(known), known_high & 0xFFFF) == (low, high)
        });
        if is_known || frame[0] & 1 == 0 {
            return is_known;
        }
        // Twelve bits of the address choose one of the table's.
        let shift = [4, 3, 2, 0][(control >> 12 & 3) as usize];
        let hash = high >> shift & 0xFFF;
        control & RECEIVE_ALL_MULTICAST != 0
            || self.get(MULTICAST_TABLE + (hash >> 5) * 4) >> (hash & 31) & 1 != 0
    }
}

/// The card's settings: its address, a few features, and a sum that proves them right.
fn eeprom(mac: [u8; 6], id: u16) -> [u16; EEPROM_WORDS] {
    const SUM: u16 = 0xBABA;
    let mut words = [0u16; EEPROM_WORDS];
    for (word, pair) in words.iter_mut().zip(mac.chunks(2)) {
        *word = u16::from_le_bytes([pair[0], pair[1]]);
    }
    words[0x03] = 0x0420;
    words[0x05] = 0x2010; // Version
    words[0x0A] = 0x026B;
    words[0x0C] = 0x8086;
    words[0x0D] = id;
    words[0x0F] = 0x8058;
    let sum = words.iter().fold(0u16, |sum, &word| sum.wrapping_add(word));
    words[EEPROM_WORDS - 1] = SUM.wrapping_sub(sum);
    words
}

impl Drop for E1000e {
    fn drop(&mut self) {
        self.cable.disconnect();
    }
}

impl PciDevice for E1000e {
    fn config(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn window_size(&self) -> u32 {
        WINDOW_SIZE
    }

    fn set_window(&mut self, address: u32) {
        self.config.set(0x10, &address.to_le_bytes());
    }

    fn window(&self) -> Option<u32> {
        ((self.config.read_u16(0x04) & 2) != 0).then(|| self.config.read_u32(0x10))
    }

    fn read(&mut self, offset: u32, size: u8) -> u64 {
        let register = offset & !3;
        let mut val = self.read_register(register) as u64;
        if size == 8 && register + 4 < WINDOW_SIZE {
            val |= (self.read_register(register + 4) as u64) << 32;
        }
        val >> ((offset & 3) * 8)
    }

    fn write(&mut self, offset: u32, size: u8, val: u64, _mem: &GuestMemory) {
        let register = offset & !3;
        self.write_register(register, val as u32);
        if size == 8 && register + 4 < WINDOW_SIZE {
            self.write_register(register + 4, (val >> 32) as u32);
        }
    }

    fn poll(&mut self, mem: &GuestMemory) {
        self.check_link();
        self.transmit(mem);
        self.receive(mem);
        self.check_line();
    }

    fn take_msi(&mut self) -> Option<Msi> {
        std::mem::take(&mut self.has_interrupt).then(|| self.msi()).flatten()
    }

    fn pulls_line(&self) -> bool {
        self.has_wanted_cause()
            && self.line_held.is_none()
            && self.msi().is_none()
            && self.config.read_u16(0x04) & COMMAND_NO_LINE == 0
    }

    fn ports(&self) -> Option<u16> {
        let is_on = self.config.read_u16(0x04) & COMMAND_PORTS != 0;
        (self.model == Model::I82540 && is_on).then(|| self.config.read_u16(PORTS_BAR) & !0x3F)
    }

    fn set_ports(&mut self, first: u16) {
        if self.model == Model::I82540 {
            self.config.set(PORTS_BAR, &(first | 1).to_le_bytes());
        }
    }

    /// The first port chooses a register, and the other leads to it.
    fn read_port(&mut self, offset: u32, _size: u8) -> u32 {
        match offset {
            0 => self.selected,
            4 if self.selected < WINDOW_SIZE => self.read_register(self.selected & !3),
            _ => 0,
        }
    }

    fn write_port(&mut self, offset: u32, _size: u8, val: u32, _mem: &GuestMemory) {
        match offset {
            0 => self.selected = val,
            4 if self.selected < WINDOW_SIZE => self.write_register(self.selected & !3, val),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio_net::Network;
    use std::sync::Mutex;

    const MAC: [u8; 6] = [2, 1, 2, 3, 4, 5];

    #[derive(Default)]
    struct Heard(Mutex<Vec<Vec<u8>>>);

    impl Network for Heard {
        fn receive(&self, frame: Vec<u8>) {
            self.0.lock().unwrap().push(frame);
        }
        fn disconnect(&self) {}
    }

    fn card_of(model: Model) -> (E1000e, Arc<Cable>, Arc<Heard>, GuestMemory) {
        let waker = || Waker::new(&Arc::default(), 0);
        let (cable, heard) = (Cable::new(waker()), Arc::new(Heard::default()));
        cable.connect(Some(heard.clone()));
        let card = E1000e::new(model, MAC, Arc::clone(&cable), waker());
        (card, cable, heard, GuestMemory::for_tests(0x10000))
    }

    fn card() -> (E1000e, Arc<Cable>, Arc<Heard>, GuestMemory) {
        card_of(Model::I82574)
    }

    #[test]
    fn the_old_card_is_read_bit_by_bit_and_pulls_its_line() {
        let (mut card, ..) = card_of(Model::I82540);
        let mut read = |address: u32| {
            card.write_register(EEPROM_CONTROL, EEPROM_REQUEST);
            card.write_register(EEPROM_CONTROL, EEPROM_REQUEST | EEPROM_SELECT);
            let mut clock = |bit: bool| {
                let wires = EEPROM_REQUEST | EEPROM_SELECT | if bit { EEPROM_IN } else { 0 };
                card.write_register(EEPROM_CONTROL, wires);
                card.write_register(EEPROM_CONTROL, wires | EEPROM_CLOCK);
                let output = card.read_register(EEPROM_CONTROL) & EEPROM_OUT != 0;
                card.write_register(EEPROM_CONTROL, wires);
                output
            };
            (0..9).rev().for_each(|bit| {
                clock((0b110 << 6 | address) >> bit & 1 != 0);
            });
            (0..16).fold(0u16, |word, _| word << 1 | clock(false) as u16)
        };
        assert_eq!([read(0), read(1), read(2), read(13)], [0x0102, 0x0302, 0x0504, 0x100E]);

        assert!(!card.pulls_line());
        let mem = GuestMemory::for_tests(0x1000);
        card.write_port(0, 4, MASK_SET, &mem);
        card.write_port(4, 4, CAUSE_LINK, &mem);
        card.write_register(CAUSE_SET, CAUSE_LINK);
        assert!(card.pulls_line());
        assert_eq!(card.read_register(CAUSE), CAUSE_LINK);
        assert!(!card.pulls_line());
    }

    #[test]
    fn a_waiting_interrupt_comes_after_the_driver_has_noted_that_it_may() {
        let (mut card, _, _, mem) = card_of(Model::I82540);
        let pulls_soon = |card: &mut E1000e| {
            (0..1000).any(|_| {
                std::thread::sleep(LINE_DELAY);
                card.poll(&mem);
                card.pulls_line()
            })
        };
        card.write_register(CAUSE_SET, CAUSE_LINK);
        card.write_register(MASK_SET, CAUSE_LINK);
        assert!(!card.pulls_line());
        assert!(pulls_soon(&mut card));

        // Without an answer the line goes low for a moment.
        std::thread::sleep(LONGEST_WAIT);
        card.poll(&mem);
        assert!(!card.pulls_line());
        assert!(pulls_soon(&mut card));

        assert_eq!(card.read_register(CAUSE), CAUSE_LINK);
        std::thread::sleep(LONGEST_WAIT);
        card.poll(&mem);
        assert!(!card.pulls_line());
        // One that comes later is not held up.
        card.write_register(CAUSE_SET, CAUSE_LINK);
        assert!(card.pulls_line());
    }

    #[test]
    fn a_bios_sees_how_many_ports_the_old_card_has() {
        let (mut card, ..) = card_of(Model::I82540);
        (0..4).for_each(|i| card.config().write_byte(PORTS_BAR + i, 0xFF));
        assert_eq!(card.config().read_u32(PORTS_BAR), !0x3F | 1);
    }

    #[test]
    fn the_eeprom_has_the_address_and_the_right_sum() {
        let (mut card, ..) = card();
        let mut words = (0..64).map(|at| {
            card.write_register(EEPROM_READ, at << 2 | 1);
            (card.read_register(EEPROM_READ) >> 16) as u16
        });
        let words: Vec<_> = words.by_ref().collect();
        assert_eq!(words[..3], [0x0102, 0x0302, 0x0504]);
        assert_eq!(words.iter().fold(0u16, |sum, &word| sum.wrapping_add(word)), 0xBABA);
        // Read register 2 of the chip at address 1.
        card.write_register(PHY_ACCESS, 2 << 26 | 1 << 21 | 2 << 16);
        assert_eq!(card.read_register(PHY_ACCESS) & 0x1000_FFFF, 0x1000_0141);
    }

    #[test]
    fn frames_go_out_in_parts() {
        let (mut card, _, heard, mem) = card();
        mem.write_bytes(0x4000, &[7; 100]);
        for (i, (address, command)) in
            [(0x4000, SEND_EXTENDED | 1 << 20 | 40), (0x4028, 60 | SEND_LAST | SEND_REPORT)]
                .into_iter()
                .enumerate()
        {
            mem.write_u64(0x1000 + i * 16, address);
            mem.write_u32(0x1008 + i * 16, command);
        }
        for (register, val) in [
            (TRANSMIT_RINGS[0], 0x1000),
            (TRANSMIT_RINGS[0] + RING_SIZE, 128),
            (TRANSMIT_RINGS[0] + RING_TAIL, 2),
            (TRANSMIT_CONTROL, TRANSMIT_ON),
            (MASK_SET, CAUSE_SENT),
        ] {
            card.write_register(register, val);
        }
        card.poll(&mem);
        assert_eq!(*heard.0.lock().unwrap(), [vec![7; 100]]);
        assert_eq!((mem.read_u32(0x100C), mem.read_u32(0x101C)), (0, SEND_DONE));
        assert!(card.has_interrupt);
        assert_eq!(card.read_register(CAUSE), CAUSE_ASSERTED | CAUSE_SENT | CAUSE_ALL_SENT);
        assert_eq!(card.read_register(CAUSE), 0);
    }

    #[test]
    fn both_queues_send_without_mixing_their_frames() {
        let send = |model| {
            let (mut card, _, heard, mem) = card_of(model);
            mem.write_bytes(0x4000, &[7; 40]);
            mem.write_bytes(0x5000, &[8; 50]);
            card.write_register(TRANSMIT_CONTROL, TRANSMIT_ON);
            // The first queue has only half a frame when the second one sends a whole one.
            for (ring, base, address, command) in [
                (TRANSMIT_RINGS[0], 0x1000, 0x4000, 20),
                (TRANSMIT_RINGS[1], 0x2000, 0x5000, 50 | SEND_LAST | SEND_REPORT),
            ] {
                mem.write_u64(base, address);
                mem.write_u32(base + 8, command);
                card.write_register(ring, base as u32);
                card.write_register(ring + RING_SIZE, 128);
                card.write_register(ring + RING_TAIL, 1);
            }
            card.poll(&mem);
            mem.write_u64(0x1010, 0x4014);
            mem.write_u32(0x1018, 20 | SEND_LAST);
            card.write_register(TRANSMIT_RINGS[0] + RING_TAIL, 2);
            card.poll(&mem);
            let second_head = card.read_register(TRANSMIT_RINGS[1] + RING_HEAD);
            let frames = heard.0.lock().unwrap().clone();
            (frames, second_head, mem.read_u32(0x200C))
        };
        assert_eq!(send(Model::I82574), (vec![vec![8; 50], vec![7; 40]], 1, SEND_DONE));
        assert_eq!(send(Model::I82540), (vec![vec![7; 40]], 0, 0));
    }

    #[test]
    fn the_driver_hears_about_an_unplugged_cable() {
        let (mut card, cable, _, mem) = card();
        let link = |card: &mut E1000e| {
            card.write_register(PHY_ACCESS, 2 << 26 | 1 << 21 | 1 << 16);
            let phy = card.read_register(PHY_ACCESS) & 1 << 2 != 0;
            (card.read_register(STATUS) & STATUS_LINK_UP != 0, phy)
        };
        card.write_register(MASK_SET, CAUSE_LINK);
        card.poll(&mem);
        assert_eq!((link(&mut card), card.has_interrupt), ((true, true), false));
        cable.reconnect(None);
        card.poll(&mem);
        assert_eq!((link(&mut card), card.has_interrupt), ((false, false), true));
        assert_eq!(card.read_register(CAUSE), CAUSE_ASSERTED | CAUSE_LINK);
    }

    #[test]
    fn frames_come_in_for_the_right_address() {
        let (mut card, cable, _, mem) = card();
        for i in 0..8 {
            mem.write_u64(0x1000 + i * 16, 0x4000 + i as u64 * 0x800);
        }
        for (register, val) in [
            (RECEIVE_RING, 0x1000),
            (RECEIVE_RING + RING_SIZE, 128),
            (RECEIVE_RING + RING_TAIL, 7),
            (RECEIVE_FILTER, FILTER_EXTENDED),
            (RECEIVE_CONTROL, RECEIVE_ON | RECEIVE_NO_CHECKSUM),
        ] {
            card.write_register(register, val);
        }
        cable.send(vec![6; 80], None); // For somebody else
        cable.send([&MAC[..], &[9; 74]].concat(), None);
        card.poll(&mem);
        assert_eq!(card.read_register(RECEIVE_RING + RING_HEAD), 1);
        assert_eq!((mem.read_u32(0x1008), mem.read_u32(0x100C)), (RECEIVED, 80));
        assert_eq!(mem.read_u32(0x4008), 0x0909_0909);
    }
}
