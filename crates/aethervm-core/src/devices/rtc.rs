use crate::clock;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::GetSystemTime;

const INDEX_PORT: u16 = 0x70;
const DATA_PORT: u16 = 0x71;

const STATUS_A: u8 = 0x0A;
const STATUS_B: u8 = 0x0B;
const STATUS_C: u8 = 0x0C;
/// 32.768 kHz time base, 1024 ticks a second
const USUAL_A: u8 = 0x26;
const UPDATING: u8 = 0x80;
/// 24-hour clock, BCD values
const USUAL_B: u8 = 0x02;
const WANTS_TICKS: u8 = 0x40;
const TICKED: u8 = 0x40;
const INTERRUPTS: u8 = 0x80;

/// CMOS real-time clock showing the host's time in UTC, which the guest cannot change. It can also
/// interrupt the guest regularly, which Windows starts with.
pub struct Rtc {
    index: u8,
    a: u8,
    b: u8,
    /// What has happened since the guest last looked
    c: u8,
    ticker: Arc<Ticker>,
}

/// Tells the thread that makes the clock tick how often to do so.
#[derive(Default)]
pub struct Ticker {
    state: Mutex<TickerState>,
    changed: Condvar,
}

#[derive(Default)]
struct TickerState {
    period: Option<Duration>,
    stopped: bool,
}

impl Ticker {
    /// Calls `tick` at the chosen speed until `stop`.
    pub fn run(&self, tick: impl Fn()) {
        let mut next = clock::now();
        loop {
            let state = self.state.lock().unwrap();
            let is_idle = |state: &mut TickerState| state.period.is_none() && !state.stopped;
            let state = self.changed.wait_while(state, is_idle).unwrap();
            let (false, Some(period)) = (state.stopped, state.period) else { return };
            drop(state);
            // Missed ticks are not made up for.
            next = (next + period).max(clock::now());
            thread::sleep(next - clock::now().min(next));
            tick();
        }
    }

    pub fn stop(&self) {
        self.state.lock().unwrap().stopped = true;
        self.changed.notify_all();
    }

    fn set(&self, period: Option<Duration>) {
        self.state.lock().unwrap().period = period;
        self.changed.notify_all();
    }
}

impl Default for Rtc {
    fn default() -> Self {
        Self { index: 0, a: USUAL_A, b: USUAL_B, c: 0, ticker: Arc::default() }
    }
}

impl Rtc {
    pub fn claims_port(port: u16) -> bool {
        port == INDEX_PORT || port == DATA_PORT
    }

    pub fn io_write(&mut self, port: u16, val: u8) {
        if port == INDEX_PORT {
            self.index = val & 0x7F; // Bit 7 is the NMI mask
            return;
        }
        match self.index {
            STATUS_A => self.a = val & !UPDATING,
            STATUS_B => self.b = val,
            _ => return,
        }
        let speed = self.a & 0xF;
        let wants_ticks = self.b & WANTS_TICKS != 0 && speed > 0;
        // The two fastest speeds are the same as the eighth and ninth.
        let shift = if speed < 3 { speed + 6 } else { speed.max(1) - 1 };
        let period = Duration::from_nanos((1_000_000_000 << shift) / 32768);
        self.ticker.set(wants_ticks.then_some(period));
    }

    pub fn io_read(&mut self, port: u16) -> u8 {
        if port == INDEX_PORT {
            return 0xFF; // Write-only
        }
        let now = unsafe { GetSystemTime() };
        match self.index {
            STATUS_A => self.a | if now.wMilliseconds >= 998 { UPDATING } else { 0 },
            STATUS_B => self.b,
            STATUS_C => std::mem::take(&mut self.c),
            index => register(index, &now, self.b),
        }
    }

    pub fn ticker(&self) -> Arc<Ticker> {
        Arc::clone(&self.ticker)
    }

    /// Called at the chosen speed.
    pub fn tick(&mut self) {
        if self.b & WANTS_TICKS != 0 {
            self.c |= TICKED | INTERRUPTS;
        }
    }

    /// Whether the guest should be interrupted. It ends when the guest looks at the reason.
    pub fn wants_interrupt(&self) -> bool {
        self.c & INTERRUPTS != 0
    }
}

/// The part of the time in a register, in the format chosen in status register B.
fn register(index: u8, now: &SYSTEMTIME, format: u8) -> u8 {
    const BINARY: u8 = 0x04;
    const HOURS_24: u8 = 0x02;
    let val = match index {
        0x00 => now.wSecond,
        0x02 => now.wMinute,
        0x04 if format & HOURS_24 == 0 => (now.wHour + 11) % 12 + 1,
        0x04 => now.wHour,
        0x06 => now.wDayOfWeek + 1,
        0x07 => now.wDay,
        0x08 => now.wMonth,
        0x09 => now.wYear % 100,
        0x32 => now.wYear / 100,
        0x0D => 0x80, // Battery good
        _ => 0,
    } as u8;
    let is_time = matches!(index, 0x00..=0x09 | 0x32);
    let is_afternoon = index == 0x04 && format & HOURS_24 == 0 && now.wHour >= 12;
    let val = if is_time && format & BINARY == 0 { (val / 10) << 4 | val % 10 } else { val };
    val | if is_afternoon { 0x80 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_is_bcd_and_status_is_not() {
        let now = SYSTEMTIME { wYear: 2026, wMonth: 12, wDay: 9, wHour: 23, ..Default::default() };
        let read = |index| register(index, &now, USUAL_B);
        assert_eq!([read(0x32), read(0x09), read(0x08), read(0x07)], [0x20, 0x26, 0x12, 0x09]);
        assert_eq!([read(0x04), read(0x0D)], [0x23, 0x80]);
        assert_eq!([register(0x04, &now, 0), register(0x04, &now, 6)], [0x91, 23]);
    }

    #[test]
    fn ticks_until_the_guest_looks() {
        let mut rtc = Rtc::default();
        let write = |rtc: &mut Rtc, index, val| {
            rtc.io_write(INDEX_PORT, index);
            rtc.io_write(DATA_PORT, val);
        };
        rtc.tick();
        assert!(!rtc.wants_interrupt());
        write(&mut rtc, STATUS_A, 0x2A);
        write(&mut rtc, STATUS_B, USUAL_B | WANTS_TICKS);
        let period = rtc.ticker.state.lock().unwrap().period;
        assert_eq!(period, Some(Duration::from_micros(15625)));
        rtc.tick();
        assert!(rtc.wants_interrupt());
        rtc.io_write(INDEX_PORT, STATUS_C);
        assert_eq!([rtc.io_read(DATA_PORT), rtc.io_read(DATA_PORT)], [0xC0, 0]);
        assert!(!rtc.wants_interrupt());
        write(&mut rtc, STATUS_B, USUAL_B);
        assert!(rtc.ticker.state.lock().unwrap().period.is_none());
    }
}
