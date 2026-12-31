//! A simple graphics card: memory with the picture, and a few registers for its size. It is the one
//! of Bochs and QEMU. The firmware has a driver for it, and Windows goes on with the picture memory
//! that the firmware has set up.

use super::edid;
use super::pci::{ConfigSpace, Msi, PciDevice};
use super::virtio_gpu::{CardScreen, Display};
use crate::memory::{GuestMemory, HostMemory, Mapper};
use crate::wake::Waker;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

const PICTURE_BAR: usize = 0x10;
const REGISTER_BAR: usize = 0x18;
const REGISTER_SIZE: u32 = 0x1000;
const PICTURE_SIZE: u32 = 16 << 20;
const COMMAND: usize = 0x04;
const COMMAND_MEMORY: u16 = 1 << 1;
/// How long to wait between looks at the picture
const PAUSE: Duration = Duration::from_millis(16);

/// Where the numbered registers are
const REGISTERS: Range<u32> = 0x500..0x516;
const ID: usize = 0;
const WIDTH: usize = 1;
const HEIGHT: usize = 2;
const DEPTH: usize = 3;
const ENABLE: usize = 4;
const LINE_WIDTH: usize = 6;
const LEFT: usize = 8;
const TOP: usize = 9;
const MEMORY_SIZE: usize = 10;
const ENABLED: u16 = 1;
const VERSION: u16 = 0xB0C5;

/// Where a picture is in memory: its size, how many bytes a line takes, and where the first starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Layout {
    pub size: (u32, u32),
    pub line: usize,
    pub start: usize,
}

/// The numbered registers with which the firmware chooses the size of the picture.
pub(super) struct SizeRegisters {
    values: [u16; 11],
    memory_size: usize,
}

impl SizeRegisters {
    pub fn new(memory_size: usize) -> Self {
        let mut values = [0; 11];
        values[ID] = VERSION;
        values[MEMORY_SIZE] = (memory_size >> 16) as u16;
        Self { values, memory_size }
    }

    pub fn read(&self, register: usize) -> u16 {
        self.values.get(register).copied().unwrap_or(0)
    }

    pub fn write(&mut self, register: usize, val: u16) {
        if register < MEMORY_SIZE && register != ID {
            self.values[register] = val;
        }
    }

    /// Where the picture is, if it is switched on.
    pub fn layout(&self) -> Option<Layout> {
        let get = |register: usize| self.values[register] as usize;
        let (width, height) = (get(WIDTH), get(HEIGHT));
        let is_on = self.values[ENABLE] & ENABLED != 0 && get(DEPTH) == 32;
        let line = get(LINE_WIDTH).max(width) * 4;
        let start = get(TOP) * line + get(LEFT) * 4;
        let fits = start + line * height <= self.memory_size;
        (is_on && fits && width > 0 && height > 0)
            .then_some(Layout { size: (width as u32, height as u32), line, start })
    }
}

/// The picture shown last, with 4 bytes for each pixel.
pub(super) struct Picture {
    display: Box<dyn Display>,
    size: (u32, u32),
    pixels: Vec<u8>,
    changed: Range<usize>,
    /// Whether the graphics card has something newer than `pixels`
    is_on_card: bool,
    /// The size of what the display was told to show from there
    told: Option<(u32, u32)>,
}

impl Picture {
    pub fn new(display: Box<dyn Display>) -> Self {
        Self {
            display,
            size: (0, 0),
            pixels: Vec::new(),
            changed: 0..0,
            is_on_card: false,
            told: None,
        }
    }

    /// Whether the display can show pictures from the graphics card.
    pub fn offer(&mut self, screen: CardScreen) -> bool {
        self.display.use_card_screen(screen)
    }

    /// Says that the graphics card has all of the picture. That ends when anything is changed here.
    pub fn use_card(&mut self) {
        (self.is_on_card, self.changed) = (true, 0..0);
    }

    pub fn is_on_card(&self) -> bool {
        self.is_on_card && self.changed.is_empty()
    }

