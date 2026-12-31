//! A graphics card with everything that VGA cards have had since 1987: text, 16 and 256 colors, and
//! the larger pictures that came later. BIOS programs, DOS and the first screens of Windows need
//! that. It is the "standard" card of Bochs and QEMU, for which SeaBIOS has a driver.

use crate::clock;
use super::basic_display::{Clock, MappedBar, Picture};
use super::pci::{ConfigSpace, FIXED_PORTS, Msi, PciDevice};
use super::virtio_gpu::Display;
use crate::memory::{GuestMemory, HostMemory, Mapper, OLD_SCREEN};
use crate::wake::Waker;
use std::ops::Range;
use std::time::Instant;

const PICTURE_BAR: usize = 0x10;
pub(super) const MEMORY_SIZE: usize = 16 << 20;
const COMMAND: usize = 0x04;

/// The ports of VGA cards, and those for larger pictures
pub(super) const PORTS: [Range<u16>; 2] = [0x3B0..0x3E0, 0x1CE..0x1D1];
const FIRST_PORT: u16 = PORTS[0].start;
const SIZE_INDEX: u32 = FIXED_PORTS + 0x30;
const SIZE_VALUES: [u32; 2] = [SIZE_INDEX + 1, SIZE_INDEX + 2];

const PLANES: usize = 4;
/// How long the cursor and blinking letters are visible and hidden
const CURSOR_BLINK_MS: u128 = 270;
const TEXT_BLINK_MS: u128 = 530;

/// The registers for larger pictures.
struct Sizes {
    index: usize,
    values: [u16; 11],
}

const ID: usize = 0;
const WIDTH: usize = 1;
const HEIGHT: usize = 2;
const DEPTH: usize = 3;
const ENABLE: usize = 4;
const BANK: usize = 5;
const LINE_WIDTH: usize = 6;
const ALL_LINES: usize = 7;
const LEFT: usize = 8;
const TOP: usize = 9;
const MEMORY: usize = 10;

const ENABLED: u16 = 1;
const TELL_LIMITS: u16 = 2;
const WIDE_PALETTE: u16 = 0x20;
const KEEP_MEMORY: u16 = 0x80;
const VERSION: u16 = 0xB0C5;

impl Sizes {
    fn new() -> Self {
        let mut values = [0; 11];
        values[ID] = VERSION;
        values[MEMORY] = (MEMORY_SIZE >> 16) as u16;
        Self { index: 0, values }
    }

    fn is_on(&self) -> bool {
        self.values[ENABLE] & ENABLED != 0
    }

    /// How many bytes a line of the picture has.
    fn line(&self) -> usize {
        let width = self.values[LINE_WIDTH].max(self.values[WIDTH]) as usize;
        match self.values[DEPTH] {
            4 => width / 2, // One bit in each plane
            depth => width * (depth as usize).div_ceil(8),
        }
    }

    fn read(&self) -> u16 {
        let limits = [(WIDTH, 2560), (HEIGHT, 1600), (DEPTH, 32)];
        let limit = limits.iter().find(|limit| limit.0 == self.index);
        if let Some(limit) = limit.filter(|_| self.values[ENABLE] & TELL_LIMITS != 0) {
            return limit.1;
        }
        match self.index {
            ALL_LINES => (MEMORY_SIZE / self.line().max(1)).min(0xFFFF) as u16,
            index => self.values.get(index).copied().unwrap_or(0),
        }
    }

    /// Returns whether the memory should be cleared.
    fn write(&mut self, val: u16) -> bool {
        let was_on = self.is_on();
        match self.index {
            // The BIOS checks whether this remembers what it asks for.
            ID if val & 0xFFF0 == VERSION & 0xFFF0 => self.values[ID] = val,
            WIDTH | HEIGHT | DEPTH | BANK | LEFT | TOP | LINE_WIDTH => self.values[self.index] = val,
            ENABLE => {
                self.values[ENABLE] = val;
                if self.is_on() && !was_on {
                    self.values[LINE_WIDTH] = self.values[WIDTH];
                    (self.values[LEFT], self.values[TOP], self.values[BANK]) = (0, 0, 0);
                    return val & KEEP_MEMORY == 0;
                }
                if !self.is_on() {
                    self.values[BANK] = 0;
                }
            }
            _ => {}
        }
        false
    }
}

/// A group of registers that are chosen by their number.
struct Group<const N: usize> {
    index: u8,
    values: [u8; N],
}

impl<const N: usize> Group<N> {
    fn new() -> Self {
        Self { index: 0, values: [0; N] }
    }

    fn read(&self) -> u8 {
        self.values.get(self.index as usize).copied().unwrap_or(0)
    }

    fn write(&mut self, val: u8) {
        if let Some(value) = self.values.get_mut(self.index as usize) {
            *value = val;
        }
    }
}

/// The colors, as red, green and blue from 0 to 63.
struct Palette {
    colors: [[u8; 3]; 256],
    mask: u8,
    read_at: usize,
    write_at: usize,
    is_reading: bool,
}

