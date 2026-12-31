//! The port of a machine for a real USB device, which can be changed while the machine runs.

use super::usb_ip::{TakenDevice, UsbId, UsbIpDevice};
use crate::wake::Waker;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// How long to wait before the next try
const PAUSE: Duration = Duration::from_secs(1);
/// Windows needs a moment for a device that was just given back. A failure before that is not worth
/// a message.
const PATIENCE: Duration = Duration::from_secs(3);

/// Something the user may want to know
#[derive(Clone, Debug, PartialEq)]
pub enum UsbEvent {
    Connected(UsbId),
    /// It was unplugged. It will be connected again when it is back.
    Lost(UsbId),
    /// It cannot be connected so far, for this reason. That is only told once.
    Waiting(UsbId, String),
}

type Listener = Box<dyn Fn(UsbEvent) + Send>;

#[derive(Default)]
struct State {
    wanted: Option<UsbId>,
    is_connected: bool,
    /// What the controller is to have from now on, until it has noticed
    change: Option<Option<UsbIpDevice>>,
    listener: Option<Listener>,
    has_thread: bool,
    /// Since when it does not work, and whether that was told
    failing: Option<(Instant, bool)>,
}

struct Shared {
    server: SocketAddr,
    waker: Waker,
    state: Mutex<State>,
    changed: Condvar,
}

/// A handle to the port. All copies are for the same one.
#[derive(Clone)]
pub struct UsbPort(Arc<Shared>);

impl UsbPort {
    /// `waker` wakes the controller.
    pub(crate) fn new(server: SocketAddr, waker: Waker) -> Self {
        let (state, changed) = (Mutex::default(), Condvar::new());
        Self(Arc::new(Shared { server, waker, state, changed }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap()
    }

    /// Has `listener` told what happens. It must not use the port.
    pub fn on_event(&self, listener: Listener) {
        self.state().listener = Some(listener);
    }

    /// The device that was chosen, and whether it is connected already
    pub fn device(&self) -> Option<(UsbId, bool)> {
        let state = self.state();
        state.wanted.map(|id| (id, state.is_connected))
    }

    /// Chooses the device that the machine has, or none. It is connected as soon as that is possible.
    pub fn choose(&self, device: Option<UsbId>) {
        let mut state = self.state();
        if state.wanted == device {
            return;
        }
        state.wanted = device;
        state.is_connected = false;
        state.failing = None;
        state.change = Some(None);
        if !std::mem::replace(&mut state.has_thread, true) {
            let port = self.clone();
            thread::spawn(move || port.keep_connected());
        }
        drop(state);
        self.0.waker.wake();
        self.0.changed.notify_all();
    }

    fn keep_connected(&self) {
        let mut state = self.state();
        loop {
            let Some(id) = state.wanted.filter(|_| !state.is_connected) else {
                state = self.0.changed.wait(state).unwrap();
                continue;
            };
            drop(state);
            let taken = TakenDevice::new(self.0.server, id);
            let result = taken.and_then(|device| device.start(self.0.waker.clone()));
            state = self.state();
            if state.wanted != Some(id) {
                continue; // The user has changed their mind.
            }
            let event = match result {
                Ok(device) => {
                    state.is_connected = true;
                    state.failing = None;
                    state.change = Some(Some(device));
                    self.0.waker.wake();
                    Some(UsbEvent::Connected(id))
                }
                Err(e) => {
                    let (since, is_told) = state.failing.unwrap_or((Instant::now(), false));
                    let is_final = e.kind() == io::ErrorKind::NotConnected;
                    let tells = !is_told && (is_final || since.elapsed() >= PATIENCE);
                    state.failing = Some((since, is_told || tells));
                    tells.then(|| UsbEvent::Waiting(id, e.to_string()))
                }
            };
            if let (Some(event), Some(listener)) = (event, &state.listener) {
                listener(event);
            }
            if !state.is_connected {
                state = self.0.changed.wait_timeout(state, PAUSE).unwrap().0;
            }
        }
    }

    /// For the controller: the device it has from now on, if that has changed
    pub(crate) fn take_change(&self) -> Option<Option<UsbIpDevice>> {
        self.state().change.take()
    }

    /// The controller has noticed that its device is gone.
    pub(crate) fn lose(&self) {
        let mut state = self.state();
        if state.change.is_some() || !state.is_connected {
            return; // There is another one already.
        }
        state.is_connected = false;
        // Nobody needs to be told that it is not there while it is unplugged.
        state.failing = Some((Instant::now(), true));
        if let (Some(id), Some(listener)) = (state.wanted, &state.listener) {
            listener(UsbEvent::Lost(id));
        }
        drop(state);
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::super::usb_ip::tests::{ID, serve};
    use super::*;
    use crate::wake::WakeQueue;
    use std::io::Read;
    use std::sync::mpsc::channel;

    #[test]
    fn a_device_comes_and_goes() {
        let queue = Arc::new(WakeQueue::default());
        // The device is there until it is given back.
        let server = serve(3, |mut connection| drop(connection.read(&mut [0])));
        let port = UsbPort::new(server, Waker::new(&queue, 0));
        let (sender, events) = channel();
        port.on_event(Box::new(move |event| drop(sender.send(event))));
        assert_eq!(port.device(), None);
        port.choose(Some(ID));
        assert_eq!(events.recv(), Ok(UsbEvent::Connected(ID)));
        assert_eq!(port.device(), Some((ID, true)));
        let device = port.take_change().unwrap();
        assert!(device.is_some_and(|device| !device.is_gone()));
        assert!(port.take_change().is_none());
        port.lose();
        assert_eq!(events.recv(), Ok(UsbEvent::Lost(ID)));
        assert_eq!(port.device(), Some((ID, false)));
        port.choose(None);
        assert!(port.take_change().is_some_and(|device| device.is_none()));
        // Nobody listens there anymore.
        port.choose(Some(ID));
        let Ok(UsbEvent::Waiting(ID, reason)) = events.recv() else { panic!("no reason") };
        assert!(!reason.is_empty());
    }
}
