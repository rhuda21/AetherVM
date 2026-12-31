//! AMD's Ethernet card PCnet-PCI II (Am79C970A) from 1995. Windows has a driver for it from 95 to
//! XP, and Linux still does.
//!
//! Its registers are chosen by number with one port and reached with another. The numbered ones
//! come in two groups, "CSR" for the network and "BCR" for the bus.

use crate::clock;
use super::pci::{ConfigSpace, Msi, PciDevice};
use super::virtio_net::Cable;
use crate::memory::GuestMemory;
use crate::network::offload;
use crate::wake::{Alarm, Waker};
use std::sync::Arc;
use std::time::Duration;

const COMMAND: usize = 0x04;
const COMMAND_PORTS: u16 = 1;
const COMMAND_MEMORY: u16 = 2;
const PORTS_BAR: usize = 0x10;
const MEMORY_BAR: usize = 0x14;
const PORTS: u32 = 32;

// Ports. The card can be switched to 32-bit access, which spreads the last ones.
const DATA: u32 = 0x10;
const NARROW: [u32; 4] = [DATA, 0x12, 0x14, 0x16];
const WIDE: [u32; 4] = [DATA, 0x14, 0x18, 0x1C];

// Network registers
const STATE: usize = 0;
const START_LIST: usize = 1;
const MASKS: usize = 3;
const FEATURES: usize = 4;
const MORE_FEATURES: usize = 5;
const FILTER: usize = 8;
const ADDRESS: usize = 12;
const MODE: usize = 15;
const RECEIVE_RING: usize = 24;
const SEND_RING: usize = 30;
const STYLE_COPY: usize = 58;
const RECEIVE_COUNT: usize = 76;
const SEND_COUNT: usize = 78;
const IDENTITY: usize = 88;
const MISSED: usize = 112;

const STATE_INIT: u16 = 1 << 0;
const STATE_START: u16 = 1 << 1;
const STATE_STOP: u16 = 1 << 2;
const STATE_SEND_NOW: u16 = 1 << 3;
const STATE_SENDS: u16 = 1 << 4;
const STATE_RECEIVES: u16 = 1 << 5;
const STATE_INTERRUPTS: u16 = 1 << 6;
const STATE_HAS_INTERRUPT: u16 = 1 << 7;
const STATE_IS_READY: u16 = 1 << 8;
const STATE_SENT: u16 = 1 << 9;
const STATE_RECEIVED: u16 = 1 << 10;
const STATE_MISSED: u16 = 1 << 12;
/// These are cleared by writing 1.
const STATE_EVENTS: u16 = 0x7F00;
/// Those that can interrupt, unless masked
const STATE_CAUSES: u16 = 0x5F00;
const STATE_ERRORS: u16 = 0x7800;
const STATE_ERROR: u16 = 1 << 15;

const FEATURES_DEFAULT: u16 = 0x0115;
/// The driver asks for an interrupt itself, and whether that was the reason of one.
const FEATURES_ASK: u16 = 1 << 7;
const FEATURES_ASKED: u16 = 1 << 6;
/// Cleared by writing 1
const FEATURES_EVENTS: u16 = FEATURES_ASKED | 0x022A;

const PAUSED: u16 = 1 << 0;
/// Tell about sent frames only if they ask for it
const TELL_LAST: u16 = 1 << 14;
const TELL_NONE: u16 = 1 << 15;

const MODE_NO_RECEIVING: u16 = 1 << 0;
const MODE_NO_SENDING: u16 = 1 << 1;
const MODE_LOOP: u16 = 1 << 2;
const MODE_NO_OWN: u16 = 1 << 13;
const MODE_NO_BROADCAST: u16 = 1 << 14;
const MODE_ALL: u16 = 1 << 15;

// Bus registers
const LIGHTS: std::ops::RangeInclusive<usize> = 4..=7;
const LIGHT_IS_ON: u16 = 1 << 15;
const LIGHT_LINK: u16 = 1 << 6;
const WIDTH: usize = 18;
const WIDTH_WIDE: u16 = 1 << 7;
const STYLE: usize = 20;

