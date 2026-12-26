//! A Win32 window that shows the guest's screen and passes on mouse and keyboard input.
//!
//! The left button touches the screen, the right button goes back and the middle one goes home.
//! Files can be dropped on the window. It turns along with Android's screen. A toolbar beside the
//! screen has buttons for everything else.

use crate::controls::Action;
use crate::file_dialog;
use crate::fluent;
use crate::gpu_view::{Area, GpuView};
use crate::rotation::Rotation;
use crate::settings_window;
use crate::toolbar::{self, Press, Tool, WM_TOOL};
use aethervm_core::devices::virtio_gpu::{Display, GpuScreen};
use aethervm_core::devices::virtio_input::{Keyboard, Touchscreen};
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem,
    GetDpiForWindow, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, VK_RETURN,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

// Linux key codes that Android treats as its navigation buttons.
const KEY_BACK: u16 = 158;
const KEY_HOMEPAGE: u16 = 172;
const KEY_VOLUMEDOWN: u16 = 114;
const KEY_VOLUMEUP: u16 = 115;
const KEY_APPSELECT: u16 = 0x244;

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0);
const FULL_SCREEN_STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CLIPCHILDREN.0);
/// How close to the right edge the mouse shows the toolbar in full screen, in pixels.
const EDGE: i32 = 2;

/// Sent when the GPU screen becomes available.
const WM_GPU_SCREEN: u32 = WM_APP;
/// Sent when Android has turned its screen, with the rotation's number.
const WM_TURN: u32 = WM_APP + 1;

struct Frame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// State the window shares with the VM.
struct Shared {
    frame: Mutex<Frame>,
    input: OnceLock<Input>,
    /// Takes the files that are dropped on the window.
    files: OnceLock<mpsc::Sender<PathBuf>>,
    /// Takes what the user wants to happen in Android.
    actions: OnceLock<mpsc::Sender<Action>>,
    /// Learns when the user comes to the window and leaves it.
    visits: OnceLock<mpsc::Sender<bool>>,
    settings_file: PathBuf,
    /// Handed over to the window's thread.
    gpu_screen: Mutex<Option<GpuScreen>>,
}

struct Input {
    touchscreen: Touchscreen,
    keyboard: Keyboard,
}

thread_local! {
    // Used by the window's thread only.
    /// Where the window was before it last turned, and where it went.
    static LAST_TURN: Cell<Option<(RECT, RECT)>> = const { Cell::new(None) };
    static TOOLBAR: Cell<HWND> = Cell::new(HWND::default());
    /// How the window was before it filled the screen.
    static FULL_SCREEN: Cell<Option<WINDOWPLACEMENT>> = const { Cell::new(None) };
    /// Whether the toolbar is visible in full screen.
    static BAR_SHOWN: Cell<bool> = const { Cell::new(false) };
    /// Whether Android was told to shut down.
    static CLOSING: Cell<bool> = const { Cell::new(false) };
    static ROTATION: Cell<Rotation> = const { Cell::new(Rotation::None) };
    /// Covers the picture's area of the window if the GPU shows frames itself.
    static GPU_VIEW: RefCell<Option<GpuView>> = const { RefCell::new(None) };
    static TOUCHING: Cell<bool> = const { Cell::new(false) };
    static KEYS_DOWN: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
}

/// Handle to a window running on its own thread. Closing the window shuts Android down if it can be
/// reached, and ends the program.
pub struct Window {
    size: (u32, u32),
    shared: Arc<Shared>,
    hwnd: isize,
}

