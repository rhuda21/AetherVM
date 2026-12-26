//! The window with a virtual machine's screen. Its keyboard and mouse belong to the machine while
//! the window is in front.

use crate::androids;
use crate::fluent;
use crate::key_map::pc_key;
use crate::manager::FOLDER_PROPERTY;
use crate::window::{fit, set_title};
use aethervm_core::devices::virtio_gpu::Display;
use aethervm_core::devices::virtio_input::{Keyboard, Mouse, MouseButton};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM machine");
/// Asks the machine to switch itself off, like its power button. The second time switches it off at
/// once, as WM_CLOSE does.
pub const WM_SHUT_DOWN: u32 = WM_APP;
/// Switches the machine off at once.
pub const WM_SWITCH_OFF: u32 = WM_APP + 1;
const KEY_POWER: u16 = 116;

struct Shared {
    size: (u32, u32),
    /// Empty until the machine shows something
    pixels: Mutex<Vec<u8>>,
    input: OnceLock<(Keyboard, Mouse)>,
    folder: PathBuf,
}

/// Handle to the window, which runs on its own thread. Closing it ends the program.
pub struct Screen {
    shared: Arc<Shared>,
    window: isize,
}

/// Connects the window's input to the machine later on.
pub struct Input(Arc<Shared>);

impl Input {
    pub fn connect(&self, keyboard: Keyboard, mouse: Mouse) {
        let _ = self.0.input.set((keyboard, mouse));
    }
}

thread_local! {
    // Used by the window's thread only.
    static SHARED: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    static CLOSING: Cell<bool> = const { Cell::new(false) };
    static KEYS_DOWN: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
    static BUTTONS_DOWN: RefCell<Vec<MouseButton>> = const { RefCell::new(Vec::new()) };
    /// What the wheel has turned beyond whole steps
    static WHEEL: Cell<i32> = const { Cell::new(0) };
}

impl Screen {
    pub fn open(size: (u32, u32), folder: PathBuf) -> Result<Self> {
        let shared =
            Arc::new(Shared { size, pixels: Mutex::default(), input: OnceLock::new(), folder });
        let (sender, receiver) = mpsc::channel();
        let for_window = Arc::clone(&shared);
        thread::spawn(move || match create(for_window) {
            Ok(window) => {
                let _ = sender.send(Ok(window.0 as isize));
                let mut message = MSG::default();
                unsafe {
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        DispatchMessageW(&message);
                    }
                }
                std::process::exit(0);
            }
            Err(e) => drop(sender.send(Err(e))),
        });
        let window = receiver.recv().expect("window thread ended early")?;
        Ok(Self { shared, window })
    }

    pub fn input(&self) -> Input {
        Input(Arc::clone(&self.shared))
    }
}

impl Display for Screen {
    fn size(&self) -> (u32, u32) {
        self.shared.size
    }

    fn present(&mut self, width: u32, height: u32, pixels: &[u8]) {
        let (screen_width, screen_height) = self.shared.size;
        let mut screen = self.shared.pixels.lock().unwrap();
        screen.clear();
        if (width, height) == self.shared.size {
            screen.extend_from_slice(pixels);
        } else {
            // The machine chose a smaller picture; the rest stays black.
            screen.resize(screen_width as usize * screen_height as usize * 4, 0);
            let row = width.min(screen_width) as usize * 4;
            let rows = screen.chunks_mut(screen_width as usize * 4);
            for (to, from) in rows.zip(pixels.chunks(width.max(1) as usize * 4)) {
                to[..row].copy_from_slice(&from[..row]);
            }
        }
        drop(screen);
        let _ = unsafe { InvalidateRect(HWND(self.window as *mut _), None, false) };
    }
}