// The status in an entry of a ring
const IS_CARDS: u16 = 1 << 15;
const FIRST: u16 = 1 << 9;
const LAST: u16 = 1 << 8;
const WANTS_TELLING: u16 = 1 << 12;

const SHORTEST_FRAME: usize = 60;
const LONGEST_FRAME: usize = 1518;
/// How long to wait if the driver has no room for a frame. It does not tell when it has again.
const WAIT: Duration = Duration::from_millis(1);

/// An entry of a ring: a buffer, and what to do with it.
struct Entry {
    at: usize,
    address: u64,
    size: usize,
    status: u16,
}

pub struct Pcnet {
    config: ConfigSpace,
    address: [u8; 6],
    network: [u16; 128],
    bus: [u16; 32],
    selected: usize,
    /// The next entries of the rings
    receive_at: usize,
    send_at: usize,
    /// The frame that is being put together
    frame: Vec<u8>,
    /// A frame that the driver had no room for
    waiting: Option<Vec<u8>>,
    /// Frames that the card sends to itself
    looped: Vec<Vec<u8>>,
    cable: Arc<Cable>,
    waker: Waker,
    alarm: Alarm,
}

impl Pcnet {
    pub fn new(mac: [u8; 6], cable: Arc<Cable>, waker: Waker) -> Self {
        let mut config = ConfigSpace::new(0x1022, 0x2000, 0x02_0000);
        config.set_writable(COMMAND, &0x0147u16.to_le_bytes());
        config.set(0x06, &0x0280u16.to_le_bytes());
        config.set(0x08, &[0x10]); // The revision tells the models apart.
        config.set(PORTS_BAR, &[1]);
        let mask = [!(PORTS as u8 - 1), 0xFF, 0xFF, 0xFF];
        config.set_writable(PORTS_BAR, &mask);
        config.set_writable(MEMORY_BAR, &mask);
        config.set_writable(0x3C, &[0xFF]);
        config.set(0x3D, &[1, 6, 0xFF]); // Interrupt line A, and how long it needs the bus
        let mut card = Self {
            config,
            address: mac,
            network: [0; 128],
            bus: [0; 32],
            selected: 0,
            receive_at: 0,
            send_at: 0,
            frame: Vec::new(),
            waiting: None,
            looped: Vec::new(),
            cable,
            alarm: Alarm::new(waker.clone()),
            waker,
        };
        for (register, val) in [
            (0, 5),
            (1, 5),
            (2, 2),
            (4, 0x00C0),
            (5, 0x0084),
            (6, 0x0088),
            (7, 0x0090),
            (WIDTH, 0x2001),
            (19, 2),
            (STYLE, 0x0200),
            (21, 0),
            (22, 0xFF06),
        ] {
            card.bus[register] = val;
        }
        card.reset();
        card
    }

    fn reset(&mut self) {
        self.network = [0; 128];
        self.network[STATE] = STATE_STOP;
        self.network[FEATURES] = FEATURES_DEFAULT;
        for (word, pair) in self.network[ADDRESS..].iter_mut().zip(self.address.chunks(2)) {
            *word = u16::from_le_bytes([pair[0], pair[1]]);
        }
        (self.network[RECEIVE_COUNT], self.network[SEND_COUNT]) = (1, 1);
        (self.receive_at, self.send_at, self.selected) = (0, 0, 0);
        self.forget_frames();
    }

    fn forget_frames(&mut self) {
        self.frame.clear();
        self.looped.clear();
        self.waiting = None;
    }

    /// The card's address as its ports show it, with a sum that proves it right
    fn rom(&self, at: usize) -> u8 {
        let mut rom = [0; 16];
        rom[..6].copy_from_slice(&self.address);
        rom[9] = 0x11; // An adapter for PCI
        (rom[14], rom[15]) = (b'W', b'W');
        let sum: u16 = rom.iter().map(|&byte| byte as u16).sum();
        [rom[12], rom[13]] = sum.to_le_bytes();
        rom[at]
    }