impl Window {
    pub fn open(width: u32, height: u32, settings_file: PathBuf) -> Result<Self> {
        let blank = vec![0; width as usize * height as usize * 4];
        let frame = Mutex::new(Frame { width, height, pixels: blank });
        let shared = Arc::new(Shared {
            frame,
            input: OnceLock::new(),
            files: OnceLock::new(),
            actions: OnceLock::new(),
            visits: OnceLock::new(),
            settings_file,
            gpu_screen: Mutex::default(),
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

    /// Accepts files that the user drops on the window from now on.
    pub fn connect_files(&self, files: mpsc::Sender<PathBuf>) {
        let _ = self.shared.files.set(files);
        unsafe { DragAcceptFiles(HWND(self.hwnd as *mut _), true) };
    }

    /// Reports what the user asks of Android from now on.
    pub fn connect_actions(&self, actions: mpsc::Sender<Action>) {
        let _ = self.shared.actions.set(actions);
    }

    /// Reports from now on when the user comes to the window (true) and leaves it.
    pub fn connect_visits(&self, visits: mpsc::Sender<bool>) {
        if unsafe { GetForegroundWindow() } == HWND(self.hwnd as *mut _) {
            let _ = visits.send(true);
        }
        let _ = self.shared.visits.set(visits);
    }

    /// The window's handle, as a number that can go to other threads.
    pub fn handle(&self) -> isize {
        self.hwnd
    }

    pub fn turner(&self) -> Turner {
        Turner { hwnd: self.hwnd }
    }

    pub fn notices(&self) -> Notices {
        Notices { hwnd: self.hwnd }
    }
}

/// Turns the window's picture.
pub struct Turner {
    hwnd: isize,
}

impl Turner {
    /// Undoes this rotation from now on.
    pub fn turn(&self, rotation: Rotation) {
        let number = WPARAM(rotation.number() as usize);
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut _), WM_TURN, number, LPARAM(0));
        }
    }
}

/// Tells the user what is going on.
#[derive(Clone)]
pub struct Notices {
    hwnd: isize,
}

impl Notices {
    /// Shows a short text in the window's title, or nothing if it is empty.
    pub fn set_status(&self, status: &str) {
        let title = match status {
            "" => "AetherVM".into(),
            _ => format!("AetherVM - {status}"),
        };
        unsafe {
            let _ = SetWindowTextW(HWND(self.hwnd as *mut _), &HSTRING::from(title));
        }
    }

