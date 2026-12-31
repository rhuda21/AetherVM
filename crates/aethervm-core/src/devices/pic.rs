//! The two interrupt controllers of old PCs (Intel 8259), which BIOS programs and old systems use
//! instead of the I/O APIC.

const COMMAND_PORTS: [u16; 2] = [0x20, 0xA0];
const DATA_PORTS: [u16; 2] = [0x21, 0xA1];
/// Which lines interrupt for as long as they are high
const LEVEL_PORTS: [u16; 2] = [0x4D0, 0x4D1];
/// The input of the first one that the second is connected to
const CASCADE: usize = 2;
/// What a CPU gets if the reason to interrupt it is gone
const SPURIOUS: u8 = 7;

// Bits that tell the commands apart
const START_SETUP: u8 = 1 << 4;
const OTHER_COMMAND: u8 = 1 << 3;

#[derive(Default)]
struct Chip {
    lines: u8,
    levels: u8,
    /// What waits, what the CPU handles, and what it does not want
    requests: u8,
    in_service: u8,
    masked: u8,
    /// The vector of the first line
    base: u8,
    /// The part of the setup that comes next, from 2 to 4
    setup: Option<u8>,
    has_fourth: bool,
    shows_service: bool,
    ends_itself: bool,
    /// Lets other interrupts through while one is masked and handled
    special_mask: bool,
    /// The line that comes last
    lowest: u8,
}

impl Chip {
    fn new() -> Self {
        Self { masked: 0xFF, lowest: 7, ..Self::default() }
    }

    fn set_line(&mut self, line: usize, high: bool) {
        let bit = 1 << line;
        if self.levels & bit != 0 {
            self.requests = if high { self.requests | bit } else { self.requests & !bit };
        } else if high && self.lines & bit == 0 {
            self.requests |= bit;
        }
        self.lines = if high { self.lines | bit } else { self.lines & !bit };
    }

    /// The lines from the most to the least important one.
    fn order(&self) -> impl Iterator<Item = u8> + use<> {
        let first = self.lowest + 1;
        (0..8).map(move |i| (first + i) % 8)
    }

    /// The line that should interrupt the CPU now.
    fn next(&self) -> Option<u8> {
        let waiting = self.requests & !self.masked;
        let handled = self.in_service & if self.special_mask { !self.masked } else { 0xFF };
        self.order()
            .take_while(|line| handled & 1 << line == 0)
            .find(|line| waiting & 1 << line != 0)
    }

    /// The CPU takes the interrupt of a line.
    fn take(&mut self, line: u8) {
        if self.levels & 1 << line == 0 {
            self.requests &= !(1 << line);
        }
        if !self.ends_itself {
            self.in_service |= 1 << line;
        }
    }

    fn command(&mut self, val: u8) {
        if val & START_SETUP != 0 {
            let (lines, levels) = (self.lines, self.levels);
            *self = Self { lines, levels, lowest: 7, setup: Some(2), ..Self::default() };
            self.has_fourth = val & 1 != 0;
            self.requests = lines & levels;
        } else if val & OTHER_COMMAND != 0 {
            if val & 2 != 0 {
                self.shows_service = val & 1 != 0;
            }
            if val & 0x40 != 0 {
                self.special_mask = val & 0x20 != 0;
            }
        } else {
            const END: u8 = 0x20;
            const OF_LINE: u8 = 0x40;
            const ROTATE: u8 = 0x80;
            let line = match val & OF_LINE != 0 {
                true => Some(val & 7),
                false => self.order().find(|line| self.in_service & 1 << line != 0),
            };
            let Some(line) = line else { return };
            if val & END != 0 {
                self.in_service &= !(1 << line);
            }
            if val & ROTATE != 0 {
                self.lowest = line;
            }
        }
    }

    fn write_data(&mut self, val: u8) {
        self.setup = match self.setup {
            Some(2) => {
                self.base = val & 0xF8;
                Some(3)
            }
            Some(3) => self.has_fourth.then_some(4),
            Some(_) => {
                self.ends_itself = val & 2 != 0;
                None
            }
            None => {
                self.masked = val;
                None
            }
        };
    }
}

/// Whether a port belongs to the second chip.
fn second_chip(port: u16) -> bool {
    [COMMAND_PORTS[1], DATA_PORTS[1], LEVEL_PORTS[1]].contains(&port)
}

pub struct Pic {
    chips: [Chip; 2],
}

impl Pic {
    pub fn new() -> Self {
        Self { chips: [Chip::new(), Chip::new()] }
    }