    fn is_wide(&self) -> bool {
        self.bus[WIDTH] & WIDTH_WIDE != 0
    }

    /// The meaning of a port: data, number, reset or bus
    fn port_kind(&self, offset: u32) -> Option<usize> {
        let ports = if self.is_wide() { WIDE } else { NARROW };
        ports.iter().position(|&port| port == offset & !1)
    }

    fn read_any(&mut self, offset: u32, size: u8) -> u32 {
        if offset < DATA {
            let bytes = (offset..(offset + size as u32).min(DATA)).rev();
            return bytes.fold(0, |val, at| val << 8 | self.rom(at as usize) as u32);
        }
        let val = match self.port_kind(offset) {
            Some(0) => self.read_network(self.selected),
            Some(1) => self.selected as u16,
            Some(2) => {
                self.reset();
                0
            }
            Some(3) => self.read_bus(self.selected),
            _ => 0,
        };
        (val >> (offset % 2 * 8)) as u32
    }

    fn write_any(&mut self, offset: u32, size: u8, val: u32, mem: &GuestMemory) {
        if size == 4 && offset == DATA && !self.is_wide() {
            self.bus[WIDTH] |= WIDTH_WIDE; // This is how a driver asks for it.
            return;
        }
        if size == 1 {
            return; // Not allowed
        }
        let val = val as u16;
        match self.port_kind(offset) {
            Some(0) => self.write_network(self.selected, val, mem),
            Some(1) => self.selected = val as usize & 0x7F,
            Some(3) => self.write_bus(self.selected, val),
            _ => {}
        }
    }

    fn read_network(&self, register: usize) -> u16 {
        match register {
            STATE => {
                let state = self.network[STATE];
                let has_error = state & STATE_ERRORS != 0;
                state
                    | if has_error { STATE_ERROR } else { 0 }
                    | if self.has_cause() { STATE_HAS_INTERRUPT } else { 0 }
            }
            16 | 17 => self.network[START_LIST + register - 16],
            STYLE_COPY => self.bus[STYLE],
            // The model
            IDENTITY => 0x1003,
            89 => 0x0262,
            _ => self.network[register],
        }
    }

    fn write_network(&mut self, register: usize, val: u16, mem: &GuestMemory) {
        match register {
            STATE => self.write_state(val, mem),
            FEATURES => {
                let events = self.network[FEATURES] & FEATURES_EVENTS & !val;
                let asked = if val & FEATURES_ASK != 0 { FEATURES_ASKED } else { 0 };
                self.network[FEATURES] = val & !(FEATURES_EVENTS | FEATURES_ASK) | events | asked;
            }
            MORE_FEATURES => {
                self.network[MORE_FEATURES] = val;
                self.waker.wake(); // It may go on after a break.
            }
            16 | 17 => self.network[START_LIST + register - 16] = val,
            STYLE_COPY => self.write_bus(STYLE, val),
            IDENTITY | 89 => {}
            _ => self.network[register] = val,
        }
    }

    fn write_state(&mut self, val: u16, mem: &GuestMemory) {
        let state = self.network[STATE] & !(val & STATE_EVENTS) & !STATE_INTERRUPTS;
        self.network[STATE] = state | val & STATE_INTERRUPTS;
        if val & STATE_STOP != 0 {
            self.network[STATE] = STATE_STOP;
            self.forget_frames();
            return;
        }
        if val & STATE_INIT != 0 && state & STATE_INIT == 0 {
            self.load_settings(mem);
        }
        if val & STATE_START != 0 && state & STATE_START == 0 {
            let mode = self.network[MODE];
            let sends = if mode & MODE_NO_SENDING == 0 { STATE_SENDS } else { 0 };
            let receives = if mode & MODE_NO_RECEIVING == 0 { STATE_RECEIVES } else { 0 };
            self.network[STATE] &= !STATE_STOP;
            self.network[STATE] |= STATE_START | sends | receives;
        }
        if val & (STATE_SEND_NOW | STATE_START) != 0 || self.waiting.is_some() {
            self.waker.wake();
        }
    }