    /// Shows a message and waits until the user closes it.
    pub fn show_error(&self, message: &str) {
        let hwnd = HWND(self.hwnd as *mut _);
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            MessageBoxW(hwnd, &HSTRING::from(message), w!("AetherVM"), MB_OK | MB_ICONWARNING);
        }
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
        *self.shared.gpu_screen.lock().unwrap() = Some(screen);
        // The window's thread must create the view, and does so before this returns.
        unsafe { SendMessageW(hwnd, WM_GPU_SCREEN, WPARAM(0), LPARAM(0)).0 != 0 }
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
            hIcon: LoadIconW(instance, PCWSTR(1 as *const _))?, // See build.rs
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("AetherVM"),
            ..Default::default()
        };
        RegisterClassW(&class);

        // Shrink the window to 85% of the desktop if the screen does not fit.
        let mut desktop = RECT::default();
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut desktop as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
        let dpi = GetDpiForSystem();
        let bar = toolbar::width(dpi);
        let screen = (width as i64, height as i64);
        let max_width = ((desktop.right - desktop.left) * 85 / 100 - bar) as i64;
        let max_height = ((desktop.bottom - desktop.top) * 85 / 100) as i64;
        let (width, height) = fit(screen, (screen.0.min(max_width), screen.1.min(max_height)));
        let mut outer = RECT { left: 0, top: 0, right: width as i32 + bar, bottom: height as i32 };
        AdjustWindowRectExForDpi(&mut outer, STYLE, false, WINDOW_EX_STYLE(0), dpi)?;

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AetherVM"),
            w!("AetherVM"),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            outer.right - outer.left,
            outer.bottom - outer.top,
            None,
            None,
            instance,
            None,
        )?;
        TOOLBAR.set(toolbar::create(hwnd)?);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::into_raw(shared) as isize);
        place_toolbar(hwnd);
        fluent::colour_title_bar(hwnd);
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
            && message == WM_MOUSEMOVE
        {
            show_toolbar_at_edge(hwnd, shared, lparam);
        }
        if message == WM_ACTIVATE
            && let Some(visits) = shared.and_then(|shared| shared.visits.get())
        {
            let _ = visits.send(wparam.0 as u32 & 0xFFFF != WA_INACTIVE);
        }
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
            WM_GPU_SCREEN => {
                let created = shared.is_some_and(|shared| create_gpu_view(hwnd, shared));
                LRESULT(created as isize)
            }
            WM_SIZE => {
                if let Some(shared) = shared {
                    lay_out(hwnd, shared);
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                // Moved to a monitor with another scale. Windows suggests a fitting size.
                if let Some(area) = (lparam.0 as *const RECT).as_ref()
                    && FULL_SCREEN.get().is_none()
                {
                    let (width, height) = (area.right - area.left, area.bottom - area.top);
                    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                    let _ = SetWindowPos(hwnd, None, area.left, area.top, width, height, flags);
                }
                LRESULT(0)
            }
            WM_SETTINGCHANGE => {
                // Perhaps the theme. The settings window gets its own message.
                fluent::colour_title_bar(hwnd);
                let _ = InvalidateRect(TOOLBAR.get(), None, false);
                LRESULT(0)
            }
            WM_TOOL => {
                if let Some(shared) = shared
                    && let Some((tool, press)) = toolbar::decode(wparam, lparam)
                {
                    use_tool(hwnd, shared, tool, press);
                }
                LRESULT(0)
            }
            WM_SYSKEYDOWN if wparam.0 == VK_RETURN.0 as usize => {
                let repeated = lparam.0 & (1 << 30) != 0;
                if let Some(shared) = shared
                    && !repeated
                {
                    toggle_full_screen(hwnd, shared);
                }
                LRESULT(0)
            }
            // Would beep
            WM_SYSCHAR if wparam.0 == VK_RETURN.0 as usize => LRESULT(0),
            WM_CLOSE => {
                close(hwnd, false);
                LRESULT(0)
            }
            WM_TURN => {
                if let Some(shared) = shared
                    && let Some(rotation) = Rotation::from_number(wparam.0 as u32)
                {
                    turn(hwnd, shared, rotation);
                }
                LRESULT(0)
            }
            WM_DROPFILES => {
                let files = dropped_files(HDROP(wparam.0 as *mut _));
                if let Some(sender) = shared.and_then(|shared| shared.files.get()) {
                    files.into_iter().for_each(|file| drop(sender.send(file)));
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

/// Shuts Android down, and then ends the program or starts it again. Does not wait for Android if
/// this is the second attempt or Android cannot be told.
fn close(hwnd: HWND, restart: bool) {
    let shared = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared).as_ref() };
    let actions = shared.and_then(|shared| shared.actions.get());
    let told = !CLOSING.replace(true)
        && actions.is_some_and(|actions| actions.send(Action::Close { restart }).is_ok());
    unsafe {
        if told {
            let title = if restart {
                w!("AetherVM - Restarting Android...")
            } else {
                w!("AetherVM - Shutting down Android... Close again to stop it at once")
            };
            let _ = SetWindowTextW(hwnd, title);
        } else {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn use_tool(hwnd: HWND, shared: &Shared, tool: Tool, press: Press) {
    let input = shared.input.get();
    let key = |code: u16, down: bool| {
        if let Some(input) = input {
            input.keyboard.key(code, down);
        }
    };
    let ask = |action: Action| {
        if let Some(actions) = shared.actions.get() {
            let _ = actions.send(action);
        }
    };
    match (tool, press) {
        // Android keeps changing the volume while these are held.
        (Tool::VolumeUp, _) => key(KEY_VOLUMEUP, press == Press::Down),
        (Tool::VolumeDown, _) => key(KEY_VOLUMEDOWN, press == Press::Down),
        (_, Press::Down | Press::Cancel) => {}
        (Tool::Back | Tool::Home | Tool::Recent, Press::Up) => {
            let code = match tool {
                Tool::Back => KEY_BACK,
                Tool::Home => KEY_HOMEPAGE,
                _ => KEY_APPSELECT,
            };
            key(code, true);
            key(code, false);
        }
        (Tool::FullScreen, Press::Up) => toggle_full_screen(hwnd, shared),
        (Tool::Turn, Press::Up) => ask(Action::Turn { sideways: !is_sideways(ROTATION.get()) }),
        (Tool::Screenshot, Press::Up) => ask(Action::Screenshot),
        (Tool::Fetch, Press::Up) => ask(Action::Fetch),
        (Tool::Install, Press::Up) => {
            let files = file_dialog::pick_files(hwnd);
            if let Some(sender) = shared.files.get() {
                files.into_iter().for_each(|file| drop(sender.send(file)));
            }
        }
        (Tool::Settings, Press::Up) => {
            let path = shared.settings_file.clone();
            if let Err(e) = settings_window::open(hwnd, path, |hwnd| close(hwnd, true)) {
                eprintln!("[AetherVM] Cannot show the settings: {e}");
            }
        }
    }
}

/// Whether this rotation swaps the screen's width and height.
fn is_sideways(rotation: Rotation) -> bool {
    rotation.turn_size((0, 1)) != (0, 1)
}

/// How much of the window's width the toolbar takes.
fn toolbar_width(hwnd: HWND) -> i32 {
    let hidden = FULL_SCREEN.get().is_some() && !BAR_SHOWN.get();
    if hidden { 0 } else { toolbar::width(unsafe { GetDpiForWindow(hwnd) }) }
}

fn place_toolbar(hwnd: HWND) {
    let mut client = RECT::default();
    let width = toolbar_width(hwnd);
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let x = client.right - width;
        let _ = SetWindowPos(TOOLBAR.get(), None, x, 0, width, client.bottom, flags);
    }
}

/// Gives the toolbar and the picture their places in the window.
fn lay_out(hwnd: HWND, shared: &Shared) {
    place_toolbar(hwnd);
    place_gpu_view(hwnd, shared);
    let _ = unsafe { InvalidateRect(hwnd, None, false) };
}

fn toggle_full_screen(hwnd: HWND, shared: &Shared) {
    BAR_SHOWN.set(false);
    unsafe {
        if let Some(before) = FULL_SCREEN.take() {
            SetWindowLongPtrW(hwnd, GWL_STYLE, (STYLE | WS_VISIBLE).0 as isize);
            let _ = SetWindowPlacement(hwnd, &before);
            let flags = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER;
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, flags);
        } else {
            let mut before = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            let mut info =
                MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if GetWindowPlacement(hwnd, &mut before).is_err()
                || !GetMonitorInfoW(monitor, &mut info).as_bool()
            {
                return;
            }
            FULL_SCREEN.set(Some(before));
            SetWindowLongPtrW(hwnd, GWL_STYLE, (FULL_SCREEN_STYLE | WS_VISIBLE).0 as isize);
            let RECT { left, top, right, bottom } = info.rcMonitor;
            let _ = SetWindowPos(
                hwnd,
                HWND_TOP,
                left,
                top,
                right - left,
                bottom - top,
                SWP_FRAMECHANGED,
            );
        }
    }
    lay_out(hwnd, shared);
}

/// In full screen the toolbar is only there while the mouse is at the right edge.
fn show_toolbar_at_edge(hwnd: HWND, shared: &Shared, lparam: LPARAM) {
    if FULL_SCREEN.get().is_none() || TOUCHING.get() {
        return;
    }
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut client) };
    // Over the toolbar, the mouse's messages go to the toolbar instead.
    let show = lparam.0 as i16 as i32 >= client.right - EDGE;
    if BAR_SHOWN.replace(show) != show {
        lay_out(hwnd, shared);
    }
}

