//! Lets keys and gamepads touch places on the screen, for games that know nothing but touches.
//!
//! Each app has its own map, kept in a text file. Places are fractions of the upright picture.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::LPARAM;

// Linux key codes that Android treats as its navigation buttons.
pub const KEY_BACK: u16 = 158;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
/// Pauses the map.
pub const KEY_F9: u16 = 67;

/// Keys beyond the original PC keyboard, with their scan code and Linux code.
const EXTENDED_KEYS: [(u16, u16); 13] = [
    (0x1C, 96),  // Keypad Enter
    (0x1D, 97),  // Right Ctrl
    (0x35, 98),  // Keypad /
    (0x47, 102), // Home
    (0x48, 103), // Up
    (0x49, 104), // Page Up
    (0x4B, 105), // Left
    (0x4D, 106), // Right
    (0x4F, 107), // End
    (0x50, 108), // Down
    (0x51, 109), // Page Down
    (0x52, 110), // Insert
    (0x53, 111), // Delete
];

/// Translates a WM_KEYDOWN or WM_KEYUP parameter to a Linux key code.
pub fn linux_key(lparam: LPARAM) -> Option<u16> {
    let scancode = (lparam.0 >> 16) as u16 & 0xFF;
    let extended = lparam.0 & (1 << 24) != 0;
    if extended {
        return EXTENDED_KEYS.iter().find(|key| key.0 == scancode).map(|key| key.1);
    }
    match scancode {
        0x01 => Some(KEY_BACK),        // Escape
        0x57 => Some(KEY_VOLUMEDOWN),  // F11
        0x58 => Some(KEY_VOLUMEUP),    // F12
        0x02..=0x56 => Some(scancode), // Linux numbers these like the original PC keyboard
        _ => None,
    }
}

/// Translates a key message's parameter to a Linux key code for a PC, on which all keys mean what
/// is written on them.
pub fn pc_key(lparam: LPARAM) -> Option<u16> {
    let scancode = (lparam.0 >> 16) as u16 & 0xFF;
    if lparam.0 & (1 << 24) == 0 {
        // Linux numbers these like the original PC keyboard.
        return (0x01..=0x58).contains(&scancode).then_some(scancode);
    }
    match scancode {
        0x37 => Some(99),  // Print Screen
        0x38 => Some(100), // Right Alt
        0x45 => Some(69),  // Num Lock
        0x5B => Some(125), // Left Windows key
        0x5C => Some(126), // Right Windows key
        0x5D => Some(127), // Menu
        _ => EXTENDED_KEYS.iter().find(|key| key.0 == scancode).map(|key| key.1),
    }
}

/// The scan code of a key, with bit 8 set for the extended ones.
pub fn scan_code(key: u16) -> u16 {
    EXTENDED_KEYS.iter().find(|known| known.1 == key).map_or(key, |known| known.0 | 0x100)
}

/// Whether a key may be mapped. The others have a purpose of their own.
pub fn is_free(key: u16) -> bool {
    ![KEY_BACK, KEY_VOLUMEDOWN, KEY_VOLUMEUP, KEY_F9].contains(&key)
}

/// Something that can be held down: a key with its Linux code, or a button of a gamepad or, while
/// aiming, of the mouse.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Key(u16),
    Pad(u8),
    Mouse(u8),
}

/// A place that is touched while a button is held.
#[derive(Clone, Debug, PartialEq)]
pub struct Tap {
    pub at: (f32, f32),
    pub key: Option<u16>,
    pub pad: Option<u8>,
    /// The left (0) or right (1) button
    pub mouse: Option<u8>,
}

impl Tap {
    fn uses(&self, button: Button) -> bool {
        match button {
            Button::Key(key) => self.key == Some(key),
            Button::Pad(pad) => self.pad == Some(pad),
            Button::Mouse(mouse) => self.mouse == Some(mouse),
        }
    }
}

/// Where the mouse swipes to turn the camera, and the gamepad's right stick unless a stick on the
/// screen has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Aim {
    pub at: (f32, f32),
    /// Starts and ends aiming with the mouse.
    pub key: Option<u16>,
    /// In percent
    pub speed: u16,
}

