//! A USB mouse that tells where on the screen it points, like a graphics tablet. Every system has
//! a driver for it.

use crate::wake::Waker;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub const REPORT_SIZE: usize = 6;
/// Reports beyond this are dropped until the guest catches up.
const MOST_REPORTS: usize = 64;

const DEVICE: [u8; 18] = [
    18, 1, 0x00, 0x02, 0, 0, 0, 64, // USB 2.0, class told by the interface
    0x09, 0x12, 0x01, 0x00, 0x00, 0x01, // The IDs for tests, version 1.0
    1, 2, 0, 1, // Names of maker and product, no serial number, one configuration
];
/// Buttons, a place from 0 to 0x7FFF in both directions, and a wheel
const REPORT_LAYOUT: [u8; 74] = [
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xFF, 0x7F, 0x35, 0x00, 0x46, 0xFF, 0x7F,
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0x05, 0x01, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x35, 0x00,
    0x45, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xC0, 0xC0,
];
const CONFIGURATION: [u8; 34] = [
    9, 2, 34, 0, 1, 1, 0, 0x80, 50, // One interface, powered by the bus with 100 mA
    9, 4, 0, 0, 1, 3, 0, 0, 0, // Interface for input by people, with one more endpoint
    9, 0x21, 0x11, 0x01, 0, 1, 0x22, REPORT_LAYOUT.len() as u8, 0,
    7, 5, 0x81, 3, REPORT_SIZE as u8, 0, 4, // Tells changes, asked every 4 ms
];

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Report {
    x: u16,
    y: u16,
    buttons: u8,
    wheel: i8,
}

impl Report {
    fn to_bytes(self) -> [u8; REPORT_SIZE] {
        let ([x0, x1], [y0, y1]) = (self.x.to_le_bytes(), self.y.to_le_bytes());
        [self.buttons, x0, x1, y0, y1, self.wheel as u8]
    }
}

#[derive(Default)]
struct State {
    now: Report,
    reports: VecDeque<Report>,
}

/// Moves the mouse and presses its buttons.
pub struct UsbMouse {
    state: Arc<Mutex<State>>,
    waker: Waker,
}

impl UsbMouse {
    /// Changes the mouse's state and queues it.
    fn change(&self, change: impl FnOnce(&mut Report)) {
        let mut state = self.state.lock().unwrap();
        change(&mut state.now);
        let now = state.now;
        state.now.wheel = 0;
        let has_room = state.reports.len() < MOST_REPORTS;
        match state.reports.back_mut() {
            // Only the last place matters.
            Some(last) if last.buttons == now.buttons && last.wheel == 0 => *last = now,
            _ if has_room => state.reports.push_back(now),
            _ => {}
        }
        drop(state);
        self.waker.wake();
    }

    pub fn move_to(&self, x: u32, y: u32) {
        self.change(|report| (report.x, report.y) = (x.min(0x7FFF) as u16, y.min(0x7FFF) as u16));
    }

    /// Button 0 is the left one, 1 the right one and 2 the middle one.
    pub fn button(&self, button: u8, down: bool) {
        self.change(|report| {
            report.buttons = report.buttons & !(1 << button) | (down as u8) << button;
        });
    }

    pub fn wheel(&self, steps: i32) {
        self.change(|report| report.wheel = steps.clamp(-127, 127) as i8);
    }
}

/// The mouse as the USB controller sees it.
#[derive(Default)]
pub struct UsbMouseDevice {
    state: Arc<Mutex<State>>,
    configuration: u8,
}

/// The device does not know a request.
#[derive(Debug, PartialEq)]
pub struct Stall;

/// Anything on a port of the USB controller.
pub trait UsbDevice {
    fn reset(&mut self);
    /// Gives a part of what the device tells about itself.
    fn describe(&self, kind: u8, index: u8) -> Option<Vec<u8>>;
    /// Answers a request that not all devices answer in the same way.
    fn answer(&mut self, setup: [u8; 8]) -> Result<Vec<u8>, Stall>;