fn create(shared: Arc<Shared>) -> Result<HWND> {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(screen_proc),
            hInstance: instance.into(),
            hIcon: LoadIconW(instance, PCWSTR(1 as *const _))?, // See build.rs
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let mut desktop = RECT::default();
        let area = Some(&mut desktop as *mut _ as *mut _);
        SystemParametersInfoW(SPI_GETWORKAREA, 0, area, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))?;
        let most = |length: i32| (length * 9 / 10) as i64;
        let screen = (shared.size.0 as i64, shared.size.1 as i64);
        let space = (most(desktop.right - desktop.left), most(desktop.bottom - desktop.top));
        // Never larger than the screen itself, which looks best
        let (width, height) = fit(screen, (screen.0.min(space.0), screen.1.min(space.1)));
        let mut outer = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
        let dpi = GetDpiForSystem();
        AdjustWindowRectExForDpi(&mut outer, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE(0), dpi)?;
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            None,
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            outer.right - outer.left,
            outer.bottom - outer.top,
            None,
            None,
            instance,
            None,
        )?;
        set_title(window, &shared.folder, "");
        SetPropW(window, FOLDER_PROPERTY, androids::mark(&shared.folder))?;
        SHARED.set(Some(shared));
        fluent::colour_title_bar(window);
        let _ = ShowWindow(window, SW_SHOW);
        Ok(window)
    }
}

/// Where the picture is in the window: position and size.
fn placement(window: HWND, size: (u32, u32)) -> Option<(i32, i32, i32, i32)> {
    let mut client = RECT::default();
    unsafe { GetClientRect(window, &mut client).ok()? };
    let space = (client.right as i64, client.bottom as i64);
    let (width, height) = fit((size.0 as i64, size.1 as i64), space);
    let (x, y) = ((space.0 - width) / 2, (space.1 - height) / 2);
    (width > 0 && height > 0).then_some((x as i32, y as i32, width as i32, height as i32))
}

/// Shuts the machine down like its power button, or switches it off the second time.
fn close(window: HWND, shared: &Shared) {
    let has_started = !shared.pixels.lock().unwrap().is_empty();
    match shared.input.get() {
        Some((keyboard, _)) if has_started && !CLOSING.replace(true) => {
            set_title(window, &shared.folder, "Shutting down... Close again to switch it off");
            keyboard.key(KEY_POWER, true);
            keyboard.key(KEY_POWER, false);
        }
        _ => {
            let _ = unsafe { DestroyWindow(window) };
        }
    }
}

extern "system" fn screen_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let shared = SHARED.with_borrow(Clone::clone);
    let Some(shared) = shared else {
        return unsafe { DefWindowProcW(window, message, w, l) };
    };
    unsafe {
        match message {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(window, &mut paint);
                draw(window, dc, &shared);
                let _ = EndPaint(window, &paint);
            }
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_SETTINGCHANGE => fluent::colour_title_bar(window),
            WM_CLOSE | WM_SHUT_DOWN => close(window, &shared),
            WM_SWITCH_OFF => drop(DestroyWindow(window)),
            WM_DESTROY => PostQuitMessage(0),
            _ => {
                let handled = shared
                    .input
                    .get()
                    .is_some_and(|(keys, mouse)| {
                        use_keyboard(keys, message, w, l) || use_mouse(window, mouse, &shared, message, w, l)
                    });
                if !handled {
                    return DefWindowProcW(window, message, w, l);
                }
            }
        }
    }
    LRESULT(0)
}

/// Passes keyboard messages on. Returns whether the message was one.
fn use_keyboard(keyboard: &Keyboard, message: u32, w: WPARAM, l: LPARAM) -> bool {
    const VK_F4: usize = 0x73;
    match message {
        // Alt+F4 closes the window as usual.
        WM_SYSKEYDOWN if w.0 == VK_F4 => false,
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let Some(code) = pc_key(l) else { return false };
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            KEYS_DOWN.with_borrow_mut(|keys| {
                // The machine repeats held keys itself, so only changes are sent.
                if down != keys.contains(&code) {
                    if down { keys.push(code) } else { keys.retain(|&key| key != code) }
                    keyboard.key(code, down);
                }
            });
            true
        }
        WM_KILLFOCUS => {
            // Letting go of them will be told to another window.
            KEYS_DOWN.take().into_iter().for_each(|code| keyboard.key(code, false));
            false
        }
        _ => false,
    }
}

