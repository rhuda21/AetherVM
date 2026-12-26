//! Lies over Android's picture and lets the user place keys on it.

use crate::fluent::{self, Align, Canvas, Font, RADIUS, Rect, Theme};
use crate::key_map::{self, Aim, Button, DIRECTIONS, KeyMap, PAD_BUTTONS, SPEEDS, Stick, Tap};
use std::cell::RefCell;
use std::path::PathBuf;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Result, w};

/// Sent to the owner when a map was saved.
pub const WM_KEYS_SAVED: u32 = WM_APP + 6;

// In units of 1/96 inch
const TAP: f32 = 40.0;
const ARM: f32 = 32.0;
const HANDLE: f32 = 18.0;
const SMALLEST_RADIUS: f32 = 40.0;
/// The mouse may move this far during a click.
const CLICK: f32 = 4.0;
const PANEL: (f32, f32) = (344.0, 100.0);
/// A new stick
const STICK: ((f32, f32), f32) = ((0.22, 0.72), 0.15);
const WASD: [u16; 4] = [17, 30, 31, 32];
/// Where new aiming swipes, the key left of 1 that starts it, and where the left button fires
const AIM: ((f32, f32), u16, (f32, f32)) = ((0.65, 0.4), 41, (0.85, 0.7));
const SPEED_STEP: u16 = 20;

const MOUSE_BUTTONS: [&str; 2] = ["Left click", "Right click"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Tap(usize),
    Stick(usize),
    /// An arm of a stick, with its direction
    Arm(usize, usize),
    Aim,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Part(Part),
    /// Changes a stick's size.
    Handle(usize),
    Remove,
    Panel,
    AddStick,
    AddAim,
    /// Lets a button of the mouse press what is selected.
    Mouse(u8),
    Slower,
    Faster,
    Done,
    Cancel,
    Save,
    /// The bare picture
    Picture,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Nothing,
    Close,
    Save,
}

struct Drag {
    target: Target,
    from: (f32, f32),
    /// From the mouse to the middle of what is dragged
    offset: (f32, f32),
    moved: bool,
}

/// The editor's contents, independent of Windows.
struct Page {
    app: String,
    map: KeyMap,
    size: (f32, f32),
    /// The panel's upper left corner
    panel: (f32, f32),
    selected: Option<Part>,
    hovered: Option<Target>,
    drag: Option<Drag>,
    key_name: fn(u16) -> String,
}

impl Page {
    fn new(app: String, map: KeyMap, size: (f32, f32), key_name: fn(u16) -> String) -> Self {
        let panel = ((size.0 - PANEL.0) / 2.0, 12.0);
        Self { app, map, size, panel, selected: None, hovered: None, drag: None, key_name }
    }

    fn resize(&mut self, size: (f32, f32)) {
        self.size = size;
        self.panel = self.keep_panel_inside(self.panel);
    }

    fn keep_panel_inside(&self, (x, y): (f32, f32)) -> (f32, f32) {
        let [right, bottom] = [self.size.0 - PANEL.0, self.size.1 - PANEL.1].map(|v| v.max(0.0));
        (x.clamp(0.0, right), y.clamp(0.0, bottom))
    }

    fn to_window(&self, at: (f32, f32)) -> (f32, f32) {
        (at.0 * self.size.0, at.1 * self.size.1)
    }

    fn to_picture(&self, point: (f32, f32)) -> (f32, f32) {
        ((point.0 / self.size.0).clamp(0.0, 1.0), (point.1 / self.size.1).clamp(0.0, 1.0))
    }

    fn shorter_side(&self) -> f32 {
        self.size.0.min(self.size.1)
    }

    fn middle(&self, part: Part) -> (f32, f32) {
        match part {
            Part::Tap(i) => self.to_window(self.map.taps[i].at),
            Part::Stick(i) => self.to_window(self.map.sticks[i].at),
            Part::Arm(i, arm) => {
                let ((x, y), (dx, dy)) = (self.middle(Part::Stick(i)), DIRECTIONS[arm]);
                let radius = self.radius(i);
                (x + dx * radius, y + dy * radius)
            }
            Part::Aim => self.to_window(self.map.aim.as_ref().map_or((0.0, 0.0), |aim| aim.at)),
        }
    }

