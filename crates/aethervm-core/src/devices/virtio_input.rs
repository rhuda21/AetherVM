use super::ps2::Ps2Keyboard;
use super::usb_mouse::UsbMouse;
use super::virtio_pci::VirtioDevice;
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use crate::wake::Waker;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const EVENT_QUEUE: usize = 0;
const EVENT_SIZE: usize = 8;
/// Events beyond this are dropped until the guest catches up.
const MAX_PENDING_EVENTS: usize = 4096;

// Linux input event types and codes.
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const BTN_LEFT: u16 = 0x110;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_WHEEL: u16 = 8;
const BTN_TOUCH: u16 = 0x14A;
const ABS_MT_SLOT: u16 = 0x2F;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const INPUT_PROP_DIRECT: u16 = 1;
/// Highest finger number
const LAST_SLOT: u32 = Touchscreen::FINGERS as u32 - 1;
/// Highest code of an ordinary keyboard key.
const KEY_LAST: u16 = 248;
/// Shows the recent apps on Android.
const KEY_APPSELECT: u16 = 0x244;

// Configuration space: `select` and `subsel` choose what the 128-byte payload shows.
const CONFIG_PAYLOAD: usize = 8;
const CONFIG_SIZE: usize = CONFIG_PAYLOAD + 128;
const SELECT_NAME: u8 = 0x01;
const SELECT_PROPERTIES: u8 = 0x10;
const SELECT_EVENT_BITS: u8 = 0x11;
const SELECT_AXIS_INFO: u8 = 0x12;

type Pending = Arc<Mutex<VecDeque<[u8; EVENT_SIZE]>>>;

#[derive(Clone)]
struct Sender {
    pending: Pending,
    has_driver: Arc<AtomicBool>,
    waker: Waker,
}

impl Sender {
    /// Sends (type, code, value) events as one update.
    fn send(&self, events: &[(u16, u16, u32)]) {
        let mut pending = self.pending.lock().unwrap();
        if pending.len() + events.len() >= MAX_PENDING_EVENTS {
            return;
        }
        for &(kind, code, value) in events.iter().chain(&[(EV_SYN, 0, 0)]) {
            let mut event = [0u8; EVENT_SIZE];
            event[0..2].copy_from_slice(&kind.to_le_bytes());
            event[2..4].copy_from_slice(&code.to_le_bytes());
            event[4..8].copy_from_slice(&value.to_le_bytes());
            pending.push_back(event);
        }
        drop(pending);
        self.waker.wake();
    }
}

/// Presses keys on the guest's keyboard.
pub struct Keyboard {
    sender: Sender,
    /// The old kind of keyboard, used while the guest has no driver for the other one
    old: Option<Ps2Keyboard>,
}

impl Keyboard {
    /// Reports a key, given as a Linux key code, going down or up.
    pub fn key(&self, code: u16, down: bool) {
        match &self.old {
            Some(old) if !self.sender.has_driver.load(Ordering::Relaxed) => old.key(code, down),
            _ => self.sender.send(&[(EV_KEY, code, down as u32)]),
        }
    }
}

/// Moves the guest's mouse and presses its buttons.
pub struct Mouse {
    sender: Sender,
    /// The kind that every system knows, used while the guest has no driver for the other one
    usb: Option<UsbMouse>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

const MOUSE_BUTTONS: std::ops::RangeInclusive<u16> =
    BTN_LEFT..=BTN_LEFT + MouseButton::Middle as u16;

impl Mouse {
    /// Positions go from 0 to one less than this, from the left or top edge of the screen to the
    /// other one.
    pub const RANGE: u32 = 0x8000;

    fn usb(&self) -> Option<&UsbMouse> {
        self.usb.as_ref().filter(|_| !self.sender.has_driver.load(Ordering::Relaxed))
    }

    pub fn move_to(&self, x: u32, y: u32) {
        match self.usb() {
            Some(usb) => usb.move_to(x, y),
            None => self.sender.send(&[(EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y)]),
        }
    }

    pub fn button(&self, button: MouseButton, down: bool) {
        match self.usb() {
            Some(usb) => usb.button(button as u8, down),
            None => self.sender.send(&[(EV_KEY, BTN_LEFT + button as u16, down as u32)]),
        }
    }

