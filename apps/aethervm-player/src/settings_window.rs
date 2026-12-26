//! The window in which the user changes the settings.

use crate::androids;
use crate::file_dialog;
use crate::fluent::{self, Align, Canvas, Font, Look, RADIUS, Rect, Theme};
use crate::phone::{PHONES, Phone};
use crate::settings::{self, Settings};
use crate::toolbar::{self, Tool};
use aethervm_core::VirtualMachine;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

const SCREENS: [((u32, u32), &str); 6] = [
    ((720, 1280), "Phone"),
    ((900, 1600), "Phone"),
    ((1080, 1920), "Phone"),
    ((1280, 720), "Tablet"),
    ((1600, 900), "Tablet"),
    ((1920, 1080), "Tablet"),
];
const MEMORY_SIZES: [u32; 5] = [2, 3, 4, 6, 8];
const DENSITIES: [(u32, &str); 5] =
    [(160, "Smallest"), (240, "Small"), (320, "Medium"), (400, "Large"), (480, "Largest")];

// In units of 1/96 inch
const WIDTH: f32 = 760.0;
const HEIGHT: f32 = 400.0;
/// The width of the list of tabs
const TABS_WIDTH: f32 = 188.0;
const TAB_HEIGHT: f32 = 36.0;
/// Where the cards start
const LEFT: f32 = TABS_WIDTH + MARGIN;
const MARGIN: f32 = 24.0;
const CARD_HEIGHT: f32 = 64.0;
/// How far a card's contents are from its sides
const INSET: f32 = 16.0;
const BOX: (f32, f32) = (188.0, 32.0);
const SLIDER_WIDTH: f32 = 188.0;
const THUMB: f32 = 10.0;
const SWITCH: (f32, f32) = (40.0, 20.0);
const OPTION_HEIGHT: f32 = 36.0;
const FOOTER: f32 = HEIGHT - 48.0;

/// Something to choose, with how it is shown.
type Choices<T> = Vec<(T, String)>;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tab {
    Performance,
    Display,
    Controls,
    Integration,
}

/// The tabs with their icon and title.
const TABS: [(Tab, char, &str); 4] = [
    (Tab::Performance, '\u{EC4A}', "Performance"),
    (Tab::Display, '\u{E7F4}', "Display"),
    (Tab::Controls, '\u{E7FC}', "Controls"),
    (Tab::Integration, '\u{E71B}', "Integration"),
];

/// What the user can operate, in the order of the Tab key.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Control {
    Tab(Tab),
    Cores,
    Memory,
    Graphics,
    Phone,
    Screen,
    Density,
    MapKeys,
    EditKeys,
    Files,
    Screenshots,
    Clipboard,
    Later,
    Restart,
}

const CONTROLS: [Control; 17] = [
    Control::Tab(Tab::Performance),
    Control::Tab(Tab::Display),
    Control::Tab(Tab::Controls),
    Control::Tab(Tab::Integration),
    Control::Cores,
    Control::Memory,
    Control::Graphics,
    Control::Phone,
    Control::Screen,
    Control::Density,
    Control::MapKeys,
    Control::EditKeys,
    Control::Files,
    Control::Screenshots,
    Control::Clipboard,
    Control::Later,
    Control::Restart,
];

/// The cards with their tab, position, icon, title and explanation.
/// The icons exist in the icon fonts of both Windows 10 and 11.
const CARDS: [(Tab, Control, f32, char, &str, &str); 11] = [
    (Tab::Performance, Control::Cores, 64.0, '\u{E950}', "Processor cores", "More cores help with heavy games"),
    (Tab::Performance, Control::Memory, 132.0, '\u{E964}', "Memory", "Taken from Windows while Android runs"),
    (Tab::Performance, Control::Graphics, 200.0, '\u{F211}', "Graphics card", "Turn off only if the picture is wrong"),
    (Tab::Performance, Control::Phone, 268.0, '\u{E8CC}', "Phone model", "Some games unlock more on certain phones"),
    (Tab::Display, Control::Screen, 64.0, '\u{E8EA}', "Screen", "Larger is sharper but slower"),
    (Tab::Display, Control::Density, 132.0, '\u{E8E9}', "Text and icon size", "How large everything looks"),
    (Tab::Controls, Control::MapKeys, 64.0, '\u{E765}', "Key mapping", "Play touch games with keys. F9 pauses it"),
    (Tab::Controls, Control::EditKeys, 132.0, '\u{E7FC}', "Keys and gamepad", "Place them on the app that is open"),
    // These show the folder instead of an explanation.
    (Tab::Integration, Control::Files, 64.0, '\u{E8B7}', "Files from Android", ""),
    (Tab::Integration, Control::Screenshots, 132.0, '\u{E722}', "Screenshots", ""),
    (Tab::Integration, Control::Clipboard, 200.0, '\u{E8C8}', "Clipboard", "Copy here, paste there"),
];

