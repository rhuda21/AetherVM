//! The bar with menus at the top of a virtual machine's window.

use crate::fluent::{self, Align, Canvas, Font, Look, Rect, Theme};
use crate::usb_menu::UsbState;
use aethervm_core::UsbId;
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCSTR, PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM machine bar");
// In units of 1/96 inch
const HEIGHT: i32 = 36;
const GAP: f32 = 4.0;
/// A click on the open menu's title closes it, and must not open it again.
const REOPEN_TIME: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Settings,
    Manager,
    Screenshot,
    /// Pauses the machine, or lets it go on
    Pause,
    Restart,
    ShutDown,
    SwitchOff,
    FullScreen,
    OriginalSize,
    Follow,
    Stretch,
    /// Unplugs the screen from the machine, or plugs it in again
    Unplug,
    /// Lets the machine run without a window
    Hide,
    /// Takes shortcuts from Windows, or leaves them to it
    GrabKeys,
    Keys(&'static [u16]),
    InsertDisc,
    EjectDisc,
    /// Puts the disc with AetherVM Tools in
    InsertTools,
    /// Shows the settings for the shared folder
    SharedFolder,
    /// Tells how to open that folder in Linux
    LinuxFolderHelp,
    /// Shares copied text with the machine, or stops that
    ShareClipboard,
    /// Stops copying files into the machine
    StopFiles,
    /// Connects or disconnects a device of this computer
    Usb(UsbId),
    /// Tells how to get USB devices
    UsbHelp,
    /// Only tells something
    None,
}

#[derive(Clone, Copy, PartialEq)]
enum Menu {
    Machine,
    View,
    Input,
    Devices,
}

/// The menus with their titles, the widths of these, and their icons.
const MENUS: [(Menu, &str, f32, char); 4] = [
    (Menu::Machine, "Machine", 100.0, '\u{E977}'),
    (Menu::View, "View", 78.0, '\u{E7F4}'),
    (Menu::Input, "Input", 80.0, '\u{E765}'),
    (Menu::Devices, "Devices", 98.0, '\u{E958}'),
];

/// What the menus depend on.
#[derive(Default)]
pub struct State {
    pub is_paused: bool,
    pub full_screen: bool,
    pub follows_window: bool,
    /// Whether the machine can do that, with its graphics card or AetherVM Tools
    pub can_follow: bool,
    /// Whether its graphics card can lose its screen
    pub can_unplug: bool,
    /// Whether a small picture is enlarged to fill the window
    pub stretches: bool,
    pub is_unplugged: bool,
    pub grabs_keys: bool,
    /// The name of the disc in the drive
    pub disc: Option<String>,
    /// Whether AetherVM Tools runs in the machine, or nothing if it cannot
    pub tools: Option<bool>,
    pub shares_clipboard: bool,
    /// The name of the shared folder, and whether AetherVM Tools is too old for it
    pub shared_folder: Option<String>,
    pub needs_newer_tools: bool,
    /// Whether the machine has the card with which Linux can use it
    pub knows_linux_folder: bool,
    /// Whether files are being copied into the machine
    pub copies_files: bool,
    /// Whether another disc is noticed at once, and not only at the next start
    pub changes_disc_now: bool,
    /// The USB devices of this computer
    pub usb: Option<UsbState>,
}

/// The icon of an action in Windows' own icon font.
fn icon(action: Action) -> Option<char> {
    Some(match action {
        Action::Settings => '\u{E713}',
        Action::Manager => '\u{E8FD}',
        Action::Screenshot => '\u{E722}',
        Action::Pause => '\u{E769}',
        Action::Restart => '\u{E72C}',
        Action::ShutDown => '\u{E7E8}',
        Action::SwitchOff => '\u{E711}',
        Action::FullScreen => '\u{E740}',
        Action::OriginalSize => '\u{E73F}',
        Action::Unplug => '\u{E7F4}',
        Action::Hide => '\u{ED1A}',
        Action::Keys(_) => '\u{E765}',
        Action::InsertDisc => '\u{E958}',
        Action::EjectDisc => '\u{F847}',
        Action::InsertTools => '\u{E90F}',
        Action::SharedFolder => '\u{E8B7}',
        Action::LinuxFolderHelp => '\u{E897}',
        Action::StopFiles => '\u{E711}',
        Action::Usb(_) | Action::UsbHelp => '\u{E88E}',
        Action::Follow | Action::Stretch | Action::GrabKeys | Action::ShareClipboard | Action::None => return None,
    })
}

