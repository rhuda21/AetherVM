//! The window with the user's virtual machines: a list, and an overview of the chosen one beside
//! it. Its settings have a window of their own. Every machine that runs is a program of its own.
//! Androids are not in the list; they have their own window and settings.

use crate::dialog::{self, Dialog, Kind};
use crate::file_dialog;
use crate::identity;
use crate::places;
use crate::androids;
use crate::fluent::{self, Align, Canvas, Font, Look, RADIUS, Rect, Theme};
use crate::machine_screen::{WM_SHUT_DOWN, WM_SWITCH_OFF};
use crate::machine_settings::{self, SECTIONS, Section, Subject};
use crate::machines::{self, Config, DiskType};
use crate::manager::{bring_to_front, start_program, to_pixels, window_of};
use crate::settings;
use crate::settings_window;
use crate::snapshots;
use crate::updates;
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
use windows::core::{PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM machines");
const TIMER: usize = 1;
const REFRESH_TIME: u32 = 500;
/// How long a machine may take from the click until it is in use.
const START_TIME: Duration = Duration::from_secs(5);

// In units of 1/96 inch
const WIDTH: f32 = 820.0;
const HEIGHT: f32 = 580.0;
const TOOLS_HEIGHT: f32 = 56.0;
const LIST_WIDTH: f32 = 240.0;
const ROWS_TOP: f32 = TOOLS_HEIGHT + 8.0;
const ROWS_BOTTOM: f32 = HEIGHT - 56.0;
const ROW_HEIGHT: f32 = 48.0;
const ROW_DISTANCE: f32 = 52.0;
const LEFT: f32 = LIST_WIDTH + 16.0;
const RIGHT: f32 = WIDTH - 16.0;
const CARDS_TOP: f32 = TOOLS_HEIGHT + 16.0;
const CARD_GAP: f32 = 6.0;
/// The height of a line in a card, and what is above and below all of them
const FACT_HEIGHT: f32 = 22.0;
const CARD_INSET: f32 = 10.0;
const LINE_HEIGHT: f32 = 34.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Stopped,
    /// Runs, but has no window yet.
    Starting,
    Running,
    /// Being copied; the percentage that is done
    Copying(u32),
    /// The same while it goes to another folder
    Moving(u32),
    /// The disk is joined after a snapshot was deleted; the percentage that is done
    TidyingUp(u32),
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
enum Action {
    Start,
    Show,
    ShutDown,
    SwitchOff,
    Copy,
    Move,
    Snapshots,
    Delete,
}

impl Action {
    fn text(self) -> &'static str {
        match self {
            Action::Start => "Start",
            Action::Show => "Show",
            Action::ShutDown => "Shut down",
            Action::SwitchOff => "Switch off at once",
            Action::Copy => "Copy",
            Action::Move => "Move",
            Action::Snapshots => "Snapshots",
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
            State::Stopped => &[Action::Copy, Action::Move, Action::Snapshots, Action::Delete],
            State::Running => &[Action::ShutDown, Action::SwitchOff],
            _ => &[],
        }
    }

    fn has_settings(&self) -> bool {
        !matches!(self.state, State::Copying(_) | State::Moving(_) | State::TidyingUp(_) | State::Deleting)
    }

    fn state_text(&self) -> String {
        match self.state {
            State::Stopped => "Off".into(),
            State::Starting => "Starting".into(),
            State::Running => "Running".into(),
            State::Copying(done) => format!("Copying, {done}%"),
            State::Moving(done) => format!("Moving, {done}%"),
            State::TidyingUp(done) => format!("Tidying up, {done}%"),
            State::Deleting => "Deleting".into(),
        }
    }

    /// What the overview says about a section.
    fn facts(&self, section: Section) -> Vec<(&'static str, String)> {
        let config = &self.config;
        match section {
            Section::General => vec![("Name", self.name.clone()), ("State", self.state_text())],
            Section::System => vec![
                ("Memory", machine_settings::memory_text(config.memory_mb)),
                ("Processor", machine_settings::cores_text(config.cores)),
                ("Start with", machine_settings::start_text(config.start)),
                ("Boot order", machine_settings::boot_order_text(&config.boot_order)),
            ],
            Section::Display => {
                let acceleration = match (config.gpu, config.opengl) {
                    (false, _) => "Off",
                    (true, false) => "On",
                    (true, true) => "On, with OpenGL and the desktop",
                };
                let mut screen = machine_settings::screen_text(config.screen);
                if config.follow_window {
                    screen += ", resizes with the window";
                }
                vec![
                    ("Screen", screen),
                    ("3D acceleration", acceleration.into()),
                ]
            }
            Section::Storage => {
                let mut disk = machine_settings::disk_text(config.disk_gb, self.disk);
                if !config.has_disk {
                    disk = machine_settings::NO_DISK.into();
                } else {
                    disk += match config.disk_type {
                        DiskType::Virtio => "",
                        DiskType::Sata => ", SATA",
                        DiskType::Ide => ", IDE",
                    };
                }
                vec![
                    ("Disc", machine_settings::disc_text(config.disc.as_deref())),
                    ("Disk", disk),
                ]
            }
            Section::Network => {
                vec![("Connection", machine_settings::network_text(config))]
            }
            Section::Sound => {
                vec![("Sound card", machine_settings::sound_card_text(config.sound))]
            }
            Section::Sharing => {
                vec![("Folder", machine_settings::share_text(config))]
            }
        }
    }
}

