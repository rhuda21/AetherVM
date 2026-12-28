//! The window with a virtual machine's settings, in sections. It also makes new machines. Nothing
//! is changed before the user confirms.

use crate::androids;
use crate::file_dialog;
use crate::fluent::{self, Align, Canvas, Font, Look, RADIUS, Rect, Theme};
use crate::gpu;
use crate::machines::{self, Config, DISK_SIZES, MEMORY_SIZES, SCREENS, Start};
use crate::manager::{to_pixels, window_of};
use crate::name_box;
use crate::settings;
use crate::settings_window;
use aethervm_core::VirtualMachine;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM machine settings");

// In units of 1/96 inch
const WIDTH: f32 = 740.0;
const HEIGHT: f32 = 400.0;
const SECTIONS_WIDTH: f32 = 188.0;
const LEFT: f32 = SECTIONS_WIDTH + 24.0;
const RIGHT: f32 = WIDTH - 24.0;
const CARDS_TOP: f32 = 64.0;
const CARD_HEIGHT: f32 = 64.0;
const CARD_DISTANCE: f32 = 68.0;
const BOX: (f32, f32) = (200.0, 32.0);
const SWITCH: (f32, f32) = (40.0, 20.0);
const LINE_HEIGHT: f32 = 34.0;
const FOOTER: f32 = HEIGHT - 48.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Section {
    General,
    System,
    Display,
    Storage,
    Network,
}

/// The sections with their icon and title, in the order of `Section`.
pub const SECTIONS: [(Section, char, &str); 5] = [
    (Section::General, '\u{E977}', "General"),
    (Section::System, '\u{E950}', "System"),
    (Section::Display, '\u{E7F4}', "Display"),
    (Section::Storage, '\u{EDA2}', "Storage"),
    (Section::Network, '\u{E774}', "Network"),
];

/// Something the user can operate.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Control {
    Section(Section),
    /// A box of Windows, unlike the others
    Name,
    Memory,
    Cores,
    Start,
    Screen,
    Follow,
    Gpu,
    OpenGl,
    Disc,
    Disk,
    Network,
    Ok,
    Cancel,
    /// A line of the open list
    Line(usize),
}

