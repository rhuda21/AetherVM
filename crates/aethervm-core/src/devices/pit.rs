//! The timer of old PCs (Intel 8254). Its first counter interrupts regularly, and the third one
//! makes the sounds of the built-in speaker, which nobody hears here.

use crate::clock;
use std::time::{Duration, Instant};

const COUNTER_PORTS: std::ops::RangeInclusive<u16> = 0x40..=0x42;
const COMMAND_PORT: u16 = 0x43;
/// Belongs to the keyboard, but has the switches of the third counter
const SPEAKER_PORT: u16 = 0x61;
const HZ: u128 = 1_193_182;
/// Interrupts that are later than this are not made up for.
const MOST_DELAY: Duration = Duration::from_millis(500);

fn to_ticks(time: Duration) -> u64 {
    (time.as_nanos() * HZ / 1_000_000_000) as u64
}

fn to_time(ticks: u64) -> Duration {
    Duration::from_nanos((ticks as u128 * 1_000_000_000).div_ceil(HZ) as u64)
}

struct Counter {
    mode: u8,
    /// Which bytes are read and written: 1 the low one, 2 the high one, 3 both
    access: u8,
    /// What it counts from, up to 0x10000
    from: u64,
    /// When it started, if it has a value
    since: Option<Instant>,
    /// The low byte of a new value, which waits for the high one
    low: Option<u8>,
    /// Whether the high byte is read next
    reads_high: bool,
    /// The count or state that was held for reading
    held: Vec<u8>,
}

impl Counter {
    fn new() -> Self {
        Self {
            mode: 3,
            access: 3,
            from: 0x1_0000,
            since: None,
            low: None,
            reads_high: false,
            held: Vec::new(),
        }
    }

    fn is_regular(&self) -> bool {
        matches!(self.mode, 2 | 3)
    }

    fn ticks(&self, now: Instant) -> u64 {
        self.since.map_or(0, |since| to_ticks(now.saturating_duration_since(since)))
    }

    fn count(&self, now: Instant) -> u16 {
        let ticks = self.ticks(now);
        (match self.mode {
            2 => self.from - ticks % self.from,
            // Counts down by two, twice as often
            3 => (self.from - ticks * 2 % self.from) & !1,
            _ => self.from.wrapping_sub(ticks),
        }) as u16
    }

    /// Whether its output is high.
    fn output(&self, now: Instant) -> bool {
        let ticks = self.ticks(now);
        match self.mode {
            0 | 1 => self.since.is_some() && ticks >= self.from,
            2 => ticks % self.from != self.from - 1,
            3 => ticks % self.from < self.from.div_ceil(2),
            _ => ticks != self.from,
        }
    }

    /// Bytes of a value in the order they are read.
    fn parts(&self, val: u16) -> Vec<u8> {
        let [low, high] = val.to_le_bytes();
        match self.access {
            1 => vec![low],
            2 => vec![high],
            _ => vec![low, high],
        }
    }

    fn hold_count(&mut self, now: Instant) {
        if self.held.is_empty() {
            self.held = self.parts(self.count(now));
        }
    }

    fn read(&mut self, now: Instant) -> u8 {
        if !self.held.is_empty() {
            return self.held.remove(0);
        }
        let parts = self.parts(self.count(now));
        if parts.len() == 1 {
            return parts[0];
        }
        self.reads_high = !self.reads_high;
        parts[!self.reads_high as usize]
    }

    /// Returns whether it starts anew.
    fn write(&mut self, val: u8, now: Instant) -> bool {
        let from = match (self.access, self.low.take()) {
            (1, _) => val as u16,
            (2, _) => (val as u16) << 8,
            (_, Some(low)) => u16::from_le_bytes([low, val]),
            (_, None) => {
                self.low = Some(val);
                return false;
            }
        };
        self.from = if from == 0 { 0x1_0000 } else { from as u64 };
        if self.is_regular() {
            self.from = self.from.max(2);
        }
        self.since = Some(now);
        true
    }
}

pub struct Pit {
    counters: [Counter; 3],
    speaker: u8,
    started: Instant,
    /// When the first counter interrupts
    next: Option<Instant>,
}

impl Pit {
    pub fn new() -> Self {
        Self {
            counters: [Counter::new(), Counter::new(), Counter::new()],
            speaker: 0,
            started: clock::now(),
            next: None,
        }
    }

    pub fn claims_port(port: u16) -> bool {
        COUNTER_PORTS.contains(&port) || port == COMMAND_PORT || port == SPEAKER_PORT
    }

    /// When to call `is_due`, if ever.
    pub fn next(&self) -> Option<Instant> {
        self.next
    }

