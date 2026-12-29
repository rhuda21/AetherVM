//! A graphics card like the one of VMware's machines (SVGA II). Linux has a driver for it. The guest
//! puts commands into a ring in the card's memory, and the card copies pictures from its own memory
//! or the guest's to the screen. `svga3d` runs the commands for 3D.
//!
//! Until the driver takes over, the firmware uses the registers of `basic_display`.

use super::basic_display::{Clock, Layout, MappedBar, Picture, SizeRegisters};
use super::svga3d::{Regions, Renderer, Shown};
use super::svga_trace::{Kind, Trace};
use super::pci::{ConfigSpace, FIXED_PORTS, Msi, PORT_COUNT, PciDevice};
use super::virtio_gpu::Display;
use crate::memory::{GuestMemory, Mapper};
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

// Events
const ANY_FENCE: u32 = 1 << 0;
const PROGRESS: u32 = 1 << 1;
const GOAL_REACHED: u32 = 1 << 2;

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

const LARGEST_REGION_ID: u32 = 8192;
/// In pages of 4 KB
const LARGEST_REGIONS: u32 = 1 << 18;
const PAGE: usize = 4096;
/// The region that stands for the card's own memory
const OWN_MEMORY: u32 = u32::MAX - 1;
const ONLY_SCREEN: u32 = 0;
/// Stands for wherever a place is among all screens
const ANY_SCREEN: u32 = u32::MAX;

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
    /// Started when the guest uses 3D for the first time
    renderer: Option<Renderer>,
    complaints_3d: usize,
    trace: Trace,
    waker: Waker,
    _clock: Clock,
}

/// What a guest may ask through VMware's query port before it starts the card. The driver for
/// Windows does, and uses no 3D without an answer.
#[derive(Clone, Copy)]
pub struct Abilities {
    card: u32,
    ring: u32,
    version_3d: u32,
}

impl Abilities {
    pub fn new(has_3d: bool) -> Self {
        let (more, version_3d) = if has_3d { (ABILITY_3D, VERSION_3D) } else { (0, 0) };
        Self { card: ABILITY_BITS | more, ring: RING_ABILITY_BITS, version_3d }
    }

    /// The answer to a question of the given kind, or `None` if it is unknown.
    pub fn answer(&self, kind: u16) -> Option<u32> {
        const MORE_ABILITIES: u16 = 3;
        match kind {
            0 => Some(self.card),
            1 => Some(self.ring),
            2 => Some(self.version_3d),
            MORE_ABILITIES => Some(0),
            _ => None,
        }
    }
}

