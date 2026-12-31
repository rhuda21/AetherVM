//! The strip of buttons beside the screen.

use crate::fluent::{self, Canvas, Font, RADIUS, Rect, Theme};
use std::cell::{Cell, RefCell};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, Result, w};

/// Sent to the window that has the toolbar, with the tool's number and a `Press`.
pub const WM_TOOL: u32 = WM_APP + 2;

#[derive(Clone, Copy, PartialEq)]
pub enum Tool {
    FullScreen,
    VolumeUp,
    VolumeDown,
    Turn,
    Screenshot,
    Pause,
    Install,
    Fetch,
    Keys,
    Mouse,
    Androids,
    Settings,
    Back,
    Home,
    Recent,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Press {
    Down,
    /// Let go on the button, so this was a click.
    Up,
    /// Let go elsewhere, or interrupted.
    Cancel,
}

/// The tools with their icons in Windows' own icon font.
const TOOLS: [(Tool, char, PCWSTR); 15] = [
    (Tool::FullScreen, '\u{E740}', w!("Full screen (Alt+Enter)")),
    (Tool::VolumeUp, '\u{E995}', w!("Volume up (F12)")),
    (Tool::VolumeDown, '\u{E993}', w!("Volume down (F11)")),
    (Tool::Turn, '\u{E7AD}', w!("Turn the screen")),
    (Tool::Screenshot, '\u{E722}', w!("Take a screenshot")),
    (Tool::Pause, '\u{E769}', w!("Pause or continue")),
    (Tool::Install, '\u{E710}', w!("Install apps or send files (or drop them on the screen)")),
    (Tool::Fetch, '\u{E896}', w!("Copy Android's Downloads to Windows")),
    (Tool::Keys, '\u{E765}', w!("Keys and gamepad for this app")),
    (Tool::Mouse, '\u{E962}', w!("Mouse or finger in this app")),
    (Tool::Androids, '\u{E8A9}', w!("Your Androids")),
    (Tool::Settings, '\u{E713}', w!("Settings")),
    (Tool::Back, '\u{E72B}', w!("Back (Esc or right click)")),
    (Tool::Home, '\u{E80F}', w!("Home (middle click)")),
    (Tool::Recent, '\u{E7C4}', w!("Recent apps")),
];
/// These many tools are at the bottom, the others at the top.
const BOTTOM_TOOLS: usize = 3;

/// Lines separate the groups that start with these tools.
const GROUPS: [Tool; 3] = [Tool::Turn, Tool::Install, Tool::Keys];

// In units of 1/96 inch
const WIDTH: i32 = 48;
const BUTTON_HEIGHT: i32 = 40;
/// Between a button's visible part and its edge
const GAP: f32 = 3.0;

thread_local! {
    // Used by the window's thread only. The numbers are positions in `TOOLS`.
    static HOVER: Cell<Option<usize>> = const { Cell::new(None) };
    static PRESS: Cell<Option<usize>> = const { Cell::new(None) };
    static TIPS: Cell<HWND> = Cell::new(HWND::default());
    static CANVAS: RefCell<Option<Canvas>> = const { RefCell::new(None) };
}

/// Decodes a WM_TOOL message.
pub fn decode(wparam: WPARAM, lparam: LPARAM) -> Option<(Tool, Press)> {
    let press = [Press::Down, Press::Up, Press::Cancel];
    Some((TOOLS.get(wparam.0)?.0, *press.get(lparam.0 as usize)?))
}

/// Does the same as a click on a tool of the toolbar in `parent`.
pub fn click(parent: HWND, tool: Tool) {
    if let Some(i) = TOOLS.iter().position(|known| known.0 == tool) {
        let _ = unsafe { PostMessageW(parent, WM_TOOL, WPARAM(i), LPARAM(Press::Up as isize)) };
    }
}

/// How wide the toolbar is at this many pixels per inch.
pub fn width(dpi: u32) -> i32 {
    scale(WIDTH, dpi)
}

fn scale(length: i32, dpi: u32) -> i32 {
    length * dpi as i32 / 96
}

/// Creates the toolbar. The parent has to give it its place.
pub fn create(parent: HWND) -> Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let classes = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES, // Tooltips
        };
        InitCommonControlsEx(&classes).ok()?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(toolbar_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("AetherVM toolbar"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let style = WINDOW_EX_STYLE(0);
        let (class, visible) = (w!("AetherVM toolbar"), WS_CHILD | WS_VISIBLE);
        let bar =
            CreateWindowExW(style, class, None, visible, 0, 0, 0, 0, parent, None, instance, None)?;

        let style = WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP | TTS_NOPREFIX);
        let tips = CreateWindowExW(
            WS_EX_TOPMOST,
            TOOLTIPS_CLASSW,
            None,
            style,
            0,
            0,
            0,
            0,
            bar,
            None,
            instance,
            None,
        )?;
        for i in 0..TOOLS.len() {
            SendMessageW(tips, TTM_ADDTOOLW, WPARAM(0), LPARAM(&tip(bar, i) as *const _ as isize));
        }
        if Theme::current().dark {
            let _ = SetWindowTheme(tips, w!("DarkMode_Explorer"), None);
        }
        TIPS.set(tips);
        Ok(bar)
    }
}

