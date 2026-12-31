//! A graphics card like the one of VMware's machines (SVGA II). Linux has a driver for it. The guest
//! puts commands into a ring in the card's memory, and the card copies pictures from its own memory
//! or the guest's to the screen. `svga3d` runs the commands for 3D.
//!
//! Until the driver takes over, the firmware uses the registers of `basic_display`. For a BIOS, it
//! can also do what old VGA cards do.

use super::basic_display::{Clock, Layout, MappedBar, Picture, SizeRegisters};
use super::svga_buffers::{HEADER_SIZE, Header, Queue, Status};
use super::svga_memory::{self, PAGE, SharedMemory};
use super::svga3d::{Engine, Home, Regions, Renderer, Shown, dx, record};
use super::svga_trace::{Kind, Trace};
use super::pci::{ConfigSpace, FIXED_PORTS, Msi, PORT_COUNT, PciDevice};
use super::vga::{self, OldCard};
use super::virtio_gpu::Display;
use crate::memory::{GuestMemory, Mapper, OLD_SCREEN};
use crate::wake::Waker;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::Ordering;

const PORT_BAR: usize = 0x10;
const PICTURE_BAR: usize = 0x14;
const RING_BAR: usize = 0x18;
const COMMAND: usize = 0x04;
const COMMAND_PORTS: u16 = 1 << 0;
const PICTURE_SIZE: u32 = 64 << 20;
const RING_SIZE: u32 = 2 << 20;

// The ports
const INDEX: u32 = 0;
const VALUE: u32 = 1;
const EVENTS: u32 = 8;
/// Where the firmware finds the registers for the size of the picture. The second of them can be
/// reached through two ports.
const SIZE_PORTS: Range<u16> = 0x1CE..0x1D1;

const VERSION_2: u32 = 0x9000_0002;
const LARGEST_SCREEN: u32 = 4096;

// The registers
const ID: usize = 0;
const ENABLE: usize = 1;
const WIDTH: usize = 2;
const HEIGHT: usize = 3;
const MAX_WIDTH: usize = 4;
const MAX_HEIGHT: usize = 5;
const DEPTH: usize = 6;
const BITS_PER_PIXEL: usize = 7;
const RED: usize = 9;
const GREEN: usize = 10;
const BLUE: usize = 11;
const BYTES_PER_LINE: usize = 12;
const PICTURE_START: usize = 13;
const PICTURE_MEMORY: usize = 15;
const PICTURE_BYTES: usize = 16;
const ABILITIES: usize = 17;
const RING_START: usize = 18;
const RING_BYTES: usize = 19;
const RING_READY: usize = 20;
const SYNC: usize = 21;
const BUSY: usize = 22;
const HOST_BITS_PER_PIXEL: usize = 28;
const RING_NUMBERS: usize = 30;
const SCREEN_COUNT: usize = 31;
const LOCKED_LINE: usize = 32;
const WANTED_EVENTS: usize = 33;
const MOST_REGIONS: usize = 43;
const TRACES: usize = 45;
const MOST_PAGES: usize = 46;
const MEMORY: usize = 47;
const BUFFER_LOW: usize = 48;
const BUFFER_HIGH: usize = 49;
const MOST_FOR_SCREENS: usize = 50;
const SHARED_KILOBYTES: usize = 51;
const ABILITY_3D_VALUE: usize = 52;
const MOST_TARGET_WIDTH: usize = 55;
const MOST_TARGET_HEIGHT: usize = 56;
const LARGEST_SHARED: usize = 57;
const SECOND_ABILITIES: usize = 59;
const REGISTER_COUNT: usize = 85;

const ENABLED: u32 = 1 << 0;
/// The driver is there, but the picture of before should stay.
const HIDDEN: u32 = 1 << 1;

/// Mouse pointers of all kinds, more numbers in the ring, a chosen length of lines, chosen events,
/// noticing changes in the picture memory, regions of guest memory, and screens as objects
const ABILITY_BITS: u32 = 1 << 5
    | 1 << 6
    | 1 << 7
    | 1 << 9
    | 1 << 15
    | 1 << 17
    | 1 << 18
    | 1 << 21
    | 1 << 22
    | 1 << 23;

// The numbers at the start of the ring's memory
const MIN: usize = 0;
const MAX: usize = 1;
const NEXT: usize = 2;
const STOP: usize = 3;
const RING_ABILITIES: usize = 4;
const FENCE: usize = 6;
const RING_LOCKED_LINE: usize = 8;
const FENCE_GOAL: usize = 289;
const RING_BUSY: usize = 290;
/// The version of the commands for 3D is in both, since old drivers know only the first.
const RING_3D_VERSION: usize = 7;
const RING_3D_VERSION_AGAIN: usize = 17;
const RING_3D_ABILITIES: Range<usize> = 32..288;
/// Where the driver tells which version of the commands for 3D it speaks
const RING_GUEST_3D_VERSION: usize = 16;
const NUMBER_COUNT: u32 = 291;

/// Fences, a chosen length of lines, messages, reserving room, regions of guest memory, and screens
/// as objects
const RING_ABILITY_BITS: u32 = 1 << 0 | 1 << 2 | 1 << 5 | 1 << 6 | 1 << 8 | 1 << 9;

/// What there is only with 3D: commands for it, and their version in two places
const ABILITY_3D: u32 = 1 << 14;
const VERSION_3D: u32 = 0x2_0001;
/// The newer card also takes commands from buffers, which can start anywhere, and keeps objects in
/// shared memory.
const NEWER_ABILITIES: u32 = 1 << 24 | 1 << 26 | 1 << 27;
/// The newest one knows what DirectX 10 and 11 need, and has a second register with abilities.
const ABILITY_DIRECTX_11: u32 = 1 << 28 | 1 << 31;
/// What is in that: copies within a surface, and surfaces for DirectX 10.1 and 11
const SECOND_ABILITY_BITS: u32 = 1 << 1 | 1 << 2 | 1 << 10;

// Events
const ANY_FENCE: u32 = 1 << 0;
const PROGRESS: u32 = 1 << 1;
const GOAL_REACHED: u32 = 1 << 2;
const BUFFER_DONE: u32 = 1 << 3;
const ERROR: u32 = 1 << 4;

// Commands
const UPDATE: u32 = 1;
const RECT_COPY: u32 = 3;
const RECT_ROP_COPY: u32 = 14;
const DEFINE_POINTER: u32 = 19;
const DEFINE_ALPHA_POINTER: u32 = 22;
const UPDATE_VERBOSE: u32 = 25;
const FRONT_FILL: u32 = 29;
const SET_FENCE: u32 = 30;
const ESCAPE: u32 = 33;
const DEFINE_SCREEN: u32 = 34;
const DESTROY_SCREEN: u32 = 35;
const DEFINE_SOURCE: u32 = 36;
const COPY_TO_SCREEN: u32 = 37;
const COPY_FROM_SCREEN: u32 = 38;
const ANNOTATION_FILL: u32 = 39;
const ANNOTATION_COPY: u32 = 40;
const DEFINE_REGION: u32 = 41;
const FILL_REGION: u32 = 42;
const NOTHING: u32 = 45;
const NOTHING_ERROR: u32 = 46;
const COMMANDS_3D: Range<u32> = 1040..2048;
// Those of the newer card about shared memory and screens that show surfaces
const SET_TABLE: u32 = 1091;
const GIVE_TABLE: u32 = 1092;
const DEFINE_SHARED: u32 = 1093;
const DESTROY_SHARED: u32 = 1094;
const SHARED_TABLE_CHANGED: u32 = 1096;
const SET_TABLE_64: u32 = 1115;
const DEFINE_TARGET: u32 = 1124;
const DESTROY_TARGET: u32 = 1125;
const BIND_TARGET: u32 = 1126;
const UPDATE_TARGET: u32 = 1127;
const SHARED_FENCE: u32 = 1133;
/// The same as `UPDATE_TARGET`, with more numbers that only matter for two eyes
const UPDATE_TARGET_2: u32 = 1266;
const DEFINE_SHARED_64: u32 = 1135;
const REDEFINE_SHARED_64: u32 = 1136;

