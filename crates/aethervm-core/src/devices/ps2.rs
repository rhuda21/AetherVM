//! A PS/2 keyboard and its controller (Intel 8042), for software without a virtio driver, such as
//! the firmware and boot menus.

use crate::wake::Waker;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const COMMAND_PORT: u16 = 0x64;

const STATUS_DATA_WAITS: u8 = 1 << 0;
const STATUS_TESTED: u8 = 1 << 2;
const STATUS_UNLOCKED: u8 = 1 << 4;

// The controller's settings
const INTERRUPT: u8 = 1 << 0;
const KEYBOARD_OFF: u8 = 1 << 4;
const MOUSE_OFF: u8 = 1 << 5;
const TRANSLATE: u8 = 1 << 6;

const ACKNOWLEDGE: u8 = 0xFA;
const MAX_PENDING: usize = 256;

type Pending = Arc<Mutex<VecDeque<u8>>>;

/// Presses keys on the PS/2 keyboard.
#[derive(Clone)]
pub struct Ps2Keyboard {
    pending: Pending,
    waker: Arc<Waker>,
}

impl Ps2Keyboard {
    pub fn new(waker: Waker) -> Self {
        Self { pending: Pending::default(), waker: Arc::new(waker) }
    }

    /// Reports a key, given as a Linux key code, going down or up.
    pub fn key(&self, code: u16, down: bool) {
        let Some((extended, scan_code)) = scan_code(code) else { return };
        let mut pending = self.pending.lock().unwrap();
        if pending.len() + 2 > MAX_PENDING {
            return;
        }
        pending.extend(extended.then_some(0xE0));
        pending.push_back(scan_code | if down { 0 } else { 0x80 });
        drop(pending);
        self.waker.wake();
    }
}

/// The code of a key in the original PC's set, and whether it is one of the keys added later.
fn scan_code(code: u16) -> Option<(bool, u8)> {
    let added = match code {
        1..=83 | 86..=88 => return Some((false, code as u8)),
        96 => 0x1C,  // Enter on the number pad
        97 => 0x1D,  // Right Ctrl
        98 => 0x35,  // Slash on the number pad
        99 => 0x37,  // Print
        100 => 0x38, // Right Alt
        102 => 0x47, // Home
        103 => 0x48, // Up
        104 => 0x49, // Page Up
        105 => 0x4B, // Left
        106 => 0x4D, // Right
        107 => 0x4F, // End
        108 => 0x50, // Down
        109 => 0x51, // Page Down
        110 => 0x52, // Insert
        111 => 0x53, // Delete
        116 => 0x5E, // Power
        125 => 0x5B, // Left Windows key
        126 => 0x5C, // Right Windows key
        127 => 0x5D, // Menu
        _ => return None,
    };
    Some((true, added))
}

pub struct Ps2Controller {
    keys: Pending,
    replies: VecDeque<u8>,
    settings: u8,
    /// Whether the next data byte is for the controller, and the command it belongs to
    command: Option<u8>,
    /// The keyboard's command that waits for its second byte
    keyboard_command: Option<u8>,
}

impl Ps2Controller {
    pub const DATA_PORT: u16 = 0x60;

    pub fn new(keyboard: &Ps2Keyboard) -> Self {
        Self {
            keys: Arc::clone(&keyboard.pending),
            replies: VecDeque::new(),
            settings: MOUSE_OFF | TRANSLATE,
            command: None,
            keyboard_command: None,
        }
    }

    pub fn claims_port(port: u16) -> bool {
        port == Self::DATA_PORT || port == COMMAND_PORT
    }

    fn has_data(&self) -> bool {
        let keys_count = self.settings & KEYBOARD_OFF == 0;
        !self.replies.is_empty() || keys_count && !self.keys.lock().unwrap().is_empty()
    }

    pub fn wants_interrupt(&self) -> bool {
        self.settings & INTERRUPT != 0 && self.has_data()
    }

    pub fn io_read(&mut self, port: u16) -> u8 {
        if port == COMMAND_PORT {
            let waits = if self.has_data() { STATUS_DATA_WAITS } else { 0 };
            return STATUS_UNLOCKED | (self.settings & STATUS_TESTED) | waits;
        }
        if let Some(reply) = self.replies.pop_front() {
            return reply;
        }
        if self.settings & KEYBOARD_OFF != 0 {
            return 0;
        }
        self.keys.lock().unwrap().pop_front().unwrap_or(0)
    }

    pub fn io_write(&mut self, port: u16, val: u8) {
        if port == COMMAND_PORT {
            self.command = None;
            match val {
                0x20 => self.replies.push_back(self.settings),
                0xA7 => self.settings |= MOUSE_OFF,
                0xA8 => self.settings &= !MOUSE_OFF,
                0xAA => {
                    self.settings |= STATUS_TESTED;
                    self.replies.push_back(0x55); // Passed
                }
                0xAB => self.replies.push_back(0), // Keyboard port is fine
                0xAD => self.settings |= KEYBOARD_OFF,
                0xAE => self.settings &= !KEYBOARD_OFF,
                // Settings, output port, and data for or from the mouse, which is missing
                0x60 | 0xD1..=0xD4 => self.command = Some(val),
                _ => {}
            }
            return;
        }
        match self.command.take() {
            Some(0x60) => self.settings = val,
            Some(0xD2) => self.replies.push_back(val),
            Some(_) => {}
            None => self.keyboard_write(val),
        }
    }

    fn keyboard_write(&mut self, val: u8) {
        self.settings &= !KEYBOARD_OFF;
        if let Some(command) = self.keyboard_command.take() {
            self.replies.push_back(ACKNOWLEDGE);
            if command == 0xF0 && val == 0 {
                self.replies.push_back(0x41); // Set 2, translated like everything else
            }
            return;
        }
        match val {
            0xEE => return self.replies.push_back(0xEE), // Echo
            0xED | 0xF0 | 0xF3 => self.keyboard_command = Some(val), // Lights, code set, repeat
            0xFF | 0xF5 | 0xF6 => self.keys.lock().unwrap().clear(),
            _ => {}
        }
        self.replies.push_back(ACKNOWLEDGE);
        match val {
            0xF2 => self.replies.extend([0xAB, 0x41]), // It is a keyboard
            0xFF => self.replies.push_back(0xAA),      // Self-test passed
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA_PORT: u16 = Ps2Controller::DATA_PORT;

    #[test]
    fn keys_arrive_after_the_usual_setup() {
        let keyboard = Ps2Keyboard::new(Waker::new(&Arc::default(), 0));
        let mut controller = Ps2Controller::new(&keyboard);
        assert_eq!(controller.io_read(COMMAND_PORT), STATUS_UNLOCKED);
        controller.io_write(COMMAND_PORT, 0xAD);
        controller.io_write(COMMAND_PORT, 0xAA);
        assert_eq!(controller.io_read(DATA_PORT), 0x55);
        controller.io_write(COMMAND_PORT, 0x60);
        controller.io_write(DATA_PORT, 0x67);
        controller.io_write(DATA_PORT, 0xFF);
        assert_eq!([0; 2].map(|_| controller.io_read(DATA_PORT)), [0xFA, 0xAA]);
        assert!(!controller.wants_interrupt());
        keyboard.key(30, true);
        keyboard.key(103, false);
        keyboard.key(0x244, true); // Does not exist here
        assert!(controller.wants_interrupt());
        assert_eq!([0; 3].map(|_| controller.io_read(DATA_PORT)), [30, 0xE0, 0xC8]);
        assert_eq!(controller.io_read(COMMAND_PORT) & STATUS_DATA_WAITS, 0);
    }
}