/// What the ports have set.
struct Registers {
    general: u8,
    sequencer: Group<8>,
    graphics: Group<16>,
    screen: Group<32>,
    colors: Group<32>,
    /// Whether the next byte for `colors` is a value, not a number
    is_color_value: bool,
    palette: Palette,
    /// The bytes that were read last from all planes
    latches: [u8; PLANES],
}

impl Registers {
    /// The memory that the system sees at `OLD_SCREEN`, and its size.
    fn window(&self) -> (u32, u32) {
        match self.graphics.values[6] >> 2 & 3 {
            0 => (0, 0x2_0000),
            1 => (0, 0x1_0000),
            2 => (0x1_0000, 0x8000),
            _ => (0x1_8000, 0x8000),
        }
    }

    /// Whether bytes follow each other over all planes.
    fn is_chained(&self) -> bool {
        self.sequencer.values[4] & 8 != 0
    }

    /// Whether even and odd bytes are in different planes, as text needs.
    fn is_paired(&self) -> bool {
        self.graphics.values[5] & 0x10 != 0
    }

    /// The color of a value from the color registers' point of view.
    fn color_number(&self, val: u8) -> u8 {
        let entry = self.colors.values[(val & 0xF) as usize];
        let select = self.colors.values[0x14];
        const REPLACES_TWO: u8 = 0x80;
        if self.colors.values[0x10] & REPLACES_TWO != 0 {
            (select & 0xF) << 4 | entry & 0xF
        } else {
            (select & 0xC) << 4 | entry & 0x3F
        }
    }
}

/// What all cards with these abilities have in common. The memory and the picture are the card's.
pub(super) struct OldCard {
    registers: Registers,
    sizes: Sizes,
    started: Instant,
    /// Whether anything has changed since the picture was drawn, as far as this sees it
    is_changed: bool,
    /// What blinked how when it was drawn
    drawn_blink: (bool, bool),
}

pub struct Vga {
    config: ConfigSpace,
    memory: MappedBar,
    picture: Picture,
    card: OldCard,
    _clock: Clock,
}

impl Vga {
    /// The name under which the BIOS looks for this card's program
    pub const ROM_FILE: &'static str = "pci1234,1111.rom";

    /// `waker` has the device look at the picture.
    pub fn new(
        display: Box<dyn Display>,
        mapper: Mapper,
        waker: Waker,
    ) -> windows::core::Result<Self> {
        const HARMLESS_TO_READ: u8 = 0x08;
        let mut config = ConfigSpace::new(0x1234, 0x1111, 0x03_0000);
        config.set_writable(COMMAND, &0x0007u16.to_le_bytes());
        config.set(0x2C, &0x1100_1AF4u32.to_le_bytes());
        config.set_writable(0x3C, &[0xFF]);
        let size = MEMORY_SIZE as u32;
        let memory = MappedBar::new(&mut config, PICTURE_BAR, size, HARMLESS_TO_READ, mapper)?;
        Ok(Self {
            config,
            memory,
            picture: Picture::new(display),
            card: OldCard::new(),
            _clock: Clock::start(waker),
        })
    }
}

impl OldCard {
    pub fn new() -> Self {
        let palette = Palette {
            colors: [[0; 3]; 256],
            mask: 0xFF,
            read_at: 0,
            write_at: 0,
            is_reading: false,
        };
        let registers = Registers {
            general: 0,
            sequencer: Group::new(),
            graphics: Group::new(),
            screen: Group::new(),
            colors: Group::new(),
            is_color_value: false,
            palette,
            latches: [0; PLANES],
        };
        Self {
            registers,
            sizes: Sizes::new(),
            started: clock::now(),
            is_changed: true,
            drawn_blink: (false, false),
        }
    }

    /// Something else was on the screen, so all of the picture has to be drawn again.
    pub fn redraw(&mut self) {
        self.is_changed = true;
    }

    /// The offset within the window, and in all of the memory with the chosen bank.
    fn window_offset(&self, offset: u32) -> Option<usize> {
        let (start, size) = self.registers.window();
        let offset = offset.checked_sub(start).filter(|&offset| offset < size)?;
        Some(offset as usize + ((self.sizes.values[BANK] as usize) << 16))
    }

