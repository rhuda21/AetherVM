//! The Virtio graphics card for machines with a BIOS. It is also an old VGA card, whose picture is
//! shown until a driver for the Virtio part takes over.

use super::basic_display::{Clock, MappedBar, Picture};
use super::gfxstream::GpuScreen;
use super::pci::{ConfigSpace, Msi, PciDevice};
use super::vga::{self, OldCard};
use super::virtio_gpu::Display;
use super::virtio_pci::VirtioPci;
use crate::memory::{GuestMemory, Mapper, OLD_SCREEN};
use crate::wake::Waker;
use std::ops::Range;
use std::sync::{Arc, Mutex};

const PICTURE_BAR: usize = 0x10;
/// The third and fourth are for memory shared with the host.
pub const WINDOW_BAR: u8 = 1;
const COMMAND: usize = 0x04;

/// A display that both parts of the card can use.
#[derive(Clone)]
pub struct SharedDisplay(Arc<Mutex<Box<dyn Display>>>);

impl SharedDisplay {
    pub fn new(display: Box<dyn Display>) -> Self {
        Self(Arc::new(Mutex::new(display)))
    }
}

impl Display for SharedDisplay {
    fn size(&self) -> (u32, u32) {
        self.0.lock().unwrap().size()
    }

    fn is_plugged(&self) -> bool {
        self.0.lock().unwrap().is_plugged()
    }

    fn on_resize(&mut self, announce: Box<dyn Fn() + Send + Sync>) {
        self.0.lock().unwrap().on_resize(announce);
    }

    fn present(&mut self, width: u32, height: u32, pixels: &[u8]) {
        self.0.lock().unwrap().present(width, height, pixels);
    }

    fn present_rows(&mut self, width: u32, height: u32, pixels: &[u8], changed: Range<usize>) {
        self.0.lock().unwrap().present_rows(width, height, pixels, changed);
    }

    fn use_gpu_screen(&mut self, screen: GpuScreen) -> bool {
        self.0.lock().unwrap().use_gpu_screen(screen)
    }

    fn crop_gpu_screen(&mut self, picture: (u32, u32), visible: (u32, u32)) {
        self.0.lock().unwrap().crop_gpu_screen(picture, visible);
    }

    fn cover_gpu_screen(&mut self, is_covered: bool) {
        self.0.lock().unwrap().cover_gpu_screen(is_covered);
    }

    fn is_described(&self) -> bool {
        self.0.lock().unwrap().is_described()
    }
}

pub struct VirtioVga {
    virtio: VirtioPci,
    memory: MappedBar,
    old: OldCard,
    picture: Picture,
    display: SharedDisplay,
    waker: Waker,
    /// Runs while the old part is in use
    clock: Option<Clock>,
}

impl VirtioVga {
    /// The name under which the BIOS looks for this card's program
    pub const ROM_FILE: &'static str = "pci1af4,1050.rom";

    /// `virtio` must have its window at `WINDOW_BAR`, and show its pictures on `display` too.
    /// `waker` has the device look at the picture.
    pub fn new(
        mut virtio: VirtioPci,
        mut display: SharedDisplay,
        mapper: Mapper,
        waker: Waker,
    ) -> windows::core::Result<Self> {
        const HARMLESS_TO_READ: u8 = 0x08;
        let config = virtio.config();
        config.set(0x09, &[0, 0, 3]); // A VGA card
        config.set_writable(COMMAND, &0x0407u16.to_le_bytes()); // Ports too
        let size = vga::MEMORY_SIZE as u32;
        let memory = MappedBar::new(config, PICTURE_BAR, size, HARMLESS_TO_READ, mapper)?;
        display.cover_gpu_screen(true);
        Ok(Self {
            virtio,
            memory,
            old: OldCard::new(),
            picture: Picture::new(Box::new(display.clone())),
            display,
            clock: Some(Clock::start(waker.clone())),
            waker,
        })
    }

    /// Changes which part is shown if the driver has come or gone.
    fn choose_part(&mut self) {
        let has_driver = self.virtio.has_driver();
        if has_driver != self.clock.is_none() {
            self.clock = (!has_driver).then(|| Clock::start(self.waker.clone()));
            self.display.cover_gpu_screen(!has_driver);
            self.old.redraw();
            self.picture.change_all();
        }
    }
}

impl PciDevice for VirtioVga {
    fn config(&mut self) -> &mut ConfigSpace {
        self.virtio.config()
    }

    fn window_size(&self) -> u32 {
        self.virtio.window_size()
    }