    /// Turns the wheel by this many steps, away from the user if positive.
    pub fn wheel(&self, steps: i32) {
        match self.usb() {
            Some(usb) => usb.wheel(steps),
            None => self.sender.send(&[(EV_REL, REL_WHEEL, steps as u32)]),
        }
    }
}

/// Moves the guest's pointer from where it is. Belongs to the same device as the keyboard.
pub struct Pointer(Sender);

impl Pointer {
    pub fn move_by(&self, x: i32, y: i32) {
        self.0.send(&[(EV_REL, REL_X, x as u32), (EV_REL, REL_Y, y as u32)]);
    }

    pub fn button(&self, button: MouseButton, down: bool) {
        self.0.send(&[(EV_KEY, BTN_LEFT + button as u16, down as u32)]);
    }

    /// Turns the wheel by this many steps, away from the user if positive.
    pub fn wheel(&self, steps: i32) {
        self.0.send(&[(EV_REL, REL_WHEEL, steps as u32)]);
    }
}

/// Touches the guest's screen.
pub struct Touchscreen {
    sender: Sender,
    /// One bit for each finger on the screen
    down: Mutex<u32>,
}

impl Touchscreen {
    /// How many fingers there are. Their numbers start at 0.
    pub const FINGERS: usize = 10;

    pub fn press(&self, finger: usize, x: u32, y: u32) {
        let mut down = self.down.lock().unwrap();
        *down |= 1 << finger;
        self.sender.send(&[
            (EV_ABS, ABS_MT_SLOT, finger as u32),
            (EV_ABS, ABS_MT_TRACKING_ID, finger as u32 + 1),
            (EV_ABS, ABS_MT_POSITION_X, x),
            (EV_ABS, ABS_MT_POSITION_Y, y),
            (EV_KEY, BTN_TOUCH, 1),
        ]);
    }

    pub fn drag(&self, finger: usize, x: u32, y: u32) {
        let _down = self.down.lock().unwrap();
        self.sender.send(&[
            (EV_ABS, ABS_MT_SLOT, finger as u32),
            (EV_ABS, ABS_MT_POSITION_X, x),
            (EV_ABS, ABS_MT_POSITION_Y, y),
        ]);
    }

    pub fn release(&self, finger: usize) {
        let mut down = self.down.lock().unwrap();
        *down &= !(1 << finger);
        self.sender.send(&[
            (EV_ABS, ABS_MT_SLOT, finger as u32),
            (EV_ABS, ABS_MT_TRACKING_ID, u32::MAX),
            (EV_KEY, BTN_TOUCH, (*down != 0) as u32),
        ]);
    }
}

/// virtio-input device: a keyboard, a mouse or a touchscreen.
pub struct VirtioInput {
    name: &'static str,
    /// Whether the user touches the screen itself.
    direct: bool,
    /// Axes that only tell changes
    changes: Vec<u16>,
    keys: Vec<u16>,
    /// Absolute axes with their highest value.
    axes: Vec<(u16, u32)>,
    pending: Pending,
    has_driver: Arc<AtomicBool>,
    config: [u8; CONFIG_SIZE],
}

impl VirtioInput {
    pub fn keyboard(waker: Waker, old: Option<Ps2Keyboard>) -> (Self, Keyboard) {
        let keys = (1..=KEY_LAST).chain([KEY_APPSELECT]);
        let (device, sender) =
            Self::new("Keyboard", keys.collect(), Vec::new(), waker);
        (device, Keyboard { sender, old })
    }

    /// A keyboard with a mouse in one device
    pub fn keyboard_with_pointer(waker: Waker) -> (Self, Keyboard, Pointer) {
        let (mut device, keyboard) = Self::keyboard(waker, None);
        device.keys.extend(MOUSE_BUTTONS);
        device.changes = vec![REL_X, REL_Y, REL_WHEEL];
        let pointer = Pointer(keyboard.sender.clone());
        (device, keyboard, pointer)
    }

    pub fn touchscreen(width: u32, height: u32, waker: Waker) -> (Self, Touchscreen) {
        let axes = vec![
            (ABS_MT_SLOT, LAST_SLOT),
            (ABS_MT_TRACKING_ID, 0xFFFF),
            (ABS_MT_POSITION_X, width - 1),
            (ABS_MT_POSITION_Y, height - 1),
        ];
        let (device, sender) = Self::new("Touchscreen", vec![BTN_TOUCH], axes, waker);
        (Self { direct: true, ..device }, Touchscreen { sender, down: Mutex::default() })
    }