struct Item {
    text: String,
    action: Action,
    is_on: bool,
    /// Whether a line separates it from the one before
    starts_group: bool,
}

fn item(text: &str, action: Action) -> Item {
    Item { text: text.into(), action, is_on: false, starts_group: false }
}

fn items(menu: Menu, state: &State) -> Vec<Item> {
    const CTRL: u16 = 29;
    const ALT: u16 = 56;
    match menu {
        Menu::Machine => vec![
            item("Settings...", Action::Settings),
            item("Take a screenshot", Action::Screenshot),
            item("Show all machines", Action::Manager),
            item("Run without a window", Action::Hide),
            Item {
                starts_group: true,
                is_on: state.is_paused,
                ..item("Pause", Action::Pause)
            },
            item("Restart at once...", Action::Restart),
            item("Shut down", Action::ShutDown),
            item("Switch off at once...", Action::SwitchOff),
        ],
        Menu::View => {
            let mut items = vec![
                Item {
                    is_on: state.full_screen,
                    ..item("Full screen\tCtrl+Alt+Enter", Action::FullScreen)
                },
                item("Original size", Action::OriginalSize),
                Item {
                    is_on: state.stretches,
                    starts_group: true,
                    ..item("Stretch the picture to the window", Action::Stretch)
                },
            ];
            if state.can_follow {
                let follow = item("Resize with the window", Action::Follow);
                items.push(Item { is_on: state.follows_window, ..follow });
            }
            if state.can_unplug {
                let unplug = item("Unplug the screen", Action::Unplug);
                items.push(Item { is_on: state.is_unplugged, starts_group: true, ..unplug });
            }
            items
        }
        Menu::Input => vec![
            Item {
                is_on: state.grabs_keys,
                ..item("Windows shortcuts go to the machine", Action::GrabKeys)
            },
            Item {
                starts_group: true,
                ..item("Send Ctrl+Alt+Delete", Action::Keys(&[CTRL, ALT, 111]))
            },
            item("Send Alt+Tab", Action::Keys(&[ALT, 15])),
            item("Send Alt+F4", Action::Keys(&[ALT, 62])),
            item("Send Windows key", Action::Keys(&[125])),
            Item {
                starts_group: true,
                ..item("Send Ctrl+Alt+F1", Action::Keys(&[CTRL, ALT, 59]))
            },
            item("Send Ctrl+Alt+F2", Action::Keys(&[CTRL, ALT, 60])),
            item("Send Ctrl+Alt+F3", Action::Keys(&[CTRL, ALT, 61])),
        ],
        Menu::Devices => {
            let mut items = vec![match &state.disc {
                Some(name) => item(&format!("Disc: {name}"), Action::None),
                None => item("No disc", Action::None),
            }];
            items.push(item("Insert a disc...", Action::InsertDisc));
            if state.disc.is_some() {
                items.push(item("Eject the disc", Action::EjectDisc));
            }
            if !state.changes_disc_now {
                let note = item("Changes are for the next start", Action::None);
                items.push(Item { starts_group: true, ..note });
            }
            if let Some(is_running) = state.tools {
                let insert = item("Insert AetherVM Tools (Windows)", Action::InsertTools);
                items.push(Item { starts_group: true, ..insert });
                let share = item("Share copied text", Action::ShareClipboard);
                let missing = item("Sharing copied text needs AetherVM Tools", Action::None);
                let is_on = state.shares_clipboard;
                items.push(if is_running { Item { is_on, ..share } } else { missing });
                if is_running && state.shared_folder.is_some() && state.needs_newer_tools {
                    items.push(item("The folder needs the newer AetherVM Tools", Action::None));
                }
                if state.copies_files {
                    items.push(item("Stop copying files", Action::StopFiles));
                }
            }
            if state.tools.is_some() || state.knows_linux_folder {
                let folder = match &state.shared_folder {
                    Some(name) => item(&format!("Shared folder: {name}"), Action::SharedFolder),
                    None => item("Share a folder...", Action::SharedFolder),
                };
                items.push(Item { starts_group: true, ..folder });
                if state.knows_linux_folder && state.shared_folder.is_some() {
                    items.push(item("Open the folder in Linux...", Action::LinuxFolderHelp));
                }
            }
            let usb = state.usb.iter().flat_map(usb_items).enumerate();
            items.extend(usb.map(|(i, item)| Item { starts_group: i == 0, ..item }));
            items
        }
    }
}