    fn read_bus(&self, register: usize) -> u16 {
        let val = self.bus.get(register).copied().unwrap_or(0);
        if !LIGHTS.contains(&register) {
            return val;
        }
        let is_on = val & LIGHT_LINK != 0 && self.cable.is_plugged();
        val & !LIGHT_IS_ON | if is_on { LIGHT_IS_ON } else { 0 }
    }

    fn write_bus(&mut self, register: usize, val: u16) {
        match register {
            STYLE => {
                // What follows from the style is shown beside it.
                let style = val & 0xFF;
                self.bus[STYLE] = match style {
                    0 => 0x0200,
                    1 => 0x0100 | style,
                    _ => 0x0300 | style,
                };
            }
            // The width is only left by a real reset.
            WIDTH => self.bus[WIDTH] = val & !WIDTH_WIDE | self.bus[WIDTH] & WIDTH_WIDE,
            2 | 4..=9 | 16 | 17 | 19 | 21 | 22 => self.bus[register] = val,
            _ => {}
        }
    }

    /// Whether the entries of the rings are the small ones from before PCI
    fn is_small(&self) -> bool {
        self.bus[STYLE] & 0xFF == 0
    }

    fn pair(&self, register: usize) -> u32 {
        self.network[register] as u32 | (self.network[register + 1] as u32) << 16
    }

    fn set_pair(&mut self, register: usize, val: u32) {
        self.network[register] = val as u16;
        self.network[register + 1] = (val >> 16) as u16;
    }

    /// Reads the settings that the driver has written into memory.
    fn load_settings(&mut self, mem: &GuestMemory) {
        let at = self.pair(START_LIST) as u64;
        let mut list = [0; 28];
        if mem.contains(at, list.len() as u64) {
            mem.read_bytes(at as usize, &mut list);
        }
        let word = |at: usize| u16::from_le_bytes([list[at], list[at + 1]]);
        let double = |at: usize| word(at) as u32 | (word(at + 2) as u32) << 16;
        self.network[MODE] = word(0);
        let (address, filter, receive, send, counts);
        if self.is_small() {
            // The rings can only be in the first 16 MB, or where the list is.
            let high = self.network[START_LIST + 1] as u32 >> 8 << 24;
            (address, filter) = (2, 8);
            receive = double(16) & 0xFF_FFF8 | high;
            send = double(20) & 0xFF_FFF8 | high;
            counts = (list[19] >> 5, list[23] >> 5);
        } else {
            (address, filter) = (4, 12);
            (receive, send) = (double(20) & !0xF, double(24) & !0xF);
            counts = ((list[2] >> 4).min(9), (list[3] >> 4).min(9));
        }
        (0..3).for_each(|i| self.network[ADDRESS + i] = word(address + i * 2));
        (0..4).for_each(|i| self.network[FILTER + i] = word(filter + i * 2));
        self.set_pair(RECEIVE_RING, receive);
        self.set_pair(SEND_RING, send);
        self.network[RECEIVE_COUNT] = (1u16 << counts.0).wrapping_neg();
        self.network[SEND_COUNT] = (1u16 << counts.1).wrapping_neg();
        (self.receive_at, self.send_at) = (0, 0);
        self.forget_frames();
        self.network[STATE] &= !STATE_STOP;
        self.network[STATE] |= STATE_INIT | STATE_IS_READY;
    }

    /// Reads an entry of a ring, unless it still belongs to the driver.
    fn entry(&self, ring: usize, index: usize, mem: &GuestMemory) -> Option<Entry> {
        let size = if self.is_small() { 8 } else { 16 };
        let at = self.pair(ring) as u64 + (index * size) as u64;
        if !mem.contains(at, size as u64) {
            return None;
        }
        let at = at as usize;
        let words = [0, 4, 8].map(|offset| if offset < size { mem.read_u32(at + offset) } else { 0 });
        let (address, status, len) = if self.is_small() {
            let high = (self.network[START_LIST + 1] >> 8 << 8) as u32;
            let status = (words[0] >> 16) as u16 & 0xFF00;
            (words[0] & 0xFF_FFFF | high << 16, status, words[1])
        } else {
            let swaps = self.bus[STYLE] & 0xFF == 3;
            let address = if swaps { words[2] } else { words[0] };
            (address, (words[1] >> 16) as u16, words[1])
        };
        // The size counts up to 0.
        let size = 0x1000 - (len as usize & 0xFFF);
        (status & IS_CARDS != 0).then_some(Entry { at, address: address as u64, size, status })
    }

