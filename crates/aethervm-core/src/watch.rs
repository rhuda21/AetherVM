//! Notices when a machine cannot go on by itself. Without that it would just stand still.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// How often to look
const INTERVAL: Duration = Duration::from_secs(2);
/// How often all CPUs must have been found asleep for good. Something could be about to wake one.
const ROUNDS_ASLEEP: u32 = 2;
/// The same for CPUs that run in circles, which some programs do for a while
const ROUNDS_IN_CIRCLES: u32 = 15;
const KERNEL_PANIC: &str = "Kernel panic - not syncing: ";
/// SeaBIOS writes this when it hands over to a system.
const HANDED_OVER: &str = "Booting from ";
const LONGEST_LINE: usize = 300;

/// What keeps a machine from going on
#[derive(Clone, Debug, PartialEq)]
pub enum Trouble {
    /// All CPUs sleep, and nothing can wake them. The BIOS' last message, if no system had started.
    Asleep(Option<String>),
    /// All CPUs repeat the same few instructions, and nothing can interrupt them.
    InCircles(Option<String>),
    /// Linux gave up, for this reason.
    KernelPanic(String),
}

/// What a CPU does at one moment
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Doing {
    /// It can go on, or be woken.
    Fine,
    /// It waits for another CPU to start it.
    NotStarted,
    /// It sleeps, and no interrupt can wake it.
    Asleep,
    /// It runs without taking interrupts, in this page of memory and after so many exits.
    Uninterruptible { page: u64, exits: u64 },
}

/// Collects what the CPUs do.
pub struct Watch {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    stopped: bool,
    /// What each CPU has answered in this round
    now: Vec<Option<Doing>>,
    before: Vec<Option<Doing>>,
    asleep: u32,
    in_circles: u32,
    told: bool,
}

impl State {
    /// Ends a round. Tells what is wrong if that is certain by now.
    fn judge(&mut self, last_words: Option<String>) -> Option<Trouble> {
        let count = self.now.len();
        let now = std::mem::replace(&mut self.now, vec![None; count]);
        let all = |is_so: fn(&Option<Doing>) -> bool| now.iter().all(is_so);
        let any = |is_so: fn(&Option<Doing>) -> bool| now.iter().any(is_so);
        let is_asleep = any(|it| *it == Some(Doing::Asleep))
            && all(|it| matches!(it, Some(Doing::Asleep | Doing::NotStarted)));
        let is_in_circles = now == self.before
            && any(|it| matches!(it, Some(Doing::Uninterruptible { .. })))
            && all(|it| it.is_some_and(|doing| doing != Doing::Fine));
        self.asleep = if is_asleep { self.asleep + 1 } else { 0 };
        self.in_circles = if is_in_circles { self.in_circles + 1 } else { 0 };
        self.before = now;
        let trouble = if self.asleep >= ROUNDS_ASLEEP {
            Trouble::Asleep(last_words)
        } else if self.in_circles >= ROUNDS_IN_CIRCLES {
            Trouble::InCircles(last_words)
        } else {
            return None;
        };
        (!std::mem::replace(&mut self.told, true)).then_some(trouble)
    }
}

impl Watch {
    pub fn new(cpu_count: usize) -> Self {
        let state = State { now: vec![None; cpu_count], ..Default::default() };
        Self { state: Mutex::new(state), changed: Condvar::new() }
    }

    /// Has `ask` make every CPU `answer` from time to time until `stop`, and tells of trouble once.
    pub fn run(
        &self,
        ask: impl Fn(),
        last_words: impl Fn() -> Option<String>,
        tell: impl Fn(Trouble),
    ) {
        loop {
            let state = self.state.lock().unwrap();
            let wait = self.changed.wait_timeout_while(state, INTERVAL, |state| !state.stopped);
            let (mut state, _) = wait.unwrap();
            if state.stopped {
                return;
            }
            let trouble = state.judge(last_words());
            drop(state);
            trouble.into_iter().for_each(&tell);
            ask();
        }
    }

    pub fn answer(&self, cpu: usize, doing: Doing) {
        self.state.lock().unwrap().now[cpu] = Some(doing);
    }