    /// The size that the user wants.
    pub fn wanted_size(&self) -> (u32, u32) {
        self.display.size()
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Makes it black if the size is new.
    pub fn resize(&mut self, size: (u32, u32)) {
        if self.size != size {
            self.size = size;
            self.pixels.clear();
            self.pixels.resize(size.0 as usize * size.1 as usize * 4, 0);
            self.changed = 0..size.1 as usize;
        }
    }

    /// The bytes of `width` pixels from `x` on in line `y`, which must be inside.
    pub fn line(&self, x: usize, y: usize, width: usize) -> &[u8] {
        let start = (y * self.size.0 as usize + x) * 4;
        &self.pixels[start..start + width * 4]
    }

    /// The same, to be changed.
    pub fn line_mut(&mut self, x: usize, y: usize, width: usize) -> &mut [u8] {
        let start = (y * self.size.0 as usize + x) * 4;
        self.mark(y);
        &mut self.pixels[start..start + width * 4]
    }

    /// Takes over a whole line if it is different.
    pub fn show_line(&mut self, y: usize, pixels: &[u8]) {
        let width = pixels.len() / 4;
        if self.line(0, y, width) != pixels {
            self.line_mut(0, y, width).copy_from_slice(pixels);
        }
    }

    /// Whether the screen still shows what came from the graphics card.
    pub fn has_card_picture(&self) -> bool {
        self.is_on_card
    }

    pub fn change_all(&mut self) {
        self.changed = 0..self.size.1 as usize;
    }

    fn mark(&mut self, y: usize) {
        let old = self.changed.clone();
        self.changed =
            if old.is_empty() { y..y + 1 } else { old.start.min(y)..old.end.max(y + 1) };
    }

    /// Takes over whatever is different in `memory`.
    pub fn follow(&mut self, memory: &HostMemory, layout: Layout) {
        self.resize(layout.size);
        if self.is_on_card {
            self.change_all();
        }
        let mut now = vec![0; layout.size.0 as usize * 4];
        for y in 0..layout.size.1 as usize {
            memory.read(layout.start + y * layout.line, &mut now);
            self.show_line(y, &now);
        }
    }

    /// Shows what has changed.
    pub fn show(&mut self) {
        let mut changed = std::mem::take(&mut self.changed);
        let (width, height) = self.size;
        if self.is_on_card {
            if changed.is_empty() {
                if self.told != Some(self.size) {
                    self.told = Some(self.size);
                    self.display.show_card_screen(self.told);
                }
                return;
            }
            (self.is_on_card, changed) = (false, 0..height as usize);
        }
        if changed == (0..height as usize) && height > 0 {
            self.display.present(width, height, &self.pixels);
        } else if !changed.is_empty() {
            self.display.present_rows(width, height, &self.pixels, changed);
        }
        if self.told.take().is_some() {
            self.display.show_card_screen(None);
        }
    }
}

/// Memory of a device that the guest reaches directly, at the address in one of its BARs.
pub(super) struct MappedBar {
    bar: usize,
    pub memory: HostMemory,
    size: u32,
    mapper: Mapper,
    mapped_at: Option<u32>,
}

impl MappedBar {
    /// `flags` are the lowest bits of the BAR, which tell what kind of memory it is.
    pub fn new(
        config: &mut ConfigSpace,
        bar: usize,
        size: u32,
        flags: u8,
        mapper: Mapper,
    ) -> windows::core::Result<Self> {
        config.set(bar, &[flags]);
        config.set_writable(bar, &(!(size - 1)).to_le_bytes());
        Ok(Self { bar, memory: HostMemory::new(size as usize)?, size, mapper, mapped_at: None })
    }

    pub fn set_address(&self, config: &mut ConfigSpace, address: u32) {
        let flags = config.read_u32(self.bar) & 0xF;
        config.set(self.bar, &(address | flags).to_le_bytes());
    }

    pub fn address(&self, config: &ConfigSpace) -> u32 {
        config.read_u32(self.bar) & !0xF
    }

