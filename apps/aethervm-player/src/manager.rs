//! The window that lists the user's Androids, to start, change, copy and delete them. Every
//! Android that runs is a program of its own.

use crate::dialog;
use crate::androids::{self, Android};
use crate::fluent::{self, Align, Canvas, Font, Look, RADIUS, Rect, Theme};
use crate::name_box;
use crate::settings::{self, Settings};
use crate::settings_window;
use crate::snapshots;
use crate::toolbar::{self, Tool};
use crate::updates;
use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, io, thread};
use windows::Win32::Foundation::{BOOL, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM manager");
/// Marks an Android's window with `androids::mark` of its folder.
pub const FOLDER_PROPERTY: PCWSTR = w!("AetherVM folder");
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TIMER: usize = 1;
const REFRESH_TIME: u32 = 500;
/// How long an Android may take from the click until it is in use.
const START_TIME: Duration = Duration::from_secs(5);

// In units of 1/96 inch
const WIDTH: f32 = 640.0;
const HEIGHT: f32 = 460.0;
const MARGIN: f32 = 24.0;
const TOP: f32 = 72.0;
const CARD_HEIGHT: f32 = 68.0;
const CARD_DISTANCE: f32 = 72.0;
const FOOTER: f32 = HEIGHT - 40.0;
const BUTTON: (f32, f32) = (96.0, 32.0);
const MENU_WIDTH: f32 = 168.0;
const LINE_HEIGHT: f32 = 36.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Stopped,
    /// Runs, but has no window yet.
    Starting,
    Running,
    /// Being copied; the percentage that is done
    Copying(u32),
    /// The disk is joined after a snapshot was deleted; the percentage that is done
    TidyingUp(u32),
    Deleting,
}

#[derive(Clone, Debug, PartialEq)]
struct Item {
    android: Android,
    details: String,
    state: State,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Start,
    Show,
    ShutDown,
    Settings,
    Rename,
    Copy,
    Snapshots,
    Delete,
}

impl Item {
    /// What the button does.
    fn main_action(&self) -> Option<Action> {
        match self.state {
            State::Stopped => Some(Action::Start),
            State::Running => Some(Action::Show),
            _ => None,
        }
    }

    fn button_text(&self) -> String {
        match self.state {
            State::Stopped => "Start".into(),
            State::Starting => "Starting".into(),
            State::Running => "Show".into(),
            State::Copying(done) => format!("Copying {done}%"),
            State::TidyingUp(done) => format!("Tidying {done}%"),
            State::Deleting => "Deleting".into(),
        }
    }

    fn menu(&self) -> Vec<(Action, char, &'static str)> {
        let settings = (Action::Settings, '\u{E713}', "Settings");
        let rename = (Action::Rename, '\u{E8AC}', "Rename");
        match self.state {
            State::Stopped => {
                let copy = (Action::Copy, '\u{E8C8}', "Copy");
                let delete = (Action::Delete, '\u{E74D}', "Delete");
                let snapshots = (Action::Snapshots, '\u{E81C}', "Snapshots");
                let mut menu = vec![settings, rename, copy, snapshots, delete];
                menu.truncate(if self.android.is_main { 4 } else { 5 });
                menu
            }
            State::Running => {
                vec![settings, rename, (Action::ShutDown, '\u{E7E8}', "Shut down")]
            }
            _ => Vec::new(),
        }
    }
}

/// Something the user can operate. The numbers are positions in the list.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    New,
    /// Opens the list of other virtual machines.
    Machines,
    /// Looks for an update of AetherVM.
    Updates,
    Main(usize),
    More(usize),
    /// A line of the open menu
    Line(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Nothing,
    New,
    Machines,
    Updates,
    Do(usize, Action),
}

/// What the window shows, and how it reacts.
struct Page {
    items: Vec<Item>,
    note: String,
    /// How far the list is scrolled down
    scrolled: f32,
    /// The Android whose menu is open, and the line the keyboard is at
    menu: Option<(usize, usize)>,
    hovered: Option<Target>,
    pressed: Option<Target>,
    focus: Target,
    show_focus: bool,
}

