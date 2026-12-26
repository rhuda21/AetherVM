//! The window with the user's virtual machines: a list, and the settings of the chosen one beside
//! it. Every machine that runs is a program of its own. Androids are not in the list; they have
//! their own window and settings.

use crate::androids;
use crate::file_dialog;
use crate::fluent::{self, Align, Canvas, Font, Look, RADIUS, Rect, Theme};
use crate::machine_screen::{WM_SHUT_DOWN, WM_SWITCH_OFF};
use crate::machines::{self, Config, DISK_SIZES, MEMORY_SIZES, SCREENS};
use crate::manager::{bring_to_front, start_program, to_pixels, window_of};
use crate::name_box;
use crate::settings;
use crate::settings_window;
use aethervm_core::VirtualMachine;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{io, thread};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM machines");
const TIMER: usize = 1;
const REFRESH_TIME: u32 = 500;
/// How long a machine may take from the click until it is in use.
const START_TIME: Duration = Duration::from_secs(5);

// In units of 1/96 inch
const WIDTH: f32 = 820.0;
const HEIGHT: f32 = 548.0;
const LIST_WIDTH: f32 = 240.0;
const ROWS_TOP: f32 = 60.0;
const ROWS_BOTTOM: f32 = HEIGHT - 56.0;
const ROW_HEIGHT: f32 = 48.0;
const ROW_DISTANCE: f32 = 52.0;
const LEFT: f32 = LIST_WIDTH + 24.0;
const RIGHT: f32 = WIDTH - 24.0;
const CARDS_TOP: f32 = 132.0;
const CARD_HEIGHT: f32 = 56.0;
const CARD_DISTANCE: f32 = 60.0;
const BOX: (f32, f32) = (212.0, 32.0);
const LINE_HEIGHT: f32 = 34.0;
const FOOTER: f32 = CARDS_TOP + CARDS.len() as f32 * CARD_DISTANCE + 4.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Stopped,
    /// Runs, but has no window yet.
    Starting,
    Running,
    /// Being copied; the percentage that is done
    Copying(u32),
    Deleting,
}

#[derive(Clone, Debug, PartialEq)]
struct Machine {
    folder: PathBuf,
    name: String,
    config: Config,
    state: State,
    /// How large the disk's file is and what it takes, in bytes, once there is one
    disk: Option<(u64, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Card {
    Disc,
    Memory,
    Cores,
    Disk,
    Screen,
    Network,
}

/// The cards with their icon, title and explanation.
const CARDS: [(Card, char, &str, &str); 6] = [
    (Card::Disc, '\u{E958}', "Disc", "Taken out once it has installed a system"),
    (Card::Memory, '\u{E964}', "Memory", "Taken from Windows while it runs"),
    (Card::Cores, '\u{E950}', "Processor cores", "Shared with Windows"),
    (Card::Disk, '\u{EDA2}', "Disk", "Its file grows as it fills up"),
    (Card::Screen, '\u{E7F4}', "Screen", "Its size in pixels"),
    (Card::Network, '\u{E774}', "Network", "Uses Windows' internet connection"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Start,
    Show,
    ShutDown,
    SwitchOff,
    Rename,
    Copy,
    Delete,
}

impl Action {
    fn text(self) -> &'static str {
        match self {
            Action::Start => "Start",
            Action::Show => "Show",
            Action::ShutDown => "Shut down",
            Action::SwitchOff => "Switch off at once",
            Action::Rename => "Rename",
            Action::Copy => "Copy",
            Action::Delete => "Delete",
        }
    }
}

impl Machine {
    /// What the coloured button does.
    fn main_action(&self) -> Option<Action> {
        match self.state {
            State::Stopped => Some(Action::Start),
            State::Running => Some(Action::Show),
            _ => None,
        }
    }

    fn menu(&self) -> &'static [Action] {
        match self.state {
            State::Stopped => &[Action::Rename, Action::Copy, Action::Delete],
            State::Running => &[Action::Rename, Action::ShutDown, Action::SwitchOff],
            _ => &[],
        }
    }

    fn state_text(&self) -> String {
        match self.state {
            State::Stopped => "Off".into(),
            State::Starting => "Starting".into(),
            State::Running => "Running".into(),
            State::Copying(done) => format!("Copying, {done}%"),
            State::Deleting => "Deleting".into(),
        }
    }
}

/// Something the user can operate.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    /// A machine in the list
    Row(usize),
    New,
    Androids,
    Main,
    More,
    Card(Card),
    /// A line of the open list or menu
    Line(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Nothing,
    New,
    Androids,
    PickDisc,
    /// The chosen machine's settings were changed.
    Save,
    Do(Action),
}

/// What the window shows, and how it reacts.
struct Page {
    machines: Vec<Machine>,
    /// The machine whose settings are shown
    chosen: usize,
    note: String,
    most_cores: u32,
    host_memory_gb: u32,
    /// How far the list is scrolled down
    scrolled: f32,
    /// The button or card whose list is open, and the line the keyboard is at
    open: Option<(Target, usize)>,
    hovered: Option<Target>,
    pressed: Option<Target>,
    focus: Target,
    show_focus: bool,
}

impl Page {
    fn new(host_threads: u32, host_memory_gb: u32) -> Self {
        Self {
            machines: Vec::new(),
            chosen: 0,
            note: String::new(),
            most_cores: host_threads.clamp(1, VirtualMachine::MAX_CPUS),
            host_memory_gb,
            scrolled: 0.0,
            open: None,
            hovered: None,
            pressed: None,
            focus: Target::New,
            show_focus: false,
        }
    }

    fn machine(&self) -> Option<&Machine> {
        self.machines.get(self.chosen)
    }