    /// Moves the memory to where the guest wants it now.
    pub fn follow(&mut self, config: &ConfigSpace) {
        let address = self.address(config);
        // While the guest finds out the size, the address makes no sense.
        const PLACES: Range<u32> = 0x1000_0000..0xFEC0_0000;
        let is_on = config.read_u16(COMMAND) & COMMAND_MEMORY != 0;
        let fits = address <= PLACES.end - self.size && address >= PLACES.start;
        let wanted = (is_on && fits).then_some(address);
        if wanted == self.mapped_at {
            return;
        }
        self.unmap();
        if let Some(address) = wanted {
            match self.mapper.map(address as u64, &self.memory) {
                Ok(()) => self.mapped_at = Some(address),
                Err(e) => eprintln!("[AetherVM] The picture cannot be at {address:#x}: {e}"),
            }
        }
    }

    fn unmap(&mut self) {
        if let Some(address) = self.mapped_at.take() {
            self.mapper.unmap(address as u64, self.size as u64);
        }
    }
}

impl Drop for MappedBar {
    fn drop(&mut self) {
        self.unmap();
    }
}

/// Has a device look at its picture regularly, until this is dropped.
pub(super) struct Clock(Arc<AtomicBool>);

impl Clock {
    pub fn start(waker: Waker) -> Self {
        let is_gone = Arc::new(AtomicBool::new(false));
        let stops = Arc::clone(&is_gone);
        thread::spawn(move || {
            while !stops.load(Ordering::Relaxed) {
                thread::sleep(PAUSE);
                waker.wake();
            }
        });
        Self(is_gone)
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub struct BasicDisplay {
    config: ConfigSpace,
    picture: Picture,
    memory: MappedBar,
    registers: SizeRegisters,
    _clock: Clock,
}

impl BasicDisplay {
    /// `waker` has the device look at the picture.
    pub fn new(
        display: Box<dyn Display>,
        mapper: Mapper,
        waker: Waker,
    ) -> windows::core::Result<Self> {
        // Not the kind that also has all the registers of an old VGA card
        let mut config = ConfigSpace::new(0x1234, 0x1111, 0x03_8000);
        config.set_writable(COMMAND, &0x0006u16.to_le_bytes()); // Memory, bus master
        config.set(0x2C, &0x1100_1AF4u32.to_le_bytes());
        const HARMLESS_TO_READ: u8 = 0x08;
        let memory =
            MappedBar::new(&mut config, PICTURE_BAR, PICTURE_SIZE, HARMLESS_TO_READ, mapper)?;
        config.set_writable(REGISTER_BAR, &(!(REGISTER_SIZE - 1)).to_le_bytes());
        config.set_writable(0x3C, &[0xFF]);
        Ok(Self {
            config,
            picture: Picture::new(display),
            memory,
            registers: SizeRegisters::new(PICTURE_SIZE as usize),
            _clock: Clock::start(waker),
        })
    }

    fn read_byte(&self, offset: u32) -> u8 {
        const EDID_END: u32 = 128;
        if offset < EDID_END {
            let (width, height) = self.picture.wanted_size();
            return edid::describe(width, height).map_or(0, |edid| edid[offset as usize]);
        }
        if !REGISTERS.contains(&offset) {
            return 0;
        }
        let at = offset - REGISTERS.start;
        self.registers.read(at as usize / 2).to_le_bytes()[at as usize % 2]
    }
}

impl PciDevice for BasicDisplay {
    fn config(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn window_size(&self) -> u32 {
        REGISTER_SIZE
    }

    fn set_window(&mut self, address: u32) {
        self.config.set(REGISTER_BAR, &address.to_le_bytes());
    }

    fn window(&self) -> Option<u32> {
        let is_on = self.config.read_u16(COMMAND) & COMMAND_MEMORY != 0;
        is_on.then(|| self.config.read_u32(REGISTER_BAR))
    }

    fn memory_size(&self) -> u32 {
        PICTURE_SIZE
    }

    fn set_memory(&mut self, address: u32) {
        self.memory.set_address(&mut self.config, address);
    }

    fn config_changed(&mut self) {
        self.memory.follow(&self.config);
    }

    fn read(&mut self, offset: u32, size: u8) -> u64 {
        let bytes = (0..size as u32).rev();
        bytes.fold(0, |val, i| val << 8 | self.read_byte(offset + i) as u64)
    }

    fn write(&mut self, offset: u32, size: u8, val: u64, _mem: &GuestMemory) {
        if size != 2 || offset % 2 != 0 || !REGISTERS.contains(&offset) {
            return; // The registers of old VGA cards, for example
        }
        self.registers.write((offset - REGISTERS.start) as usize / 2, val as u16);
    }

    fn poll(&mut self, _mem: &GuestMemory) {
        if let Some(layout) = self.registers.layout() {
            self.picture.follow(&self.memory.memory, layout);
            self.picture.show();
        }
    }

    fn take_msi(&mut self) -> Option<Msi> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type Seen = Arc<Mutex<Vec<(u32, u32, Range<usize>)>>>;

    struct Screen(Seen);

    impl Display for Screen {
        fn size(&self) -> (u32, u32) {
            (1024, 768)
        }
        fn present(&mut self, width: u32, height: u32, _: &[u8]) {
            self.0.lock().unwrap().push((width, height, 0..height as usize));
        }
        fn present_rows(&mut self, width: u32, height: u32, _: &[u8], changed: Range<usize>) {
            self.0.lock().unwrap().push((width, height, changed));
        }
    }

    #[test]
    fn changes_between_the_card_and_memory() {
        struct Told(Arc<Mutex<Vec<String>>>);
        impl Display for Told {
            fn size(&self) -> (u32, u32) {
                (4, 2)
            }
            fn present(&mut self, _: u32, _: u32, pixels: &[u8]) {
                self.0.lock().unwrap().push(format!("all {}", pixels[0]));
            }
            fn show_card_screen(&mut self, size: Option<(u32, u32)>) {
                self.0.lock().unwrap().push(format!("{size:?}"));
            }
        }
        let told = Arc::default();
        let mut picture = Picture::new(Box::new(Told(Arc::clone(&told))));
        let take = || std::mem::take(&mut *told.lock().unwrap());
        picture.resize((4, 2));
        picture.use_card();
        picture.show();
        picture.use_card();
        picture.show();
        assert_eq!(take(), ["Some((4, 2))"]);
        // Memory looks as it did before the card took over, but the window does not.
        let memory = HostMemory::new(4096).unwrap();
        picture.follow(&memory, Layout { size: (4, 2), line: 16, start: 0 });
        picture.show();
        assert_eq!((take(), picture.is_on_card()), (vec!["all 0".into(), "None".into()], false));
    }

    #[test]
    fn shows_what_has_changed() {
        let seen = Seen::default();
        let waker = Waker::new(&Arc::default(), 0);
        let screen = Box::new(Screen(Arc::clone(&seen)));
        let mut card = BasicDisplay::new(screen, Mapper::for_tests(), waker).unwrap();
        let mem = GuestMemory::for_tests(0x1000);
        card.poll(&mem);
        assert!(seen.lock().unwrap().is_empty()); // Not switched on yet
        assert_eq!(card.read(0x500, 2), VERSION as u64);
        assert_eq!(card.read(0, 8), 0x00FF_FFFF_FFFF_FF00);
        for (register, val) in [(WIDTH, 640), (HEIGHT, 480), (DEPTH, 32), (LINE_WIDTH, 700), (ENABLE, 0x41)] {
            card.write(0x500 + register as u32 * 2, 2, val, &mem);
        }
        card.poll(&mem);
        card.poll(&mem);
        card.memory.memory.write(700 * 4 * 5 + 639 * 4, &[1]);
        card.memory.memory.write(700 * 4 * 6 + 640 * 4, &[1]); // Beyond the line's end
        card.poll(&mem);
        assert_eq!(*seen.lock().unwrap(), [(640, 480, 0..480), (640, 480, 5..6)]);
    }
}