    fn radius(&self, stick: usize) -> f32 {
        self.map.sticks[stick].radius * self.shorter_side()
    }

    fn label(&self, part: Part) -> String {
        let key = |key: Option<u16>| key.map(self.key_name);
        match part {
            Part::Tap(i) => {
                let tap = &self.map.taps[i];
                let pad = tap.pad.map(|pad| PAD_BUTTONS[pad as usize].to_string());
                let mouse = tap.mouse.map(|button| MOUSE_BUTTONS[button as usize].to_string());
                let names: Vec<_> = [mouse, key(tap.key), pad].into_iter().flatten().collect();
                if names.is_empty() { "?".into() } else { names.join(" | ") }
            }
            Part::Aim => {
                let name = key(self.map.aim.as_ref().and_then(|aim| aim.key));
                let pad = self.map.pad_aims().then(|| "R".to_string());
                let names: Vec<_> = [name, pad].into_iter().flatten().collect();
                format!("Aim {}", if names.is_empty() { "?".into() } else { names.join(" | ") })
            }
            Part::Arm(i, arm) => key(self.map.sticks[i].keys[arm]).unwrap_or("?".into()),
            Part::Stick(i) => match self.map.sticks[i].pad {
                Some(0) => "L".into(),
                Some(_) => "R".into(),
                None => String::new(),
            },
        }
    }

    fn area(&self, part: Part) -> Rect {
        let height = if matches!(part, Part::Tap(_) | Part::Aim) { TAP } else { ARM };
        // Long names need room.
        let width = (self.label(part).chars().count() as f32 * 8.0 + 16.0).max(height);
        around(self.middle(part), width, height)
    }

    fn handle(&self, stick: usize) -> Rect {
        let ((x, y), radius) = (self.middle(Part::Stick(stick)), self.radius(stick));
        let diagonal = radius * std::f32::consts::FRAC_1_SQRT_2;
        around((x + diagonal, y + diagonal), HANDLE, HANDLE)
    }

    /// The button that removes what is selected
    fn remove_area(&self) -> Option<Rect> {
        let (x, y) = match self.selected? {
            part @ (Part::Tap(_) | Part::Aim) => {
                let area = self.area(part);
                (area.right() + 6.0, area.y)
            }
            Part::Stick(i) | Part::Arm(i, _) => {
                let ((x, y), radius) = (self.middle(Part::Stick(i)), self.radius(i));
                let diagonal = radius * std::f32::consts::FRAC_1_SQRT_2;
                (x + diagonal, y - diagonal)
            }
        };
        let inside = |v: f32, size: f32| v.clamp(12.0, (size - 12.0).max(12.0));
        Some(around((inside(x, self.size.0), inside(y, self.size.1)), 24.0, 24.0))
    }

    fn panel_area(&self) -> Rect {
        Rect::new(self.panel.0, self.panel.1, PANEL.0, PANEL.1)
    }

    /// The panel's buttons with their column. They depend on what is selected.
    fn buttons(&self) -> Vec<(Target, usize, &'static str)> {
        match self.selected {
            Some(Part::Tap(_)) if self.map.aim.is_some() => vec![
                (Target::Mouse(0), 0, MOUSE_BUTTONS[0]),
                (Target::Mouse(1), 1, MOUSE_BUTTONS[1]),
                (Target::Done, 3, "Done"),
            ],
            Some(Part::Aim) => vec![
                (Target::Slower, 0, "Slower"),
                (Target::Faster, 1, "Faster"),
                (Target::Done, 3, "Done"),
            ],
            _ => vec![
                (Target::AddStick, 0, "Add stick"),
                (Target::AddAim, 1, "Add aim"),
                (Target::Cancel, 2, "Cancel"),
                (Target::Save, 3, "Save"),
            ],
        }
    }

    fn button_area(&self, column: usize) -> Rect {
        let x = self.panel.0 + 12.0 + column as f32 * 81.0;
        Rect::new(x, self.panel.1 + PANEL.1 - 44.0, 77.0, 32.0)
    }

