//! What a window shows instead of the machine's picture: that it starts, or that there is none.

use crate::fluent::{self, Align, Canvas, Font, Rect, Theme};
use std::cell::{Cell, RefCell};
use std::f32::consts::TAU;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM cover");
const TIMER: usize = 1;
const FRAME_TIME: u32 = 33;
// In units of 1/96 inch
const LOGO: f32 = 88.0;
const BAR_WIDTH: f32 = 240.0;
const BAR_HEIGHT: f32 = 4.0;
/// Up to here the bar goes on evenly. After that it takes longer than expected.
const EVEN_PART: f32 = 0.9;
/// In pixels
const LOGO_SIZE: i32 = 256;

#[derive(Clone, PartialEq)]
pub enum Cover {
    /// With how long it takes, if that is known
    Starting { name: String, line: String, expected: Option<Duration> },
    Unplugged { name: String },
}

thread_local! {
    // Used by the window's thread only.
    static WINDOW: Cell<HWND> = Cell::new(HWND::default());
    static SHOWN: RefCell<Option<(Cover, Instant)>> = const { RefCell::new(None) };
    static CANVAS: RefCell<Option<Canvas>> = const { RefCell::new(None) };
    static PIXELS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Creates the cover in a window. It can be seen once it is told what to show.
pub fn create(parent: HWND) -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(cover_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let extended = WINDOW_EX_STYLE(0);
        let window =
            CreateWindowExW(extended, CLASS, None, WS_CHILD, 0, 0, 0, 0, parent, None, instance, None)?;
        WINDOW.set(window);
    }
    PIXELS.set(logo().unwrap_or_default());
    Ok(())
}

/// Shows this, or uncovers the window.
pub fn show(cover: Option<Cover>) {
    let window = WINDOW.get();
    let has_changed = SHOWN.with_borrow_mut(|shown| {
        let has_changed = shown.as_ref().map(|shown| &shown.0) != cover.as_ref();
        if has_changed {
            *shown = cover.clone().map(|cover| (cover, Instant::now()));
        }
        has_changed
    });
    if !has_changed {
        return;
    }
    unsafe {
        let _ = KillTimer(window, TIMER);
        if matches!(cover, Some(Cover::Starting { .. })) {
            SetTimer(window, TIMER, FRAME_TIME, None);
        }
        let _ = InvalidateRect(window, None, false);
        let _ = ShowWindow(window, if cover.is_some() { SW_SHOWNA } else { SW_HIDE });
    }
}

pub fn is_shown() -> bool {
    SHOWN.with_borrow(Option::is_some)
}

/// How long it has been shown, if the machine is starting
pub fn time_starting() -> Option<Duration> {
    SHOWN.with_borrow(|shown| match shown {
        Some((Cover::Starting { .. }, since)) => Some(since.elapsed()),
        _ => None,
    })
}

/// Moves it to this part of the window, in pixels.
pub fn place(x: i32, y: i32, width: i32, height: i32) {
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    let _ = unsafe { SetWindowPos(WINDOW.get(), None, x, y, width.max(0), height.max(0), flags) };
}

/// The program's icon as pixels: blue, green, red and opacity
fn logo() -> Option<Vec<u8>> {
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let (name, flags) = (PCWSTR(1 as *const _), LR_DEFAULTCOLOR); // See build.rs
        let icon = LoadImageW(instance, name, IMAGE_ICON, LOGO_SIZE, LOGO_SIZE, flags).ok()?;
        let icon = HICON(icon.0);
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: LOGO_SIZE,
            biHeight: -LOGO_SIZE, // Top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, bitmap);
        let drawn = DrawIconEx(dc, 0, 0, icon, LOGO_SIZE, LOGO_SIZE, 0, None, DI_NORMAL);
        let _ = GdiFlush();
        let size = (LOGO_SIZE * LOGO_SIZE * 4) as usize;
        let pixels = std::slice::from_raw_parts(bits as *const u8, size).to_vec();
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(bitmap);
        let _ = DestroyIcon(icon);
        drawn.ok().map(|()| pixels)
    }
}