const LARGEST_REGION_ID: u32 = 8192;
/// In pages of 4 KB
const LARGEST_REGIONS: u32 = 1 << 18;
/// The region that stands for the card's own memory
const OWN_MEMORY: u32 = u32::MAX - 1;
const ONLY_SCREEN: u32 = 0;
/// Stands for wherever a place is among all screens
const ANY_SCREEN: u32 = u32::MAX;

const NO_SURFACE: [u32; 3] = [u32::MAX, 0, 0];

/// Where the pictures are that the guest copies to the screen
#[derive(Clone, Copy, Default)]
struct Source {
    region: u32,
    offset: usize,
    line: usize,
    /// Whether its pixels are like those of the screen, with 32 bits
    is_known: bool,
}

pub struct Svga {
    config: ConfigSpace,
    picture: Picture,
    memory: MappedBar,
    ring: MappedBar,
    /// The part that a BIOS needs, if there is one
    old: Option<OldCard>,
    size_registers: SizeRegisters,
    size_index: usize,
    index: usize,
    /// The registers as the guest has set them, whether that makes sense or not
    registers: [u32; REGISTER_COUNT],
    events: u32,
    /// The numbers of the pages of guest memory in each region
    regions: HashMap<u32, Vec<u64>>,
    source: Source,
    /// Whether the guest has made a screen, which replaces the picture in the card's memory
    has_screen: bool,
    /// Whether it has ever done so
    has_driver: bool,
    /// Whether commands may be waiting
    is_rung: bool,
    has_complained: bool,
    /// What the guest is told about 3D, or nothing if there is none
    abilities_3d: Vec<u32>,
    /// More of it, by numbers. There is no place for these in the ring's memory.
    more_abilities: Vec<[u32; 2]>,
    level: Level,
    buffers: Queue,
    shared: SharedMemory,
    /// The surface on the screen, with its side and size
    target: [u32; 3],
    /// Started when the guest uses 3D for the first time
    renderer: Option<Box<dyn Engine>>,
    /// Whether the display shows pictures from the graphics card, once that is known
    shows_card: Option<bool>,
    /// What the commands that run now are for
    context: Option<u32>,
    complaints_3d: usize,
    trace: Trace,
    waker: Waker,
    _clock: Clock,
}

/// Which of VMware's cards with 3D it is like. Each can do what those before it can.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
pub enum Level {
    /// Has the commands for DirectX 9.
    #[default]
    DirectX9,
    /// Also has a newer way to take commands and to use memory.
    SharedMemory,
    /// Is made for DirectX 10 and 11, which it cannot draw with yet.
    DirectX11,
}

/// What a guest may ask through VMware's query port before it starts the card. The driver for
/// Windows does, and uses no 3D without an answer.
#[derive(Clone, Copy)]
pub struct Abilities {
    card: u32,
    second: u32,
    ring: u32,
    version_3d: u32,
}

impl Abilities {
    pub fn new(has_3d: bool, level: Level) -> Self {
        let (mut more, version_3d) = if has_3d { (ABILITY_3D, VERSION_3D) } else { (0, 0) };
        if has_3d && level >= Level::SharedMemory {
            more |= NEWER_ABILITIES;
        }
        let mut second = 0;
        if has_3d && level == Level::DirectX11 {
            more |= ABILITY_DIRECTX_11;
            second = SECOND_ABILITY_BITS;
        }
        Self { card: ABILITY_BITS | more, second, ring: RING_ABILITY_BITS, version_3d }
    }

    /// The answer to a question of the given kind, or `None` if it is unknown.
    pub fn answer(&self, kind: u16) -> Option<u32> {
        const MORE_ABILITIES: u16 = 3;
        match kind {
            0 => Some(self.card),
            1 => Some(self.ring),
            2 => Some(self.version_3d),
            MORE_ABILITIES => Some(self.second),
            _ => None,
        }
    }
}

impl Svga {
    /// The name under which the BIOS looks for this card's program
    pub const ROM_FILE: &'static str = "pci15ad,0405.rom";

    /// Makes it work with a BIOS too. Call this before attaching it.
    pub fn become_old(&mut self) {
        self.old = Some(OldCard::new());
    }

    /// `waker` has the device handle commands and look at the picture. `abilities_3d` comes from
    /// `svga3d::abilities`, and is empty for a card without 3D. `more_abilities` comes from
    /// `svga3d::dx::abilities`. The level only matters for a card with 3D.
    pub fn new(
        display: Box<dyn Display>,
        [for_picture, for_ring]: [Mapper; 2],
        waker: Waker,
        abilities_3d: Vec<u32>,
        more_abilities: Vec<[u32; 2]>,
        level: Level,
    ) -> windows::core::Result<Self> {
        let mut config = ConfigSpace::new(0x15AD, 0x0405, 0x03_0000);
        // Ports, memory, bus master, no interrupt line
        config.set_writable(COMMAND, &0x0407u16.to_le_bytes());
        config.set(0x08, &[0]); // The revision that VMware's drivers are made for
        config.set(0x2C, &0x0405_15ADu32.to_le_bytes());
        config.set(PORT_BAR, &[0x01]);
        config.set_writable(PORT_BAR, &(!(PORT_COUNT - 1)).to_le_bytes());
        const HARMLESS_TO_READ: u8 = 0x08;
        let memory = MappedBar::new(
            &mut config,
            PICTURE_BAR,
            PICTURE_SIZE,
            HARMLESS_TO_READ,
            for_picture,
        )?;
        let ring = MappedBar::new(&mut config, RING_BAR, RING_SIZE, 0, for_ring)?;
        config.set_writable(0x3C, &[0xFF]);
        config.set(0x3D, &[1]); // Interrupt line A
        let mut registers = [0; REGISTER_COUNT];
        (registers[ID], registers[TRACES]) = (VERSION_2, 1);
        let card = Self {
            config,
            picture: Picture::new(display),
            memory,
            ring,
            old: None,
            size_registers: SizeRegisters::new(PICTURE_SIZE as usize),
            size_index: 0,
            index: 0,
            registers,
            events: 0,
            regions: HashMap::new(),
            source: Source::default(),
            has_screen: false,
            has_driver: false,
            is_rung: false,
            has_complained: false,
            level: if abilities_3d.is_empty() { Level::DirectX9 } else { level },
            buffers: Queue::default(),
            shared: SharedMemory::default(),
            target: NO_SURFACE,
            abilities_3d,
            more_abilities,
            renderer: None,
            shows_card: None,
            context: None,
            complaints_3d: 0,
            trace: Trace::start(),
            _clock: Clock::start(waker.clone()),
            waker,
        };
        card.tell_abilities();
        Ok(card)
    }

    fn number(&self, index: usize) -> u32 {
        self.ring.memory.number(index).load(Ordering::SeqCst)
    }

    fn set_number(&self, index: usize, val: u32) {
        self.ring.memory.number(index).store(val, Ordering::SeqCst);
    }

    pub fn abilities(&self) -> Abilities {
        Abilities::new(!self.abilities_3d.is_empty(), self.level)
    }

    /// Fills in what the ring's memory tells about the card.
    fn tell_abilities(&self) {
        let abilities = self.abilities();
        self.set_number(RING_ABILITIES, abilities.ring);
        if !self.abilities_3d.is_empty() {
            self.set_number(RING_3D_VERSION, abilities.version_3d);
            self.set_number(RING_3D_VERSION_AGAIN, abilities.version_3d);
            for (place, &val) in RING_3D_ABILITIES.zip(&self.abilities_3d) {
                self.set_number(place, val);
            }
        }
    }

    /// The size the guest has chosen, or the one the user wants.
    fn size(&self) -> (u32, u32) {
        let wanted = self.picture.wanted_size();
        let or = |register: usize, wanted| match self.registers[register] {
            0 => wanted,
            chosen => chosen.min(LARGEST_SCREEN),
        };
        (or(WIDTH, wanted.0), or(HEIGHT, wanted.1))
    }

    /// How many bytes a line of the picture in the card's memory takes.
    fn line(&self) -> u32 {
        let least = self.size().0 * 4;
        self.registers[LOCKED_LINE].max(self.number(RING_LOCKED_LINE)).max(least)
    }