/// Passes mouse messages on. Returns whether the message was one.
fn use_mouse(
    window: HWND,
    mouse: &Mouse,
    shared: &Shared,
    message: u32,
    w: WPARAM,
    l: LPARAM,
) -> bool {
    let (button, down) = match message {
        WM_MOUSEMOVE => {
            if let Some((x, y, width, height)) = placement(window, shared.size) {
                let scale = |at: i32, size: i32| {
                    let range = Mouse::RANGE as i64;
                    ((at as i64 * range + range / 2) / size as i64).clamp(0, range - 1) as u32
                };
                let (at_x, at_y) = (l.0 as i16 as i32 - x, (l.0 >> 16) as i16 as i32 - y);
                mouse.move_to(scale(at_x, width), scale(at_y, height));
            }
            return true;
        }
        WM_MOUSEWHEEL => {
            let turned = WHEEL.get() + (w.0 >> 16) as i16 as i32;
            WHEEL.set(turned % WHEEL_DELTA as i32);
            let steps = turned / WHEEL_DELTA as i32;
            if steps != 0 {
                mouse.wheel(steps);
            }
            return true;
        }
        WM_CAPTURECHANGED => {
            BUTTONS_DOWN.take().into_iter().for_each(|button| mouse.button(button, false));
            return true;
        }
        WM_LBUTTONDOWN => (MouseButton::Left, true),
        WM_LBUTTONUP => (MouseButton::Left, false),
        WM_RBUTTONDOWN => (MouseButton::Right, true),
        WM_RBUTTONUP => (MouseButton::Right, false),
        WM_MBUTTONDOWN => (MouseButton::Middle, true),
        WM_MBUTTONUP => (MouseButton::Middle, false),
        _ => return false,
    };
    let any_left = BUTTONS_DOWN.with_borrow_mut(|buttons| {
        if down != buttons.contains(&button) {
            if down { buttons.push(button) } else { buttons.retain(|&held| held != button) }
            mouse.button(button, down);
        }
        !buttons.is_empty()
    });
    // Keeps following the mouse outside the window
    unsafe {
        if down {
            SetCapture(window);
        } else if !any_left {
            let _ = ReleaseCapture();
        }
    }
    true
}

unsafe fn draw(window: HWND, dc: HDC, shared: &Shared) {
    let (guest_width, guest_height) = shared.size;
    let pixels = shared.pixels.lock().unwrap();
    unsafe {
        let mut client = RECT::default();
        let _ = GetClientRect(window, &mut client);
        let black = HBRUSH(GetStockObject(BLACK_BRUSH).0);
        let Some((x, y, width, height)) = placement(window, shared.size) else { return };
        if pixels.is_empty() {
            FillRect(dc, &client, black);
            SetTextColor(dc, COLORREF(0x00C0_C0C0));
            SetBkMode(dc, TRANSPARENT);
            let mut text: Vec<u16> = "Starting...".encode_utf16().collect();
            DrawTextW(dc, &mut text, &mut client, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            return;
        }
        for bar in [
            RECT { right: x, ..client },
            RECT { left: x + width, ..client },
            RECT { bottom: y, ..client },
            RECT { top: y + height, ..client },
        ] {
            FillRect(dc, &bar, black);
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: guest_width as i32,
                biHeight: -(guest_height as i32), // Top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        SetStretchBltMode(dc, HALFTONE);
        StretchDIBits(
            dc,
            x,
            y,
            width,
            height,
            0,
            0,
            guest_width as i32,
            guest_height as i32,
            Some(pixels.as_ptr().cast()),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}