    /// Gives an entry back to the driver, with the size of a received frame.
    fn give_back(&self, entry: &Entry, status: u16, received: Option<usize>, mem: &GuestMemory) {
        if let Some(len) = received {
            let at = match self.bus[STYLE] & 0xFF {
                0 => entry.at + 6,
                3 => entry.at,
                _ => entry.at + 8,
            };
            mem.write_u16(at, len as u16);
        }
        // The status tells that it is done, so it comes last.
        if self.is_small() {
            mem.write_bytes(entry.at + 3, &[(status >> 8) as u8]);
        } else {
            mem.store_u16(entry.at + 6, status);
        }
    }

    /// The number of entries in a ring, by the register that has it
    fn count(&self, register: usize) -> usize {
        0x1_0000 - self.network[register] as usize
    }

    fn is_paused(&self) -> bool {
        self.network[MORE_FEATURES] & PAUSED != 0
    }

    fn transmit(&mut self, mem: &GuestMemory) {
        if self.network[STATE] & STATE_SENDS == 0 || self.is_paused() {
            return;
        }
        let count = self.count(SEND_COUNT);
        for _ in 0..count {
            let Some(entry) = self.entry(SEND_RING, self.send_at % count, mem) else { break };
            if entry.status & FIRST != 0 {
                self.frame.clear();
            }
            if mem.contains(entry.address, entry.size as u64) {
                let start = self.frame.len();
                if start <= LONGEST_FRAME {
                    self.frame.resize(start + entry.size, 0);
                    mem.read_bytes(entry.address as usize, &mut self.frame[start..]);
                }
            }
            self.give_back(&entry, entry.status & !IS_CARDS, None, mem);
            self.send_at = (self.send_at + 1) % count;
            if entry.status & LAST != 0 {
                let frame = std::mem::take(&mut self.frame);
                self.send(frame);
                let features = self.network[MORE_FEATURES];
                let wants = features & TELL_LAST != 0 && entry.status & WANTS_TELLING != 0;
                if features & TELL_NONE == 0 || wants {
                    self.network[STATE] |= STATE_SENT;
                }
            }
        }
    }

    fn send(&mut self, frame: Vec<u8>) {
        if self.network[MODE] & MODE_LOOP != 0 {
            self.looped.push(frame);
        } else if let Some(network) = self.cable.network().filter(|_| frame.len() >= 14) {
            offload::finish(frame, None, |frame| network.receive(frame));
        }
    }

    /// Hands waiting frames to the driver as long as it has room.
    fn receive(&mut self, mem: &GuestMemory) {
        if self.network[STATE] & STATE_RECEIVES == 0 || self.is_paused() {
            return;
        }
        for frame in std::mem::take(&mut self.looped) {
            if self.wants(&frame) {
                self.hand_over(frame, mem);
            }
        }
        while let Some(frame) = self.waiting.take().or_else(|| self.cable.take()) {
            if !self.wants(&frame) {
                continue;
            }
            if let Some(frame) = self.hand_over(frame, mem) {
                self.waiting = Some(frame);
                self.alarm.set(clock::now() + WAIT);
                break;
            }
        }
    }