    fn read_byte(&mut self, offset: u32, memory: &HostMemory) -> u8 {
        let Some(at) = self.window_offset(offset) else { return 0xFF };
        let mut byte = [0];
        let registers = &mut self.registers;
        let plane = registers.graphics.values[4] as usize & 3;
        if registers.is_chained() {
            if at < MEMORY_SIZE {
                memory.read(at, &mut byte);
            }
            return byte[0];
        }
        if registers.is_paired() {
            let at = (at >> 1) * PLANES + (plane & 2 | at & 1);
            if at < MEMORY_SIZE {
                memory.read(at, &mut byte);
            }
            return byte[0];
        }
        if (at + 1) * PLANES > MEMORY_SIZE {
            return 0xFF;
        }
        memory.read(at * PLANES, &mut registers.latches);
        const COMPARE: u8 = 8;
        if registers.graphics.values[5] & COMPARE == 0 {
            return registers.latches[plane];
        }
        // Tells which pixels have a certain color.
        let (color, relevant) = (registers.graphics.values[2], registers.graphics.values[7]);
        let mut differs = 0;
        for (plane, latch) in registers.latches.iter().enumerate() {
            if relevant & 1 << plane != 0 {
                differs |= latch ^ if color & 1 << plane != 0 { 0xFF } else { 0 };
            }
        }
        !differs
    }

    fn write_byte(&mut self, offset: u32, val: u8, memory: &HostMemory) {
        let Some(at) = self.window_offset(offset) else { return };
        self.is_changed = true;
        let registers = &self.registers;
        let planes = registers.sequencer.values[2];
        if registers.is_chained() || registers.is_paired() {
            let (plane, at) = if registers.is_chained() {
                (at % PLANES, at)
            } else {
                let plane = registers.graphics.values[4] as usize & 2 | at & 1;
                (plane, (at >> 1) * PLANES + plane)
            };
            if planes & 1 << plane != 0 && at < MEMORY_SIZE {
                memory.write(at, &[val]);
            }
            return;
        }
        if (at + 1) * PLANES > MEMORY_SIZE {
            return;
        }
        let graphics = &registers.graphics.values;
        let (set, uses_set) = (graphics[0], graphics[1]);
        let (function, turn) = (graphics[3] >> 3 & 3, graphics[3] as u32 & 7);
        let mask = graphics[8];
        let fill = |bits: u8, plane: usize| if bits & 1 << plane != 0 { 0xFF } else { 0 };
        let latches = registers.latches;
        let combine = |source: u8, plane: usize, mask: u8| {
            let latch = latches[plane];
            let result = match function {
                0 => source,
                1 => source & latch,
                2 => source | latch,
                _ => source ^ latch,
            };
            result & mask | latch & !mask
        };
        let result: [u8; PLANES] = std::array::from_fn(|plane| match graphics[5] & 3 {
            0 => {
                let is_set = uses_set & 1 << plane != 0;
                let source = if is_set { fill(set, plane) } else { val.rotate_right(turn) };
                combine(source, plane, mask)
            }
            1 => latches[plane],
            2 => combine(fill(val, plane), plane, mask),
            _ => combine(fill(set, plane), plane, val.rotate_right(turn) & mask),
        });
        let mut now = [0; PLANES];
        memory.read(at * PLANES, &mut now);
        for plane in (0..PLANES).filter(|plane| planes & 1 << plane != 0) {
            now[plane] = result[plane];
        }
        memory.write(at * PLANES, &now);
    }

    fn read_register(&mut self, port: u16) -> u8 {
        let registers = &mut self.registers;
        match port {
            0x3C0 => registers.colors.index,
            0x3C1 => {
                let index = registers.colors.index as usize & 0x1F;
                registers.colors.values[index]
            }
            0x3C2 => 0x10,
            0x3C4 => registers.sequencer.index,
            0x3C5 => registers.sequencer.read(),
            0x3C6 => registers.palette.mask,
            0x3C7 => if registers.palette.is_reading { 3 } else { 0 },
            0x3C8 => (registers.palette.write_at / 3) as u8,
            0x3C9 => {
                let at = registers.palette.read_at;
                registers.palette.read_at = (at + 1) % 768;
                registers.palette.colors[at / 3][at % 3]
            }
            0x3CA => 0,
            0x3CC => registers.general,
            0x3CE => registers.graphics.index,
            0x3CF => registers.graphics.read(),
            0x3B4 | 0x3D4 => registers.screen.index,
            0x3B5 | 0x3D5 => registers.screen.read(),
            0x3BA | 0x3DA => {
                registers.is_color_value = false;
                self.beam()
            }
            _ => 0xFF,
        }
    }

    /// Tells where the electron beam would be. Programs wait for it to leave the picture.
    fn beam(&self) -> u8 {
        const LINE_NS: u128 = 31_778;
        const LINES: u128 = 525;
        const VISIBLE: u128 = 480;
        const VERTICAL: u8 = 8;
        const OUTSIDE: u8 = 1;
        let time = clock::elapsed(self.started).as_nanos();
        let line = time / LINE_NS % LINES;
        let is_beside = time % LINE_NS > LINE_NS * 4 / 5;
        let outside = if line >= VISIBLE || is_beside { OUTSIDE } else { 0 };
        let vertical = if (VISIBLE + 10..VISIBLE + 14).contains(&line) { VERTICAL } else { 0 };
        outside | vertical
    }