    fn read_register(&self, register: usize) -> u32 {
        match register {
            WIDTH => self.size().0,
            HEIGHT => self.size().1,
            MAX_WIDTH | MAX_HEIGHT => LARGEST_SCREEN,
            DEPTH => 24,
            BITS_PER_PIXEL | HOST_BITS_PER_PIXEL => 32,
            RED => 0xFF_0000,
            GREEN => 0xFF00,
            BLUE => 0xFF,
            BYTES_PER_LINE => self.line(),
            PICTURE_START => self.memory.address(&self.config),
            PICTURE_MEMORY => PICTURE_SIZE,
            PICTURE_BYTES => self.line().saturating_mul(self.size().1).min(PICTURE_SIZE),
            ABILITIES => self.abilities().card,
            SECOND_ABILITIES => self.abilities().second,
            RING_START => self.ring.address(&self.config),
            RING_BYTES => RING_SIZE,
            BUSY => self.is_rung as u32,
            RING_NUMBERS => NUMBER_COUNT,
            SCREEN_COUNT => 1,
            MOST_REGIONS => LARGEST_REGION_ID,
            MOST_PAGES => LARGEST_REGIONS,
            MOST_FOR_SCREENS if self.is_newer() => 2 * PICTURE_SIZE,
            SHARED_KILOBYTES if self.is_newer() => 1 << 20,
            ABILITY_3D_VALUE if self.is_newer() => self.ability_3d(self.registers[register]),
            MOST_TARGET_WIDTH | MOST_TARGET_HEIGHT if self.is_newer() => LARGEST_SCREEN,
            LARGEST_SHARED if self.is_newer() => svga_memory::LARGEST,
            MEMORY => LARGEST_REGIONS / 2 * PAGE as u32 + PICTURE_SIZE,
            _ => self.registers.get(register).copied().unwrap_or(0),
        }
    }

    /// Whether it has the newer way to take commands and to use memory.
    fn is_newer(&self) -> bool {
        self.level >= Level::SharedMemory
    }

    /// One of the abilities for 3D by its number, or 0 if there is none.
    fn ability_3d(&self, number: u32) -> u32 {
        // Their count and kind come first, and then a number before each.
        let entries = self.abilities_3d.get(2..).unwrap_or(&[]).chunks_exact(2);
        let entry = entries.into_iter().find(|entry| entry[0] == number);
        // What is only there with DirectX 11 matters more.
        let newer = self.more_abilities.iter().find(|entry| entry[0] == number);
        newer.map(|entry| entry[1]).or(entry.map(|entry| entry[1])).unwrap_or(0)
    }

    fn write_register(&mut self, register: usize, val: u32, mem: &GuestMemory) {
        self.trace.value(Kind::Write, register, val);
        match register {
            // The guest asks for a version, and reads whether that is there.
            ID if val > VERSION_2 => return,
            SYNC => {
                self.is_rung = true;
                self.waker.wake();
                return;
            }
            RING_READY => {
                if val != 0 {
                    for number in [MIN, MAX, RING_GUEST_3D_VERSION] {
                        self.trace.value(Kind::Number, number, self.number(number));
                    }
                }
                self.tell_abilities();
            }
            BUFFER_LOW if self.is_newer() => {
                let low = val & !(HEADER_SIZE as u32 - 1);
                let address = (self.registers[BUFFER_HIGH] as u64) << 32 | low as u64;
                self.take_buffer(address, val % HEADER_SIZE as u32, mem);
            }
            ENABLE if val & ENABLED == 0 => {
                self.has_screen = false;
                (self.buffers, self.target) = (Queue::default(), NO_SURFACE);
                self.shared.clear();
                if let Some(old) = &mut self.old {
                    old.redraw();
                }
            }
            _ => {}
        }
        if let Some(old) = self.registers.get_mut(register) {
            *old = val;
        }
    }

    fn announce(&mut self, events: u32) {
        self.events |= events & self.registers[WANTED_EVENTS];
    }

    /// Takes a buffer with commands for one of the queues.
    fn take_buffer(&mut self, address: u64, queue: u32, mem: &GuestMemory) {
        const USUAL: u32 = 0;
        const CONTROL: u32 = 0x3F;
        if !mem.contains(address, HEADER_SIZE) {
            return self.complain("was told of commands in a wrong place");
        }
        match queue {
            USUAL => {
                if !self.buffers.add(address) {
                    Header::read(address, mem).answer(Status::QueueFull, 0, mem);
                }
            }
            // The guest waits for these.
            CONTROL => {
                let header = Header::read(address, mem);
                let (status, at) = match header.commands(&self.shared, mem) {
                    Some(commands) => match self.buffers.control(&commands, header.first, mem) {
                        Ok(()) => (Status::Done, 0),
                        Err(at) => (Status::CommandError, at),
                    },
                    None => (Status::HeaderError, 0),
                };
                header.answer(status, at, mem);
            }
            _ => Header::read(address, mem).answer(Status::Refused, 0, mem),
        }
        self.waker.wake();
    }

    /// Runs the commands in the buffers that wait.
    fn run_buffers(&mut self, mem: &GuestMemory) {
        while let Some(address) = self.buffers.take() {
            let header = Header::read(address, mem);
            self.context = header.context();
            let (status, at) = match header.commands(&self.shared, mem) {
                Some(commands) => match self.run_buffer(&commands, header.first, mem) {
                    Ok(()) => (Status::Done, 0),
                    Err(at) => (Status::CommandError, at),
                },
                None => (Status::HeaderError, 0),
            };
            if status != Status::Done {
                self.buffers.stop();
                self.complain(&format!("got a buffer with a mistake at {at}: {status:?}"));
            }
            header.answer(status, at, mem);
            if status != Status::Done {
                self.announce(BUFFER_DONE | ERROR);
            } else if header.wants_event() {
                self.announce(BUFFER_DONE);
            }
        }
    }

    /// Returns where a wrong command starts, if there is any.
    fn run_buffer(&mut self, words: &[u32], first: u32, mem: &GuestMemory) -> Result<(), u32> {
        let mut at = first as usize / 4;
        while at < words.len() {
            let count = match command_length(|i| words.get(at + i).copied()) {
                Some(Ok(count)) if count <= words.len() - at => count,
                _ => return Err(at as u32 * 4),
            };
            let command = &words[at..at + count];
            self.trace.command(command, true);
            self.run_command(command, mem);
            at += count;
        }
        Ok(())
    }

    /// Runs a command about shared memory or a screen that shows a surface. Returns whether it is one.
    fn run_shared(&mut self, words: &[u32], mem: &GuestMemory) -> bool {
        const FIRST_ARG: usize = 2; // After the number, and how many bytes follow
        let arg = |i: usize| words.get(FIRST_ARG + i).copied().unwrap_or(0);
        let long = |i: usize| arg(i) as u64 | (arg(i + 1) as u64) << 32;
        let mut is_fine = true;
        match words[0] {
            // The card keeps its own tables. Only taking one away means something: nothing that was
            // in it is left.
            SET_TABLE | SET_TABLE_64 => {
                const SHARED: u32 = 0;
                let size = arg(if words[0] == SET_TABLE { 2 } else { 3 });
                if arg(0) == SHARED && size == 0 {
                    self.shared.clear();
                }
            }
            GIVE_TABLE => {}
            DEFINE_SHARED => {
                is_fine = self.shared.define(arg(0), arg(1), arg(2) as u64, arg(3), mem);
            }
            DEFINE_SHARED_64 | REDEFINE_SHARED_64 => {
                is_fine = self.shared.define(arg(0), arg(1), long(2), arg(4), mem);
            }
            DESTROY_SHARED => self.shared.remove(arg(0)),
            SHARED_TABLE_CHANGED => is_fine = self.shared.update(arg(0), mem),
            SHARED_FENCE => {
                self.finish_answers(mem);
                let (id, at, mut fence) = (arg(1), arg(2) as usize, arg(0).to_le_bytes());
                is_fine = self.shared.move_bytes(id, at, &mut fence, true, mem);
            }
            DEFINE_TARGET => self.make_screen(arg(0), (arg(1), arg(2))),
            DESTROY_TARGET if arg(0) == ONLY_SCREEN => {
                (self.has_screen, self.target) = (false, NO_SURFACE);
            }
            BIND_TARGET if arg(0) == ONLY_SCREEN => self.target = [arg(1), arg(2), arg(3)],
            UPDATE_TARGET | UPDATE_TARGET_2 if arg(0) == ONLY_SCREEN => {
                self.update_target([arg(1), arg(2), arg(3), arg(4)]);
                self.tell_complaints();
            }
            DESTROY_TARGET | BIND_TARGET | UPDATE_TARGET | UPDATE_TARGET_2 => {}
            _ => return false,
        }
        if !is_fine {
            self.complain_about_3d(&format!("was told of wrong shared memory: {words:x?}"));
        }
        true
    }