    fn parts(&self) -> impl DoubleEndedIterator<Item = Part> + use<> {
        let sticks = (0..self.map.sticks.len())
            .flat_map(|i| std::iter::once(Part::Stick(i)).chain((0..4).map(move |a| Part::Arm(i, a))));
        let aim = self.map.aim.iter().map(|_| Part::Aim);
        let taps = (0..self.map.taps.len()).map(Part::Tap);
        sticks.chain(aim).chain(taps).collect::<Vec<_>>().into_iter()
    }

    fn target_at(&self, point: (f32, f32)) -> Target {
        let mut buttons = self.buttons().into_iter();
        if let Some(button) = buttons.find(|button| self.button_area(button.1).contains(point)) {
            return button.0;
        }
        if self.panel_area().contains(point) {
            return Target::Panel;
        }
        if self.remove_area().is_some_and(|area| area.contains(point)) {
            return Target::Remove;
        }
        let handles = (0..self.map.sticks.len()).rev();
        if let Some(i) = handles.into_iter().find(|&i| self.handle(i).grow(4.0).contains(point)) {
            return Target::Handle(i);
        }
        // The last ones are on top.
        if let Some(part) = self.parts().rev().find(|&part| self.area(part).contains(point)) {
            return Target::Part(part);
        }
        let inside = |&i: &usize| distance(self.middle(Part::Stick(i)), point) < self.radius(i);
        match (0..self.map.sticks.len()).rev().find(inside) {
            Some(i) => Target::Part(Part::Stick(i)),
            None => Target::Picture,
        }
    }

    fn press(&mut self, point: (f32, f32)) {
        let target = self.target_at(point);
        let middle = match target {
            Target::Part(Part::Arm(i, _)) => self.middle(Part::Stick(i)),
            Target::Part(part) => self.middle(part),
            Target::Panel => self.panel,
            _ => point,
        };
        let offset = (middle.0 - point.0, middle.1 - point.1);
        self.drag = Some(Drag { target, from: point, offset, moved: false });
    }

    fn move_mouse(&mut self, point: (f32, f32)) {
        self.hovered = Some(self.target_at(point));
        let Some(drag) = &mut self.drag else { return };
        drag.moved |= distance(drag.from, point) > CLICK;
        if !drag.moved {
            return;
        }
        let to = (point.0 + drag.offset.0, point.1 + drag.offset.1);
        match drag.target {
            Target::Part(Part::Tap(i)) => self.map.taps[i].at = self.to_picture(to),
            Target::Part(Part::Stick(i) | Part::Arm(i, _)) => {
                self.map.sticks[i].at = self.to_picture(to);
            }
            Target::Part(Part::Aim) => {
                let at = self.to_picture(to);
                self.map.aim.iter_mut().for_each(|aim| aim.at = at);
            }
            Target::Handle(i) => {
                let radius = distance(self.middle(Part::Stick(i)), point).max(SMALLEST_RADIUS);
                self.map.sticks[i].radius = (radius / self.shorter_side()).min(0.5);
            }
            Target::Panel => self.panel = self.keep_panel_inside(to),
            _ => {}
        }
    }

    fn release(&mut self, point: (f32, f32)) -> Outcome {
        self.move_mouse(point);
        let Some(Drag { target, moved: false, .. }) = self.drag.take() else {
            return Outcome::Nothing;
        };
        match target {
            Target::Part(part) => self.selected = Some(part),
            Target::Handle(i) => self.selected = Some(Part::Stick(i)),
            Target::Panel => {}
            Target::Picture if self.selected.is_some() => self.selected = None,
            Target::Picture => {
                let at = self.to_picture(point);
                self.map.taps.push(Tap { at, key: None, pad: None, mouse: None });
                self.selected = Some(Part::Tap(self.map.taps.len() - 1));
            }
            Target::Remove => match self.selected.take() {
                Some(Part::Tap(i)) => drop(self.map.taps.remove(i)),
                Some(Part::Stick(i) | Part::Arm(i, _)) => drop(self.map.sticks.remove(i)),
                Some(Part::Aim) => {
                    self.map.aim = None;
                    // The mouse has no buttons without it.
                    self.map.taps.iter_mut().for_each(|tap| tap.mouse = None);
                }
                None => {}
            },
            Target::AddStick => self.add_stick(),
            Target::AddAim => self.add_aim(),
            Target::Mouse(button) => self.assign(Button::Mouse(button)),
            Target::Slower => self.change_speed(|speed| speed.saturating_sub(SPEED_STEP)),
            Target::Faster => self.change_speed(|speed| speed + SPEED_STEP),
            Target::Done => self.selected = None,
            Target::Cancel => return Outcome::Close,
            Target::Save => return self.finish(),
        }
        self.hovered = Some(self.target_at(point));
        Outcome::Nothing
    }