    fn write_register(&mut self, port: u16, val: u8) {
        self.is_changed = true;
        let registers = &mut self.registers;
        match port {
            0x3C0 if registers.is_color_value => {
                let index = registers.colors.index as usize & 0x1F;
                registers.colors.values[index] = val;
                registers.is_color_value = false;
            }
            0x3C0 => {
                registers.colors.index = val & 0x3F;
                registers.is_color_value = true;
            }
            0x3C2 => registers.general = val,
            0x3C4 => registers.sequencer.index = val & 7,
            0x3C5 => registers.sequencer.write(val),
            0x3C6 => registers.palette.mask = val,
            0x3C7 => {
                registers.palette.read_at = val as usize * 3;
                registers.palette.is_reading = true;
            }
            0x3C8 => {
                registers.palette.write_at = val as usize * 3;
                registers.palette.is_reading = false;
            }
            0x3C9 => {
                let at = registers.palette.write_at;
                registers.palette.write_at = (at + 1) % 768;
                registers.palette.colors[at / 3][at % 3] = val;
            }
            0x3CE => registers.graphics.index = val & 0xF,
            0x3CF => registers.graphics.write(val),
            0x3B4 | 0x3D4 => registers.screen.index = val & 0x1F,
            0x3B5 | 0x3D5 => {
                const PROTECT: u8 = 0x80;
                const SPLIT_BIT: u8 = 0x10;
                let is_protected = registers.screen.values[0x11] & PROTECT != 0;
                match registers.screen.index {
                    0..=6 if is_protected => {}
                    7 if is_protected => {
                        let old = registers.screen.values[7];
                        registers.screen.values[7] = old & !SPLIT_BIT | val & SPLIT_BIT;
                    }
                    _ => registers.screen.write(val),
                }
            }
            _ => {}
        }
    }

    /// All colors as pixels.
    fn pixels(&self) -> [[u8; 4]; 256] {
        let is_wide = self.sizes.is_on() && self.sizes.values[ENABLE] & WIDE_PALETTE != 0;
        let widen = |val: u8| if is_wide { val } else { (val & 0x3F) << 2 | (val & 0x3F) >> 4 };
        self.registers.palette.colors.map(|[r, g, b]| [widen(b), widen(g), widen(r), 0])
    }

    pub fn draw(&mut self, memory: &HostMemory, picture: &mut Picture) {
        if picture.has_card_picture() {
            picture.change_all();
            self.is_changed = true;
        }
        if self.sizes.is_on() {
            return self.draw_large(memory, picture);
        }
        let now = clock::elapsed(self.started).as_millis();
        let blink = (now / CURSOR_BLINK_MS % 2 == 0, now / TEXT_BLINK_MS % 2 == 0);
        let is_graphics = self.registers.graphics.values[6] & 1 != 0;
        let blinks = !is_graphics && self.drawn_blink != blink;
        if !std::mem::take(&mut self.is_changed) && !blinks {
            return;
        }
        self.drawn_blink = blink;
        const SCREEN_ON: u8 = 0x20;
        let is_off = self.registers.sequencer.values[1] & SCREEN_ON != 0
            || self.registers.colors.index & SCREEN_ON == 0;
        if is_off {
            let (width, height) = picture.size();
            for y in 0..height as usize {
                picture.line_mut(0, y, width as usize).fill(0);
            }
        } else if is_graphics {
            self.draw_graphics(memory, picture);
        } else {
            self.draw_text(blink, memory, picture);
        }
    }

    /// Draws one of the larger pictures.
    fn draw_large(&self, memory: &HostMemory, picture: &mut Picture) {
        let get = |register: usize| self.sizes.values[register] as usize;
        let (width, height, depth) = (get(WIDTH), get(HEIGHT), get(DEPTH));
        let line = self.sizes.line();
        let is_planar = depth == 4;
        let left = if is_planar { get(LEFT) / 2 } else { get(LEFT) * depth.div_ceil(8) };
        let start = get(TOP) * line + left;
        let used = if is_planar { width.div_ceil(8) * PLANES } else { width * depth.div_ceil(8) };
        let is_known = matches!(depth, 4 | 8 | 15 | 16 | 24 | 32);
        let fits = start + line * height <= MEMORY_SIZE;
        if !is_known || !fits || width == 0 || height == 0 {
            return;
        }
        let palette = self.pixels();
        picture.resize((width as u32, height as u32));
        let mut raw = vec![0; used];
        let mut pixels = vec![0; width * 4];
        for y in 0..height {
            memory.read(start + y * line, &mut raw);
            let targets = pixels.chunks_exact_mut(4);
            match depth {
                4 => {
                    for (x, target) in targets.enumerate() {
                        let color = self.registers.color_number(planar_pixel(&raw, x));
                        target.copy_from_slice(&palette[color as usize]);
                    }
                }
                8 => {
                    for (target, &val) in targets.zip(&raw) {
                        target.copy_from_slice(&palette[val as usize]);
                    }
                }
                15 | 16 => {
                    for (target, val) in targets.zip(raw.chunks_exact(2)) {
                        let val = u16::from_le_bytes([val[0], val[1]]);
                        target.copy_from_slice(&short_pixel(val, depth == 16));
                    }
                }
                24 => {
                    for (target, val) in targets.zip(raw.chunks_exact(3)) {
                        target[..3].copy_from_slice(val);
                    }
                }
                _ => pixels.copy_from_slice(&raw),
            }
            picture.show_line(y, &pixels);
        }
    }