/// Something the user can operate.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    New,
    Settings,
    Main,
    More,
    /// A machine in the list
    Row(usize),
    Androids,
    /// Tells where machines are kept, and changes it.
    Places,
    /// Looks for an update of AetherVM.
    Updates,
    /// A card of the overview, which leads to these settings
    Card(Section),
    /// A line of the open menu
    Line(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Nothing,
    New,
    Androids,
    Places,
    Updates,
    Settings(Section),
    Do(Action),
}

/// What the window shows, and how it reacts.
struct Page {
    machines: Vec<Machine>,
    /// The machine the overview is about
    chosen: usize,
    note: String,
    /// How far the list is scrolled down
    scrolled: f32,
    /// The line the keyboard is at if the menu is open
    open: Option<usize>,
    hovered: Option<Target>,
    pressed: Option<Target>,
    focus: Target,
    show_focus: bool,
}

impl Page {
    fn new() -> Self {
        Self {
            machines: Vec::new(),
            chosen: 0,
            note: String::new(),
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

    fn card_area(&self, section: Section) -> Rect {
        let height = |section| {
            let facts = self.machine().map_or(0, |machine| machine.facts(section).len());
            facts as f32 * FACT_HEIGHT + 2.0 * CARD_INSET
        };
        let above = SECTIONS.into_iter().take(section as usize);
        let y = CARDS_TOP + above.map(|above| height(above.0) + CARD_GAP).sum::<f32>();
        Rect::new(LEFT, y, RIGHT - LEFT, height(section))
    }

    fn area(&self, target: Target) -> Rect {
        let tool = |x, width| Rect::new(x, 12.0, width, 36.0);
        match target {
            Target::New => tool(8.0, 96.0),
            Target::Settings => tool(112.0, 112.0),
            Target::Main => tool(LEFT, 104.0),
            Target::More => tool(LEFT + 112.0, 96.0),
            Target::Row(i) => {
                let y = ROWS_TOP + i as f32 * ROW_DISTANCE - self.scrolled;
                Rect::new(8.0, y, LIST_WIDTH - 16.0, ROW_HEIGHT)
            }
            Target::Androids => Rect::new(8.0, HEIGHT - 44.0, LIST_WIDTH - 96.0, 32.0),
            Target::Places => Rect::new(LIST_WIDTH - 84.0, HEIGHT - 44.0, 36.0, 32.0),
            Target::Updates => Rect::new(LIST_WIDTH - 44.0, HEIGHT - 44.0, 36.0, 32.0),
            Target::Card(section) => self.card_area(section),
            Target::Line(line) => {
                let menu = self.menu_area();
                let y = menu.y + 4.0 + line as f32 * LINE_HEIGHT;
                Rect::new(menu.x + 4.0, y + 1.0, menu.width - 8.0, LINE_HEIGHT - 2.0)
            }
        }
    }

    fn menu(&self) -> &'static [Action] {
        self.machine().map_or(&[], Machine::menu)
    }

    fn menu_area(&self) -> Rect {
        let button = self.area(Target::More);
        let height = self.menu().len() as f32 * LINE_HEIGHT + 8.0;
        Rect::new(button.x, button.bottom() + 4.0, 172.0, height)
    }

    fn is_enabled(&self, target: Target) -> bool {
        let machine = self.machine();
        match target {
            Target::New | Target::Androids | Target::Places | Target::Updates => true,
            Target::Row(i) => i < self.machines.len(),
            Target::Main => machine.is_some_and(|machine| machine.main_action().is_some()),
            Target::More => !self.menu().is_empty(),
            Target::Settings | Target::Card(_) => machine.is_some_and(Machine::has_settings),
            Target::Line(_) => self.open.is_some(),
        }
    }

    /// Everything that can be operated while no menu is open.
    fn targets(&self) -> Vec<Target> {
        [Target::New, Target::Settings, Target::Main, Target::More]
            .into_iter()
            .chain((0..self.machines.len()).map(Target::Row))
            .chain([Target::Androids, Target::Places, Target::Updates])
            .chain(SECTIONS.map(|section| Target::Card(section.0)))
            .filter(|&target| self.is_enabled(target))
            .collect()
    }

    fn target_at(&self, point: (f32, f32)) -> Option<Target> {
        if self.open.is_some() {
            let mut lines = (0..self.menu().len()).map(Target::Line);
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
            None if !self.menu_area().contains(point) => self.open = None,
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

    /// Handles the second press of a double click: starts or shows the machine under the mouse.
    fn press_again(&mut self, point: (f32, f32)) -> Outcome {
        match self.target_at(point) {
            Some(Target::Row(i)) => {
                self.choose(i);
                self.activate(Target::Main)
            }
            _ => {
                self.press(point);
                Outcome::Nothing
            }
        }
    }

    fn activate(&mut self, target: Target) -> Outcome {
        if !self.is_enabled(target) {
            return Outcome::Nothing;
        }
        match target {
            Target::New => return Outcome::New,
            Target::Androids => return Outcome::Androids,
            Target::Places => return Outcome::Places,
            Target::Updates => return Outcome::Updates,
            Target::Settings => return Outcome::Settings(Section::General),
            Target::Card(section) => return Outcome::Settings(section),
            Target::Row(i) => self.choose(i),
            Target::Main => {
                if let Some(action) = self.machine().and_then(Machine::main_action) {
                    return Outcome::Do(action);
                }
            }
            Target::More => self.open = Some(0),
            Target::Line(line) => {
                self.open = None;
                return self.menu().get(line).map_or(Outcome::Nothing, |&it| Outcome::Do(it));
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
            VK_RETURN | VK_SPACE => return self.activate(self.open.map_or(self.focus, Target::Line)),
            VK_ESCAPE => {
                self.open = None;
                return Outcome::Nothing;
            }
            _ => return Outcome::Nothing,
        };
        if let Some(line) = self.open {
            let count = self.menu().len() as isize;
            self.open = Some((line as isize + step).rem_euclid(count.max(1)) as usize);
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
        self.draw_tools(canvas, theme);
        // Its other corners are outside the window.
        let layer = Rect::new(LIST_WIDTH, TOOLS_HEIGHT, WIDTH, HEIGHT);
        canvas.fill(layer, 8.0, theme.layer);
        canvas.outline(layer, 8.0, 1.0, theme.card_edge);
        match self.machine() {
            Some(machine) => self.draw_overview(machine, canvas, theme),
            None => {
                let text = Rect::new(LEFT, 200.0, RIGHT - LEFT, 40.0);
                canvas.text("No virtual machines yet", text, Font::Title, Align::Centre, theme.text);
                let text = Rect { y: 244.0, height: 20.0, ..text };
                let hint = "Click New and choose the disc image of a Linux.";
                canvas.text(hint, text, Font::Body, Align::Centre, theme.text_secondary);
            }
        }
        let note = Rect::new(LEFT, HEIGHT - 40.0, RIGHT - LEFT, 32.0);
        canvas.text(&self.note, note, Font::Caption, Align::Left, theme.text_secondary);
        if self.show_focus && self.open.is_none() {
            canvas.outline(self.area(self.focus).grow(2.0), RADIUS + 2.0, 2.0, theme.text);
        }
        if let Some(at) = self.open {
            canvas.flyout(self.menu_area(), theme);
            for (i, action) in self.menu().iter().enumerate() {
                let line = Target::Line(i);
                let (area, focused) = (self.area(line), self.show_focus && i == at);
                canvas.list_line(area, action.text(), false, focused, self.look(line), theme);
            }
        }
    }

    fn draw_tools(&self, canvas: &Canvas, theme: &Theme) {
        let main = self.machine().and_then(Machine::main_action).unwrap_or(Action::Start);
        let main_icon = if main == Action::Show { '\u{E8A7}' } else { '\u{E768}' };
        for (target, icon, text) in [
            (Target::New, '\u{E710}', "New"),
            (Target::Settings, '\u{E713}', "Settings"),
            (Target::Main, main_icon, main.text()),
            (Target::More, '\u{E712}', "More"),
        ] {
            let (area, look) = (self.area(target), self.look(target));
            let is_main = target == Target::Main;
            canvas.button(area, "", is_main, look, theme);
            let colour = match (is_main, look == Look::Disabled) {
                (true, true) => theme.on_accent_disabled,
                (true, false) => theme.on_accent,
                (false, true) => theme.text_disabled,
                (false, false) => theme.text,
            };
            canvas.icon(icon, Rect { width: 40.0, ..area }, Font::Icon, colour);
            let text_area = Rect { x: area.x + 40.0, width: area.width - 44.0, ..area };
            canvas.text(text, text_area, Font::Body, Align::Left, colour);
        }
    }

    fn draw_list(&self, canvas: &Canvas, theme: &Theme) {
        for (i, machine) in self.machines.iter().enumerate() {
            let row = self.area(Target::Row(i));
            if row.bottom() < ROWS_TOP || row.y > ROWS_BOTTOM {
                continue;
            }
            if i == self.chosen {
                canvas.fill(row, RADIUS, theme.subtle_hovered);
                canvas.mark(row, theme);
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
        canvas.fill(Rect::new(0.0, 0.0, LIST_WIDTH, ROWS_TOP - 4.0), 0.0, theme.background);
        let below = Rect::new(0.0, ROWS_BOTTOM, LIST_WIDTH, HEIGHT - ROWS_BOTTOM);
        canvas.fill(below, 0.0, theme.background);
        let androids = self.area(Target::Androids);
        canvas.subtle(androids, self.look(Target::Androids), theme);
        canvas.icon('\u{E8EA}', Rect { width: 48.0, ..androids }, Font::Icon, theme.text);
        let text = Rect { x: androids.x + 48.0, width: androids.width - 52.0, ..androids };
        canvas.text("Your Androids", text, Font::Body, Align::Left, theme.text);
        for (target, icon) in [(Target::Places, '\u{E8B7}'), (Target::Updates, '\u{E895}')] {
            let area = self.area(target);
            canvas.subtle(area, self.look(target), theme);
            canvas.icon(icon, area, Font::Icon, theme.text);
        }
    }

    fn draw_overview(&self, machine: &Machine, canvas: &Canvas, theme: &Theme) {
        for (section, icon, title) in SECTIONS {
            let area = self.card_area(section);
            canvas.fill(area, RADIUS, theme.card);
            canvas.outline(area, RADIUS, 1.0, theme.card_edge);
            canvas.subtle(area, self.look(Target::Card(section)), theme);
            let line = Rect { y: area.y + CARD_INSET, height: FACT_HEIGHT, ..area };
            canvas.icon(icon, Rect { width: 48.0, ..line }, Font::Icon, theme.text);
            let text = Rect { x: area.x + 48.0, width: 100.0, ..line };
            canvas.text(title, text, Font::Body, Align::Left, theme.text);
            for (i, (label, value)) in machine.facts(section).into_iter().enumerate() {
                let y = line.y + i as f32 * FACT_HEIGHT;
                let text = Rect { x: area.x + 152.0, y, width: 116.0, ..line };
                canvas.text(label, text, Font::Body, Align::Left, theme.text_secondary);
                let x = text.right();
                let text = Rect { x, width: area.right() - 12.0 - x, ..text };
                canvas.text(&value, text, Font::Body, Align::Left, theme.text);
            }
        }
    }
}

/// What a machine is after `snapshots::tidy`
const TIDIED_UP: &str = "tidied up after its snapshot";
/// And after `places::move_to`
const MOVED: &str = "moved completely";

/// Something that takes a while, done by another thread.
struct Job {
    folder: PathBuf,
    /// The percentage that is copied. `None` for a deletion
    copied: Option<AtomicU32>,
    /// For an error: what it cannot be
    what: &'static str,
    result: Mutex<Option<io::Result<()>>>,
}

struct Manager {
    window: HWND,
    /// The folders with machines, and first the one for new ones
    homes: Vec<PathBuf>,
    page: Page,
    canvas: Option<Canvas>,
    jobs: Vec<Arc<Job>>,
    /// Machines that were just started
    started: Vec<(PathBuf, Instant)>,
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
        let homes = places::all(&machines::images());
        for home in &homes {
            androids::remove_unfinished_in(home);
            for (folder, _) in androids::list_folders(home) {
                identity::of(&folder); // Saves it if this is an older machine.
            }
        }
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_DBLCLKS,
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
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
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
            homes,
            page: Page::new(),
            canvas: None,
            jobs: Vec::new(),
            started: Vec::new(),
        }));
        refresh();
        SetTimer(window, TIMER, REFRESH_TIME, None);
        let _ = ShowWindow(window, SW_SHOW);

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if machine_settings::take_key(&message) {
                continue;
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
                errors.push(format!("The virtual machine cannot be {}: {e}", job.what));
                false
            }
            result => result.is_none(),
        });
        manager.started.retain(|(folder, time)| {
            time.elapsed() < START_TIME && !androids::is_locked(folder)
        });
        let machines: Vec<_> = manager
            .homes
            .iter()
            .flat_map(|home| androids::list_folders(home))
            .map(|(folder, name)| {
                let job = manager.jobs.iter().find(|job| job.folder == folder);
                let state = match job.map(|job| &job.copied) {
                    Some(Some(done)) if job.is_some_and(|job| job.what == TIDIED_UP) => {
                        State::TidyingUp(done.load(Ordering::Relaxed))
                    }
                    Some(Some(done)) if job.is_some_and(|job| job.what == MOVED) => {
                        State::Moving(done.load(Ordering::Relaxed))
                    }
                    Some(Some(done)) => State::Copying(done.load(Ordering::Relaxed)),
                    Some(None) => State::Deleting,
                    None if androids::is_locked(&folder) => {
                        if window_of(&folder).is_some() { State::Running } else { State::Starting }
                    }
                    None if manager.started.iter().any(|(it, _)| *it == folder) => State::Starting,
                    None => State::Stopped,
                };
                let disk = machines::disk_usage(&folder);
                Machine { config: Config::load(&folder), state, disk, folder, name }
            })
            .collect();
        let running = machines.iter().filter(|m| m.state == State::Running).count();
        let free = settings::free_memory();
        let mut note = format!("{running} running  ·  {free:.1} GB of Windows' memory is free");
        let usual = places::usual(&machines::images());
        if let Some(gone) = manager.homes.iter().find(|home| **home != usual && !home.is_dir()) {
            note = format!("The folder {} cannot be reached, so its machines are missing", gone.display());
        }
        if manager.page.update(machines, note) {
            let _ = unsafe { InvalidateRect(manager.window, None, false) };
        }
    });
    for error in errors {
        show_error(&error);
    }
}