/// Something under the mouse.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Control(Control),
    /// A line of the open list
    Option(usize),
}

/// What an action asks of the window.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Nothing,
    Close,
    Save { restart: bool },
    PickFolder(Control),
    EditKeys,
}

/// The window's contents, independent of Windows.
struct Page {
    saved: Settings,
    now: Settings,
    /// Whether the Android runs that these settings are for.
    running: bool,
    most_cores: u32,
    memory: Choices<u32>,
    screens: Choices<(u32, u32)>,
    densities: Choices<Option<u32>>,
    phones: Choices<Option<&'static Phone>>,
    tab: Tab,
    /// The control whose list is open, and the line the keyboard is at.
    open: Option<(Control, usize)>,
    hovered: Option<Target>,
    pressed: Option<Target>,
    focus: Control,
    /// Whether the user operates the window with the keyboard.
    show_focus: bool,
}

impl Page {
    fn new(saved: Settings, running: bool, host_threads: u32, host_memory: u32) -> Self {
        let screen = |(w, h), kind| format!("{kind}, {w} × {h}");
        Self {
            running,
            most_cores: host_threads.min(VirtualMachine::MAX_CPUS).max(saved.cores),
            memory: with_current(
                // Windows needs some memory too.
                (MEMORY_SIZES.into_iter().filter(|&size| size == 2 || 2 * size <= host_memory))
                    .map(|size| (size, format!("{size} GB")))
                    .collect(),
                saved.memory_gb,
                |size| format!("{size} GB"),
            ),
            screens: with_current(
                SCREENS.map(|(size, kind)| (size, screen(size, kind))).into(),
                saved.screen,
                |size| screen(size, "Custom"),
            ),
            densities: with_current(
                std::iter::once((None, "Automatic".into()))
                    .chain(DENSITIES.map(|(density, name)| (Some(density), name.into())))
                    .collect(),
                saved.density,
                |density| format!("{} dpi", density.unwrap_or_default()),
            ),
            phones: std::iter::once((None, "Standard".into()))
                .chain(PHONES.iter().map(|phone| (Some(phone), phone.name.into())))
                .collect(),
            now: saved.clone(),
            saved,
            tab: Tab::Performance,
            open: None,
            hovered: None,
            pressed: None,
            focus: Control::Tab(Tab::Performance),
            show_focus: false,
        }
    }

    fn is_changed(&self) -> bool {
        self.now != self.saved
    }

    fn needs_restart(&self) -> bool {
        self.running && self.now.needs_restart(&self.saved)
    }

    /// The state of a switch.
    fn is_on(&self, control: Control) -> Option<bool> {
        match control {
            Control::Graphics => Some(self.now.use_gpu),
            Control::MapKeys => Some(self.now.map_keys),
            Control::Clipboard => Some(self.now.share_clipboard),
            _ => None,
        }
    }

    /// The folder a control is about.
    fn folder(&self, control: Control) -> Option<PathBuf> {
        match control {
            Control::Files => Some(self.now.files_folder()),
            Control::Screenshots => Some(self.now.screenshots_folder()),
            _ => None,
        }
    }

    fn set_folder(&mut self, control: Control, folder: &Path) {
        // The usual folder stays the usual one, even if Windows moves it.
        if self.folder(control).as_deref() == Some(folder) {
            return;
        }
        match control {
            Control::Files => self.now.files_folder = Some(folder.into()),
            Control::Screenshots => self.now.screenshots_folder = Some(folder.into()),
            _ => {}
        }
    }

    /// Whether the user can operate a control now.
    fn is_enabled(&self, control: Control) -> bool {
        match control {
            Control::Tab(_) => true,
            Control::Later => self.is_changed(),
            Control::Restart => self.needs_restart(),
            // Keys are placed on the app that is open.
            Control::EditKeys if !self.running => false,
            _ => CARDS.iter().any(|card| card.0 == self.tab && card.1 == control),
        }
    }

