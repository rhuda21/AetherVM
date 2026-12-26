//! Watches a gamepad and reports what it does to the window.

use crate::key_map::past_dead_zone;
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::XboxController::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// A button's position in `key_map::PAD_BUTTONS`, and whether it is down.
pub const WM_PAD_BUTTON: u32 = WM_APP + 3;
/// The left (0) or right (1) stick, and its position. See `decode_stick`. Repeated while the stick
/// is pushed.
pub const WM_PAD_STICK: u32 = WM_APP + 4;

const INTERVAL: Duration = Duration::from_millis(4);
/// Looking for a gamepad that is not there takes Windows a while.
const SEARCH_INTERVAL: Duration = Duration::from_secs(2);
/// How far a trigger has to be pulled, and how far it has to go back
const TRIGGER: (u8, u8) = (100, 60);

/// Windows' bits in the order of `PAD_BUTTONS`. The triggers have none.
const BITS: [u16; 16] = [
    0x0001, 0x0002, 0x0004, 0x0008, 0x0010, 0x0020, 0x0040, 0x0080, 0x0100, 0x0200, 0, 0, 0x1000,
    0x2000, 0x4000, 0x8000,
];
const TRIGGERS: [usize; 2] = [10, 11];

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct State {
    /// One bit for each of `PAD_BUTTONS`
    buttons: u16,
    sticks: [(i16, i16); 2],
}

impl State {
    fn new(pad: &XINPUT_GAMEPAD, before: &Self) -> Self {
        let mut buttons = 0;
        for (i, bit) in BITS.into_iter().enumerate() {
            buttons |= ((pad.wButtons.0 & bit != 0) as u16) << i;
        }
        for (i, trigger) in TRIGGERS.into_iter().zip([pad.bLeftTrigger, pad.bRightTrigger]) {
            let was_down = before.buttons & 1 << i != 0;
            let limit = if was_down { TRIGGER.1 } else { TRIGGER.0 };
            buttons |= ((trigger > limit) as u16) << i;
        }
        let sticks = [(pad.sThumbLX, pad.sThumbLY), (pad.sThumbRX, pad.sThumbRY)];
        Self { buttons, sticks }
    }

    /// The messages that tell of the way from another state to this one.
    fn changes(&self, before: &Self) -> Vec<(u32, usize, isize)> {
        let mut changes = Vec::new();
        for i in 0..BITS.len() {
            let [now, then] = [self, before].map(|state| state.buttons >> i & 1);
            if now != then {
                changes.push((WM_PAD_BUTTON, i, now as isize));
            }
        }
        for (i, (x, y)) in self.sticks.into_iter().enumerate() {
            let position = x as u16 as isize | (y as u16 as isize) << 16;
            let pushed = past_dead_zone(decode_stick(LPARAM(position))).is_some();
            if pushed || (x, y) != before.sticks[i] {
                changes.push((WM_PAD_STICK, i, position));
            }
        }
        changes
    }
}

/// Where a stick is, between -1 and 1. Down is positive, as on the screen.
pub fn decode_stick(lparam: LPARAM) -> (f32, f32) {
    let [x, y] = [lparam.0, lparam.0 >> 16].map(|part| (part as i16 as f32 / 32767.0).max(-1.0));
    (x, -y)
}

/// Reports what the first gamepad does to `window` from now on.
pub fn start(window: isize) {
    thread::spawn(move || {
        let mut before = State::default();
        let mut number = None;
        loop {
            let mut state = XINPUT_STATE::default();
            let mut connected = |i: &u32| unsafe { XInputGetState(*i, &mut state) } == 0;
            number = match number {
                Some(i) => Some(i).filter(&mut connected),
                None => (0..XUSER_MAX_COUNT).find(connected),
            };
            // One that is unplugged lets go of everything.
            let now = number.map_or(State::default(), |_| State::new(&state.Gamepad, &before));
            for (message, what, value) in now.changes(&before) {
                let window = HWND(window as *mut _);
                let _ = unsafe { PostMessageW(window, message, WPARAM(what), LPARAM(value)) };
            }
            before = now;
            thread::sleep(if number.is_some() { INTERVAL } else { SEARCH_INTERVAL });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_reported_once() {
        let mut pad = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_BUTTON_FLAGS(0x1000),
            bRightTrigger: 101,
            sThumbLX: -32768,
            sThumbLY: 32767,
            ..Default::default()
        };
        let first = State::new(&pad, &State::default());
        let changes = first.changes(&State::default());
        assert_eq!(changes[..2], [(WM_PAD_BUTTON, 11, 1), (WM_PAD_BUTTON, 12, 1)]);
        assert_eq!((changes[2].0, changes[2].1, changes.len()), (WM_PAD_STICK, 0, 3));
        assert_eq!(decode_stick(LPARAM(changes[2].2)), (-1.0, -1.0));
        // The stick is reported for as long as it is pushed.
        assert_eq!(first.changes(&first), changes[2..]);
        // A trigger that is just let go a little stays down.
        (pad.sThumbLX, pad.sThumbLY) = (100, 0);
        let first = State { sticks: [(100, 0), (0, 0)], ..first };
        pad.bRightTrigger = 70;
        assert_eq!(State::new(&pad, &first).changes(&first), []);
        pad.bRightTrigger = 10;
        assert_eq!(State::new(&pad, &first).changes(&first), [(WM_PAD_BUTTON, 11, 0)]);
    }
}