/// The cards with their section, icon, title and explanation.
const CARDS: [(Section, Control, char, &str, &str); 11] = [
    (Section::General, Control::Name, '\u{E8AC}', "Name", "Shown in the list and on its window"),
    (Section::System, Control::Memory, '\u{E964}', "Memory", "Taken from Windows while it runs"),
    (Section::System, Control::Cores, '\u{E950}', "Processor cores", "Shared with Windows"),
    (
        Section::System,
        Control::Start,
        '\u{E7E8}',
        "Start with",
        "Fast start skips the firmware",
    ),
    (Section::Display, Control::Screen, '\u{E7F4}', "Screen", "Its size when it starts"),
    (
        Section::Display,
        Control::Follow,
        '\u{E740}',
        "Resize with the window",
        "Linux changes its screen when you change the window",
    ),
    (Section::Display, Control::Gpu, '\u{F211}', "3D acceleration", "Linux may use your graphics card"),
    (
        Section::Display,
        Control::OpenGl,
        '\u{E8A9}',
        "Accelerate OpenGL and the desktop",
        "Needs Mesa 25.2 or newer in Linux, or the screen stays black",
    ),
    (Section::Storage, Control::Disc, '\u{E958}', "Disc", "Taken out once it has installed a system"),
    (Section::Storage, Control::Disk, '\u{EDA2}', "Disk", "Its file grows as it fills up"),
    (Section::Network, Control::Network, '\u{E774}', "Internet", "Uses Windows' connection"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Nothing,
    PickDisc,
    TypeName,
    Save,
    Close,
}

/// What the window shows, and how it reacts.
struct Page {
    section: Section,
    config: Config,
    /// How large the disk's file is and what it takes, in bytes, once there is one
    disk: Option<(u64, u64)>,
    is_new: bool,
    /// While a machine runs, only its name can change.
    running: bool,
    /// Whether the program that draws on the graphics card is there
    has_renderer: bool,
    most_cores: u32,
    host_memory_gb: u32,
    /// The control whose list is open, and the line the keyboard is at
    open: Option<(Control, usize)>,
    hovered: Option<Control>,
    pressed: Option<Control>,
    focus: Control,
    show_focus: bool,
}

pub fn memory_text(mb: u32) -> String {
    if mb % 1024 == 0 { format!("{} GB", mb / 1024) } else { format!("{mb} MB") }
}

pub fn cores_text(count: u32) -> String {
    if count == 1 { "1 core".into() } else { format!("{count} cores") }
}

/// The ways to start, as the user reads them
const STARTS: [(Start, &str); 3] = [
    (Start::Automatic, "Automatic"),
    (Start::Fast, "Fast start"),
    (Start::Firmware, "Firmware"),
];

pub fn start_text(start: Start) -> String {
    STARTS.iter().find(|known| known.0 == start).map_or("", |known| known.1).into()
}

pub fn screen_text((width, height): (u32, u32)) -> String {
    format!("{width} × {height}")
}

pub fn disc_text(disc: Option<&Path>) -> String {
    let name = |disc: &Path| disc.file_name().unwrap_or(disc.as_os_str()).to_string_lossy().into();
    disc.map_or("No disc".into(), name)
}

/// Describes a disk: its size, and what its file takes once it exists.
pub fn disk_text(planned_gb: u32, disk: Option<(u64, u64)>) -> String {
    let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    match disk {
        Some((size, taken)) => format!("{:.0} GB, {:.1} GB used", gb(size), gb(taken)),
        None => format!("{planned_gb} GB"),
    }
}

/// The usual choices, and the current one if the user has set an unusual one in the file.
fn with_current<T: PartialEq + Copy>(usual: &[T], current: T) -> Vec<T> {
    let mut choices = usual.to_vec();
    if !choices.contains(&current) {
        choices.push(current);
    }
    choices
}

impl Page {
    fn memory_sizes(&self) -> Vec<u32> {
        // Windows needs some memory too.
        let most = (self.host_memory_gb * 1024 / 2).max(MEMORY_SIZES[0]);
        let sizes: Vec<_> = MEMORY_SIZES.into_iter().filter(|&size| size <= most).collect();
        with_current(&sizes, self.config.memory_mb)
    }

    fn core_counts(&self) -> Vec<u32> {
        with_current(&(1..=self.most_cores).collect::<Vec<_>>(), self.config.cores)
    }

    /// The lines of a control's list, and which one is selected.
    fn lines(&self, control: Control) -> (Vec<String>, usize) {
        fn list<T: PartialEq + Copy>(
            values: Vec<T>,
            now: T,
            text: impl Fn(T) -> String,
        ) -> (Vec<String>, usize) {
            let selected = values.iter().position(|&value| value == now).unwrap_or(0);
            (values.into_iter().map(text).collect(), selected)
        }
        let config = &self.config;
        match control {
            Control::Memory => list(self.memory_sizes(), config.memory_mb, memory_text),
            Control::Cores => list(self.core_counts(), config.cores, cores_text),
            Control::Start => {
                list(STARTS.map(|known| known.0).to_vec(), config.start, start_text)
            }
            Control::Screen => {
                list(with_current(&SCREENS, config.screen), config.screen, screen_text)
            }
            Control::Disk => {
                let sizes = with_current(&DISK_SIZES, config.disk_gb);
                list(sizes, config.disk_gb, |size| disk_text(size, None))
            }
            Control::Disc => {
                let mut lines = vec![disc_text(None)];
                lines.extend(config.disc.as_ref().map(|disc| disc_text(Some(disc))));
                let selected = lines.len() - 1;
                lines.push("Choose a file...".into());
                (lines, selected)
            }
            _ => Default::default(),
        }
    }

    /// Uses a line of a control's list.
    fn select(&mut self, control: Control, line: usize) -> Outcome {
        let count = self.lines(control).0.len();
        match control {
            Control::Memory => self.config.memory_mb = self.memory_sizes()[line],
            Control::Cores => self.config.cores = self.core_counts()[line],
            Control::Start => self.config.start = STARTS[line].0,
            Control::Screen => {
                self.config.screen = with_current(&SCREENS, self.config.screen)[line];
            }
            Control::Disk => {
                self.config.disk_gb = with_current(&DISK_SIZES, self.config.disk_gb)[line];
            }
            Control::Disc if line == count - 1 => return Outcome::PickDisc,
            Control::Disc if line == 0 => self.config.disc = None,
            _ => {}
        }
        Outcome::Nothing
    }

    /// The state of a switch.
    fn is_on(&self, control: Control) -> Option<bool> {
        match control {
            Control::Follow => Some(self.config.follow_window),
            Control::Gpu => Some(self.config.gpu),
            Control::OpenGl => Some(self.can_use_opengl() && self.config.opengl),
            Control::Network => Some(self.config.network),
            _ => None,
        }
    }

    /// Only the fast start can tell Linux to do that.
    fn can_use_opengl(&self) -> bool {
        self.config.gpu && self.config.start != Start::Firmware
    }

    fn is_enabled(&self, control: Control) -> bool {
        match control {
            Control::Section(_) | Control::Name | Control::Ok | Control::Cancel => true,
            Control::Line(_) => self.open.is_some(),
            _ if self.running => false,
            // What is on the disk needs its size.
            Control::Disk => self.disk.is_none(),
            // Can always be turned off.
            Control::Gpu => self.has_renderer || self.config.gpu,
            Control::OpenGl => self.can_use_opengl(),
            _ => true,
        }
    }

    fn cards(&self) -> impl Iterator<Item = (Rect, Control, char, &'static str, &'static str)> {
        let cards = CARDS.into_iter().filter(|card| card.0 == self.section);
        cards.enumerate().map(|(i, (_, control, icon, title, explanation))| {
            let y = CARDS_TOP + i as f32 * CARD_DISTANCE;
            (Rect::new(LEFT, y, RIGHT - LEFT, CARD_HEIGHT), control, icon, title, explanation)
        })
    }

    fn area(&self, control: Control) -> Rect {
        match control {
            Control::Section(section) => {
                let y = 12.0 + section as usize as f32 * 40.0;
                Rect::new(8.0, y, SECTIONS_WIDTH - 16.0, 36.0)
            }
            Control::Ok => Rect::new(RIGHT - 216.0, FOOTER, 104.0, 32.0),
            Control::Cancel => Rect::new(RIGHT - 104.0, FOOTER, 104.0, 32.0),
            Control::Line(line) => {
                let list = self.list_area().unwrap_or_default();
                let y = list.y + 4.0 + line as f32 * LINE_HEIGHT;
                Rect::new(list.x + 4.0, y + 1.0, list.width - 8.0, LINE_HEIGHT - 2.0)
            }
            _ => {
                let card = self.cards().find(|card| card.1 == control).map(|card| card.0);
                let card = card.unwrap_or_default();
                let (width, height) = if self.is_on(control).is_some() { SWITCH } else { BOX };
                let y = card.y + (card.height - height) / 2.0;
                Rect::new(card.right() - 16.0 - width, y, width, height)
            }
        }
    }

    /// Where the open list is: below its control, or above if there is no room.
    fn list_area(&self) -> Option<Rect> {
        let (control, _) = self.open?;
        let place = self.area(control);
        let height = self.lines(control).0.len() as f32 * LINE_HEIGHT + 8.0;
        let y = (place.bottom() + 4.0).min(HEIGHT - 8.0 - height).max(8.0);
        Some(Rect::new(place.x, y, place.width, height))
    }

    /// Everything that can be operated while no list is open.
    fn controls(&self) -> Vec<Control> {
        let sections = SECTIONS.into_iter().map(|section| Control::Section(section.0));
        let cards = self.cards().map(|card| card.1);
        let all = sections.chain(cards).chain([Control::Ok, Control::Cancel]);
        all.filter(|&control| self.is_enabled(control)).collect()
    }

    fn control_at(&self, point: (f32, f32)) -> Option<Control> {
        let controls = match self.open {
            Some((control, _)) => (0..self.lines(control).0.len()).map(Control::Line).collect(),
            None => self.controls(),
        };
        controls.into_iter().find(|&control| self.area(control).contains(point))
    }

    fn press(&mut self, point: (f32, f32)) {
        self.show_focus = false;
        self.pressed = self.control_at(point);
        match self.pressed {
            Some(control) if self.open.is_none() => self.focus = control,
            None if !self.list_area().is_some_and(|list| list.contains(point)) => self.open = None,
            _ => {}
        }
    }

    fn release(&mut self, point: (f32, f32)) -> Outcome {
        let pressed = self.pressed.take();
        self.hovered = self.control_at(point);
        match pressed {
            Some(control) if self.hovered == pressed => self.activate(control),
            _ => Outcome::Nothing,
        }
    }

    fn activate(&mut self, control: Control) -> Outcome {
        if !self.is_enabled(control) {
            return Outcome::Nothing;
        }
        match control {
            Control::Section(section) => self.section = section,
            Control::Name => return Outcome::TypeName,
            Control::Gpu => {
                self.config.gpu ^= true;
                // Must be chosen anew, as it may leave the screen black.
                self.config.opengl = false;
            }
            Control::OpenGl => self.config.opengl ^= true,
            Control::Follow => self.config.follow_window ^= true,
            Control::Network => self.config.network ^= true,
            Control::Ok => return Outcome::Save,
            Control::Cancel => return Outcome::Close,
            Control::Line(line) => {
                if let Some((control, _)) = self.open.take() {
                    return self.select(control, line);
                }
            }
            _ => self.open = Some((control, self.lines(control).1)),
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
                return self.activate(self.open.map_or(self.focus, |(_, line)| Control::Line(line)));
            }
            VK_ESCAPE if self.open.is_some() => {
                self.open = None;
                return Outcome::Nothing;
            }
            VK_ESCAPE => return Outcome::Close,
            _ => return Outcome::Nothing,
        };
        if let Some((control, line)) = self.open {
            let count = self.lines(control).0.len() as isize;
            self.open = Some((control, (line as isize + step).rem_euclid(count) as usize));
        } else if self.show_focus {
            let controls = self.controls();
            let at = controls.iter().position(|&control| control == self.focus);
            let next = at.map_or(0, |at| at as isize + step).rem_euclid(controls.len() as isize);
            self.focus = controls[next as usize];
        }
        // The first key only shows where the keyboard is.
        self.show_focus = true;
        Outcome::Nothing
    }

    fn look(&self, control: Control) -> Look {
        match Some(control) {
            _ if !self.is_enabled(control) => Look::Disabled,
            it if it == self.pressed => Look::Pressed,
            it if it == self.hovered && self.pressed.is_none() => Look::Hovered,
            _ => Look::Normal,
        }
    }

    fn note(&self) -> &'static str {
        match () {
            _ if self.running => "It is running, so only its name can change",
            _ if self.is_new && self.config.disc.is_none() => {
                "Choose the disc image of a Linux under Storage"
            }
            _ => "",
        }
    }

    fn draw(&self, canvas: &Canvas, theme: &Theme) {
        // Its other corners are outside the window.
        let layer = Rect::new(SECTIONS_WIDTH, 0.0, WIDTH, HEIGHT + 10.0);
        canvas.fill(layer, 8.0, theme.layer);
        canvas.outline(layer, 8.0, 1.0, theme.card_edge);
        for (section, icon, title) in SECTIONS {
            let control = Control::Section(section);
            let chosen = section == self.section;
            canvas.tab(self.area(control), icon, title, chosen, self.look(control), theme);
        }
        let title = Rect::new(LEFT, 12.0, RIGHT - LEFT, 40.0);
        let text = SECTIONS[self.section as usize].2;
        canvas.text(text, title, Font::Title, Align::Left, theme.text);
        for (card, control, icon, title, mut explanation) in self.cards() {
            match control {
                Control::Gpu if !self.has_renderer => {
                    explanation = "Needs the emulator of the Android SDK";
                }
                Control::OpenGl if self.config.start == Start::Firmware => {
                    explanation = "Only works with the fast start";
                }
                _ => {}
            }
            canvas.fill(card, RADIUS, theme.card);
            canvas.outline(card, RADIUS, 1.0, theme.card_edge);
            let icon_area = Rect::new(card.x + 16.0, card.y, 20.0, card.height);
            canvas.icon(icon, icon_area, Font::LargeIcon, theme.text);
            let area = self.area(control);
            let text = Rect::new(card.x + 56.0, card.y + 12.0, area.x - card.x - 64.0, 20.0);
            canvas.text(title, text, Font::Body, Align::Left, theme.text);
            // The words beside a switch are higher than the explanation.
            let text = Rect { y: card.y + 34.0, height: 16.0, ..text };
            canvas.text(explanation, text, Font::Caption, Align::Left, theme.text_secondary);
            let look = self.look(control);
            match (control, self.is_on(control), self.disk) {
                (Control::Name, ..) => {}
                (_, Some(on), _) => canvas.switch(area, on, look, theme),
                (Control::Disk, _, Some(_)) => {
                    let text = disk_text(0, self.disk);
                    canvas.text(&text, area, Font::Body, Align::Right, theme.text);
                }
                _ => {
                    let (lines, selected) = self.lines(control);
                    canvas.drop_down(area, &lines[selected], look, theme);
                }
            }
        }
        let note = Rect::new(LEFT, FOOTER, 290.0, 32.0);
        canvas.text(self.note(), note, Font::Caption, Align::Left, theme.text_secondary);
        let ok = if self.is_new { "Create" } else { "OK" };
        canvas.button(self.area(Control::Ok), ok, true, self.look(Control::Ok), theme);
        let look = self.look(Control::Cancel);
        canvas.button(self.area(Control::Cancel), "Cancel", false, look, theme);
        if self.show_focus && self.open.is_none() {
            canvas.outline(self.area(self.focus).grow(2.0), RADIUS + 2.0, 2.0, theme.text);
        }
        if let (Some(list), Some((control, at))) = (self.list_area(), self.open) {
            canvas.flyout(list, theme);
            let (lines, selected) = self.lines(control);
            for (i, text) in lines.iter().enumerate() {
                let line = Control::Line(i);
                let focused = self.show_focus && i == at;
                let area = self.area(line);
                canvas.list_line(area, text, i == selected, focused, self.look(line), theme);
            }
        }
    }
}