    /// Writes a frame into the driver's buffers. Returns it if there is no room.
    fn hand_over(&mut self, mut frame: Vec<u8>, mem: &GuestMemory) -> Option<Vec<u8>> {
        const CHECKSUM: usize = 4;
        let count = self.count(RECEIVE_COUNT);
        let len = frame.len();
        let whole = len.max(SHORTEST_FRAME) + CHECKSUM;
        let mut entries = Vec::new();
        let mut room = 0;
        while room < whole {
            let index = (self.receive_at + entries.len()) % count;
            let entry = self.entry(RECEIVE_RING, index, mem).filter(|_| entries.len() < count);
            let Some(entry) = entry else {
                if entries.len() < count {
                    return Some(frame);
                }
                // It never fits.
                self.network[STATE] |= STATE_MISSED;
                self.network[MISSED] = self.network[MISSED].wrapping_add(1);
                return None;
            };
            room += entry.size;
            entries.push(entry);
        }
        frame.resize(whole, 0); // The driver removes the checksum unseen.
        let mut rest = &frame[..];
        // The first entry goes back last, so that the driver never sees half a frame.
        for (i, entry) in entries.iter().enumerate() {
            let part = rest.len().min(entry.size);
            if mem.contains(entry.address, part as u64) {
                mem.write_bytes(entry.address as usize, &rest[..part]);
            }
            rest = &rest[part..];
            if i > 0 {
                self.give_back(entry, received_status(i, entries.len()), Some(whole), mem);
            }
        }
        self.give_back(&entries[0], received_status(0, entries.len()), Some(whole), mem);
        self.receive_at = (self.receive_at + entries.len()) % count;
        self.network[STATE] |= STATE_RECEIVED;
        None
    }

    /// Whether the driver has asked for frames to this address.
    fn wants(&self, frame: &[u8]) -> bool {
        if frame.len() < 14 {
            return false;
        }
        let mode = self.network[MODE];
        let words = [0, 2, 4].map(|at| u16::from_le_bytes([frame[at], frame[at + 1]]));
        if mode & MODE_ALL != 0 {
            true
        } else if words == [0xFFFF; 3] {
            mode & MODE_NO_BROADCAST == 0
        } else if frame[0] & 1 == 0 {
            mode & MODE_NO_OWN == 0 && words[..] == self.network[ADDRESS..ADDRESS + 3]
        } else {
            // Six bits of the address' checksum choose one of the filter's.
            let sum = frame[..6].iter().fold(u32::MAX, |sum, &byte| {
                (0..8).fold(sum ^ byte as u32, |sum, _| {
                    sum >> 1 ^ if sum & 1 != 0 { 0xEDB8_8320 } else { 0 }
                })
            });
            let bit = (sum >> 26) as usize;
            self.network[FILTER + bit / 16] >> (bit % 16) & 1 != 0
        }
    }

    fn has_cause(&self) -> bool {
        self.network[STATE] & !self.network[MASKS] & STATE_CAUSES != 0
            || self.network[FEATURES] & FEATURES_ASKED != 0
    }
}

fn received_status(index: usize, count: usize) -> u16 {
    let first = if index == 0 { FIRST } else { 0 };
    first | if index + 1 == count { LAST } else { 0 }
}

impl Drop for Pcnet {
    fn drop(&mut self) {
        self.cable.disconnect();
    }
}