    pub fn claims_port(port: u16) -> bool {
        [COMMAND_PORTS, DATA_PORTS, LEVEL_PORTS].iter().any(|ports| ports.contains(&port))
    }

    fn update(&mut self) {
        let wants = self.chips[1].next().is_some();
        self.chips[0].set_line(CASCADE, wants);
        if !wants {
            self.chips[0].requests &= !(1 << CASCADE);
        }
    }

    /// Sets the state of one of the 16 lines.
    pub fn set_line(&mut self, line: usize, high: bool) {
        self.chips[line / 8].set_line(line % 8, high);
        self.update();
    }

    /// Whether the CPU should be interrupted.
    pub fn wants_interrupt(&self) -> bool {
        self.chips[0].next().is_some()
    }

    /// The CPU takes the interrupt. Returns its vector.
    pub fn take(&mut self) -> u8 {
        let line = self.chips[0].next();
        if let Some(line) = line {
            self.chips[0].take(line);
        }
        let vector = if line == Some(CASCADE as u8) {
            // Its request may be followed by another one, which needs a new edge.
            self.chips[0].set_line(CASCADE, false);
            let line = self.chips[1].next();
            if let Some(line) = line {
                self.chips[1].take(line);
            }
            self.chips[1].base + line.unwrap_or(SPURIOUS)
        } else {
            self.chips[0].base + line.unwrap_or(SPURIOUS)
        };
        self.update();
        vector
    }

    pub fn io_read(&self, port: u16) -> u8 {
        let chip = &self.chips[second_chip(port) as usize];
        if COMMAND_PORTS.contains(&port) {
            if chip.shows_service { chip.in_service } else { chip.requests }
        } else if DATA_PORTS.contains(&port) {
            chip.masked
        } else {
            chip.levels
        }
    }

    pub fn io_write(&mut self, port: u16, val: u8) {
        // These are always edges: the timer, the keyboard, the cascade, the clock and the FPU.
        const EDGES: [u8; 2] = [0b111, 0b10_0001];
        let index = second_chip(port) as usize;
        let chip = &mut self.chips[index];
        if COMMAND_PORTS.contains(&port) {
            chip.command(val);
        } else if DATA_PORTS.contains(&port) {
            chip.write_data(val);
        } else {
            chip.levels = val & !EDGES[index];
        }
        self.update();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> Pic {
        let mut pic = Pic::new();
        for (chip, base, cascade) in [(0, 0x08, 4), (1, 0x70, 2)] {
            pic.io_write(COMMAND_PORTS[chip], 0x11);
            for val in [base, cascade, 1, 0] {
                pic.io_write(DATA_PORTS[chip], val);
            }
        }
        pic
    }

    #[test]
    fn the_important_ones_come_first() {
        let mut pic = ready();
        pic.set_line(4, true);
        pic.set_line(1, true);
        assert_eq!(pic.take(), 0x09);
        assert!(!pic.wants_interrupt()); // Until the first is done
        pic.set_line(0, true);
        assert_eq!(pic.take(), 0x08);
        pic.io_write(0x20, 0x20);
        assert!(!pic.wants_interrupt());
        pic.io_write(0x20, 0x20);
        assert_eq!(pic.take(), 0x0C);
        pic.io_write(0x20, 0x20);
        assert!(!pic.wants_interrupt());
        pic.set_line(4, false);
        pic.set_line(4, true);
        assert!(pic.wants_interrupt());
        pic.io_write(0x21, 0x10);
        assert_eq!((pic.wants_interrupt(), pic.io_read(0x21), pic.io_read(0x20)), (false, 0x10, 0x10));
    }

    #[test]
    fn the_second_one_goes_through_the_first() {
        let mut pic = ready();
        pic.set_line(14, true);
        pic.set_line(8, true);
        assert_eq!(pic.take(), 0x70);
        pic.io_write(0xA0, 0x20);
        assert!(!pic.wants_interrupt()); // The first one still handles it
        pic.io_write(0x20, 0x20);
        assert_eq!(pic.take(), 0x76);
        pic.io_write(0xA0, 0x0B);
        assert_eq!(pic.io_read(0xA0), 0x40);
    }

    #[test]
    fn a_level_interrupts_until_it_is_low() {
        let mut pic = ready();
        pic.io_write(0x4D1, 0xFF);
        assert_eq!(pic.io_read(0x4D1), 0xDE);
        pic.set_line(11, true);
        for _ in 0..2 {
            assert_eq!(pic.take(), 0x73);
            pic.io_write(0xA0, 0x20);
            pic.io_write(0x20, 0x20);
        }
        pic.set_line(11, false);
        assert!(!pic.wants_interrupt());
    }
}