fn usb_items(usb: &UsbState) -> Vec<Item> {
    match usb {
        UsbState::TooOld => vec![item("USB devices need USB 3.0 (Settings)", Action::None)],
        UsbState::NoProgram => vec![item("Connect USB devices...", Action::UsbHelp)],
        UsbState::Devices { devices, changes_now } => {
            let title = match (devices.is_empty(), changes_now) {
                (true, _) => "No USB devices",
                (_, true) => "USB devices",
                (_, false) => "USB devices for the next start",
            };
            let devices = devices.iter().map(|device| Item {
                is_on: device.is_on,
                ..item(&device.text, Action::Usb(device.id))
            });
            std::iter::once(item(title, Action::None)).chain(devices).collect()
        }
    }
}

struct Bar {
    window: HWND,
    state: fn() -> State,
    act: fn(Action),
}

thread_local! {
    // Used by the window's thread only. The numbers are positions in `MENUS`.
    static BAR: RefCell<Option<Bar>> = const { RefCell::new(None) };
    static HOVER: Cell<Option<usize>> = const { Cell::new(None) };
    static OPEN: Cell<Option<usize>> = const { Cell::new(None) };
    static CLOSED: Cell<Option<(usize, Instant)>> = const { Cell::new(None) };
    static CANVAS: RefCell<Option<Canvas>> = const { RefCell::new(None) };
}

pub fn height(dpi: u32) -> i32 {
    HEIGHT * dpi as i32 / 96
}

/// Creates the bar. The parent has to give it its place. `state` is asked whenever a menu opens,
/// and `act` gets what the user chooses.
pub fn create(parent: HWND, state: fn() -> State, act: fn(Action)) -> Result<HWND> {
    follow_theme();
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(bar_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let (extended, style) = (WINDOW_EX_STYLE(0), WS_CHILD | WS_VISIBLE);
        let window =
            CreateWindowExW(extended, CLASS, None, style, 0, 0, 0, 0, parent, None, instance, None)?;
        BAR.set(Some(Bar { window, state, act }));
        Ok(window)
    }
}

/// Lets Windows draw menus in the theme the user has chosen. It has no official way for that, so
/// they stay light if this one is missing.
fn follow_theme() {
    const SET_APP_MODE: usize = 135;
    const REFRESH_MENUS: usize = 136;
    const ALLOW_DARK: i32 = 1;
    unsafe {
        let Ok(library) = LoadLibraryW(w!("uxtheme.dll")) else { return };
        let find = |number: usize| GetProcAddress(library, PCSTR(number as *const u8));
        if let (Some(set_mode), Some(refresh)) = (find(SET_APP_MODE), find(REFRESH_MENUS)) {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
            set_mode(ALLOW_DARK);
            let refresh: unsafe extern "system" fn() = std::mem::transmute(refresh);
            refresh();
        }
    }
}

/// Where a menu's title is.
fn title_area(i: usize) -> Rect {
    let x = GAP + MENUS[..i].iter().map(|menu| menu.2 + GAP).sum::<f32>();
    Rect::new(x, GAP, MENUS[i].2, HEIGHT as f32 - 2.0 * GAP)
}

fn title_at(window: HWND, l: LPARAM) -> Option<usize> {
    let scale = 96.0 / unsafe { GetDpiForWindow(window) } as f32;
    let point = (l.0 as i16 as f32 * scale, (l.0 >> 16) as i16 as f32 * scale);
    (0..MENUS.len()).find(|&i| title_area(i).contains(point))
}

fn redraw(window: HWND) {
    let _ = unsafe { InvalidateRect(window, None, false) };
}

