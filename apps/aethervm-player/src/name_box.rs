//! The box in which the user types a new name for an Android or a virtual machine.

use crate::androids::LONGEST_NAME;
use crate::fluent::{Rect, Theme};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::EM_SETSEL;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, w};

const EM_SETLIMITTEXT: u32 = 0xC5;

thread_local! {
    static BRUSH: HBRUSH = unsafe { CreateSolidBrush(colours().0) };
}

/// Background and text
fn colours() -> (COLORREF, COLORREF) {
    let dark = Theme::current().dark;
    let [back, text] = if dark { [0x1E1E1E, 0xFFFFFF] } else { [0xFFFFFF, 0x1A1A1A] };
    (COLORREF(back), COLORREF(text))
}

/// Puts a box over the name at `area`. It still needs the focus, which `focus` gives it.
pub fn show(window: HWND, area: Rect, name: &str) -> Option<HWND> {
    unsafe {
        let dpi = GetDpiForWindow(window);
        let place = |length: f32| (length * dpi as f32 / 96.0).round() as i32;
        let name_box = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            &HSTRING::from(name),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            place(area.x - 6.0),
            place(area.y - 4.0),
            place(area.width.min(280.0)),
            place(27.0),
            window,
            None,
            GetModuleHandleW(None).unwrap_or_default(),
            None,
        );
        let name_box = name_box.ok()?;
        let font = CreateFontW(
            -place(14.0),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            0,
            0,
            CLEARTYPE_QUALITY.0 as u32,
            0,
            w!("Segoe UI"),
        );
        SendMessageW(name_box, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        SendMessageW(name_box, EM_SETLIMITTEXT, WPARAM(LONGEST_NAME), LPARAM(0));
        SendMessageW(name_box, EM_SETSEL, WPARAM(0), LPARAM(-1));
        Some(name_box)
    }
}

pub fn focus(name_box: HWND) {
    let _ = unsafe { SetFocus(name_box) };
}

/// What is in the box.
pub fn text(name_box: HWND) -> String {
    let mut text = [0; 2 * LONGEST_NAME + 1];
    let length = unsafe { GetWindowTextW(name_box, &mut text) };
    String::from_utf16_lossy(&text[..length as usize])
}

/// Removes the box, and returns what is in it.
pub fn take(name_box: HWND) -> String {
    let text = text(name_box);
    unsafe {
        let font = SendMessageW(name_box, WM_GETFONT, WPARAM(0), LPARAM(0));
        let _ = DestroyWindow(name_box);
        let _ = DeleteObject(HFONT(font.0 as *mut _));
    }
    text
}

/// Answers the box's WM_CTLCOLOREDIT.
pub fn colour(w: WPARAM) -> LRESULT {
    let (back, text) = colours();
    unsafe {
        SetBkColor(HDC(w.0 as *mut _), back);
        SetTextColor(HDC(w.0 as *mut _), text);
    }
    LRESULT(BRUSH.with(|brush| brush.0 as isize))
}