pub const SPEEDS: std::ops::RangeInclusive<u16> = 20..=500;

/// A stick on the screen, which a finger pushes in any direction.
#[derive(Clone, Debug, PartialEq)]
pub struct Stick {
    pub at: (f32, f32),
    /// How far the finger moves, as a fraction of the picture's shorter side
    pub radius: f32,
    /// For up, left, down and right
    pub keys: [Option<u16>; 4],
    /// The gamepad's left (0) or right (1) stick
    pub pad: Option<u8>,
}

/// Where the arms of a stick point, in the order of its keys.
pub const DIRECTIONS: [(f32, f32); 4] = [(0.0, -1.0), (-1.0, 0.0), (0.0, 1.0), (1.0, 0.0)];
const ARM_NAMES: [&str; 4] = ["up", "left", "down", "right"];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyMap {
    pub taps: Vec<Tap>,
    pub sticks: Vec<Stick>,
    pub aim: Option<Aim>,
}

/// Files have fractions of this.
const WHOLE: f32 = 10_000.0;

impl KeyMap {
    /// Where the map of an app is. `None` if the name is not one of an app.
    pub fn file(folder: &Path, app: &str) -> Option<PathBuf> {
        let valid = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '_';
        // The end keeps names like "nul" from meaning a device.
        (app.contains('.') && app.chars().all(valid)).then(|| folder.join(format!("{app}.keys.txt")))
    }

    /// Whether the gamepad's right stick turns the camera.
    pub fn pad_aims(&self) -> bool {
        self.aim.is_some() && !self.sticks.iter().any(|stick| stick.pad == Some(1))
    }

    pub fn is_empty(&self) -> bool {
        self.taps.is_empty() && self.sticks.is_empty() && self.aim.is_none()
    }

    pub fn load(path: &Path) -> Self {
        Self::parse(&fs::read_to_string(path).unwrap_or_default())
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if self.is_empty() {
            return match fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        // Never leaves half a file behind.
        let partial = path.with_extension("partial");
        fs::write(&partial, self.to_text())?;
        fs::rename(partial, path)
    }

    /// Reads lines like `tap 5000 3000 key 57 pad 0`. Leaves out what makes no sense.
    fn parse(text: &str) -> Self {
        let mut map = Self::default();
        for line in text.lines() {
            let words: Vec<_> = line.split_whitespace().collect();
            let Some((&kind, words)) = words.split_first() else { continue };
            let fraction = |i: usize| {
                let number = words.get(i)?.parse::<u16>().ok()?;
                (number as f32 <= WHOLE).then_some(number as f32 / WHOLE)
            };
            let (Some(x), Some(y)) = (fraction(0), fraction(1)) else { continue };
            let named = |name: &str| {
                let at = words.iter().position(|&word| word == name)?;
                words.get(at + 1)?.parse::<u16>().ok()
            };
            let key = |name: &str| named(name).filter(|&key| is_free(key));
            let pad = |count: u16| named("pad").filter(|&pad| pad < count).map(|pad| pad as u8);
            match (kind, fraction(2)) {
                ("tap", _) => {
                    let pad = pad(PAD_BUTTONS.len() as u16);
                    let mouse = named("mouse").filter(|&button| button < 2).map(|b| b as u8);
                    map.taps.push(Tap { at: (x, y), key: key("key"), pad, mouse });
                }
                ("stick", Some(radius)) => {
                    let keys = ARM_NAMES.map(key);
                    map.sticks.push(Stick { at: (x, y), radius, keys, pad: pad(2) });
                }
                ("aim", _) => {
                    let speed = named("speed").filter(|speed| SPEEDS.contains(speed));
                    let speed = speed.unwrap_or(100);
                    map.aim = Some(Aim { at: (x, y), key: key("key"), speed });
                }
                _ => {}
            }
        }
        map
    }

    fn to_text(&self) -> String {
        let number = |fraction: f32| (fraction * WHOLE).round() as u32;
        let named = |name: &str, value: Option<u16>| {
            value.map_or(String::new(), |value| format!(" {name} {value}"))
        };
        let mut text = String::new();
        for Tap { at, key, pad, mouse } in &self.taps {
            let (key, pad) = (named("key", *key), named("pad", pad.map(u16::from)));
            let mouse = named("mouse", mouse.map(u16::from));
            text += &format!("tap {} {}{key}{pad}{mouse}\n", number(at.0), number(at.1));
        }
        for Stick { at, radius, keys, pad } in &self.sticks {
            let keys: String = (0..4).map(|arm| named(ARM_NAMES[arm], keys[arm])).collect();
            let pad = named("pad", pad.map(u16::from));
            let (x, y, radius) = (number(at.0), number(at.1), number(*radius));
            text += &format!("stick {x} {y} {radius}{keys}{pad}\n");
        }
        if let Some(Aim { at, key, speed }) = &self.aim {
            let (x, y, key) = (number(at.0), number(at.1), named("key", *key));
            text += &format!("aim {x} {y}{key} speed {speed}\n");
        }
        text
    }
}

/// The gamepad's buttons, by the names on the most common one. Files have the positions.
pub const PAD_BUTTONS: [&str; 16] = [
    "↑", "↓", "←", "→", "Menu", "View", "LS", "RS", "LB", "RB", "LT", "RT", "A", "B", "X", "Y",
];

/// What a finger does, in pixels of the upright picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Touch {
    Press(usize, (u32, u32)),
    Drag(usize, (u32, u32)),
    Release(usize),
}