    fn is_used(&self, key: u16) -> bool {
        self.map.taps.iter().any(|tap| tap.key == Some(key))
            || self.map.sticks.iter().any(|stick| stick.keys.contains(&Some(key)))
            || self.map.aim.as_ref().is_some_and(|aim| aim.key == Some(key))
    }

    fn change_speed(&mut self, change: impl Fn(u16) -> u16) {
        if let Some(aim) = &mut self.map.aim {
            aim.speed = change(aim.speed).clamp(*SPEEDS.start(), *SPEEDS.end());
        }
    }

    /// There is only one mouse, so this selects the aiming that is there already.
    fn add_aim(&mut self) {
        if self.map.aim.is_none() {
            let (at, key, fire) = AIM;
            let key = (!self.is_used(key)).then_some(key);
            self.map.aim = Some(Aim { at, key, speed: 100 });
            self.map.taps.push(Tap { at: fire, key: None, pad: None, mouse: Some(0) });
        }
        self.selected = Some(Part::Aim);
    }

    fn add_stick(&mut self) {
        let keys = WASD.map(|key| (!self.is_used(key)).then_some(key));
        // Aiming keeps the right one.
        let free = |&pad: &u8| !self.map.sticks.iter().any(|stick| stick.pad == Some(pad));
        let pad = (0..if self.map.aim.is_some() { 1 } else { 2 }).find(free);
        self.map.sticks.push(Stick { at: STICK.0, radius: STICK.1, keys, pad });
        self.selected = Some(Part::Stick(self.map.sticks.len() - 1));
    }

    /// Drops what no button belongs to.
    fn finish(&mut self) -> Outcome {
        self.selected = None;
        self.map.taps.retain(|tap| tap.key.is_some() || tap.pad.is_some() || tap.mouse.is_some());
        let pad_aims = self.map.pad_aims();
        self.map.aim.take_if(|aim| aim.key.is_none() && !pad_aims);
        self.map.sticks.retain(|stick| stick.pad.is_some() || stick.keys != [None; 4]);
        Outcome::Save
    }

    fn cancel(&mut self) -> Outcome {
        if self.selected.take().is_some() { Outcome::Nothing } else { Outcome::Close }
    }

    /// Gives a button to what is selected, and takes it from everything else.
    fn assign(&mut self, button: Button) {
        let map = &mut self.map;
        match (button, self.selected) {
            (Button::Key(key), Some(part @ (Part::Tap(_) | Part::Arm(..) | Part::Aim))) => {
                let of_taps = map.taps.iter_mut().map(|tap| &mut tap.key);
                let of_sticks = map.sticks.iter_mut().flat_map(|stick| &mut stick.keys);
                let of_aim = map.aim.iter_mut().map(|aim| &mut aim.key);
                of_taps.chain(of_sticks).chain(of_aim).filter(|other| **other == Some(key)).for_each(|k| *k = None);
                match part {
                    Part::Tap(i) => map.taps[i].key = Some(key),
                    Part::Arm(i, arm) => {
                        map.sticks[i].keys[arm] = Some(key);
                        // On to the next arm that has none
                        let next = map.sticks[i].keys.iter().position(Option::is_none);
                        self.selected = Some(Part::Arm(i, next.unwrap_or(arm)));
                    }
                    Part::Aim => map.aim.iter_mut().for_each(|aim| aim.key = Some(key)),
                    Part::Stick(_) => {}
                }
            }
            (Button::Pad(pad), Some(Part::Tap(i))) => {
                let others = map.taps.iter_mut().filter(|tap| tap.pad == Some(pad));
                others.for_each(|tap| tap.pad = None);
                map.taps[i].pad = Some(pad);
            }
            (Button::Mouse(button), Some(Part::Tap(i))) => {
                let others = map.taps.iter_mut().filter(|tap| tap.mouse == Some(button));
                others.for_each(|tap| tap.mouse = None);
                map.taps[i].mouse = Some(button);
            }
            _ => {}
        }
    }