    fn set_window(&mut self, address: u32) {
        self.virtio.set_window(address);
    }

    fn window(&self) -> Option<u32> {
        self.virtio.window()
    }

    fn memory_size(&self) -> u32 {
        vga::MEMORY_SIZE as u32
    }

    fn set_memory(&mut self, address: u32) {
        self.memory.set_address(self.virtio.config(), address);
    }

    fn config_changed(&mut self) {
        self.memory.follow(self.virtio.config());
    }

    fn read(&mut self, offset: u32, size: u8) -> u64 {
        self.virtio.read(offset, size)
    }

    fn write(&mut self, offset: u32, size: u8, val: u64, mem: &GuestMemory) {
        self.virtio.write(offset, size, val, mem);
        self.choose_part();
    }

    fn fixed_ports(&self) -> &'static [Range<u16>] {
        &vga::PORTS
    }

    fn fixed_memory(&self) -> Range<u64> {
        OLD_SCREEN
    }

    fn read_fixed_memory(&mut self, offset: u32, size: u8) -> u64 {
        self.old.read_window(offset, size, &self.memory.memory)
    }

    fn write_fixed_memory(&mut self, offset: u32, size: u8, val: u64) {
        self.old.write_window(offset, size, val, &self.memory.memory);
    }

    fn read_port(&mut self, offset: u32, size: u8) -> u32 {
        self.old.read_port(offset, size)
    }

    fn write_port(&mut self, offset: u32, size: u8, val: u32, _mem: &GuestMemory) {
        self.old.write_port(offset, size, val, &self.memory.memory);
    }

    fn poll(&mut self, mem: &GuestMemory) {
        self.virtio.poll(mem);
        if self.clock.is_some() {
            self.old.draw(&self.memory.memory, &mut self.picture);
            self.picture.show();
        }
    }

    fn take_msi(&mut self) -> Option<Msi> {
        self.virtio.take_msi()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::pci::FIXED_PORTS;
    use crate::devices::virtio_gpu::VirtioGpu;

    #[derive(Default)]
    struct Seen {
        sizes: Vec<(u32, u32)>,
        covered: Vec<bool>,
    }

    struct Screen(Arc<Mutex<Seen>>);

    impl Display for Screen {
        fn size(&self) -> (u32, u32) {
            (1024, 768)
        }
        fn present(&mut self, width: u32, height: u32, _: &[u8]) {
            self.0.lock().unwrap().sizes.push((width, height));
        }
        fn cover_gpu_screen(&mut self, is_covered: bool) {
            self.0.lock().unwrap().covered.push(is_covered);
        }
    }

    #[test]
    fn shows_the_old_picture_while_there_is_no_driver() {
        let seen = Arc::<Mutex<Seen>>::default();
        let mem = GuestMemory::for_tests(0x1000);
        let display = SharedDisplay::new(Box::new(Screen(Arc::clone(&seen))));
        let gpu = VirtioGpu::new(Box::new(display.clone()));
        let virtio = VirtioPci::new_at(Box::new(gpu), WINDOW_BAR);
        let waker = Waker::new(&Arc::default(), 0);
        let mut card = VirtioVga::new(virtio, display, Mapper::for_tests(), waker).unwrap();
        card.set_memory(0xD100_0000);
        card.set_window(0xD000_0000);
        card.config().set(COMMAND, &[7]);
        assert_eq!(card.window(), Some(0xD000_0000));
        assert_eq!(card.config().read_u32(PICTURE_BAR), 0xD100_0008);
        assert_eq!(card.config().read_u32(0x08) >> 8, 0x03_0000);
        for (register, val) in [(1, 640), (2, 480), (3, 32), (4, 0x41)] {
            card.write_port(FIXED_PORTS + 0x30, 2, register, &mem);
            card.write_port(FIXED_PORTS + 0x31, 2, val, &mem);
        }
        card.poll(&mem);
        const STATUS: u32 = 0x14;
        const DRIVER_FEATURES: [(u32, u64); 2] = [(0x08, 1), (0x0C, 1)];
        for (register, val) in DRIVER_FEATURES {
            card.write(register, 4, val, &mem);
        }
        card.write(STATUS, 1, 0x0F, &mem);
        card.memory.memory.write(0, &[1; 4]);
        card.poll(&mem); // Not shown
        card.write(STATUS, 1, 0, &mem); // The system starts anew.
        card.poll(&mem);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.sizes, [(640, 480); 2]);
        assert_eq!(seen.covered, [true, false, true]);
    }
}