    /// The lines of a control's list and which one is selected.
    fn list(&self, control: Control) -> Option<(Vec<&str>, usize)> {
        fn lines<'a, T: PartialEq>(choices: &'a Choices<T>, now: &T) -> (Vec<&'a str>, usize) {
            let selected = choices.iter().position(|(value, _)| value == now).unwrap_or(0);
            (choices.iter().map(|(_, text)| text.as_str()).collect(), selected)
        }
        match control {
            Control::Memory => Some(lines(&self.memory, &self.now.memory_gb)),
            Control::Screen => Some(lines(&self.screens, &self.now.screen)),
            Control::Density => Some(lines(&self.densities, &self.now.density)),
            Control::Phone => Some(lines(&self.phones, &self.now.phone)),
            _ => None,
        }
    }

    fn select(&mut self, control: Control, line: usize) {
        match control {
            Control::Memory => self.now.memory_gb = self.memory[line].0,
            Control::Screen => self.now.screen = self.screens[line].0,
            Control::Density => self.now.density = self.densities[line].0,
            Control::Phone => self.now.phone = self.phones[line].0,
            _ => {}
        }
    }

    /// Where a control is.
    fn area(control: Control) -> Rect {
        let right = WIDTH - MARGIN - INSET;
        let on_card = |width: f32, height: f32| {
            let top = CARDS.iter().find(|card| card.1 == control).map_or(0.0, |card| card.2);
            Rect::new(right - width, top + (CARD_HEIGHT - height) / 2.0, width, height)
        };
        match control {
            Control::Tab(tab) => {
                let y = 12.0 + tab as usize as f32 * (TAB_HEIGHT + 4.0);
                Rect::new(8.0, y, TABS_WIDTH - 16.0, TAB_HEIGHT)
            }
            Control::Cores => on_card(SLIDER_WIDTH, BOX.1),
            Control::Graphics | Control::MapKeys | Control::Clipboard => {
                on_card(SWITCH.0, SWITCH.1)
            }
            Control::Memory | Control::Phone | Control::Screen | Control::Density => {
                on_card(BOX.0, BOX.1)
            }
            Control::EditKeys | Control::Files | Control::Screenshots => on_card(96.0, BOX.1),
            Control::Later => Rect::new(WIDTH - MARGIN - 296.0, FOOTER, 144.0, 32.0),
            Control::Restart => Rect::new(WIDTH - MARGIN - 144.0, FOOTER, 144.0, 32.0),
        }
    }

    /// Where the open list is: with the selected line over its control, if the window has room.
    fn list_area(&self) -> Option<Rect> {
        let (control, _) = self.open?;
        let (lines, selected) = self.list(control)?;
        let place = Self::area(control);
        let height = lines.len() as f32 * OPTION_HEIGHT + 8.0;
        let y = place.y - 6.0 - selected as f32 * OPTION_HEIGHT;
        let y = y.min(HEIGHT - 8.0 - height).max(8.0);
        Some(Rect::new(place.x - 4.0, y, place.width + 8.0, height))
    }

    fn option_area(list: Rect, line: usize) -> Rect {
        let y = list.y + 4.0 + line as f32 * OPTION_HEIGHT;
        Rect::new(list.x + 4.0, y + 1.0, list.width - 8.0, OPTION_HEIGHT - 2.0)
    }

    fn target_at(&self, point: (f32, f32)) -> Option<Target> {
        if let Some((control, _)) = self.open {
            let (list, count) = (self.list_area()?, self.list(control)?.0.len());
            let line = (0..count).find(|&line| Self::option_area(list, line).contains(point));
            return line.map(Target::Option);
        }
        CONTROLS
            .into_iter()
            .find(|&control| {
                // Easier to hit than they look
                let more = if self.is_on(control).is_some() { 8.0 } else { 0.0 };
                self.is_enabled(control) && Self::area(control).grow(more).contains(point)
            })
            .map(Target::Control)
    }

    /// Where the middle of the slider's thumb is.
    fn thumb(&self) -> f32 {
        let area = Self::area(Control::Cores);
        let steps = (self.most_cores - 1).max(1) as f32;
        area.x + THUMB + (self.now.cores - 1) as f32 / steps * (area.width - 2.0 * THUMB)
    }

    fn slide_to(&mut self, x: f32) {
        let area = Self::area(Control::Cores);
        let position = ((x - area.x - THUMB) / (area.width - 2.0 * THUMB)).clamp(0.0, 1.0);
        self.now.cores = 1 + (position * (self.most_cores - 1) as f32).round() as u32;
    }

    fn move_mouse(&mut self, point: (f32, f32)) {
        self.hovered = self.target_at(point);
        if self.pressed == Some(Target::Control(Control::Cores)) {
            self.slide_to(point.0);
        }
    }

    fn press(&mut self, point: (f32, f32)) {
        self.show_focus = false;
        self.pressed = self.target_at(point);
        match self.pressed {
            Some(Target::Control(control)) => {
                self.focus = control;
                if control == Control::Cores {
                    self.slide_to(point.0);
                }
            }
            None if self.list_area().is_some_and(|list| !list.contains(point)) => self.open = None,
            _ => {}
        }
    }

    fn release(&mut self, point: (f32, f32)) -> Outcome {
        let pressed = self.pressed.take();
        self.hovered = self.target_at(point);
        if pressed != self.hovered {
            return Outcome::Nothing;
        }
        match pressed {
            Some(Target::Control(control)) => self.activate(control),
            Some(Target::Option(line)) => {
                if let Some((control, _)) = self.open.take() {
                    self.select(control, line);
                }
                Outcome::Nothing
            }
            None => Outcome::Nothing,
        }
    }

    fn activate(&mut self, control: Control) -> Outcome {
        match control {
            _ if !self.is_enabled(control) => {}
            Control::Tab(tab) => self.tab = tab,
            Control::Cores => {}
            Control::Graphics => self.now.use_gpu ^= true,
            Control::MapKeys => self.now.map_keys ^= true,
            Control::Clipboard => self.now.share_clipboard ^= true,
            Control::Memory | Control::Phone | Control::Screen | Control::Density => {
                self.open = self.list(control).map(|(_, selected)| (control, selected));
            }
            Control::EditKeys => return Outcome::EditKeys,
            Control::Files | Control::Screenshots => return Outcome::PickFolder(control),
            Control::Later => return Outcome::Save { restart: false },
            Control::Restart => return Outcome::Save { restart: true },
        }
        Outcome::Nothing
    }

    /// Handles a key. `back` tells whether Shift is held.
    fn press_key(&mut self, key: VIRTUAL_KEY, back: bool) -> Outcome {
        let step: isize = match key {
            VK_UP | VK_LEFT => -1,
            VK_DOWN | VK_RIGHT => 1,
            _ => 0,
        };
        let activates = matches!(key, VK_RETURN | VK_SPACE);
        if let Some((control, line)) = self.open {
            let count = self.list(control).map_or(1, |(lines, _)| lines.len());
            self.open = match key {
                VK_ESCAPE | VK_TAB => None,
                _ if activates => {
                    self.select(control, line);
                    None
                }
                _ => Some((control, line.saturating_add_signed(step).min(count - 1))),
            };
            return Outcome::Nothing;
        }
        match key {
            VK_ESCAPE => return Outcome::Close,
            VK_TAB => {
                // Arrows move between the tabs, so only the current one counts.
                let usable: Vec<_> = CONTROLS
                    .into_iter()
                    .filter(|&control| self.is_enabled(control))
                    .filter(|control| !matches!(control, Control::Tab(tab) if *tab != self.tab))
                    .collect();
                let at = usable.iter().position(|&control| control == self.focus).unwrap_or(0);
                // The first press only shows where the focus is.
                let step = match (self.show_focus, back) {
                    (false, _) => 0,
                    (true, false) => 1,
                    (true, true) => usable.len() - 1,
                };
                self.focus = usable[(at + step) % usable.len()];
            }
            _ if activates => {
                self.show_focus = true;
                return self.activate(self.focus);
            }
            _ if step != 0 && matches!(self.focus, Control::Tab(_)) => {
                let line = (self.tab as usize).saturating_add_signed(step).min(TABS.len() - 1);
                self.tab = TABS[line].0;
                self.focus = Control::Tab(self.tab);
            }
            _ if step != 0 && self.focus == Control::Cores => {
                // Up means more here.
                let step = if key == VK_UP || key == VK_RIGHT { 1 } else { -1 };
                let cores = self.now.cores.saturating_add_signed(step);
                self.now.cores = cores.clamp(1, self.most_cores);
            }
            _ if step != 0 => {
                if let Some((lines, selected)) = self.list(self.focus) {
                    let line = selected.saturating_add_signed(step).min(lines.len() - 1);
                    self.select(self.focus, line);
                }
            }
            _ => return Outcome::Nothing,
        }
        self.show_focus = true;
        Outcome::Nothing
    }

    fn draw(&self, canvas: &Canvas, theme: &Theme) {
        let left = Align::Left;
        // Its other corners are outside the window.
        let layer = Rect::new(TABS_WIDTH, 0.0, WIDTH, HEIGHT + 10.0);
        canvas.fill(layer, 8.0, theme.layer);
        canvas.outline(layer, 8.0, 1.0, theme.card_edge);
        for (tab, icon, title) in TABS {
            self.draw_tab(tab, icon, title, canvas, theme);
        }
        let title = Rect::new(LEFT, 12.0, WIDTH - LEFT, 40.0);
        canvas.text(TABS[self.tab as usize].2, title, Font::Title, left, theme.text);
        for (_, control, y, icon, title, explanation) in
            CARDS.into_iter().filter(|card| card.0 == self.tab)
        {
            let card = Rect::new(LEFT, y, WIDTH - LEFT - MARGIN, CARD_HEIGHT);
            canvas.fill(card, RADIUS, theme.card);
            canvas.outline(card, RADIUS, 1.0, theme.card_edge);
            let icon_area = Rect::new(card.x + INSET, y, 20.0, CARD_HEIGHT);
            canvas.icon(icon, icon_area, Font::LargeIcon, theme.text);
            let text = Rect::new(card.x + 56.0, y + 12.0, 260.0, 20.0);
            canvas.text(title, text, Font::Body, left, theme.text);
            let text = Rect { y: y + 34.0, height: 16.0, ..text };
            let folder = self.folder(control).map(|folder| folder.display().to_string());
            let width = Self::area(control).x - text.x - 12.0;
            let text = if folder.is_some() { Rect { width, ..text } } else { text };
            let explanation = folder.as_deref().unwrap_or(explanation);
            canvas.text(explanation, text, Font::Caption, left, theme.text_secondary);
            match control {
                Control::Cores => self.draw_slider(canvas, theme),
                Control::Graphics | Control::MapKeys | Control::Clipboard => {
                    self.draw_switch(control, canvas, theme)
                }
                Control::EditKeys => self.draw_button(control, "Edit", false, canvas, theme),
                Control::Files | Control::Screenshots => {
                    self.draw_button(control, "Change", false, canvas, theme)
                }
                _ => self.draw_box(control, canvas, theme),
            }
        }
        let (note, save) = match (self.is_changed(), self.needs_restart()) {
            (false, _) => ("Everything is saved", "Save"),
            (true, false) if !self.running => ("For the next start", "Save"),
            (true, false) => ("Android keeps running", "Save"),
            (true, true) => ("Android has to restart", "Save for later"),
        };
        let area = Rect::new(LEFT, FOOTER, 220.0, 32.0);
        canvas.text(note, area, Font::Caption, left, theme.text_secondary);
        let restart = self.running && (self.needs_restart() || !self.is_changed());
        self.draw_button(Control::Later, save, !restart, canvas, theme);
        if self.running {
            self.draw_button(Control::Restart, "Save and restart", restart, canvas, theme);
        }
        if self.show_focus && self.open.is_none() {
            let gap = if matches!(self.focus, Control::Tab(_)) { 2.0 } else { 4.0 };
            canvas.outline(Self::area(self.focus).grow(gap), RADIUS + gap, 2.0, theme.text);
        }
        self.draw_list(canvas, theme);
    }

    fn fill_for(&self, control: Control, theme: &Theme) -> Colours {
        let target = Some(Target::Control(control));
        if self.pressed == target {
            Colours { fill: theme.control_pressed, text: theme.text_secondary }
        } else if self.hovered == target && self.pressed.is_none() {
            Colours { fill: theme.control_hovered, text: theme.text }
        } else {
            Colours { fill: theme.control, text: theme.text }
        }
    }

    fn draw_tab(&self, tab: Tab, icon: char, title: &str, canvas: &Canvas, theme: &Theme) {
        let area = Self::area(Control::Tab(tab));
        let target = Some(Target::Control(Control::Tab(tab)));
        if self.pressed == target {
            canvas.fill(area, RADIUS, theme.subtle_pressed);
        } else if self.hovered == target || self.tab == tab {
            canvas.fill(area, RADIUS, theme.subtle_hovered);
        }
        if self.tab == tab {
            let mark = Rect::new(area.x, area.y + (area.height - 16.0) / 2.0, 3.0, 16.0);
            canvas.fill(mark, 1.5, theme.accent);
        }
        canvas.icon(icon, Rect { width: 44.0, ..area }, Font::Icon, theme.text);
        let text = Rect { x: area.x + 44.0, width: area.width - 48.0, ..area };
        canvas.text(title, text, Font::Body, Align::Left, theme.text);
    }

    fn draw_box(&self, control: Control, canvas: &Canvas, theme: &Theme) {
        let Some((lines, selected)) = self.list(control) else { return };
        let area = Self::area(control);
        let colours = self.fill_for(control, theme);
        canvas.fill(area, RADIUS, colours.fill);
        canvas.outline(area, RADIUS, 1.0, theme.control_edge);
        let text = Rect { x: area.x + 11.0, width: area.width - 40.0, ..area };
        canvas.text(lines[selected], text, Font::Body, Align::Left, colours.text);
        let arrow = Rect { x: area.right() - 32.0, width: 32.0, ..area };
        canvas.icon('\u{E70D}', arrow, Font::SmallIcon, theme.text_secondary);
    }

    fn draw_slider(&self, canvas: &Canvas, theme: &Theme) {
        let area = Self::area(Control::Cores);
        let (thumb, middle) = (self.thumb(), area.y + area.height / 2.0);
        let rail = Rect::new(area.x, middle - 2.0, area.width, 4.0);
        canvas.fill(rail, 2.0, theme.strong_edge);
        canvas.fill(Rect { width: thumb - area.x, ..rail }, 2.0, theme.accent);
        canvas.circle((thumb, middle), THUMB + 1.0, theme.control_edge);
        canvas.circle((thumb, middle), THUMB, theme.thumb);
        let target = Some(Target::Control(Control::Cores));
        let dot = match () {
            _ if self.pressed == target => 5.0,
            _ if self.hovered == target => 7.0,
            _ => 6.0,
        };
        canvas.circle((thumb, middle), dot, theme.accent);
        let value = Rect { x: area.x - 52.0, width: 40.0, ..area };
        let cores = self.now.cores.to_string();
        canvas.text(&cores, value, Font::Body, Align::Right, theme.text);
    }

    fn draw_switch(&self, control: Control, canvas: &Canvas, theme: &Theme) {
        let area = Self::area(control);
        let target = Some(Target::Control(control));
        let knob = if self.hovered == target { 7.0 } else { 6.0 };
        let middle = area.y + area.height / 2.0;
        let (text, x, colour) = if self.is_on(control) == Some(true) {
            canvas.fill(area, area.height / 2.0, theme.accent);
            ("On", area.right() - 10.0, theme.on_accent)
        } else {
            canvas.fill(area, area.height / 2.0, theme.control);
            canvas.outline(area, area.height / 2.0 - 0.5, 1.0, theme.strong_edge);
            ("Off", area.x + 10.0, theme.text_secondary)
        };
        canvas.circle((x, middle), knob, colour);
        let label = Rect { x: area.x - 52.0, width: 40.0, ..area };
        canvas.text(text, label, Font::Body, Align::Right, theme.text);
    }

    /// The `main` button of the window has the accent colour.
    fn draw_button(
        &self,
        control: Control,
        text: &str,
        main: bool,
        canvas: &Canvas,
        theme: &Theme,
    ) {
        let target = Some(Target::Control(control));
        let look = match () {
            _ if !self.is_enabled(control) => Look::Disabled,
            _ if self.pressed == target => Look::Pressed,
            _ if self.hovered == target && self.pressed.is_none() => Look::Hovered,
            _ => Look::Normal,
        };
        canvas.button(Self::area(control), text, main, look, theme);
    }

    fn draw_list(&self, canvas: &Canvas, theme: &Theme) {
        let Some((control, at)) = self.open else { return };
        let (Some(list), Some((lines, selected))) = (self.list_area(), self.list(control)) else {
            return;
        };
        canvas.flyout(list, theme);
        for (line, text) in lines.into_iter().enumerate() {
            let area = Self::option_area(list, line);
            let target = Some(Target::Option(line));
            if self.pressed == target {
                canvas.fill(area, RADIUS, theme.subtle_pressed);
            } else if self.hovered == target || line == selected {
                canvas.fill(area, RADIUS, theme.subtle_hovered);
            }
            if line == selected {
                let mark = Rect::new(area.x, area.y + (area.height - 16.0) / 2.0, 3.0, 16.0);
                canvas.fill(mark, 1.5, theme.accent);
            }
            if self.show_focus && line == at {
                canvas.outline(area, RADIUS, 2.0, theme.text);
            }
            let text_area = Rect { x: area.x + 11.0, width: area.width - 16.0, ..area };
            canvas.text(text, text_area, Font::Body, Align::Left, theme.text);
        }
    }
}

