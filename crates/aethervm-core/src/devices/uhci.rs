//! The USB controller of old PCs (UHCI, part of Intel's PIIX3), for systems from before USB 3.
//! The mouse is on its first port, and the sound card, if there is one, on the second.
//!
//! Once each millisecond, a real one goes through lists in memory that tell what to send and to
//! receive. As that is rarely anything new, this one looks less often and then catches up.

use crate::clock;
use super::pci::{ConfigSpace, Msi, PciDevice};
use super::usb_mouse::{Stall, UsbDevice, UsbMouse, UsbMouseDevice};
use super::usb_sound::UsbSound;
use crate::memory::GuestMemory;
use crate::wake::{Alarm, Waker};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const COMMAND: usize = 0x04;
const COMMAND_PORTS: u16 = 1;
const COMMAND_MASTER: u16 = 4;
const INTERRUPT_PIN: usize = 0x3D;
const PORTS_BAR: usize = 0x20;
const PORTS: u32 = 32;

// Registers
const RUN: u32 = 0x00;
const STATUS: u32 = 0x02;
const INTERRUPTS: u32 = 0x04;
const FRAME: u32 = 0x06;
const LIST_LOW: u32 = 0x08;
const LIST_HIGH: u32 = 0x0A;
const PACE: u32 = 0x0C;
const FIRST_PORT: u32 = 0x10;

const RUN_START: u16 = 1 << 0;
const RUN_RESET: u16 = 1 << 1;
const RUN_RESET_ALL: u16 = 1 << 2;

const STATUS_DONE: u16 = 1 << 0;
const STATUS_ERROR: u16 = 1 << 1;
const STATUS_HALTED: u16 = 1 << 5;
/// These are cleared by writing 1.
const STATUS_EVENTS: u16 = 0x1F;

const WANTS_ERROR: u16 = 1 << 0;
const WANTS_DONE: u16 = 1 << 2;
const WANTS_SHORT: u16 = 1 << 3;

const PORT_CONNECTED: u16 = 1 << 0;
const PORT_CONNECTED_CHANGE: u16 = 1 << 1;
const PORT_ENABLED: u16 = 1 << 2;
const PORT_ENABLED_CHANGE: u16 = 1 << 3;
const PORT_ALWAYS: u16 = 1 << 7;
const PORT_RESET: u16 = 1 << 9;
/// Wake up, reset and sleep
const PORT_KEPT: u16 = 1 << 6 | PORT_RESET | 1 << 12;

// Links in memory
const LINK_END: u32 = 1 << 0;
const LINK_QUEUE: u32 = 1 << 1;
/// Go on with the same queue
const LINK_DEEPER: u32 = 1 << 2;

// The second word of a transfer
const LENGTH: u32 = 0x7FF;
const NO_ANSWER: u32 = 1 << 18;
const NOT_YET: u32 = 1 << 19;
const STALLED: u32 = 1 << 22;
const ACTIVE: u32 = 1 << 23;
const TELL: u32 = 1 << 24;
const TELL_SHORT: u32 = 1 << 29;

const SETUP: u8 = 0x2D;
const IN: u8 = 0x69;

const FRAME_TIME: Duration = Duration::from_millis(1);
/// How often to look while nothing happens, and how often while something does
const QUIET_TIME: Duration = Duration::from_millis(4);
/// Time beyond this is not caught up with.
const MOST_FRAMES: u32 = 64;
/// How many entries of the lists are looked at in a millisecond. Drivers let the last queue lead
/// back to an earlier one, to use the whole time.
const MOST_STEPS: usize = 256;

/// What came of a transfer.
#[derive(Debug, PartialEq)]
enum Answer {
    Data(Vec<u8>),
    Taken,
    NotYet,
    Stalled,
    Nobody,
}

enum Device {
    Mouse(UsbMouseDevice),
    Sound(UsbSound),
}

