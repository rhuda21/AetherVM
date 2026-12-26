//! A Win32 window that shows the guest's screen and passes on mouse and keyboard input.
//!
//! The left button touches the screen, the right button goes back and the middle one goes home.

use aethervm_core::devices::virtio_gpu::{Display, GpuScreen};
use aethervm_core::devices::virtio_input::{Keyboard, Touchscreen};
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Result, w};

// Linux key codes that Android treats as its navigation buttons.
const KEY_BACK: u16 = 158;
const KEY_HOMEPAGE: u16 = 172;
const KEY_VOLUMEDOWN: u16 = 114;
const KEY_VOLUMEUP: u16 = 115;

/// Sent when the GPU screen becomes available.
const WM_GPU_SCREEN: u32 = WM_APP;

struct Frame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// State the window shares with the VM.
struct Shared {
    frame: Mutex<Frame>,
    input: OnceLock<Input>,
    /// Covers the frame's area of the window if the GPU shows frames itself.
    gpu_screen: OnceLock<GpuScreen>,
}

struct Input {
    touchscreen: Touchscreen,
    keyboard: Keyboard,
}

thread_local! {
    // Used by the window's thread only.
    static TOUCHING: Cell<bool> = const { Cell::new(false) };
    static KEYS_DOWN: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
}

/// Handle to a window running on its own thread. Closing the window ends the program.
pub struct Window {
    size: (u32, u32),
    shared: Arc<Shared>,
    hwnd: isize,
}

impl Window {
    pub fn open(width: u32, height: u32) -> Result<Self> {
        let blank = vec![0; width as usize * height as usize * 4];
        let frame = Mutex::new(Frame { width, height, pixels: blank });
        let shared = Arc::new(Shared {
            frame,
            input: OnceLock::new(),
            gpu_screen: OnceLock::new(),
        });
        let (sender, receiver) = mpsc::channel();
        let for_window = Arc::clone(&shared);
        thread::spawn(move || match create(width, height, for_window) {
            Ok(hwnd) => {
                let _ = sender.send(Ok(hwnd.0 as isize));
                run_message_loop();
                std::process::exit(0);
            }
            Err(e) => {
                let _ = sender.send(Err(e));
            }
        });
        let hwnd = receiver.recv().expect("window thread ended early")?;
        Ok(Self { size: (width, height), shared, hwnd })
    }

    /// Sends the window's input to the guest from now on.
    pub fn connect_input(&self, touchscreen: Touchscreen, keyboard: Keyboard) {
        let _ = self.shared.input.set(Input { touchscreen, keyboard });
    }
}

impl Display for Window {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn present(&mut self, width: u32, height: u32, pixels: &[u8]) {
        let mut frame = self.shared.frame.lock().unwrap();
        frame.width = width;
        frame.height = height;
        frame.pixels.clear();
        frame.pixels.extend_from_slice(pixels);
        drop(frame);
        unsafe {
            let _ = InvalidateRect(HWND(self.hwnd as *mut _), None, false);
        }
    }

    fn use_gpu_screen(&mut self, screen: GpuScreen) -> bool {
        let hwnd = HWND(self.hwnd as *mut _);
        let _ = self.shared.gpu_screen.set(screen);
        unsafe {
            // Handled by the window's thread, which must create the screen, before this returns.
            SendMessageW(hwnd, WM_GPU_SCREEN, WPARAM(0), LPARAM(0));
            GetWindow(hwnd, GW_CHILD).is_ok()
        }
    }
}

fn create(width: u32, height: u32, shared: Arc<Shared>) -> Result<HWND> {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("AetherVM"),
            ..Default::default()
        };
        RegisterClassW(&class);

        // Shrink the window to 85% of the desktop height if the screen does not fit.
        let mut desktop = RECT::default();
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut desktop as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
        let max_height = (desktop.bottom - desktop.top) * 85 / 100;
        let client_height = (height as i32).min(max_height);
        let client_width = client_height * width as i32 / height as i32;
        let mut outer = RECT { left: 0, top: 0, right: client_width, bottom: client_height };
        AdjustWindowRect(&mut outer, WS_OVERLAPPEDWINDOW, false)?;

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AetherVM"),
            w!("AetherVM"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, // Do not draw over the GPU screen
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            outer.right - outer.left,
            outer.bottom - outer.top,
            None,
            None,
            instance,
            None,
        )?;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::into_raw(shared) as isize);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(hwnd)
    }
}