struct Colours {
    fill: fluent::Colour,
    text: fluent::Colour,
}

/// Adds the current value to the choices if the user has set an unusual one in the file.
fn with_current<T: PartialEq + Copy>(
    mut choices: Choices<T>,
    current: T,
    describe: impl Fn(T) -> String,
) -> Choices<T> {
    if !choices.iter().any(|(value, _)| *value == current) {
        choices.push((current, describe(current)));
    }
    choices
}

struct State {
    window: HWND,
    owner: HWND,
    page: Page,
    path: PathBuf,
    /// Learns that Android should start again, if it runs.
    restart: Option<fn(HWND)>,
    canvas: Option<Canvas>,
    /// Whether Windows draws the background.
    mica: bool,
}

thread_local! {
    // Used by the window's thread only.
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Shows the settings stored at `path`. `restart` is called with `owner` if the user wants to use
/// changed settings at once. It is `None` if that Android does not run.
pub fn open(owner: HWND, path: PathBuf, restart: Option<fn(HWND)>) -> Result<()> {
    if let Some(window) = STATE.with_borrow(|state| state.as_ref().map(|state| state.window)) {
        let _ = unsafe { SetForegroundWindow(window) };
        return Ok(());
    }
    let page = Page::new(
        Settings::load(&path),
        restart.is_some(),
        settings::host_threads(),
        settings::host_memory(),
    );
    let name = androids::title(path.parent().unwrap_or(&path));
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(settings_proc),
            hInstance: instance.into(),
            hIcon: LoadIconW(instance, PCWSTR(1 as *const _))?, // See build.rs
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("AetherVM settings"),
            ..Default::default()
        };
        RegisterClassW(&class);

        let dpi = GetDpiForWindow(owner);
        let [width, height] = [WIDTH, HEIGHT].map(|length| (length * dpi as f32 / 96.0) as i32);
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let mut outer = RECT { left: 0, top: 0, right: width, bottom: height };
        AdjustWindowRectExForDpi(&mut outer, style, false, WINDOW_EX_STYLE(0), dpi)?;
        let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
        let (x, y) = centre(owner, width, height);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AetherVM settings"),
            &HSTRING::from(format!("{name} settings")),
            style,
            x,
            y,
            width,
            height,
            owner,
            None,
            instance,
            None,
        )?;
        let mica = fluent::use_mica(window);
        STATE.set(Some(State { window, owner, page, path, restart, canvas: None, mica }));
        let _ = ShowWindow(window, SW_SHOW);
        Ok(())
    }
}