/// Which machine to show.
pub enum Subject {
    New { home: PathBuf },
    Existing { folder: PathBuf, disk: Option<(u64, u64)>, running: bool },
}

struct State {
    window: HWND,
    owner: HWND,
    subject: Subject,
    page: Page,
    /// The settings and the name as they were
    before: (Config, String),
    name: String,
    /// The box with the name, while its section is shown
    name_box: Option<HWND>,
    done: fn(&Path),
    canvas: Option<Canvas>,
}

thread_local! {
    // Used by the window's thread only.
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Shows the settings of a machine, or of one to make. `owner` cannot be used until the user is
/// done. `done` gets the machine's folder if anything was saved.
pub fn open(owner: HWND, subject: Subject, section: Section, done: fn(&Path)) -> Result<()> {
    if let Some(window) = STATE.with_borrow(|state| state.as_ref().map(|state| state.window)) {
        let _ = unsafe { SetForegroundWindow(window) };
        return Ok(());
    }
    let (config, name, title, disk, running) = match &subject {
        Subject::New { home } => {
            let name = machines::free_name(home, "Linux");
            (Config::default(), name, "New virtual machine".to_string(), None, false)
        }
        Subject::Existing { folder, disk, running } => {
            let name = androids::title(folder);
            let title = format!("{name} settings");
            (Config::load(folder), name, title, *disk, *running)
        }
    };
    let page = Page {
        section,
        config: config.clone(),
        disk,
        is_new: matches!(subject, Subject::New { .. }),
        running,
        has_renderer: gpu::find_renderer().is_some(),
        most_cores: settings::host_threads().clamp(1, VirtualMachine::MAX_CPUS),
        host_memory_gb: settings::host_memory(),
        open: None,
        hovered: None,
        pressed: None,
        focus: Control::Section(section),
        show_focus: false,
    };
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(settings_proc),
            hInstance: instance.into(),
            hIcon: LoadIconW(instance, PCWSTR(1 as *const _))?, // See build.rs
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let dpi = GetDpiForWindow(owner);
        let [right, bottom] = [WIDTH, HEIGHT].map(|length| to_pixels(length, dpi));
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let mut outer = RECT { left: 0, top: 0, right, bottom };
        AdjustWindowRectExForDpi(&mut outer, style, false, WINDOW_EX_STYLE(0), dpi)?;
        let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
        let (x, y) = settings_window::centre(owner, width, height);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            &HSTRING::from(title),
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
        fluent::colour_title_bar(window);
        let before = (config, name.clone());
        let state =
            State { window, owner, subject, page, before, name, name_box: None, done, canvas: None };
        STATE.set(Some(state));
        let _ = EnableWindow(owner, false);
        let _ = ShowWindow(window, SW_SHOW);
        update_name_box();
    }
    Ok(())
}

