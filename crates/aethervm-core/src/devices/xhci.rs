//! A USB controller (xHCI) with the mouse on its first port and maybe a sound card on the second. The
//! other two are for a real device of the computer. All systems of the last years have a driver for
//! it, and unlike older kinds it does nothing while nothing happens.
//!
//! Controller and driver talk through rings of 16-byte entries in memory. An entry's cycle bit tells
//! whether it is new.

use crate::clock;
use super::pci::{ConfigSpace, Msi, PciDevice};
use super::usb_ip::{Answer, Failure, Speed, Transfer, UsbIpDevice};
use super::usb_mouse::{Stall, UsbDevice, UsbMouse, UsbMouseDevice};
use super::usb_port::UsbPort;
use super::usb_sound::UsbSound;
use crate::memory::GuestMemory;
use crate::wake::{Alarm, Waker};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const WINDOW_SIZE: u32 = 0x4000;
const MSI_CAP: usize = 0x80;

// Where the groups of registers are
const OPERATION: u32 = 0x40;
const PORTS: u32 = OPERATION + 0x400;
const PROTOCOLS: u32 = 0x800;
const RUNTIME: u32 = 0x1000;
const INTERRUPTER: u32 = RUNTIME + 0x20;
const DOORBELLS: u32 = 0x2000;

const SLOTS: usize = 8;
const PORT_COUNT: u32 = 4;
const SOUND_PORT: u32 = 2;
/// Where a real device is, if it is no faster than USB 2, or else
const REAL_PORT: u32 = 3;
const REAL_FAST_PORT: u32 = 4;

const COMMAND_RUN: u32 = 1 << 0;
const COMMAND_RESET: u32 = 1 << 1;
const COMMAND_INTERRUPTS: u32 = 1 << 2;
/// The driver wants to know when the count of time starts again.
const COMMAND_TELL_WRAP: u32 = 1 << 10;
const STATUS_HALTED: u32 = 1 << 0;
const STATUS_INTERRUPT: u32 = 1 << 3;
const STATUS_PORT_CHANGED: u32 = 1 << 4;

const PORT_CONNECTED: u32 = 1 << 0;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_LINK: u32 = 0xF << 5;
const PORT_POLLING: u32 = 7 << 5;
const PORT_POWER: u32 = 1 << 9;
const PORT_FULL_SPEED: u32 = 1 << 10;
const PORT_SPEED: u32 = 10;
const PORT_LINK_WRITE: u32 = 1 << 16;
const PORT_CONNECT_CHANGED: u32 = 1 << 17;
const PORT_WARM_RESET_DONE: u32 = 1 << 19;
const PORT_RESET_DONE: u32 = 1 << 21;
const PORT_LINK_CHANGED: u32 = 1 << 22;
const PORT_CHANGES: u32 = 0x7F << 17;
const PORT_KEPT: u32 = 3 << 14 | 7 << 25;
const PORT_WARM_RESET: u32 = 1 << 31;

// Kinds of ring entries
const NORMAL: u32 = 1;
const SETUP: u32 = 2;
const DATA: u32 = 3;
const STATUS: u32 = 4;
const LINK: u32 = 6;
const EVENT_DATA: u32 = 7;
const ENABLE_SLOT: u32 = 9;
const DISABLE_SLOT: u32 = 10;
const ADDRESS_DEVICE: u32 = 11;
const CONFIGURE: u32 = 12;
const EVALUATE: u32 = 13;
const RESET_ENDPOINT: u32 = 14;
const STOP_ENDPOINT: u32 = 15;
const MOVE_RING: u32 = 16;
const RESET_DEVICE: u32 = 17;
const NO_COMMAND: u32 = 23;
const TRANSFER_EVENT: u32 = 32;
const COMMAND_EVENT: u32 = 33;
const PORT_EVENT: u32 = 34;
const WRAP_EVENT: u32 = 39;

// Flags of ring entries
const CYCLE: u32 = 1 << 0;
const LINK_TOGGLES: u32 = 1 << 1;
const REPORT_SHORT: u32 = 1 << 2;
const CHAINED: u32 = 1 << 4;
const REPORT_END: u32 = 1 << 5;
const HOLDS_DATA: u32 = 1 << 6;
const AT_ONCE: u32 = 1 << 31;

// Results
const SUCCESS: u32 = 1;
const FAILED: u32 = 4;
const ENTRY_ERROR: u32 = 5;
const STALLED: u32 = 6;
const NO_BANDWIDTH: u32 = 8;
const NO_SLOTS: u32 = 9;
const SLOT_OFF: u32 = 11;
const SHORT: u32 = 13;
const WRONG_STATE: u32 = 19;
const STOPPED: u32 = 26;

// States of endpoints
const RUNNING: u32 = 1;
const HALTED: u32 = 2;
const PAUSED: u32 = 3;

/// The number of an endpoint among the 31 a device can have
const CONTROL_ENDPOINT: usize = 1;
const SOUND_ENDPOINT: usize = 2;
const REPORT_ENDPOINT: usize = 3;
const PACKET_TIME: Duration = Duration::from_millis(1);
/// How long packets with sound may wait, so that several are handled at once.
const SOUND_DELAY: Duration = Duration::from_millis(2);
/// If the driver sends nothing for this long, the sound starts anew.
const SOUND_BREAK: Duration = Duration::from_millis(20);
/// After how long the count of time starts again
const WRAP_TIME: Duration = Duration::from_millis(2048);
/// The most entries that belong to one transfer here
const LONGEST_TRANSFER: usize = 4096;
/// How many transfers of an endpoint a real device gets at once
const MOST_PENDING: usize = 32;
/// More than this in one transfer is a mistake.
const LARGEST_TRANSFER: usize = 16 << 20;
/// How large the description of a device or an endpoint is
const CONTEXT: u64 = 32;

#[derive(Clone, Copy, Default, PartialEq)]
struct Entry {
    address: u64,
    parameter: u64,
    status: u32,
    control: u32,
}

impl Entry {
    fn kind(&self) -> u32 {
        self.control >> 10 & 0x3F
    }
}

/// The driver's place in a ring that this side reads.
#[derive(Clone, Copy, Default, PartialEq)]
struct Ring {
    next: u64,
    cycle: bool,
}

impl Ring {
    /// From an address whose lowest bit is the cycle
    fn at(address: u64) -> Self {
        Self { next: address & !0xF, cycle: address & 1 != 0 }
    }

    fn address(&self) -> u64 {
        self.next | self.cycle as u64
    }

    /// The next new entry, if there is one.
    fn take(&mut self, mem: &GuestMemory) -> Option<Entry> {
        // A ring of nothing but links would never end.
        for _ in 0..16 {
            if !mem.contains(self.next, 16) {
                return None;
            }
            let at = self.next as usize;
            let control = mem.read_u32(at + 12);
            if (control & CYCLE != 0) != self.cycle {
                return None;
            }
            let entry = Entry {
                address: self.next,
                parameter: mem.read_u64(at)?,
                status: mem.read_u32(at + 8),
                control,
            };
            if entry.kind() != LINK {
                self.next += 16;
                return Some(entry);
            }
            self.next = entry.parameter & !0xF;
            self.cycle ^= control & LINK_TOGGLES != 0;
        }
        None
    }

    /// The entries of the next transfer, once they are all there.
    fn take_transfer(&mut self, mem: &GuestMemory) -> Option<Vec<Entry>> {
        let mut ring = *self;
        let mut entries = Vec::new();
        let mut in_request = false;
        while entries.len() < LONGEST_TRANSFER {
            let entry = ring.take(mem)?;
            entries.push(entry);
            // A request consists of several stages.
            match entry.kind() {
                SETUP => in_request = true,
                STATUS => in_request = false,
                _ => {}
            }
            if !in_request && entry.control & CHAINED == 0 {
                *self = ring;
                return Some(entries);
            }
        }
        None
    }
}

/// A transfer that a real device works on
struct Pending {
    key: u32,
    entries: Vec<Entry>,
    /// Its place in the ring
    start: Ring,
    is_input: bool,
    answer: Option<Answer>,
}