impl Device {
    fn common(&mut self) -> &mut dyn UsbDevice {
        match self {
            Self::Mouse(mouse) => mouse,
            Self::Sound(sound) => sound,
        }
    }
}

struct Port {
    device: Option<Device>,
    status: u16,
    address: u8,
    /// The request that is being answered, what is left of the answer, and if it is not known
    request: [u8; 8],
    answer: Vec<u8>,
    is_stalled: bool,
}

impl Port {
    fn new(device: Option<Device>) -> Self {
        let mut port = Self {
            device,
            status: 0,
            address: 0,
            request: [0; 8],
            answer: Vec::new(),
            is_stalled: false,
        };
        port.connect();
        port
    }

    /// The state after the controller was switched on
    fn connect(&mut self) {
        self.status = PORT_ALWAYS;
        if self.device.is_some() {
            self.status |= PORT_CONNECTED | PORT_CONNECTED_CHANGE;
        }
        self.reset();
    }

    fn reset(&mut self) {
        self.address = 0;
        self.answer.clear();
        self.is_stalled = false;
        if let Some(device) = &mut self.device {
            device.common().reset();
        }
    }

    fn write(&mut self, val: u16) {
        self.status &= !(val & (PORT_CONNECTED_CHANGE | PORT_ENABLED_CHANGE));
        let had_reset = self.status & PORT_RESET != 0;
        self.status = self.status & !PORT_KEPT | val & PORT_KEPT;
        if val & PORT_RESET != 0 {
            self.status &= !PORT_ENABLED;
            if !had_reset {
                self.reset();
            }
        } else if self.device.is_some() {
            self.status = self.status & !PORT_ENABLED | val & PORT_ENABLED;
        }
    }

    fn transfer(&mut self, kind: u8, endpoint: u8, data: &[u8], room: usize) -> Answer {
        let Some(device) = &mut self.device else { return Answer::Nobody };
        match (endpoint, kind) {
            (0, SETUP) => {
                let Ok(request) = data.try_into() else { return Answer::Stalled };
                self.request = request;
                let answer = device.common().request(request);
                self.is_stalled = answer == Err(Stall);
                self.answer = answer.unwrap_or_default();
                Answer::Taken
            }
            (0, _) if self.is_stalled => Answer::Stalled,
            (0, IN) => {
                const SET_ADDRESS: [u8; 2] = [0x00, 5];
                if self.request[..2] == SET_ADDRESS {
                    // It uses the new address from here on.
                    self.address = self.request[2] & 0x7F;
                }
                let rest = self.answer.split_off(room.min(self.answer.len()));
                Answer::Data(std::mem::replace(&mut self.answer, rest))
            }
            (0, _) => Answer::Taken,
            (1, _) => match (device, kind) {
                (Device::Mouse(mouse), IN) => match mouse.take_report() {
                    Some(report) => Answer::Data(report[..room.min(report.len())].to_vec()),
                    None => Answer::NotYet,
                },
                (Device::Sound(sound), kind) if kind != IN => {
                    sound.play(data);
                    Answer::Taken
                }
                _ => Answer::Stalled,
            },
            _ => Answer::Stalled,
        }
    }
}

/// How to go on after a transfer.
enum Next {
    /// It is done, and this comes next in its queue.
    Done(u32),
    /// It stays where it is.
    Stay,
}

pub struct Uhci {
    config: ConfigSpace,
    run: u16,
    status: u16,
    /// Whether a transfer is done that wanted to tell, and whether one was shorter than expected
    is_done: bool,
    is_short: bool,
    interrupts: u16,
    frame: u16,
    list: u32,
    pace: u8,
    ports: [Port; 2],
    /// When the next frame starts, while it runs
    next: Option<Instant>,
    alarm: Alarm,
}