/// The mouse has finger 0.
const FINGERS: std::ops::Range<usize> = 1..10;
/// Gamepad sticks never rest exactly in the middle.
const DEAD_ZONE: f32 = 0.24;
/// How far the finger goes for each step of the mouse at full speed, as a fraction of the picture's
/// shorter side
const AIM_STEP: f32 = 0.5 / 720.0;
/// How far the finger goes per second if the gamepad's stick is pushed all the way, as a fraction
/// of the shorter side
const TURN_SPEED: f32 = 1.5;
/// The gamepad reports more often than this unless something held it up.
const LONGEST_TURN: Duration = Duration::from_millis(50);
/// Aiming keeps this far from the picture's edges, where Android has gestures of its own.
const AIM_MARGIN: f32 = 0.05;
/// How long the finger leaves the screen before it starts again from the middle. Games that look at
/// the fingers once per picture would otherwise see it jump.
const AIM_GAP: Duration = Duration::from_millis(20);
/// Some games measure from the first movement and not from the press. So a finger that drags starts
/// with this part of the way, and goes on after a pause that is longer than a picture.
const FIRST_STEP: f32 = 0.1;
pub const FIRST_STEP_TIME: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Item {
    Tap(usize),
    Stick(usize),
    Aim,
}

/// Turns held buttons into touches.
#[derive(Default)]
pub struct Mapper {
    map: KeyMap,
    held: Vec<Button>,
    /// Between -1 and 1, down is positive
    pad_sticks: [(f32, f32); 2],
    fingers: [Option<(Item, (u32, u32))>; FINGERS.end],
    /// When the fingers were pressed
    pressed: [Option<Instant>; FINGERS.end],
    waiting: bool,
    /// Whether the mouse aims.
    aiming: bool,
    /// When the gamepad last turned the camera, while it does
    turned: Option<Instant>,
    /// Where the finger that aims is, in pixels, if it is on the screen
    aim_at: Option<(f32, f32)>,
    /// How far it still has to go
    aim_rest: (f32, f32),
    aim_lifted: Option<Instant>,
}