    /// Shows this from now on. Returns whether anything is different.
    fn update(&mut self, machines: Vec<Machine>, note: String) -> bool {
        if machines == self.machines && note == self.note {
            return false;
        }
        let folders = |list: &[Machine]| list.iter().map(|m| m.folder.clone()).collect::<Vec<_>>();
        let moved = folders(&machines) != folders(&self.machines);
        let before = self.machine().map(|machine| (machine.folder.clone(), machine.state));
        self.machines = machines;
        self.note = note;
        // The same machine stays chosen, or its neighbour takes over.
        let folder = before.as_ref().map(|(folder, _)| folder);
        let place = self.machines.iter().position(|machine| Some(&machine.folder) == folder);
        self.chosen = place.unwrap_or(self.chosen).min(self.machines.len().saturating_sub(1));
        let kind = |state: State| std::mem::discriminant(&state);
        let state = self.machine().map(|machine| kind(machine.state));
        if moved || state != before.map(|(_, state)| kind(state)) {
            // What is open or pressed would do something else.
            (self.open, self.hovered, self.pressed) = (None, None, None);
        }
        if !self.is_enabled(self.focus) {
            self.focus = Target::New;
        }
        self.scroll(0.0);
        true
    }

    fn choose(&mut self, i: usize) {
        self.chosen = i;
        self.open = None;
        let row = self.area(Target::Row(i));
        self.scroll((row.bottom() - ROWS_BOTTOM).max(0.0) + (row.y - ROWS_TOP).min(0.0));
    }

    fn scroll(&mut self, by: f32) {
        let most = self.machines.len() as f32 * ROW_DISTANCE - (ROWS_BOTTOM - ROWS_TOP);
        self.scrolled = (self.scrolled + by).min(most).max(0.0);
    }

    fn card_area(card: Card) -> Rect {
        let y = CARDS_TOP + card as usize as f32 * CARD_DISTANCE;
        Rect::new(LEFT, y, RIGHT - LEFT, CARD_HEIGHT)
    }

    fn area(&self, target: Target) -> Rect {
        match target {
            Target::Row(i) => {
                let y = ROWS_TOP + i as f32 * ROW_DISTANCE - self.scrolled;
                Rect::new(8.0, y, LIST_WIDTH - 16.0, ROW_HEIGHT)
            }
            Target::New => Rect::new(8.0, 16.0, LIST_WIDTH - 16.0, 32.0),
            Target::Androids => Rect::new(8.0, HEIGHT - 44.0, LIST_WIDTH - 16.0, 32.0),
            Target::Main => Rect::new(LEFT, 84.0, 120.0, 32.0),
            Target::More => Rect::new(LEFT + 128.0, 84.0, 96.0, 32.0),
            Target::Card(card) => {
                let area = Self::card_area(card);
                let y = area.y + (CARD_HEIGHT - BOX.1) / 2.0;
                Rect::new(area.right() - 16.0 - BOX.0, y, BOX.0, BOX.1)
            }
            Target::Line(line) => {
                let list = self.list_area().unwrap_or_default();
                let y = list.y + 4.0 + line as f32 * LINE_HEIGHT;
                Rect::new(list.x + 4.0, y + 1.0, list.width - 8.0, LINE_HEIGHT - 2.0)
            }
        }
    }

    /// Where the chosen machine's name is.
    fn name_area() -> Rect {
        Rect::new(LEFT, 12.0, RIGHT - LEFT, 40.0)
    }

    /// Where the open list is: below its button, or above if there is no room.
    fn list_area(&self) -> Option<Rect> {
        let (target, _) = self.open?;
        let place = self.area(target);
        let height = self.lines(target).0.len() as f32 * LINE_HEIGHT + 8.0;
        let below = place.bottom() + 4.0;
        let above = place.y - 4.0 - height;
        let y = if below + height <= HEIGHT - 8.0 { below } else { above.max(8.0) };
        let width = place.width.max(172.0);
        Some(Rect::new(place.x, y, width, height))
    }

    fn memory_sizes(&self) -> Vec<u32> {
        // Windows needs some memory too.
        let most = (self.host_memory_gb * 1024 / 2).max(MEMORY_SIZES[0]);
        with_current(&MEMORY_SIZES, self.machine().map(|m| m.config.memory_mb), |&n| n <= most)
    }

    fn core_counts(&self) -> Vec<u32> {
        let counts: Vec<_> = (1..=self.most_cores).collect();
        with_current(&counts, self.machine().map(|machine| machine.config.cores), |_| true)
    }

    fn disk_sizes(&self) -> Vec<u32> {
        with_current(&DISK_SIZES, self.machine().map(|machine| machine.config.disk_gb), |_| true)
    }

    fn screens(&self) -> Vec<(u32, u32)> {
        with_current(&SCREENS, self.machine().map(|machine| machine.config.screen), |_| true)
    }

    /// The lines of a list, and which one is selected.
    fn lines(&self, target: Target) -> (Vec<String>, Option<usize>) {
        fn list<T: PartialEq>(
            values: Vec<T>,
            now: T,
            text: impl Fn(&T) -> String,
        ) -> (Vec<String>, Option<usize>) {
            let selected = values.iter().position(|value| *value == now);
            (values.iter().map(text).collect(), selected)
        }
        let Some(machine) = self.machine() else { return Default::default() };
        let config = &machine.config;
        match target {
            Target::More => (machine.menu().iter().map(|a| a.text().to_string()).collect(), None),
            Target::Card(Card::Disc) => {
                let mut lines = vec!["No disc".to_string()];
                lines.extend(config.disc.as_ref().map(|disc| file_name(disc)));
                let selected = lines.len() - 1;
                lines.push("Choose a file...".into());
                (lines, Some(selected))
            }
            Target::Card(Card::Memory) => list(self.memory_sizes(), config.memory_mb, |&mb| {
                if mb % 1024 == 0 { format!("{} GB", mb / 1024) } else { format!("{mb} MB") }
            }),
            Target::Card(Card::Cores) => list(self.core_counts(), config.cores, |&count| {
                if count == 1 { "1 core".into() } else { format!("{count} cores") }
            }),
            Target::Card(Card::Disk) => {
                list(self.disk_sizes(), config.disk_gb, |size| format!("{size} GB"))
            }
            Target::Card(Card::Screen) => {
                list(self.screens(), config.screen, |(w, h)| format!("{w} × {h}"))
            }
            Target::Card(Card::Network) => list(vec![true, false], config.network, |&on| {
                if on { "Connected" } else { "Not connected" }.into()
            }),
            _ => Default::default(),
        }
    }