impl Uhci {
    /// Returns the controller, and the handle for the mouse. `waker` has it look at its lists.
    pub fn new(waker: Waker, sound: Option<UsbSound>) -> (Self, UsbMouse) {
        let mut config = ConfigSpace::new(0x8086, 0x7020, 0x0C_0300);
        config.set_writable(COMMAND, &[(COMMAND_PORTS | COMMAND_MASTER) as u8, 0x04]);
        config.set(PORTS_BAR, &[1]);
        config.set_writable(PORTS_BAR, &[!(PORTS as u8 - 1), 0xFF, 0xFF, 0xFF]);
        config.set(INTERRUPT_PIN, &[1]);
        config.set_writable(INTERRUPT_PIN - 1, &[0xFF]);
        config.set(0x60, &[0x10]); // USB 1.0
        config.set(0xC1, &[0x20]); // Help for systems without a USB driver, which is not there
        config.set_writable(0xC0, &[0xFF, 0x3F]);
        let mouse = UsbMouseDevice::default();
        let handle = mouse.handle(waker.clone());
        let ports = [Port::new(Some(Device::Mouse(mouse))), Port::new(sound.map(Device::Sound))];
        let mut controller = Self {
            config,
            run: 0,
            status: 0,
            is_done: false,
            is_short: false,
            interrupts: 0,
            frame: 0,
            list: 0,
            pace: 0,
            ports,
            next: None,
            alarm: Alarm::new(waker),
        };
        controller.reset();
        (controller, handle)
    }

    fn reset(&mut self) {
        (self.run, self.status, self.interrupts) = (0, STATUS_HALTED, 0);
        (self.is_done, self.is_short) = (false, false);
        (self.frame, self.list, self.pace) = (0, 0, 0x40);
        self.next = None;
        self.ports.iter_mut().for_each(Port::connect);
    }

    fn read_register(&self, register: u32) -> u16 {
        match register {
            RUN => self.run,
            STATUS => self.status,
            INTERRUPTS => self.interrupts,
            FRAME => self.frame,
            LIST_LOW => self.list as u16,
            LIST_HIGH => (self.list >> 16) as u16,
            PACE => self.pace as u16,
            _ => match self.ports.get((register.wrapping_sub(FIRST_PORT) / 2) as usize) {
                Some(port) => port.status,
                None => 0xFFFF, // Drivers find out in this way how many ports there are.
            },
        }
    }

    fn write_register(&mut self, register: u32, val: u16) {
        match register {
            RUN => self.write_run(val),
            STATUS => {
                self.status &= !(val & STATUS_EVENTS);
                if val & STATUS_DONE != 0 {
                    (self.is_done, self.is_short) = (false, false);
                }
            }
            INTERRUPTS => self.interrupts = val & 0xF,
            FRAME if self.next.is_none() => self.frame = val & 0x7FF,
            LIST_LOW => self.list = self.list & 0xFFFF_0000 | (val & 0xF000) as u32,
            LIST_HIGH => self.list = self.list & 0xFFFF | (val as u32) << 16,
            PACE => self.pace = val as u8 & 0x7F,
            _ => {
                let port = (register.wrapping_sub(FIRST_PORT) / 2) as usize;
                if let Some(port) = self.ports.get_mut(port) {
                    port.write(val);
                }
            }
        }
    }

    fn write_run(&mut self, val: u16) {
        if val & (RUN_RESET | RUN_RESET_ALL) != 0 {
            self.reset();
            // The system ends the reset of the bus itself.
            self.run = val & RUN_RESET_ALL;
            return;
        }
        self.run = val & 0xFF;
        if val & RUN_START == 0 {
            self.next = None;
            self.status |= STATUS_HALTED;
        } else if self.next.is_none() {
            let now = clock::now();
            self.next = Some(now);
            self.status &= !STATUS_HALTED;
            self.alarm.set(now + FRAME_TIME);
        }
    }

