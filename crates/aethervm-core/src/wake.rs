use crate::clock;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Tells a running VM which devices have new input. Holds one bit per source.
#[derive(Default)]
pub struct WakeQueue {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    pending: u32,
    stopped: bool,
}

impl WakeQueue {
    /// Waits for input and returns the sources that have some, or `None` once stopped.
    pub fn wait(&self) -> Option<u32> {
        let mut state = self
            .changed
            .wait_while(self.state.lock().unwrap(), |s| s.pending == 0 && !s.stopped)
            .unwrap();
        (!state.stopped).then(|| std::mem::take(&mut state.pending))
    }

    pub fn stop(&self) {
        self.state.lock().unwrap().stopped = true;
        self.changed.notify_all();
    }
}

/// Lets other threads announce new input for one device.
#[derive(Clone)]
pub struct Waker {
    queue: Arc<WakeQueue>,
    source: usize,
}

impl Waker {
    pub fn new(queue: &Arc<WakeQueue>, source: usize) -> Self {
        assert!(source < u32::BITS as usize);
        Self { queue: Arc::clone(queue), source }
    }

    pub fn wake(&self) {
        self.queue.state.lock().unwrap().pending |= 1 << self.source;
        self.queue.changed.notify_all();
    }
}

/// Wakes a device at a chosen time.
pub struct Alarm(Arc<(Mutex<AlarmState>, Condvar)>);

#[derive(Default)]
struct AlarmState {
    time: Option<Instant>,
    is_gone: bool,
}

impl Alarm {
    pub fn new(waker: Waker) -> Self {
        let shared = Arc::new((Mutex::new(AlarmState::default()), Condvar::new()));
        let alarm = Self(Arc::clone(&shared));
        thread::spawn(move || {
            /// Waiting for a change can take this much longer than told. Sleeping is exact, but
            /// notices no change.
            const INEXACT: Duration = Duration::from_millis(30);
            const NAP: Duration = Duration::from_millis(1);
            let (state, changed) = &*shared;
            let mut now = state.lock().unwrap();
            while !now.is_gone {
                let Some(time) = now.time else {
                    now = changed.wait(now).unwrap();
                    continue;
                };
                let left = time.saturating_duration_since(clock::now());
                if left.is_zero() {
                    now.time = None;
                    waker.wake();
                } else if left > INEXACT {
                    now = changed.wait_timeout(now, left - INEXACT).unwrap().0;
                } else {
                    drop(now);
                    thread::sleep(left.min(NAP));
                    now = state.lock().unwrap();
                }
            }
        });
        alarm
    }

    /// Wakes the device at `time`, or at the time set before if that is earlier.
    pub fn set(&self, time: Instant) {
        let mut state = self.0.0.lock().unwrap();
        if state.time.is_none_or(|old| time < old) {
            state.time = Some(time);
            self.0.1.notify_all();
        }
    }
}

impl Drop for Alarm {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().is_gone = true;
        self.0.1.notify_all();
    }
}