    /// Uses a line of an open list.
    fn select(&mut self, target: Target, line: usize) -> Outcome {
        if let Target::More = target {
            let action = self.machine().and_then(|machine| machine.menu().get(line));
            return action.map_or(Outcome::Nothing, |&action| Outcome::Do(action));
        }
        let (memory, cores) = (self.memory_sizes(), self.core_counts());
        let (disks, screens) = (self.disk_sizes(), self.screens());
        let count = self.lines(target).0.len();
        let Some(machine) = self.machines.get_mut(self.chosen) else { return Outcome::Nothing };
        let config = &mut machine.config;
        match target {
            Target::Card(Card::Disc) if line == count - 1 => return Outcome::PickDisc,
            Target::Card(Card::Disc) if line == 0 => config.disc = None,
            Target::Card(Card::Memory) => config.memory_mb = memory[line],
            Target::Card(Card::Cores) => config.cores = cores[line],
            Target::Card(Card::Disk) => config.disk_gb = disks[line],
            Target::Card(Card::Screen) => config.screen = screens[line],
            Target::Card(Card::Network) => config.network = line == 0,
            _ => return Outcome::Nothing,
        }
        Outcome::Save
    }

    fn is_enabled(&self, target: Target) -> bool {
        let machine = self.machine();
        match target {
            Target::New | Target::Androids => true,
            Target::Row(i) => i < self.machines.len(),
            Target::Main => machine.is_some_and(|machine| machine.main_action().is_some()),
            Target::More => machine.is_some_and(|machine| !machine.menu().is_empty()),
            // What is on the disk needs its size.
            Target::Card(Card::Disk) if machine.is_some_and(|m| m.disk.is_some()) => false,
            Target::Card(_) => machine.is_some_and(|machine| machine.state == State::Stopped),
            Target::Line(_) => self.open.is_some(),
        }
    }

    /// Everything that can be operated while no list is open.
    fn targets(&self) -> Vec<Target> {
        let rows = (0..self.machines.len()).map(Target::Row);
        [Target::New]
            .into_iter()
            .chain(rows)
            .chain([Target::Androids, Target::Main, Target::More])
            .chain(CARDS.map(|card| Target::Card(card.0)))
            .filter(|&target| self.is_enabled(target))
            .collect()
    }

    fn target_at(&self, point: (f32, f32)) -> Option<Target> {
        if let Some((target, _)) = self.open {
            let mut lines = (0..self.lines(target).0.len()).map(Target::Line);
            return lines.find(|&line| self.area(line).contains(point));
        }
        let in_list = (ROWS_TOP..ROWS_BOTTOM).contains(&point.1);
        self.targets().into_iter().find(|&target| {
            (in_list || !matches!(target, Target::Row(_))) && self.area(target).contains(point)
        })
    }

    fn press(&mut self, point: (f32, f32)) {
        self.show_focus = false;
        self.pressed = self.target_at(point);
        match self.pressed {
            Some(target) if self.open.is_none() => self.focus = target,
            None if !self.list_area().is_some_and(|list| list.contains(point)) => self.open = None,
            _ => {}
        }
    }

    fn release(&mut self, point: (f32, f32)) -> Outcome {
        let pressed = self.pressed.take();
        self.hovered = self.target_at(point);
        match pressed {
            Some(target) if self.hovered == pressed => self.activate(target),
            _ => Outcome::Nothing,
        }
    }

    fn activate(&mut self, target: Target) -> Outcome {
        if !self.is_enabled(target) {
            return Outcome::Nothing;
        }
        match target {
            Target::New => return Outcome::New,
            Target::Androids => return Outcome::Androids,
            Target::Row(i) => self.choose(i),
            Target::Main => {
                if let Some(action) = self.machine().and_then(Machine::main_action) {
                    return Outcome::Do(action);
                }
            }
            Target::More | Target::Card(_) => {
                self.open = Some((target, self.lines(target).1.unwrap_or(0)));
            }
            Target::Line(line) => {
                if let Some((target, _)) = self.open.take() {
                    return self.select(target, line);
                }
            }
        }
        Outcome::Nothing
    }

    /// Handles a key. `back` tells whether Shift is held.
    fn press_key(&mut self, key: VIRTUAL_KEY, back: bool) -> Outcome {
        let step: isize = match key {
            VK_TAB if back => -1,
            VK_TAB | VK_DOWN | VK_RIGHT => 1,
            VK_UP | VK_LEFT => -1,
            VK_RETURN | VK_SPACE => {
                let focus = self.open.map_or(self.focus, |(_, line)| Target::Line(line));
                return self.activate(focus);
            }
            VK_ESCAPE => {
                self.open = None;
                return Outcome::Nothing;
            }
            _ => return Outcome::Nothing,
        };
        if let Some((target, line)) = self.open {
            let count = self.lines(target).0.len() as isize;
            let line = (line as isize + step).rem_euclid(count.max(1)) as usize;
            self.open = Some((target, line));
        } else if self.show_focus {
            let targets = self.targets();
            let at = targets.iter().position(|&target| target == self.focus);
            let next = at.map_or(0, |at| at as isize + step).rem_euclid(targets.len() as isize);
            self.focus = targets[next as usize];
            if let Target::Row(i) = self.focus {
                self.choose(i);
            }
        }
        // The first key only shows where the keyboard is.
        self.show_focus = true;
        Outcome::Nothing
    }