    /// Goes through the lists for a millisecond. Returns whether anything happened.
    fn run_frame(&mut self, mem: &GuestMemory) -> bool {
        let mut link = read_u32(self.list as u64 + (self.frame % 1024) as u64 * 4, mem);
        // The queues seen since the last thing happened
        let mut seen = HashSet::new();
        let mut is_busy = false;
        for _ in 0..MOST_STEPS {
            if link & LINK_END != 0 {
                break;
            }
            let at = (link & !0xF) as u64;
            if link & LINK_QUEUE == 0 {
                // Sound is in no queue, as it is never sent again.
                is_busy |= matches!(self.run_transfer(at, mem), Some(Next::Done(_)));
                link = read_u32(at, mem);
                continue;
            }
            if !seen.insert(at) {
                break;
            }
            let across = read_u32(at, mem);
            let first = read_u32(at + 4, mem);
            if first & LINK_END != 0 {
                link = across;
            } else if first & LINK_QUEUE != 0 {
                link = first;
            } else if let Some(Next::Done(next)) = self.run_transfer((first & !0xF) as u64, mem) {
                write_u32(at + 4, next, mem);
                is_busy = true;
                seen.clear();
                let goes_on = next & LINK_DEEPER != 0 && next & LINK_END == 0;
                link = if goes_on { link } else { across };
            } else {
                link = across;
            }
        }
        self.frame = (self.frame + 1) & 0x7FF;
        is_busy
    }

    /// Does the transfer at `at`, if it still is to be done.
    fn run_transfer(&mut self, at: u64, mem: &GuestMemory) -> Option<Next> {
        let mut control = read_u32(at + 4, mem);
        if control & ACTIVE == 0 {
            return None;
        }
        let token = read_u32(at + 8, mem);
        let buffer = read_u32(at + 12, mem) as u64;
        let room = ((token >> 21) + 1 & LENGTH) as usize;
        let (kind, endpoint) = (token as u8, (token >> 15 & 0xF) as u8);
        let address = (token >> 8 & 0x7F) as u8;
        let mut data = Vec::new();
        if kind != IN && mem.contains(buffer, room as u64) {
            data.resize(room, 0);
            mem.read_bytes(buffer as usize, &mut data);
        }
        let listens = |port: &&mut Port| port.status & PORT_ENABLED != 0 && port.address == address;
        let answer = match self.ports.iter_mut().find(listens) {
            Some(port) => port.transfer(kind, endpoint, &data, room),
            None => Answer::Nobody,
        };

        control &= !(NO_ANSWER | NOT_YET | STALLED);
        let moved = match answer {
            Answer::NotYet => {
                write_u32(at + 4, control | NOT_YET, mem);
                return Some(Next::Stay);
            }
            Answer::Stalled | Answer::Nobody => {
                let reason = if answer == Answer::Nobody { NO_ANSWER } else { 0 };
                let control = control & !(ACTIVE | LENGTH) | LENGTH | STALLED | reason;
                write_u32(at + 4, control, mem);
                self.status |= STATUS_ERROR;
                self.tell(control & TELL != 0, false);
                return Some(Next::Stay);
            }
            Answer::Taken => room,
            Answer::Data(data) => {
                if mem.contains(buffer, data.len() as u64) {
                    mem.write_bytes(buffer as usize, &data);
                }
                data.len()
            }
        };
        control = control & !(ACTIVE | LENGTH) | (moved as u32).wrapping_sub(1) & LENGTH;
        write_u32(at + 4, control, mem);
        let is_short = kind == IN && moved < room && control & TELL_SHORT != 0;
        self.tell(control & TELL != 0, is_short);
        Some(if is_short { Next::Stay } else { Next::Done(read_u32(at, mem)) })
    }

    fn tell(&mut self, is_done: bool, is_short: bool) {
        self.is_done |= is_done;
        self.is_short |= is_short;
        if is_done || is_short {
            self.status |= STATUS_DONE;
        }
    }
}

fn read_u32(at: u64, mem: &GuestMemory) -> u32 {
    let mut bytes = LINK_END.to_le_bytes();
    if mem.contains(at, 4) {
        mem.read_bytes(at as usize, &mut bytes);
    }
    u32::from_le_bytes(bytes)
}