#[derive(Default)]
struct Slot {
    is_on: bool,
    /// Whether its device is the sound card, not the mouse
    is_sound: bool,
    /// If it is a real device, which of all that were connected so far
    real: Option<u32>,
    /// Where to read next
    endpoints: [Option<Ring>; 32],
    /// What was read but is not finished, for the real device
    pending: [VecDeque<Pending>; 32],
    /// When the next packet with sound is played
    due: Option<Instant>,
    /// Whether the driver had no more packets
    was_empty: bool,
}

/// The ring of events, which this side writes
#[derive(Default)]
struct EventRing {
    start: u64,
    size: u32,
    next: u32,
    /// What the cycle bit of new events is not
    old_cycle: bool,
}

pub struct Xhci {
    config: ConfigSpace,
    mouse: UsbMouseDevice,
    sound: Option<UsbSound>,
    /// Where real devices come from, the one that is there, and how many there were
    real_source: UsbPort,
    real: Option<UsbIpDevice>,
    real_count: u32,
    /// When it began to count the time
    started: Instant,
    /// How often the count has started again
    wraps: u32,
    command: u32,
    status: u32,
    commands: Ring,
    contexts: u64,
    slots_wanted: u32,
    ports: [u32; PORT_COUNT as usize],
    slots: [Slot; SLOTS],
    // The interrupter
    interrupts: u32,
    pace: u32,
    table_size: u32,
    table: u64,
    dequeue: u64,
    events: Option<EventRing>,
    has_interrupt: bool,
    alarm: Alarm,
}

impl Xhci {
    /// Returns the controller and the handle for its mouse.
    pub fn new(
        waker: Waker,
        sound: Option<UsbSound>,
        real_source: UsbPort,
    ) -> (Self, UsbMouse) {
        let mut config = ConfigSpace::new(0x1B36, 0x000D, 0x0C_0330);
        config.set_writable(0x04, &0x0406u16.to_le_bytes()); // Memory, bus master, INTx disable
        config.set(0x06, &0x0010u16.to_le_bytes()); // Status: has capability list
        config.set_writable(0x10, &(!(WINDOW_SIZE - 1)).to_le_bytes());
        config.set(0x34, &[MSI_CAP as u8]);
        config.set_writable(0x3C, &[0xFF]);
        config.set(0x60, &[0x30, 0x20]); // USB 3.0, usual timing
        config.add_msi(MSI_CAP, 0);
        let mouse = UsbMouseDevice::default();
        let handle = mouse.handle(waker.clone());
        let mut controller = Self {
            config,
            mouse,
            sound,
            real_source,
            real: None,
            real_count: 0,
            started: clock::now(),
            wraps: 0,
            command: 0,
            status: 0,
            commands: Ring::default(),
            contexts: 0,
            slots_wanted: 0,
            ports: [0; PORT_COUNT as usize],
            slots: Default::default(),
            interrupts: 0,
            pace: 4000,
            table_size: 0,
            table: 0,
            dequeue: 0,
            events: None,
            has_interrupt: false,
            alarm: Alarm::new(waker),
        };
        controller.reset();
        (controller, handle)
    }

    fn reset(&mut self) {
        self.command = 0;
        self.status = STATUS_HALTED;
        self.commands = Ring::default();
        (self.contexts, self.slots_wanted) = (0, 0);
        let connected = PORT_CONNECTED | PORT_FULL_SPEED | PORT_CONNECT_CHANGED | PORT_POLLING;
        const NO_DEVICE: u32 = 5 << 5;
        let sound = if self.sound.is_some() { connected } else { NO_DEVICE };
        self.ports = [connected, sound, NO_DEVICE, NO_DEVICE].map(|state| PORT_POWER | state);
        self.connect_real();
        self.drop_all_pending();
        self.slots = Default::default();
        (self.interrupts, self.pace) = (0, 4000);
        (self.table_size, self.table, self.dequeue) = (0, 0, 0);
        self.events = None;
        self.has_interrupt = false;
        for port in 1..=SOUND_PORT {
            self.reset_device(port);
        }
    }

    /// Shows the real device on its port, if there is one.
    fn connect_real(&mut self) {
        let Some(real) = self.real.as_ref().filter(|real| !real.is_gone()) else { return };
        let (speed, link) = match real.speed {
            Speed::Full => (1, PORT_POLLING),
            Speed::Low => (2, PORT_POLLING),
            Speed::High => (3, PORT_POLLING),
            Speed::Super => (4, PORT_ENABLED), // USB 3 needs no reset for that.
        };
        let state = PORT_POWER | PORT_CONNECTED | PORT_CONNECT_CHANGED | link;
        self.ports[self.real_port() as usize - 1] = state | speed << PORT_SPEED;
    }

    /// Takes the real device off its port.
    fn disconnect_real(&mut self, mem: &GuestMemory) {
        let port = self.real_port() as usize - 1;
        if self.ports[port] & PORT_CONNECTED != 0 {
            const NO_DEVICE: u32 = 5 << 5;
            self.ports[port] = PORT_POWER | NO_DEVICE | PORT_CONNECT_CHANGED;
            self.tell_port_change(port, mem);
        }
    }

    /// Uses another real device if the user has chosen one.
    fn change_real(&mut self, mem: &GuestMemory) {
        let Some(new) = self.real_source.take_change() else { return };
        if self.real.is_some() {
            self.disconnect_real(mem);
            self.fail_all_pending();
        }
        self.real = new;
        if self.real.is_some() {
            self.real_count += 1;
            self.connect_real();
            self.tell_port_change(self.real_port() as usize - 1, mem);
        }
    }

    /// Transfers of a device that is gone will not be finished.
    fn fail_all_pending(&mut self) {
        for pending in self.slots.iter_mut().flat_map(|slot| &mut slot.pending).flatten() {
            pending.answer.get_or_insert(Err(Failure::Error));
        }
    }

    /// The port of the real device
    fn real_port(&self) -> u32 {
        let is_fast = self.real.as_ref().is_some_and(|real| real.speed == Speed::Super);
        if is_fast { REAL_FAST_PORT } else { REAL_PORT }
    }

    fn reset_device(&mut self, port: u32) {
        if port == self.real_port() {
            self.drop_all_pending();
        }
        match (port, &mut self.sound) {
            (1, _) => self.mouse.reset(),
            (SOUND_PORT, Some(sound)) => sound.reset(),
            _ => {}
        }
    }

    /// How long it has been counting the time.
    fn time(&self) -> Duration {
        if self.command & COMMAND_RUN != 0 { clock::elapsed(self.started) } else { Duration::ZERO }
    }

    fn read_register(&self, register: u32) -> u32 {
        const USB_NAME: u32 = u32::from_le_bytes(*b"USB ");
        match register {
            0x00 => 0x0100_0000 | OPERATION, // Version 1.0
            0x04 => PORT_COUNT << 24 | 1 << 8 | SLOTS as u32,
            0x10 => PROTOCOLS / 4 << 16 | 1, // 64-bit addresses
            0x14 => DOORBELLS,
            0x18 => RUNTIME,
            0x40 => self.command,
            0x44 => self.status,
            0x48 => 1, // 4 KB pages
            0x70 => self.contexts as u32,
            0x74 => (self.contexts >> 32) as u32,
            0x78 => self.slots_wanted,
            // Ports 1 to 3 are for USB 2, and port 4 for USB 3.
            0x800 => 0x0200_0402,
            0x804 | 0x814 => USB_NAME,
            0x808 => 0x0301,
            0x810 => 0x0300_0002,
            0x818 => 0x0104,
            RUNTIME => (self.time().as_micros() / 125) as u32 & 0x3FFF,
            INTERRUPTER => self.interrupts,
            0x1024 => self.pace,
            0x1028 => self.table_size,
            0x1030 => self.table as u32,
            0x1034 => (self.table >> 32) as u32,
            0x1038 => self.dequeue as u32,
            0x103C => (self.dequeue >> 32) as u32,
            PORTS.. if register % 16 == 0 => {
                self.ports.get(((register - PORTS) / 16) as usize).copied().unwrap_or(0)
            }
            _ => 0,
        }
    }