/// Shows the box for the name in its section only.
fn update_name_box() {
    let found = STATE.with_borrow_mut(|state| {
        let state = state.as_mut()?;
        let is_shown = state.page.section == Section::General;
        if is_shown == state.name_box.is_some() {
            return None;
        }
        Some((state.window, state.name_box.take(), state.page.area(Control::Name), state.name.clone()))
    });
    // Windows sends messages meanwhile, so the state must not be borrowed.
    let Some((window, old, area, name)) = found else { return };
    if let Some(old) = old {
        let name = name_box::take(old);
        STATE.with_borrow_mut(|state| state.iter_mut().for_each(|s| s.name = name.clone()));
        let _ = unsafe { SetFocus(window) };
        return;
    }
    let area = Rect { x: area.x + 6.0, y: area.y + 6.5, ..area };
    let new = name_box::show(window, area, &name);
    STATE.with_borrow_mut(|state| state.iter_mut().for_each(|state| state.name_box = new));
    new.into_iter().for_each(name_box::focus);
}

/// Handles keys that are typed into the name but mean the window. Returns whether it was one.
pub fn take_key(message: &MSG) -> bool {
    let found = STATE.with_borrow(|state| {
        state.as_ref().and_then(|state| Some((state.window, state.name_box?)))
    });
    let Some((window, name_box)) = found else { return false };
    if message.message != WM_KEYDOWN || message.hwnd != name_box {
        return false;
    }
    match VIRTUAL_KEY(message.wParam.0 as u16) {
        VK_RETURN => carry_out(Outcome::Save),
        VK_ESCAPE => carry_out(Outcome::Close),
        VK_TAB => {
            let _ = unsafe { SetFocus(window) };
            let back = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
            with_page(|page| {
                (page.focus, page.show_focus) = (Control::Name, true);
                page.press_key(VK_TAB, back)
            });
        }
        _ => return false,
    }
    true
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
fn carry_out(outcome: Outcome) {
    update_name_box();
    let Some(window) = STATE.with_borrow(|state| Some(state.as_ref()?.window)) else { return };
    match outcome {
        Outcome::Nothing => {}
        Outcome::Close => close(window),
        Outcome::PickDisc => {
            // The page still gets messages while the dialog is open.
            if let Some(disc) = file_dialog::pick_disc(window) {
                with_page(|page| {
                    page.config.disc = Some(disc);
                    Outcome::Nothing
                });
            }
        }
        Outcome::TypeName => {
            let name_box = STATE.with_borrow(|state| state.as_ref()?.name_box);
            name_box.into_iter().for_each(name_box::focus);
        }
        Outcome::Save => match save() {
            Ok(folder) => {
                let done = STATE.with_borrow(|state| state.as_ref().map(|state| state.done));
                close(window);
                done.into_iter().for_each(|done| done(&folder));
            }
            Err(text) => unsafe {
                let text = HSTRING::from(text);
                MessageBoxW(window, &text, w!("AetherVM"), MB_OK | MB_ICONWARNING);
            },
        },
    }
}

/// Writes the settings. Returns the machine's folder.
fn save() -> std::result::Result<PathBuf, String> {
    STATE.with_borrow(|state| {
        let state = state.as_ref().ok_or("The window is closed.")?;
        let name = state.name_box.map_or(state.name.clone(), name_box::text);
        let (old_config, old_name) = &state.before;
        // An empty name changes nothing.
        let name = if name.trim().is_empty() { old_name } else { &name };
        let config = &state.page.config;
        match &state.subject {
            Subject::New { home } => machines::create(home, name, config)
                .map_err(|e| format!("The virtual machine cannot be made: {e}")),
            Subject::Existing { folder, .. } => {
                if config != old_config {
                    // It may have been started elsewhere meanwhile.
                    if androids::is_locked(folder) {
                        return Err(format!("Shut {old_name} down before you change it."));
                    }
                    let saved = config.save(folder);
                    saved.map_err(|e| format!("The settings cannot be saved: {e}"))?;
                }
                if name != old_name {
                    let renamed = androids::rename(folder, name);
                    renamed.map_err(|e| format!("The name cannot be changed: {e}"))?;
                    if let Some(screen) = window_of(folder) {
                        let title = HSTRING::from(androids::title(folder));
                        let _ = unsafe { SetWindowTextW(screen, &title) };
                    }
                }
                Ok(folder.clone())
            }
        }
    })
}

fn close(window: HWND) {
    let found = STATE.with_borrow_mut(|state| {
        state.as_mut().map(|state| (state.owner, state.name_box.take()))
    });
    let Some((owner, name_box)) = found else { return };
    name_box.map(name_box::take);
    unsafe {
        // First, or Windows would bring another program to the front.
        let _ = EnableWindow(owner, true);
        let _ = DestroyWindow(window);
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
                fluent::paint(window, &mut state.canvas, Some(theme.background), |canvas| {
                    state.page.draw(canvas, &theme)
                });
            }),
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_SETTINGCHANGE => {
                // Perhaps the theme
                fluent::colour_title_bar(window);
                let _ = InvalidateRect(window, None, false);
            }
            WM_CTLCOLOREDIT => return name_box::colour(w),
            WM_MOUSEMOVE => {
                with_page(|page| {
                    page.hovered = page.control_at(point());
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
                let _ = SetFocus(window);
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
            WM_CLOSE => close(window),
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
        Page {
            section: Section::General,
            config: Config::default(),
            disk: None,
            is_new: false,
            running: false,
            has_renderer: true,
            most_cores: 8,
            host_memory_gb: 16,
            open: None,
            hovered: None,
            pressed: None,
            focus: Control::Section(Section::General),
            show_focus: false,
        }
    }

    fn click(page: &mut Page, control: Control) -> Outcome {
        let area = page.area(control);
        let point = (area.x + area.width / 2.0, area.y + area.height / 2.0);
        page.press(point);
        page.release(point)
    }

    /// Goes to a control's section and clicks it.
    fn visit(page: &mut Page, control: Control) -> Outcome {
        let section = CARDS.iter().find(|card| card.1 == control).unwrap().0;
        click(page, Control::Section(section));
        click(page, control)
    }

    fn pick(page: &mut Page, control: Control, text: &str) -> Outcome {
        visit(page, control);
        let line = page.lines(control).0.iter().position(|line| line == text);
        click(page, Control::Line(line.unwrap()))
    }

    #[test]
    fn every_setting_can_be_changed() {
        let mut page = page();
        pick(&mut page, Control::Memory, "4 GB");
        pick(&mut page, Control::Cores, "1 core");
        pick(&mut page, Control::Start, "Fast start");
        pick(&mut page, Control::Disk, "40 GB");
        pick(&mut page, Control::Screen, "1920 × 1080");
        for control in [Control::Follow, Control::Gpu, Control::OpenGl, Control::Network] {
            visit(&mut page, control);
        }
        assert_eq!(pick(&mut page, Control::Disc, "Choose a file..."), Outcome::PickDisc);
        page.config.disc = Some("C:\\a\\linux.iso".into());
        // Choosing the same disc again changes nothing.
        pick(&mut page, Control::Disc, "linux.iso");
        let config = Config {
            start: Start::Fast,
            cores: 1,
            memory_mb: 4096,
            disk_gb: 40,
            screen: (1920, 1080),
            follow_window: false,
            disc: Some("C:\\a\\linux.iso".into()),
            network: false,
            gpu: true,
            opengl: true,
        };
        assert_eq!(page.config, config);
        pick(&mut page, Control::Disc, "No disc");
        assert_eq!(page.config.disc, None);
        assert_eq!(click(&mut page, Control::Ok), Outcome::Save);
        assert_eq!(click(&mut page, Control::Cancel), Outcome::Close);
    }

    #[test]
    fn opengl_needs_3d_and_3d_needs_the_renderer() {
        let mut page = page();
        visit(&mut page, Control::OpenGl);
        assert!(!page.config.opengl);
        visit(&mut page, Control::Gpu);
        visit(&mut page, Control::OpenGl);
        assert!(page.config.opengl);
        // Turning 3D off and on again does not bring it back.
        visit(&mut page, Control::Gpu);
        visit(&mut page, Control::Gpu);
        assert!(page.config.gpu && !page.config.opengl);
        // The firmware cannot pass it on.
        visit(&mut page, Control::OpenGl);
        pick(&mut page, Control::Start, "Firmware");
        assert_eq!(page.is_on(Control::OpenGl), Some(false));
        assert!(!page.is_enabled(Control::OpenGl));
        // Without the renderer it can only be turned off.
        page.has_renderer = false;
        visit(&mut page, Control::Gpu);
        visit(&mut page, Control::Gpu);
        assert!(!page.config.gpu);
    }

    #[test]
    fn a_running_machine_and_a_used_disk_stay_as_they_are() {
        let mut page = page();
        page.disk = Some((1, 1));
        visit(&mut page, Control::Disk);
        assert_eq!(page.open, None);
        page.running = true;
        for (_, control, ..) in CARDS {
            visit(&mut page, control);
            assert_eq!((page.open, &page.config), (None, &Config::default()));
        }
        assert_eq!(click(&mut page, Control::Ok), Outcome::Save);
    }

    #[test]
    fn everything_fits() {
        let mut page = page();
        page.host_memory_gb = 64;
        for (_, control, ..) in CARDS {
            visit(&mut page, control);
            let area = page.area(control);
            assert!(area.y > 0.0 && area.bottom() < FOOTER, "{control:?}: {area:?}");
            if let Some(list) = page.list_area() {
                assert!(list.y >= 8.0 && list.bottom() <= HEIGHT, "{control:?}: {list:?}");
            }
            page.open = None;
        }
    }

    #[test]
    fn the_keyboard_reaches_everything() {
        let mut page = page();
        page.press_key(VK_TAB, false); // Only shows the focus.
        page.press_key(VK_DOWN, false);
        page.press_key(VK_RETURN, false);
        assert_eq!(page.section, Section::System);
        for _ in 0..4 {
            page.press_key(VK_TAB, false);
        }
        assert_eq!(page.focus, Control::Memory);
        for key in [VK_RETURN, VK_DOWN, VK_RETURN] {
            page.press_key(key, false);
        }
        assert_eq!(page.config.memory_mb, 3072);
        for _ in 0..3 {
            page.press_key(VK_TAB, false);
        }
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Save);
        page.press_key(VK_TAB, true);
        page.press_key(VK_RETURN, false);
        assert_eq!(page.press_key(VK_ESCAPE, false), Outcome::Nothing); // Closes the list only.
        assert_eq!(page.press_key(VK_ESCAPE, false), Outcome::Close);
    }
}