/// Describes a button to the tooltip window.
fn tip(bar: HWND, i: usize) -> TTTOOLINFOW {
    TTTOOLINFOW {
        cbSize: size_of::<TTTOOLINFOW>() as u32,
        uFlags: TTF_SUBCLASS,
        hwnd: bar,
        uId: i,
        rect: button(bar, i),
        lpszText: PWSTR(TOOLS[i].2.as_ptr().cast_mut()),
        ..Default::default()
    }
}

/// Where a button is. All of them shrink if they would not fit.
fn button(bar: HWND, i: usize) -> RECT {
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(bar, &mut client) };
    let dpi = unsafe { GetDpiForWindow(bar) };
    let count = TOOLS.len() as i32;
    let height = scale(BUTTON_HEIGHT, dpi).min(client.bottom / count);
    let i = i as i32;
    let from_bottom = i >= count - BOTTOM_TOOLS as i32;
    let top = if from_bottom { client.bottom - (count - i) * height } else { i * height };
    RECT { left: 0, top, right: client.right, bottom: top + height }
}

fn button_at(bar: HWND, lparam: LPARAM) -> Option<usize> {
    let (x, y) = (lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32);
    (0..TOOLS.len()).find(|&i| {
        let area = button(bar, i);
        (area.left..area.right).contains(&x) && (area.top..area.bottom).contains(&y)
    })
}

extern "system" fn toolbar_proc(bar: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let redraw = || {
        let _ = unsafe { InvalidateRect(bar, None, false) };
    };
    let tell = |i: usize, press: Press| unsafe {
        if let Ok(parent) = GetParent(bar) {
            SendMessageW(parent, WM_TOOL, WPARAM(i), LPARAM(press as isize));
        }
    };
    unsafe {
        match message {
            WM_PAINT => {
                let theme = Theme::current();
                CANVAS.with_borrow_mut(|canvas| {
                    fluent::paint(bar, canvas, Some(theme.background), |canvas| {
                        draw(bar, canvas, &theme)
                    });
                });
            }
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_SIZE => {
                for i in 0..TOOLS.len() {
                    let tip = tip(bar, i);
                    let tip = LPARAM(&tip as *const _ as isize);
                    SendMessageW(TIPS.get(), TTM_NEWTOOLRECTW, WPARAM(0), tip);
                }
            }
            WM_MOUSEMOVE => {
                let hover = button_at(bar, l);
                if HOVER.replace(hover) != hover {
                    redraw();
                }
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: bar,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
            }
            WM_MOUSELEAVE => {
                HOVER.set(None);
                redraw();
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                if let Some(i) = button_at(bar, l) {
                    PRESS.set(Some(i));
                    SetCapture(bar);
                    redraw();
                    tell(i, Press::Down);
                }
            }
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                // Releasing the capture sends WM_CAPTURECHANGED, so clear the press first.
                if let Some(i) = PRESS.take() {
                    let clicked = message == WM_LBUTTONUP && button_at(bar, l) == Some(i);
                    if message == WM_LBUTTONUP {
                        let _ = ReleaseCapture();
                    }
                    redraw();
                    tell(i, if clicked { Press::Up } else { Press::Cancel });
                }
            }
            _ => return DefWindowProcW(bar, message, w, l),
        }
    }
    LRESULT(0)
}

fn draw(bar: HWND, canvas: &Canvas, theme: &Theme) {
    let scale = 96.0 / unsafe { GetDpiForWindow(bar) } as f32;
    for (i, &(tool, icon, _)) in TOOLS.iter().enumerate() {
        let RECT { left, top, right, bottom } = button(bar, i);
        let [x, y, width, height] =
            [left, top, right - left, bottom - top].map(|length| length as f32 * scale);
        let area = Rect::new(x, y, width, height);
        let visible = area.grow(-GAP);
        let mut colour = theme.text;
        match (PRESS.get(), HOVER.get()) {
            (Some(pressed), _) if pressed == i => {
                canvas.fill(visible, RADIUS, theme.subtle_pressed);
                colour = theme.text_secondary;
            }
            (None, Some(hovered)) if hovered == i => {
                canvas.fill(visible, RADIUS, theme.subtle_hovered);
            }
            _ => {}
        }
        if GROUPS.contains(&tool) {
            canvas.fill(Rect::new(x + 12.0, y - 0.5, width - 24.0, 1.0), 0.0, theme.divider);
        }
        canvas.icon(icon, area, Font::Icon, colour);
    }
}