    fn write_register(&mut self, register: u32, val: u32, mem: &GuestMemory) {
        let low = |old: u64| old & !0xFFFF_FFFF | val as u64;
        let high = |old: u64| old & 0xFFFF_FFFF | (val as u64) << 32;
        match register {
            0x40 if val & COMMAND_RESET != 0 => self.reset(),
            0x40 => {
                let is_started = val & !self.command & COMMAND_RUN != 0;
                self.command = val & 0xF0F;
                self.status &= !STATUS_HALTED;
                if val & COMMAND_RUN == 0 {
                    self.status |= STATUS_HALTED;
                }
                if is_started {
                    (self.started, self.wraps) = (clock::now(), 0);
                    for port in 0..self.ports.len() {
                        if self.ports[port] & PORT_CHANGES != 0 {
                            self.tell_port_change(port, mem);
                        }
                    }
                }
                self.tell_wrap(mem);
            }
            0x44 => self.status &= !(val & (STATUS_INTERRUPT | STATUS_PORT_CHANGED | 1 << 2)),
            0x58 => {
                let address = low(self.commands.address()) & !0x3E;
                self.commands = Ring::at(address);
            }
            0x5C => self.commands = Ring::at(high(self.commands.address())),
            0x70 => self.contexts = low(self.contexts) & !0x3F,
            0x74 => self.contexts = high(self.contexts),
            0x78 => self.slots_wanted = val & 0xFF,
            INTERRUPTER => {
                let is_pending = self.interrupts & 1 & !val;
                self.interrupts = val & 2 | is_pending;
            }
            0x1024 => self.pace = val,
            0x1028 => self.table_size = val & 0xFFFF,
            0x1030 => {
                self.table = low(self.table) & !0x3F;
                self.events = None;
            }
            0x1034 => {
                self.table = high(self.table);
                self.events = None;
            }
            0x1038 => {
                const BUSY: u64 = 1 << 3;
                let is_busy = self.dequeue & BUSY & !(val as u64);
                self.dequeue = low(self.dequeue) & !BUSY | is_busy;
                if is_busy == 0 && self.has_unseen_events() {
                    // While Linux starts the controller, it answers without looking at events. It
                    // could never finish on a single CPU if the next interrupt came at once.
                    let pause = Duration::from_nanos((self.pace & 0xFFFF) as u64 * 250);
                    self.alarm.set(clock::now() + pause);
                }
            }
            0x103C => self.dequeue = high(self.dequeue),
            DOORBELLS => self.run_commands(mem),
            DOORBELLS.. => {
                let slot = ((register - DOORBELLS) / 4) as usize;
                self.start_endpoint(slot, (val & 31) as usize, mem);
            }
            PORTS.. if register % 16 == 0 => {
                self.write_port(((register - PORTS) / 16) as usize, val, mem);
            }
            _ => {}
        }
    }

    fn write_port(&mut self, index: usize, val: u32, mem: &GuestMemory) {
        let Some(port) = self.ports.get_mut(index) else { return };
        *port &= !(val & PORT_CHANGES);
        *port = *port & !PORT_KEPT | val & PORT_KEPT;
        if val & PORT_ENABLED != 0 {
            *port &= !PORT_ENABLED; // Switches it off
        }
        if *port & PORT_CONNECTED == 0 {
            return;
        }
        let is_warm = index as u32 + 1 == REAL_FAST_PORT && val & PORT_WARM_RESET != 0;
        if val & PORT_RESET != 0 || is_warm {
            *port = *port & !PORT_LINK | PORT_ENABLED | PORT_RESET_DONE;
            if is_warm {
                *port |= PORT_WARM_RESET_DONE;
            }
            self.reset_device(index as u32 + 1);
            self.tell_port_change(index, mem);
        } else if val & PORT_LINK_WRITE != 0 {
            const RESUME: u32 = 15 << 5;
            const SLEEP: u32 = 3 << 5;
            let link = val & PORT_LINK;
            let was_asleep = *port & PORT_LINK == SLEEP;
            *port = *port & !PORT_LINK | if link == RESUME { 0 } else { link };
            if was_asleep && link != SLEEP {
                *port |= PORT_LINK_CHANGED;
                self.tell_port_change(index, mem);
            }
        }
    }

    /// Tells the driver that the count of time has started again, if it wants to know.
    fn tell_wrap(&mut self, mem: &GuestMemory) {
        let wraps = (self.time().as_millis() / WRAP_TIME.as_millis()) as u32;
        let is_new = wraps != std::mem::replace(&mut self.wraps, wraps);
        if self.command & COMMAND_RUN != 0 && self.command & COMMAND_TELL_WRAP != 0 {
            if is_new {
                self.send_event(0, SUCCESS << 24, WRAP_EVENT << 10, mem);
            }
            self.alarm.set(self.started + WRAP_TIME * (wraps + 1));
        }
    }

    fn tell_port_change(&mut self, index: usize, mem: &GuestMemory) {
        self.status |= STATUS_PORT_CHANGED;
        self.send_event((index as u64 + 1) << 24, SUCCESS << 24, PORT_EVENT << 10, mem);
    }

    fn send_event(&mut self, parameter: u64, status: u32, control: u32, mem: &GuestMemory) {
        if self.command & COMMAND_RUN == 0 {
            return;
        }
        if self.events.is_none() && self.table_size > 0 && mem.contains(self.table, 16) {
            let at = self.table as usize;
            let (start, size) = (mem.read_u64(at).unwrap_or(0) & !0x3F, mem.read_u32(at + 8) & 0xFFFF);
            self.events = Some(EventRing { start, size, ..EventRing::default() });
        }
        let Some(ring) = &mut self.events else { return };
        let address = ring.start + ring.next as u64 * 16;
        let after = if ring.next + 1 >= ring.size { 0 } else { ring.next + 1 };
        let is_full = ring.start + after as u64 * 16 == self.dequeue & !0xF;
        if ring.size == 0 || is_full || !mem.contains(address, 16) {
            eprintln!("[AetherVM] An event of the USB controller was lost.");
            return;
        }
        let at = address as usize;
        mem.write_u64(at, parameter);
        mem.write_u32(at + 8, status);
        mem.write_u32(at + 12, control | !ring.old_cycle as u32); // Last, as it makes it valid
        ring.old_cycle ^= after == 0;
        ring.next = after;
        self.interrupt();
    }

    /// Whether some more events fit.
    fn has_room(&self) -> bool {
        const SOME: u64 = 8;
        let Some(ring) = &self.events else { return true };
        let seen = (self.dequeue & !0xF).wrapping_sub(ring.start) / 16;
        let size = ring.size.max(1) as u64;
        (seen + size).wrapping_sub(ring.next as u64 + 1) % size > SOME
    }

    /// Whether there is more than the driver has said it has seen.
    fn has_unseen_events(&self) -> bool {
        let next = self.events.as_ref().map(|ring| ring.start + ring.next as u64 * 16);
        next.is_some_and(|next| next != self.dequeue & !0xF)
    }

    fn interrupt(&mut self) {
        const BUSY: u64 = 1 << 3;
        self.status |= STATUS_INTERRUPT;
        let is_on = self.interrupts & 2 != 0 && self.command & COMMAND_INTERRUPTS != 0;
        if self.dequeue & BUSY == 0 {
            self.dequeue |= BUSY;
            // Sending the message counts as handling it.
            self.interrupts |= !is_on as u32;
            self.has_interrupt |= is_on;
        }
    }

    fn run_commands(&mut self, mem: &GuestMemory) {
        if self.command & COMMAND_RUN == 0 {
            return;
        }
        while let Some(entry) = self.commands.take(mem) {
            let (result, slot) = self.run_command(&entry, mem);
            let control = (slot as u32) << 24 | COMMAND_EVENT << 10;
            self.send_event(entry.address, result << 24, control, mem);
        }
    }

