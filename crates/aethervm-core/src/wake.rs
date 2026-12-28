use std::sync::{Arc, Condvar, Mutex};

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