/// Must not be called while the manager is borrowed, as messages keep coming.
fn ask(title: &str, text: &str, yes: &'static str) -> bool {
    dialog::ask(own_window(), title, text, yes)
}

fn show_error(text: &str) {
    dialog::show_error(own_window(), text);
}

fn own_window() -> HWND {
    let window = MANAGER.with_borrow(|manager| manager.as_ref().map(|manager| manager.window));
    window.unwrap_or_default()
}

fn carry_out(outcome: Outcome) {
    if outcome == Outcome::Nothing {
        return;
    }
    let found = MANAGER.with_borrow(|manager| {
        let manager = manager.as_ref()?;
        Some((manager.window, manager.homes[0].clone(), manager.page.machine().cloned()))
    });
    let Some((window, home, machine)) = found else { return };
    let result = match (outcome, machine) {
        (Outcome::New, _) => show_settings(window, Subject::New { home }, Section::General),
        (Outcome::Updates, _) => {
            updates::look_now().map_err(|e| format!("Cannot look for updates: {e}"))
        }
        (Outcome::Places, _) => choose_place(window, &home),
        (Outcome::Androids, _) => start_program(&["--manager".as_ref()])
            .map_err(|e| format!("Cannot show the Androids: {e}")),
        (Outcome::Settings(section), Some(machine)) => {
            let running = machine.state != State::Stopped;
            let Machine { folder, disk, .. } = machine;
            show_settings(window, Subject::Existing { folder, disk, running }, section)
        }
        (Outcome::Do(action), Some(machine)) => act(home, machine, action),
        _ => Ok(()),
    };
    refresh();
    if let Err(e) = result {
        show_error(&e);
    }
}

