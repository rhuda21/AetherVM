//! Takes the shortcuts that Windows would act on, such as Alt+Tab, and gives them to the window of a
//! machine as ordinary keys. Windows does not let go of Ctrl+Alt+Delete, and perhaps not of
//! Windows+L.

use std::cell::{Cell, RefCell};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

thread_local! {
    // Windows calls the hook on the thread that has set it, which is that of the window.
    static HOOK: Cell<Option<HHOOK>> = const { Cell::new(None) };
    static WINDOW: Cell<HWND> = Cell::new(HWND::default());
    static KEYS: RefCell<Keys> = const { RefCell::new(Keys { taken: Vec::new() }) };
}

/// Gives the shortcuts to this window from now on. To be called when it gets the focus.
pub fn start(window: HWND) {
    WINDOW.set(window);
    if HOOK.get().is_some() {
        return;
    }
    let hook = unsafe {
        let module = GetModuleHandleW(None).unwrap_or_default();
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), module, 0)
    };
    match hook {
        Ok(hook) => HOOK.set(Some(hook)),
        Err(e) => eprintln!("[AetherVM] Windows keeps its shortcuts: {e}"),
    }
}

/// Leaves the shortcuts to Windows again.
pub fn stop() {
    if let Some(hook) = HOOK.take() {
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
    KEYS.with_borrow_mut(|keys| keys.taken.clear());
}

struct Keys {
    /// Keys that are held and that Windows does not know of
    taken: Vec<VIRTUAL_KEY>,
}

impl Keys {
    /// Whether to keep a change of a key from Windows.
    fn takes(&mut self, key: VIRTUAL_KEY, down: bool, alt: bool, ctrl: bool) -> bool {
        // Windows gets the end of whatever it got the beginning of, and of nothing else.
        let is_taken = self.taken.contains(&key);
        if !down {
            self.taken.retain(|&taken| taken != key);
            return is_taken;
        }
        let has_windows_key = self.taken.iter().any(|&key| key == VK_LWIN || key == VK_RWIN);
        let is_shortcut = match key {
            VK_LWIN | VK_RWIN | VK_SNAPSHOT => true,
            VK_ESCAPE => alt || ctrl || has_windows_key,
            VK_TAB | VK_F4 => alt || has_windows_key,
            // Otherwise they could overtake the Windows key.
            _ => has_windows_key,
        };
        if is_shortcut && !is_taken {
            self.taken.push(key);
        }
        is_shortcut || is_taken
    }
}

extern "system" fn on_key(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // Windows passes a pointer to this with every key.
        let event = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let alt = event.flags.contains(LLKHF_ALTDOWN);
        let ctrl = unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } < 0;
        let key = VIRTUAL_KEY(event.vkCode as u16);
        if KEYS.with_borrow_mut(|keys| keys.takes(key, down, alt, ctrl)) {
            let message = if down { WM_KEYDOWN } else { WM_KEYUP };
            let details = details(event.scanCode, event.flags.contains(LLKHF_EXTENDED), down);
            let key = WPARAM(event.vkCode as usize);
            let _ = unsafe { PostMessageW(WINDOW.get(), message, key, details) };
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// What comes with the message for a key.
fn details(scan_code: u32, extended: bool, down: bool) -> LPARAM {
    let up = if down { 0 } else { 0xC000_0000u32 };
    LPARAM((1 | (scan_code & 0xFF) << 16 | (extended as u32) << 24 | up) as isize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shortcuts_are_taken() {
        let mut keys = Keys { taken: Vec::new() };
        // Alt+Tab, and Tab alone
        assert!(!keys.takes(VK_LMENU, true, true, false));
        assert!(keys.takes(VK_TAB, true, true, false) && keys.takes(VK_TAB, true, true, false));
        assert!(!keys.takes(VK_LMENU, false, false, false));
        assert!(keys.takes(VK_TAB, false, false, false)); // Released last
        assert!(!keys.takes(VK_TAB, true, false, false) && !keys.takes(VK_TAB, false, false, false));
        // Ctrl+Shift+Esc, and Esc alone
        assert!(keys.takes(VK_ESCAPE, true, false, true) && keys.takes(VK_ESCAPE, false, false, true));
        assert!(!keys.takes(VK_ESCAPE, true, false, false));
        // Windows+E, and E alone
        assert!(keys.takes(VK_LWIN, true, false, false) && keys.takes(VK_E, true, false, false));
        assert!(keys.takes(VK_LWIN, false, false, false) && keys.takes(VK_E, false, false, false));
        assert!(!keys.takes(VK_E, true, false, false));
        // Windows knows of this one from before.
        assert!(!keys.takes(VK_RWIN, false, false, false));
        // Full screen stays with the window.
        assert!(!keys.takes(VK_RETURN, true, true, true));
        assert!(keys.taken.is_empty());
    }

    #[test]
    fn messages_look_like_those_of_windows() {
        assert_eq!(details(0x5B, true, true).0, 0x015B_0001);
        assert_eq!(details(0x0F, false, false).0, 0xC00F_0001);
    }
}
