//! A Win32 window that shows the guest's screen and passes on mouse and keyboard input.
//!
//! The left button touches the screen, the right button goes back and the middle one goes home.
//! Files can be dropped on the window. It turns along with Android's screen. A toolbar beside the
//! screen has buttons for everything else.

use crate::androids;
use crate::cover::{self, Cover};
use crate::crash;
use crate::dialog;
use crate::manager;
use crate::controls::Action;
use crate::file_dialog;
use crate::fluent;
use crate::gamepad::{self, WM_PAD_BUTTON, WM_PAD_STICK};
use crate::gpu_view::{Area, GpuView};
use crate::key_editor::{self, WM_KEYS_SAVED};
use crate::key_map::{
    Button, FIRST_STEP_TIME, KEY_BACK, KEY_F9, KEY_VOLUMEDOWN, KEY_VOLUMEUP, KeyMap, Mapper, Touch,
    linux_key,
};
use crate::pointer::{self, Pointer};
use crate::rotation::Rotation;
use crate::settings::Settings;
use crate::settings_window;
use crate::toolbar::{self, Press, Tool, WM_TOOL};
use aethervm_core::Pauser;
use aethervm_core::devices::virtio_gpu::{Display, GpuScreen};
use aethervm_core::devices::virtio_input::{self, Keyboard, MouseButton, Touchscreen};
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem,
    GetDpiForWindow, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, VK_RETURN,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

// Linux key codes that Android treats as its navigation buttons.
const KEY_HOMEPAGE: u16 = 172;
const KEY_APPSELECT: u16 = 0x244;

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0);
const FULL_SCREEN_STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CLIPCHILDREN.0);
/// How close to the right edge the mouse shows the toolbar in full screen, in pixels.
const EDGE: i32 = 2;

/// Sent when the GPU screen becomes available.
const WM_GPU_SCREEN: u32 = WM_APP;
/// Sent when Android has turned its screen, with the rotation's number.
const WM_TURN: u32 = WM_APP + 1;
/// Sent when another app is in front.
const WM_APP_SWITCHED: u32 = WM_APP + 5;

/// The finger that the mouse moves. The mapper has the others.
const MOUSE: usize = 0;
/// The folder with the apps' key maps, beside the settings
const KEYS_FOLDER: &str = "keys";

struct Frame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// State the window shares with the VM.
struct Shared {
    frame: Mutex<Frame>,
    input: OnceLock<Input>,
    pointer: Mutex<Pointer>,
    /// Takes the files that are dropped on the window.
    files: OnceLock<mpsc::Sender<PathBuf>>,
    /// Takes what the user wants to happen in Android.
    actions: OnceLock<mpsc::Sender<Action>>,
    /// Learns when the user comes to the window and leaves it.
    visits: OnceLock<mpsc::Sender<bool>>,
    settings_file: PathBuf,
    /// The name of the app in front
    app: Mutex<String>,
    pauser: OnceLock<Pauser>,
    /// Handed over to the window's thread.
    gpu_screen: Mutex<Option<GpuScreen>>,
}

struct Input {
    touchscreen: Touchscreen,
    keyboard: Keyboard,
    mouse: virtio_input::Pointer,
}

/// Has the seconds that Android needed to start last time
const START_TIME_FILE: &str = "start time.txt";
/// Until its first app is there Android shows an almost black screen. If it is not found by then,
/// the user should see what happens.
const LONGEST_START: Duration = Duration::from_secs(240);
/// What Android runs for a moment before its home screen
const FALLBACK: &str = "com.android.settings";
/// How long the home screen takes to draw itself
const FIRST_DRAWING: u32 = 1500;
const START_TIMER: usize = 3;
const TOUCH_TIMER: usize = 1;
const REGRIP_TIMER: usize = 2;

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
    /// Lets keys and the gamepad touch the screen in the app in front.
    static MAPPER: RefCell<Mapper> = RefCell::default();
    /// Where the mouse was before it was captured to aim.
    static AIMING: Cell<Option<POINT>> = const { Cell::new(None) };
    /// Whether a timer runs for fingers that still have to go on.
    static TOUCHING_LATER: Cell<bool> = const { Cell::new(false) };
    static MAPPER_PAUSED: Cell<bool> = const { Cell::new(false) };
    /// Whether the mouse is a mouse in the app in front, and not a finger.
    static IS_MOUSE: Cell<bool> = const { Cell::new(false) };
    /// One bit for each button of that mouse that is down.
    static BUTTONS: Cell<u32> = const { Cell::new(0) };
    /// Where the mouse was before the right button captured it to turn the camera.
    static LOOKING: Cell<Option<POINT>> = const { Cell::new(None) };
    static REGRIP: RefCell<Option<Regrip>> = const { RefCell::new(None) };
    /// The part of a wheel's step that is still missing.
    static WHEEL: Cell<i32> = const { Cell::new(0) };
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
            pointer: Mutex::new(Pointer::new(160)),
            files: OnceLock::new(),
            actions: OnceLock::new(),
            visits: OnceLock::new(),
            pauser: OnceLock::new(),
            settings_file,
            app: Mutex::default(),
            gpu_screen: Mutex::default(),
        });
        let (sender, receiver) = mpsc::channel();
        let for_window = Arc::clone(&shared);
        thread::spawn(move || match create(width, height, for_window) {
            Ok(hwnd) => {
                let _ = sender.send(Ok(hwnd.0 as isize));
                run_message_loop();
                crash::leave()
            }
            Err(e) => {
                let _ = sender.send(Err(e));
            }
        });
        let hwnd = receiver.recv().expect("window thread ended early")?;
        Ok(Self { size: (width, height), shared, hwnd })
    }

    /// Sends the window's input to the guest from now on.
    pub fn connect_input(
        &self,
        touchscreen: Touchscreen,
        keyboard: Keyboard,
        mouse: virtio_input::Pointer,
        density: u32,
    ) {
        *self.shared.pointer.lock().unwrap() = Pointer::new(density);
        let _ = self.shared.input.set(Input { touchscreen, keyboard, mouse });
    }

    /// Accepts files that the user drops on the window from now on.
    pub fn connect_files(&self, files: mpsc::Sender<PathBuf>) {
        let _ = self.shared.files.set(files);
        unsafe { DragAcceptFiles(HWND(self.hwnd as *mut _), true) };
    }

    /// Reports what the user asks of Android from now on.
    pub fn connect_pauser(&self, pauser: Pauser) {
        let _ = self.shared.pauser.set(pauser);
    }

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

    pub fn follower(&self) -> Follower {
        Follower { shared: Arc::clone(&self.shared), hwnd: self.hwnd }
    }

    pub fn notices(&self) -> Notices {
        Notices { hwnd: self.hwnd, folder: self.shared.folder().into() }
    }
}