fn show_settings(
    window: HWND,
    subject: Subject,
    section: Section,
) -> std::result::Result<(), String> {
    machine_settings::open(window, subject, section, choose)
        .map_err(|e| format!("The settings cannot be shown: {e}"))
}

/// Shows a machine that was just made or changed.
fn choose(folder: &Path) {
    refresh();
    with_page(|page| {
        if let Some(i) = page.machines.iter().position(|machine| machine.folder == folder) {
            page.choose(i);
        }
        Outcome::Nothing
    });
}

/// Tells where new machines go, and lets the user change that.
fn choose_place(window: HWND, current: &Path) -> std::result::Result<(), String> {
    let images = machines::images();
    let usual = places::usual(&images);
    let mut buttons = vec!["Choose a folder", "Close"];
    if current != usual {
        buttons.insert(1, "Usual folder");
    }
    let text = format!(
        "New machines and copies go to this folder:\n{}\n\nMachines that are elsewhere stay there and in \
         the list. To move one, choose Move under More.",
        current.display()
    );
    let title = "Where machines are kept".into();
    let count = buttons.len();
    let dialog = Dialog { kind: Kind::Info, title, text, buttons, usual: count - 1, log: None };
    let folder = match dialog::show(window, dialog) {
        Some(0) => {
            let Some(picked) = file_dialog::pick_folder(window, current) else { return Ok(()) };
            places::prepare(&picked).map_err(|e| format!("{} cannot be used: {e}", picked.display()))?
        }
        Some(1) if count == 3 => usual,
        _ => return Ok(()),
    };
    places::use_for_new(&images, &folder).map_err(|e| format!("The folder cannot be saved: {e}"))?;
    load_places();
    Ok(())
}