/// How far the bar is, from 0 to 1. It never gets to the end by itself.
fn progress(time: Duration, expected: Duration) -> f32 {
    let part = time.as_secs_f32() / expected.as_secs_f32().max(1.0);
    if part < 1.0 {
        part * EVEN_PART
    } else {
        1.0 - (1.0 - EVEN_PART) / part
    }
}

fn draw(canvas: &Canvas, theme: &Theme, size: (f32, f32), cover: &Cover, time: Duration) {
    let (width, height) = size;
    let middle = width / 2.0;
    let top = (height / 2.0 - 120.0).max(8.0);
    let line = |y: f32, height: f32| Rect::new(16.0, top + y, (width - 32.0).max(0.0), height);
    let logo = Rect::new(middle - LOGO / 2.0, top, LOGO, LOGO);
    match cover {
        Cover::Starting { name, line: text, expected } => {
            // It breathes, so that it is seen to be alive.
            let breath = (time.as_secs_f32() / 2.4 * TAU).sin();
            PIXELS.with_borrow(|pixels| {
                canvas.picture(pixels, LOGO_SIZE as u32, logo.grow(breath * 2.0));
            });
            canvas.text(name, line(108.0, 40.0), Font::Title, Align::Centre, theme.text);
            canvas.text(text, line(150.0, 24.0), Font::Body, Align::Centre, theme.text_secondary);
            let bar = Rect::new(middle - BAR_WIDTH / 2.0, top + 196.0, BAR_WIDTH, BAR_HEIGHT);
            let radius = BAR_HEIGHT / 2.0;
            canvas.fill(bar, radius, theme.divider);
            let part = match expected {
                Some(expected) => {
                    Rect { width: (BAR_WIDTH * progress(time, *expected)).max(BAR_HEIGHT), ..bar }
                }
                None => {
                    // A piece that runs through again and again
                    let length = BAR_WIDTH * 0.35;
                    let at = (time.as_secs_f32() / 1.8).fract() * (BAR_WIDTH + length) - length;
                    let (left, right) = (at.max(0.0), (at + length).min(BAR_WIDTH));
                    Rect { x: bar.x + left, width: (right - left).max(0.0), ..bar }
                }
            };
            canvas.fill(part, radius, theme.accent);
        }
        Cover::Unplugged { name } => {
            let icon = Rect::new(middle - 24.0, top + 48.0, 48.0, 48.0);
            canvas.icon('\u{E7F4}', icon, Font::LargeIcon, theme.text_secondary);
            let title = "The screen is unplugged";
            canvas.text(title, line(108.0, 40.0), Font::Title, Align::Centre, theme.text);
            let text = format!("{name} keeps running. The View menu plugs it in again.");
            canvas.text(&text, line(150.0, 24.0), Font::Body, Align::Centre, theme.text_secondary);
        }
    }
}

extern "system" fn cover_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_PAINT => {
            let theme = Theme::current();
            CANVAS.with_borrow_mut(|canvas| {
                fluent::paint(window, canvas, Some(theme.background), |canvas| {
                    SHOWN.with_borrow(|shown| {
                        if let Some((cover, since)) = shown {
                            draw(canvas, &theme, fluent::size_of_window(window), cover, since.elapsed());
                        }
                    });
                });
            });
        }
        WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
        WM_TIMER => {
            let _ = unsafe { InvalidateRect(window, None, false) };
        }
        // The window below gets the mouse.
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_goes_on_but_never_ends() {
        let expected = Duration::from_secs(50);
        let at = |seconds| progress(Duration::from_secs(seconds), expected);
        assert_eq!(at(0), 0.0);
        assert!((1..500).all(|second| at(second) > at(second - 1) && at(second) < 1.0));
        assert!((at(50) - EVEN_PART).abs() < 0.01);
    }
}