    fn assign_stick(&mut self, pad: u8) {
        if self.selected == Some(Part::Aim) && pad == 1 {
            // Belongs to aiming as soon as no other stick has it
            let others = self.map.sticks.iter_mut().filter(|stick| stick.pad == Some(pad));
            others.for_each(|stick| stick.pad = None);
        }
        if let Some(Part::Stick(i) | Part::Arm(i, _)) = self.selected {
            let others = self.map.sticks.iter_mut().filter(|stick| stick.pad == Some(pad));
            others.for_each(|stick| stick.pad = None);
            self.map.sticks[i].pad = Some(pad);
        }
    }

    fn hint(&self) -> String {
        let hint = match self.selected {
            None => "Click where a key should press. Drag to move.",
            Some(Part::Tap(_)) => "Now press a key or a gamepad button",
            Some(Part::Arm(_, arm)) => {
                ["Press the key for up", "Press the key for left", "Press the key for down", "Press the key for right"][arm]
            }
            Some(Part::Stick(_)) => "Click an arm to change its key",
            Some(Part::Aim) => {
                let speed = self.map.aim.as_ref().map_or(0, |aim| aim.speed);
                return format!("Press the key that starts it. Speed {speed}%");
            }
        };
        hint.into()
    }

    fn draw(&self, canvas: &Canvas, theme: &Theme) {
        let picture = Rect::new(0.0, 0.0, self.size.0, self.size.1);
        canvas.fill(picture, 0.0, 0x7000_0000);
        for i in 0..self.map.sticks.len() {
            let (middle, radius) = (self.middle(Part::Stick(i)), self.radius(i));
            let ring = around(middle, radius * 2.0, radius * 2.0);
            canvas.fill(ring, radius, 0x40FF_FFFF);
            canvas.outline(ring, radius, 2.0, 0xC0FF_FFFF);
            let handle = self.handle(i);
            canvas.fill(handle, HANDLE / 2.0, 0xFFFF_FFFF);
            canvas.outline(handle, HANDLE / 2.0, 2.0, 0xFF20_2020);
        }
        for part in self.parts() {
            let area = self.area(part);
            let selected = self.selected == Some(part);
            let hovered = self.hovered == Some(Target::Part(part));
            let (fill, text) = match () {
                _ if selected => (theme.accent, theme.on_accent),
                _ if hovered => (0xFF50_5050, 0xFFFF_FFFF),
                _ => (0xE020_2020, 0xFFFF_FFFF),
            };
            canvas.fill(area, area.height / 2.0, fill);
            canvas.outline(area, area.height / 2.0, 1.5, 0xE0FF_FFFF);
            canvas.text(&self.label(part), area, Font::Body, Align::Centre, text);
        }
        if let Some(area) = self.remove_area() {
            canvas.fill(area, 12.0, 0xFFC4_2B1C);
            canvas.icon('\u{E711}', area, Font::SmallIcon, 0xFFFF_FFFF);
        }
        self.draw_panel(canvas, theme);
    }

    fn draw_panel(&self, canvas: &Canvas, theme: &Theme) {
        let panel = self.panel_area();
        canvas.fill(panel, 8.0, theme.flyout);
        canvas.outline(panel, 8.0, 1.0, theme.control_edge);
        let line = Rect::new(panel.x + 12.0, panel.y + 8.0, panel.width - 24.0, 20.0);
        canvas.text(&self.hint(), line, Font::Body, Align::Left, theme.text);
        let line = Rect { y: panel.y + 30.0, height: 16.0, ..line };
        let about = format!("For {}", self.app);
        canvas.text(&about, line, Font::Caption, Align::Left, theme.text_secondary);
        for (target, column, text) in self.buttons() {
            let area = self.button_area(column);
            let hovered = self.hovered == Some(target);
            let colour = if matches!(target, Target::Save | Target::Done) {
                let opacity = if hovered { 0xE6 } else { 0xFF };
                canvas.fill(area, RADIUS, theme.accent & 0x00FF_FFFF | opacity << 24);
                theme.on_accent
            } else {
                canvas.fill(area, RADIUS, if hovered { theme.control_hovered } else { theme.control });
                canvas.outline(area, RADIUS, 1.0, theme.control_edge);
                theme.text
            };
            canvas.text(text, area, Font::Body, Align::Centre, colour);
        }
    }
}