    /// Whether trouble that was found elsewhere is the first.
    pub fn is_first(&self) -> bool {
        !std::mem::replace(&mut self.state.lock().unwrap().told, true)
    }

    pub fn stop(&self) {
        self.state.lock().unwrap().stopped = true;
        self.changed.notify_all();
    }
}

/// Splits what a machine writes into lines.
#[derive(Default)]
pub struct Lines(Vec<u8>);

impl Lines {
    /// Returns the line that this byte ends, unless it is empty.
    pub fn push(&mut self, byte: u8) -> Option<String> {
        if byte != b'\n' {
            if self.0.len() < LONGEST_LINE {
                self.0.push(byte);
            }
            return None;
        }
        let line = String::from_utf8_lossy(&std::mem::take(&mut self.0)).trim().to_string();
        (!line.is_empty()).then_some(line)
    }
}

/// Listens to the BIOS.
#[derive(Default)]
pub struct BiosWords {
    lines: Lines,
    last: Option<String>,
    handed_over: bool,
}

impl BiosWords {
    pub fn push(&mut self, byte: u8) {
        if let Some(line) = self.lines.push(byte) {
            self.handed_over |= line.starts_with(HANDED_OVER);
            self.last = Some(line);
        }
    }

    /// What it said last, unless a system runs by now.
    pub fn last(&self) -> Option<String> {
        self.last.clone().filter(|_| !self.handed_over)
    }
}

/// Why Linux gave up, if this line of its log says so.
pub fn kernel_panic(line: &str) -> Option<&str> {
    line.split_once(KERNEL_PANIC).map(|(_, reason)| reason.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judge(state: &mut State, now: &[Doing]) -> Option<Trouble> {
        state.now = now.iter().copied().map(Some).collect();
        state.judge(None)
    }

    #[test]
    fn a_machine_that_sleeps_for_good_is_told_of_once() {
        let mut state = State::default();
        let now = [Doing::Asleep, Doing::NotStarted];
        assert_eq!(judge(&mut state, &now), None);
        assert_eq!(judge(&mut state, &[Doing::Asleep, Doing::Fine]), None);
        assert_eq!(judge(&mut state, &now), None);
        assert_eq!(judge(&mut state, &now), Some(Trouble::Asleep(None)));
        assert_eq!(judge(&mut state, &now), None);
        // A CPU that did not answer is busy with a device.
        let mut state = State::default();
        for _ in 0..5 {
            state.now = vec![Some(Doing::Asleep), None];
            assert_eq!(state.judge(None), None);
        }
    }

    #[test]
    fn only_a_cpu_that_gets_nowhere_runs_in_circles() {
        let at = |page, exits| [Doing::Uninterruptible { page, exits }];
        let mut state = State::default();
        for round in 0..100 {
            assert_eq!(judge(&mut state, &at(round, 0)), None); // It gets on.
        }
        for round in 0..100 {
            assert_eq!(judge(&mut state, &at(0, round)), None); // It uses devices.
        }
        let told = (0..=ROUNDS_IN_CIRCLES).filter_map(|_| judge(&mut state, &at(5, 5))).count();
        assert_eq!(told, 1);
    }

    #[test]
    fn the_last_words_of_a_bios_count_until_a_system_starts() {
        let mut words = BiosWords::default();
        let mut say = |text: &str| {
            text.bytes().for_each(|byte| words.push(byte));
            words.last()
        };
        let last = Some("PCI: out of I/O address space".to_string());
        assert_eq!(say("Found 7 PCI devices\nPCI: out of I/O address space\n\n"), last);
        assert_eq!(say("Booting from Hard Disk...\n"), None);
        assert_eq!(say("VBE mode set: 4143\n"), None);
    }

    #[test]
    fn a_kernel_panic_is_recognized() {
        let line = "[    1.234567] Kernel panic - not syncing: VFS: Unable to mount root fs";
        assert_eq!(kernel_panic(line), Some("VFS: Unable to mount root fs"));
        let end = "---[ end Kernel panic - not syncing: VFS ]---";
        assert!(kernel_panic(end).is_some());
        assert_eq!(kernel_panic("Linux version 6.12"), None);
    }
}