    /// Returns the result and the slot it is about.
    fn run_command(&mut self, entry: &Entry, mem: &GuestMemory) -> (u32, usize) {
        let slot = (entry.control >> 24) as usize;
        let endpoint = (entry.control >> 16 & 31) as usize;
        match entry.kind() {
            NO_COMMAND => return (SUCCESS, 0),
            ENABLE_SLOT => {
                return match self.slots.iter().position(|slot| !slot.is_on) {
                    Some(free) => {
                        self.slots[free] = Slot { is_on: true, ..Slot::default() };
                        (SUCCESS, free + 1)
                    }
                    None => (NO_SLOTS, 0),
                };
            }
            _ => {}
        }
        if !(1..=SLOTS).contains(&slot) || !self.slots[slot - 1].is_on {
            return (SLOT_OFF, slot);
        }
        if entry.kind() == DISABLE_SLOT {
            (0..32).for_each(|endpoint| self.drop_pending(slot, endpoint, 0));
            self.slots[slot - 1] = Slot::default();
            return (SUCCESS, slot);
        }
        let Some(output) = self.context(slot, mem) else { return (ENTRY_ERROR, slot) };
        let input = entry.parameter & !0xF;
        let needs_input = matches!(entry.kind(), ADDRESS_DEVICE | CONFIGURE | EVALUATE);
        if needs_input && !mem.contains(input, CONTEXT * 33) {
            return (ENTRY_ERROR, slot);
        }
        let state_at = output as usize + 12;
        let set_state = |state: u32| mem.write_u32(state_at, state << 27 | slot as u32);
        let result = match entry.kind() {
            ADDRESS_DEVICE => {
                const WITHOUT_REQUEST: u32 = 1 << 9;
                copy(input + CONTEXT, output, mem);
                let port = mem.read_u32(output as usize + 4) >> 16 & 0xFF;
                self.slots[slot - 1].is_sound = port == SOUND_PORT && self.sound.is_some();
                let is_real = port == self.real_port() && self.real.is_some();
                self.slots[slot - 1].real = is_real.then_some(self.real_count);
                self.drop_pending(slot, CONTROL_ENDPOINT, 0);
                self.add_endpoint(slot, CONTROL_ENDPOINT, input, output, mem);
                set_state(if entry.control & WITHOUT_REQUEST != 0 { 1 } else { 2 });
                SUCCESS
            }
            CONFIGURE => {
                const REMOVE_ALL: u32 = 1 << 9;
                let is_removal = entry.control & REMOVE_ALL != 0;
                let flags = |at: usize| mem.read_u32(input as usize + at);
                let (removed, added) = if is_removal { (!3, 0) } else { (flags(0), flags(4)) };
                // Exact timing, as webcams need it, does not work with real devices yet.
                let is_timed = |endpoint: u32| {
                    let at = input + CONTEXT * (endpoint as u64 + 1) + 4;
                    mem.read_u32(at as usize) >> 3 & 3 == 1
                };
                let is_real = self.slots[slot - 1].real.is_some();
                if is_real && (2..32).any(|it| added >> it & 1 != 0 && is_timed(it)) {
                    return (NO_BANDWIDTH, slot);
                }
                for endpoint in 2..32 {
                    if (removed | added) >> endpoint & 1 != 0 {
                        self.drop_pending(slot, endpoint, 0);
                        self.slots[slot - 1].endpoints[endpoint] = None;
                        set_endpoint_state(output, endpoint, 0, mem);
                    }
                    if added >> endpoint & 1 != 0 {
                        self.add_endpoint(slot, endpoint, input, output, mem);
                    }
                }
                if !is_removal {
                    // How many descriptions of endpoints there are
                    let first = mem.read_u32((input + CONTEXT) as usize) & 0x1F << 27;
                    let old = mem.read_u32(output as usize) & !(0x1F << 27);
                    mem.write_u32(output as usize, old | first);
                }
                set_state(if is_removal { 2 } else { 3 });
                SUCCESS
            }
            EVALUATE => {
                let flags = mem.read_u32(input as usize + 4);
                if flags & 1 << CONTROL_ENDPOINT != 0 {
                    // Only the size of packets can change, which makes no difference here.
                    let at = CONTEXT + 4;
                    let val = mem.read_u32((input + CONTEXT + at) as usize);
                    mem.write_u32((output + at) as usize, val);
                }
                SUCCESS
            }
            RESET_ENDPOINT | STOP_ENDPOINT | MOVE_RING => {
                self.change_endpoint(entry, slot, endpoint, output, mem)
            }
            RESET_DEVICE => {
                self.drop_pending(slot, CONTROL_ENDPOINT, 0);
                for endpoint in 2..32 {
                    self.drop_pending(slot, endpoint, 0);
                    self.slots[slot - 1].endpoints[endpoint] = None;
                    set_endpoint_state(output, endpoint, 0, mem);
                }
                set_state(1);
                SUCCESS
            }
            _ => ENTRY_ERROR,
        };
        (result, slot)
    }

    fn change_endpoint(
        &mut self,
        entry: &Entry,
        slot: usize,
        endpoint: usize,
        output: u64,
        mem: &GuestMemory,
    ) -> u32 {
        let Some(mut ring) = self.slots[slot - 1].endpoints[endpoint] else { return WRONG_STATE };
        let state = endpoint_state(output, endpoint, mem);
        let is_allowed = match entry.kind() {
            RESET_ENDPOINT => state == HALTED,
            STOP_ENDPOINT => state == RUNNING,
            _ => state != RUNNING,
        };
        if !is_allowed {
            return WRONG_STATE;
        }
        let pending = &self.slots[slot - 1].pending[endpoint];
        if entry.kind() == MOVE_RING {
            ring = Ring::at(entry.parameter);
            match pending.iter().position(|it| it.start == ring) {
                // The driver only gives up what comes before.
                Some(count) => self.drop_first_pending(slot, endpoint, count),
                None => {
                    self.drop_pending(slot, endpoint, 0);
                    self.slots[slot - 1].endpoints[endpoint] = Some(ring);
                }
            }
        } else if let Some(first) = pending.front() {
            ring = first.start;
        }
        if entry.kind() == STOP_ENDPOINT {
            self.slots[slot - 1].due = None;
            // The transfer that has waited for something to report ends here.
            if let Some(waiting) = { ring }.take(mem) {
                let left = waiting.status & 0x1_FFFF;
                let control = (slot as u32) << 24 | (endpoint as u32) << 16 | TRANSFER_EVENT << 10;
                self.send_event(waiting.address, STOPPED << 24 | left, control, mem);
            }
        }
        mem.write_u64((output + endpoint as u64 * CONTEXT + 8) as usize, ring.address());
        set_endpoint_state(output, endpoint, PAUSED, mem);
        SUCCESS
    }

    /// Where the description of a slot's device is, followed by those of its endpoints.
    fn context(&self, slot: usize, mem: &GuestMemory) -> Option<u64> {
        let at = self.contexts + slot as u64 * 8;
        let address = mem.contains(at, 8).then(|| mem.read_u64(at as usize))?? & !0x3F;
        mem.contains(address, CONTEXT * 32).then_some(address)
    }

    fn add_endpoint(
        &mut self,
        slot: usize,
        endpoint: usize,
        input: u64,
        output: u64,
        mem: &GuestMemory,
    ) {
        let at = endpoint as u64 * CONTEXT;
        copy(input + CONTEXT + at, output + at, mem);
        set_endpoint_state(output, endpoint, RUNNING, mem);
        let ring = mem.read_u64((output + at + 8) as usize).unwrap_or(0);
        self.slots[slot - 1].endpoints[endpoint] = Some(Ring::at(ring));
    }

    /// The driver has something for an endpoint.
    fn start_endpoint(&mut self, slot: usize, endpoint: usize, mem: &GuestMemory) {
        if !(1..=SLOTS).contains(&slot) || self.command & COMMAND_RUN == 0 {
            return;
        }
        let Some(output) = self.context(slot, mem) else { return };
        if self.slots[slot - 1].endpoints[endpoint].is_none() {
            return;
        }
        if endpoint_state(output, endpoint, mem) == PAUSED {
            set_endpoint_state(output, endpoint, RUNNING, mem);
            self.check_pending(slot, endpoint, mem);
        }
        self.serve_endpoint(slot, endpoint, output, mem);
    }