fn write_u32(at: u64, val: u32, mem: &GuestMemory) {
    if mem.contains(at, 4) {
        mem.write_bytes(at as usize, &val.to_le_bytes());
    }
}

impl PciDevice for Uhci {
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
        if self.config.read_u16(COMMAND) & COMMAND_MASTER == 0 {
            if self.next.is_some() {
                self.alarm.set(clock::now() + QUIET_TIME);
            }
            return;
        }
        let Some(mut next) = self.next else { return };
        let now = clock::now();
        let mut is_busy = false;
        for _ in 0..MOST_FRAMES {
            if next > now {
                break;
            }
            is_busy |= self.run_frame(mem);
            next += FRAME_TIME;
        }
        let next = next.max(now);
        self.next = Some(next);
        self.alarm.set(if is_busy { next } else { next + QUIET_TIME });
    }

    fn take_msi(&mut self) -> Option<Msi> {
        None
    }

    fn pulls_line(&self) -> bool {
        let wants = |bit| self.interrupts & bit != 0;
        self.is_done && wants(WANTS_DONE)
            || self.is_short && wants(WANTS_SHORT)
            || self.status & STATUS_ERROR != 0 && wants(WANTS_ERROR)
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
        let register = offset & !1;
        let val = self.read_register(register) as u32;
        match size {
            4 => val | (self.read_register(register + 2) as u32) << 16,
            2 => val,
            _ => val >> (offset % 2 * 8) & 0xFF,
        }
    }

    fn write_port(&mut self, offset: u32, size: u8, val: u32, _mem: &GuestMemory) {
        let register = offset & !1;
        if size == 1 {
            let shift = offset % 2 * 8;
            // Writing 1 clears the events, so the other half must not repeat them.
            let old = match register {
                STATUS => 0,
                FIRST_PORT.. => {
                    self.read_register(register) & !(PORT_CONNECTED_CHANGE | PORT_ENABLED_CHANGE)
                }
                _ => self.read_register(register),
            };
            let val = old & !(0xFF << shift) | (val as u16 & 0xFF) << shift;
            return self.write_register(register, val);
        }
        self.write_register(register, val as u16);
        if size == 4 {
            self.write_register(register + 2, (val >> 16) as u16);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wake::WakeQueue;
    use std::sync::Arc;

    const LIST: usize = 0x1000;
    const QUEUE: usize = 0x2000;
    const TRANSFERS: usize = 0x3000;
    const DATA: usize = 0x4000;

    struct Bench {
        card: Uhci,
        mem: GuestMemory,
    }

    impl Bench {
        /// Puts transfers into the queue, each with its kind, address, endpoint and size.
        fn queue(&mut self, transfers: &[(u8, u32, u32, u32)]) {
            for (i, &(kind, address, endpoint, size)) in transfers.iter().enumerate() {
                let at = TRANSFERS + i * 32;
                let is_last = i + 1 == transfers.len();
                let next = if is_last { LINK_END } else { (at + 32) as u32 | LINK_DEEPER };
                let control = ACTIVE | if is_last { TELL } else { 0 };
                let size = size.wrapping_sub(1) & LENGTH;
                let token = size << 21 | endpoint << 15 | address << 8 | kind as u32;
                let words = [next, control, token, (DATA + i * 0x100) as u32];
                for (n, word) in words.into_iter().enumerate() {
                    write_u32((at + n * 4) as u64, word, &self.mem);
                }
            }
            write_u32(QUEUE as u64, QUEUE as u32 | LINK_QUEUE, &self.mem); // Leads back to itself
            write_u32(QUEUE as u64 + 4, TRANSFERS as u32, &self.mem);
        }

        fn control(&self, index: usize) -> u32 {
            read_u32((TRANSFERS + index * 32 + 4) as u64, &self.mem)
        }

        fn data(&self, index: usize, size: usize) -> Vec<u8> {
            let mut data = vec![0; size];
            self.mem.read_bytes(DATA + index * 0x100, &mut data);
            data
        }
    }

    #[test]
    fn a_driver_finds_the_mouse_and_hears_from_it() {
        let mem = GuestMemory::for_tests(0x10000);
        for i in 0..1024 {
            mem.write_bytes(LIST + i * 4, &(QUEUE as u32 | LINK_QUEUE).to_le_bytes());
        }
        let (card, mouse) = Uhci::new(Waker::new(&Arc::<WakeQueue>::default(), 0), None);
        let mut bench = Bench { card, mem };
        let out = |bench: &mut Bench, register, size, val| {
            bench.card.write_port(register, size, val, &bench.mem);
        };
        out(&mut bench, LIST_LOW, 4, LIST as u32);
        out(&mut bench, INTERRUPTS, 2, 0xF);
        assert_eq!(bench.card.read_port(FIRST_PORT, 2), 0x83);
        assert_eq!(bench.card.read_port(FIRST_PORT + 2, 2), 0x80);
        assert_eq!(bench.card.read_port(FIRST_PORT + 4, 2), 0xFFFF);
        out(&mut bench, FIRST_PORT, 2, 0x200);
        out(&mut bench, FIRST_PORT, 2, 0x002);
        out(&mut bench, FIRST_PORT, 2, 0x004);
        assert_eq!(bench.card.read_port(FIRST_PORT, 2), 0x85);

        // The first bytes about the device, and then its address
        bench.queue(&[(SETUP, 0, 0, 8), (IN, 0, 0, 8), (0xE1, 0, 0, 0)]);
        bench.mem.write_bytes(DATA, &[0x80, 6, 0, 1, 0, 0, 8, 0]);
        assert!(bench.card.run_frame(&bench.mem));
        assert_eq!([0, 1, 2].map(|i| bench.control(i)), [7, 7, TELL | LENGTH]);
        assert_eq!(bench.data(1, 8), [18, 1, 0, 2, 0, 0, 0, 64]);
        assert!(bench.card.pulls_line());
        out(&mut bench, STATUS, 2, 1);
        assert!(!bench.card.pulls_line());
        bench.queue(&[(SETUP, 0, 0, 8), (IN, 0, 0, 0)]);
        bench.mem.write_bytes(DATA, &[0, 5, 9, 0, 0, 0, 0, 0]);
        bench.card.run_frame(&bench.mem);
        assert_eq!(bench.control(1), TELL | LENGTH);

        // Nobody is at the old address anymore.
        bench.queue(&[(IN, 0, 0, 8)]);
        bench.card.run_frame(&bench.mem);
        assert_eq!(bench.control(0) & (ACTIVE | STALLED | NO_ANSWER), STALLED | NO_ANSWER);
        out(&mut bench, STATUS, 1, 0x1F);

        bench.queue(&[(IN, 9, 1, 6)]);
        assert!(!bench.card.run_frame(&bench.mem));
        assert_eq!(bench.control(0) & (ACTIVE | NOT_YET), ACTIVE | NOT_YET);
        assert!(!bench.card.pulls_line());
        mouse.move_to(1, 2);
        assert!(bench.card.run_frame(&bench.mem));
        assert_eq!((bench.control(0) & (ACTIVE | LENGTH), bench.data(0, 6)[1]), (5, 1));
        assert!(bench.card.pulls_line());

        // An unknown request
        bench.queue(&[(SETUP, 9, 0, 8), (IN, 9, 0, 8)]);
        bench.mem.write_bytes(DATA, &[0x80, 6, 0, 99, 0, 0, 8, 0]);
        bench.card.run_frame(&bench.mem);
        assert_eq!(bench.control(1) & (ACTIVE | STALLED | NO_ANSWER), STALLED);
        assert_eq!(bench.card.read_port(FRAME, 2), 6);
    }
}