    /// How many lines of the screen there are.
    fn screen_lines(&self) -> usize {
        let screen = &self.registers.screen.values;
        let more = screen[7] as usize;
        screen[0x12] as usize + ((more & 2) << 7) + ((more & 0x40) << 3) + 1
    }

    /// Where the picture starts, and the bytes of a line, in all planes together.
    fn screen_start(&self) -> (usize, usize) {
        let screen = &self.registers.screen.values;
        let start = u16::from_be_bytes([screen[0x0C], screen[0x0D]]) as usize;
        (start * PLANES, screen[0x13] as usize * 2 * PLANES)
    }

    /// The line from which on the picture starts at the beginning of the memory again
    fn split(&self) -> usize {
        let screen = &self.registers.screen.values;
        let (more, most) = (screen[7] as usize, screen[9] as usize);
        screen[0x18] as usize + ((more & 0x10) << 4) + ((most & 0x40) << 3)
    }

    fn draw_graphics(&self, memory: &HostMemory, picture: &mut Picture) {
        const WIDEST: usize = 2048;
        let screen = self.registers.screen.values;
        let lines = self.screen_lines();
        let (start, line) = self.screen_start();
        let split = self.split();
        let shift = self.registers.graphics.values[5] >> 5 & 3;
        // Each pixel is shown twice, side by side.
        let is_doubled = self.registers.sequencer.values[1] & 8 != 0 || shift >= 2;
        let characters = screen[1] as usize + 1;
        let width = (characters * if is_doubled && shift < 2 { 16 } else { 8 }).min(WIDEST);
        let repeats = (screen[9] as usize & 0x1F) + 1;
        let repeats = repeats * if screen[9] & 0x80 != 0 { 2 } else { 1 };
        let palette = self.pixels();
        let mask = self.registers.palette.mask;
        let colors: [[u8; 4]; 256] = std::array::from_fn(|val| {
            let number = if shift >= 2 { val as u8 } else { self.registers.color_number(val as u8) };
            palette[(number & mask) as usize]
        });
        let shown = self.registers.colors.values[0x12] & 0xF;
        picture.resize((width as u32, lines as u32));
        let count = if is_doubled { width / 2 } else { width };
        let mut raw = vec![0; if shift >= 2 { count + PLANES } else { count.div_ceil(8) * PLANES + PLANES }];
        let mut pixels = vec![0; width * 4];
        // CGA modes have an address bit that comes from the line within a character.
        let is_split_in_banks = screen[0x17] & 1 == 0;
        for y in 0..lines {
            let (from, y_there) = if y > split { (0, y - split - 1) } else { (start, y) };
            let (row, sub_line) = (y_there / repeats, y_there % repeats);
            let mut at = from + row * line;
            if is_split_in_banks {
                at = at & !(0x2000 * PLANES) | (sub_line & 1) * 0x2000 * PLANES;
            }
            if at + raw.len() > MEMORY_SIZE {
                break;
            }
            memory.read(at, &mut raw);
            for (x, target) in pixels.chunks_exact_mut(4).enumerate() {
                let x = if is_doubled { x / 2 } else { x };
                let val = match shift {
                    0 => planar_pixel(&raw, x) & shown,
                    1 => pair_pixel(&raw, x) & shown,
                    _ => raw[x],
                };
                target.copy_from_slice(&colors[val as usize]);
            }
            picture.show_line(y, &pixels);
        }
    }