fn load_places() {
    let homes = places::all(&machines::images());
    MANAGER.with_borrow_mut(|manager| {
        if let Some(manager) = manager {
            manager.homes = homes;
        }
    });
}

fn act(home: PathBuf, machine: Machine, action: Action) -> std::result::Result<(), String> {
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
            let title = format!("Start {name} with little free memory?");
            let text = format!(
                "It needs {needed} GB, but Windows has only {free:.1} GB free. Everything may become \
                 slow."
            );
            if free < needed && !ask(&title, &text, "Start") {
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
            let text = "This is like pulling the plug: whatever is not saved in it is lost.";
            if ask(&format!("Switch {name} off at once?"), text, "Switch off") {
                tell(WM_SWITCH_OFF);
            }
        }
        Action::Copy => {
            let copy_name = machines::free_name(&home, &format!("{name} copy"));
            let source = folder.clone();
            start_job(folder, Some(AtomicU32::new(0)), "copied", move |job| {
                androids::copy_into(&home, &source, &copy_name, |done| {
                    let percent = (done * 100.0) as u32;
                    job.copied.as_ref().unwrap().store(percent, Ordering::Relaxed);
                    !STOP.load(Ordering::Relaxed)
                })
                .and_then(|copy| identity::create(&copy))
            });
        }
        Action::Move => {
            let parent = folder.parent().unwrap_or(&home);
            let Some(picked) = file_dialog::pick_folder(own_window(), parent) else { return Ok(()) };
            let target = places::prepare(&picked)
                .map_err(|e| format!("{} cannot be used: {e}", picked.display()))?;
            if target == parent {
                return Ok(());
            }
            let title = format!("Move {name}?");
            let text = format!(
                "It goes to {} with its disk and snapshots. On another drive, that can take a while.",
                target.display()
            );
            if !ask(&title, &text, "Move") {
                return Ok(());
            }
            places::remember(&machines::images(), &target)
                .map_err(|e| format!("The folder cannot be saved: {e}"))?;
            load_places();
            let source = folder.clone();
            start_job(folder, Some(AtomicU32::new(0)), MOVED, move |job| {
                places::move_to(&source, &target, |done| {
                    let percent = (done * 100.0) as u32;
                    job.copied.as_ref().unwrap().store(percent, Ordering::Relaxed);
                    !STOP.load(Ordering::Relaxed)
                })
                .map(|_| ())
            });
        }
        Action::Snapshots => {
            let window = MANAGER.with_borrow(|manager| manager.as_ref().map(|it| it.window));
            if snapshots::choose(window.unwrap_or_default(), &folder, &name)? {
                let machine = folder.clone();
                start_job(folder, Some(AtomicU32::new(0)), TIDIED_UP, move |job| {
                    snapshots::tidy(&machine, |done| {
                        let percent = (done * 100.0) as u32;
                        job.copied.as_ref().unwrap().store(percent, Ordering::Relaxed);
                        !STOP.load(Ordering::Relaxed)
                    })
                });
            }
        }
        Action::Delete => {
            let text = "Its disk with everything on it, and its snapshots, are deleted for good. This \
                        cannot be undone. Disc images stay.";
            if ask(&format!("Delete {name}?"), text, "Delete") {
                let target = folder.clone();
                let home = folder.parent().map_or(home, Path::to_path_buf);
                start_job(folder, None, "deleted completely", move |_| machines::delete(&home, &target));
            }
        }
    }
    Ok(())
}