/// Draws an icon for a line of a menu, in one colour and with transparency.
fn draw_icon(icon: char, size: i32, colour: u32) -> Option<HBITMAP> {
    unsafe {
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // Top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let dc = CreateCompatibleDC(None);
        // The old name of the icon font, which Windows 11 has as well
        let font = CreateFontW(
            -size,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            0,
            w!("Segoe MDL2 Assets"),
        );
        let old = (SelectObject(dc, bitmap), SelectObject(dc, font));
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        SetBkMode(dc, TRANSPARENT);
        let mut area = RECT { left: 0, top: 0, right: size, bottom: size };
        let mut text = [icon as u16];
        DrawTextW(dc, &mut text, &mut area, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOCLIP);
        let _ = GdiFlush();
        let [_, red, green, blue] = colour.to_be_bytes();
        let pixels = std::slice::from_raw_parts_mut(bits as *mut [u8; 4], (size * size) as usize);
        for pixel in pixels {
            // It was drawn white on black, so any colour tells how much is covered.
            let cover = pixel[1];
            let part = |colour: u8| (colour as u32 * cover as u32 / 255) as u8;
            *pixel = [part(blue), part(green), part(red), cover];
        }
        SelectObject(dc, old.0);
        SelectObject(dc, old.1);
        let _ = DeleteObject(font);
        let _ = DeleteDC(dc);
        Some(bitmap)
    }
}

/// Shows a menu until the user has chosen something, or not.
fn open(window: HWND, i: usize) {
    let found = BAR.with_borrow(|bar| bar.as_ref().map(|bar| (bar.state, bar.act)));
    let Some((state, act)) = found else { return };
    let items = items(MENUS[i].0, &state());
    let area = title_area(i);
    let scale = unsafe { GetDpiForWindow(window) } as f32 / 96.0;
    let mut corner =
        POINT { x: (area.x * scale) as i32, y: ((area.bottom() + 2.0) * scale) as i32 };
    OPEN.set(Some(i));
    redraw(window);
    let mut icons = Vec::new();
    let colour = Theme::current().text;
    let chosen = unsafe {
        let _ = ClientToScreen(window, &mut corner);
        let Ok(menu) = CreatePopupMenu() else { return };
        // Icons and check marks share a column.
        let look = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_STYLE,
            dwStyle: MNS_CHECKORBMP,
            ..Default::default()
        };
        let _ = SetMenuInfo(menu, &look);
        for (number, item) in (1..).zip(&items) {
            if item.starts_group {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }
            let mut flags = MF_STRING;
            if item.is_on {
                flags |= MF_CHECKED;
            }
            if item.action == Action::None {
                flags |= MF_GRAYED;
            }
            // A single & would underline the next letter.
            let text = HSTRING::from(item.text.replace('&', "&&"));
            let _ = AppendMenuW(menu, flags, number, &text);
            let icon = icon(item.action).filter(|_| !item.is_on);
            if let Some(icon) = icon.and_then(|icon| draw_icon(icon, (16.0 * scale) as i32, colour)) {
                let change = MENUITEMINFOW {
                    cbSize: size_of::<MENUITEMINFOW>() as u32,
                    fMask: MIIM_BITMAP,
                    hbmpItem: icon,
                    ..Default::default()
                };
                let _ = SetMenuItemInfoW(menu, number as u32, false, &change);
                icons.push(icon);
            }
        }
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN;
        let chosen = TrackPopupMenuEx(menu, flags.0, corner.x, corner.y, window, None);
        let _ = DestroyMenu(menu);
        for icon in icons {
            let _ = DeleteObject(icon);
        }
        chosen.0 as usize
    };
    OPEN.set(None);
    CLOSED.set(Some((i, Instant::now())));
    redraw(window);
    if let Some(item) = chosen.checked_sub(1).and_then(|number| items.get(number)) {
        act(item.action);
    }
}