/// Keeps the window up to date with what happens on Android's screen.
pub struct Follower {
    shared: Arc<Shared>,
    hwnd: isize,
}

impl Shared {
    /// The Android's folder
    fn is_paused(&self) -> bool {
        self.pauser.get().is_some_and(Pauser::is_paused)
    }

    fn folder(&self) -> &Path {
        self.settings_file.parent().unwrap_or(&self.settings_file)
    }
}

impl Follower {
    /// Uses the keys for this app from now on.
    pub fn switch_app(&self, name: String) {
        // The app may only have moved on to its next page.
        let before = std::mem::replace(&mut *self.shared.app.lock().unwrap(), name.clone());
        if before != name {
            let window = HWND(self.hwnd as *mut _);
            let _ = unsafe { PostMessageW(window, WM_APP_SWITCHED, WPARAM(0), LPARAM(0)) };
        }
    }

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
    /// Where the Android is that the window belongs to.
    folder: PathBuf,
}

/// Shows an Android's name in the title, and a short text unless it is empty.
pub fn set_title(hwnd: HWND, folder: &Path, status: &str) {
    let mut title = androids::title(folder);
    if !status.is_empty() {
        title += &format!(" - {status}");
    }
    let _ = unsafe { SetWindowTextW(hwnd, &HSTRING::from(title)) };
}

impl Notices {
    /// Shows a short text in the window's title, or nothing if it is empty.
    pub fn set_status(&self, status: &str) {
        set_title(HWND(self.hwnd as *mut _), &self.folder, status);
    }