    fn look(&self, target: Target) -> Look {
        match Some(target) {
            _ if !self.is_enabled(target) => Look::Disabled,
            it if it == self.pressed => Look::Pressed,
            it if it == self.hovered && self.pressed.is_none() => Look::Hovered,
            _ => Look::Normal,
        }
    }

    fn draw(&self, canvas: &Canvas, theme: &Theme) {
        self.draw_list(canvas, theme);
        // Its other corners are outside the window.
        let layer = Rect::new(LIST_WIDTH, 0.0, WIDTH, HEIGHT + 10.0);
        canvas.fill(layer, 8.0, theme.layer);
        canvas.outline(layer, 8.0, 1.0, theme.card_edge);
        match self.machine() {
            Some(machine) => self.draw_machine(machine, canvas, theme),
            None => {
                let text = Rect::new(LEFT, 200.0, RIGHT - LEFT, 40.0);
                canvas.text("No virtual machines yet", text, Font::Title, Align::Centre, theme.text);
                let text = Rect { y: 244.0, height: 20.0, ..text };
                let hint = "Add one, choose the disc image of a Linux, and start it.";
                canvas.text(hint, text, Font::Body, Align::Centre, theme.text_secondary);
            }
        }
        let note = Rect::new(LEFT, FOOTER, RIGHT - LEFT, HEIGHT - FOOTER - 8.0);
        canvas.text(&self.note, note, Font::Caption, Align::Left, theme.text_secondary);
        if self.show_focus && self.open.is_none() {
            canvas.outline(self.area(self.focus).grow(2.0), RADIUS + 2.0, 2.0, theme.text);
        }
        self.draw_open(canvas, theme);
    }

    fn draw_list(&self, canvas: &Canvas, theme: &Theme) {
        for (i, machine) in self.machines.iter().enumerate() {
            let row = self.area(Target::Row(i));
            if row.bottom() < ROWS_TOP || row.y > ROWS_BOTTOM {
                continue;
            }
            if i == self.chosen {
                canvas.fill(row, RADIUS, theme.subtle_hovered);
                let mark = Rect::new(row.x, row.y + 16.0, 3.0, 16.0);
                canvas.fill(mark, 1.5, theme.accent);
            } else {
                canvas.subtle(row, self.look(Target::Row(i)), theme);
            }
            let is_off = machine.state == State::Stopped;
            let colour = if is_off { theme.text } else { theme.accent };
            canvas.icon('\u{E977}', Rect { width: 48.0, ..row }, Font::LargeIcon, colour);
            let text = Rect::new(row.x + 48.0, row.y + 6.0, row.width - 52.0, 20.0);
            canvas.text(&machine.name, text, Font::Body, Align::Left, theme.text);
            let text = Rect { y: row.y + 26.0, height: 16.0, ..text };
            let state = machine.state_text();
            canvas.text(&state, text, Font::Caption, Align::Left, theme.text_secondary);
        }
        // Covers rows that are scrolled out.
        let above = Rect::new(0.0, 0.0, LIST_WIDTH, ROWS_TOP - 4.0);
        canvas.fill(above, 0.0, theme.background);
        let below = Rect::new(0.0, ROWS_BOTTOM, LIST_WIDTH, HEIGHT - ROWS_BOTTOM);
        canvas.fill(below, 0.0, theme.background);
        let look = self.look(Target::New);
        canvas.button(self.area(Target::New), "New virtual machine", false, look, theme);
        let androids = self.area(Target::Androids);
        canvas.subtle(androids, self.look(Target::Androids), theme);
        canvas.icon('\u{E8EA}', Rect { width: 48.0, ..androids }, Font::Icon, theme.text);
        let text = Rect { x: androids.x + 48.0, width: androids.width - 52.0, ..androids };
        canvas.text("Your Androids", text, Font::Body, Align::Left, theme.text);
    }

    fn draw_machine(&self, machine: &Machine, canvas: &Canvas, theme: &Theme) {
        canvas.text(&machine.name, Self::name_area(), Font::Title, Align::Left, theme.text);
        let state = Rect::new(LEFT, 54.0, RIGHT - LEFT, 16.0);
        let text = machine.state_text();
        canvas.text(&text, state, Font::Caption, Align::Left, theme.text_secondary);
        let main = machine.main_action().unwrap_or(Action::Start).text();
        canvas.button(self.area(Target::Main), main, true, self.look(Target::Main), theme);
        canvas.button(self.area(Target::More), "More", false, self.look(Target::More), theme);
        for (card, icon, title, explanation) in CARDS {
            let area = Self::card_area(card);
            canvas.fill(area, RADIUS, theme.card);
            canvas.outline(area, RADIUS, 1.0, theme.card_edge);
            let icon_area = Rect::new(area.x + 16.0, area.y, 20.0, CARD_HEIGHT);
            canvas.icon(icon, icon_area, Font::LargeIcon, theme.text);
            let text = Rect::new(area.x + 56.0, area.y + 9.0, 232.0, 20.0);
            canvas.text(title, text, Font::Body, Align::Left, theme.text);
            let text = Rect { y: area.y + 30.0, height: 16.0, ..text };
            canvas.text(explanation, text, Font::Caption, Align::Left, theme.text_secondary);
            self.draw_box(machine, card, canvas, theme);
        }
    }