fn around((x, y): (f32, f32), width: f32, height: f32) -> Rect {
    Rect::new(x - width / 2.0, y - height / 2.0, width, height)
}

fn distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    f32::hypot(a.0 - b.0, a.1 - b.1)
}

/// What is written on a key of the user's keyboard.
fn key_name(key: u16) -> String {
    let arrow = match key {
        103 => "↑",
        105 => "←",
        106 => "→",
        108 => "↓",
        _ => "",
    };
    if !arrow.is_empty() {
        return arrow.into();
    }
    let mut name = [0; 32];
    // The layout of WM_KEYDOWN's parameter, where bit 24 follows the scan code
    let length = unsafe { GetKeyNameTextW((key_map::scan_code(key) as i32) << 16, &mut name) };
    match length {
        1.. => {
            let name = String::from_utf16_lossy(&name[..length as usize]);
            // Most layouts shout.
            let mut letters = name.chars();
            let first = letters.next().unwrap_or_default();
            format!("{first}{}", letters.as_str().to_lowercase())
        }
        _ => format!("Key {key}"),
    }
}

struct State {
    window: HWND,
    owner: HWND,
    page: Page,
    path: PathBuf,
    canvas: Option<Canvas>,
}

thread_local! {
    // Used by the window's thread only.
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Shows the map stored at `path` over `area` of the screen, and lets the user change it.
pub fn open(owner: HWND, app: String, path: PathBuf, area: RECT) -> Result<()> {
    if let Some(window) = window() {
        let _ = unsafe { SetForegroundWindow(window) };
        return Ok(());
    }
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(editor_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("AetherVM keys"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AetherVM keys"),
            w!("AetherVM keys"),
            WS_POPUP,
            area.left,
            area.top,
            area.right - area.left,
            area.bottom - area.top,
            owner,
            None,
            instance,
            None,
        )?;
        fluent::make_transparent(window);
        let page = Page::new(app, KeyMap::load(&path), client_size(window), key_name);
        STATE.set(Some(State { window, owner, page, path, canvas: None }));
        let _ = ShowWindow(window, SW_SHOW);
        Ok(())
    }
}

/// The editor's window, if it is open.
pub fn window() -> Option<HWND> {
    STATE.with_borrow(|state| state.as_ref().map(|state| state.window))
}

/// Keeps the editor over the picture, which is at `area` of the screen now.
pub fn follow(area: RECT) {
    if let Some(window) = window() {
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = unsafe { SetWindowPos(window, None, area.left, area.top, width, height, flags) };
    }
}

/// Learns that a button of the gamepad went down.
pub fn press_pad(button: u8) {
    with_page(|page| page.assign(Button::Pad(button)));
}

/// Learns where a stick of the gamepad is.
pub fn push_pad_stick(stick: u8, position: (f32, f32)) {
    if distance(position, (0.0, 0.0)) > 0.7 {
        with_page(|page| page.assign_stick(stick));
    }
}

fn client_size(window: HWND) -> (f32, f32) {
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(window, &mut client);
        let scale = 96.0 / GetDpiForWindow(window) as f32;
        ((client.right as f32 * scale).max(1.0), (client.bottom as f32 * scale).max(1.0))
    }
}

/// Lets `change` work on the page, and draws it again.
fn with_page<T>(change: impl FnOnce(&mut Page) -> T) -> Option<T> {
    STATE.with_borrow_mut(|state| {
        let state = state.as_mut()?;
        let _ = unsafe { InvalidateRect(state.window, None, false) };
        Some(change(&mut state.page))
    })
}