    /// Shows a part of the surface that is on the screen.
    fn update_target(&mut self, part: [u32; 4]) {
        if !self.has_screen {
            return;
        }
        let Some(renderer) = &mut self.renderer else { return };
        let picture = &mut self.picture;
        let shows_card = *self.shows_card.get_or_insert_with(|| {
            let is_shown = renderer.make_screen().is_some_and(|screen| picture.offer(screen));
            let way = if is_shown { "come straight from" } else { "are copied from" };
            println!("[AetherVM] The guest's pictures {way} the graphics card.");
            is_shown
        });
        // The picture on the card and that in memory do not know what the other got.
        let whole = [0, 0, picture.size().0, picture.size().1];
        let was_on_card = picture.is_on_card();
        if shows_card && renderer.update_screen(picture.size(), self.target, part) {
            if !was_on_card {
                renderer.update_screen(picture.size(), self.target, whole);
            }
            picture.use_card();
        } else {
            let part = if was_on_card { whole } else { part };
            if let Some(shown) = renderer.part(self.target, part) {
                self.show(&shown);
            }
        }
    }

    fn make_screen(&mut self, id: u32, size: (u32, u32)) {
        let fits = |side: u32| (1..=LARGEST_SCREEN).contains(&side);
        if id != ONLY_SCREEN || !fits(size.0) || !fits(size.1) {
            return self.complain(&format!("cannot make screen {id} of {}x{}", size.0, size.1));
        }
        self.picture.resize(size);
        if !std::mem::replace(&mut self.has_driver, true) {
            println!("[AetherVM] The guest uses its driver for VMware's graphics card.");
        }
        self.has_screen = true;
    }

    /// Runs what is waiting in the ring.
    fn run_commands(&mut self, mem: &GuestMemory) {
        if self.registers[RING_READY] == 0 {
            self.is_rung = false;
            return;
        }
        self.context = None;
        loop {
            // The guest rings again for whatever it adds from here on.
            self.set_number(RING_BUSY, 0);
            let [min, max, next, stop] = [MIN, MAX, NEXT, STOP].map(|number| self.number(number));
            let is_place = |at: u32| at % 4 == 0 && (min..max).contains(&at);
            if min < 16 || max > RING_SIZE || !is_place(next) || !is_place(stop) {
                break;
            }
            let mut ring = Reader { card: self, min, max, at: stop, end: next };
            let Some(command) = ring.take_command() else { break };
            let after = ring.at;
            match command {
                Ok(words) => {
                    self.trace.command(&words, true);
                    self.run_command(&words, mem);
                }
                Err(kind) => {
                    self.trace.command(&[kind], false);
                    self.complain(&format!("does not know command {kind}"));
                }
            }
            self.set_number(STOP, after);
            self.announce(PROGRESS);
        }
        self.trace.value(Kind::Number, RING_GUEST_3D_VERSION, self.number(RING_GUEST_3D_VERSION));
        self.is_rung = false;
    }

    /// Tells the guest what the graphics card has found out in the meantime.
    fn answer_queries(&mut self, mem: &GuestMemory) {
        if let Some(mut renderer) = self.renderer.take() {
            renderer.answer(false, &Reach { card: self, mem });
            self.renderer = Some(renderer);
        }
    }

    /// Before the guest hears that its work is done, it must have all answers.
    fn finish_answers(&mut self, mem: &GuestMemory) {
        if let Some(mut renderer) = self.renderer.take() {
            renderer.finish_answers(&Reach { card: self, mem });
            self.renderer = Some(renderer);
        }
    }

    fn make_renderer(&self) -> windows::core::Result<Box<dyn Engine>> {
        Ok(record::listen_to(match self.level {
            Level::DirectX11 => Box::new(dx::Both::new()?),
            _ => Box::new(Renderer::new()?),
        }))
    }

    /// Runs a command for 3D.
    fn run_3d(&mut self, words: &[u32], mem: &GuestMemory) {
        let mut renderer = match self.renderer.take() {
            Some(renderer) => renderer,
            None => match self.make_renderer() {
                Ok(renderer) => {
                    println!("[AetherVM] The guest uses 3D on the graphics card.");
                    renderer
                }
                Err(e) => return self.complain(&format!("cannot start 3D: {e}")),
            },
        };
        // The number, and how many bytes follow
        let args = words.get(2..).unwrap_or(&[]);
        renderer.choose_context(self.context);
        let shown = renderer.run(words[0], args, &Reach { card: self, mem });
        self.renderer = Some(renderer);
        self.tell_complaints();
        if let Some(shown) = shown.filter(|_| self.has_screen) {
            self.show(&shown);
        }
    }

    fn tell_complaints(&mut self) {
        let complaints = self.renderer.as_mut().map(|renderer| renderer.take_complaints());
        for complaint in complaints.unwrap_or_default() {
            self.complain_about_3d(&complaint);
        }
    }

    fn show(&mut self, shown: &Shown) {
        let size = self.picture.size();
        let (width, height) = (size.0 as i64, size.1 as i64);
        for &[left, top, right, bottom] in &shown.parts {
            let start = (left as i64).max(-shown.left);
            let end = (right as i64).min(width - shown.left);
            if start >= end {
                continue;
            }
            let (start, count) = (start as usize, (end - start) as usize);
            for y in top..bottom {
                let to = y as i64 + shown.top;
                if !(0..height).contains(&to) {
                    continue;
                }
                let from = (y * shown.width + start) * 4;
                let x = (start as i64 + shown.left) as usize;
                let line = self.picture.line_mut(x, to as usize, count);
                line.copy_from_slice(&shown.pixels[from..from + count * 4]);
            }
        }
    }

    /// Tells the log once what the guest wanted in vain.
    fn complain(&mut self, text: &str) {
        if !std::mem::replace(&mut self.has_complained, true) {
            eprintln!("[AetherVM] The graphics card {text}.");
        }
    }

    /// Tells the log what went wrong with 3D, but not forever.
    fn complain_about_3d(&mut self, text: &str) {
        const MOST: usize = 20;
        if self.complaints_3d < MOST {
            self.complaints_3d += 1;
            eprintln!("[AetherVM] The graphics card {text}.");
        }
    }

    fn run_command(&mut self, words: &[u32], mem: &GuestMemory) {
        let arg = |i: usize| words.get(i + 1).copied().unwrap_or(0);
        match words[0] {
            UPDATE | UPDATE_VERBOSE => {
                self.update([arg(0), arg(1), arg(2), arg(3)].map(|val| val as usize));
            }
            SET_FENCE => {
                self.finish_answers(mem);
                self.set_fence(arg(0));
            }
            DEFINE_SCREEN => {
                self.make_screen(arg(1), (arg(3), arg(4)));
            }
            DESTROY_SCREEN if arg(0) == ONLY_SCREEN => self.has_screen = false,
            DEFINE_SOURCE => {
                let is_known = arg(3) & 0xFF == 32;
                let (offset, line) = (arg(1) as usize, arg(2) as usize);
                self.source = Source { region: arg(0), offset, line, is_known };
                if !is_known {
                    self.complain(&format!("cannot show pictures of kind {:#x}", arg(3)));
                }
            }
            COPY_TO_SCREEN if matches!(arg(6), ONLY_SCREEN | ANY_SCREEN) => {
                self.copy([arg(0), arg(1)], [arg(2), arg(3), arg(4), arg(5)], true, mem);
            }
            COPY_FROM_SCREEN if matches!(arg(6), ONLY_SCREEN | ANY_SCREEN) => {
                self.copy([arg(0), arg(1)], [arg(2), arg(3), arg(4), arg(5)], false, mem);
            }
            DEFINE_REGION => {
                let (id, pages) = (arg(0), arg(1));
                self.regions.remove(&id);
                let used: usize = self.regions.values().map(Vec::len).sum();
                if id >= LARGEST_REGION_ID || used + pages as usize > LARGEST_REGIONS as usize {
                    self.complain("got a region of memory that is too large");
                } else if pages > 0 {
                    self.regions.insert(id, vec![0; pages as usize]);
                }
            }
            FILL_REGION => self.fill_region(&words[1..], mem),
            _ if COMMANDS_3D.contains(&words[0]) && !self.abilities_3d.is_empty() => {
                if !(self.is_newer() && self.run_shared(words, mem)) {
                    self.run_3d(words, mem);
                }
            }
            // Nothing else can be seen: Windows shows its own pointer.
            _ => {}
        }
    }

