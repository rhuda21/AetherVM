use super::pci::{Msi, MsiSink};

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

/// I/O APIC with edge-triggered inputs, which is all the devices here use.
pub struct IoApic {
    selected: u32,
    redirection: [u64; PIN_COUNT],
    level: [bool; PIN_COUNT],
    /// Edges that arrived while the pin was masked.
    pending: [bool; PIN_COUNT],
    sink: MsiSink,
}

impl IoApic {
    pub fn new(sink: MsiSink) -> Self {
        Self {
            selected: 0,
            redirection: [MASKED; PIN_COUNT],
            level: [false; PIN_COUNT],
            pending: [false; PIN_COUNT],
            sink,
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
                self.redirection[pin] = kept | (val as u64) << shift;
                self.deliver(pin);
            }
            _ => {}
        }
    }

    /// Sets the state of an input line. A low-to-high change interrupts the guest.
    pub fn set_line(&mut self, pin: usize, high: bool) {
        self.pending[pin] |= high && !self.level[pin];
        self.level[pin] = high;
        self.deliver(pin);
    }

    fn deliver(&mut self, pin: usize) {
        let entry = self.redirection[pin];
        if !self.pending[pin] || (entry & MASKED) != 0 {
            return;
        }
        self.pending[pin] = false;
        let destination = (entry >> 56) as u32;
        let logical = (entry >> 11) as u32 & 1;
        (self.sink)(&Msi {
            address: 0xFEE0_0000 | destination << 12 | logical << 2,
            data: entry as u32 & 0x7FF, // Delivery mode and vector, laid out as in an MSI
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
}