/// Lets the GPU show frames itself. Returns whether that works.
fn create_gpu_view(hwnd: HWND, shared: &Shared) -> bool {
    let screen = shared.gpu_screen.lock().unwrap().take();
    let area = placement(hwnd, &shared.frame.lock().unwrap()).map(|(_, area)| area);
    let (Some(screen), Some(area)) = (screen, area) else { return false };
    match GpuView::new(hwnd, screen, area, ROTATION.get()) {
        Ok(view) => {
            GPU_VIEW.set(Some(view));
            true
        }
        Err(e) => {
            eprintln!("[AetherVM] Cannot show frames straight from the GPU: {e}");
            false
        }
    }
}

fn place_gpu_view(hwnd: HWND, shared: &Shared) {
    let area = placement(hwnd, &shared.frame.lock().unwrap()).map(|(_, area)| area);
    GPU_VIEW.with_borrow(|view| {
        if let (Some(view), Some(area)) = (view, area)
            && let Err(e) = view.place(area, ROTATION.get())
        {
            eprintln!("[AetherVM] Cannot move the GPU's picture: {e}");
        }
    });
}

/// Turns the picture, and the window's shape with it.
unsafe fn turn(hwnd: HWND, shared: &Shared, rotation: Rotation) {
    let old = ROTATION.replace(rotation);
    unsafe {
        if is_sideways(old) != is_sideways(rotation) {
            let picture = {
                let frame = shared.frame.lock().unwrap();
                rotation.turn_size((frame.width as i64, frame.height as i64))
            };
            let _ = turn_window(hwnd, picture);
        }
        // The size may be the same as before.
        place_gpu_view(hwnd, shared);
        let _ = InvalidateRect(hwnd, None, false);
    }
}