    /// Gives up what is pending for the real device, except the first ones.
    fn drop_pending(&mut self, slot: usize, endpoint: usize, kept: usize) {
        for given_up in self.slots[slot - 1].pending[endpoint].drain(kept..) {
            if let Some(real) = &mut self.real {
                real.cancel(given_up.key);
            }
        }
    }

    fn drop_first_pending(&mut self, slot: usize, endpoint: usize, count: usize) {
        for given_up in self.slots[slot - 1].pending[endpoint].drain(..count) {
            if let Some(real) = &mut self.real {
                real.cancel(given_up.key);
            }
        }
    }

    fn drop_all_pending(&mut self) {
        for slot in 1..=SLOTS {
            (0..32).for_each(|endpoint| self.drop_pending(slot, endpoint, 0));
        }
    }

    /// While an endpoint is stopped, the driver may take transfers out of its ring again.
    fn check_pending(&mut self, slot: usize, endpoint: usize, mem: &GuestMemory) {
        let pending = &self.slots[slot - 1].pending[endpoint];
        let is_changed =
            |it: &Pending| { it.start }.take_transfer(mem).is_none_or(|now| now != it.entries);
        if let Some(index) = pending.iter().position(is_changed) {
            let start = pending[index].start;
            self.drop_pending(slot, endpoint, index);
            self.slots[slot - 1].endpoints[endpoint] = Some(start);
        }
    }

    /// Notes what the real device has answered, and whether it was unplugged.
    fn hear_from_real(&mut self, mem: &GuestMemory) {
        let Some(real) = &mut self.real else { return };
        let is_gone = real.is_gone();
        for (key, answer) in real.take_answers() {
            let mut pending = self.slots.iter_mut().flat_map(|slot| &mut slot.pending).flatten();
            if let Some(transfer) = pending.find(|it| it.key == key) {
                transfer.answer = Some(answer);
            }
        }
        if is_gone {
            self.disconnect_real(mem);
            self.fail_all_pending();
            self.real = None;
            self.real_source.lose();
        }
    }

    /// Lets the real device work on what the driver has for it, and hands over what is finished.
    fn serve_real(&mut self, slot: usize, endpoint: usize, output: u64, mem: &GuestMemory) {
        let from = (slot as u32) << 24 | (endpoint as u32) << 16 | TRANSFER_EVENT << 10;
        while endpoint_state(output, endpoint, mem) == RUNNING {
            let pending = &mut self.slots[slot - 1].pending[endpoint];
            if pending.front().is_some_and(|first| first.answer.is_some()) {
                if !self.has_room() {
                    self.alarm.set(clock::now() + Duration::from_millis(1));
                    return;
                }
                let first = self.slots[slot - 1].pending[endpoint].pop_front().unwrap();
                let result = first.answer.unwrap().map_err(|failure| match failure {
                    Failure::Stalled => STALLED,
                    Failure::Error => FAILED,
                });
                if result.is_err() {
                    set_endpoint_state(output, endpoint, HALTED, mem);
                    self.drop_pending(slot, endpoint, 0);
                    self.slots[slot - 1].endpoints[endpoint] = Some(first.start);
                }
                self.finish_transfer(&first.entries, result, first.is_input, from, mem);
                continue;
            }
            if pending.len() >= MOST_PENDING {
                return;
            }
            let Some(start) = self.slots[slot - 1].endpoints[endpoint] else { return };
            let mut after = start;
            let Some(entries) = after.take_transfer(mem) else { return };
            self.slots[slot - 1].endpoints[endpoint] = Some(after);
            let about = mem.read_u32((output + endpoint as u64 * CONTEXT) as usize);
            let is_there = self.slots[slot - 1].real == Some(self.real_count);
            let next = self.submit(is_there, endpoint, about >> 16 & 0xFF, start, entries, mem);
            self.slots[slot - 1].pending[endpoint].push_back(next);
        }
    }

    /// Sends a transfer to the real device, if that `is_there` still. `interval` is how often to ask
    /// it, as a power of 2.
    fn submit(
        &mut self,
        is_there: bool,
        endpoint: usize,
        interval: u32,
        start: Ring,
        entries: Vec<Entry>,
        mem: &GuestMemory,
    ) -> Pending {
        let request = entries.iter().find(|entry| entry.kind() == SETUP);
        let setup = request.map_or([0; 8], |entry| entry.parameter.to_le_bytes());
        let is_control = endpoint == CONTROL_ENDPOINT;
        let is_input = if is_control { setup[0] & 0x80 != 0 } else { endpoint % 2 == 1 };
        let parts = || entries.iter().filter(|entry| matches!(entry.kind(), NORMAL | DATA));
        let size: usize = parts().map(|entry| entry.status as usize & 0x1_FFFF).sum();
        let is_empty = request.is_none() && parts().next().is_none();
        let mut pending = Pending { key: 0, entries: Vec::new(), start, is_input, answer: None };
        match &mut self.real {
            _ if is_empty => pending.answer = Some(Ok(Vec::new())),
            Some(real) if is_there && size <= LARGEST_TRANSFER => {
                let mut data = Vec::new();
                if !is_input {
                    parts().for_each(|entry| read_part(entry, &mut data, mem));
                }
                let wanted = u16::from_le_bytes([setup[6], setup[7]]) as usize;
                // Slower devices count in milliseconds, faster ones in eighths of them.
                let is_slow = matches!(real.speed, Speed::Low | Speed::Full);
                let interval = 1 << interval.min(15) >> if is_slow { 3 } else { 0 };
                pending.key = real.submit(Transfer {
                    endpoint: endpoint as u8 / 2,
                    is_input,
                    setup,
                    length: if is_control { size.min(wanted) } else { size },
                    data,
                    interval,
                });
            }
            _ => pending.answer = Some(Err(Failure::Error)),
        }
        pending.entries = entries;
        pending
    }

    fn serve_endpoint(&mut self, slot: usize, endpoint: usize, output: u64, mem: &GuestMemory) {
        if self.slots[slot - 1].real.is_some() {
            return self.serve_real(slot, endpoint, output, mem);
        }
        let is_sound = self.slots[slot - 1].is_sound;
        if is_sound && endpoint == SOUND_ENDPOINT {
            return self.play(slot, output, mem);
        }
        while endpoint_state(output, endpoint, mem) == RUNNING {
            let Some(ring) = self.slots[slot - 1].endpoints[endpoint] else { return };
            let mut after = ring;
            let Some(entries) = after.take_transfer(mem) else { return };
            let result = match endpoint {
                CONTROL_ENDPOINT => match entries.iter().find(|entry| entry.kind() == SETUP) {
                    Some(setup) => {
                        let setup = setup.parameter.to_le_bytes();
                        match &mut self.sound {
                            Some(sound) if is_sound => sound.request(setup),
                            _ => self.mouse.request(setup),
                        }
                    }
                    None => Ok(Vec::new()),
                },
                REPORT_ENDPOINT if !is_sound => match self.mouse.take_report() {
                    Some(report) => Ok(report.to_vec()),
                    None => return, // It waits for one.
                },
                _ => Err(Stall),
            };
            self.slots[slot - 1].endpoints[endpoint] = Some(after);
            if result.is_err() {
                set_endpoint_state(output, endpoint, HALTED, mem);
            }
            let from = (slot as u32) << 24 | (endpoint as u32) << 16 | TRANSFER_EVENT << 10;
            self.finish_transfer(&entries, result.map_err(|_| STALLED), true, from, mem);
        }
    }

    /// Plays the packets whose time has come, one for each millisecond.
    fn play(&mut self, slot: usize, output: u64, mem: &GuestMemory) {
        let now = clock::now();
        while endpoint_state(output, SOUND_ENDPOINT, mem) == RUNNING {
            let Some(ring) = self.slots[slot - 1].endpoints[SOUND_ENDPOINT] else { return };
            let mut after = ring;
            let Some(entries) = after.take_transfer(mem) else {
                self.slots[slot - 1].was_empty = true;
                return;
            };
            let wait = self.time_until(entries[0].control);
            let state = &mut self.slots[slot - 1];
            let was_empty = std::mem::take(&mut state.was_empty);
            let goes_on = |due: &Instant| !was_empty || *due + SOUND_BREAK > now;
            let due = state.due.filter(goes_on).unwrap_or(now + wait);
            state.due = Some(due);
            if due > now || !self.has_room() {
                self.alarm.set(due.max(now) + SOUND_DELAY);
                return;
            }
            let state = &mut self.slots[slot - 1];
            state.due = Some(due + PACKET_TIME);
            state.endpoints[SOUND_ENDPOINT] = Some(after);
            let from = (slot as u32) << 24 | (SOUND_ENDPOINT as u32) << 16 | TRANSFER_EVENT << 10;
            self.play_packet(&entries, from, mem);
        }
    }

