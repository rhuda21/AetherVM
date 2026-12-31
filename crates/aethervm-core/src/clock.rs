//! The time of the machine, which stands still while it is paused.

use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};
use windows::Win32::System::Hypervisor::*;

/// This program runs one machine.
static CLOCK: Clock = Clock::new();

/// Replaces `Instant::now()` for everything that the machine can notice.
pub fn now() -> Instant {
    CLOCK.now()
}

pub fn elapsed(since: Instant) -> Duration {
    now().saturating_duration_since(since)
}

struct Clock(RwLock<ClockState>);

struct ClockState {
    stopped_at: Option<Instant>,
    /// How long it has stood still in all
    lost: Duration,
}

impl Clock {
    const fn new() -> Self {
        Self(RwLock::new(ClockState { stopped_at: None, lost: Duration::ZERO }))
    }

    fn now(&self) -> Instant {
        let state = self.0.read().unwrap();
        state.stopped_at.unwrap_or_else(Instant::now) - state.lost
    }

    fn stop(&self) {
        self.0.write().unwrap().stopped_at.get_or_insert_with(Instant::now);
    }

    fn go_on(&self) {
        let mut state = self.0.write().unwrap();
        if let Some(since) = state.stopped_at.take() {
            state.lost += since.elapsed();
        }
    }
}

/// Lets the user stop a machine for a while. Its system does not notice.
#[derive(Clone)]
pub struct Pauser(Arc<Shared>);

struct Shared {
    partition: isize,
    cpu_count: u32,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    is_paused: bool,
    /// How many CPUs stand still
    waiting: u32,
    /// Whether time stands still. The last CPU stops it.
    time_stopped: bool,
    is_over: bool,
}

impl Pauser {
    pub(crate) fn new(partition: WHV_PARTITION_HANDLE, cpu_count: u32) -> Self {
        let (state, changed) = (Mutex::default(), Condvar::new());
        Self(Arc::new(Shared { partition: partition.0, cpu_count, state, changed }))
    }

    pub fn is_paused(&self) -> bool {
        self.0.state.lock().unwrap().is_paused
    }

    /// Pauses the machine soon, or lets it go on.
    pub fn set(&self, paused: bool) {
        let shared = &*self.0;
        let partition = WHV_PARTITION_HANDLE(shared.partition);
        let mut state = shared.state.lock().unwrap();
        if state.is_paused == paused || state.is_over {
            return;
        }
        state.is_paused = paused;
        if paused {
            // They wait before they run again.
            for cpu in 0..shared.cpu_count {
                let _ = unsafe { WHvCancelRunVirtualProcessor(partition, cpu, 0) };
            }
            return;
        }
        if std::mem::take(&mut state.time_stopped) {
            if let Err(e) = unsafe { WHvResumePartitionTime(partition) } {
                eprintln!("[AetherVM] The machine's time stands still: {e}");
            }
            CLOCK.go_on();
        }
        drop(state);
        shared.changed.notify_all();
    }

    /// For a CPU before it runs: waits while the machine is paused.
    pub(crate) fn wait(&self) {
        let shared = &*self.0;
        let mut state = shared.state.lock().unwrap();
        if !state.is_paused || state.is_over {
            return;
        }
        state.waiting += 1;
        if state.waiting == shared.cpu_count {
            state.time_stopped = true;
            CLOCK.stop();
            let partition = WHV_PARTITION_HANDLE(shared.partition);
            if let Err(e) = unsafe { WHvSuspendPartitionTime(partition) } {
                eprintln!("[AetherVM] The machine's time goes on: {e}");
            }
        }
        while state.is_paused && !state.is_over {
            state = shared.changed.wait(state).unwrap();
        }
        state.waiting -= 1;
    }

    /// The machine ends.
    pub(crate) fn end(&self) {
        self.0.state.lock().unwrap().is_over = true;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    #[test]
    fn time_stands_still() {
        const NAP: Duration = Duration::from_millis(30);
        let clock = Clock::new();
        let start = clock.now();
        clock.stop();
        let stopped = clock.now();
        sleep(NAP);
        clock.stop();
        assert_eq!(clock.now(), stopped);
        clock.go_on();
        clock.go_on();
        assert!(clock.now() >= stopped);
        assert!(start.elapsed() - (clock.now() - start) >= NAP);
    }
}