impl Mapper {
    pub fn new(map: KeyMap) -> Self {
        Self { map, ..Self::default() }
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Takes a button that goes down or up, unless it means nothing here.
    pub fn button(&mut self, button: Button, down: bool) -> bool {
        let held = self.held.contains(&button);
        if down && !held && self.uses(button) {
            self.held.push(button);
            return true;
        }
        if !down {
            self.held.retain(|&other| other != button);
        }
        held
    }

    /// Learns where a gamepad's stick is on a picture of this size. This has to be repeated while
    /// the stick is pushed, as it turns the camera for the time since the last call.
    pub fn pad_stick(
        &mut self,
        stick: usize,
        position: (f32, f32),
        picture: (u32, u32),
        now: Instant,
    ) {
        self.pad_sticks[stick] = position;
        if stick != 1 || !self.map.pad_aims() {
            return;
        }
        if let Some((x, y)) = past_dead_zone(position) {
            let time = self.turned.map_or(Duration::ZERO, |turned| now.duration_since(turned));
            self.turned = Some(now);
            // Small movements stay precise.
            let speed = TURN_SPEED * f32::hypot(x, y) * time.min(LONGEST_TURN).as_secs_f32();
            self.turn((x * speed, y * speed), picture, now);
        } else if self.turned.take().is_some() && !self.aiming {
            self.lift_aim();
        }
    }

    /// The key that starts and ends aiming
    pub fn aim_key(&self) -> Option<u16> {
        self.map.aim.as_ref()?.key
    }

    pub fn set_aiming(&mut self, aiming: bool) {
        self.aiming = aiming;
        self.lift_aim();
        self.held.retain(|button| !matches!(button, Button::Mouse(_)));
    }

    fn lift_aim(&mut self) {
        self.aim_at = None;
        self.aim_rest = (0.0, 0.0);
        self.aim_lifted = None;
    }

    /// Follows the mouse on a picture of this size.
    pub fn aim(&mut self, by: (i32, i32), picture: (u32, u32), now: Instant) {
        if self.aiming {
            self.turn((by.0 as f32 * AIM_STEP, by.1 as f32 * AIM_STEP), picture, now);
        }
    }

    /// Turns the camera by fractions of the picture's shorter side.
    fn turn(&mut self, by: (f32, f32), (width, height): (u32, u32), now: Instant) {
        let Some(aim) = &self.map.aim else { return };
        let scale = width.min(height) as f32 * aim.speed as f32 / 100.0;
        self.aim_rest.0 += by.0 * scale;
        self.aim_rest.1 += by.1 * scale;
        if self.aim_lifted.is_some_and(|lifted| now.duration_since(lifted) < AIM_GAP) {
            return;
        }
        let limit = |value: f32, size: u32| {
            let size = size as f32;
            value.clamp(size * AIM_MARGIN, size * (1.0 - AIM_MARGIN))
        };
        let middle = (aim.at.0 * width as f32, aim.at.1 * height as f32);
        let from = self.aim_at.unwrap_or(middle);
        let to = (from.0 + self.aim_rest.0, from.1 + self.aim_rest.1);
        let inside = (limit(to.0, width), limit(to.1, height));
        if inside != to && self.aim_at.is_some() {
            self.aim_at = None;
            self.aim_lifted = Some(now);
        } else {
            self.aim_at = Some(inside);
            self.aim_rest = (0.0, 0.0);
        }
    }

    /// Lets go of everything.
    pub fn release_all(&mut self) {
        self.set_aiming(false);
        self.held.clear();
        self.pad_sticks = Default::default();
        self.turned = None;
    }

    fn uses(&self, button: Button) -> bool {
        let arm = |stick: &Stick| matches!(button, Button::Key(key) if stick.keys.contains(&Some(key)));
        self.map.taps.iter().any(|tap| tap.uses(button)) || self.map.sticks.iter().any(arm)
    }

    /// Where a stick is pushed to. `None` if it is let go.
    fn direction(&self, stick: &Stick) -> Option<(f32, f32)> {
        let held = |key: Option<u16>| key.is_some_and(|key| self.held.contains(&Button::Key(key)));
        let mut sum = (0.0, 0.0);
        let mut pushed = false;
        for (key, (x, y)) in stick.keys.into_iter().zip(DIRECTIONS) {
            if held(key) {
                pushed = true;
                sum = (sum.0 + x, sum.1 + y);
            }
        }
        if pushed {
            // Opposite keys hold the stick in the middle.
            let length = f32::hypot(sum.0, sum.1).max(1.0);
            return Some((sum.0 / length, sum.1 / length));
        }
        past_dead_zone(self.pad_sticks[stick.pad? as usize])
    }

    /// Whether a finger still has to go on. `touches` has to be called again after
    /// `FIRST_STEP_TIME`.
    pub fn is_waiting(&self) -> bool {
        self.waiting
    }

    /// Says what the fingers have to do now on a picture of this size.
    pub fn touches(&mut self, (width, height): (u32, u32), now: Instant) -> Vec<Touch> {
        let pixel = |at: (f32, f32), (x, y): (f32, f32)| {
            let limit = |value: f32, size: u32| value.clamp(0.0, (size - 1) as f32) as u32;
            (limit(at.0 * width as f32 + x, width), limit(at.1 * height as f32 + y, height))
        };
        // What should be touched, with the place to start from
        let mut wanted = Vec::new();
        for (i, tap) in self.map.taps.iter().enumerate() {
            if self.held.iter().any(|&button| tap.uses(button)) {
                let at = pixel(tap.at, (0.0, 0.0));
                wanted.push((Item::Tap(i), at, at));
            }
        }
        for (i, stick) in self.map.sticks.iter().enumerate() {
            if let Some((x, y)) = self.direction(stick) {
                let reach = stick.radius * width.min(height) as f32;
                let to = pixel(stick.at, (x * reach, y * reach));
                wanted.push((Item::Stick(i), pixel(stick.at, (0.0, 0.0)), to));
            }
        }

        if let (Some(aim), Some(to)) = (&self.map.aim, self.aim_at) {
            wanted.push((Item::Aim, pixel(aim.at, (0.0, 0.0)), pixel((0.0, 0.0), to)));
        }

        let mut touches = Vec::new();
        for finger in FINGERS {
            if let Some((item, _)) = self.fingers[finger]
                && !wanted.iter().any(|(other, ..)| *other == item)
            {
                self.fingers[finger] = None;
                touches.push(Touch::Release(finger));
            }
        }
        self.waiting = false;
        for (item, from, to) in wanted {
            let is_its = |finger: &usize| self.fingers[*finger].is_some_and(|(it, _)| it == item);
            if let Some(finger) = FINGERS.into_iter().find(is_its) {
                if self.fingers[finger] == Some((item, to)) {
                    continue;
                }
                let pressed = self.pressed[finger];
                if pressed.is_some_and(|pressed| now.duration_since(pressed) < FIRST_STEP_TIME) {
                    self.waiting = true;
                    continue;
                }
                touches.push(Touch::Drag(finger, to));
                self.fingers[finger] = Some((item, to));
            } else if let Some(finger) = FINGERS.into_iter().find(|&f| self.fingers[f].is_none()) {
                touches.push(Touch::Press(finger, from));
                let part = |from: u32, to: u32| {
                    (from as f32 + (to as f32 - from as f32) * FIRST_STEP).round() as u32
                };
                let first = (part(from.0, to.0), part(from.1, to.1));
                if first != from {
                    touches.push(Touch::Drag(finger, first));
                }
                self.waiting |= first != to;
                self.fingers[finger] = Some((item, first));
                self.pressed[finger] = Some(now);
            }
        }
        touches
    }
}

/// Where a gamepad's stick is pushed to. `None` if it rests.
pub fn past_dead_zone((x, y): (f32, f32)) -> Option<(f32, f32)> {
    let length = f32::hypot(x, y);
    // Starts from the middle at the zone's edge, not with a jump.
    let scale = ((length - DEAD_ZONE) / (1.0 - DEAD_ZONE)).min(1.0) / length;
    (length > DEAD_ZONE).then_some((x * scale, y * scale))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (1000, 500);

    fn now() -> Instant {
        Instant::now()
    }

    fn map() -> KeyMap {
        KeyMap {
            taps: vec![
                Tap { at: (0.8, 0.5), key: Some(57), pad: Some(12), mouse: Some(0) },
                Tap { at: (0.9, 0.25), key: Some(18), pad: None, mouse: None },
            ],
            sticks: vec![Stick {
                at: (0.2, 0.6),
                radius: 0.2,
                keys: [Some(17), Some(30), Some(31), Some(32)],
                pad: Some(0),
            }],
            aim: Some(Aim { at: (0.6, 0.5), key: Some(41), speed: 200 }),
        }
    }

    #[test]
    fn saved_maps_come_back() {
        assert_eq!(KeyMap::parse(&map().to_text()), map());
        let text = "tap 1 2 key 158 pad 99\ntap 20000 1\nstick 1 2\nhello\n\ntap x y\n";
        let expected = Tap { at: (0.0001, 0.0002), key: None, pad: None, mouse: None };
        let expected = KeyMap { taps: vec![expected], ..KeyMap::default() };
        assert_eq!(KeyMap::parse(text), expected);
    }

    #[test]
    fn only_apps_have_files() {
        let file = |app| KeyMap::file(Path::new("keys"), app);
        assert_eq!(file("com.a_b.C1"), Some(Path::new("keys").join("com.a_b.C1.keys.txt")));
        for name in ["", "nul", "../a.b", "a.b\\c", "C:a.b"] {
            assert_eq!(file(name), None);
        }
    }

    #[test]
    fn several_buttons_use_several_fingers() {
        let mut mapper = Mapper::new(map());
        assert!(mapper.button(Button::Key(57), true));
        assert_eq!(mapper.touches(SIZE, now()), [Touch::Press(1, (800, 250))]);
        // The gamepad holds the same place.
        assert!(mapper.button(Button::Pad(12), true));
        assert!(mapper.button(Button::Key(18), true));
        assert_eq!(mapper.touches(SIZE, now()), [Touch::Press(2, (900, 125))]);
        assert!(mapper.button(Button::Key(57), false));
        assert_eq!(mapper.touches(SIZE, now()), []);
        mapper.release_all();
        assert_eq!(mapper.touches(SIZE, now()), [Touch::Release(1), Touch::Release(2)]);
        assert!(!mapper.button(Button::Key(18), false));
        assert!(!mapper.button(Button::Key(19), true));
    }

    #[test]
    fn keys_push_the_stick() {
        let mut mapper = Mapper::new(map());
        let start = now();
        let after = |ms| start + Duration::from_millis(ms);
        mapper.button(Button::Key(17), true);
        let first = [Touch::Press(1, (200, 300)), Touch::Drag(1, (200, 290))];
        assert_eq!(mapper.touches(SIZE, start), first);
        assert_eq!(mapper.touches(SIZE, after(19)), []);
        assert!(mapper.is_waiting());
        assert_eq!(mapper.touches(SIZE, after(20)), [Touch::Drag(1, (200, 200))]);
        assert!(!mapper.is_waiting());
        mapper.button(Button::Key(32), true);
        assert_eq!(mapper.touches(SIZE, after(30)), [Touch::Drag(1, (270, 229))]);
        mapper.button(Button::Key(31), true);
        assert_eq!(mapper.touches(SIZE, after(30)), [Touch::Drag(1, (300, 300))]);
        for key in [17, 31, 32] {
            mapper.button(Button::Key(key), false);
        }
        assert_eq!(mapper.touches(SIZE, now()), [Touch::Release(1)]);
    }

    #[test]
    fn a_gamepad_pushes_the_stick() {
        let mut mapper = Mapper::new(map());
        let push = |mapper: &mut Mapper, at| mapper.pad_stick(0, at, SIZE, Instant::now());
        push(&mut mapper, (0.1, 0.1));
        assert_eq!(mapper.touches(SIZE, now()), []);
        push(&mut mapper, (-1.0, 0.0));
        let first = [Touch::Press(1, (200, 300)), Touch::Drag(1, (190, 300))];
        assert_eq!(mapper.touches(SIZE, now()), first);
        let later = now() + FIRST_STEP_TIME;
        assert_eq!(mapper.touches(SIZE, later), [Touch::Drag(1, (100, 300))]);
        push(&mut mapper, (0.0, 0.0));
        assert_eq!(mapper.touches(SIZE, now()), [Touch::Release(1)]);
    }

    #[test]
    fn the_mouse_aims() {
        const SIZE: (u32, u32) = (1440, 720); // One pixel per step
        let mut mapper = Mapper::new(map());
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        mapper.aim((5, 5), SIZE, start);
        assert_eq!(mapper.touches(SIZE, now()), []);

        mapper.set_aiming(true);
        mapper.aim((10, -20), SIZE, start);
        let first = [Touch::Press(1, (864, 360)), Touch::Drag(1, (865, 358))];
        assert_eq!(mapper.touches(SIZE, start), first);
        assert_eq!(mapper.touches(SIZE, after(20)), [Touch::Drag(1, (874, 340))]);
        assert!(mapper.button(Button::Mouse(0), true));
        assert_eq!(mapper.touches(SIZE, now()), [Touch::Press(2, (1152, 360))]);

        // At the edge it lifts and goes on from the middle, without losing any movement.
        mapper.aim((600, 0), SIZE, after(21));
        assert_eq!(mapper.touches(SIZE, now()), [Touch::Release(1)]);
        mapper.aim((-590, 3), SIZE, after(22));
        assert_eq!(mapper.touches(SIZE, now()), []);
        mapper.aim((1, 0), SIZE, after(50));
        let first = [Touch::Press(1, (864, 360)), Touch::Drag(1, (865, 360))];
        assert_eq!(mapper.touches(SIZE, after(50)), first);
        assert_eq!(mapper.touches(SIZE, after(70)), [Touch::Drag(1, (875, 363))]);

        mapper.set_aiming(false);
        assert_eq!(mapper.touches(SIZE, now()), [Touch::Release(1), Touch::Release(2)]);
    }

    #[test]
    fn the_right_stick_turns_the_camera() {
        const SIZE: (u32, u32) = (2000, 1000); // Up to 3 pixels per millisecond
        let mut mapper = Mapper::new(map());
        let start = Instant::now();
        let push = |mapper: &mut Mapper, at, ms| {
            let now = start + Duration::from_millis(ms);
            mapper.pad_stick(1, at, SIZE, now);
            mapper.touches(SIZE, now)
        };
        assert_eq!(push(&mut mapper, (1.0, 0.0), 0), [Touch::Press(1, (1200, 500))]);
        assert_eq!(push(&mut mapper, (1.0, 0.0), 10), []);
        assert_eq!(push(&mut mapper, (1.0, 0.0), 20), [Touch::Drag(1, (1260, 500))]);
        // Halfway turns at a quarter of the speed.
        assert_eq!(push(&mut mapper, (0.0, 0.62), 60), [Touch::Drag(1, (1260, 530))]);
        // Not a jump after a long wait
        assert_eq!(push(&mut mapper, (-1.0, 0.0), 5000), [Touch::Drag(1, (1110, 530))]);
        assert_eq!(push(&mut mapper, (0.1, 0.0), 5010), [Touch::Release(1)]);
        assert_eq!(push(&mut mapper, (0.0, 0.0), 5020), []);

        // The mouse keeps its finger down.
        mapper.set_aiming(true);
        push(&mut mapper, (1.0, 0.0), 6000);
        assert_eq!(push(&mut mapper, (0.0, 0.0), 6010), []);

        // A stick on the screen comes first.
        let mut map = map();
        map.sticks[0].pad = Some(1);
        let mut mapper = Mapper::new(map);
        let touches = push(&mut mapper, (1.0, 0.0), 0);
        assert_eq!(touches, [Touch::Press(1, (400, 600)), Touch::Drag(1, (420, 600))]);
    }

    #[test]
    fn slow_aiming_adds_up() {
        let mut map = map();
        map.aim.as_mut().unwrap().speed = 20;
        let mut mapper = Mapper::new(map);
        mapper.set_aiming(true);
        for _ in 0..55 {
            mapper.aim((1, 0), (1440, 720), Instant::now());
        }
        mapper.touches((1440, 720), now());
        let later = now() + FIRST_STEP_TIME;
        assert_eq!(mapper.touches((1440, 720), later), [Touch::Drag(1, (869, 360))]);
    }

    #[test]
    fn keys_have_scan_codes() {
        for code in [0x1E, 0x39, 0x148, 0x11D] {
            let key = linux_key(LPARAM(code << 16)).unwrap();
            assert_eq!(scan_code(key) as isize, code);
        }
    }
}