impl PciDevice for Pcnet {
    fn config(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn window_size(&self) -> u32 {
        PORTS
    }

    fn set_window(&mut self, address: u32) {
        self.config.set(MEMORY_BAR, &address.to_le_bytes());
    }

    fn window(&self) -> Option<u32> {
        let is_on = self.config.read_u16(COMMAND) & COMMAND_MEMORY != 0;
        is_on.then(|| self.config.read_u32(MEMORY_BAR))
    }

    fn read(&mut self, offset: u32, size: u8) -> u64 {
        self.read_any(offset, size) as u64
    }

    fn write(&mut self, offset: u32, size: u8, val: u64, mem: &GuestMemory) {
        self.write_any(offset, size, val as u32, mem);
    }

    fn poll(&mut self, mem: &GuestMemory) {
        self.transmit(mem);
        self.receive(mem);
    }

    fn take_msi(&mut self) -> Option<Msi> {
        None
    }

    fn pulls_line(&self) -> bool {
        self.network[STATE] & STATE_INTERRUPTS != 0 && self.has_cause()
    }

    fn ports(&self) -> Option<u16> {
        let is_on = self.config.read_u16(COMMAND) & COMMAND_PORTS != 0;
        is_on.then(|| self.config.read_u16(PORTS_BAR) & !1)
    }

    fn set_ports(&mut self, first: u16) {
        self.config.set(PORTS_BAR, &(first | 1).to_le_bytes());
    }

    fn port_count(&self) -> u32 {
        PORTS
    }

    fn read_port(&mut self, offset: u32, size: u8) -> u32 {
        self.read_any(offset, size)
    }

    fn write_port(&mut self, offset: u32, size: u8, val: u32, mem: &GuestMemory) {
        self.write_any(offset, size, val, mem);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio_net::Network;
    use std::sync::Mutex;

    const MAC: [u8; 6] = [2, 1, 2, 3, 4, 5];
    const LIST: usize = 0x1000;
    const RECEIVE: usize = 0x2000;
    const SEND: usize = 0x3000;
    const BUFFERS: usize = 0x4000;

    #[derive(Default)]
    struct Heard(Mutex<Vec<Vec<u8>>>);

    impl Network for Heard {
        fn receive(&self, frame: Vec<u8>) {
            self.0.lock().unwrap().push(frame);
        }
        fn disconnect(&self) {}
    }

    struct Bench {
        card: Pcnet,
        cable: Arc<Cable>,
        heard: Arc<Heard>,
        mem: GuestMemory,
    }

    impl Bench {
        fn new() -> Self {
            let waker = || Waker::new(&Arc::default(), 0);
            let (cable, heard) = (Cable::new(waker()), Arc::new(Heard::default()));
            cable.connect(Some(heard.clone()));
            let card = Pcnet::new(MAC, Arc::clone(&cable), waker());
            Self { card, cable, heard, mem: GuestMemory::for_tests(0x10000) }
        }

        fn write(&mut self, register: u32, val: u32) {
            self.card.write_port(0x12, 2, register, &self.mem);
            self.card.write_port(DATA, 2, val, &self.mem);
        }

        fn read(&mut self, register: u32) -> u32 {
            self.card.write_port(0x12, 2, register, &self.mem);
            self.card.read_port(DATA, 2)
        }

        fn start(&mut self, mode: u16) {
            self.write(1, LIST as u32);
            self.write(2, 0);
            self.mem.write_u16(LIST, mode);
            self.write(0, STATE_INIT as u32);
            assert_eq!(self.read(0), 0x0181);
            self.write(0, (STATE_IS_READY | STATE_START | STATE_INTERRUPTS) as u32);
            assert_eq!(self.read(0), 0x73);
        }
    }

    #[test]
    fn shows_its_address_and_changes_the_width() {
        let mut bench = Bench::new();
        assert_eq!(bench.card.read_port(0, 4), 0x0302_0102);
        assert_eq!(bench.card.read_port(14, 2), 0x5757);
        assert_eq!((bench.read(0), bench.read(88), bench.read(89)), (4, 0x1003, 0x0262));
        assert_eq!(bench.card.read_port(0x16, 2), 0); // An unknown bus register
        bench.card.write_port(DATA, 4, 0, &bench.mem);
        bench.card.write_port(0x14, 4, 4, &bench.mem);
        assert_eq!(bench.card.read_port(DATA, 4), FEATURES_DEFAULT as u32);
        assert_eq!(bench.card.read_port(0x1C, 4) & LIGHT_IS_ON as u32, LIGHT_IS_ON as u32);
        bench.cable.connect(None);
        assert_eq!(bench.card.read_port(0x1C, 4) & LIGHT_IS_ON as u32, 0);
    }

    #[test]
    fn frames_go_out_and_come_in_with_the_new_rings() {
        let mut bench = Bench::new();
        bench.write(58, 2);
        assert_eq!(bench.read(58), 0x0302);
        let mem = &bench.mem;
        mem.write_bytes(LIST + 2, &[2 << 4, 1 << 4]); // 4 and 2 entries
        mem.write_bytes(LIST + 4, &MAC);
        mem.write_u32(LIST + 20, RECEIVE as u32);
        mem.write_u32(LIST + 24, SEND as u32);
        for i in 0..4 {
            mem.write_u32(RECEIVE + i * 16, (BUFFERS + i * 0x100) as u32);
            mem.write_u32(RECEIVE + i * 16 + 4, 0x8000_0000 | 0x1_0000 - 50);
        }
        // A frame in two parts
        mem.write_bytes(0x8000, &[7; 100]);
        for (i, (len, status)) in [(40, FIRST), (60, LAST)].into_iter().enumerate() {
            mem.write_u32(SEND + i * 16, 0x8000 + i as u32 * 40);
            mem.write_u32(SEND + i * 16 + 4, ((IS_CARDS | status) as u32) << 16 | 0x1_0000 - len);
        }
        bench.start(0);
        bench.card.poll(&bench.mem);
        assert_eq!(*bench.heard.0.lock().unwrap(), [vec![7; 100]]);
        assert_eq!(bench.mem.read_u32(SEND + 20) >> 16, LAST as u32);
        assert!(bench.card.pulls_line());
        assert_eq!(bench.read(0), 0x2F3);
        bench.write(0, 0x240);
        assert!(!bench.card.pulls_line());

        bench.cable.send(vec![6; 80], None); // For somebody else
        bench.cable.send([&MAC[..], &[9; 74]].concat(), None);
        bench.card.poll(&bench.mem);
        assert_eq!(bench.read(0), 0x4F3);
        // 80 bytes and a checksum take two buffers.
        assert_eq!(bench.mem.read_u32(RECEIVE + 4) >> 16, FIRST as u32);
        assert_eq!(bench.mem.read_u32(RECEIVE + 20) >> 16, LAST as u32);
        assert_eq!(bench.mem.read_u32(RECEIVE + 24), 84);
        assert_eq!(bench.mem.read_u32(BUFFERS + 0x100), 0x0909_0909);

        // Without room, a frame waits until there is some.
        for _ in 0..2 {
            bench.cable.send([&MAC[..], &[8; 74]].concat(), None);
        }
        bench.card.poll(&bench.mem);
        assert!(bench.card.waiting.is_some());
        for i in 0..2 {
            bench.mem.write_u32(RECEIVE + i * 16 + 4, 0x8000_0000 | 0x1_0000 - 50);
        }
        bench.card.poll(&bench.mem);
        assert!(bench.card.waiting.is_none());
        assert_eq!(bench.mem.read_u32(BUFFERS + 0x100), 0x0808_0808);
    }

    #[test]
    fn frames_go_back_with_the_old_rings() {
        let mut bench = Bench::new();
        let mem = &bench.mem;
        mem.write_bytes(LIST + 2, &MAC);
        mem.write_u32(LIST + 16, RECEIVE as u32 | 1 << 29);
        mem.write_u32(LIST + 20, SEND as u32);
        for (at, buffer, len, status) in
            [(RECEIVE, BUFFERS, 200, 0), (SEND, 0x8000, 64, FIRST | LAST)]
        {
            mem.write_u32(at, buffer as u32 | ((IS_CARDS | status) as u32) << 16);
            mem.write_u32(at + 4, 0x1_0000 - len);
        }
        mem.write_bytes(0x8000, &[0xFF; 64]);
        bench.start(MODE_LOOP);
        bench.card.poll(&bench.mem);
        assert!(bench.heard.0.lock().unwrap().is_empty());
        assert_eq!(bench.mem.read_u32(SEND) >> 24, (FIRST | LAST) as u32 >> 8);
        assert_eq!(bench.mem.read_u32(RECEIVE) >> 24, (FIRST | LAST) as u32 >> 8);
        assert_eq!(bench.mem.read_u32(RECEIVE + 4) >> 16, 68);
        assert_eq!(bench.mem.read_u32(BUFFERS + 60), u32::MAX);
        bench.write(0, STATE_STOP as u32);
        assert_eq!(bench.read(0), 4);
    }
}