impl Page {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            note: String::new(),
            scrolled: 0.0,
            menu: None,
            hovered: None,
            pressed: None,
            focus: Target::Main(0),
            show_focus: false,
        }
    }

    /// Shows this from now on. Returns whether anything is different.
    fn update(&mut self, items: Vec<Item>, note: String) -> bool {
        if items == self.items && note == self.note {
            return false;
        }
        let folders =
            |items: &[Item]| items.iter().map(|i| i.android.folder.clone()).collect::<Vec<_>>();
        let moved = folders(&items) != folders(&self.items);
        let menu_changed = self.menu.is_some_and(|(i, _)| {
            items.get(i).map(Item::menu) != self.items.get(i).map(Item::menu)
        });
        if moved || menu_changed {
            // The numbers would mean something else.
            (self.menu, self.hovered, self.pressed) = (None, None, None);
        }
        (self.items, self.note) = (items, note);
        if let Target::Main(i) | Target::More(i) | Target::Line(i) = self.focus
            && i >= self.items.len()
        {
            self.focus = Target::New;
        }
        self.scroll(0.0);
        true
    }

    fn scroll(&mut self, by: f32) {
        let most = self.items.len() as f32 * CARD_DISTANCE - (FOOTER - TOP);
        self.scrolled = (self.scrolled + by).min(most).max(0.0);
    }

    fn card(&self, i: usize) -> Rect {
        let y = TOP + i as f32 * CARD_DISTANCE - self.scrolled;
        Rect::new(MARGIN, y, WIDTH - 2.0 * MARGIN, CARD_HEIGHT)
    }

    fn area(&self, target: Target) -> Rect {
        let on_card = |i: usize, right: f32, width: f32| {
            let card = self.card(i);
            let y = card.y + (CARD_HEIGHT - BUTTON.1) / 2.0;
            Rect::new(card.right() - right - width, y, width, BUTTON.1)
        };
        match target {
            Target::New => Rect::new(WIDTH - MARGIN - 136.0, 20.0, 136.0, BUTTON.1),
            Target::Machines => Rect::new(WIDTH - MARGIN - 152.0, FOOTER + 4.0, 152.0, BUTTON.1),
            Target::Updates => Rect::new(WIDTH - MARGIN - 192.0, FOOTER + 4.0, 36.0, BUTTON.1),
            Target::Main(i) => on_card(i, 56.0, BUTTON.0),
            Target::More(i) => on_card(i, 16.0, BUTTON.1),
            Target::Line(line) => {
                let menu = self.menu_area().unwrap_or_default();
                let y = menu.y + 4.0 + line as f32 * LINE_HEIGHT;
                Rect::new(menu.x + 4.0, y, menu.width - 8.0, LINE_HEIGHT)
            }
        }
    }

    /// Where an Android's name is.
    fn name_area(&self, i: usize) -> Rect {
        let card = self.card(i);
        let x = card.x + 56.0;
        Rect::new(x, card.y + 14.0, self.area(Target::Main(i)).x - x - 12.0, 20.0)
    }

    /// Where the open menu is: below its button, or above if there is no room.
    fn menu_area(&self) -> Option<Rect> {
        let (i, _) = self.menu?;
        let button = self.area(Target::More(i));
        let height = self.items[i].menu().len() as f32 * LINE_HEIGHT + 8.0;
        let below = button.bottom() + 4.0;
        let y = if below + height > HEIGHT - 8.0 { button.y - 4.0 - height } else { below };
        Some(Rect::new(button.right() - MENU_WIDTH, y, MENU_WIDTH, height))
    }

    fn is_enabled(&self, target: Target) -> bool {
        match target {
            Target::New | Target::Machines | Target::Updates => true,
            Target::Main(i) => self.items.get(i).is_some_and(|item| item.main_action().is_some()),
            Target::More(i) => self.items.get(i).is_some_and(|item| !item.menu().is_empty()),
            Target::Line(_) => self.menu.is_some(),
        }
    }

    /// Everything that can be operated while no menu is open.
    fn targets(&self) -> Vec<Target> {
        let on_cards = (0..self.items.len()).flat_map(|i| [Target::Main(i), Target::More(i)]);
        on_cards.chain([Target::New, Target::Machines, Target::Updates]).filter(|&target| self.is_enabled(target)).collect()
    }

    fn target_at(&self, point: (f32, f32)) -> Option<Target> {
        if let Some((i, _)) = self.menu {
            let lines = (0..self.items[i].menu().len()).map(Target::Line);
            return { lines }.find(|&line| self.area(line).contains(point));
        }
        let in_list = (TOP..FOOTER).contains(&point.1);
        self.targets()
            .into_iter()
            .find(|&t| (matches!(t, Target::New | Target::Machines | Target::Updates) || in_list) && self.area(t).contains(point))
    }

    fn press(&mut self, point: (f32, f32)) {
        self.show_focus = false;
        self.pressed = self.target_at(point);
        if self.pressed.is_none() {
            self.menu = None;
        } else if self.menu.is_none() {
            self.focus = self.pressed.unwrap();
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
            Target::Machines => return Outcome::Machines,
            Target::Updates => return Outcome::Updates,
            Target::Main(i) => {
                if let Some(action) = self.items[i].main_action() {
                    return Outcome::Do(i, action);
                }
            }
            Target::More(i) => self.menu = Some((i, 0)),
            Target::Line(line) => {
                if let Some((i, _)) = self.menu.take()
                    && let Some((action, ..)) = self.items[i].menu().get(line)
                {
                    return Outcome::Do(i, *action);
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
                let focus = self.menu.map_or(self.focus, |(_, line)| Target::Line(line));
                return self.activate(focus);
            }
            VK_ESCAPE => {
                self.menu = None;
                return Outcome::Nothing;
            }
            _ => return Outcome::Nothing,
        };
        if let Some((i, line)) = &mut self.menu {
            let count = self.items[*i].menu().len() as isize;
            *line = (*line as isize + step).rem_euclid(count.max(1)) as usize;
        } else if self.show_focus {
            let targets = self.targets();
            let at = targets.iter().position(|&target| target == self.focus);
            let next = at.map_or(0, |at| at as isize + step).rem_euclid(targets.len() as isize);
            self.focus = targets[next as usize];
            if let Target::Main(i) | Target::More(i) = self.focus {
                let card = self.card(i);
                self.scroll((card.bottom() + 4.0 - FOOTER).max(0.0) + (card.y - TOP).min(0.0));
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
        for (i, item) in self.items.iter().enumerate() {
            let card = self.card(i);
            if card.bottom() < TOP || card.y > FOOTER {
                continue;
            }
            canvas.fill(card, RADIUS, theme.card);
            canvas.outline(card, RADIUS, 1.0, theme.card_edge);
            let icon = Rect::new(card.x + 16.0, card.y, 24.0, CARD_HEIGHT);
            let busy = item.state != State::Stopped;
            let colour = if busy { theme.accent } else { theme.text };
            canvas.icon('\u{E8EA}', icon, Font::LargeIcon, colour);
            let name = self.name_area(i);
            canvas.text(&item.android.name, name, Font::Body, Align::Left, theme.text);
            let details = Rect { y: card.y + 36.0, height: 16.0, ..name };
            canvas.text(&item.details, details, Font::Caption, Align::Left, theme.text_secondary);
            let (main, more) = (Target::Main(i), Target::More(i));
            let accent = item.state == State::Stopped;
            canvas.button(self.area(main), &item.button_text(), accent, self.look(main), theme);
            canvas.subtle(self.area(more), self.look(more), theme);
            let enabled = self.is_enabled(more);
            let colour = if enabled { theme.text } else { theme.text_disabled };
            canvas.icon('\u{E712}', self.area(more), Font::Icon, colour);
        }
        // Covers cards that are scrolled out.
        canvas.fill(Rect::new(0.0, 0.0, WIDTH, TOP - 4.0), 0.0, theme.background);
        canvas.fill(Rect::new(0.0, FOOTER, WIDTH, HEIGHT - FOOTER), 0.0, theme.background);
        let title = Rect::new(MARGIN, 16.0, 360.0, 40.0);
        canvas.text("Your Androids", title, Font::Title, Align::Left, theme.text);
        canvas.button(self.area(Target::New), "New Android", false, self.look(Target::New), theme);
        let machines = self.area(Target::Machines);
        canvas.subtle(machines, self.look(Target::Machines), theme);
        canvas.text("Virtual machines", machines, Font::Body, Align::Centre, theme.text);
        let updates = self.area(Target::Updates);
        canvas.subtle(updates, self.look(Target::Updates), theme);
        canvas.icon('\u{E895}', updates, Font::Icon, theme.text);
        let note = Rect::new(MARGIN, FOOTER, WIDTH - 2.0 * MARGIN, HEIGHT - FOOTER);
        canvas.text(&self.note, note, Font::Caption, Align::Left, theme.text_secondary);
        if self.show_focus && self.menu.is_none() {
            canvas.outline(self.area(self.focus).grow(4.0), RADIUS + 4.0, 2.0, theme.text);
        }
        let (Some(area), Some((i, at))) = (self.menu_area(), self.menu) else { return };
        canvas.flyout(area, theme);
        for (line, (_, icon, text)) in self.items[i].menu().into_iter().enumerate() {
            let area = self.area(Target::Line(line));
            canvas.subtle(area, self.look(Target::Line(line)), theme);
            canvas.icon(icon, Rect { width: 40.0, ..area }, Font::Icon, theme.text);
            let label = Rect { x: area.x + 40.0, width: area.width - 44.0, ..area };
            canvas.text(text, label, Font::Body, Align::Left, theme.text);
            if self.show_focus && line == at {
                canvas.outline(area, RADIUS, 2.0, theme.text);
            }
        }
    }
}

/// What a machine is after `snapshots::tidy`
const TIDIED_UP: &str = "tidied up after its snapshot";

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
    image_dir: PathBuf,
    page: Page,
    canvas: Option<Canvas>,
    jobs: Vec<Arc<Job>>,
    /// Androids that were just started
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

/// Starts this program again to show the manager.
pub fn open() -> io::Result<()> {
    start_program(&["--manager".as_ref()])
}

pub fn start_program(args: &[&OsStr]) -> io::Result<()> {
    start_with_output(args, Stdio::null(), Stdio::null())
}

/// Does the same, but with places for what it prints.
pub fn start_with_output(args: &[&OsStr], output: Stdio, errors: Stdio) -> io::Result<()> {
    Command::new(env::current_exe()?)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors)
        .spawn()
        .map(drop)
}

/// Shows the manager until the user closes it.
pub fn run(image_dir: &Path) -> Result<()> {
    unsafe {
        if let Ok(window) = FindWindowW(CLASS, None) {
            bring_to_front(window);
            return Ok(());
        }
        androids::remove_unfinished(image_dir);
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
        let [width, height] = [WIDTH, HEIGHT].map(|length| to_pixels(length, dpi));
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let mut outer = RECT { left: 0, top: 0, right: width, bottom: height };
        AdjustWindowRectExForDpi(&mut outer, style, false, WINDOW_EX_STYLE(0), dpi)?;
        let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
        let (x, y) = settings_window::centre(GetDesktopWindow(), width, height);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("AetherVM"),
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
            image_dir: image_dir.into(),
            page: Page::new(),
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
                match VIRTUAL_KEY(message.wParam.0 as u16) {
                    VK_RETURN => {
                        end_rename(true);
                        continue;
                    }
                    VK_ESCAPE => {
                        end_rename(false);
                        continue;
                    }
                    _ => {}
                }
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

pub fn to_pixels(length: f32, dpi: u32) -> i32 {
    (length * dpi as f32 / 96.0).round() as i32
}

pub fn bring_to_front(window: HWND) {
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        } else if !IsWindowVisible(window).as_bool() {
            let _ = ShowWindow(window, SW_SHOW); // It ran without a window.
        }
        let _ = SetForegroundWindow(window);
    }
}

/// The window of an Android or virtual machine that runs.
pub fn window_of(folder: &Path) -> Option<HWND> {
    struct Search {
        mark: HANDLE,
        found: Option<HWND>,
    }
    unsafe extern "system" fn check(window: HWND, search: LPARAM) -> BOOL {
        let search = unsafe { &mut *(search.0 as *mut Search) };
        if unsafe { GetPropW(window, FOLDER_PROPERTY) } == search.mark {
            search.found = Some(window);
        }
        search.found.is_none().into()
    }
    let mut search = Search { mark: androids::mark(folder), found: None };
    let _ = unsafe { EnumWindows(Some(check), LPARAM(&mut search as *mut _ as isize)) };
    search.found
}

/// Describes an Android by its settings and the space it takes.
fn describe(folder: &Path) -> String {
    let settings = Settings::load(&folder.join(settings::FILE_NAME));
    let mut parts = Vec::new();
    parts.extend(settings.phone.map(|phone| phone.name.to_string()));
    parts.push(format!("{} cores", settings.cores).replace("1 cores", "1 core"));
    parts.push(format!("{} GB memory", settings.memory_gb));
    parts.push(match androids::size(folder) {
        0 => "never started".into(),
        size => format!("{:.1} GB on disk", size as f64 / (1u64 << 30) as f64),
    });
    parts.join("  ·  ")
}

/// Brings the page up to date with the Androids.
fn refresh() {
    let mut errors = Vec::new();
    MANAGER.with_borrow_mut(|manager| {
        let Some(manager) = manager else { return };
        manager.jobs.retain(|job| match job.result.lock().unwrap().take() {
            Some(Err(e)) => {
                errors.push(format!("The Android cannot be {}: {e}", job.what));
                false
            }
            result => result.is_none(),
        });
        manager.started.retain(|(folder, time)| {
            time.elapsed() < START_TIME && !androids::is_locked(folder)
        });
        let items: Vec<_> = androids::list(&manager.image_dir)
            .into_iter()
            .map(|android| {
                let folder = &android.folder;
                let job = manager.jobs.iter().find(|job| job.folder == *folder);
                let state = match job.map(|job| &job.copied) {
                    Some(Some(done)) if job.is_some_and(|job| job.what == TIDIED_UP) => {
                        State::TidyingUp(done.load(Ordering::Relaxed))
                    }
                    Some(Some(done)) => State::Copying(done.load(Ordering::Relaxed)),
                    Some(None) => State::Deleting,
                    None if androids::is_locked(folder) => {
                        if window_of(folder).is_some() { State::Running } else { State::Starting }
                    }
                    None if manager.started.iter().any(|(it, _)| it == folder) => State::Starting,
                    None => State::Stopped,
                };
                Item { details: describe(folder), state, android }
            })
            .collect();
        let running = items.iter().filter(|item| item.state == State::Running).count();
        let free = settings::free_memory();
        let note = format!("{running} running  ·  {free:.1} GB of Windows' memory is free");
        if manager.page.update(items, note) {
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
    let result = match outcome {
        Outcome::Nothing => return,
        Outcome::Machines => {
            start_program(&["--machines".as_ref()])
                .map_err(|e| format!("Cannot show the virtual machines: {e}"))
        }
        Outcome::Updates => {
            updates::look_now().map_err(|e| format!("Cannot look for updates: {e}"))
        }
        Outcome::New => {
            let image_dir = MANAGER.with_borrow(|m| m.as_ref().map(|m| m.image_dir.clone()));
            let Some(image_dir) = image_dir else { return };
            let name = androids::free_name("Android", &androids::list(&image_dir));
            androids::create(&image_dir, &name)
                .map(drop)
                .map_err(|e| format!("Cannot make another Android: {e}"))
        }
        Outcome::Do(i, action) => {
            let found = MANAGER.with_borrow(|manager| {
                let manager = manager.as_ref()?;
                let android = manager.page.items.get(i)?.android.clone();
                Some((manager.window, manager.image_dir.clone(), android))
            });
            let Some((window, image_dir, android)) = found else { return };
            act(window, image_dir, android, i, action)
        }
    };
    refresh();
    if let Err(e) = result {
        show_error(&e);
    }
}

fn act(
    window: HWND,
    image_dir: PathBuf,
    android: Android,
    i: usize,
    action: Action,
) -> std::result::Result<(), String> {
    let Android { folder, name, .. } = android;
    let android_window = window_of(&folder);
    match action {
        Action::Start => {
            let needed = Settings::load(&folder.join(settings::FILE_NAME)).memory_gb;
            let free = settings::free_memory();
            let title = format!("Start {name} with little free memory?");
            let text = format!(
                "It needs {needed} GB, but Windows has only {free:.1} GB free. Everything may become \
                 slow."
            );
            if free < needed as f64 && !ask(&title, &text, "Start") {
                return Ok(());
            }
            start_program(&["--open".as_ref(), folder.as_os_str()])
                .map_err(|e| format!("{name} cannot start: {e}"))?;
            MANAGER.with_borrow_mut(|manager| {
                if let Some(manager) = manager {
                    manager.started.push((folder, Instant::now()));
                }
            });
        }
        Action::Show => android_window.into_iter().for_each(bring_to_front),
        Action::ShutDown => {
            if let Some(window) = android_window {
                let _ = unsafe { PostMessageW(window, WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
        }
        Action::Settings => {
            if let Some(window) = android_window {
                // It knows how to use the new settings.
                bring_to_front(window);
                toolbar::click(window, Tool::Settings);
            } else {
                settings_window::open(window, folder.join(settings::FILE_NAME), None)
                    .map_err(|e| format!("Cannot show the settings: {e}"))?;
            }
        }
        Action::Rename => start_rename(window, i, folder, &name),
        Action::Copy => {
            let others = androids::list(&image_dir);
            let copy_name = androids::free_name(&format!("{name} copy"), &others);
            let first = format!("{name} copy");
            let taken = others.iter().any(|android| android.name == first);
            let copy_name = if taken { copy_name } else { first };
            let source = folder.clone();
            start_job(folder, Some(AtomicU32::new(0)), "copied", move |job| {
                androids::copy(&image_dir, &source, &copy_name, |done| {
                    let percent = (done * 100.0) as u32;
                    job.copied.as_ref().unwrap().store(percent, Ordering::Relaxed);
                    !STOP.load(Ordering::Relaxed)
                })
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
            let text = "Its apps, games, accounts, files and snapshots are deleted for good. This \
                        cannot be undone.";
            if ask(&format!("Delete {name}?"), text, "Delete") {
                let target = folder.clone();
                start_job(folder, None, "deleted completely", move |_| androids::delete(&image_dir, &target));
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

/// Puts a box over an Android's name, for a new one.
fn start_rename(window: HWND, i: usize, folder: PathBuf, name: &str) {
    end_rename(true);
    let area = MANAGER.with_borrow(|manager| Some(manager.as_ref()?.page.name_area(i)));
    let Some(name_box) = area.and_then(|area| name_box::show(window, area, name)) else { return };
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
        // A name that did not change would give the main Android's window another title.
        let current = MANAGER.with_borrow(|manager| {
            let items = &manager.as_ref()?.page.items;
            let item = items.iter().find(|item| item.android.folder == folder)?;
            Some(item.android.name.clone())
        });
        if current.as_deref() != Some(name.trim()) {
            if let Err(e) = androids::rename(&folder, &name) {
                show_error(&format!("The name cannot be changed: {e}"));
            } else if let Some(window) = window_of(&folder) {
                let title = HSTRING::from(androids::title(&folder));
                let _ = unsafe { SetWindowTextW(window, &title) };
            }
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
            let jobs = manager.iter().flat_map(|manager| &manager.jobs);
            jobs.filter(|job| job.result.lock().unwrap().is_none()).count() > 0
        })
    };
    let text = "An Android is still being copied or deleted.";
    if busy() && !ask("Stop copying and close?", text, "Stop and close") {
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
                end_rename(true);
                let turned = (w.0 >> 16) as i16 as f32 / WHEEL_DELTA as f32;
                with_page(|page| {
                    page.menu = None;
                    page.scroll(-turned * CARD_DISTANCE);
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

    fn page(states: &[State]) -> Page {
        let mut page = Page::new();
        page.update(items(states), String::new());
        page
    }

    fn items(states: &[State]) -> Vec<Item> {
        let item = |(i, &state): (usize, &State)| {
            let (folder, name) = (i.to_string().into(), format!("Android {i}"));
            let android = Android { folder, name, is_main: i == 0 };
            Item { android, details: String::new(), state }
        };
        states.iter().enumerate().map(item).collect()
    }

    fn click(page: &mut Page, target: Target) -> Outcome {
        let area = page.area(target);
        let point = (area.x + area.width / 2.0, area.y + area.height / 2.0);
        page.press(point);
        page.release(point)
    }

    #[test]
    fn buttons_depend_on_the_state() {
        let mut page = page(&[State::Running, State::Stopped, State::Copying(5)]);
        assert_eq!(click(&mut page, Target::Main(0)), Outcome::Do(0, Action::Show));
        assert_eq!(click(&mut page, Target::Main(1)), Outcome::Do(1, Action::Start));
        assert_eq!(click(&mut page, Target::Main(2)), Outcome::Nothing);
        assert_eq!(click(&mut page, Target::More(2)), Outcome::Nothing);
        assert_eq!(page.menu, None);
        assert_eq!(click(&mut page, Target::New), Outcome::New);

        click(&mut page, Target::More(1));
        assert_eq!(click(&mut page, Target::Line(4)), Outcome::Do(1, Action::Delete));
        click(&mut page, Target::More(0));
        assert_eq!(click(&mut page, Target::Line(2)), Outcome::Do(0, Action::ShutDown));
        // Clicking elsewhere only closes the menu.
        click(&mut page, Target::More(0));
        let outside = (1.0, 1.0);
        page.press(outside);
        assert_eq!((page.release(outside), page.menu), (Outcome::Nothing, None));
    }

    #[test]
    fn the_main_android_stays() {
        let items = items(&[State::Stopped, State::Stopped]);
        let can_go = |item: &Item| item.menu().iter().any(|line| line.0 == Action::Delete);
        assert!(!can_go(&items[0]) && can_go(&items[1]));
    }

    #[test]
    fn a_menu_never_acts_on_another_android() {
        let mut page = page(&[State::Stopped; 3]);
        click(&mut page, Target::More(2));
        let mut fewer = items(&[State::Stopped; 3]);
        fewer.remove(1);
        page.update(fewer, String::new());
        assert_eq!(page.menu, None);
        // Nor does it do something else because the state changed.
        click(&mut page, Target::More(1));
        page.press((page.area(Target::Line(2)).x + 5.0, page.area(Target::Line(2)).y + 5.0));
        let mut started = page.items.clone();
        started[1].state = State::Running;
        page.update(started, String::new());
        assert_eq!((page.menu, page.pressed), (None, None));
    }

    #[test]
    fn long_lists_scroll() {
        let mut page = page(&[State::Stopped; 9]);
        // A card below the footer cannot be hit.
        assert_eq!(click(&mut page, Target::Main(8)), Outcome::Nothing);
        page.scroll(9999.0);
        assert!(page.card(8).bottom() <= FOOTER);
        assert_eq!(click(&mut page, Target::Main(8)), Outcome::Do(8, Action::Start));
        click(&mut page, Target::More(8));
        assert!(page.menu_area().unwrap().bottom() <= HEIGHT);
        page.menu = None;
        page.update(items(&[State::Stopped; 2]), String::new());
        assert_eq!((page.scrolled, page.focus), (0.0, Target::New));
    }

    #[test]
    fn the_keyboard_reaches_everything() {
        let mut page = page(&[State::Stopped, State::Stopped]);
        // The first key only shows the focus.
        for key in [VK_TAB, VK_TAB, VK_TAB, VK_TAB, VK_RETURN, VK_DOWN] {
            assert_eq!(page.press_key(key, false), Outcome::Nothing);
        }
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Do(1, Action::Rename));
        page.press_key(VK_TAB, false);
        assert_eq!(page.press_key(VK_SPACE, false), Outcome::New);
        page.press_key(VK_TAB, false);
        assert_eq!(page.press_key(VK_SPACE, false), Outcome::Machines);
        page.press_key(VK_TAB, false);
        assert_eq!(page.press_key(VK_SPACE, false), Outcome::Updates);
        page.press_key(VK_TAB, false);
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Do(0, Action::Start));
    }
}