    fn draw_text(
        &self,
        (cursor_is_on, text_is_on): (bool, bool),
        memory: &HostMemory,
        picture: &mut Picture,
    ) {
        const GLYPH_SIZE: usize = 32;
        const GLYPHS: usize = 256;
        const FONT_PLANE: usize = 2;
        let screen = self.registers.screen.values;
        let columns = screen[1] as usize + 1;
        let glyph_lines = (screen[9] as usize & 0x1F) + 1;
        let glyph_width = if self.registers.sequencer.values[1] & 1 != 0 { 8 } else { 9 };
        let rows = self.screen_lines() / glyph_lines;
        let (start, line) = self.screen_start();
        if columns > 200 || rows == 0 || rows > 100 {
            return; // The registers are being changed.
        }
        picture.resize(((columns * glyph_width) as u32, (rows * glyph_lines) as u32));

        let fonts = self.registers.sequencer.values[3];
        let place = |low: u8, high: u8| ((low & 3) << 1 | high & 1) as usize * 0x2000 * PLANES;
        let places = [place(fonts, fonts >> 4), place(fonts >> 2, fonts >> 5)];
        let fonts = places.map(|place| {
            let mut raw = vec![0; GLYPHS * GLYPH_SIZE * PLANES];
            memory.read(place, &mut raw);
            raw.into_iter().skip(FONT_PLANE).step_by(PLANES).collect::<Vec<u8>>()
        });
        let palette = self.pixels();
        let colors: [[u8; 4]; 16] = std::array::from_fn(|val| {
            palette[(self.registers.color_number(val as u8) & self.registers.palette.mask) as usize]
        });
        let mode = self.registers.colors.values[0x10];
        let (repeats_edge, can_blink) = (mode & 4 != 0, mode & 8 != 0);

        const CURSOR_OFF: u8 = 0x20;
        let cursor_at = u16::from_be_bytes([screen[0x0E], screen[0x0F]]) as usize * PLANES;
        let cursor_lines = (screen[0x0A] & 0x1F) as usize..=(screen[0x0B] & 0x1F) as usize;
        let has_cursor = cursor_is_on && screen[0x0A] & CURSOR_OFF == 0;

        let mut raw = vec![0; columns * PLANES];
        let mut pixels = vec![0; columns * glyph_width * 4];
        for row in 0..rows {
            let at = start + row * line;
            if at + raw.len() > MEMORY_SIZE {
                break;
            }
            memory.read(at, &mut raw);
            for glyph_line in 0..glyph_lines {
                for (column, cell) in raw.chunks_exact(PLANES).enumerate() {
                    let (letter, look) = (cell[0], cell[1]);
                    let font = &fonts[(look & 8 == 0) as usize];
                    let mut bits = font[letter as usize * GLYPH_SIZE + glyph_line];
                    let mut back = look >> 4;
                    if can_blink {
                        back &= 7;
                        if look & 0x80 != 0 && !text_is_on {
                            bits = 0;
                        }
                    }
                    let is_line = (0xC0..=0xDF).contains(&letter) && repeats_edge;
                    let mut last = is_line && bits & 1 != 0;
                    let is_cursor = at + column * PLANES == cursor_at
                        && has_cursor
                        && cursor_lines.contains(&glyph_line);
                    if is_cursor {
                        (bits, last) = (0xFF, true);
                    }
                    let (front, back) = (colors[look as usize & 0xF], colors[back as usize]);
                    let targets = &mut pixels[column * glyph_width * 4..][..glyph_width * 4];
                    for (x, target) in targets.chunks_exact_mut(4).enumerate() {
                        let is_front = if x < 8 { bits & 0x80 >> x != 0 } else { last };
                        target.copy_from_slice(if is_front { &front } else { &back });
                    }
                }
                picture.show_line(row * glyph_lines + glyph_line, &pixels);
            }
        }
    }

    pub fn read_window(&mut self, offset: u32, size: u8, memory: &HostMemory) -> u64 {
        let bytes = (0..size as u32).rev();
        bytes.fold(0, |val, i| val << 8 | self.read_byte(offset + i, memory) as u64)
    }

    pub fn write_window(&mut self, offset: u32, size: u8, val: u64, memory: &HostMemory) {
        for (i, &byte) in val.to_le_bytes()[..size as usize].iter().enumerate() {
            self.write_byte(offset + i as u32, byte, memory);
        }
    }

    /// `offset` counts as in `PciDevice::fixed_ports`.
    pub fn read_port(&mut self, offset: u32, size: u8) -> u32 {
        if offset == SIZE_INDEX {
            return self.sizes.index as u32;
        }
        if SIZE_VALUES.contains(&offset) {
            return self.sizes.read() as u32;
        }
        let first = FIRST_PORT + (offset - FIXED_PORTS) as u16;
        (0..size as u16).fold(0, |val, i| val | (self.read_register(first + i) as u32) << (i * 8))
    }

    pub fn write_port(&mut self, offset: u32, size: u8, val: u32, memory: &HostMemory) {
        if offset == SIZE_INDEX {
            self.sizes.index = val as u16 as usize;
        } else if SIZE_VALUES.contains(&offset) {
            self.is_changed = true;
            if self.sizes.write(val as u16) {
                let size = self.sizes.line() * self.sizes.values[HEIGHT] as usize;
                memory.write(0, &vec![0; size.min(MEMORY_SIZE)]);
            }
        } else {
            // A register's number and its value are often written together.
            let first = FIRST_PORT + (offset - FIXED_PORTS) as u16;
            for (i, &byte) in val.to_le_bytes()[..size as usize].iter().enumerate() {
                self.write_register(first + i as u16, byte);
            }
        }
    }
}

/// The value of a pixel that has one bit in each plane.
fn planar_pixel(raw: &[u8], x: usize) -> u8 {
    let bytes = &raw[x / 8 * PLANES..][..PLANES];
    let bit = 7 - x % 8;
    bytes.iter().rev().fold(0, |val, byte| val << 1 | byte >> bit & 1)
}

