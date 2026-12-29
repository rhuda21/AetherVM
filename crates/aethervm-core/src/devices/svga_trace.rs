//! Tells the log what a driver asks VMware's graphics card for, to find out what the card lacks.
//! Everything is told only once, and nothing changes for the guest.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// For each register or number, as some change all the time
const MOST_VALUES: usize = 24;
const MOST_LINES: usize = 1500;
const MOST_ARGS: usize = 12;

const REGISTERS: [&str; 85] = [
    "ID", "ENABLE", "WIDTH", "HEIGHT", "MAX_WIDTH", "MAX_HEIGHT", "DEPTH", "BITS_PER_PIXEL",
    "PSEUDOCOLOR", "RED_MASK", "GREEN_MASK", "BLUE_MASK", "BYTES_PER_LINE", "FB_START",
    "FB_OFFSET", "VRAM_SIZE", "FB_SIZE", "CAPABILITIES", "MEM_START", "MEM_SIZE", "CONFIG_DONE",
    "SYNC", "BUSY", "GUEST_ID", "DEAD", "CURSOR_X", "CURSOR_Y", "CURSOR_ON",
    "HOST_BITS_PER_PIXEL", "SCRATCH_SIZE", "MEM_REGS", "NUM_DISPLAYS", "PITCHLOCK", "IRQMASK",
    "NUM_GUEST_DISPLAYS", "DISPLAY_ID", "DISPLAY_IS_PRIMARY", "DISPLAY_POSITION_X",
    "DISPLAY_POSITION_Y", "DISPLAY_WIDTH", "DISPLAY_HEIGHT", "GMR_ID", "GMR_DESCRIPTOR",
    "GMR_MAX_IDS", "GMR_MAX_DESCRIPTOR_LENGTH", "TRACES", "GMRS_MAX_PAGES", "MEMORY_SIZE",
    "COMMAND_LOW", "COMMAND_HIGH", "MAX_PRIMARY_MEM", "SUGGESTED_GBOBJECT_MEM", "DEV_CAP",
    "CMD_PREPEND_LOW", "CMD_PREPEND_HIGH", "SCREENTARGET_MAX_WIDTH", "SCREENTARGET_MAX_HEIGHT",
    "MOB_MAX_SIZE", "BLANK_SCREEN_TARGETS", "CAP2", "DEVEL_CAP", "GUEST_DRIVER_ID",
    "GUEST_DRIVER_VERSION1", "GUEST_DRIVER_VERSION2", "GUEST_DRIVER_VERSION3", "CURSOR_MOBID",
    "CURSOR_MAX_BYTE_SIZE", "CURSOR_MAX_DIMENSION", "FIFO_CAPS", "FENCE", "CURSOR4_ON",
    "CURSOR4_X", "CURSOR4_Y", "CURSOR4_SCREEN_ID", "CURSOR4_SUBMIT", "SCREENDMA",
    "GBOBJECT_MEM_SIZE_KB", "REGS_START_HIGH32", "REGS_START_LOW32", "FB_START_HIGH32",
    "FB_START_LOW32", "MSHINT", "IRQ_STATUS", "DIRTY_TRACKING", "REG_84",
];

/// Whether there is such a card, as the query port exists without it too
static IS_ON: AtomicBool = AtomicBool::new(false);
static QUERIES: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Read,
    Write,
    /// A number that the guest left in the ring's memory
    Number,
}

#[derive(Default)]
pub struct Trace {
    values: HashMap<(Kind, usize), HashSet<u32>>,
    commands: HashSet<u32>,
    lines: usize,
}

impl Trace {
    pub fn start() -> Self {
        IS_ON.store(true, Ordering::Relaxed);
        Self::default()
    }

    /// Notes a value. Returns whether it is told.
    pub fn value(&mut self, kind: Kind, index: usize, val: u32) -> bool {
        // The colors of the oldest pictures are registers too, and would leave no room for others.
        if index >= REGISTERS.len() && kind != Kind::Number {
            return false;
        }
        let seen = self.values.entry((kind, index)).or_default();
        if seen.len() >= MOST_VALUES || !seen.insert(val) {
            return false;
        }
        let name = REGISTERS.get(index).copied().unwrap_or("unknown");
        self.tell(&match kind {
            Kind::Read => format!("reads register {index} ({name}): {val:#x}"),
            Kind::Write => format!("sets register {index} ({name}) to {val:#x}"),
            Kind::Number => format!("left {val:#x} as number {index} of the ring"),
        })
    }

    /// Notes a command, which starts with its number. Returns whether it is told.
    pub fn command(&mut self, words: &[u32], is_known: bool) -> bool {
        if !self.commands.insert(words[0]) {
            return false;
        }
        let args = &words[1..words.len().min(MOST_ARGS + 1)];
        let note = if is_known { "" } else { ", which is unknown" };
        self.tell(&format!("sends command {}{note}: {args:x?}", words[0]))
    }

    fn tell(&mut self, text: &str) -> bool {
        self.lines += 1;
        if self.lines <= MOST_LINES {
            println!("[VMware card] The driver {text}");
        }
        self.lines <= MOST_LINES
    }
}

/// Notes a question to VMware's query port, and the first number of its answer.
pub fn query(command: u32, answer: u32) {
    if !IS_ON.load(Ordering::Relaxed) {
        return;
    }
    let mut seen = QUERIES.lock().unwrap();
    let seen = seen.get_or_insert_default();
    if seen.len() < MOST_VALUES * 4 && seen.insert(command) {
        println!("[VMware card] The guest asks the query port {command:#x}: {answer:#x}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_everything_once_and_not_forever() {
        assert_eq!((REGISTERS[17], REGISTERS[45]), ("CAPABILITIES", "TRACES"));
        assert_eq!((REGISTERS[52], REGISTERS[59]), ("DEV_CAP", "CAP2"));
        let mut trace = Trace::default();
        assert!(trace.value(Kind::Read, 17, 5));
        assert!(!trace.value(Kind::Read, 17, 5));
        assert!(trace.value(Kind::Write, 17, 5));
        assert!(trace.value(Kind::Number, 5000, 5));
        let told = (0..100).filter(|&val| trace.value(Kind::Read, 1, val)).count();
        assert_eq!(told, MOST_VALUES);
        assert!(trace.command(&[1040], true));
        assert!(!trace.command(&[1040, 7], true));
        assert!((2000..4000).filter(|&kind| trace.command(&[kind], false)).count() < MOST_LINES);
    }
}