    /// Shows a part of the picture in the card's memory.
    fn update(&mut self, [x, y, width, height]: [usize; 4]) {
        let Some(layout) = self.own_layout() else { return };
        self.picture.resize(layout.size);
        let (all_x, all_y) = (layout.size.0 as usize, layout.size.1 as usize);
        let (x, y) = (x.min(all_x), y.min(all_y));
        let (width, height) = (width.min(all_x - x), height.min(all_y - y));
        if width == 0 {
            return;
        }
        for y in y..y + height {
            let line = self.picture.line_mut(x, y, width);
            self.memory.memory.read(layout.start + y * layout.line + x * 4, line);
        }
    }

    /// Where the picture in the card's memory is, if the driver shows one there.
    fn own_layout(&self) -> Option<Layout> {
        let is_shown = self.registers[ENABLE] & (ENABLED | HIDDEN) == ENABLED && !self.has_screen;
        let (size, line) = (self.size(), self.line() as usize);
        let is_chosen = self.registers[WIDTH] > 0 && self.registers[HEIGHT] > 0;
        let fits = line.checked_mul(size.1 as usize).is_some_and(|all| all <= PICTURE_SIZE as usize);
        (is_shown && is_chosen && fits).then_some(Layout { size, line, start: 0 })
    }

    fn set_fence(&mut self, fence: u32) {
        let (before, goal) = (self.number(FENCE), self.number(FENCE_GOAL));
        self.set_number(FENCE, fence);
        self.announce(ANY_FENCE);
        // The numbers start again from 0 at some time.
        if goal.wrapping_sub(before).wrapping_sub(1) < fence.wrapping_sub(before) {
            self.announce(GOAL_REACHED);
        }
    }

    /// Copies between the source and the screen's rectangle `[left, top, right, bottom]`.
    fn copy(&mut self, from: [u32; 2], rect: [u32; 4], to_screen: bool, mem: &GuestMemory) {
        if !self.has_screen || !self.source.is_known {
            return;
        }
        let source = self.source;
        let from = from.map(|val| val as i32 as i64);
        let [left, top, right, bottom] = rect.map(|val| val as i32 as i64);
        let size = self.picture.size();
        let (x, y) = (left.max(0), top.max(0));
        let (end_x, end_y) = (right.min(size.0 as i64), bottom.min(size.1 as i64));
        let (from_x, from_y) = (from[0] + x - left, from[1] + y - top);
        if x >= end_x || y >= end_y || from_x < 0 || from_y < 0 {
            return;
        }
        let width = (end_x - x) as usize;
        let mut line = vec![0; width * 4];
        for i in 0..(end_y - y) as usize {
            let start = (from_y as usize + i) * source.line + from_x as usize * 4;
            let Some(start) = source.offset.checked_add(start) else { return };
            let (x, y) = (x as usize, y as usize + i);
            if !to_screen {
                line.copy_from_slice(self.picture.line(x, y, width));
            }
            if !self.move_bytes(source.region, start, &mut line, !to_screen, mem) {
                self.complain("was told to copy from a wrong place");
                return;
            }
            if to_screen {
                self.picture.line_mut(x, y, width).copy_from_slice(&line);
            }
        }
    }

    /// Reads from a region, or writes to it. Returns false if it does not have that part.
    fn move_bytes(
        &self,
        region: u32,
        start: usize,
        bytes: &mut [u8],
        is_write: bool,
        mem: &GuestMemory,
    ) -> bool {
        if region == OWN_MEMORY {
            let fits = start.saturating_add(bytes.len()) <= PICTURE_SIZE as usize;
            match fits {
                true if is_write => self.memory.memory.write(start, bytes),
                true => self.memory.memory.read(start, bytes),
                false => {}
            }
            return fits;
        }
        let Some(pages) = self.regions.get(&region) else { return false };
        svga_memory::move_bytes(|i| pages.get(i).copied(), start, bytes, is_write, mem)
    }

    /// Tells which pages a region consists of. `args` ends with their numbers.
    fn fill_region(&mut self, args: &[u32], mem: &GuestMemory) {
        let [id, flags, first, count, list @ ..] = args else { return };
        let (first, count) = (*first as usize, *count as usize);
        let large = flags & PAGES_64 != 0;
        let fill = Fill { large, single: flags & PAGES_SINGLE != 0 };
        let mut numbers: Vec<u64> = Vec::new();
        if flags & PAGES_ELSEWHERE != 0 {
            let [region, offset] = list else { return };
            let mut bytes = vec![0; fill.words(count) * 4];
            if !self.move_bytes(*region, *offset as usize, &mut bytes, false, mem) {
                return self.complain("was told of a region in a wrong place");
            }
            let size = if large { 8 } else { 4 };
            numbers.extend(bytes.chunks_exact(size).map(|number| {
                number.iter().rev().fold(0, |val, &byte| val << 8 | byte as u64)
            }));
        } else if large {
            numbers.extend(list.chunks_exact(2).map(|n| n[0] as u64 | (n[1] as u64) << 32));
        } else {
            numbers.extend(list.iter().map(|&number| number as u64));
        }
        let Some(pages) = self.regions.get_mut(id) else { return };
        let Some(pages) = pages.get_mut(first..).and_then(|pages| pages.get_mut(..count)) else {
            return;
        };
        for (i, page) in pages.iter_mut().enumerate() {
            let number =
                if fill.single { numbers.first().map(|n| n + i as u64) } else { numbers.get(i).copied() };
            *page = number.unwrap_or(0);
        }
    }
}

/// How 3D reaches the guest's regions.
struct Reach<'a> {
    card: &'a Svga,
    mem: &'a GuestMemory,
}

impl Reach<'_> {
    fn move_bytes(&self, home: Home, start: usize, bytes: &mut [u8], is_write: bool) -> bool {
        match home {
            Home::Region(id) => self.card.move_bytes(id, start, bytes, is_write, self.mem),
            Home::Shared(id) => self.card.shared.move_bytes(id, start, bytes, is_write, self.mem),
        }
    }
}

impl Regions for Reach<'_> {
    fn read(&self, home: Home, start: usize, bytes: &mut [u8]) -> bool {
        self.move_bytes(home, start, bytes, false)
    }

    fn write(&self, home: Home, start: usize, bytes: &[u8]) -> bool {
        self.move_bytes(home, start, &mut bytes.to_vec(), true)
    }
}

const PAGES_ELSEWHERE: u32 = 1 << 0;
const PAGES_64: u32 = 1 << 1;
const PAGES_SINGLE: u32 = 1 << 2;

/// How the page numbers of a region are told
struct Fill {
    large: bool,
    /// Only the first is told, and the others follow it.
    single: bool,
}

impl Fill {
    fn words(&self, count: usize) -> usize {
        (if self.single { 1 } else { count.min(LARGEST_REGIONS as usize) }) * (1 + self.large as usize)
    }
}

/// Reads the ring from where the card is.
struct Reader<'a> {
    card: &'a Svga,
    min: u32,
    max: u32,
    at: u32,
    end: u32,
}