    /// Whether the first counter interrupts now, which sets the next time.
    pub fn is_due(&mut self, now: Instant) -> bool {
        let Some(time) = self.next.filter(|&time| time <= now) else { return false };
        let counter = &self.counters[0];
        self.next = counter.is_regular().then(|| {
            let period = to_time(counter.from);
            let next = time + period;
            if next + MOST_DELAY < now { now + period } else { next }
        });
        true
    }

    pub fn io_read(&mut self, port: u16, now: Instant) -> u8 {
        if port == SPEAKER_PORT {
            // The memory's refresh signal, with which programs wait, and the third counter
            let refresh = (now - self.started).as_micros() / 15 % 2 != 0;
            let output = self.counters[2].output(now);
            return self.speaker | (refresh as u8) << 4 | (output as u8) << 5;
        }
        match self.counters.get_mut((port - COUNTER_PORTS.start()) as usize) {
            Some(counter) => counter.read(now),
            None => 0xFF,
        }
    }

    pub fn io_write(&mut self, port: u16, val: u8, now: Instant) {
        const GATE: u8 = 1;
        if port == SPEAKER_PORT {
            let is_raised = val & !self.speaker & GATE != 0;
            self.speaker = val & 3;
            if is_raised && self.counters[2].since.is_some() {
                self.counters[2].since = Some(now);
            }
        } else if port == COMMAND_PORT {
            self.command(val, now);
        } else {
            let index = (port - COUNTER_PORTS.start()) as usize;
            if self.counters[index].write(val, now) && index == 0 {
                self.next = Some(now + to_time(self.counters[0].from));
            }
        }
    }

    fn command(&mut self, val: u8, now: Instant) {
        const READ_BACK: usize = 3;
        let index = (val >> 6) as usize;
        if index == READ_BACK {
            let chosen = (0..3).filter(|i| val & 2 << i != 0);
            for i in chosen {
                let counter = &mut self.counters[i];
                let state = (counter.output(now) as u8) << 7
                    | (counter.since.is_none() as u8) << 6
                    | counter.access << 4
                    | counter.mode << 1;
                if val & 0x20 == 0 {
                    counter.hold_count(now);
                }
                if val & 0x10 == 0 {
                    counter.held.insert(0, state);
                }
            }
            return;
        }
        let counter = &mut self.counters[index];
        let access = val >> 4 & 3;
        if access == 0 {
            return counter.hold_count(now);
        }
        // The highest bit does not count in the last two modes.
        let mode = val >> 1 & 7;
        let mode = if mode > 5 { mode - 4 } else { mode };
        *counter = Counter { mode, access, ..Counter::new() };
        if index == 0 {
            self.next = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupts_regularly_or_once() {
        let mut pit = Pit::new();
        let now = Instant::now();
        let ms = Duration::from_millis;
        assert!(pit.next().is_none());
        pit.io_write(0x43, 0x34, now); // Regularly, 1193 ticks
        pit.io_write(0x40, 0xA9, now);
        assert!(pit.next().is_none());
        pit.io_write(0x40, 0x04, now);
        let first = pit.next().unwrap() - now;
        assert!(first > Duration::from_micros(990) && first < ms(1));
        assert!(!pit.is_due(now));
        assert!(pit.is_due(now + ms(1)));
        assert!(!pit.is_due(now + ms(1)));
        assert!(pit.is_due(now + ms(2)));
        assert!(pit.is_due(now + ms(9000)));
        assert!(!pit.is_due(now + ms(9000))); // Too many to make up for
        pit.io_write(0x43, 0x30, now); // Once
        pit.io_write(0x40, 0, now);
        pit.io_write(0x40, 0, now);
        assert!(!pit.is_due(now + ms(54)) && pit.is_due(now + ms(55)) && pit.next().is_none());
    }

    #[test]
    fn the_count_can_be_held() {
        let mut pit = Pit::new();
        let now = Instant::now();
        pit.io_write(0x43, 0xB0, now);
        pit.io_write(0x42, 0x00, now);
        pit.io_write(0x42, 0x80, now);
        let later = now + Duration::from_millis(1); // 1193 ticks
        assert_eq!(pit.io_read(0x61, later) & 0x20, 0);
        pit.io_write(0x43, 0x80, later);
        let much_later = later + Duration::from_millis(100);
        let held = [pit.io_read(0x42, much_later), pit.io_read(0x42, much_later)];
        assert_eq!(u16::from_le_bytes(held), 0x8000 - 1193);
        assert_eq!(pit.io_read(0x61, much_later) & 0x20, 0x20);
        pit.io_write(0x43, 0xE8, much_later); // The state of the third
        assert_eq!(pit.io_read(0x42, much_later), 0xB0);
    }
}