/// Gives the window the shape of a picture that has just been turned to this size, and which keeps
/// its scale. The window keeps its centre, but stays on the desktop and shrinks if it would not fit
/// there. Turning back undoes all of that. A maximized, minimized or full-screen window changes
/// once restored.
unsafe fn turn_window(hwnd: HWND, picture: (i64, i64)) -> Result<()> {
    unsafe {
        let mut placement =
            WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let full_screen = FULL_SCREEN.get();
        match full_screen {
            Some(before) => placement = before,
            None => GetWindowPlacement(hwnd, &mut placement)?,
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info =
            MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(monitor, &mut info).ok()?;
        let desktop = info.rcWork;

        // Including the toolbar
        let dpi = GetDpiForWindow(hwnd);
        let mut border = RECT { right: toolbar::width(dpi), ..Default::default() };
        AdjustWindowRectExForDpi(
            &mut border,
            STYLE,
            false,
            WINDOW_EX_STYLE(0),
            dpi,
        )?;
        let (border_width, border_height) = (border.right - border.left, border.bottom - border.top);
        let inside = |outer: RECT| {
            let width = outer.right - outer.left - border_width;
            let height = outer.bottom - outer.top - border_height;
            (width.max(1) as i64, height.max(1) as i64)
        };
        let outer = placement.rcNormalPosition;
        let (old_height, old_width) = fit((picture.1, picture.0), inside(outer));
        let (max_width, max_height) = inside(desktop);
        let (width, height) =
            fit(picture, (old_width.min(max_width), old_height.min(max_height)));
        let (width, height) = (width as i32 + border_width, height as i32 + border_height);

        // The placement's coordinates start at the desktop's corner, not the monitor's.
        let offset = (desktop.left - info.rcMonitor.left, desktop.top - info.rcMonitor.top);
        let (left, top) = (desktop.left - offset.0, desktop.top - offset.1);
        let (right, bottom) = (desktop.right - offset.0, desktop.bottom - offset.1);
        let x = ((outer.left + outer.right - width) / 2).min(right - width).max(left);
        let y = ((outer.top + outer.bottom - height) / 2).min(bottom - height).max(top);
        let turned = RECT { left: x, top: y, right: x + width, bottom: y + height };
        placement.rcNormalPosition = match LAST_TURN.get() {
            // The user has not moved it since.
            Some((before, after)) if after == outer => before,
            _ => turned,
        };
        LAST_TURN.set(Some((outer, placement.rcNormalPosition)));
        if full_screen.is_some() {
            FULL_SCREEN.set(Some(placement));
            return Ok(());
        }
        let normal = placement.showCmd == SW_SHOWNORMAL.0 as u32;
        // Neither takes the focus from another window.
        placement.showCmd = if normal { SW_SHOWNOACTIVATE } else { SW_SHOWNA }.0 as u32;
        SetWindowPlacement(hwnd, &placement)
    }
}

/// Takes the list out of a WM_DROPFILES message.
unsafe fn dropped_files(drop: HDROP) -> Vec<PathBuf> {
    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, None);
        let files = (0..count).map(|i| {
            let length = DragQueryFileW(drop, i, None) as usize;
            let mut name = vec![0; length + 1]; // Ends with a zero
            DragQueryFileW(drop, i, Some(&mut name));
            OsString::from_wide(&name[..length]).into()
        });
        let files = files.collect();
        DragFinish(drop);
        files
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
    let (width, height) = (area.width as i64, area.height as i64);
    let (x, y) = (mouse_x - area.x as i64, mouse_y - area.y as i64);
    let inside = (0..width).contains(&x) && (0..height).contains(&y);
    let scale = |at: i64, size: i64, guest: u32| {
        (at.clamp(0, size - 1) * guest as i64 / size) as u32
    };
    let screen = (frame.width, frame.height);
    let upright = ROTATION.get().turn_size(screen);
    let position = (scale(x, width, upright.0), scale(y, height, upright.1));
    let (x, y) = ROTATION.get().to_screen(position, screen);
    Some((x, y, inside))
}