    /// How long it takes until the moment that the driver has chosen for a packet.
    fn time_until(&self, control: u32) -> Duration {
        const FRAMES: u32 = 2048;
        let now = (self.time().as_millis() % FRAMES as u128) as u32;
        let left = (control >> 20).wrapping_sub(now) % FRAMES;
        let is_ahead = control & AT_ONCE == 0 && left < FRAMES / 2;
        Duration::from_millis(if is_ahead { left as u64 } else { 0 })
    }

    fn play_packet(&mut self, entries: &[Entry], from: u32, mem: &GuestMemory) {
        const IS_EVENT_DATA: u32 = 1 << 2;
        const LARGEST: usize = 1023;
        let mut samples = Vec::new();
        for entry in entries {
            if entry.kind() == EVENT_DATA {
                if entry.control & REPORT_END != 0 {
                    let status = SUCCESS << 24 | samples.len() as u32;
                    self.send_event(entry.parameter, status, from | IS_EVENT_DATA, mem);
                }
                continue;
            }
            read_part(entry, &mut samples, mem);
            samples.truncate(LARGEST);
            if entry.control & REPORT_END != 0 {
                self.send_event(entry.address, SUCCESS << 24, from, mem);
            }
        }
        if let Some(sound) = &mut self.sound {
            sound.play(&samples);
        }
    }

    /// Hands over the data and tells the driver what it wants to know. `result` can be the number of
    /// what went wrong.
    fn finish_transfer(
        &mut self,
        entries: &[Entry],
        result: Result<Vec<u8>, u32>,
        is_input: bool,
        from: u32,
        mem: &GuestMemory,
    ) {
        const IS_EVENT_DATA: u32 = 1 << 2;
        let data = match result {
            Ok(data) => data,
            Err(problem) => {
                let failed = entries.iter().find(|entry| entry.kind() != SETUP);
                if let Some(entry) = failed.or(entries.first()) {
                    let left = entry.status & 0x1_FFFF;
                    self.send_event(entry.address, problem << 24 | left, from, mem);
                }
                return;
            }
        };
        let mut rest = &data[..];
        let (mut moved, mut is_short, mut is_told) = (0, false, false);
        for entry in entries {
            let size = entry.status & 0x1_FFFF;
            let mut left = 0;
            match entry.kind() {
                SETUP | STATUS => (is_short, is_told) = (false, false),
                DATA | NORMAL => {
                    let (part, next) = rest.split_at(rest.len().min(size as usize));
                    const TO_DEVICE_IS_ZERO: u32 = 1 << 16;
                    let is_to_driver =
                        entry.kind() == NORMAL || entry.control & TO_DEVICE_IS_ZERO != 0;
                    if is_input && is_to_driver {
                        if mem.contains(entry.parameter, part.len() as u64) {
                            mem.write_bytes(entry.parameter as usize, part);
                        }
                        rest = next;
                        left = size - part.len() as u32;
                        is_short |= left > 0;
                    }
                    moved += size - left;
                }
                _ => {}
            }
            let is_wanted = entry.control & REPORT_END != 0
                || is_short && entry.control & REPORT_SHORT != 0;
            if is_told || !is_wanted {
                continue;
            }
            is_told = true;
            let result = if is_short { SHORT } else { SUCCESS };
            if entry.kind() == EVENT_DATA {
                let status = result << 24 | std::mem::take(&mut moved);
                self.send_event(entry.parameter, status, from | IS_EVENT_DATA, mem);
            } else {
                self.send_event(entry.address, result << 24 | left, from, mem);
            }
        }
    }
}

/// Adds what an entry has for the device.
fn read_part(entry: &Entry, data: &mut Vec<u8>, mem: &GuestMemory) {
    let start = data.len();
    let size = entry.status as usize & 0x1_FFFF;
    data.resize(start + size, 0);
    if entry.control & HOLDS_DATA != 0 {
        let own = entry.parameter.to_le_bytes();
        let size = size.min(own.len());
        data[start..start + size].copy_from_slice(&own[..size]);
    } else if mem.contains(entry.parameter, size as u64) {
        mem.read_bytes(entry.parameter as usize, &mut data[start..]);
    }
}

fn copy(from: u64, to: u64, mem: &GuestMemory) {
    let mut bytes = [0; CONTEXT as usize];
    mem.read_bytes(from as usize, &mut bytes);
    mem.write_bytes(to as usize, &bytes);
}

fn endpoint_state(output: u64, endpoint: usize, mem: &GuestMemory) -> u32 {
    mem.read_u32((output + endpoint as u64 * CONTEXT) as usize) & 7
}

fn set_endpoint_state(output: u64, endpoint: usize, state: u32, mem: &GuestMemory) {
    let at = (output + endpoint as u64 * CONTEXT) as usize;
    mem.write_u32(at, mem.read_u32(at) & !7 | state);
}