/// Must not be called while the state is borrowed, as this sends messages to the window.
fn carry_out(window: HWND, outcome: Option<Outcome>) {
    match outcome {
        None | Some(Outcome::Nothing) => return,
        Some(Outcome::Close) => {}
        Some(Outcome::Save) => {
            let result = STATE.with_borrow(|state| {
                state.as_ref().map(|state| (state.page.map.save(&state.path), state.owner))
            });
            match result {
                Some((Ok(()), owner)) => {
                    let _ = unsafe { PostMessageW(owner, WM_KEYS_SAVED, WPARAM(0), LPARAM(0)) };
                }
                Some((Err(e), _)) => {
                    let text = HSTRING::from(format!("The keys cannot be saved: {e}"));
                    unsafe { MessageBoxW(window, &text, w!("AetherVM"), MB_OK | MB_ICONWARNING) };
                    return;
                }
                None => return,
            }
        }
    }
    let _ = unsafe { DestroyWindow(window) };
}

extern "system" fn editor_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let point = || {
        let scale = 96.0 / unsafe { GetDpiForWindow(window) } as f32;
        (l.0 as i16 as f32 * scale, (l.0 >> 16) as i16 as f32 * scale)
    };
    unsafe {
        match message {
            WM_PAINT => STATE.with_borrow_mut(|state| {
                let Some(state) = state else { return };
                let theme = Theme::current();
                fluent::paint(window, &mut state.canvas, None, |canvas| {
                    state.page.draw(canvas, &theme)
                });
            }),
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_SIZE => {
                let size = client_size(window);
                with_page(|page| page.resize(size));
            }
            WM_MOUSEMOVE => {
                with_page(|page| page.move_mouse(point()));
            }
            WM_LBUTTONDOWN => {
                SetCapture(window);
                with_page(|page| page.press(point()));
            }
            WM_LBUTTONUP => {
                let outcome = with_page(|page| page.release(point()));
                let _ = ReleaseCapture();
                carry_out(window, outcome);
            }
            WM_CAPTURECHANGED => {
                with_page(|page| page.drag = None);
            }
            WM_KEYDOWN if w.0 == VK_ESCAPE.0 as usize => {
                carry_out(window, with_page(Page::cancel));
            }
            WM_KEYDOWN => {
                let repeated = l.0 & (1 << 30) != 0;
                let key = key_map::linux_key(l).filter(|&key| key_map::is_free(key) && !repeated);
                if let Some(key) = key {
                    with_page(|page| page.assign(Button::Key(key)));
                }
            }
            WM_CLOSE => carry_out(window, Some(Outcome::Close)),
            WM_DESTROY => STATE.set(None),
            _ => return DefWindowProcW(window, message, w, l),
        }
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> Page {
        Page::new("com.example".into(), KeyMap::default(), (400.0, 800.0), |key| key.to_string())
    }

    fn click(page: &mut Page, point: (f32, f32)) -> Outcome {
        page.press(point);
        page.release(point)
    }

    fn drag(page: &mut Page, from: (f32, f32), to: (f32, f32)) {
        page.press(from);
        page.move_mouse(to);
        assert_eq!(page.release(to), Outcome::Nothing);
    }

    fn click_button(page: &mut Page, target: Target) -> Outcome {
        let button = page.buttons().into_iter().find(|button| button.0 == target).unwrap();
        let area = page.button_area(button.1);
        click(page, (area.x + 5.0, area.y + 5.0))
    }

    #[test]
    fn clicks_place_keys() {
        let mut page = page();
        click(&mut page, (100.0, 400.0));
        page.assign(Button::Key(57));
        page.assign(Button::Pad(12));
        assert_eq!(page.label(Part::Tap(0)), "57 | A");
        click(&mut page, (300.0, 200.0)); // Only ends the selection
        click(&mut page, (300.0, 200.0));
        page.assign(Button::Key(57)); // Moves here
        drag(&mut page, (302.0, 202.0), (202.0, 602.0));
        let tap = |at, key, pad| Tap { at, key, pad, mouse: None };
        let expected = [tap((0.25, 0.5), None, Some(12)), tap((0.5, 0.75), Some(57), None)];
        assert_eq!(page.map.taps, expected);

        click(&mut page, (100.0, 400.0));
        let area = page.remove_area().unwrap();
        click(&mut page, (area.x + 12.0, area.y + 12.0));
        assert_eq!(page.map.taps, expected[1..]);
        page.cancel();
        click(&mut page, (50.0, 500.0));
        assert_eq!(page.map.taps.len(), 2);
        // One without a button is not kept.
        assert_eq!(click_button(&mut page, Target::Save), Outcome::Save);
        assert_eq!(page.map.taps, expected[1..]);
    }

    #[test]
    fn sticks_can_be_changed() {
        let mut page = page();
        click_button(&mut page, Target::AddStick);
        assert_eq!((page.map.sticks[0].keys, page.map.sticks[0].pad), (WASD.map(Some), Some(0)));
        let up = page.middle(Part::Arm(0, 0));
        click(&mut page, up);
        page.assign(Button::Key(103));
        page.assign_stick(1);
        assert_eq!((page.map.sticks[0].keys[0], page.map.sticks[0].pad), (Some(103), Some(1)));

        let (x, y) = page.middle(Part::Stick(0));
        drag(&mut page, (x, y), (200.0, 400.0));
        let handle = page.handle(0);
        drag(&mut page, (handle.x + 9.0, handle.y + 9.0), (300.0, 400.0));
        assert_eq!((page.map.sticks[0].at, page.map.sticks[0].radius), ((0.5, 0.5), 0.25));
        drag(&mut page, (300.0, 400.0), (201.0, 400.0));
        click_button(&mut page, Target::AddStick);
        assert_eq!(page.map.sticks[1].keys, [Some(17), None, None, None]);
        assert_eq!(page.map.sticks[1].pad, Some(0));
    }

    #[test]
    fn aiming_can_be_changed() {
        let mut page = page();
        click_button(&mut page, Target::AddAim);
        page.assign(Button::Key(16));
        click_button(&mut page, Target::Faster);
        for _ in 0..9 {
            click_button(&mut page, Target::Slower);
        }
        assert_eq!(page.map.aim, Some(Aim { at: AIM.0, key: Some(16), speed: 20 }));
        page.map.sticks.push(Stick { at: (0.2, 0.7), radius: 0.15, keys: [None; 4], pad: Some(1) });
        assert_eq!(page.label(Part::Aim), "Aim 16");
        page.assign_stick(1);
        assert_eq!((page.label(Part::Aim), page.map.sticks[0].pad), ("Aim 16 | R".into(), None));
        page.map.sticks.clear();
        click_button(&mut page, Target::Done);

        // The left button moves from the place it got at first.
        click(&mut page, (300.0, 200.0));
        click_button(&mut page, Target::Mouse(0));
        let buttons: Vec<_> = page.map.taps.iter().map(|tap| tap.mouse).collect();
        assert_eq!(buttons, [None, Some(0)]);
        assert_eq!(page.label(Part::Tap(1)), "Left click");
        click_button(&mut page, Target::Done);
        click_button(&mut page, Target::AddAim);
        let area = page.remove_area().unwrap();
        click(&mut page, (area.x + 12.0, area.y + 12.0));
        assert_eq!(click_button(&mut page, Target::Save), Outcome::Save);
        assert!(page.map.is_empty());
    }

    #[test]
    fn key_names_do_not_shout() {
        let name = key_name(57); // The space bar, in the user's language
        assert!(name.chars().count() > 1 && name != name.to_uppercase(), "{name}");
        assert_eq!(key_name(103), "↑");
    }

    #[test]
    fn the_panel_moves_out_of_the_way() {
        let mut page = page();
        let (x, y) = page.panel;
        drag(&mut page, (x + 5.0, y + 5.0), (x + 900.0, y + 305.0));
        assert_eq!(page.panel, (400.0 - PANEL.0, y + 300.0));
        page.resize((380.0, 200.0));
        assert_eq!(page.panel, (380.0 - PANEL.0, 200.0 - PANEL.1));
        assert_eq!(page.cancel(), Outcome::Close);
    }
}