impl Svga {
    /// `waker` has the device handle commands and look at the picture. `abilities_3d` comes from
    /// `svga3d::abilities`, and is empty for a card without 3D.
    pub fn new(
        display: Box<dyn Display>,
        [for_picture, for_ring]: [Mapper; 2],
        waker: Waker,
        abilities_3d: Vec<u32>,
    ) -> windows::core::Result<Self> {
        let mut config = ConfigSpace::new(0x15AD, 0x0405, 0x03_0000);
        // Ports, memory, bus master, no interrupt line
        config.set_writable(COMMAND, &0x0407u16.to_le_bytes());
        config.set(0x08, &[0]); // The revision that VMware's drivers are made for
        config.set(0x2C, &0x0405_15ADu32.to_le_bytes());
        config.set(PORT_BAR, &[0x01]);
        config.set_writable(PORT_BAR, &((!(PORT_COUNT - 1)) & 0xFFFF).to_le_bytes());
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
            abilities_3d,
            renderer: None,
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
        Abilities::new(!self.abilities_3d.is_empty())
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
            RING_START => self.ring.address(&self.config),
            RING_BYTES => RING_SIZE,
            BUSY => self.is_rung as u32,
            RING_NUMBERS => NUMBER_COUNT,
            SCREEN_COUNT => 1,
            MOST_REGIONS => LARGEST_REGION_ID,
            MOST_PAGES => LARGEST_REGIONS,
            MEMORY => LARGEST_REGIONS / 2 * PAGE as u32 + PICTURE_SIZE,
            _ => self.registers.get(register).copied().unwrap_or(0),
        }
    }

    fn write_register(&mut self, register: usize, val: u32) {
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
            ENABLE if val & ENABLED == 0 => self.has_screen = false,
            _ => {}
        }
        if let Some(old) = self.registers.get_mut(register) {
            *old = val;
        }
    }

    fn announce(&mut self, events: u32) {
        self.events |= events & self.registers[WANTED_EVENTS];
    }

    /// Runs what is waiting in the ring.
    fn run_commands(&mut self, mem: &GuestMemory) {
        if self.registers[RING_READY] == 0 {
            self.is_rung = false;
            return;
        }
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
        if let Some(mut renderer) = self.renderer.take() {
            renderer.answer(false, &Reach { card: self, mem });
            self.renderer = Some(renderer);
        }
    }

    /// Runs a command for 3D.
    fn run_3d(&mut self, words: &[u32], mem: &GuestMemory) {
        let mut renderer = match self.renderer.take() {
            Some(renderer) => renderer,
            None => match Renderer::new() {
                Ok(renderer) => {
                    println!("[AetherVM] The guest uses 3D on the graphics card.");
                    renderer
                }
                Err(e) => return self.complain(&format!("cannot start 3D: {e}")),
            },
        };
        // The number, and how many bytes follow
        let args = words.get(2..).unwrap_or(&[]);
        let shown = renderer.run(words[0], args, &Reach { card: self, mem });
        for complaint in renderer.take_complaints() {
            self.complain_about_3d(&complaint);
        }
        self.renderer = Some(renderer);
        if let Some(shown) = shown.filter(|_| self.has_screen) {
            self.show(&shown);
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
            SET_FENCE => self.set_fence(arg(0)),
            DEFINE_SCREEN => {
                let (id, size) = (arg(1), (arg(3), arg(4)));
                let fits = |side: u32| (1..=LARGEST_SCREEN).contains(&side);
                if id == ONLY_SCREEN && fits(size.0) && fits(size.1) {
                    self.picture.resize(size);
                    if !std::mem::replace(&mut self.has_driver, true) {
                        println!("[AetherVM] The guest uses its driver for VMware's graphics card.");
                    }
                    self.has_screen = true;
                } else {
                    self.complain(&format!("cannot make screen {id} of {}x{}", size.0, size.1));
                }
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
                self.run_3d(words, mem);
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
        let mut at = start;
        let mut rest = bytes;
        while !rest.is_empty() {
            let count = rest.len().min(PAGE - at % PAGE);
            let (part, next) = rest.split_at_mut(count);
            let Some(page) = pages.get(at / PAGE) else { return false };
            let Some(address) = page.checked_mul(PAGE as u64) else { return false };
            let address = address + (at % PAGE) as u64;
            if !mem.contains(address, count as u64) {
                return false;
            }
            if is_write {
                mem.write_bytes(address as usize, part);
            } else {
                mem.read_bytes(address as usize, part);
            }
            (at, rest) = (at + count, next);
        }
        true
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

impl Regions for Reach<'_> {
    fn read(&self, region: u32, start: usize, bytes: &mut [u8]) -> bool {
        self.card.move_bytes(region, start, bytes, false, self.mem)
    }

    fn write(&self, region: u32, start: usize, bytes: &[u8]) -> bool {
        self.card.move_bytes(region, start, &mut bytes.to_vec(), true, self.mem)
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
        let word = |i: usize| (i < waiting).then(|| self.word(i));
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
            _ => {
                self.at = self.end;
                return Some(Err(kind));
            }
        };
        let count = args + 1;
        if count > waiting {
            // It could never fit.
            if count as u64 * 4 >= (self.max - self.min) as u64 {
                self.at = self.end;
                return Some(Err(kind));
            }
            return None;
        }
        let words = (0..count).map(|i| self.word(i)).collect();
        let after = self.at + count as u32 * 4;
        self.at = if after >= self.max { after - (self.max - self.min) } else { after };
        Some(Ok(words))
    }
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

    fn fixed_ports(&self) -> Range<u16> {
        SIZE_PORTS
    }

    fn read_port(&mut self, offset: u32, _size: u8) -> u32 {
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

    fn write_port(&mut self, offset: u32, _size: u8, val: u32) {
        match offset {
            INDEX => self.index = val as usize,
            VALUE => self.write_register(self.index, val),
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
        let shown = if self.registers[ENABLE] & ENABLED == 0 {
            self.size_registers.layout()
        } else {
            self.own_layout().filter(|_| self.registers[TRACES] != 0)
        };
        if let Some(layout) = shown {
            self.picture.follow(&self.memory.memory, layout);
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
        let seen = Seen::default();
        let waker = Waker::new(&Arc::default(), 0);
        let mappers = [Mapper::for_tests(), Mapper::for_tests()];
        let display = Box::new(Screen(Arc::clone(&seen)));
        let mut card = Svga::new(display, mappers, waker, abilities_3d).unwrap();
        for (number, val) in [(MIN, START), (MAX, END), (NEXT, START), (STOP, START)] {
            card.set_number(number, val);
        }
        set(&mut card, ENABLE, ENABLED);
        set(&mut card, RING_READY, 1);
        (card, seen)
    }

    fn set(card: &mut Svga, register: usize, val: u32) {
        card.write_port(INDEX, 4, register as u32);
        card.write_port(VALUE, 4, val);
    }

    fn get(card: &mut Svga, register: usize) -> u32 {
        card.write_port(INDEX, 4, register as u32);
        card.read_port(VALUE, 4)
    }

    fn send(card: &mut Svga, words: &[u32], mem: &GuestMemory) {
        let mut next = card.number(NEXT);
        for &word in words {
            card.set_number(next as usize / 4, word);
            next = if next + 4 == END { START } else { next + 4 };
        }
        card.set_number(NEXT, next);
        set(card, SYNC, 1);
        assert_eq!(get(card, BUSY), 1);
        card.poll(mem);
        assert_eq!(get(card, BUSY), 0);
    }

    #[test]
    fn the_firmware_and_a_simple_driver_show_the_memory() {
        let (mut card, seen) = card();
        let mem = GuestMemory::for_tests(0x1000);
        set(&mut card, ENABLE, 0);
        for (register, val) in [(1, 640), (2, 480), (3, 32), (4, 0x41)] {
            card.write_port(FIXED_PORTS, 2, register);
            card.write_port(FIXED_PORTS + 2, 2, val);
        }
        card.poll(&mem);
        assert_eq!(get(&mut card, WIDTH), 1024); // What the user wants
        for (register, val) in [(ID, VERSION_2), (WIDTH, 800), (HEIGHT, 600), (TRACES, 0)] {
            set(&mut card, register, val);
        }
        set(&mut card, ID, VERSION_2 + 1);
        assert_eq!((get(&mut card, ID), get(&mut card, BYTES_PER_LINE)), (VERSION_2, 3200));
        set(&mut card, ENABLE, ENABLED);
        send(&mut card, &[UPDATE, 0, 0, 800, 600], &mem);
        card.memory.memory.write(3200 * 7 + 40, &[1, 2, 3, 0]);
        card.poll(&mem); // Not told, so not seen
        send(&mut card, &[UPDATE, 8, 5, 5000, 3], &mem);
        assert_eq!(card.picture.line(10, 7, 1), [1, 2, 3, 0]);
        let expected = [((640, 480), 0..480), ((800, 600), 0..600), ((800, 600), 5..8)];
        assert_eq!(*seen.lock().unwrap(), expected);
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
        set(&mut card, WANTED_EVENTS, GOAL_REACHED);
        card.set_number(FENCE_GOAL, 3);
        send(&mut card, &[SET_FENCE, 2], &mem);
        assert!(!card.pulls_line());
        send(&mut card, &[SET_FENCE, 4], &mem);
        assert_eq!((card.number(FENCE), card.pulls_line()), (4, true));
        card.write_port(EVENTS, 4, GOAL_REACHED);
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
}