    fn draw_box(&self, machine: &Machine, card: Card, canvas: &Canvas, theme: &Theme) {
        let target = Target::Card(card);
        let area = self.area(target);
        let text = Rect { x: area.x + 11.0, width: area.width - 40.0, ..area };
        if let (Card::Disk, Some((size, taken))) = (card, machine.disk) {
            let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
            let size = format!("{:.0} GB, {:.1} GB used", gb(size), gb(taken));
            canvas.text(&size, text, Font::Body, Align::Left, theme.text);
            return;
        }
        let look = self.look(target);
        let (fill, colour) = match look {
            Look::Normal => (theme.control, theme.text),
            Look::Hovered => (theme.control_hovered, theme.text),
            Look::Pressed => (theme.control_pressed, theme.text_secondary),
            Look::Disabled => (theme.control_pressed, theme.text_disabled),
        };
        canvas.fill(area, RADIUS, fill);
        canvas.outline(area, RADIUS, 1.0, theme.control_edge);
        let (lines, selected) = self.lines(target);
        let now = selected.and_then(|line| lines.get(line)).map_or("", |line| line);
        canvas.text(now, text, Font::Body, Align::Left, colour);
        let arrow = Rect { x: area.right() - 32.0, width: 32.0, ..area };
        let colour = if look == Look::Disabled { colour } else { theme.text_secondary };
        canvas.icon('\u{E70D}', arrow, Font::SmallIcon, colour);
    }

