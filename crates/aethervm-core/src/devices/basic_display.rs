//! A simple graphics card: memory with the picture, and a few registers for its size. It is the one
//! of Bochs and QEMU. The firmware has a driver for it, and Windows goes on with the picture memory
//! that the firmware has set up.

use super::edid;
use super::pci::{ConfigSpace, Msi, PciDevice};
use super::virtio_gpu::Display;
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

pub struct BasicDisplay {
    config: ConfigSpace,
    display: Box<dyn Display>,
    mapper: Mapper,
    picture: HostMemory,
    /// Where the guest sees the picture memory
    mapped_at: Option<u32>,
    registers: [u16; 11],
    /// The size and pixels shown last
    shown: ((u32, u32), Vec<u8>),
    is_gone: Arc<AtomicBool>,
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
        config.set(PICTURE_BAR, &[0x08]); // Reading it changes nothing
        config.set_writable(PICTURE_BAR, &(!(PICTURE_SIZE - 1)).to_le_bytes());
        config.set_writable(REGISTER_BAR, &(!(REGISTER_SIZE - 1)).to_le_bytes());
        config.set_writable(0x3C, &[0xFF]);
        let mut registers = [0; 11];
        registers[ID] = VERSION;
        registers[MEMORY_SIZE] = (PICTURE_SIZE >> 16) as u16;
        let is_gone = Arc::new(AtomicBool::new(false));
        let stops = Arc::clone(&is_gone);
        thread::spawn(move || {
            while !stops.load(Ordering::Relaxed) {
                thread::sleep(PAUSE);
                waker.wake();
            }
        });
        Ok(Self {
            config,
            display,
            mapper,
            picture: HostMemory::new(PICTURE_SIZE as usize)?,
            mapped_at: None,
            registers,
            shown: Default::default(),
            is_gone,
        })
    }

    fn read_byte(&self, offset: u32) -> u8 {
        const EDID_END: u32 = 128;
        if offset < EDID_END {
            let (width, height) = self.display.size();
            return edid::describe(width, height).map_or(0, |edid| edid[offset as usize]);
        }
        if !REGISTERS.contains(&offset) {
            return 0;
        }
        let at = offset - REGISTERS.start;
        self.registers[at as usize / 2].to_le_bytes()[at as usize % 2]
    }

    /// The size of the picture, how many bytes a line takes, and where the first one starts.
    fn layout(&self) -> Option<((u32, u32), usize, usize)> {
        let get = |register: usize| self.registers[register] as usize;
        let (width, height) = (get(WIDTH), get(HEIGHT));
        let is_on = self.registers[ENABLE] & ENABLED != 0 && get(DEPTH) == 32;
        let line = get(LINE_WIDTH).max(width) * 4;
        let start = get(TOP) * line + get(LEFT) * 4;
        let fits = start + line * height <= PICTURE_SIZE as usize;
        (is_on && fits && width > 0 && height > 0)
            .then_some(((width as u32, height as u32), line, start))
    }

    /// Shows what has changed.
    fn refresh(&mut self) {
        let Some((size, line, start)) = self.layout() else { return };
        let row = size.0 as usize * 4;
        let (shown_size, pixels) = &mut self.shown;
        let is_new = *shown_size != size;
        if is_new {
            *shown_size = size;
            pixels.clear();
            pixels.resize(row * size.1 as usize, 0);
        }
        let mut now = vec![0; row];
        let mut changed: Option<Range<usize>> = None;
        for (y, before) in pixels.chunks_exact_mut(row).enumerate() {
            self.picture.read(start + y * line, &mut now);
            if *before != now[..] {
                before.copy_from_slice(&now);
                changed = Some(changed.map_or(y, |rows| rows.start)..y + 1);
            }
        }
        if is_new {
            self.display.present(size.0, size.1, pixels);
        } else if let Some(rows) = changed {
            self.display.present_rows(size.0, size.1, pixels, rows);
        }
    }

    fn unmap(&mut self) {
        if let Some(address) = self.mapped_at.take() {
            self.mapper.unmap(address as u64, PICTURE_SIZE as u64);
        }
    }
}

impl Drop for BasicDisplay {
    fn drop(&mut self) {
        self.is_gone.store(true, Ordering::Relaxed);
        self.unmap();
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
        self.config.set(PICTURE_BAR, &(address | 0x08).to_le_bytes());
    }

    fn config_changed(&mut self) {
        let address = self.config.read_u32(PICTURE_BAR) & !0xF;
        // While the guest finds out the size, the address makes no sense.
        const PLACES: Range<u32> = 0x1000_0000..0xF000_0000;
        let is_on = self.config.read_u16(COMMAND) & COMMAND_MEMORY != 0;
        let wanted = (is_on && PLACES.contains(&address)).then_some(address);
        if wanted == self.mapped_at {
            return;
        }
        self.unmap();
        if let Some(address) = wanted {
            match self.mapper.map(address as u64, &self.picture) {
                Ok(()) => self.mapped_at = Some(address),
                Err(e) => eprintln!("[AetherVM] The picture cannot be at {address:#x}: {e}"),
            }
        }
    }

    fn read(&mut self, offset: u32, size: u8) -> u64 {
        let bytes = (0..size as u32).rev();
        bytes.fold(0, |val, i| val << 8 | self.read_byte(offset + i) as u64)
    }

    fn write(&mut self, offset: u32, size: u8, val: u64, _mem: &GuestMemory) {
        if size != 2 || offset % 2 != 0 || !REGISTERS.contains(&offset) {
            return; // The registers of old VGA cards, for example
        }
        let register = (offset - REGISTERS.start) as usize / 2;
        if register != ID && register != MEMORY_SIZE {
            self.registers[register] = val as u16;
        }
    }

    fn poll(&mut self, _mem: &GuestMemory) {
        self.refresh();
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
        card.picture.write(700 * 4 * 5 + 639 * 4, &[1]);
        card.picture.write(700 * 4 * 6 + 640 * 4, &[1]); // Beyond the line's end
        card.poll(&mem);
        assert_eq!(*seen.lock().unwrap(), [(640, 480, 0..480), (640, 480, 5..6)]);
    }
}