    /// Shows a message and waits until the user closes it.
    pub fn show_error(&self, message: &str) {
        dialog::show_error(HWND(self.hwnd as *mut _), message);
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

        let mut desktop = RECT::default();
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut desktop as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
        let dpi = GetDpiForSystem();
        let bar = toolbar::width(dpi);
        let mut border = RECT { right: bar, ..Default::default() };
        AdjustWindowRectExForDpi(&mut border, STYLE, false, WINDOW_EX_STYLE(0), dpi)?;
        let (border_width, border_height) = (border.right - border.left, border.bottom - border.top);
        let (desktop_width, desktop_height) =
            (desktop.right - desktop.left, desktop.bottom - desktop.top);
        let space =
            ((desktop_width - border_width) as i64, (desktop_height - border_height) as i64);
        let (width, height) = sharpest((width as i64, height as i64), space);
        let (width, height) = (width as i32 + border_width, height as i32 + border_height);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("AetherVM"),
            w!("AetherVM"),
            STYLE,
            // Where Windows would put it, part of a large window could be off the desktop.
            desktop.left + (desktop_width - width) / 2,
            desktop.top + (desktop_height - height) / 2,
            width,
            height,
            None,
            None,
            instance,
            None,
        )?;
        set_title(hwnd, shared.folder(), "");
        let _ = SetPropW(hwnd, manager::FOLDER_PROPERTY, androids::mark(shared.folder()));
        TOOLBAR.set(toolbar::create(hwnd)?);
        cover::create(hwnd)?;
        show_start(hwnd, &shared);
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
            && (!shared.is_paused() || is_release(message))
            && (handle_mouse(hwnd, shared, input, message, wparam, lparam)
                || handle_input(hwnd, shared, input, message, lparam))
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
            WM_TIMER if wparam.0 == TOUCH_TIMER => {
                let _ = KillTimer(hwnd, TOUCH_TIMER);
                TOUCHING_LATER.set(false);
                if let Some(shared) = shared {
                    touch(hwnd, shared);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == START_TIMER => {
                if let Some(shared) = shared {
                    end_start(hwnd, shared);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == REGRIP_TIMER => {
                if let Some(shared) = shared {
                    go_on_regripping(hwnd, shared);
                }
                LRESULT(0)
            }
            WM_APP_SWITCHED | WM_KEYS_SAVED | WM_SETFOCUS => {
                if let Some(shared) = shared {
                    if message == WM_APP_SWITCHED
                        && cover::is_shown()
                        && *shared.app.lock().unwrap() != FALLBACK
                    {
                        SetTimer(hwnd, START_TIMER, FIRST_DRAWING, None);
                    }
                    if message == WM_APP_SWITCHED && !CLOSING.get() {
                        set_title(hwnd, shared.folder(), "");
                    }
                    load_keys(hwnd, shared);
                }
                LRESULT(0)
            }
            WM_PAD_BUTTON | WM_PAD_STICK => {
                if let Some(shared) = shared {
                    use_gamepad(hwnd, shared, message, wparam.0 as u8, lparam);
                }
                LRESULT(0)
            }
            WM_INPUT => {
                if let Some(shared) = shared {
                    aim(hwnd, shared, lparam);
                }
                DefWindowProcW(hwnd, message, wparam, lparam) // Cleans up
            }
            WM_MOVE => {
                if let Some(shared) = shared {
                    move_key_editor(hwnd, shared);
                    hold_mouse(hwnd, shared);
                }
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
            // Android shows its own pointer.
            WM_SETCURSOR
                if wparam.0 == hwnd.0 as usize
                    && lparam.0 as u16 as u32 == HTCLIENT
                    && shared.is_some_and(|shared| is_pointing(hwnd, shared)) =>
            {
                SetCursor(None);
                LRESULT(1)
            }
            WM_ERASEBKGND => LRESULT(1), // WM_PAINT covers everything
            WM_DESTROY => {
                // At once: the graphics renderer cannot draw without the window.
                crash::leave()
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

/// Shuts Android down, and then ends the program or starts it again. Does not wait for Android if
/// this is the second attempt or Android cannot be told.
fn close(hwnd: HWND, restart: bool) {
    let shared = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared).as_ref() };
    if let Some(shared) = shared {
        pause(hwnd, shared, false); // Otherwise it could not hear of this.
    }
    let actions = shared.and_then(|shared| shared.actions.get());
    let told = !CLOSING.replace(true)
        && actions.is_some_and(|actions| actions.send(Action::Close { restart }).is_ok());
    unsafe {
        if told {
            let title = if restart {
                "Restarting Android..."
            } else {
                "Shutting down Android... Close again to stop it at once"
            };
            if let Some(shared) = shared {
                set_title(hwnd, shared.folder(), title);
            }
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
    if shared.is_paused() && matches!(tool, Tool::Back | Tool::Home | Tool::Recent) {
        return;
    }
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
        (Tool::Pause, Press::Up) => pause(hwnd, shared, !shared.is_paused()),
        (Tool::Fetch, Press::Up) => ask(Action::Fetch),
        (Tool::Install, Press::Up) => {
            let files = file_dialog::pick_files(hwnd);
            if let Some(sender) = shared.files.get() {
                files.into_iter().for_each(|file| drop(sender.send(file)));
            }
        }
        (Tool::Mouse, Press::Up) => switch_mouse(hwnd, shared),
        (Tool::Keys, Press::Up) => edit_keys(hwnd, shared),
        (Tool::Androids, Press::Up) => {
            if let Err(e) = manager::open() {
                eprintln!("[AetherVM] Cannot show the list of Androids: {e}");
            }
        }
        (Tool::Settings, Press::Up) => {
            let path = shared.settings_file.clone();
            if let Err(e) = settings_window::open(hwnd, path, Some(|hwnd| close(hwnd, true))) {
                eprintln!("[AetherVM] Cannot show the settings: {e}");
            }
        }
    }
}

/// Whether something is let go, which even a paused machine must hear of.
pub fn is_release(message: u32) -> bool {
    matches!(
        message,
        WM_KEYUP
            | WM_SYSKEYUP
            | WM_LBUTTONUP
            | WM_RBUTTONUP
            | WM_MBUTTONUP
            | WM_KILLFOCUS
            | WM_CAPTURECHANGED
    )
}

fn pause(hwnd: HWND, shared: &Shared, paused: bool) {
    let Some(pauser) = shared.pauser.get().filter(|pauser| pauser.is_paused() != paused) else {
        return;
    };
    pauser.set(paused);
    set_title(hwnd, shared.folder(), if paused { "Paused" } else { "" });
    if !paused && let Some(actions) = shared.actions.get() {
        let _ = actions.send(Action::SetClock);
    }
}

/// The file with the keys for the app in front.
fn keys_file(shared: &Shared) -> Option<PathBuf> {
    let folder = shared.settings_file.with_file_name(KEYS_FOLDER);
    KeyMap::file(&folder, &shared.app.lock().unwrap())
}

/// Reads the keys for the app in front.
fn load_keys(hwnd: HWND, shared: &Shared) {
    let on = Settings::load(&shared.settings_file).map_keys;
    let map = keys_file(shared).filter(|_| on).map(|file| KeyMap::load(&file));
    release_mapper(hwnd, shared);
    release_buttons(hwnd, shared);
    let is_mouse = pointer::is_wanted(shared.folder(), &shared.app.lock().unwrap());
    if IS_MOUSE.replace(is_mouse) != is_mouse {
        shared.pointer.lock().unwrap().lose();
    }
    MAPPER.set(Mapper::new(map.unwrap_or_default()));
}

fn release_mapper(hwnd: HWND, shared: &Shared) {
    stop_aiming(hwnd, shared);
    MAPPER.with_borrow_mut(Mapper::release_all);
    touch(hwnd, shared);
}

/// Captures the mouse, so that its movements turn the camera.
fn start_aiming(hwnd: HWND, shared: &Shared) {
    let mut before = POINT::default();
    let device = raw_mouse(hwnd);
    unsafe {
        // Never takes the mouse away from another program.
        if AIMING.get().is_some()
            || GetForegroundWindow() != hwnd
            || GetCursorPos(&mut before).is_err()
            || RegisterRawInputDevices(&[device], size_of_val(&device) as u32).is_err()
        {
            return;
        }
        // Ends a touch of the mouse, too.
        let _ = ReleaseCapture();
        ShowCursor(false);
        AIMING.set(Some(before));
        hold_mouse(hwnd, shared);
        MAPPER.with_borrow_mut(|mapper| mapper.set_aiming(true));
        set_title(hwnd, shared.folder(), "Aiming (Esc gives the mouse back)");
    }
}

fn stop_aiming(hwnd: HWND, shared: &Shared) {
    let Some(before) = AIMING.take() else { return };
    let device = RAWINPUTDEVICE {
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
        ..raw_mouse(hwnd)
    };
    MAPPER.with_borrow_mut(|mapper| mapper.set_aiming(false));
    touch(hwnd, shared);
    unsafe {
        let _ = RegisterRawInputDevices(&[device], size_of_val(&device) as u32);
        let _ = ClipCursor(None);
        let _ = SetCursorPos(before.x, before.y);
        ShowCursor(true);
        set_title(hwnd, shared.folder(), "");
    }
}

/// Asks for the movements of all mice as they are, without Windows' acceleration.
fn raw_mouse(hwnd: HWND) -> RAWINPUTDEVICE {
    RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, hwndTarget: hwnd, ..Default::default() }
}

/// Keeps the invisible pointer in the middle of the picture while aiming.
fn hold_mouse(hwnd: HWND, shared: &Shared) {
    if AIMING.get().is_some()
        && let Some(area) = picture_on_desktop(hwnd, shared)
    {
        let (x, y) = ((area.left + area.right) / 2, (area.top + area.bottom) / 2);
        let _ = unsafe { ClipCursor(Some(&RECT { left: x, top: y, right: x + 1, bottom: y + 1 })) };
    }
}

/// The size of the upright picture in Android's pixels.
fn picture_size(shared: &Shared) -> (u32, u32) {
    let frame = shared.frame.lock().unwrap();
    ROTATION.get().turn_size((frame.width, frame.height))
}

fn aim(hwnd: HWND, shared: &Shared, lparam: LPARAM) {
    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let header = size_of::<RAWINPUTHEADER>() as u32;
    let data = Some(&mut input as *mut _ as *mut _);
    let mouse = unsafe {
        let count =
            GetRawInputData(HRAWINPUT(lparam.0 as *mut _), RID_INPUT, data, &mut size, header);
        if count == u32::MAX || input.header.dwType != RIM_TYPEMOUSE.0 {
            return;
        }
        input.data.mouse
    };
    // Pens and remote desktops send places, which do not tell how to turn.
    if LOOKING.get().is_some() && mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0 {
        if let Some(input) = shared.input.get() {
            look(hwnd, shared, input, (mouse.lLastX, mouse.lLastY));
        }
        return;
    }
    if AIMING.get().is_none() || mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0 {
        return;
    }
    if (mouse.lLastX, mouse.lLastY) != (0, 0) {
        let picture = picture_size(shared);
        let by = (mouse.lLastX, mouse.lLastY);
        MAPPER.with_borrow_mut(|mapper| mapper.aim(by, picture, Instant::now()));
        touch(hwnd, shared);
    }
}

/// Lets the mapper's fingers do what they have to.
fn touch(hwnd: HWND, shared: &Shared) {
    let Some(input) = shared.input.get() else { return };
    let screen = {
        let frame = shared.frame.lock().unwrap();
        (frame.width, frame.height)
    };
    let rotation = ROTATION.get();
    let picture = rotation.turn_size(screen);
    let (touches, waiting) = MAPPER.with_borrow_mut(|mapper| {
        (mapper.touches(picture, Instant::now()), mapper.is_waiting())
    });
    if waiting {
        // Starting it again would put it off.
        if !TOUCHING_LATER.replace(true) {
            let time = FIRST_STEP_TIME.as_millis() as u32;
            unsafe { SetTimer(hwnd, TOUCH_TIMER, time, None) };
        }
    }
    for touch in touches {
        match touch {
            Touch::Press(finger, at) => {
                let (x, y) = rotation.to_screen(at, screen);
                input.touchscreen.press(finger, x, y);
            }
            Touch::Drag(finger, at) => {
                let (x, y) = rotation.to_screen(at, screen);
                input.touchscreen.drag(finger, x, y);
            }
            Touch::Release(finger) => input.touchscreen.release(finger),
        }
    }
}

/// Gives a button to the mapper. Returns whether it means something there.
fn map_button(hwnd: HWND, shared: &Shared, button: Button, down: bool) -> bool {
    let taken = MAPPER.with_borrow_mut(|mapper| {
        !(down && MAPPER_PAUSED.get()) && mapper.button(button, down)
    });
    if taken {
        touch(hwnd, shared);
    }
    taken
}

fn pause_mapper(hwnd: HWND, shared: &Shared) {
    let paused = !MAPPER_PAUSED.get();
    MAPPER_PAUSED.set(paused);
    release_mapper(hwnd, shared);
    set_title(hwnd, shared.folder(), if paused { "Key mapping is paused (F9)" } else { "" });
}

fn use_gamepad(hwnd: HWND, shared: &Shared, message: u32, what: u8, lparam: LPARAM) {
    // Games keep nothing held while the user does something else.
    let front = unsafe { GetForegroundWindow() };
    let position = gamepad::decode_stick(lparam);
    if key_editor::window() == Some(front) {
        match message {
            WM_PAD_BUTTON if lparam.0 != 0 => key_editor::press_pad(what),
            WM_PAD_STICK => key_editor::push_pad_stick(what, position),
            _ => {}
        }
    } else if message == WM_PAD_BUTTON {
        map_button(hwnd, shared, Button::Pad(what), front == hwnd && lparam.0 != 0);
    } else if front == hwnd && !MAPPER_PAUSED.get() {
        let picture = picture_size(shared);
        MAPPER.with_borrow_mut(|mapper| {
            mapper.pad_stick(what as usize, position, picture, Instant::now())
        });
        touch(hwnd, shared);
    }
}

/// Lets the user change the keys for the app in front.
fn edit_keys(hwnd: HWND, shared: &Shared) {
    let (Some(file), Some(area)) = (keys_file(shared), picture_on_desktop(hwnd, shared)) else {
        dialog::show_info(hwnd, "Open an app in Android first", "Every app has its own keys.");
        return;
    };
    let app = shared.app.lock().unwrap().clone();
    if let Err(e) = key_editor::open(hwnd, app, file, area) {
        eprintln!("[AetherVM] Cannot show the keys: {e}");
    }
}

fn move_key_editor(hwnd: HWND, shared: &Shared) {
    if key_editor::window().is_some()
        && let Some(area) = picture_on_desktop(hwnd, shared)
    {
        key_editor::follow(area);
    }
}

fn picture_on_desktop(hwnd: HWND, shared: &Shared) -> Option<RECT> {
    let (_, area) = placement(hwnd, &shared.frame.lock().unwrap())?;
    let mut corner = POINT { x: area.x, y: area.y };
    unsafe { ClientToScreen(hwnd, &mut corner).ok().ok()? };
    let (left, top) = (corner.x, corner.y);
    Some(RECT { left, top, right: left + area.width, bottom: top + area.height })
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
fn place_cover(hwnd: HWND) {
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut client) };
    cover::place(0, 0, client.right - toolbar_width(hwnd), client.bottom);
}

/// Covers the screen while Android starts.
fn show_start(hwnd: HWND, shared: &Shared) {
    let last = fs::read_to_string(shared.folder().join(START_TIME_FILE));
    let last = last.ok().and_then(|seconds| seconds.trim().parse().ok()).map(Duration::from_secs);
    let line = match last {
        Some(_) => "Starting Android...",
        None => "Starting Android. The first time takes longer.",
    };
    let name = androids::title(shared.folder());
    cover::show(Some(Cover::Starting { name, line: line.into(), expected: last }));
    unsafe { SetTimer(hwnd, START_TIMER, LONGEST_START.as_millis() as u32, None) };
}

/// Shows Android's screen from now on.
fn end_start(hwnd: HWND, shared: &Shared) {
    let _ = unsafe { KillTimer(hwnd, START_TIMER) };
    if let Some(time) = cover::time_starting().filter(|&time| time < LONGEST_START) {
        let _ = fs::write(shared.folder().join(START_TIME_FILE), time.as_secs().to_string());
    }
    cover::show(None);
    place_gpu_view(hwnd, shared);
}

fn lay_out(hwnd: HWND, shared: &Shared) {
    place_toolbar(hwnd);
    place_cover(hwnd);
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
            place_gpu_view(hwnd, shared);
            true
        }
        Err(e) => {
            eprintln!("[AetherVM] Cannot show frames straight from the GPU: {e}");
            false
        }
    }
}

fn place_gpu_view(hwnd: HWND, shared: &Shared) {
    move_key_editor(hwnd, shared);
    hold_mouse(hwnd, shared);
    let area = placement(hwnd, &shared.frame.lock().unwrap()).map(|(_, area)| area);
    GPU_VIEW.with_borrow(|view| {
        if let Some(view) = view
            && cover::is_shown()
        {
            let _ = view.hide();
        } else if let (Some(view), Some(area)) = (view, area)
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
        shared.pointer.lock().unwrap().lose();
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
        let (width, height) = turned_size(picture, inside(outer), inside(desktop));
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
pub unsafe fn dropped_files(drop: HDROP) -> Vec<PathBuf> {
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

/// Changes between a mouse and a finger in the app in front.
fn switch_mouse(hwnd: HWND, shared: &Shared) {
    let app = shared.app.lock().unwrap().clone();
    if app.is_empty() {
        return;
    }
    let wanted = !IS_MOUSE.get();
    if let Err(e) = pointer::want(shared.folder(), &app, wanted) {
        eprintln!("[AetherVM] Cannot remember which apps get a mouse: {e}");
        return;
    }
    load_keys(hwnd, shared);
    let what = if wanted { "a real mouse" } else { "a finger" };
    set_title(hwnd, shared.folder(), &format!("The mouse is {what} in this app"));
}

/// Whether Android's pointer is where the host's would be.
fn is_pointing(hwnd: HWND, shared: &Shared) -> bool {
    let mut at = POINT::default();
    if !IS_MOUSE.get()
        || shared.input.get().is_none()
        || !unsafe { GetCursorPos(&mut at).is_ok() && ScreenToClient(hwnd, &mut at).as_bool() }
    {
        return false;
    }
    let place = LPARAM((at.y as u16 as isize) << 16 | at.x as u16 as isize);
    upright_position(hwnd, shared, place).is_some_and(|(_, inside)| inside)
}

/// Moves Android's pointer to a place in the picture.
fn point_at(shared: &Shared, input: &Input, place: (u32, u32)) {
    let screen = picture_size(shared);
    let mut pointer = shared.pointer.lock().unwrap();
    if pointer.is_lost() {
        let (x, y) = pointer.go_to_corner(screen);
        input.mouse.move_by(x, y);
    }
    let (x, y) = pointer.go_to(place, screen);
    if (x, y) != (0, 0) {
        input.mouse.move_by(x, y);
    }
}

/// How the mouse starts again from the other side of the screen while it turns the camera, like a
/// hand that lifts it. Games look at the mouse once per frame, so each step needs some time.
struct Regrip {
    step: usize,
    /// Movements that have to wait
    waiting: (i32, i32),
    to: (u32, u32),
}

/// Milliseconds before letting go, before moving, before pressing and before going on
const REGRIP_WAITS: [u32; 4] = [100, 100, 100, 150];

/// Moves Android's pointer while the right button turns the camera.
fn look(hwnd: HWND, shared: &Shared, input: &Input, steps: (i32, i32)) {
    let waits = REGRIP.with_borrow_mut(|regrip| {
        if let Some(regrip) = regrip {
            regrip.waiting.0 += steps.0;
            regrip.waiting.1 += steps.1;
        }
        regrip.is_some()
    });
    if waits {
        return;
    }
    let screen = picture_size(shared);
    let mut pointer = shared.pointer.lock().unwrap();
    if pointer.would_stop(steps, screen) {
        // The camera would stop, too.
        let margin = screen.0 / 16;
        let x = if steps.0 > 0 { margin } else { screen.0 - margin };
        REGRIP.set(Some(Regrip { step: 0, waiting: steps, to: (x, screen.1 / 2) }));
        unsafe { SetTimer(hwnd, REGRIP_TIMER, REGRIP_WAITS[0], None) };
        return;
    }
    pointer.follow(steps, screen);
    input.mouse.move_by(steps.0, steps.1);
}

/// Does the next step of a `Regrip`.
fn go_on_regripping(hwnd: HWND, shared: &Shared) {
    let _ = unsafe { KillTimer(hwnd, REGRIP_TIMER) };
    let (Some(mut regrip), Some(input)) = (REGRIP.take(), shared.input.get()) else { return };
    match regrip.step {
        0 => input.mouse.button(MouseButton::Right, false),
        1 => point_at(shared, input, regrip.to),
        2 => input.mouse.button(MouseButton::Right, true),
        _ => {
            // Without another regrip, should this be a lot
            let limit = picture_size(shared).0 as i32 / 2;
            let (x, y) = regrip.waiting;
            return look(hwnd, shared, input, (x.clamp(-limit, limit), y));
        }
    }
    regrip.step += 1;
    let wait = REGRIP_WAITS[regrip.step];
    REGRIP.set(Some(regrip));
    unsafe { SetTimer(hwnd, REGRIP_TIMER, wait, None) };
}

/// Holds the invisible mouse in its place, so that the camera can turn without end.
fn start_looking(hwnd: HWND) {
    let mut at = POINT::default();
    let device = raw_mouse(hwnd);
    unsafe {
        if LOOKING.get().is_some()
            || GetForegroundWindow() != hwnd
            || GetCursorPos(&mut at).is_err()
            || RegisterRawInputDevices(&[device], size_of_val(&device) as u32).is_err()
        {
            return;
        }
        let place = RECT { left: at.x, top: at.y, right: at.x + 1, bottom: at.y + 1 };
        let _ = ClipCursor(Some(&place));
    }
    LOOKING.set(Some(at));
}

fn stop_looking(hwnd: HWND) {
    if LOOKING.take().is_none() {
        return;
    }
    // The button may already be up, which does no harm.
    REGRIP.take();
    let device = RAWINPUTDEVICE {
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
        ..raw_mouse(hwnd)
    };
    unsafe {
        let _ = RegisterRawInputDevices(&[device], size_of_val(&device) as u32);
        let _ = ClipCursor(None);
    }
}

fn press_button(hwnd: HWND, input: &Input, button: MouseButton, down: bool) {
    let bit = 1 << button as u32;
    let before = BUTTONS.get();
    let after = if down { before | bit } else { before & !bit };
    if before == after {
        return;
    }
    BUTTONS.set(after);
    input.mouse.button(button, down);
    unsafe {
        // Keep following the mouse outside the window
        if before == 0 {
            SetCapture(hwnd);
        } else if after == 0 && GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
    }
}

fn release_buttons(hwnd: HWND, shared: &Shared) {
    stop_looking(hwnd);
    if let Some(input) = shared.input.get() {
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            press_button(hwnd, input, button, false);
        }
    }
}

/// Passes the mouse's messages on if it is a mouse in Android, too. Returns whether it did.
fn handle_mouse(
    hwnd: HWND,
    shared: &Shared,
    input: &Input,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> bool {
    if !IS_MOUSE.get() || AIMING.get().is_some() {
        return false;
    }
    let position = || upright_position(hwnd, shared, lparam);
    match message {
        WM_MOUSEMOVE => {
            if LOOKING.get().is_none()
                && let Some((place, inside)) = position()
                && (inside || BUTTONS.get() != 0)
            {
                point_at(shared, input, place);
            }
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let Some((place, true)) = position() else { return true };
            if LOOKING.get().is_none() {
                point_at(shared, input, place);
            }
            let button = match message {
                WM_LBUTTONDOWN => MouseButton::Left,
                WM_RBUTTONDOWN => MouseButton::Right,
                _ => MouseButton::Middle,
            };
            press_button(hwnd, input, button, true);
            if button == MouseButton::Right {
                start_looking(hwnd);
            }
        }
        WM_LBUTTONUP => press_button(hwnd, input, MouseButton::Left, false),
        WM_MBUTTONUP => press_button(hwnd, input, MouseButton::Middle, false),
        WM_RBUTTONUP => {
            stop_looking(hwnd);
            press_button(hwnd, input, MouseButton::Right, false);
        }
        WM_MOUSEWHEEL => {
            // Fine wheels send parts of a step.
            let turned = WHEEL.get() + (wparam.0 >> 16) as i16 as i32;
            WHEEL.set(turned % WHEEL_DELTA as i32);
            let steps = turned / WHEEL_DELTA as i32;
            if steps != 0 {
                input.mouse.wheel(steps);
            }
        }
        WM_CAPTURECHANGED | WM_KILLFOCUS => {
            release_buttons(hwnd, shared);
            return false;
        }
        _ => return false,
    }
    true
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
        // Two quick clicks are nothing special to a game, and this window does not ask for them.
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP if AIMING.get().is_some() => {
            let button = Button::Mouse(matches!(message, WM_RBUTTONDOWN | WM_RBUTTONUP) as u8);
            map_button(hwnd, shared, button, matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN));
        }
        WM_MBUTTONDOWN | WM_MBUTTONUP if AIMING.get().is_some() => {}
        WM_LBUTTONDOWN => {
            if let Some((x, y, true)) = guest_position(hwnd, shared, lparam) {
                TOUCHING.set(true);
                input.touchscreen.press(MOUSE, x, y);
                unsafe { SetCapture(hwnd) }; // Keep following the drag outside the window
            }
        }
        WM_MOUSEMOVE if TOUCHING.get() => {
            if let Some((x, y, _)) = guest_position(hwnd, shared, lparam) {
                input.touchscreen.drag(MOUSE, x, y);
            }
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            // Releasing the capture sends WM_CAPTURECHANGED, so clear the flag first.
            if TOUCHING.replace(false) {
                input.touchscreen.release(MOUSE);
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
            if code == KEY_F9 && !MAPPER.with_borrow(Mapper::is_empty) {
                if down && lparam.0 & (1 << 30) == 0 {
                    pause_mapper(hwnd, shared);
                }
                return true;
            }
            let first = down && lparam.0 & (1 << 30) == 0;
            let is_aim_key = MAPPER.with_borrow(Mapper::aim_key) == Some(code);
            if AIMING.get().is_some() && first && (is_aim_key || code == KEY_BACK) {
                stop_aiming(hwnd, shared);
                return true;
            }
            if is_aim_key && !MAPPER_PAUSED.get() {
                if first {
                    start_aiming(hwnd, shared);
                }
                return true;
            }
            KEYS_DOWN.with_borrow_mut(|keys| {
                // Android repeats held keys itself, so only changes are sent.
                if down != keys.contains(&code) {
                    if down {
                        keys.push(code);
                    } else {
                        keys.retain(|&k| k != code);
                    }
                    if !map_button(hwnd, shared, Button::Key(code), down) {
                        key(code, down);
                    }
                }
            });
        }
        WM_KILLFOCUS => {
            // The matching WM_KEYUP messages will go to another window.
            KEYS_DOWN.take().into_iter().for_each(|code| key(code, false));
            release_mapper(hwnd, shared);
            return false;
        }
        _ => return false,
    }
    true
}

/// Converts a mouse message's position to guest pixels, limited to the screen. The last value
/// tells whether the position really was on the screen.
fn guest_position(hwnd: HWND, shared: &Shared, lparam: LPARAM) -> Option<(u32, u32, bool)> {
    let (upright, inside) = upright_position(hwnd, shared, lparam)?;
    let frame = shared.frame.lock().unwrap();
    let (x, y) = ROTATION.get().to_screen(upright, (frame.width, frame.height));
    Some((x, y, inside))
}

/// The same in the picture as the user sees it
fn upright_position(hwnd: HWND, shared: &Shared, lparam: LPARAM) -> Option<((u32, u32), bool)> {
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
    Some(((scale(x, width, upright.0), scale(y, height, upright.1)), inside))
}

/// The largest size with the picture's proportions that fits into `space`.
pub fn fit(picture: (i64, i64), space: (i64, i64)) -> (i64, i64) {
    if space.0 * picture.1 <= space.1 * picture.0 {
        (space.0, space.0 * picture.1 / picture.0)
    } else {
        (space.1 * picture.0 / picture.1, space.1)
    }
}

/// The picture's size in Android's own pixels, which looks sharpest, or less if that does not fit.
fn sharpest(picture: (i64, i64), space: (i64, i64)) -> (i64, i64) {
    fit(picture, (picture.0.min(space.0), picture.1.min(space.1)))
}

/// The size for a picture that has just been turned to `picture`, in a window that had the space
/// `old` for it, on a desktop with the space `desktop`.
fn turned_size(picture: (i64, i64), old: (i64, i64), desktop: (i64, i64)) -> (i64, i64) {
    let before = (picture.1, picture.0);
    let (old_height, old_width) = fit(before, old);
    let was_sharpest = sharpest(before, desktop);
    // Rounding one side to whole pixels moves the other one by up to its share, and some more.
    let is_near = |a: i64, b: i64| (a - b).abs() <= 4;
    if is_near(old_height, was_sharpest.0) && is_near(old_width, was_sharpest.1) {
        // It may have been small only because the desktop is.
        return sharpest(picture, desktop);
    }
    fit(picture, (old_width.min(desktop.0), old_height.min(desktop.1)))
}

/// The size to show a picture at. Stretching it a little would blur it for almost nothing, so it
/// keeps its own size then.
fn shown_size(picture: (i64, i64), space: (i64, i64)) -> (i64, i64) {
    let (width, height) = fit(picture, space);
    let is_near = width >= picture.0 && width * 100 <= picture.0 * 106;
    if is_near { picture } else { (width, height) }
}

/// The window's client area without the toolbar, and the largest centred part of it with the picture's proportions.
fn placement(hwnd: HWND, frame: &Frame) -> Option<(RECT, Area)> {
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client).ok()? };
    client.right = (client.right - toolbar_width(hwnd)).max(0);
    let picture = ROTATION.get().turn_size((frame.width as i64, frame.height as i64));
    let (max_width, max_height) = (client.right as i64, client.bottom as i64);
    let (width, height) = shown_size(picture, (max_width, max_height));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_keep_their_own_size_where_they_fit() {
        let desktop = (1616, 963);
        assert_eq!(sharpest((1600, 900), desktop), (1600, 900));
        assert_eq!(sharpest((720, 1280), desktop), (541, 963));
        // Turned, the whole picture fits.
        assert_eq!(turned_size((1280, 720), (541, 963), desktop), (1280, 720));
        assert_eq!(turned_size((720, 1280), (1280, 720), desktop), (541, 963));
        // The user made this window small.
        assert_eq!(turned_size((1280, 720), (360, 640), desktop), (640, 360));
        assert_eq!(shown_size((1600, 900), (1632, 970)), (1600, 900));
        assert_eq!(shown_size((1280, 720), (1632, 970)), (1632, 918));
        assert_eq!(shown_size((1600, 900), (1599, 900)), (1599, 899));
    }
}