/// The largest size with the picture's proportions that fits into `space`.
fn fit(picture: (i64, i64), space: (i64, i64)) -> (i64, i64) {
    if space.0 * picture.1 <= space.1 * picture.0 {
        (space.0, space.0 * picture.1 / picture.0)
    } else {
        (space.1 * picture.0 / picture.1, space.1)
    }
}

/// The window's client area without the toolbar, and the largest centred part of it with the picture's proportions.
fn placement(hwnd: HWND, frame: &Frame) -> Option<(RECT, Area)> {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client).ok()? };
    client.right = (client.right - toolbar_width(hwnd)).max(0);
    let picture = ROTATION.get().turn_size((frame.width as i64, frame.height as i64));
    let (max_width, max_height) = (client.right as i64, client.bottom as i64);
    let (width, height) = fit(picture, (max_width, max_height));
    let [x, y] = [(max_width - width) / 2, (max_height - height) / 2].map(|v| v as i32);
    let area = Area { x, y, width: width as i32, height: height as i32 };
    (width > 0 && height > 0).then_some((client, area))
}

/// Turns a frame upright.
fn turn_pixels(frame: &Frame, rotation: Rotation) -> Vec<[u8; 4]> {
    let screen = (frame.width, frame.height);
    let (width, height) = rotation.turn_size(screen);
    let (pixels, _) = frame.pixels.as_chunks::<4>();
    let positions = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
    positions
        .map(|position| {
            let (x, y) = rotation.to_screen(position, screen);
            pixels[y as usize * frame.width as usize + x as usize]
        })
        .collect()
}

/// Draws the frame with black bars around it.
unsafe fn draw(hwnd: HWND, dc: HDC, frame: &Frame) {
    let Some((client, Area { x, y, width, height })) = placement(hwnd, frame) else {
        return;
    };
    let rotation = ROTATION.get();
    let (frame_width, frame_height) = rotation.turn_size((frame.width, frame.height));
    let turned = (rotation != Rotation::None).then(|| turn_pixels(frame, rotation));
    let pixels = turned.as_ref().map_or(frame.pixels.as_ptr().cast(), |turned| turned.as_ptr());
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: frame_width as i32,
            biHeight: -(frame_height as i32), // Top-down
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
            RECT { right: x, ..client },
            RECT { left: x + width, ..client },
            RECT { bottom: y, ..client },
            RECT { top: y + height, ..client },
        ] {
            FillRect(dc, &bar, black);
        }
        SetStretchBltMode(dc, HALFTONE);
        StretchDIBits(
            dc,
            x,
            y,
            width,
            height,
            0,
            0,
            frame_width as i32,
            frame_height as i32,
            Some(pixels.cast()),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}