/// Where a window has to be to have the same centre as another one, but stay on the desktop.
pub unsafe fn centre(other: HWND, width: i32, height: i32) -> (i32, i32) {
    unsafe {
        let mut area = RECT::default();
        let _ = GetWindowRect(other, &mut area);
        let monitor = MonitorFromWindow(other, MONITOR_DEFAULTTONEAREST);
        let mut info =
            MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let desktop = info.rcWork;
        let x = (area.left + area.right - width) / 2;
        let y = (area.top + area.bottom - height) / 2;
        (
            x.min(desktop.right - width).max(desktop.left),
            y.min(desktop.bottom - height).max(desktop.top),
        )
    }
}

/// Lets `change` work on the page, and draws it again.
fn with_page(change: impl FnOnce(&mut Page) -> Outcome) -> Outcome {
    STATE.with_borrow_mut(|state| {
        let Some(state) = state else { return Outcome::Nothing };
        let _ = unsafe { InvalidateRect(state.window, None, false) };
        change(&mut state.page)
    })
}

/// Must not be called while the state is borrowed, as this sends messages to the window.
fn carry_out(window: HWND, outcome: Outcome) {
    let restart = match outcome {
        Outcome::Nothing => return,
        Outcome::Close => None,
        Outcome::PickFolder(control) => {
            let folder = STATE.with_borrow(|state| state.as_ref()?.page.folder(control));
            // The page still gets messages while the dialog is open.
            if let Some(folder) = file_dialog::pick_folder(window, &folder.unwrap_or_default()) {
                with_page(|page| {
                    page.set_folder(control, &folder);
                    Outcome::Nothing
                });
            }
            return;
        }
        Outcome::EditKeys => {
            let state = STATE.with_borrow(|state| {
                state.as_ref().map(|state| (state.owner, state.page.is_changed()))
            });
            if let Some((owner, changed)) = state {
                // Would lose the changes
                if !changed {
                    let _ = unsafe { DestroyWindow(window) };
                }
                toolbar::click(owner, Tool::Keys);
            }
            return;
        }
        Outcome::Save { restart } => {
            let result = STATE.with_borrow(|state| {
                let state = state.as_ref()?;
                Some((state.page.now.save(&state.path), state.restart, state.owner))
            });
            let Some((result, action, owner)) = result else { return };
            if let Err(e) = result {
                let text = HSTRING::from(format!("The settings cannot be saved: {e}"));
                unsafe { MessageBoxW(window, &text, w!("AetherVM"), MB_OK | MB_ICONWARNING) };
                return;
            }
            action.filter(|_| restart).map(|action| (action, owner))
        }
    };
    let _ = unsafe { DestroyWindow(window) };
    if let Some((action, owner)) = restart {
        action(owner);
    }
}