impl Reader<'_> {
    /// How many words are waiting.
    fn waiting(&self) -> usize {
        let bytes = if self.end >= self.at {
            self.end - self.at
        } else {
            self.max - self.at + self.end - self.min
        };
        bytes as usize / 4
    }

    fn word(&self, i: usize) -> u32 {
        let at = self.at as usize + i * 4;
        let size = (self.max - self.min) as usize;
        let at = if at >= self.max as usize { at - size } else { at };
        self.card.number(at / 4)
    }

    /// Takes the next command with its number first, or only its number if it is unknown. Then the
    /// rest makes no sense either and is left out. Returns `None` if there is no whole command.
    fn take_command(&mut self) -> Option<Result<Vec<u32>, u32>> {
        let waiting = self.waiting();
        let count = command_length(|i| (i < waiting).then(|| self.word(i)))?;
        let count = match count {
            Ok(count) if count <= waiting => count,
            // The rest is still to come, unless it could never fit.
            Ok(count) if (count as u64) * 4 < (self.max - self.min) as u64 => return None,
            _ => {
                let kind = self.word(0);
                self.at = self.end;
                return Some(Err(kind));
            }
        };
        let words = (0..count).map(|i| self.word(i)).collect();
        let after = self.at + count as u32 * 4;
        self.at = if after >= self.max { after - (self.max - self.min) } else { after };
        Some(Ok(words))
    }
}

/// How many words a command has together with its number, or an error if it is unknown. `word` gives
/// each word that is there. Returns `None` if there are too few to tell.
fn command_length(word: impl Fn(usize) -> Option<u32>) -> Option<Result<usize, u32>> {
    let in_words = |bytes: u32| bytes.div_ceil(4) as usize;
    let pixels = |bits: u32, width: u32, height: u32| -> usize {
        let line = (width as u64 * bits as u64).div_ceil(32);
        line.saturating_mul(height as u64).min(RING_SIZE as u64) as usize
    };
    let kind = word(0)?;
    let args = match kind {
        NOTHING | NOTHING_ERROR => 0,
        SET_FENCE | DESTROY_SCREEN | ANNOTATION_FILL => 1,
        DEFINE_REGION => 2,
        ANNOTATION_COPY => 3,
        UPDATE | DEFINE_SOURCE => 4,
        UPDATE_VERBOSE => 5,
        RECT_COPY | FRONT_FILL => 6,
        RECT_ROP_COPY | COPY_TO_SCREEN | COPY_FROM_SCREEN => 7,
        DEFINE_POINTER => {
            let (width, height) = (word(4)?, word(5)?);
            7 + pixels(word(6)?, width, height) + pixels(word(7)?, width, height)
        }
        DEFINE_ALPHA_POINTER => 5 + pixels(32, word(4)?, word(5)?),
        ESCAPE => 2 + in_words(word(2)?),
        DEFINE_SCREEN => in_words(word(1)?).max(1),
        FILL_REGION => {
            let (flags, count) = (word(2)?, word(4)? as usize);
            let fill = Fill { large: flags & PAGES_64 != 0, single: flags & PAGES_SINGLE != 0 };
            4 + if flags & PAGES_ELSEWHERE != 0 { 2 } else { fill.words(count) }
        }
        _ if COMMANDS_3D.contains(&kind) => 1 + in_words(word(1)?),
        _ => return Some(Err(kind)),
    };
    Some(Ok(args + 1))
}

impl PciDevice for Svga {
    fn config(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    /// The ring takes the place of a window, but the guest reaches it directly.
    fn window_size(&self) -> u32 {
        RING_SIZE
    }

    fn set_window(&mut self, address: u32) {
        self.ring.set_address(&mut self.config, address);
    }

    fn window(&self) -> Option<u32> {
        None
    }

    fn memory_size(&self) -> u32 {
        PICTURE_SIZE
    }

    fn set_memory(&mut self, address: u32) {
        self.memory.set_address(&mut self.config, address);
    }

    fn config_changed(&mut self) {
        self.memory.follow(&self.config);
        self.ring.follow(&self.config);
    }

    fn pulls_line(&self) -> bool {
        const NO_LINE: u16 = 1 << 10;
        self.events != 0 && self.config.read_u16(COMMAND) & NO_LINE == 0
    }

    fn ports(&self) -> Option<u16> {
        let is_on = self.config.read_u16(COMMAND) & COMMAND_PORTS != 0;
        is_on.then(|| self.config.read_u16(PORT_BAR) & !3)
    }

    fn set_ports(&mut self, first: u16) {
        self.config.set(PORT_BAR, &(first as u32 | 1).to_le_bytes());
    }

    fn fixed_ports(&self) -> &'static [Range<u16>] {
        if self.old.is_some() { &vga::PORTS } else { &[SIZE_PORTS] }
    }

    fn fixed_memory(&self) -> Range<u64> {
        if self.old.is_some() { OLD_SCREEN } else { 0..0 }
    }

    fn read_fixed_memory(&mut self, offset: u32, size: u8) -> u64 {
        let memory = &self.memory.memory;
        self.old.as_mut().map_or(u64::MAX, |old| old.read_window(offset, size, memory))
    }

    fn write_fixed_memory(&mut self, offset: u32, size: u8, val: u64) {
        if let Some(old) = &mut self.old {
            old.write_window(offset, size, val, &self.memory.memory);
        }
    }

    fn read_port(&mut self, offset: u32, size: u8) -> u32 {
        if let Some(old) = self.old.as_mut().filter(|_| offset >= FIXED_PORTS) {
            return old.read_port(offset, size);
        }
        match offset {
            INDEX => self.index as u32,
            VALUE => {
                let val = self.read_register(self.index);
                self.trace.value(Kind::Read, self.index, val);
                val
            }
            EVENTS => self.events,
            FIXED_PORTS => self.size_index as u32,
            FIXED_PORTS.. => self.size_registers.read(self.size_index) as u32,
            _ => u32::MAX,
        }
    }

    fn write_port(&mut self, offset: u32, size: u8, val: u32, mem: &GuestMemory) {
        if let Some(old) = self.old.as_mut().filter(|_| offset >= FIXED_PORTS) {
            return old.write_port(offset, size, val, &self.memory.memory);
        }
        match offset {
            INDEX => self.index = val as usize,
            VALUE => self.write_register(self.index, val, mem),
            EVENTS => self.events &= !val,
            FIXED_PORTS => self.size_index = val as u16 as usize,
            FIXED_PORTS.. => self.size_registers.write(self.size_index, val as u16),
            _ => {}
        }
    }

    fn read(&mut self, _offset: u32, _size: u8) -> u64 {
        0
    }

    fn write(&mut self, _offset: u32, _size: u8, _val: u64, _mem: &GuestMemory) {}

    fn poll(&mut self, mem: &GuestMemory) {
        self.run_commands(mem);
        self.run_buffers(mem);
        self.answer_queries(mem);
        let is_enabled = self.registers[ENABLE] & ENABLED != 0;
        if let Some(old) = self.old.as_mut().filter(|_| !is_enabled) {
            old.draw(&self.memory.memory, &mut self.picture);
        }
        let shown = if !is_enabled {
            self.size_registers.layout()
        } else {
            self.own_layout().filter(|_| self.registers[TRACES] != 0)
        };
        if let Some(layout) = shown {
            self.picture.follow(&self.memory.memory, layout);
        }
        if let Some(renderer) = self.renderer.as_mut().filter(|_| self.picture.is_on_card()) {
            renderer.present();
        }
        self.picture.show();
    }

    fn take_msi(&mut self) -> Option<Msi> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<((u32, u32), Range<usize>)>>>;

    struct Screen(Seen);

    impl Display for Screen {
        fn size(&self) -> (u32, u32) {
            (1024, 768)
        }
        fn present(&mut self, width: u32, height: u32, _: &[u8]) {
            self.0.lock().unwrap().push(((width, height), 0..height as usize));
        }
        fn present_rows(&mut self, width: u32, height: u32, _: &[u8], changed: Range<usize>) {
            self.0.lock().unwrap().push(((width, height), changed));
        }
    }

    const START: u32 = 4096;
    /// Small enough for commands to go beyond its end
    const END: u32 = START + 128;

    fn card() -> (Svga, Seen) {
        card_with(Vec::new())
    }

    fn card_with(abilities_3d: Vec<u32>) -> (Svga, Seen) {
        card_like(Level::SharedMemory, abilities_3d, Vec::new())
    }