/// The value of a pixel that has two bits, as in the 4-color modes of the first color card.
fn pair_pixel(raw: &[u8], x: usize) -> u8 {
    // Eight pixels take a byte of the first plane and one of the second.
    let byte = raw[x / 8 * PLANES + x / 4 % 2];
    byte >> (6 - x % 4 * 2) & 3
}

/// A pixel from one with 15 or 16 bits.
fn short_pixel(val: u16, has_more_green: bool) -> [u8; 4] {
    let part = |shift: u32, bits: u32| {
        let val = (val >> shift) as u32 & ((1 << bits) - 1);
        (val << (8 - bits) | val >> (2 * bits - 8)) as u8
    };
    if has_more_green {
        [part(0, 5), part(5, 6), part(11, 5), 0]
    } else {
        [part(0, 5), part(5, 5), part(10, 5), 0]
    }
}

impl PciDevice for Vga {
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

    fn memory_size(&self) -> u32 {
        MEMORY_SIZE as u32
    }

    fn set_memory(&mut self, address: u32) {
        self.memory.set_address(&mut self.config, address);
    }

    fn config_changed(&mut self) {
        self.memory.follow(&self.config);
    }

    fn read(&mut self, _offset: u32, _size: u8) -> u64 {
        u64::MAX
    }

    fn write(&mut self, _offset: u32, _size: u8, _val: u64, _mem: &GuestMemory) {}