extern "system" fn settings_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let point = || {
        let scale = 96.0 / unsafe { GetDpiForWindow(window) } as f32;
        (l.0 as i16 as f32 * scale, (l.0 >> 16) as i16 as f32 * scale)
    };
    unsafe {
        match message {
            WM_PAINT => STATE.with_borrow_mut(|state| {
                let Some(state) = state else { return };
                let theme = Theme::current();
                let background = (!state.mica).then_some(theme.background);
                fluent::paint(window, &mut state.canvas, background, |canvas| {
                    state.page.draw(canvas, &theme)
                });
            }),
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_SETTINGCHANGE => {
                // Perhaps the theme
                fluent::use_mica(window);
                let _ = InvalidateRect(window, None, false);
            }
            WM_MOUSEMOVE => {
                with_page(|page| {
                    page.move_mouse(point());
                    Outcome::Nothing
                });
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
            }
            WM_MOUSELEAVE | WM_CAPTURECHANGED => {
                with_page(|page| {
                    page.hovered = None;
                    if message == WM_CAPTURECHANGED {
                        page.pressed = None;
                    }
                    Outcome::Nothing
                });
            }
            WM_LBUTTONDOWN => {
                SetCapture(window);
                with_page(|page| {
                    page.press(point());
                    Outcome::Nothing
                });
            }
            WM_LBUTTONUP => {
                let outcome = with_page(|page| page.release(point()));
                let _ = ReleaseCapture();
                carry_out(window, outcome);
            }
            WM_KEYDOWN => {
                let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
                carry_out(window, with_page(|page| page.press_key(VIRTUAL_KEY(w.0 as u16), back)));
            }
            WM_DESTROY => drop(STATE.take()),
            _ => return DefWindowProcW(window, message, w, l),
        }
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> Page {
        Page::new(Settings { cores: 4, ..Settings::default() }, true, 8, 16)
    }

    fn click(page: &mut Page, area: Rect) -> Outcome {
        let point = (area.x + area.width / 2.0, area.y + area.height / 2.0);
        page.move_mouse(point);
        page.press(point);
        page.release(point)
    }

    #[test]
    fn mouse_changes_settings() {
        let mut page = page();
        // There is nothing to save yet.
        assert_eq!(click(&mut page, Page::area(Control::Restart)), Outcome::Nothing);
        click(&mut page, Page::area(Control::Graphics));
        let slider = Page::area(Control::Cores);
        page.press((slider.x, slider.y + 5.0));
        page.move_mouse((slider.right() + 50.0, 0.0));
        page.release((slider.right() + 50.0, 0.0));
        for control in [Control::Memory, Control::Phone, Control::Screen, Control::Density] {
            if control == Control::Screen {
                click(&mut page, Page::area(Control::Tab(Tab::Display)));
            }
            click(&mut page, Page::area(control));
            let list = page.list_area().unwrap();
            assert!(list.y >= 0.0 && list.bottom() <= HEIGHT);
            click(&mut page, Page::option_area(list, 3));
            assert_eq!(page.open, None);
        }
        let expected = Settings {
            cores: 8,
            memory_gb: 6,
            screen: (1280, 720),
            density: Some(320),
            use_gpu: false,
            phone: Phone::find("Pixel 10 Pro"),
            ..Settings::default()
        };
        assert_eq!(page.now, expected);
        let outcome = click(&mut page, Page::area(Control::Restart));
        assert_eq!(outcome, Outcome::Save { restart: true });
    }

    #[test]
    fn clicking_beside_a_list_closes_it() {
        let mut page = page();
        click(&mut page, Page::area(Control::Memory));
        click(&mut page, Page::area(Control::Tab(Tab::Display)));
        assert_eq!((page.open, page.tab), (None, Tab::Performance));
    }

    #[test]
    fn folders_need_no_restart() {
        let mut page = page();
        click(&mut page, Page::area(Control::Tab(Tab::Integration)));
        let outcome = click(&mut page, Page::area(Control::Files));
        assert_eq!(outcome, Outcome::PickFolder(Control::Files));
        page.set_folder(Control::Files, &Settings::default().files_folder());
        assert!(!page.is_changed());
        page.set_folder(Control::Files, Path::new("D:\\files"));
        assert!(!page.is_enabled(Control::Restart));
        let outcome = click(&mut page, Page::area(Control::Later));
        assert_eq!(outcome, Outcome::Save { restart: false });
    }

    #[test]
    fn a_stopped_android_needs_no_restart() {
        let mut page = Page::new(Settings::default(), false, 8, 16);
        click(&mut page, Page::area(Control::Graphics));
        assert!(!page.is_enabled(Control::Restart));
        let outcome = click(&mut page, Page::area(Control::Later));
        assert_eq!(outcome, Outcome::Save { restart: false });
        click(&mut page, Page::area(Control::Tab(Tab::Controls)));
        assert_eq!(click(&mut page, Page::area(Control::EditKeys)), Outcome::Nothing);
    }

    #[test]
    fn keyboard_changes_settings() {
        let mut page = page();
        // The first key only shows the focus, which starts at the tabs.
        for key in [VK_TAB, VK_TAB, VK_RIGHT, VK_TAB, VK_RETURN, VK_DOWN, VK_RETURN, VK_TAB, VK_SPACE] {
            assert_eq!(page.press_key(key, false), Outcome::Nothing);
        }
        assert_eq!((page.now.cores, page.now.memory_gb, page.now.use_gpu), (5, 4, false));
        page.press_key(VK_TAB, true);
        assert_eq!(page.focus, Control::Memory);
        page.press_key(VK_TAB, true);
        page.press_key(VK_TAB, true);
        page.press_key(VK_DOWN, false);
        assert_eq!((page.tab, page.focus), (Tab::Display, Control::Tab(Tab::Display)));
        page.press_key(VK_TAB, false);
        assert_eq!(page.focus, Control::Screen);
        assert_eq!(page.press_key(VK_ESCAPE, false), Outcome::Close);
    }
}
