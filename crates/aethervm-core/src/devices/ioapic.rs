use super::pci::{Msi, MsiSink};
use super::pic::Pic;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const BASE: u64 = 0xFEC0_0000;
pub const SIZE: u64 = 0x1000;

const PIN_COUNT: usize = 24;
const REG_SELECT: u64 = 0x00;
const REG_WINDOW: u64 = 0x10;
const INDEX_VERSION: u32 = 0x01;
const VERSION: u32 = 0x0017_0011; // 24 pins, version 0x11
const FIRST_ENTRY: u32 = 0x10;
const LAST_ENTRY: u32 = FIRST_ENTRY + PIN_COUNT as u32 * 2 - 1;
const MASKED: u64 = 1 << 16;
/// Interrupts for as long as the line is high, not only when it rises.
const LEVEL: u64 = 1 << 15;
/// A CPU handles such an interrupt right now, and will tell when it is done.
const IN_SERVICE: u64 = 1 << 14;
const READ_ONLY: u64 = IN_SERVICE | 1 << 12;

/// The old interrupt controllers, which get the same lines as the I/O APIC.
pub struct OldController {
    pic: Pic,
    /// Whether the first CPU should be interrupted. It can look without waiting for anyone.
    request: Arc<AtomicBool>,
    /// Makes that CPU look
    notify: Box<dyn Fn() + Send>,
}

impl OldController {
    pub fn new(notify: Box<dyn Fn() + Send>) -> Self {
        Self { pic: Pic::new(), request: Arc::default(), notify }
    }

    pub fn request(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.request)
    }

    /// Makes the CPU look if it still should be interrupted. Returns whether that is so.
    pub fn remind(&self) -> bool {
        let wants = self.request.load(Ordering::Acquire);
        if wants {
            (self.notify)();
        }
        wants
    }

    pub fn use_pic<T>(&mut self, access: impl FnOnce(&mut Pic) -> T) -> T {
        let result = access(&mut self.pic);
        let wants = self.pic.wants_interrupt();
        if self.request.swap(wants, Ordering::AcqRel) != wants && wants {
            (self.notify)();
        }
        result
    }
}

/// I/O APIC: turns the interrupt lines of devices into messages to the CPUs.
pub struct IoApic {
    selected: u32,
    redirection: [u64; PIN_COUNT],
    level: [bool; PIN_COUNT],
    /// Edges that arrived while the pin was masked.
    pending: [bool; PIN_COUNT],
    sink: MsiSink,
    pub old: Option<OldController>,
}

impl IoApic {
    pub fn new(sink: MsiSink) -> Self {
        Self {
            selected: 0,
            redirection: [MASKED; PIN_COUNT],
            level: [false; PIN_COUNT],
            pending: [false; PIN_COUNT],
            sink,
            old: None,
        }
    }

    /// Sets the state of a line of old devices, which both kinds of controllers have.
    pub fn set_old_line(&mut self, line: usize, high: bool) {
        const TIMER: usize = 0;
        // ACPI tells that the timer is there.
        const TIMER_PIN: usize = 2;
        self.set_line(if line == TIMER { TIMER_PIN } else { line }, high);
        if let Some(old) = &mut self.old {
            old.use_pic(|pic| pic.set_line(line, high));
        }
    }

    pub fn read(&self, offset: u64) -> u32 {
        match (offset, self.selected) {
            (REG_SELECT, selected) => selected,
            (REG_WINDOW, INDEX_VERSION) => VERSION,
            (REG_WINDOW, index @ FIRST_ENTRY..=LAST_ENTRY) => {
                let index = index - FIRST_ENTRY;
                (self.redirection[index as usize / 2] >> ((index & 1) * 32)) as u32
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u64, val: u32) {
        match (offset, self.selected) {
            (REG_SELECT, _) => self.selected = val,
            (REG_WINDOW, index @ FIRST_ENTRY..=LAST_ENTRY) => {
                let index = index - FIRST_ENTRY;
                let pin = index as usize / 2;
                let shift = (index & 1) * 32;
                let kept = self.redirection[pin] & !(0xFFFF_FFFF << shift);
                let old = self.redirection[pin] & READ_ONLY;
                let mut entry = (kept | (val as u64) << shift) & !READ_ONLY | old;
                if entry & LEVEL == 0 {
                    entry &= !IN_SERVICE;
                }
                self.redirection[pin] = entry;
                self.deliver(pin);
            }
            _ => {}
        }
    }

    /// A CPU has handled an interrupt that lasts as long as its line is high.
    pub fn end_of_interrupt(&mut self, vector: u8) {
        for pin in 0..PIN_COUNT {
            let entry = self.redirection[pin];
            if entry & IN_SERVICE != 0 && entry as u8 == vector {
                self.redirection[pin] &= !IN_SERVICE;
                self.deliver(pin);
            }
        }
    }

    /// Sets the state of an input line.
    pub fn set_line(&mut self, pin: usize, high: bool) {
        self.pending[pin] |= high && !self.level[pin];
        self.level[pin] = high;
        self.deliver(pin);
    }

    fn deliver(&mut self, pin: usize) {
        let entry = self.redirection[pin];
        let is_level = entry & LEVEL != 0;
        let is_due = match is_level {
            true => self.level[pin] && entry & IN_SERVICE == 0,
            false => self.pending[pin],
        };
        if !is_due || entry & MASKED != 0 {
            return;
        }
        if is_level {
            self.redirection[pin] |= IN_SERVICE;
        }
        self.pending[pin] = false;
        let destination = (entry >> 56) as u32;
        let logical = (entry >> 11) as u32 & 1;
        (self.sink)(&Msi {
            address: 0xFEE0_0000 | destination << 12 | logical << 2,
            // Trigger and delivery mode and vector, laid out as in an MSI
            data: entry as u32 & (LEVEL as u32 | 0x7FF),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn delivers_each_edge_once_and_keeps_masked_ones() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        let mut apic =
            IoApic::new(Arc::new(move |m: &Msi| log.lock().unwrap().push((m.address, m.data))));
        let set = |apic: &mut IoApic, index, val| {
            apic.write(REG_SELECT, index);
            apic.write(REG_WINDOW, val);
            assert_eq!(apic.read(REG_WINDOW), val);
        };

        apic.set_line(4, true);
        apic.set_line(4, true);
        assert!(sent.lock().unwrap().is_empty());
        set(&mut apic, 0x19, 0x0200_0000); // Destination 2
        set(&mut apic, 0x18, 0x0831); // Logical, vector 0x31
        assert_eq!(*sent.lock().unwrap(), [(0xFEE0_2004, 0x31)]);
        apic.set_line(4, true);
        assert_eq!(sent.lock().unwrap().len(), 1);
        apic.set_line(4, false);
        apic.set_line(4, true);
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_high_line_interrupts_again_after_each_handling() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        let mut apic = IoApic::new(Arc::new(move |m: &Msi| log.lock().unwrap().push(m.data)));
        apic.write(REG_SELECT, 0x10 + 17 * 2);
        apic.write(REG_WINDOW, 0xA041); // Level, active low, vector 0x41
        let count = || sent.lock().unwrap().len();
        apic.set_line(17, true);
        assert_eq!(*sent.lock().unwrap(), [0x8041]);
        apic.set_line(17, false);
        apic.set_line(17, true);
        assert_eq!(count(), 1);
        apic.end_of_interrupt(0x42);
        assert_eq!(count(), 1);
        apic.end_of_interrupt(0x41);
        assert_eq!(count(), 2);
        apic.set_line(17, false);
        apic.end_of_interrupt(0x41);
        assert_eq!(count(), 2);
    }
}