extern "system" fn bar_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match message {
            WM_PAINT => {
                let theme = Theme::current();
                CANVAS.with_borrow_mut(|canvas| {
                    let background = Some(theme.background);
                    fluent::paint(window, canvas, background, |canvas| draw(window, canvas, &theme));
                });
            }
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_MOUSEMOVE => {
                let hover = title_at(window, l);
                if HOVER.replace(hover) != hover {
                    redraw(window);
                }
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
            }
            WM_MOUSELEAVE => {
                HOVER.set(None);
                redraw(window);
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let just_closed = CLOSED.take().filter(|(_, time)| time.elapsed() < REOPEN_TIME);
                if let Some(i) = title_at(window, l)
                    && just_closed.is_none_or(|(closed, _)| closed != i)
                {
                    open(window, i);
                }
            }
            WM_DESTROY => BAR.set(None),
            _ => return DefWindowProcW(window, message, w, l),
        }
    }
    LRESULT(0)
}

/// Draws the bar anew, perhaps in another theme.
pub fn refresh() {
    follow_theme();
    BAR.with_borrow(|bar| bar.iter().for_each(|bar| redraw(bar.window)));
}

fn draw(window: HWND, canvas: &Canvas, theme: &Theme) {
    for (i, &(_, title, _, icon)) in MENUS.iter().enumerate() {
        let look = match (OPEN.get(), HOVER.get()) {
            (Some(open), _) if open == i => Look::Pressed,
            (None, Some(hovered)) if hovered == i => Look::Hovered,
            _ => Look::Normal,
        };
        let area = title_area(i);
        canvas.subtle(area, look, theme);
        canvas.icon(icon, Rect { width: 36.0, ..area }, Font::Icon, theme.text);
        let text = Rect { x: area.x + 36.0, width: area.width - 38.0, ..area };
        canvas.text(title, text, Font::Body, Align::Left, theme.text);
    }
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut client) };
    let edge = Rect::new(0.0, HEIGHT as f32 - 1.0, client.right as f32, 1.0);
    canvas.fill(edge, 0.0, theme.divider);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb_menu::UsbLine;

    fn actions(menu: Menu, state: &State) -> Vec<Action> {
        items(menu, state).into_iter().map(|item| item.action).collect()
    }

    #[test]
    fn the_disc_can_be_ejected_if_there_is_one() {
        let mut state = State { changes_disc_now: true, ..State::default() };
        assert_eq!(actions(Menu::Devices, &state), [Action::None, Action::InsertDisc]);
        state.disc = Some("a & b.iso".into());
        assert!(actions(Menu::Devices, &state).contains(&Action::EjectDisc));
        state.changes_disc_now = false;
        assert_eq!(items(Menu::Devices, &state).last().unwrap().action, Action::None);
    }

    #[test]
    fn a_shared_folder_comes_with_help_for_linux() {
        let mut state = State { knows_linux_folder: true, ..State::default() };
        assert!(!actions(Menu::Devices, &state).contains(&Action::LinuxFolderHelp));
        state.shared_folder = Some("Documents".into());
        let found = actions(Menu::Devices, &state);
        assert!(found.ends_with(&[Action::SharedFolder, Action::LinuxFolderHelp]));
    }

    #[test]
    fn usb_devices_come_last() {
        let id = UsbId { vendor: 1, product: 2 };
        let line = UsbLine { id, text: "Stick".into(), is_on: true };
        let usb = Some(UsbState::Devices { devices: vec![line], changes_now: true });
        let items = items(Menu::Devices, &State { usb, ..State::default() });
        let [.., title, stick] = &items[..] else { panic!("too few") };
        assert!(title.starts_group && title.action == Action::None);
        assert!(stick.is_on && !stick.starts_group && stick.action == Action::Usb(id));
    }

    #[test]
    fn switches_show_what_is_on() {
        let state = State { follows_window: true, can_follow: true, ..State::default() };
        let on = items(Menu::View, &state).into_iter().filter(|item| item.is_on);
        assert_eq!(on.map(|item| item.action).collect::<Vec<_>>(), [Action::Follow]);
        assert!(!actions(Menu::View, &State::default()).contains(&Action::Follow));
    }

    #[test]
    fn titles_do_not_overlap() {
        for i in 1..MENUS.len() {
            assert!(title_area(i - 1).right() < title_area(i).x);
        }
        assert!(title_area(MENUS.len() - 1).right() < 640.0);
    }
}