    fn fixed_ports(&self) -> &'static [Range<u16>] {
        &PORTS
    }

    fn fixed_memory(&self) -> Range<u64> {
        OLD_SCREEN
    }

    fn read_fixed_memory(&mut self, offset: u32, size: u8) -> u64 {
        self.card.read_window(offset, size, &self.memory.memory)
    }

    fn write_fixed_memory(&mut self, offset: u32, size: u8, val: u64) {
        self.card.write_window(offset, size, val, &self.memory.memory);
    }

    fn read_port(&mut self, offset: u32, size: u8) -> u32 {
        self.card.read_port(offset, size)
    }

    fn write_port(&mut self, offset: u32, size: u8, val: u32, _mem: &GuestMemory) {
        self.card.write_port(offset, size, val, &self.memory.memory);
    }

    fn poll(&mut self, _mem: &GuestMemory) {
        self.card.draw(&self.memory.memory, &mut self.picture);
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

    type Seen = Arc<Mutex<(u32, u32, Vec<u8>)>>;

    struct Screen(Seen);

    impl Display for Screen {
        fn size(&self) -> (u32, u32) {
            (1024, 768)
        }
        fn present(&mut self, width: u32, height: u32, pixels: &[u8]) {
            *self.0.lock().unwrap() = (width, height, pixels.to_vec());
        }
        fn present_rows(&mut self, width: u32, height: u32, pixels: &[u8], _: Range<usize>) {
            self.present(width, height, pixels);
        }
    }

    struct Card {
        vga: Vga,
        seen: Seen,
        mem: GuestMemory,
    }

    impl Card {
        fn new() -> Self {
            let seen = Seen::default();
            let screen = Box::new(Screen(Arc::clone(&seen)));
            let waker = Waker::new(&Arc::default(), 0);
            let vga = Vga::new(screen, Mapper::for_tests(), waker).unwrap();
            let mut card = Self { vga, seen, mem: GuestMemory::for_tests(0x1000) };
            for i in 0..16 {
                card.out(0x3C0, 1, i);
                card.out(0x3C0, 1, i);
                card.out(0x3C8, 1, i);
                (0..3).for_each(|_| card.out(0x3C9, 1, i * 4));
            }
            card.out(0x3C0, 1, 0x20);
            card
        }

        fn out(&mut self, port: u16, size: u8, val: u32) {
            self.vga.write_port(FIXED_PORTS + (port - 0x3B0) as u32, size, val, &self.mem);
        }

        fn set(&mut self, port: u16, values: &[(u32, u32)]) {
            values.iter().for_each(|&(index, val)| self.out(port, 2, index | val << 8));
        }

        fn size(&mut self, values: &[(usize, u32)]) {
            for &(register, val) in values {
                self.vga.write_port(SIZE_INDEX, 2, register as u32, &self.mem);
                self.vga.write_port(SIZE_VALUES[0], 2, val, &self.mem);
            }
        }

        fn look(&mut self) -> (u32, u32, Vec<u8>) {
            self.vga.poll(&self.mem);
            self.seen.lock().unwrap().clone()
        }
    }

    #[test]
    fn text_has_letters_and_colors() {
        let mut card = Card::new();
        // The font goes to the third plane, and text to the first two.
        card.set(0x3C4, &[(1, 1), (2, 4), (4, 6)]);
        card.set(0x3CE, &[(4, 2), (5, 0), (6, 4), (8, 0xFF)]);
        card.vga.write_fixed_memory(65 * 32 + 1, 1, 0b1000_0001);
        assert_eq!(card.vga.read_fixed_memory(65 * 32 + 1, 1), 0x81);
        card.set(0x3C4, &[(2, 3), (4, 2)]);
        card.set(0x3CE, &[(4, 0), (5, 0x10), (6, 0xE)]);
        card.set(0x3D4, &[(1, 79), (9, 15), (0x12, 0x8F), (7, 2), (0x13, 40), (0xA, 0x20)]);
        card.vga.write_fixed_memory(0x1_8000 + 160 + 2, 2, 0x2F41);
        assert_eq!(card.vga.read_fixed_memory(0x1_8000 + 162, 2), 0x2F41);
        let (width, height, pixels) = card.look();
        assert_eq!((width, height), (640, 400));
        let pixel = |x: usize, y: usize| pixels[(y * 640 + x) * 4];
        let line: Vec<_> = (7..17).map(|x| pixel(x, 17)).collect();
        let (white, green) = (60 << 2 | 60 >> 4, 8 << 2);
        assert_eq!(line, [0, white, green, green, green, green, green, green, white, 0]);
        assert_eq!(pixel(8, 16), green);
    }

    #[test]
    fn sixteen_colors_are_written_in_all_ways() {
        let mut card = Card::new();
        card.set(0x3C4, &[(1, 1), (2, 0xF), (4, 6)]);
        card.set(0x3CE, &[(5, 2), (6, 5), (8, 0x80)]);
        card.set(0x3D4, &[(1, 79), (9, 0), (0x12, 0xDF), (7, 2), (0x13, 40), (0x17, 0xE3), (0x18, 0xFF)]);
        card.set(0x3D4, &[(7, 0x12), (9, 0x40)]);
        card.vga.read_port(FIXED_PORTS + 0x3DA - 0x3B0, 1); // A number comes next.
        card.out(0x3C0, 1, 0x12);
        card.out(0x3C0, 1, 0x0F);
        card.out(0x3C0, 1, 0x20);
        card.vga.write_fixed_memory(80, 1, 9); // One pixel with color 9
        card.vga.read_fixed_memory(80, 1);
        card.set(0x3CE, &[(5, 0), (8, 0x01), (3, 0x18)]);
        card.vga.write_fixed_memory(80, 1, 0xFF); // One more, with "exclusive or"
        card.set(0x3CE, &[(5, 1)]);
        card.vga.read_fixed_memory(80, 1);
        card.vga.write_fixed_memory(81, 1, 0); // A copy
        card.set(0x3CE, &[(5, 8), (2, 9), (7, 0xF)]);
        assert_eq!(card.vga.read_fixed_memory(81, 1), 0x80);
        let (width, height, pixels) = card.look();
        assert_eq!((width, height), (640, 480));
        let line: Vec<_> = (0..16).map(|x| pixels[(640 + x) * 4] >> 4).collect();
        assert_eq!(line, [9, 0, 0, 0, 0, 0, 0, 15, 9, 0, 0, 0, 0, 0, 0, 15]);
    }

    #[test]
    fn larger_pictures_have_many_formats() {
        let mut card = Card::new();
        card.size(&[(ENABLE, 2), (WIDTH, 0)]);
        card.vga.write_port(SIZE_INDEX, 2, WIDTH as u32, &card.mem);
        assert_eq!(card.vga.read_port(SIZE_VALUES[0], 2), 2560);
        for (depth, raw, expected) in [
            (8, vec![0, 5], [5 << 2 | 5 >> 2; 3]),
            (16, vec![0, 0, 0x1F, 0xF8], [255, 0, 255]),
            (15, vec![0, 0, 0xE0, 0x03], [0, 255, 0]),
            (24, vec![0, 0, 0, 1, 2, 3], [1, 2, 3]),
            (32, vec![0, 0, 0, 0, 1, 2, 3, 0], [1, 2, 3]),
        ] {
            card.vga.memory.memory.write(0, &[7; 64]);
            card.size(&[(ENABLE, 0), (WIDTH, 64), (HEIGHT, 48), (DEPTH, depth), (ENABLE, 0x41)]);
            card.vga.memory.memory.write(0, &raw);
            let (width, height, pixels) = card.look();
            assert_eq!((width, height), (64, 48));
            let expected = if depth == 8 { [20 << 2 | 20 >> 4; 3] } else { expected };
            assert_eq!((&pixels[0..3], &pixels[4..7], pixels[8]), (&[0; 3][..], &expected[..], 0));
        }
        // Without being cleared, and with the window on a later part
        card.size(&[(ENABLE, 0), (ENABLE, 0xC1), (BANK, 2)]);
        card.set(0x3C4, &[(2, 0xF), (4, 0xE)]);
        card.set(0x3CE, &[(6, 5)]);
        card.vga.write_fixed_memory(3, 1, 9);
        let mut bytes = [0; 7];
        card.vga.memory.memory.read(0, &mut bytes);
        assert_eq!(bytes[4..], [1, 2, 3]);
        card.vga.memory.memory.read(0x2_0003, &mut bytes[..1]);
        assert_eq!(bytes[0], 9);
    }
}