    /// Answers a request. `setup` says what it is about.
    fn request(&mut self, setup: [u8; 8]) -> Result<Vec<u8>, Stall> {
        let [kind, request, low, high, _, _, count_low, count_high] = setup;
        let mut answer = match (kind, request) {
            (0x80 | 0x81, 6) => self.describe(high, low).ok_or(Stall)?,
            (0x80 | 0x81 | 0x82, 0) => vec![0, 0], // Status
            (0x00, 5) | (0x00..=0x02, 1 | 3) => Vec::new(),
            _ => self.answer(setup)?,
        };
        answer.truncate(u16::from_le_bytes([count_low, count_high]) as usize);
        Ok(answer)
    }
}

/// Describes a name.
pub fn text(text: &str) -> Vec<u8> {
    let mut bytes = vec![2 + 2 * text.len() as u8, 3];
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    bytes
}

impl UsbMouseDevice {
    /// Returns the handle for the mouse. `waker` has the controller look for new reports.
    pub fn handle(&self, waker: Waker) -> UsbMouse {
        UsbMouse { state: Arc::clone(&self.state), waker }
    }

    pub fn take_report(&mut self) -> Option<[u8; REPORT_SIZE]> {
        self.state.lock().unwrap().reports.pop_front().map(Report::to_bytes)
    }
}

impl UsbDevice for UsbMouseDevice {
    fn reset(&mut self) {
        self.configuration = 0;
        self.state.lock().unwrap().reports.clear();
    }

    fn describe(&self, kind: u8, index: u8) -> Option<Vec<u8>> {
        Some(match (kind, index) {
            (1, _) => DEVICE.to_vec(),
            (2, 0) => CONFIGURATION.to_vec(),
            (3, 0) => vec![4, 3, 0x09, 0x04], // US English
            (3, 1) => text("AetherVM"),
            (3, 2) => text("AetherVM Mouse"),
            (0x21, _) => CONFIGURATION[18..27].to_vec(),
            (0x22, _) => REPORT_LAYOUT.to_vec(),
            _ => return None,
        })
    }

    fn answer(&mut self, setup: [u8; 8]) -> Result<Vec<u8>, Stall> {
        let [kind, request, low, ..] = setup;
        Ok(match (kind, request) {
            (0x80, 8) => vec![self.configuration],
            (0x00, 9) => {
                self.configuration = low;
                Vec::new()
            }
            (0x81, 10) => vec![0], // The interface has no alternatives
            (0x01, 11) => Vec::new(),
            (0xA1, 1) => self.state.lock().unwrap().now.to_bytes().to_vec(),
            (0xA1, 2) => vec![0],
            (0xA1, 3) => vec![1],
            (0x21, 9..=11) => Vec::new(),
            _ => return Err(Stall),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_itself_and_reports_each_click() {
        let mut device = UsbMouseDevice::default();
        assert_eq!(device.request([0x80, 6, 0, 1, 0, 0, 8, 0]).unwrap(), DEVICE[..8]);
        let configuration = device.request([0x80, 6, 0, 2, 0, 0, 255, 0]).unwrap();
        assert_eq!(configuration.len(), configuration[2] as usize);
        assert_eq!(device.request([0x80, 6, 0xEE, 3, 0, 0, 255, 0]), Err(Stall));

        let mouse = device.handle(Waker::new(&Arc::default(), 0));
        mouse.move_to(1, 2);
        mouse.move_to(0x102, 0x9000);
        mouse.button(1, true);
        mouse.button(1, false);
        mouse.wheel(-1);
        let mut take = || device.take_report();
        assert_eq!(take(), Some([0, 2, 1, 0xFF, 0x7F, 0]));
        assert_eq!(take(), Some([2, 2, 1, 0xFF, 0x7F, 0]));
        assert_eq!(take(), Some([0, 2, 1, 0xFF, 0x7F, 0xFF]));
        assert_eq!(take(), None);
    }
}