    fn card_like(level: Level, abilities_3d: Vec<u32>, more: Vec<[u32; 2]>) -> (Svga, Seen) {
        let seen = Seen::default();
        let waker = Waker::new(&Arc::default(), 0);
        let mappers = [Mapper::for_tests(), Mapper::for_tests()];
        let display = Box::new(Screen(Arc::clone(&seen)));
        let mut card = Svga::new(display, mappers, waker, abilities_3d, more, level).unwrap();
        for (number, val) in [(MIN, START), (MAX, END), (NEXT, START), (STOP, START)] {
            card.set_number(number, val);
        }
        let mem = GuestMemory::for_tests(0x1000);
        set(&mut card, ENABLE, ENABLED, &mem);
        set(&mut card, RING_READY, 1, &mem);
        (card, seen)
    }

    fn set(card: &mut Svga, register: usize, val: u32, mem: &GuestMemory) {
        card.write_port(INDEX, 4, register as u32, mem);
        card.write_port(VALUE, 4, val, mem);
    }

    fn get(card: &mut Svga, register: usize) -> u32 {
        card.index = register;
        card.read_port(VALUE, 4)
    }

    fn send(card: &mut Svga, words: &[u32], mem: &GuestMemory) {
        let mut next = card.number(NEXT);
        for &word in words {
            card.set_number(next as usize / 4, word);
            next = if next + 4 == END { START } else { next + 4 };
        }
        card.set_number(NEXT, next);
        set(card, SYNC, 1, mem);
        assert_eq!(get(card, BUSY), 1);
        card.poll(mem);
        assert_eq!(get(card, BUSY), 0);
    }

    #[test]
    fn the_firmware_and_a_simple_driver_show_the_memory() {
        let (mut card, seen) = card();
        let mem = GuestMemory::for_tests(0x1000);
        set(&mut card, ENABLE, 0, &mem);
        for (register, val) in [(1, 640), (2, 480), (3, 32), (4, 0x41)] {
            card.write_port(FIXED_PORTS, 2, register, &mem);
            card.write_port(FIXED_PORTS + 2, 2, val, &mem);
        }
        card.poll(&mem);
        assert_eq!(get(&mut card, WIDTH), 1024); // What the user wants
        for (register, val) in [(ID, VERSION_2), (WIDTH, 800), (HEIGHT, 600), (TRACES, 0)] {
            set(&mut card, register, val, &mem);
        }
        set(&mut card, ID, VERSION_2 + 1, &mem);
        assert_eq!((get(&mut card, ID), get(&mut card, BYTES_PER_LINE)), (VERSION_2, 3200));
        set(&mut card, ENABLE, ENABLED, &mem);
        send(&mut card, &[UPDATE, 0, 0, 800, 600], &mem);
        card.memory.memory.write(3200 * 7 + 40, &[1, 2, 3, 0]);
        card.poll(&mem); // Not told, so not seen
        send(&mut card, &[UPDATE, 8, 5, 5000, 3], &mem);
        assert_eq!(card.picture.line(10, 7, 1), [1, 2, 3, 0]);
        let expected = [((640, 480), 0..480), ((800, 600), 0..600), ((800, 600), 5..8)];
        assert_eq!(*seen.lock().unwrap(), expected);
    }

    #[test]
    fn a_bios_can_use_it_until_the_driver_does() {
        let (mut card, seen) = card();
        let mem = GuestMemory::for_tests(0x1000);
        card.become_old();
        set(&mut card, ENABLE, 0, &mem);
        let size = |card: &mut Svga, values: &[(u32, u32)]| {
            for &(register, val) in values {
                card.write_port(FIXED_PORTS + 0x30, 2, register, &mem);
                card.write_port(FIXED_PORTS + 0x31, 2, val, &mem);
            }
        };
        size(&mut card, &[(1, 640), (2, 480), (3, 32), (4, 0x41)]);
        card.memory.memory.write(4, &[1, 2, 3, 0]);
        card.poll(&mem);
        assert_eq!(card.picture.line(1, 0, 1), [1, 2, 3, 0]);
        for (register, val) in [(WIDTH, 800), (HEIGHT, 600), (ENABLE, ENABLED)] {
            set(&mut card, register, val, &mem);
        }
        card.poll(&mem);
        set(&mut card, ENABLE, 0, &mem);
        card.poll(&mem);
        let sizes: Vec<_> = seen.lock().unwrap().iter().map(|seen| seen.0).collect();
        assert_eq!(sizes, [(640, 480), (800, 600), (640, 480)]);
        assert_eq!(card.fixed_memory(), OLD_SCREEN);
    }

    #[test]
    fn copies_from_scattered_guest_memory() {
        let (mut card, _) = card();
        let mem = GuestMemory::for_tests(0x10000);
        send(&mut card, &[DEFINE_SCREEN, 44, 0, 3, 64, 32, 0, 0, 0, 0, 0, 0], &mem);
        // Two pages in the wrong order
        send(&mut card, &[DEFINE_REGION, 5, 2], &mem);
        send(&mut card, &[FILL_REGION, 5, PAGES_64, 0, 2, 9, 0, 3, 0], &mem);
        send(&mut card, &[DEFINE_SOURCE, 5, 4096 - 8, 256, 32 | 24 << 8], &mem);
        mem.write_u32(0x9FFC, 0x11);
        mem.write_u32(0x3000, 0x22);
        send(&mut card, &[COPY_TO_SCREEN, 1, 0, 10, 20, 12, 21, 0], &mem);
        assert_eq!(card.picture.line(10, 20, 2), [0x11, 0, 0, 0, 0x22, 0, 0, 0]);
        // Partly outside the screen, and back into the card's own memory
        send(&mut card, &[DEFINE_SOURCE, OWN_MEMORY, 0, 400, 32 | 24 << 8], &mem);
        send(&mut card, &[COPY_FROM_SCREEN, 0, 0, 10, 20, 900, 900, 0], &mem);
        let mut back = [0; 8];
        card.memory.memory.read(0, &mut back);
        assert_eq!(back, [0x11, 0, 0, 0, 0x22, 0, 0, 0]);
        // Pages that the region does not have
        send(&mut card, &[DEFINE_SOURCE, 5, 8192, 256, 32], &mem);
        send(&mut card, &[COPY_TO_SCREEN, 0, 0, 0, 0, 64, 32, 0], &mem);
        assert!(card.has_complained);
        assert_eq!(card.picture.line(0, 0, 1), [0; 4]);
    }

    #[test]
    fn tells_of_fences_and_survives_nonsense() {
        let (mut card, _) = card();
        let mem = GuestMemory::for_tests(0x1000);
        send(&mut card, &[SET_FENCE, 1], &mem);
        assert!(!card.pulls_line()); // Nobody asked
        set(&mut card, WANTED_EVENTS, GOAL_REACHED, &mem);
        card.set_number(FENCE_GOAL, 3);
        send(&mut card, &[SET_FENCE, 2], &mem);
        assert!(!card.pulls_line());
        send(&mut card, &[SET_FENCE, 4], &mem);
        assert_eq!((card.number(FENCE), card.pulls_line()), (4, true));
        card.write_port(EVENTS, 4, GOAL_REACHED, &mem);
        assert!(!card.pulls_line());
        // Half a command waits for the rest.
        send(&mut card, &[UPDATE, 0], &mem);
        assert_ne!(card.number(NEXT), card.number(STOP));
        send(&mut card, &[0, 1, 1], &mem);
        assert_eq!(card.number(NEXT), card.number(STOP));
        for nonsense in [&[777, 1, 2][..], &[DEFINE_ALPHA_POINTER, 0, 0, 0, u32::MAX, u32::MAX]] {
            send(&mut card, nonsense, &mem);
            assert_eq!(card.number(NEXT), card.number(STOP));
        }
        for (min, max, next) in [(0, 0, 0), (START, u32::MAX, START), (START, END, END), (START, END, 5)] {
            card.set_number(MIN, min);
            card.set_number(MAX, max);
            card.set_number(NEXT, next);
            card.poll(&mem);
        }
    }

    const HEADER: usize = 0x1000;
    const COMMANDS: usize = 0x2000;