impl PciDevice for Xhci {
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
        if size == 8 {
            val |= (self.read_register(register + 4) as u64) << 32;
        }
        val >> ((offset & 3) * 8)
    }

    fn write(&mut self, offset: u32, size: u8, val: u64, mem: &GuestMemory) {
        if size < 4 || offset % 4 != 0 {
            return; // Not allowed
        }
        if size == 8 {
            // The lower half can have an effect at once.
            self.write_register(offset + 4, (val >> 32) as u32, mem);
        }
        self.write_register(offset, val as u32, mem);
    }

    fn poll(&mut self, mem: &GuestMemory) {
        self.change_real(mem);
        if self.command & COMMAND_RUN == 0 {
            return;
        }
        if self.has_unseen_events() {
            self.interrupt();
        }
        self.tell_wrap(mem);
        self.hear_from_real(mem);
        for slot in 1..=SLOTS {
            let state = &self.slots[slot - 1];
            if state.real.is_some() {
                let Some(output) = self.context(slot, mem) else { continue };
                for endpoint in 1..32 {
                    if !self.slots[slot - 1].pending[endpoint].is_empty() {
                        self.serve_real(slot, endpoint, output, mem);
                    }
                }
                continue;
            }
            let endpoint = if state.is_sound { SOUND_ENDPOINT } else { REPORT_ENDPOINT };
            if state.endpoints[endpoint].is_none() {
                continue;
            }
            if let Some(output) = self.context(slot, mem) {
                self.serve_endpoint(slot, endpoint, output, mem);
            }
        }
    }

    fn take_msi(&mut self) -> Option<Msi> {
        std::mem::take(&mut self.has_interrupt).then(|| self.config.msi(MSI_CAP)).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio_snd::Playback;
    use crate::wake::WakeQueue;
    use std::sync::Arc;

    const COMMANDS: usize = 0x1000;
    const EVENTS: usize = 0x2000;
    const INPUT: usize = 0x3000;
    const OUTPUT: usize = 0x4000;
    const CONTROL_RING: usize = 0x5000;
    const REPORT_RING: usize = 0x6000;

    fn no_real_device() -> UsbPort {
        UsbPort::new(crate::devices::usb_ip::SERVER, Waker::new(&Arc::default(), 0))
    }

    fn put(mem: &GuestMemory, at: usize, parameter: u64, status: u32, control: u32) {
        mem.write_u64(at, parameter);
        mem.write_u32(at + 8, status);
        mem.write_u32(at + 12, control | CYCLE);
    }

    /// The parameter, status and control fields of an event
    fn event(mem: &GuestMemory, index: usize) -> (u64, u32, u32) {
        let at = EVENTS + index * 16;
        (mem.read_u64(at).unwrap(), mem.read_u32(at + 8), mem.read_u32(at + 12))
    }

    #[test]
    fn a_driver_finds_the_mouse_and_hears_from_it() {
        let mem = GuestMemory::for_tests(0x10000);
        let queue = Arc::new(WakeQueue::default());
        let (mut usb, mouse) = Xhci::new(Waker::new(&queue, 0), None, no_real_device());
        mem.write_u64(0x7000, EVENTS as u64);
        mem.write_u32(0x7008, 16);
        mem.write_u64(0x7108, OUTPUT as u64); // Slot 1
        for (register, val) in [
            (0x1028, 1),
            (0x1038, EVENTS as u64),
            (0x1030, 0x7000),
            (0x1020, 2),
            (0x58, COMMANDS as u64 | 1),
            (0x70, 0x7100),
            (0x40, (COMMAND_RUN | COMMAND_INTERRUPTS) as u64),
        ] {
            usb.write(register, 8, val, &mem);
        }
        assert_eq!(event(&mem, 0), (1 << 24, SUCCESS << 24, PORT_EVENT << 10 | 1));
        assert!(std::mem::take(&mut usb.has_interrupt));
        // Answered without looking: the next interrupt comes, but not at once.
        usb.write(0x1038, 8, EVENTS as u64 | 1 << 3, &mem);
        assert!(!usb.has_interrupt);
        queue.wait();
        usb.poll(&mem);
        assert!(std::mem::take(&mut usb.has_interrupt));
        usb.write(0x1038, 8, EVENTS as u64 + 16 | 1 << 3, &mem);
        usb.poll(&mem);
        assert!(!usb.has_interrupt);
        usb.write(PORTS, 4, (PORT_POWER | PORT_RESET) as u64, &mem);
        assert!(usb.read(PORTS, 4) as u32 & PORT_ENABLED != 0);

        mem.write_u64(INPUT + 0x48, CONTROL_RING as u64 | 1);
        mem.write_u64(INPUT + 0x20 + 3 * 0x20 + 8, REPORT_RING as u64 | 1);
        mem.write_u32(INPUT + 4, 1 << 3 | 1);
        put(&mem, COMMANDS, 0, 0, ENABLE_SLOT << 10);
        put(&mem, COMMANDS + 16, INPUT as u64, 0, 1 << 24 | ADDRESS_DEVICE << 10);
        put(&mem, COMMANDS + 32, INPUT as u64, 0, 1 << 24 | CONFIGURE << 10);
        usb.write(DOORBELLS, 4, 0, &mem);
        for (i, command) in [COMMANDS, COMMANDS + 16, COMMANDS + 32].into_iter().enumerate() {
            let expected = (command as u64, SUCCESS << 24, 1 << 24 | COMMAND_EVENT << 10 | 1);
            assert_eq!(event(&mem, 2 + i), expected);
        }
        assert_eq!(mem.read_u32(OUTPUT + 12), 3 << 27 | 1);

        // Asks for 64 bytes of the 18 that describe the device, in the way of Windows.
        let setup = u64::from_le_bytes([0x80, 6, 0, 1, 0, 0, 64, 0]);
        put(&mem, CONTROL_RING, setup, 8, SETUP << 10 | 1 << 6);
        put(&mem, CONTROL_RING + 16, 0x8000, 64, DATA << 10 | 1 << 16 | CHAINED);
        put(&mem, CONTROL_RING + 32, 0x77, 0, EVENT_DATA << 10 | REPORT_END);
        put(&mem, CONTROL_RING + 48, 0, 0, STATUS << 10 | REPORT_END);
        usb.write(DOORBELLS + 4, 4, 1, &mem);
        let from = 1 << 24 | 1 << 16 | TRANSFER_EVENT << 10 | 1;
        assert_eq!(event(&mem, 5), (0x77, SHORT << 24 | 18, from | 1 << 2));
        assert_eq!(event(&mem, 6), (CONTROL_RING as u64 + 48, SUCCESS << 24, from));
        assert_eq!(mem.read_u16(0x8000), 0x0112);

        put(&mem, REPORT_RING, 0x9000, 6, NORMAL << 10 | REPORT_END);
        usb.write(DOORBELLS + 4, 4, 3, &mem);
        assert_eq!(event(&mem, 7).2, 0); // Nothing has happened yet.
        mouse.button(0, true);
        usb.poll(&mem);
        assert_eq!(event(&mem, 7).0, REPORT_RING as u64);
        assert_eq!(mem.read_u32(0x9000) & 0xFF, 1);

        // An unknown request halts the endpoint until the driver has moved on.
        put(&mem, CONTROL_RING + 64, u64::from_le_bytes([0xC0, 9, 0, 0, 0, 0, 0, 0]), 8, SETUP << 10);
        put(&mem, CONTROL_RING + 80, 0, 0, STATUS << 10 | REPORT_END);
        usb.write(DOORBELLS + 4, 4, 1, &mem);
        assert_eq!(event(&mem, 8).1 >> 24, STALLED);
        assert_eq!(endpoint_state(OUTPUT as u64, 1, &mem), HALTED);
    }

    #[test]
    fn sound_packets_are_played_in_time() {
        const SLOT_AND_PORT: usize = INPUT + 0x20 + 4;
        let mem = GuestMemory::for_tests(0x10000);
        let queue = Arc::new(WakeQueue::default());
        let playback = Playback::new(Waker::new(&queue, 1));
        let sound = UsbSound::new(Arc::clone(&playback));
        let (mut usb, _mouse) = Xhci::new(Waker::new(&queue, 0), Some(sound), no_real_device());
        mem.write_u64(0x7000, EVENTS as u64);
        mem.write_u32(0x7008, 64);
        mem.write_u64(0x7108, OUTPUT as u64);
        mem.write_u32(SLOT_AND_PORT, SOUND_PORT << 16);
        mem.write_u64(INPUT + 0x48, CONTROL_RING as u64 | 1);
        mem.write_u64(INPUT + 0x20 + 2 * 0x20 + 8, REPORT_RING as u64 | 1);
        mem.write_u32(INPUT + 4, 1 << 2 | 1);
        put(&mem, COMMANDS, 0, 0, ENABLE_SLOT << 10);
        put(&mem, COMMANDS + 16, INPUT as u64, 0, 1 << 24 | ADDRESS_DEVICE << 10);
        put(&mem, COMMANDS + 32, INPUT as u64, 0, 1 << 24 | CONFIGURE << 10);
        // Switches the sound on.
        let setup = u64::from_le_bytes([0x01, 11, 1, 0, 1, 0, 0, 0]);
        put(&mem, CONTROL_RING, setup, 8, SETUP << 10 | HOLDS_DATA);
        put(&mem, CONTROL_RING + 16, 0, 0, STATUS << 10);
        for (register, val) in [
            (0x1028, 1),
            (0x1038, EVENTS as u64),
            (0x1030, 0x7000),
            (0x58, COMMANDS as u64 | 1),
            (0x70, 0x7100),
            (0x40, COMMAND_RUN as u64),
            (DOORBELLS, 0),
            (DOORBELLS + 4, 1),
        ] {
            usb.write(register, 8, val, &mem);
        }
        assert!(playback.playing().is_some());

        const SOUND: u32 = 5;
        for i in 0..40 {
            put(&mem, REPORT_RING + i * 16, 0x9000, 192, SOUND << 10 | REPORT_END | AT_ONCE);
        }
        mem.write_u32(0x9000, 0x1234_5678);
        let before = Instant::now();
        usb.write(DOORBELLS + 4, 4, SOUND_ENDPOINT as u64, &mem);
        // Two ports and three commands came before.
        assert_eq!(event(&mem, 5).0, REPORT_RING as u64);
        assert_eq!(event(&mem, 5 + 39).2, 0);
        while event(&mem, 5 + 39).2 == 0 {
            queue.wait();
            usb.poll(&mem);
            assert!(before.elapsed() < Duration::from_secs(5));
        }
        assert!(before.elapsed() >= Duration::from_millis(39));
        let mut output = [0; 192];
        assert_eq!(playback.take(&mut output), 192);
        assert_eq!(output[..4], 0x1234_5678u32.to_le_bytes());
        assert!(usb.read(RUNTIME, 4) >= 39 * 8);
    }

    #[test]
    fn a_real_device_works_and_can_be_unplugged() {
        use crate::devices::usb_ip::tests as usb_ip;
        const READ_RING: usize = 0x6800;
        const NO_OP: u32 = 8;
        // It answers what it was sent, but only once it has got two pieces.
        let server = usb_ip::serve(3, |mut connection| {
            let request = |connection: &mut _| usb_ip::read_request(connection).unwrap();
            let (words, setup, _) = request(&mut connection);
            assert_eq!((words[4], setup[1]), (0, 6));
            usb_ip::reply(&mut connection, words[1], 0, &[18, 1, 0, 2]);
            let first = request(&mut connection);
            let second = request(&mut connection);
            assert_eq!((first.0[4], second.0[4]), (1, 1));
            usb_ip::reply(&mut connection, second.0[1], 0, &[]);
            usb_ip::reply(&mut connection, first.0[1], 0, &[]);
            let read = request(&mut connection);
            assert_eq!((read.0[3], read.0[4], read.0[6]), (1, 1, 4096));
            usb_ip::reply(&mut connection, read.0[1], 0, &[first.2, second.2].concat());
            let read = request(&mut connection);
            let given_up = request(&mut connection);
            assert_eq!((given_up.0[0], given_up.0[5]), (2, read.0[1]));
            let read = request(&mut connection);
            usb_ip::reply(&mut connection, read.0[1], -32, &[]);
            request(&mut connection); // Unplugged while it works on this
        });
        let mem = GuestMemory::for_tests(0x10000);
        let queue = Arc::new(WakeQueue::default());
        let waker = Waker::new(&queue, 0);
        let source = UsbPort::new(server, waker.clone());
        let (mut usb, _mouse) = Xhci::new(waker, None, source.clone());
        let port = PORTS + (REAL_PORT - 1) * 16;
        source.choose(Some(usb_ip::ID));
        while usb.read(port, 4) as u32 & PORT_CONNECTED == 0 {
            queue.wait();
            usb.poll(&mem);
        }
        assert_eq!(usb.read(port, 4) as u32 >> PORT_SPEED & 15, 3);

        mem.write_u64(0x7000, EVENTS as u64);
        mem.write_u32(0x7008, 64);
        mem.write_u64(0x7108, OUTPUT as u64);
        mem.write_u32(INPUT + 0x24, REAL_PORT << 16);
        mem.write_u64(INPUT + 0x48, CONTROL_RING as u64 | 1);
        mem.write_u32(INPUT + 0x20 + 2 * 0x20 + 4, 2 << 3);
        mem.write_u64(INPUT + 0x20 + 2 * 0x20 + 8, REPORT_RING as u64 | 1);
        mem.write_u32(INPUT + 0x20 + 3 * 0x20 + 4, 6 << 3);
        mem.write_u64(INPUT + 0x20 + 3 * 0x20 + 8, READ_RING as u64 | 1);
        mem.write_u32(INPUT + 4, 3 << 2 | 1);
        put(&mem, COMMANDS, 0, 0, ENABLE_SLOT << 10);
        put(&mem, COMMANDS + 16, INPUT as u64, 0, 1 << 24 | ADDRESS_DEVICE << 10);
        put(&mem, COMMANDS + 32, INPUT as u64, 0, 1 << 24 | CONFIGURE << 10);
        for (register, val) in [
            (0x1028, 1),
            (0x1038, EVENTS as u64),
            (0x1030, 0x7000),
            (0x58, COMMANDS as u64 | 1),
            (0x70, 0x7100),
            (0x40, COMMAND_RUN as u64),
            (DOORBELLS, 0),
        ] {
            usb.write(register, 8, val, &mem);
        }
        // Two ports and three commands
        let mut next = 5;
        assert_eq!(event(&mem, next - 1).1, SUCCESS << 24);
        let mut wait = |usb: &mut Xhci| {
            while event(&mem, next).2 == 0 {
                queue.wait();
                usb.poll(&mem);
            }
            next += 1;
            event(&mem, next - 1)
        };

        let setup = u64::from_le_bytes([0x80, 6, 0, 1, 0, 0, 18, 0]);
        put(&mem, CONTROL_RING, setup, 8, SETUP << 10 | HOLDS_DATA);
        put(&mem, CONTROL_RING + 16, 0x8000, 18, DATA << 10 | 1 << 16);
        put(&mem, CONTROL_RING + 32, 0, 0, STATUS << 10 | REPORT_END);
        usb.write(DOORBELLS + 4, 4, 1, &mem);
        assert_eq!(wait(&mut usb).1, SUCCESS << 24);
        assert_eq!(mem.read_u32(0x8000), 0x0200_0112);

        // One piece in two parts, and another one
        mem.write_u32(0x9000, 0x4433_2211);
        put(&mem, REPORT_RING, 0x9000, 3, NORMAL << 10 | CHAINED);
        put(&mem, REPORT_RING + 16, 0x9003, 1, NORMAL << 10 | REPORT_END);
        put(&mem, REPORT_RING + 32, 0x9001, 2, NORMAL << 10 | REPORT_END);
        usb.write(DOORBELLS + 4, 4, 2, &mem);
        // They are finished in the right order.
        assert_eq!(wait(&mut usb).0, REPORT_RING as u64 + 16);
        assert_eq!(wait(&mut usb), (REPORT_RING as u64 + 32, SUCCESS << 24, 1 << 24 | 2 << 16 | TRANSFER_EVENT << 10 | 1));
        put(&mem, READ_RING, 0xA000, 4096, NORMAL << 10 | REPORT_END | REPORT_SHORT);
        usb.write(DOORBELLS + 4, 4, 3, &mem);
        assert_eq!(wait(&mut usb).1, SHORT << 24 | (4096 - 6));
        assert_eq!(mem.read_u64(0xA000), Some(0x3322_4433_2211));

        // The driver stops it, and takes the transfer back.
        put(&mem, READ_RING + 16, 0xA000, 512, NORMAL << 10 | REPORT_END);
        usb.write(DOORBELLS + 4, 4, 3, &mem);
        put(&mem, COMMANDS + 48, 0, 0, 1 << 24 | 3 << 16 | STOP_ENDPOINT << 10);
        usb.write(DOORBELLS, 4, 0, &mem);
        assert_eq!(wait(&mut usb).1, STOPPED << 24 | 512);
        assert_eq!(wait(&mut usb).1, SUCCESS << 24);
        assert_eq!(mem.read_u64(OUTPUT + 3 * 0x20 + 8), Some(READ_RING as u64 + 16 | 1));
        put(&mem, READ_RING + 16, 0, 0, NO_OP << 10);
        put(&mem, READ_RING + 32, 0xA000, 512, NORMAL << 10 | REPORT_END);
        usb.write(DOORBELLS + 4, 4, 3, &mem);
        // The next one stalls.
        assert_eq!(wait(&mut usb).1, STALLED << 24 | 512);
        assert_eq!(endpoint_state(OUTPUT as u64, 3, &mem), HALTED);
        put(&mem, COMMANDS + 64, 0, 0, 1 << 24 | 3 << 16 | RESET_ENDPOINT << 10);
        put(&mem, COMMANDS + 80, READ_RING as u64 + 48 | 1, 0, 1 << 24 | 3 << 16 | MOVE_RING << 10);
        usb.write(DOORBELLS, 4, 0, &mem);
        assert_eq!((wait(&mut usb).1, wait(&mut usb).1), (SUCCESS << 24, SUCCESS << 24));

        put(&mem, READ_RING + 48, 0xA000, 512, NORMAL << 10 | REPORT_END);
        usb.write(DOORBELLS + 4, 4, 3, &mem);
        let mut last = [wait(&mut usb), wait(&mut usb)];
        last.sort_by_key(|event| event.2 >> 10 & 0x3F);
        assert_eq!(last[0].1, FAILED << 24 | 512);
        assert_eq!(last[1].0, (REAL_PORT as u64) << 24);
        assert_eq!(usb.read(port, 4) as u32 & PORT_CONNECTED, 0);
        assert_eq!(source.device(), Some((usb_ip::ID, false)));
    }
}