    /// `usb` is moved instead while the guest has no driver for this one.
    pub(crate) fn mouse(waker: Waker, usb: Option<UsbMouse>) -> (Self, Mouse) {
        let keys = MOUSE_BUTTONS.collect();
        let axes = vec![(ABS_X, Mouse::RANGE - 1), (ABS_Y, Mouse::RANGE - 1)];
        let (device, sender) = Self::new("Mouse", keys, axes, waker);
        (Self { changes: vec![REL_WHEEL], ..device }, Mouse { sender, usb })
    }

    fn new(
        name: &'static str,
        keys: Vec<u16>,
        axes: Vec<(u16, u32)>,
        waker: Waker,
    ) -> (Self, Sender) {
        let pending = Pending::default();
        let has_driver = Arc::<AtomicBool>::default();
        let sender =
            Sender { pending: Arc::clone(&pending), has_driver: Arc::clone(&has_driver), waker };
        let device = Self {
            name,
            direct: false,
            changes: Vec::new(),
            keys,
            axes,
            pending,
            has_driver,
            config: [0; CONFIG_SIZE],
        };
        (device, sender)
    }

    fn describe(&self, select: u8, subsel: u8) -> Vec<u8> {
        match (select, subsel as u16) {
            (SELECT_NAME, 0) => self.name.as_bytes().to_vec(),
            (SELECT_PROPERTIES, 0) if self.direct => bitmap([INPUT_PROP_DIRECT]),
            (SELECT_EVENT_BITS, EV_KEY) => bitmap(self.keys.iter().copied()),
            (SELECT_EVENT_BITS, EV_REL) => bitmap(self.changes.iter().copied()),
            (SELECT_EVENT_BITS, EV_ABS) => bitmap(self.axes.iter().map(|axis| axis.0)),
            (SELECT_AXIS_INFO, code) => match self.axes.iter().find(|axis| axis.0 == code) {
                // Minimum, maximum, fuzz, flat, resolution
                Some(&(_, max)) => [0, max, 0, 0, 0].iter().flat_map(|v| v.to_le_bytes()).collect(),
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }
}

fn bitmap(bits: impl IntoIterator<Item = u16>) -> Vec<u8> {
    let mut map = Vec::new();
    for bit in bits {
        let byte = bit as usize / 8;
        if map.len() <= byte {
            map.resize(byte + 1, 0);
        }
        map[byte] |= 1 << (bit % 8);
    }
    map
}

impl VirtioDevice for VirtioInput {
    fn device_type(&self) -> u16 {
        18
    }

    fn pci_class(&self) -> u32 {
        0x09_8000 // Input device
    }

    fn features(&self) -> u64 {
        0
    }

    fn accept_features(&mut self, _features: u64) {
        self.has_driver.store(true, Ordering::Relaxed);
    }

    fn reset(&mut self, _mem: &GuestMemory) {
        self.has_driver.store(false, Ordering::Relaxed);
    }

    fn config(&self) -> &[u8] {
        &self.config
    }

    fn write_config(&mut self, offset: usize, bytes: &[u8]) {
        for (i, &byte) in bytes.iter().enumerate() {
            if offset + i < 2 {
                self.config[offset + i] = byte;
            }
        }
        let payload = self.describe(self.config[0], self.config[1]);
        self.config[2..].fill(0);
        self.config[2] = payload.len() as u8;
        self.config[CONFIG_PAYLOAD..][..payload.len()].copy_from_slice(&payload);
    }

    fn queue_count(&self) -> usize {
        2 // Events, and status such as keyboard LEDs
    }

    fn ready(&self, queue: usize) -> bool {
        queue != EVENT_QUEUE || !self.pending.lock().unwrap().is_empty()
    }

    fn process(
        &mut self,
        queue: usize,
        mem: &GuestMemory,
        _head: u16,
        chain: &[Descriptor],
    ) -> Option<u32> {
        if queue != EVENT_QUEUE {
            return Some(0);
        }
        let buffer =
            chain.iter().find(|d| d.device_writable() && d.len as usize >= EVENT_SIZE);
        let (Some(desc), Some(event)) = (buffer, self.pending.lock().unwrap().pop_front()) else {
            return Some(0);
        };
        mem.write_bytes(desc.addr as usize, &event);
        Some(EVENT_SIZE as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_finger_ends_the_touch() {
        let waker = Waker::new(&Arc::default(), 0);
        let (device, touch) = VirtioInput::touchscreen(720, 1280, waker);
        touch.press(0, 1, 2);
        touch.press(3, 4, 5);
        touch.release(0);
        touch.release(3);
        let events = device.pending.lock().unwrap();
        let values = |code: u16| -> Vec<u32> {
            let wanted = events.iter().filter(|event| event[2..4] == code.to_le_bytes());
            wanted.map(|event| u32::from_le_bytes(event[4..].try_into().unwrap())).collect()
        };
        assert_eq!(values(BTN_TOUCH), [1, 1, 1, 0]);
        assert_eq!(values(ABS_MT_SLOT), [0, 3, 0, 3]);
    }

    #[test]
    fn mouse_describes_itself() {
        let (mut device, mouse) = VirtioInput::mouse(Waker::new(&Arc::default(), 0), None);
        let mut query = |select, subsel| {
            device.write_config(0, &[select, subsel]);
            let size = device.config()[2] as usize;
            device.config()[CONFIG_PAYLOAD..][..size].to_vec()
        };
        // With this property, Linux would take it for a touchscreen.
        assert_eq!(query(SELECT_PROPERTIES, 0), []);
        assert_eq!(query(SELECT_EVENT_BITS, EV_REL as u8), [0, 1]);
        assert_eq!(query(SELECT_EVENT_BITS, EV_KEY as u8)[BTN_LEFT as usize / 8], 0b111);
        mouse.wheel(-1);
        assert_eq!(device.pending.lock().unwrap()[0], [2, 0, 8, 0, 255, 255, 255, 255]);
    }

    #[test]
    fn keyboard_can_have_a_pointer() {
        let waker = Waker::new(&Arc::default(), 0);
        let (mut device, keyboard, pointer) = VirtioInput::keyboard_with_pointer(waker);
        let mut query = |select, subsel| {
            device.write_config(0, &[select, subsel]);
            let size = device.config()[2] as usize;
            device.config()[CONFIG_PAYLOAD..][..size].to_vec()
        };
        assert_eq!(query(SELECT_EVENT_BITS, EV_REL as u8), [0b11, 1]);
        let keys = query(SELECT_EVENT_BITS, EV_KEY as u8);
        assert_eq!((keys[2], keys[BTN_LEFT as usize / 8]), (255, 0b111));
        pointer.move_by(-1, 2);
        keyboard.key(30, true);
        let events = device.pending.lock().unwrap();
        assert_eq!(events[0], [2, 0, 0, 0, 255, 255, 255, 255]);
        assert_eq!(events[1], [2, 0, 1, 0, 2, 0, 0, 0]);
        assert_eq!(events[3], [1, 0, 30, 0, 1, 0, 0, 0]);
    }

    #[test]
    fn touchscreen_describes_itself() {
        let waker = Waker::new(&Arc::default(), 0);
        let (mut device, _touch) = VirtioInput::touchscreen(720, 1280, waker);
        let mut query = |select, subsel| {
            device.write_config(0, &[select]);
            device.write_config(1, &[subsel]);
            let size = device.config()[2] as usize;
            device.config()[CONFIG_PAYLOAD..][..size].to_vec()
        };
        assert_eq!(query(SELECT_NAME, 0), b"Touchscreen");
        assert_eq!(query(SELECT_PROPERTIES, 0), [0b10]);
        let y_axis = query(SELECT_AXIS_INFO, ABS_MT_POSITION_Y as u8);
        assert_eq!((y_axis.len(), &y_axis[4..8]), (20, &1279u32.to_le_bytes()[..]));
        let slots = query(SELECT_AXIS_INFO, ABS_MT_SLOT as u8);
        assert_ne!(slots[0..4], slots[4..8]);
        assert_eq!(query(SELECT_AXIS_INFO, 0), []);
        assert_eq!(query(SELECT_EVENT_BITS, EV_KEY as u8)[0x14A / 8], 1 << (0x14A % 8));
    }
}