    /// Puts commands into a buffer and tells the card. Returns the place of the header.
    fn send_buffer(card: &mut Svga, number: usize, queue: u32, words: &[u32], mem: &GuestMemory) -> usize {
        let (header, commands) = (HEADER + number * 64, COMMANDS + number * 0x400);
        mem.write_bytes(header, &[0; 64]);
        for (i, &word) in words.iter().enumerate() {
            mem.write_u32(commands + i * 4, word);
        }
        mem.write_u64(header + 8, number as u64);
        mem.write_u32(header + 20, words.len() as u32 * 4);
        mem.write_u64(header + 24, commands as u64);
        set(card, BUFFER_LOW, header as u32 | queue, mem);
        header
    }

    /// The entries of a card that can do nothing in 3D but has it
    fn some_3d() -> Vec<u32> {
        vec![4, 0x100, 0, 1, 0]
    }

    #[test]
    fn runs_buffers_of_commands() {
        const CONTROL: u32 = 0x3F;
        let (mut card, _) = card_with(some_3d());
        let mem = GuestMemory::for_tests(0x10000);
        set(&mut card, WANTED_EVENTS, BUFFER_DONE | ERROR, &mem);
        set(&mut card, ABILITY_3D_VALUE, 0, &mem);
        assert_eq!(get(&mut card, ABILITY_3D_VALUE), 1);
        assert_eq!(get(&mut card, ABILITIES) & NEWER_ABILITIES, NEWER_ABILITIES);
        let status = |header: usize| (mem.read_u32(header), mem.read_u32(header + 4));
        // Runs later, but in order
        let first = send_buffer(&mut card, 0, 0, &[SET_FENCE, 5], &mem);
        let second = send_buffer(&mut card, 1, 0, &[NOTHING, SET_FENCE, 6], &mem);
        assert_eq!((status(first).0, card.pulls_line()), (0, false));
        card.poll(&mem);
        assert_eq!((status(first).0, status(second).0, card.number(FENCE)), (1, 1, 6));
        assert_eq!(card.events, BUFFER_DONE);
        card.write_port(EVENTS, 4, BUFFER_DONE, &mem);
        // A mistake stops everything after it.
        let wrong = send_buffer(&mut card, 0, 0, &[SET_FENCE, 7, 777, 0], &mem);
        let nameless = send_buffer(&mut card, 0, 0, &[SET_FENCE, 7, 777, 0], &mem);
        assert_eq!(wrong, nameless);
        let after = send_buffer(&mut card, 1, 0, &[SET_FENCE, 8], &mem);
        card.poll(&mem);
        assert_eq!((status(wrong), status(after).0), ((3, 8), 0));
        assert_eq!((card.number(FENCE), card.events), (7, BUFFER_DONE | ERROR));
        // The guest takes back what has a number, and starts the card again.
        let control = send_buffer(&mut card, 2, CONTROL, &[2, 0, 1, 1, 1, 0], &mem);
        assert_eq!((status(control).0, status(after).0), (1, 5));
        // What is left is the one without a number, now with other commands.
        send_buffer(&mut card, 3, 0, &[SET_FENCE, 9], &mem);
        mem.write_u32(COMMANDS + 8, SET_FENCE);
        card.poll(&mem);
        assert_eq!(card.number(FENCE), 9);
        // Nonsense
        let unknown = send_buffer(&mut card, 0, 7, &[], &mem);
        assert_eq!(status(unknown).0, Status::Refused as u32);
        let header = send_buffer(&mut card, 0, 0, &[NOTHING], &mem);
        mem.write_u32(header + 20, u32::MAX);
        card.poll(&mem);
        assert_eq!(status(header).0, Status::HeaderError as u32);
        let full: Vec<_> =
            (0..33).map(|_| send_buffer(&mut card, 1, 0, &[NOTHING], &mem)).collect();
        assert_eq!(status(full[0]).0, Status::QueueFull as u32);
        set(&mut card, BUFFER_LOW, 0xFFFF_FFC0, &mem);
    }

    #[test]
    fn shows_a_surface_in_shared_memory() {
        if Renderer::new().is_err() {
            return;
        }
        let (mut card, _) = card_with(some_3d());
        let mem = GuestMemory::for_tests(0x20000);
        let command = |kind: u32, args: &[u32]| [&[kind, args.len() as u32 * 4], args].concat();
        const ROW: u32 = 3;
        let start = [
            command(SET_TABLE_64, &[0, 1, 0, 4096, 0, ROW]),
            command(DEFINE_SHARED_64, &[4, ROW, 8, 0, 0x4000]),
            command(1097, &[9, 0, 1, 1, 0, 0, 64, 32, 1]),
            command(1099, &[9, 4]),
            command(DEFINE_TARGET, &[0, 64, 32, 0, 0, 0, 0]),
            command(BIND_TARGET, &[0, 9, 0, 0]),
        ];
        let header = send_buffer(&mut card, 0, 0, &start.concat(), &mem);
        card.poll(&mem);
        assert_eq!((mem.read_u32(header), card.has_screen), (1, true));
        mem.write_u32(0x8000 + 3 * 256 + 20, 0x11_2233);
        let update = [
            command(1101, &[9, 0, 0, 4, 2, 0, 10, 10, 1]),
            command(UPDATE_TARGET, &[0, 4, 2, 10, 10]),
            command(SHARED_FENCE, &[77, 4, 0x3000]),
        ];
        // From shared memory too
        for (i, word) in update.concat().into_iter().enumerate() {
            mem.write_u32(0xA000 + i * 4, word);
        }
        let header = HEADER + 64;
        for (i, val) in [0, 0, 1, 0, 4, update.concat().len() as u32 * 4, 4, 0x2000].into_iter().enumerate() {
            mem.write_u32(header + i * 4, val);
        }
        set(&mut card, BUFFER_LOW, header as u32, &mem);
        card.poll(&mem);
        assert_eq!(mem.read_u32(header), 1);
        assert_eq!(card.picture.line(5, 3, 1)[..3], [0x33, 0x22, 0x11]);
        assert_eq!(mem.read_u32(0xB000), 77);
        assert_eq!(card.complaints_3d, 0);
        let stop = [
            command(SHARED_FENCE, &[77, 4, 0x4000]),
            command(DESTROY_TARGET, &[0]),
            command(SET_TABLE_64, &[0, 0, 0, 0, 0, u32::MAX]),
        ];
        send_buffer(&mut card, 0, 0, &stop.concat(), &mem);
        card.poll(&mem);
        assert_eq!((card.complaints_3d, card.has_screen), (1, false));
        assert!(!card.shared.move_bytes(4, 0, &mut [0], false, &mem));
    }

    #[test]
    fn the_usual_card_has_nothing_newer() {
        let (mut card, _) = card_like(Level::DirectX9, some_3d(), Vec::new());
        let mem = GuestMemory::for_tests(0x10000);
        assert_eq!(get(&mut card, ABILITIES) & NEWER_ABILITIES, 0);
        let header = send_buffer(&mut card, 0, 0, &[SET_FENCE, 5], &mem);
        card.poll(&mem);
        assert_eq!((mem.read_u32(header), card.number(FENCE)), (0, 0));
        assert_eq!(get(&mut card, LARGEST_SHARED), 0);
    }

    #[test]
    fn only_the_newest_card_is_for_directx_11() {
        const CONTEXTS: u32 = 95;
        for level in [Level::DirectX9, Level::SharedMemory, Level::DirectX11] {
            let is_newest = level == Level::DirectX11;
            let more = if is_newest { vec![[CONTEXTS, 1]] } else { Vec::new() };
            let (mut card, _) = card_like(level, some_3d(), more);
            let mem = GuestMemory::for_tests(0x1000);
            assert_eq!(get(&mut card, ABILITIES) & ABILITY_DIRECTX_11 != 0, is_newest);
            assert_eq!(get(&mut card, SECOND_ABILITIES) != 0, is_newest);
            if level == Level::DirectX9 {
                continue; // It cannot be asked.
            }
            set(&mut card, ABILITY_3D_VALUE, CONTEXTS, &mem);
            assert_eq!(get(&mut card, ABILITY_3D_VALUE), is_newest as u32);
        }
        let (mut card, _) = card_like(Level::DirectX11, Vec::new(), Vec::new());
        assert_eq!(get(&mut card, ABILITIES) & (ABILITY_DIRECTX_11 | NEWER_ABILITIES), 0);
    }
}