fn start_job(
    folder: PathBuf,
    copied: Option<AtomicU32>,
    what: &'static str,
    work: impl FnOnce(&Job) -> io::Result<()> + Send + 'static,
) {
    let job = Arc::new(Job { folder, copied, what, result: Mutex::default() });
    MANAGER.with_borrow_mut(|manager| {
        manager.iter_mut().for_each(|manager| manager.jobs.push(Arc::clone(&job)));
    });
    thread::spawn(move || {
        let result = work(&job);
        *job.result.lock().unwrap() = Some(result);
    });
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
    let text = "A virtual machine is still being copied, moved or deleted.";
    if busy() && !ask("Stop that and close?", text, "Stop and close") {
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
                SetCapture(window);
                with_page(|page| {
                    page.press(point());
                    Outcome::Nothing
                });
            }
            WM_LBUTTONDBLCLK => {
                SetCapture(window);
                carry_out(with_page(|page| page.press_again(point())));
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

    fn page(states: &[State]) -> Page {
        let mut page = Page::new();
        page.update(list(states), String::new());
        page
    }

    fn list(states: &[State]) -> Vec<Machine> {
        let machine = |(i, &state): (usize, &State)| Machine {
            folder: i.to_string().into(),
            name: format!("Linux {i}"),
            config: Config::default(),
            state,
            disk: None,
        };
        states.iter().enumerate().map(machine).collect()
    }

    fn middle(page: &Page, target: Target) -> (f32, f32) {
        let area = page.area(target);
        (area.x + area.width / 2.0, area.y + area.height / 2.0)
    }

    fn click(page: &mut Page, target: Target) -> Outcome {
        let point = middle(page, target);
        page.press(point);
        page.release(point)
    }

    #[test]
    fn buttons_depend_on_the_state() {
        let mut page = page(&[State::Running, State::Stopped, State::Copying(5)]);
        assert_eq!(click(&mut page, Target::Main), Outcome::Do(Action::Show));
        click(&mut page, Target::More);
        assert_eq!(click(&mut page, Target::Line(0)), Outcome::Do(Action::ShutDown));
        assert_eq!(click(&mut page, Target::Settings), Outcome::Settings(Section::General));
        click(&mut page, Target::Row(1));
        assert_eq!(click(&mut page, Target::Main), Outcome::Do(Action::Start));
        click(&mut page, Target::More);
        assert_eq!(click(&mut page, Target::Line(3)), Outcome::Do(Action::Delete));
        for (section, ..) in SECTIONS {
            assert_eq!(click(&mut page, Target::Card(section)), Outcome::Settings(section));
        }
        click(&mut page, Target::Row(2));
        for target in [Target::Main, Target::Settings, Target::Card(Section::System)] {
            assert_eq!(click(&mut page, target), Outcome::Nothing);
        }
        click(&mut page, Target::More);
        assert_eq!(page.open, None);
        assert_eq!(click(&mut page, Target::New), Outcome::New);
        assert_eq!(click(&mut page, Target::Androids), Outcome::Androids);
        assert_eq!(click(&mut page, Target::Places), Outcome::Places);
        assert_eq!(click(&mut page, Target::Updates), Outcome::Updates);
    }

    #[test]
    fn a_double_click_starts_or_shows_a_machine() {
        let mut page = page(&[State::Running, State::Stopped, State::Deleting]);
        for (i, outcome) in [
            (1, Outcome::Do(Action::Start)),
            (0, Outcome::Do(Action::Show)),
            (2, Outcome::Nothing),
        ] {
            click(&mut page, Target::Row(i));
            let point = middle(&page, Target::Row(i));
            assert_eq!(page.press_again(point), outcome);
            assert_eq!(page.release(point), Outcome::Nothing);
        }
        // Elsewhere it is two clicks.
        let point = middle(&page, Target::New);
        assert_eq!(page.press_again(point), Outcome::Nothing);
        assert_eq!(page.release(point), Outcome::New);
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
        assert_eq!((page.machine(), page.targets()), (None, vec![Target::New, Target::Androids, Target::Places, Target::Updates]));
    }

    #[test]
    fn everything_fits_and_scrolls() {
        let mut page = page(&[State::Stopped; 12]);
        assert_eq!(click(&mut page, Target::Row(11)), Outcome::Nothing);
        assert_eq!(page.chosen, 0);
        page.choose(11);
        assert!(page.area(Target::Row(11)).bottom() <= ROWS_BOTTOM);
        assert!(page.card_area(Section::Sharing).bottom() <= HEIGHT - 40.0);
    }

    #[test]
    fn the_overview_tells_about_3d() {
        let mut machine = list(&[State::Stopped]).remove(0);
        let mut text = |gpu, opengl| {
            (machine.config.gpu, machine.config.opengl) = (gpu, opengl);
            machine.facts(Section::Display)[1].1.clone()
        };
        assert_eq!(text(false, true), "Off");
        assert_eq!(text(true, false), "On");
        assert_eq!(text(true, true), "On, with OpenGL and the desktop");
    }

    #[test]
    fn the_keyboard_reaches_everything() {
        let mut page = page(&[State::Stopped, State::Stopped]);
        page.press_key(VK_TAB, false); // Shows the focus, which is at the button for a new one.
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::New);
        page.press_key(VK_TAB, false);
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Settings(Section::General));
        page.press_key(VK_TAB, false);
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Do(Action::Start));
        for key in [VK_TAB, VK_RETURN, VK_DOWN, VK_DOWN, VK_DOWN] {
            assert_eq!(page.press_key(key, false), Outcome::Nothing);
        }
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Do(Action::Delete));
        page.press_key(VK_DOWN, false);
        page.press_key(VK_DOWN, false);
        assert_eq!(page.chosen, 1);
    }
}