    fn draw_open(&self, canvas: &Canvas, theme: &Theme) {
        let (Some(list), Some((target, at))) = (self.list_area(), self.open) else { return };
        canvas.flyout(list, theme);
        let (lines, selected) = self.lines(target);
        for (line, text) in lines.iter().enumerate() {
            let area = self.area(Target::Line(line));
            canvas.subtle(area, self.look(Target::Line(line)), theme);
            if selected == Some(line) {
                canvas.fill(area, RADIUS, theme.subtle_hovered);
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

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

/// The usual choices, and the current one if the user has set an unusual one in the file.
fn with_current<T: PartialEq + Copy>(
    usual: &[T],
    current: Option<T>,
    is_allowed: impl Fn(&T) -> bool,
) -> Vec<T> {
    let mut choices: Vec<T> = usual.iter().copied().filter(is_allowed).collect();
    if let Some(current) = current.filter(|current| !choices.contains(current)) {
        choices.push(current);
    }
    choices
}

/// Something that takes a while, done by another thread.
struct Job {
    folder: PathBuf,
    /// The percentage that is copied. `None` for a deletion
    copied: Option<AtomicU32>,
    result: Mutex<Option<io::Result<()>>>,
}

struct Manager {
    window: HWND,
    home: PathBuf,
    page: Page,
    canvas: Option<Canvas>,
    jobs: Vec<Arc<Job>>,
    /// Machines that were just started
    started: Vec<(PathBuf, Instant)>,
    /// The box for a new name, and whose it is
    name_box: Option<(HWND, PathBuf)>,
}

thread_local! {
    // Used by the window's thread only.
    static MANAGER: RefCell<Option<Manager>> = const { RefCell::new(None) };
}

/// Tells copies to stop.
static STOP: AtomicBool = AtomicBool::new(false);

/// Shows the window until the user closes it.
pub fn run() -> Result<()> {
    unsafe {
        if let Ok(window) = FindWindowW(CLASS, None) {
            bring_to_front(window);
            return Ok(());
        }
        let home = machines::home();
        androids::remove_unfinished_in(&home);
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(manager_proc),
            hInstance: instance.into(),
            hIcon: LoadIconW(instance, PCWSTR(1 as *const _))?, // See build.rs
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let dpi = GetDpiForSystem();
        let [right, bottom] = [WIDTH, HEIGHT].map(|length| to_pixels(length, dpi));
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let mut outer = RECT { left: 0, top: 0, right, bottom };
        AdjustWindowRectExForDpi(&mut outer, style, false, WINDOW_EX_STYLE(0), dpi)?;
        let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
        let (x, y) = settings_window::centre(GetDesktopWindow(), width, height);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("AetherVM virtual machines"),
            style,
            x,
            y,
            width,
            height,
            None,
            None,
            instance,
            None,
        )?;
        fluent::colour_title_bar(window);
        MANAGER.set(Some(Manager {
            window,
            home,
            page: Page::new(settings::host_threads(), settings::host_memory()),
            canvas: None,
            jobs: Vec::new(),
            started: Vec::new(),
            name_box: None,
        }));
        refresh();
        SetTimer(window, TIMER, REFRESH_TIME, None);
        let _ = ShowWindow(window, SW_SHOW);

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let name_box = MANAGER.with_borrow(|m| m.as_ref()?.name_box.as_ref().map(|b| b.0));
            if message.message == WM_KEYDOWN && name_box == Some(message.hwnd) {
                let key = VIRTUAL_KEY(message.wParam.0 as u16);
                if matches!(key, VK_RETURN | VK_ESCAPE) {
                    end_rename(key == VK_RETURN);
                    continue;
                }
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

/// Brings the page up to date with the machines.
fn refresh() {
    let mut errors = Vec::new();
    MANAGER.with_borrow_mut(|manager| {
        let Some(manager) = manager else { return };
        manager.jobs.retain(|job| match job.result.lock().unwrap().take() {
            Some(Err(e)) => {
                let what = if job.copied.is_some() { "copied" } else { "deleted completely" };
                errors.push(format!("The virtual machine cannot be {what}: {e}"));
                false
            }
            result => result.is_none(),
        });
        manager.started.retain(|(folder, time)| {
            time.elapsed() < START_TIME && !androids::is_locked(folder)
        });
        let machines: Vec<_> = androids::list_folders(&manager.home)
            .into_iter()
            .map(|(folder, name)| {
                let job = manager.jobs.iter().find(|job| job.folder == folder);
                let state = match job.map(|job| &job.copied) {
                    Some(Some(done)) => State::Copying(done.load(Ordering::Relaxed)),
                    Some(None) => State::Deleting,
                    None if androids::is_locked(&folder) => {
                        if window_of(&folder).is_some() { State::Running } else { State::Starting }
                    }
                    None if manager.started.iter().any(|(it, _)| *it == folder) => State::Starting,
                    None => State::Stopped,
                };
                let disk = folder.join(androids::DISK).metadata().ok();
                let disk = disk.map(|disk| (disk.len(), androids::size(&folder)));
                Machine { config: Config::load(&folder), state, disk, folder, name }
            })
            .collect();
        let running = machines.iter().filter(|m| m.state == State::Running).count();
        let free = settings::free_memory();
        let note = format!("{running} running  ·  {free:.1} GB of Windows' memory is free");
        if manager.page.update(machines, note) {
            let _ = unsafe { InvalidateRect(manager.window, None, false) };
        }
    });
    for error in errors {
        show_error(&error);
    }
}

/// Must not be called while the manager is borrowed, as messages keep coming.
fn ask(text: &str, buttons: MESSAGEBOX_STYLE) -> bool {
    let window = MANAGER.with_borrow(|manager| manager.as_ref().map(|manager| manager.window));
    let answer = unsafe {
        MessageBoxW(window.unwrap_or_default(), &HSTRING::from(text), w!("AetherVM"), buttons)
    };
    answer == IDYES
}

fn show_error(text: &str) {
    ask(text, MB_OK | MB_ICONWARNING);
}

fn carry_out(outcome: Outcome) {
    if outcome == Outcome::Nothing {
        return;
    }
    let found = MANAGER.with_borrow(|manager| {
        let manager = manager.as_ref()?;
        Some((manager.window, manager.home.clone(), manager.page.machine().cloned()))
    });
    let Some((window, home, machine)) = found else { return };
    let result = match (outcome, machine) {
        (Outcome::New, _) => add(window, &home),
        (Outcome::Androids, _) => start_program(&["--manager".as_ref()])
            .map_err(|e| format!("Cannot show the Androids: {e}")),
        (Outcome::PickDisc, Some(mut machine)) => match file_dialog::pick_disc(window) {
            Some(disc) => {
                machine.config.disc = Some(disc);
                save(&machine)
            }
            None => Ok(()),
        },
        (Outcome::Save, Some(machine)) => save(&machine),
        (Outcome::Do(action), Some(machine)) => act(window, home, machine, action),
        _ => Ok(()),
    };
    refresh();
    if let Err(e) = result {
        show_error(&e);
    }
}

fn save(machine: &Machine) -> std::result::Result<(), String> {
    // The dialog for the disc may have been open for long.
    if androids::is_locked(&machine.folder) {
        return Err(format!("Shut {} down before you change it.", machine.name));
    }
    let saved = machine.config.save(&machine.folder);
    saved.map_err(|e| format!("The settings cannot be saved: {e}"))
}

/// Adds a machine, and lets the user name it.
fn add(window: HWND, home: &Path) -> std::result::Result<(), String> {
    let name = machines::free_name(home, "Linux");
    let folder = machines::create(home, &name)
        .map_err(|e| format!("Cannot make another virtual machine: {e}"))?;
    refresh();
    with_page(|page| {
        if let Some(i) = page.machines.iter().position(|machine| machine.folder == folder) {
            page.choose(i);
        }
        Outcome::Nothing
    });
    start_rename(window, folder, &name);
    Ok(())
}

fn act(
    window: HWND,
    home: PathBuf,
    machine: Machine,
    action: Action,
) -> std::result::Result<(), String> {
    let Machine { folder, name, config, .. } = machine;
    let tell = |message: u32| {
        if let Some(screen) = window_of(&folder) {
            let _ = unsafe { PostMessageW(screen, message, WPARAM(0), LPARAM(0)) };
        }
    };
    match action {
        Action::Start => {
            let needed = config.memory_mb as f64 / 1024.0;
            let free = settings::free_memory();
            let question = format!(
                "{name} needs {needed} GB of memory, but Windows has only {free:.1} GB free. \
                 Everything may become slow.\n\nStart it anyway?"
            );
            if free < needed && !ask(&question, MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) {
                return Ok(());
            }
            machines::start(&folder)
                .map_err(|e| format!("{name} cannot start: {e}"))?;
            MANAGER.with_borrow_mut(|manager| {
                if let Some(manager) = manager {
                    manager.started.push((folder, Instant::now()));
                }
            });
        }
        Action::Show => window_of(&folder).into_iter().for_each(bring_to_front),
        Action::ShutDown => tell(WM_SHUT_DOWN),
        Action::SwitchOff => {
            let question = format!(
                "Switch {name} off at once?\n\nThis is like pulling the plug: whatever is not \
                 saved in it is lost."
            );
            if ask(&question, MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) {
                tell(WM_SWITCH_OFF);
            }
        }
        Action::Rename => start_rename(window, folder, &name),
        Action::Copy => {
            let copy_name = machines::free_name(&home, &format!("{name} copy"));
            let source = folder.clone();
            start_job(folder, Some(AtomicU32::new(0)), move |job| {
                androids::copy_into(&home, &source, &copy_name, |done| {
                    let percent = (done * 100.0) as u32;
                    job.copied.as_ref().unwrap().store(percent, Ordering::Relaxed);
                    !STOP.load(Ordering::Relaxed)
                })
            });
        }
        Action::Delete => {
            let question = format!(
                "Delete {name}?\n\nIts disk with everything on it is deleted for good. This \
                 cannot be undone. Disc images stay."
            );
            if ask(&question, MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) {
                let target = folder.clone();
                start_job(folder, None, move |_| machines::delete(&home, &target));
            }
        }
    }
    Ok(())
}

fn start_job(
    folder: PathBuf,
    copied: Option<AtomicU32>,
    work: impl FnOnce(&Job) -> io::Result<()> + Send + 'static,
) {
    let job = Arc::new(Job { folder, copied, result: Mutex::default() });
    MANAGER.with_borrow_mut(|manager| {
        manager.iter_mut().for_each(|manager| manager.jobs.push(Arc::clone(&job)));
    });
    thread::spawn(move || {
        let result = work(&job);
        *job.result.lock().unwrap() = Some(result);
    });
}

/// Puts a box over the chosen machine's name, for a new one.
fn start_rename(window: HWND, folder: PathBuf, name: &str) {
    end_rename(true);
    let area = Page::name_area();
    let area = Rect { x: area.x + 6.0, y: area.y + 10.0, ..area };
    let Some(name_box) = name_box::show(window, area, name) else { return };
    MANAGER.with_borrow_mut(|manager| {
        manager.iter_mut().for_each(|m| m.name_box = Some((name_box, folder.clone())));
    });
    name_box::focus(name_box);
}

/// Removes the box for a new name, and uses what is in it if `keep` is set.
fn end_rename(keep: bool) {
    // Taken first, as removing the box takes its focus, which ends up here again.
    let name_box = MANAGER.with_borrow_mut(|manager| manager.as_mut()?.name_box.take());
    let Some((name_box, folder)) = name_box else { return };
    let name = name_box::take(name_box);
    if keep {
        if let Err(e) = androids::rename(&folder, &name) {
            show_error(&format!("The name cannot be changed: {e}"));
        } else if let Some(screen) = window_of(&folder) {
            let title = HSTRING::from(androids::title(&folder));
            let _ = unsafe { SetWindowTextW(screen, &title) };
        }
    }
    refresh();
}

/// Lets `change` work on the page, and draws it again.
fn with_page(change: impl FnOnce(&mut Page) -> Outcome) -> Outcome {
    MANAGER.with_borrow_mut(|manager| {
        let Some(manager) = manager else { return Outcome::Nothing };
        let _ = unsafe { InvalidateRect(manager.window, None, false) };
        change(&mut manager.page)
    })
}

/// Whether the window may close: not in the middle of a copy without asking.
fn may_close() -> bool {
    let busy = || {
        MANAGER.with_borrow(|manager| {
            let mut jobs = manager.iter().flat_map(|manager| &manager.jobs);
            jobs.any(|job| job.result.lock().unwrap().is_none())
        })
    };
    let question = "A virtual machine is still being copied or deleted.\n\nStop copying and close?";
    if busy() && !ask(question, MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2) {
        return false;
    }
    STOP.store(true, Ordering::Relaxed);
    // The unfinished copy is removed.
    for _ in 0..100 {
        if !busy() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    true
}

extern "system" fn manager_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let point = || {
        let scale = 96.0 / unsafe { GetDpiForWindow(window) } as f32;
        (l.0 as i16 as f32 * scale, (l.0 >> 16) as i16 as f32 * scale)
    };
    unsafe {
        match message {
            WM_PAINT => MANAGER.with_borrow_mut(|manager| {
                let Some(manager) = manager else { return };
                let theme = Theme::current();
                fluent::paint(window, &mut manager.canvas, Some(theme.background), |canvas| {
                    manager.page.draw(canvas, &theme)
                });
            }),
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_TIMER => refresh(),
            WM_SETTINGCHANGE => {
                // Perhaps the theme
                fluent::colour_title_bar(window);
                let _ = InvalidateRect(window, None, false);
            }
            WM_CTLCOLOREDIT => return name_box::colour(w),
            WM_COMMAND if (w.0 >> 16) as u32 == EN_KILLFOCUS => end_rename(true),
            WM_MOUSEMOVE => {
                with_page(|page| {
                    page.hovered = page.target_at(point());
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
            WM_MOUSEWHEEL => {
                let turned = (w.0 >> 16) as i16 as f32 / WHEEL_DELTA as f32;
                with_page(|page| {
                    page.scroll(-turned * ROW_DISTANCE);
                    Outcome::Nothing
                });
            }
            WM_LBUTTONDOWN => {
                let _ = SetFocus(window); // Ends typing a name.
                SetCapture(window);
                with_page(|page| {
                    page.press(point());
                    Outcome::Nothing
                });
            }
            WM_LBUTTONUP => {
                let outcome = with_page(|page| page.release(point()));
                let _ = ReleaseCapture();
                carry_out(outcome);
            }
            WM_KEYDOWN => {
                let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
                carry_out(with_page(|page| page.press_key(VIRTUAL_KEY(w.0 as u16), back)));
            }
            WM_CLOSE => {
                end_rename(true);
                if may_close() {
                    let _ = DestroyWindow(window);
                }
            }
            WM_DESTROY => {
                drop(MANAGER.take());
                PostQuitMessage(0);
            }
            _ => return DefWindowProcW(window, message, w, l),
        }
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(i: usize, state: State) -> Machine {
        let config = Config::default();
        let (folder, name) = (i.to_string().into(), format!("Linux {i}"));
        Machine { folder, name, config, state, disk: None }
    }

    fn page(states: &[State]) -> Page {
        let mut page = Page::new(8, 16);
        page.update(list(states), String::new());
        page
    }

    fn list(states: &[State]) -> Vec<Machine> {
        states.iter().enumerate().map(|(i, &state)| machine(i, state)).collect()
    }

    fn click(page: &mut Page, target: Target) -> Outcome {
        let area = page.area(target);
        let point = (area.x + area.width / 2.0, area.y + area.height / 2.0);
        page.press(point);
        page.release(point)
    }

    /// Clicks on a card and then on a line of its list.
    fn pick(page: &mut Page, card: Card, text: &str) -> Outcome {
        click(page, Target::Card(card));
        let line = page.lines(Target::Card(card)).0.iter().position(|line| line == text);
        click(page, Target::Line(line.unwrap()))
    }

    #[test]
    fn settings_change_only_while_the_machine_is_off() {
        let mut page = page(&[State::Stopped, State::Running]);
        assert_eq!(pick(&mut page, Card::Memory, "4 GB"), Outcome::Save);
        assert_eq!(pick(&mut page, Card::Cores, "1 core"), Outcome::Save);
        assert_eq!(pick(&mut page, Card::Disk, "40 GB"), Outcome::Save);
        assert_eq!(pick(&mut page, Card::Screen, "1920 × 1080"), Outcome::Save);
        assert_eq!(pick(&mut page, Card::Network, "Not connected"), Outcome::Save);
        assert_eq!(pick(&mut page, Card::Disc, "Choose a file..."), Outcome::PickDisc);
        let config = Config {
            cores: 1,
            memory_mb: 4096,
            disk_gb: 40,
            screen: (1920, 1080),
            disc: None,
            network: false,
        };
        assert_eq!(page.machines[0].config, config);

        page.machines[0].config.disc = Some("C:\\a\\linux.iso".into());
        assert_eq!(page.lines(Target::Card(Card::Disc)).1, Some(1));
        // Choosing the same disc again changes nothing.
        assert_eq!(pick(&mut page, Card::Disc, "linux.iso"), Outcome::Nothing);
        assert_eq!(pick(&mut page, Card::Disc, "No disc"), Outcome::Save);
        assert_eq!(page.machines[0].config.disc, None);

        // A disk that exists keeps its size.
        page.machines[0].disk = Some((1, 1));
        click(&mut page, Target::Card(Card::Disk));
        assert_eq!(page.open, None);

        click(&mut page, Target::Row(1));
        for (card, ..) in CARDS {
            click(&mut page, Target::Card(card));
            assert_eq!(page.open, None);
        }
    }

    #[test]
    fn buttons_depend_on_the_state() {
        let mut page = page(&[State::Running, State::Stopped, State::Copying(5)]);
        assert_eq!(click(&mut page, Target::Main), Outcome::Do(Action::Show));
        click(&mut page, Target::More);
        assert_eq!(click(&mut page, Target::Line(1)), Outcome::Do(Action::ShutDown));
        click(&mut page, Target::Row(1));
        assert_eq!(click(&mut page, Target::Main), Outcome::Do(Action::Start));
        click(&mut page, Target::More);
        assert_eq!(click(&mut page, Target::Line(2)), Outcome::Do(Action::Delete));
        click(&mut page, Target::Row(2));
        assert_eq!(click(&mut page, Target::Main), Outcome::Nothing);
        click(&mut page, Target::More);
        assert_eq!(page.open, None);
        assert_eq!(click(&mut page, Target::New), Outcome::New);
        assert_eq!(click(&mut page, Target::Androids), Outcome::Androids);
    }

    #[test]
    fn an_open_menu_never_acts_on_another_machine() {
        let mut page = page(&[State::Stopped; 3]);
        click(&mut page, Target::Row(1));
        click(&mut page, Target::More);
        // The chosen machine stays chosen when an earlier one goes.
        let mut fewer = list(&[State::Stopped; 3]);
        fewer.remove(0);
        page.update(fewer.clone(), String::new());
        assert_eq!((page.open, page.machine().unwrap().name.as_str()), (None, "Linux 1"));
        // Nor does the menu do something else because the state changed.
        click(&mut page, Target::More);
        fewer[0].state = State::Running;
        page.update(fewer.clone(), String::new());
        assert_eq!(page.open, None);
        // Going away itself makes room for the next one.
        fewer.remove(0);
        page.update(fewer, String::new());
        assert_eq!(page.machine().unwrap().name, "Linux 2");
        page.update(Vec::new(), String::new());
        assert_eq!((page.machine(), page.targets()), (None, vec![Target::New, Target::Androids]));
    }

    #[test]
    fn everything_fits_and_scrolls() {
        let mut page = page(&[State::Stopped; 12]);
        assert_eq!(click(&mut page, Target::Row(11)), Outcome::Nothing);
        assert_eq!(page.chosen, 0);
        page.choose(11);
        assert!(page.area(Target::Row(11)).bottom() <= ROWS_BOTTOM);
        for target in [Target::More].into_iter().chain(CARDS.map(|card| Target::Card(card.0))) {
            click(&mut page, target);
            let list = page.list_area().unwrap();
            assert!(list.y >= 8.0 && list.bottom() <= HEIGHT, "{target:?}: {list:?}");
            page.open = None;
        }
    }

    #[test]
    fn the_keyboard_reaches_everything() {
        let mut page = page(&[State::Stopped, State::Stopped]);
        page.press_key(VK_TAB, false); // Shows the focus, which is at the button for a new one.
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::New);
        page.press_key(VK_DOWN, false);
        page.press_key(VK_DOWN, false);
        assert_eq!(page.chosen, 1);
        page.press_key(VK_TAB, false);
        page.press_key(VK_TAB, false);
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Do(Action::Start));
        for key in [VK_TAB, VK_TAB, VK_TAB, VK_RETURN, VK_DOWN] {
            assert_eq!(page.press_key(key, false), Outcome::Nothing);
        }
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Save);
        assert_eq!(page.machines[1].config.memory_mb, 3072);
    }
}