fn run_message_loop() {
    unsafe {
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        // Set right after creation and never freed: the window lives as long as the process.
        let shared = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared).as_ref();
        if let Some(shared) = shared
            && let Some(input) = shared.input.get()
            && handle_input(hwnd, shared, input, message, lparam)
        {
            return LRESULT(0);
        }
        match message {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                if let Some(shared) = shared {
                    draw(hwnd, dc, &shared.frame.lock().unwrap());
                }
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            WM_SIZE | WM_GPU_SCREEN => {
                if let Some(shared) = shared
                    && let Some(screen) = shared.gpu_screen.get()
                    && let Some((_, area)) = placement(hwnd, &shared.frame.lock().unwrap())
                {
                    let [x, y, width, height] =
                        [area.x, area.y, area.width, area.height].map(|v| v as i32);
                    screen.place(hwnd.0, x, y, width, height);
                }
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1), // WM_PAINT covers everything
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

/// Passes mouse and keyboard messages to the guest. Returns whether the message was handled.
fn handle_input(
    hwnd: HWND,
    shared: &Shared,
    input: &Input,
    message: u32,
    lparam: LPARAM,
) -> bool {
    let key = |code: u16, down: bool| input.keyboard.key(code, down);
    match message {
        WM_LBUTTONDOWN => {
            if let Some((x, y, true)) = guest_position(hwnd, shared, lparam) {
                TOUCHING.set(true);
                input.touchscreen.press(x, y);
                unsafe { SetCapture(hwnd) }; // Keep following the drag outside the window
            }
        }
        WM_MOUSEMOVE if TOUCHING.get() => {
            if let Some((x, y, _)) = guest_position(hwnd, shared, lparam) {
                input.touchscreen.drag(x, y);
            }
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            // Releasing the capture sends WM_CAPTURECHANGED, so clear the flag first.
            if TOUCHING.replace(false) {
                input.touchscreen.release();
                unsafe {
                    if GetCapture() == hwnd {
                        let _ = ReleaseCapture();
                    }
                }
            }
        }
        WM_RBUTTONDOWN => key(KEY_BACK, true),
        WM_RBUTTONUP => key(KEY_BACK, false),
        WM_MBUTTONDOWN => key(KEY_HOMEPAGE, true),
        WM_MBUTTONUP => key(KEY_HOMEPAGE, false),
        WM_KEYDOWN | WM_KEYUP => {
            let Some(code) = linux_key(lparam) else {
                return false;
            };
            let down = message == WM_KEYDOWN;
            KEYS_DOWN.with_borrow_mut(|keys| {
                // Android repeats held keys itself, so only changes are sent.
                if down != keys.contains(&code) {
                    if down {
                        keys.push(code);
                    } else {
                        keys.retain(|&k| k != code);
                    }
                    key(code, down);
                }
            });
        }
        WM_KILLFOCUS => {
            // The matching WM_KEYUP messages will go to another window.
            KEYS_DOWN.take().into_iter().for_each(|code| key(code, false));
            return false;
        }
        _ => return false,
    }
    true
}

/// Translates a WM_KEYDOWN or WM_KEYUP parameter to a Linux key code.
fn linux_key(lparam: LPARAM) -> Option<u16> {
    let scancode = (lparam.0 >> 16) as u16 & 0xFF;
    let extended = lparam.0 & (1 << 24) != 0;
    if !extended {
        return match scancode {
            0x01 => Some(KEY_BACK),              // Escape
            0x57 => Some(KEY_VOLUMEDOWN),        // F11
            0x58 => Some(KEY_VOLUMEUP),          // F12
            0x02..=0x56 => Some(scancode), // Linux numbers these like the original PC keyboard
            _ => None,
        };
    }
    Some(match scancode {
        0x1C => 96,  // Keypad Enter
        0x1D => 97,  // Right Ctrl
        0x35 => 98,  // Keypad /
        0x47 => 102, // Home
        0x48 => 103, // Up
        0x49 => 104, // Page Up
        0x4B => 105, // Left
        0x4D => 106, // Right
        0x4F => 107, // End
        0x50 => 108, // Down
        0x51 => 109, // Page Down
        0x52 => 110, // Insert
        0x53 => 111, // Delete
        _ => return None,
    })
}

/// Converts a mouse message's position to guest pixels, limited to the screen. The last value
/// tells whether the position really was on the screen.
fn guest_position(hwnd: HWND, shared: &Shared, lparam: LPARAM) -> Option<(u32, u32, bool)> {
    let (mouse_x, mouse_y) = (lparam.0 as i16 as i64, (lparam.0 >> 16) as i16 as i64);
    let frame = shared.frame.lock().unwrap();
    let (_, area) = placement(hwnd, &frame)?;
    let (x, y) = (mouse_x - area.x, mouse_y - area.y);
    let inside = (0..area.width).contains(&x) && (0..area.height).contains(&y);
    let scale = |at: i64, size: i64, guest: u32| {
        (at.clamp(0, size - 1) * guest as i64 / size) as u32
    };
    Some((scale(x, area.width, frame.width), scale(y, area.height, frame.height), inside))
}

struct Area {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

/// The window's client area, and the largest centred part of it with the frame's proportions.
fn placement(hwnd: HWND, frame: &Frame) -> Option<(RECT, Area)> {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client).ok()? };
    let (frame_width, frame_height) = (frame.width as i64, frame.height as i64);
    let (max_width, max_height) = (client.right as i64, client.bottom as i64);
    let (width, height) = if max_width * frame_height <= max_height * frame_width {
        (max_width, max_width * frame_height / frame_width)
    } else {
        (max_height * frame_width / frame_height, max_height)
    };
    let area = Area { x: (max_width - width) / 2, y: (max_height - height) / 2, width, height };
    (width > 0 && height > 0).then_some((client, area))
}

/// Draws the frame with black bars around it.
unsafe fn draw(hwnd: HWND, dc: HDC, frame: &Frame) {
    let Some((client, Area { x, y, width, height })) = placement(hwnd, frame) else {
        return;
    };
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: frame.width as i32,
            biHeight: -(frame.height as i32), // Top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let black = HBRUSH(GetStockObject(BLACK_BRUSH).0);
        for bar in [
            RECT { right: x as i32, ..client },
            RECT { left: (x + width) as i32, ..client },
            RECT { bottom: y as i32, ..client },
            RECT { top: (y + height) as i32, ..client },
        ] {
            FillRect(dc, &bar, black);
        }
        SetStretchBltMode(dc, HALFTONE);
        StretchDIBits(
            dc,
            x as i32,
            y as i32,
            width as i32,
            height as i32,
            0,
            0,
            frame.width as i32,
            frame.height as i32,
            Some(frame.pixels.as_ptr() as *const _),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}
