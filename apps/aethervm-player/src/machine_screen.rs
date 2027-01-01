//! The window with a virtual machine's screen. Its keyboard and mouse belong to the machine while
//! the window is in front.

use crate::clipboard;
use crate::crash;
use crate::dialog;
use crate::androids;
use crate::controls;
use crate::copy_card;
use crate::cover::{self, Cover};
use crate::file_dialog;
use crate::fluent;
use crate::gpu_view::{Area, CardView, GpuView};
use crate::key_map::pc_key;
use crate::machine_bar::{self, Action};
use crate::machine_settings::{self, Section, Subject};
use crate::key_grabber;
use crate::machines::{self, AtStart, Config, Graphics, LINUX_FOLDER};
use crate::manager::{self, FOLDER_PROPERTY};
use crate::rotation::Rotation;
use crate::screenshot;
use crate::settings::Settings;
use crate::tools_disc;
use crate::usb_menu;
use crate::window::{dropped_files, fit, is_release, set_title};
use aethervm_core::devices::cd_drive::DiscTray;
use aethervm_core::devices::folder_9p::Shared as LinuxFolder;
use aethervm_core::devices::tools::Tools;
use aethervm_core::devices::virtio_9p::TAG;
use aethervm_core::devices::virtio_gpu::{CardScreen, Display, GpuScreen};
use aethervm_core::{Pauser, Plug, UsbEvent, UsbId, UsbPort};
use aethervm_core::devices::virtio_input::{Keyboard, Mouse, MouseButton};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PW_CLIENTONLY, PrintWindow};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem,
    GetDpiForWindow,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_MENU, VK_RETURN,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM machine");
/// Asks the machine to switch itself off, like its power button. The second time switches it off at
/// once, as WM_CLOSE does.
pub const WM_SHUT_DOWN: u32 = WM_APP;
/// Switches the machine off at once.
pub const WM_SWITCH_OFF: u32 = WM_APP + 1;
/// Shows the GPU's own picture from now on.
const WM_GPU_SCREEN: u32 = WM_APP + 2;
/// The size of the GPU's pictures or of their visible part has changed.
const WM_CROP: u32 = WM_APP + 3;
/// The machine may have changed the size of its screen.
const WM_NEW_SIZE: u32 = WM_APP + 4;
/// The disc in the settings has changed, which belongs in the drive now.
pub const WM_NEW_DISC: u32 = WM_APP + 5;
/// The network connections in the settings have changed.
pub const WM_NEW_NETWORK: u32 = WM_APP + 7;
/// Sent by the settings after the shared folder has changed
pub const WM_NEW_SHARE: u32 = WM_APP + 13;
/// The system has ejected the disc.
const WM_DISC_EJECTED: u32 = WM_APP + 6;
/// Whether the pictures of `card_screen` can be shown: the answer is not 0 then.
const WM_CARD_SCREEN: u32 = WM_APP + 8;
/// `shows_card` or the size of its pictures has changed.
const WM_SHOW_CARD: u32 = WM_APP + 9;
/// Something happened to the USB device. It is in `usb_events`.
const WM_USB: u32 = WM_APP + 10;
/// Text was copied in the machine. It is in `copied`.
const WM_COPIED: u32 = WM_APP + 11;
/// The machine has all files, or something went wrong. That is in `files_result`.
const WM_FILES_DONE: u32 = WM_APP + 12;
const KEY_POWER: u16 = 116;

/// The smallest and largest screen a machine is asked for, in pixels. Its monitor's description has
/// no room for a larger one.
const SMALLEST: (u32, u32) = (640, 480);
const LARGEST: (u32, u32) = (4095, 4095);
const RESIZE_TIMER: usize = 1;
/// How long the window has to keep its size before the machine is asked to follow, in ms.
const RESIZE_TIME: u32 = 250;
const NOTICE_TIMER: usize = 2;
/// Shows how far the files are.
const FILES_TIMER: usize = 3;
const FILES_TIME: u32 = 100;
/// How long to tell that something was done, in ms.
const NOTICE_TIME: u32 = 4000;

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0);
const FULL_SCREEN_STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CLIPCHILDREN.0);

/// How large the pictures of the GPU screen are said to be before there is one
const NO_PICTURE: (u32, u32) = (1, 1);

#[derive(Default)]
struct Picture {
    size: (u32, u32),
    /// Empty until the machine shows something
    pixels: Vec<u8>,
}

struct Shared {
    /// The size the machine should give its screen
    wanted: Mutex<(u32, u32)>,
    /// Whether that is the window's
    follow_window: AtomicBool,
    /// Whether the machine has a monitor
    is_plugged: AtomicBool,
    /// The drive whose disc can be changed while the machine runs
    tray: Option<DiscTray>,
    /// Tells the machine to look at `wanted`
    announce: OnceLock<Box<dyn Fn() + Send + Sync>>,
    picture: Mutex<Picture>,
    /// On its way to the window's thread
    gpu_screen: Mutex<Option<GpuScreen>>,
    card_screen: Mutex<Option<CardScreen>>,
    /// Whether that one is shown now, instead of the pixels of `picture`
    shows_card: AtomicBool,
    /// See `Display::cover_gpu_screen`
    covers_gpu: AtomicBool,
    /// See `Display::crop_gpu_screen`
    crop: Mutex<((u32, u32), (u32, u32))>,
    input: OnceLock<(Keyboard, Mouse)>,
    pauser: OnceLock<Pauser>,
    /// The cables of the network adapters, with the numbers of these from 0
    tools: OnceLock<Tools>,
    linux_folder: OnceLock<LinuxFolder>,
    /// What was copied in the machine, until the window's thread takes it
    copied: Mutex<Option<String>>,
    files_result: Mutex<Option<std::result::Result<(), String>>>,
    /// Windows' number for the copied text that both sides have
    clipboard_number: AtomicU32,
    plugs: OnceLock<Vec<(usize, Plug)>>,
    /// Takes a USB device of this computer
    usb_port: OnceLock<UsbPort>,
    /// On their way to the window's thread
    usb_events: Mutex<Vec<UsbEvent>>,
    folder: PathBuf,
}

/// Handle to the window, which runs on its own thread. Closing it ends the program.
pub struct Screen {
    shared: Arc<Shared>,
    window: isize,
}

impl Shared {
    /// Whether the machine can be asked for another size: its graphics card, or AetherVM Tools.
    fn can_follow(&self) -> bool {
        self.announce.get().is_some() || self.tools.get().is_some_and(Tools::can_resize)
    }

    /// The size of the machine's screen as it is now
    fn size(&self) -> (u32, u32) {
        self.picture.lock().unwrap().size
    }

    /// Whether the machine has shown anything
    fn has_picture(&self) -> bool {
        self.shows_card.load(Ordering::Acquire)
            || self.crop.lock().unwrap().0 != NO_PICTURE
            || !self.picture.lock().unwrap().pixels.is_empty()
    }

    fn is_paused(&self) -> bool {
        self.pauser.get().is_some_and(Pauser::is_paused)
    }
}

/// Lets the window's thread look at the size of the machine's screen.
fn announce_size(window: HWND) {
    let _ = unsafe { PostMessageW(window, WM_NEW_SIZE, WPARAM(0), LPARAM(0)) };
}

/// Connects the window to the machine later on.
pub struct Input(Arc<Shared>);

impl Input {
    pub fn connect(&self, keyboard: Keyboard, mouse: Mouse) {
        let _ = self.0.input.set((keyboard, mouse));
    }

    /// Lets the menu pause the machine.
    pub fn connect_pauser(&self, pauser: Pauser) {
        let _ = self.0.pauser.set(pauser);
    }

    /// Shares copied text with AetherVM Tools in the machine. `window` is the screen's.
    pub fn connect_tools(&self, window: isize, tools: Tools) {
        let shared = Arc::clone(&self.0);
        tools.on_text(Box::new(move |text| {
            *shared.copied.lock().unwrap() = Some(text);
            let window = HWND(window as *mut _);
            let _ = unsafe { PostMessageW(window, WM_COPIED, WPARAM(0), LPARAM(0)) };
        }));
        let shared = Arc::clone(&self.0);
        tools.on_files_done(Box::new(move |result| {
            *shared.files_result.lock().unwrap() = Some(result);
            let window = HWND(window as *mut _);
            let _ = unsafe { PostMessageW(window, WM_FILES_DONE, WPARAM(0), LPARAM(0)) };
        }));
        let _ = self.0.tools.set(tools);
        unsafe { DragAcceptFiles(HWND(window as *mut _), true) };
    }

    /// Lets the settings change the folder that Linux can use.
    pub fn connect_linux_folder(&self, folder: LinuxFolder) {
        let _ = self.0.linux_folder.set(folder);
    }

    /// Lets the settings move the cables of the network adapters, which come with their numbers.
    pub fn connect_network(&self, plugs: Vec<(usize, Plug)>) {
        let _ = self.0.plugs.set(plugs);
    }

    /// Lets the menu choose the USB device of the machine, which starts with this one. `window` is
    /// the screen's.
    pub fn connect_usb(&self, window: isize, port: UsbPort, device: Option<UsbId>) {
        let shared = Arc::clone(&self.0);
        port.on_event(Box::new(move |event| {
            eprintln!("[AetherVM] USB device: {event:?}");
            shared.usb_events.lock().unwrap().push(event);
            let window = HWND(window as *mut _);
            let _ = unsafe { PostMessageW(window, WM_USB, WPARAM(0), LPARAM(0)) };
        }));
        let _ = self.0.usb_port.set(port.clone());
        if let Some(device) = device {
            // The machine need not wait for it.
            thread::spawn(move || usb_menu::connect(&port, device));
        }
    }
}

thread_local! {
    // Used by the window's thread only.
    static SHARED: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    /// Shows the picture instead of `Shared::pixels` when the GPU draws it
    static GPU_VIEW: RefCell<Option<GpuView>> = const { RefCell::new(None) };
    /// The same for VMware's graphics card, which only shows it at times
    static CARD_VIEW: RefCell<Option<CardView>> = const { RefCell::new(None) };
    /// The size of the window's inside that the machine knows about, or that it started with
    static KNOWN_SIZE: Cell<(u32, u32)> = const { Cell::new((0, 0)) };
    /// The size of the machine's screen that the window was last fitted to
    static FITTED_SIZE: Cell<(u32, u32)> = const { Cell::new((0, 0)) };
    /// Whether the user is moving the window or changing its size
    static IN_USERS_HAND: Cell<bool> = const { Cell::new(false) };
    /// Whether the window should be fitted once it can change its size again
    static FIT_LATER: Cell<bool> = const { Cell::new(false) };
    /// The picture that was drawn last
    static DRAWN: RefCell<Picture> = RefCell::default();
    static BAR: Cell<HWND> = Cell::new(HWND::default());
    /// Where the window was before it became as large as the monitor
    static FULL_SCREEN: Cell<Option<WINDOWPLACEMENT>> = const { Cell::new(None) };
    /// Whether the bar is there although the window is as large as the monitor
    static BAR_SHOWN: Cell<bool> = const { Cell::new(false) };
    /// Whether a picture smaller than the window is enlarged
    static STRETCH: Cell<bool> = const { Cell::new(true) };
    /// Whether the machine gets shortcuts such as Alt+Tab instead of Windows
    static GRAB_KEYS: Cell<bool> = const { Cell::new(true) };
    /// When the user left the window last
    static LEFT: Cell<Option<Instant>> = const { Cell::new(None) };
    static CLOSING: Cell<bool> = const { Cell::new(false) };
    static KEYS_DOWN: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
    static BUTTONS_DOWN: RefCell<Vec<MouseButton>> = const { RefCell::new(Vec::new()) };
    /// What the wheel has turned beyond whole steps
    static WHEEL: Cell<i32> = const { Cell::new(0) };
}

impl Screen {
    /// Opens the window for a screen of this size. If `follow_window` is set, the machine is asked
    /// to change its screen whenever the user changes the window.
    pub fn open(
        size: (u32, u32),
        follow_window: bool,
        at_start: AtStart,
        folder: PathBuf,
        tray: Option<DiscTray>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            wanted: Mutex::new(size),
            follow_window: AtomicBool::new(follow_window),
            is_plugged: AtomicBool::new(at_start != AtStart::Unplugged),
            tray,
            announce: OnceLock::new(),
            picture: Mutex::new(Picture { size, pixels: Vec::new() }),
            gpu_screen: Mutex::default(),
            card_screen: Mutex::default(),
            shows_card: AtomicBool::new(false),
            covers_gpu: AtomicBool::new(false),
            crop: Mutex::new((NO_PICTURE, NO_PICTURE)),
            input: OnceLock::new(),
            pauser: OnceLock::new(),
            tools: OnceLock::new(),
            linux_folder: OnceLock::new(),
            copied: Mutex::default(),
            files_result: Mutex::default(),
            clipboard_number: AtomicU32::new(0),
            plugs: OnceLock::new(),
            usb_port: OnceLock::new(),
            usb_events: Mutex::default(),
            folder,
        });
        let (sender, receiver) = mpsc::channel();
        let for_window = Arc::clone(&shared);
        thread::spawn(move || match create(for_window, at_start != AtStart::Hidden) {
            Ok(window) => {
                let _ = sender.send(Ok(window.0 as isize));
                let mut message = MSG::default();
                unsafe {
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        if machine_settings::take_key(&message) {
                            continue;
                        }
                        // The machine gets keys, not letters.
                        if message.hwnd != window {
                            let _ = TranslateMessage(&message);
                        }
                        DispatchMessageW(&message);
                    }
                }
                crash::leave()
            }
            Err(e) => drop(sender.send(Err(e))),
        });
        let window = receiver.recv().expect("window thread ended early")?;
        if let Some(tray) = &shared.tray {
            tray.on_eject(Box::new(move || {
                let window = HWND(window as *mut _);
                let _ = unsafe { PostMessageW(window, WM_DISC_EJECTED, WPARAM(0), LPARAM(0)) };
            }));
        }
        Ok(Self { shared, window })
    }

    /// The window's handle, as a number that can go to other threads
    pub fn handle(&self) -> isize {
        self.window
    }

    pub fn input(&self) -> Input {
        Input(Arc::clone(&self.shared))
    }
}

impl Display for Screen {
    fn size(&self) -> (u32, u32) {
        *self.shared.wanted.lock().unwrap()
    }

    fn is_plugged(&self) -> bool {
        self.shared.is_plugged.load(Ordering::Relaxed)
    }

    fn on_resize(&mut self, announce: Box<dyn Fn() + Send + Sync>) {
        let _ = self.shared.announce.set(announce);
    }

    fn present(&mut self, width: u32, height: u32, pixels: &[u8]) {
        let mut picture = self.shared.picture.lock().unwrap();
        let before = std::mem::replace(&mut picture.size, (width, height));
        let is_first = picture.pixels.is_empty();
        picture.pixels.clear();
        picture.pixels.extend_from_slice(pixels);
        drop(picture);
        let window = HWND(self.window as *mut _);
        if is_first || before != (width, height) {
            announce_size(window);
        }
        let _ = unsafe { InvalidateRect(window, None, false) };
    }

    fn present_rows(&mut self, width: u32, height: u32, pixels: &[u8], changed: Range<usize>) {
        let mut picture = self.shared.picture.lock().unwrap();
        if picture.size != (width, height) || picture.pixels.len() != pixels.len() {
            drop(picture);
            return self.present(width, height, pixels);
        }
        let line = pixels.len() / height as usize;
        let bytes = changed.start * line..changed.end * line;
        picture.pixels[bytes.clone()].copy_from_slice(&pixels[bytes]);
        drop(picture);
        let _ = unsafe { InvalidateRect(HWND(self.window as *mut _), None, false) };
    }

    fn crop_gpu_screen(&mut self, picture: (u32, u32), visible: (u32, u32)) {
        *self.shared.crop.lock().unwrap() = (picture, visible);
        let mut shown = self.shared.picture.lock().unwrap();
        let before = std::mem::replace(&mut shown.size, visible);
        drop(shown);
        let window = HWND(self.window as *mut _);
        let _ = unsafe { PostMessageW(window, WM_CROP, WPARAM(0), LPARAM(0)) };
        if before != visible {
            announce_size(window);
        }
    }

    fn cover_gpu_screen(&mut self, is_covered: bool) {
        self.shared.covers_gpu.store(is_covered, Ordering::Release);
        let window = HWND(self.window as *mut _);
        let _ = unsafe { PostMessageW(window, WM_CROP, WPARAM(0), LPARAM(0)) };
    }

    fn is_described(&self) -> bool {
        true
    }

    fn use_gpu_screen(&mut self, screen: GpuScreen) -> bool {
        *self.shared.gpu_screen.lock().unwrap() = Some(screen);
        // The window's thread must create the view, and does so before this returns.
        let window = HWND(self.window as *mut _);
        unsafe { SendMessageW(window, WM_GPU_SCREEN, WPARAM(0), LPARAM(0)).0 != 0 }
    }

    fn use_card_screen(&mut self, screen: CardScreen) -> bool {
        *self.shared.card_screen.lock().unwrap() = Some(screen);
        let window = HWND(self.window as *mut _);
        unsafe { SendMessageW(window, WM_CARD_SCREEN, WPARAM(0), LPARAM(0)).0 != 0 }
    }

    fn show_card_screen(&mut self, size: Option<(u32, u32)>) {
        self.shared.shows_card.store(size.is_some(), Ordering::Release);
        let window = HWND(self.window as *mut _);
        if let Some(size) = size {
            let mut picture = self.shared.picture.lock().unwrap();
            let before = std::mem::replace(&mut picture.size, size);
            drop(picture);
            if before != size {
                announce_size(window);
            }
        }
        let _ = unsafe { PostMessageW(window, WM_SHOW_CARD, WPARAM(0), LPARAM(0)) };
    }
}

fn create(shared: Arc<Shared>, visible: bool) -> Result<HWND> {
    let config = Config::load(&shared.folder);
    STRETCH.set(config.stretch);
    GRAB_KEYS.set(config.grab_keys);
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
        let screen = (shared.size().0 as i64, shared.size().1 as i64);
        let space = (most(desktop.right - desktop.left), most(desktop.bottom - desktop.top));
        // Never larger than the screen itself, which looks best
        let (width, height) = fit(screen, (screen.0.min(space.0), screen.1.min(space.1)));
        let dpi = GetDpiForSystem();
        let bottom = height as i32 + machine_bar::height(dpi);
        let mut outer = RECT { left: 0, top: 0, right: width as i32, bottom };
        AdjustWindowRectExForDpi(&mut outer, STYLE, false, WINDOW_EX_STYLE(0), dpi)?;
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            None,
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
        set_title(window, &shared.folder, "");
        SetPropW(window, FOLDER_PROPERTY, androids::mark(&shared.folder))?;
        BAR.set(machine_bar::create(window, bar_state, act)?);
        cover::create(window)?;
        copy_card::create(window, stop_files)?;
        place_bar(window);
        KNOWN_SIZE.set(client_size(window));
        FITTED_SIZE.set(shared.size());
        update_cover(window, &shared);
        SHARED.set(Some(shared));
        fluent::colour_title_bar(window);
        if visible {
            let _ = ShowWindow(window, SW_SHOW);
        }
        Ok(window)
    }
}

/// The size of the window's inside without the bar. Nothing if it is minimised
fn client_size(window: HWND) -> (u32, u32) {
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut client) };
    // In full screen the bar comes and goes, which the machine should not follow.
    let bar = if FULL_SCREEN.get().is_some() { 0 } else { bar_height(window) };
    (client.right as u32, (client.bottom - bar).max(0) as u32)
}

/// How much of the window's height the bar takes.
fn bar_height(window: HWND) -> i32 {
    let is_hidden = FULL_SCREEN.get().is_some() && !BAR_SHOWN.get();
    if is_hidden { 0 } else { machine_bar::height(unsafe { GetDpiForWindow(window) }) }
}

fn place_bar(window: HWND) {
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(window, &mut client);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let height = bar_height(window);
        let _ = SetWindowPos(BAR.get(), None, 0, 0, client.right, height, flags);
    }
}

/// Gives the bar and the picture their places in the window.
fn lay_out(window: HWND, shared: &Shared) {
    place_bar(window);
    update_cover(window, shared);
    place_gpu_view(window, shared);
    let _ = unsafe { InvalidateRect(window, None, false) };
}

/// Covers the picture while there is none.
fn update_cover(window: HWND, shared: &Shared) {
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut client) };
    let bar = bar_height(window);
    cover::place(0, bar, client.right, client.bottom - bar);
    let name = || androids::title(&shared.folder);
    cover::show(if !shared.is_plugged.load(Ordering::Relaxed) {
        Some(Cover::Unplugged { name: name() })
    } else if !shared.has_picture() {
        Some(Cover::Starting { name: name(), line: "Starting...".into(), expected: None })
    } else {
        None
    });
}

/// Lets the machine have a monitor, or not.
fn plug_screen(window: HWND, shared: &Shared, plugged: bool) {
    shared.is_plugged.store(plugged, Ordering::Relaxed);
    if let Some(announce) = shared.announce.get() {
        announce();
    }
    lay_out(window, shared);
}

fn toggle_full_screen(window: HWND, shared: &Shared) {
    BAR_SHOWN.set(false);
    unsafe {
        if let Some(before) = FULL_SCREEN.take() {
            SetWindowLongPtrW(window, GWL_STYLE, (STYLE | WS_VISIBLE).0 as isize);
            let _ = SetWindowPlacement(window, &before);
            let flags = SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER;
            let _ = SetWindowPos(window, None, 0, 0, 0, 0, flags);
        } else {
            let length = size_of::<WINDOWPLACEMENT>() as u32;
            let mut before = WINDOWPLACEMENT { length, ..Default::default() };
            let mut info =
                MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
            if GetWindowPlacement(window, &mut before).is_err()
                || !GetMonitorInfoW(monitor, &mut info).as_bool()
            {
                return;
            }
            FULL_SCREEN.set(Some(before));
            SetWindowLongPtrW(window, GWL_STYLE, (FULL_SCREEN_STYLE | WS_VISIBLE).0 as isize);
            let RECT { left, top, right, bottom } = info.rcMonitor;
            let (width, height) = (right - left, bottom - top);
            let _ = SetWindowPos(window, HWND_TOP, left, top, width, height, SWP_FRAMECHANGED);
        }
    }
    lay_out(window, shared);
    plan_resize(window, shared);
}

/// In full screen the bar is only there while the mouse is at the top edge.
fn show_bar_at_edge(window: HWND, shared: &Shared, l: LPARAM) {
    if FULL_SCREEN.get().is_none() || BUTTONS_DOWN.with_borrow(|buttons| !buttons.is_empty()) {
        return;
    }
    // Over the bar, the mouse's messages go to the bar instead.
    let show = (l.0 >> 16) as i16 <= 0;
    if BAR_SHOWN.replace(show) != show {
        lay_out(window, shared);
    }
}

/// Makes the window as large as the machine's screen.
fn use_original_size(window: HWND, shared: &Shared) {
    if FULL_SCREEN.get().is_some() {
        toggle_full_screen(window, shared);
    }
    let _ = unsafe { ShowWindow(window, SW_RESTORE) };
    fit_window(window, shared, shared.size());
}

/// Gives the window the size of the machine's new screen, so that each of its pixels gets one of
/// the monitor's.
fn follow_machine(window: HWND, shared: &Shared) {
    update_cover(window, shared);
    let screen = shared.size();
    if screen == FITTED_SIZE.get() && !FIT_LATER.get() {
        return;
    }
    let follows_window = shared.follow_window.load(Ordering::Relaxed) && shared.can_follow();
    let is_minimised = unsafe { IsIconic(window) }.as_bool();
    let is_filling = FULL_SCREEN.get().is_some() || unsafe { IsZoomed(window) }.as_bool();
    if is_minimised || is_filling || IN_USERS_HAND.get() {
        // A machine that follows the window gets the size for that when it stops filling the monitor.
        FIT_LATER.set(is_minimised || !is_filling || !follows_window);
        FITTED_SIZE.set(screen);
        return;
    }
    FIT_LATER.set(false);
    FITTED_SIZE.set(screen);
    // The machine is about to be asked for another size, so this one is out of date.
    if !follows_window || client_size(window) == KNOWN_SIZE.get() {
        fit_window(window, shared, screen);
    }
}

/// Makes the window as large as `screen`, or as close to it as the monitor allows.
fn fit_window(window: HWND, shared: &Shared, screen: (u32, u32)) {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let (mut frame, mut place) = (RECT::default(), RECT::default());
    unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let dpi = GetDpiForWindow(window);
        if !GetMonitorInfoW(monitor, &mut info).as_bool()
            || GetWindowRect(window, &mut place).is_err()
            || AdjustWindowRectExForDpi(&mut frame, STYLE, false, WINDOW_EX_STYLE(0), dpi).is_err()
        {
            return;
        }
        let around = (frame.right - frame.left, frame.bottom - frame.top + bar_height(window));
        let (x, y, width, height) = fitted_place(screen, around, (place.left, place.top), info.rcWork);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = SetWindowPos(window, None, x, y, width, height, flags);
    }
    // The machine need not follow this change.
    want_screen(shared, None);
    KNOWN_SIZE.set(client_size(window));
}

/// The position and size of a window for `screen` with a frame and bar `around` it. It stays where
/// it is `now` unless it would leave the desktop.
fn fitted_place(
    screen: (u32, u32),
    around: (i32, i32),
    now: (i32, i32),
    desktop: RECT,
) -> (i32, i32, i32, i32) {
    let screen = (screen.0.max(1) as i64, screen.1.max(1) as i64);
    let space = (
        (desktop.right - desktop.left - around.0).max(1) as i64,
        (desktop.bottom - desktop.top - around.1).max(1) as i64,
    );
    let is_too_large = screen.0 > space.0 || screen.1 > space.1;
    let inside = if is_too_large { fit(screen, space) } else { screen };
    let (width, height) = (inside.0 as i32 + around.0, inside.1 as i32 + around.1);
    let x = now.0.min(desktop.right - width).max(desktop.left);
    let y = now.1.min(desktop.bottom - height).max(desktop.top);
    (x, y, width, height)
}

/// What the menus of the bar show.
fn bar_state() -> machine_bar::State {
    let Some(shared) = SHARED.with_borrow(Clone::clone) else { return Default::default() };
    let config = Config::load(&shared.folder);
    let disc = match &shared.tray {
        Some(tray) => tray.disc(),
        None => config.disc.clone(),
    };
    machine_bar::State {
        is_paused: shared.is_paused(),
        usb: Some(usb_menu::state(&config, shared.usb_port.get())),
        full_screen: FULL_SCREEN.get().is_some(),
        can_follow: shared.can_follow(),
        can_unplug: config.graphics == Graphics::Virtio,
        stretches: STRETCH.get(),
        grabs_keys: GRAB_KEYS.get(),
        tools: shared.tools.get().filter(|_| shared.tray.is_some()).map(Tools::is_running),
        shares_clipboard: config.share_clipboard,
        shared_folder: config.share().map(|share| share.name()),
        knows_linux_folder: shared.linux_folder.get().is_some(),
        needs_newer_tools: shared.tools.get().is_some_and(|tools| !tools.can_share()),
        copies_files: shared.tools.get().is_some_and(|tools| tools.files_progress().is_some()),
        is_unplugged: !shared.is_plugged.load(Ordering::Relaxed),
        follows_window: shared.follow_window.load(Ordering::Relaxed),
        disc: disc.map(|disc| machine_settings::disc_text(Some(&disc))),
        changes_disc_now: shared.tray.is_some(),
    }
}

/// Carries out what the user has chosen in the bar.
fn act(action: Action) {
    let Some(shared) = SHARED.with_borrow(Clone::clone) else { return };
    let window = unsafe { GetParent(BAR.get()) }.unwrap_or_default();
    let name = androids::title(&shared.folder);
    let result = match action {
        Action::None => Ok(()),
        Action::Settings | Action::SharedFolder => {
            let is_about_folder = matches!(action, Action::SharedFolder);
            let section = if is_about_folder { Section::Sharing } else { Section::General };
            let disk = machines::disk_usage(&shared.folder);
            let subject = Subject::Existing { folder: shared.folder.clone(), disk, running: true };
            let opened = machine_settings::open(window, subject, section, |_| ());
            opened.map_err(|e| format!("The settings cannot be shown: {e}"))
        }
        Action::Manager => manager::start_program(&["--machines".as_ref()])
            .map_err(|e| format!("The list cannot be shown: {e}")),
        Action::Screenshot => {
            let folder = Settings::default().screenshots_folder();
            let saved = take_screenshot(window, &shared, &folder);
            saved.map(|name| tell(window, &shared, &format!("Saved {name} in {}", folder.display())))
        }
        Action::Pause => {
            pause(window, &shared, !shared.is_paused());
            Ok(())
        }
        Action::Restart => {
            let title = format!("Restart {name} at once?");
            let text = "This is like its reset button: whatever is not saved in it is lost.";
            if dialog::ask(window, &title, text, "Restart") {
                controls::start_again();
                let _ = unsafe { DestroyWindow(window) };
            }
            Ok(())
        }
        Action::ShutDown => {
            // Asking twice must not switch it off, unlike closing the window twice.
            if !CLOSING.get() {
                close(window, &shared);
            }
            Ok(())
        }
        Action::SwitchOff => {
            let title = format!("Switch {name} off at once?");
            let text = "This is like pulling the plug: whatever is not saved in it is lost.";
            if dialog::ask(window, &title, text, "Switch off") {
                let _ = unsafe { DestroyWindow(window) };
            }
            Ok(())
        }
        Action::FullScreen => {
            toggle_full_screen(window, &shared);
            Ok(())
        }
        Action::OriginalSize => {
            use_original_size(window, &shared);
            Ok(())
        }
        Action::Follow => {
            let follow = !shared.follow_window.fetch_xor(true, Ordering::Relaxed);
            want_screen(&shared, None);
            plan_resize(window, &shared);
            change_config(&shared, |config| config.follow_window = follow)
        }
        Action::Stretch => {
            let stretch = !STRETCH.get();
            STRETCH.set(stretch);
            place_gpu_view(window, &shared);
            let _ = unsafe { InvalidateRect(window, None, false) };
            change_config(&shared, |config| config.stretch = stretch)
        }
        Action::GrabKeys => {
            let grab = !GRAB_KEYS.get();
            GRAB_KEYS.set(grab);
            update_grabber(window, &shared);
            change_config(&shared, |config| config.grab_keys = grab)
        }
        Action::Unplug => {
            plug_screen(window, &shared, !shared.is_plugged.load(Ordering::Relaxed));
            Ok(())
        }
        // The list of machines can show it again.
        Action::Hide => match manager::start_program(&["--machines".as_ref()]) {
            Ok(()) => {
                let _ = unsafe { ShowWindow(window, SW_HIDE) };
                Ok(())
            }
            Err(e) => Err(format!("The list of machines, which can show it again, does not start: {e}")),
        },
        Action::Keys(keys) => {
            if let Some((keyboard, _)) = shared.input.get() {
                keys.iter().for_each(|&key| keyboard.key(key, true));
                keys.iter().rev().for_each(|&key| keyboard.key(key, false));
            }
            Ok(())
        }
        Action::InsertDisc => match file_dialog::pick_disc(window) {
            Some(disc) if may_take_disc(window, &shared, &name) => insert_disc(&shared, disc),
            _ => Ok(()),
        },
        Action::EjectDisc if !may_take_disc(window, &shared, &name) => Ok(()),
        Action::EjectDisc => {
            shared.tray.iter().for_each(DiscTray::eject);
            change_config(&shared, |config| config.disc = None)
        }
        Action::InsertTools if !may_take_disc(window, &shared, &name) => Ok(()),
        Action::InsertTools => insert_tools(window, &shared),
        Action::ShareClipboard => {
            let result = change_config(&shared, |config| {
                config.share_clipboard = !config.share_clipboard;
            });
            offer_copied_text(window, &shared);
            result
        }
        Action::LinuxFolderHelp => {
            let text = format!(
                "With a folder chosen, newer systems show it in {LINUX_FOLDER} by themselves after the \
                 next start.\n\nIf yours does not, or to use it at once, type this in a terminal there:\n\n\
                 sudo mount -t 9p {TAG} /mnt\n\nThe folder is then in /mnt until the machine restarts."
            );
            dialog::show_info(window, "Shared folder in Linux", &text);
            Ok(())
        }
        Action::StopFiles => {
            stop_files(window);
            Ok(())
        }
        Action::Usb(id) => switch_usb(window, &shared, &name, id),
        Action::UsbHelp => {
            usb_menu::offer_program(window);
            Ok(())
        }
    };
    if let Err(text) = result {
        dialog::show_error(window, &text);
    }
}

/// Connects a USB device of this computer, or disconnects it if the machine has it already.
fn switch_usb(
    window: HWND,
    shared: &Shared,
    machine: &str,
    id: UsbId,
) -> std::result::Result<(), String> {
    let port = shared.usb_port.get();
    let connected = port.and_then(UsbPort::device).filter(|device| device.1);
    let old = match port {
        Some(port) => port.device().map(|device| device.0),
        None => Config::load(&shared.folder).usb_device,
    };
    let new = (old != Some(id)).then_some(id);
    // There is only one port, so the old one has to go in any case.
    if connected.is_some_and(|(old, _)| !usb_menu::may_remove(window, machine, old))
        || new.is_some() && !usb_menu::allow(window, machine, id)?
    {
        return Ok(());
    }
    if let Some(port) = port {
        port.choose(new);
        if new.is_none() {
            tell(window, shared, &format!("{} is disconnected", usb_menu::name(id)));
        }
    }
    change_config(shared, |config| config.usb_device = new)
}

/// Tells what happened to the USB device.
fn show_usb_events(window: HWND, shared: &Shared) {
    let events = std::mem::take(&mut *shared.usb_events.lock().unwrap());
    for event in events {
        match event {
            UsbEvent::Connected(id) => {
                tell(window, shared, &format!("{} is connected", usb_menu::name(id)));
            }
            UsbEvent::Lost(id) => {
                tell(window, shared, &format!("{} was unplugged", usb_menu::name(id)));
            }
            UsbEvent::Waiting(id, reason) => {
                let title = format!("{} cannot be connected yet", usb_menu::name(id));
                let text = format!("The reason: {reason}.\n\nThe machine gets it once that works.");
                dialog::show_info(window, &title, &text);
            }
        }
    }
}

fn pause(window: HWND, shared: &Shared, paused: bool) {
    if let Some(pauser) = shared.pauser.get() {
        pauser.set(paused);
        update_grabber(window, shared);
        show_state(window, shared);
    }
}

/// Asks before a disc is taken out that the system needs, like one it was started from.
fn may_take_disc(window: HWND, shared: &Shared, name: &str) -> bool {
    let title = format!("Take the disc out while {name} is using it?");
    let text = "If its system runs from that disc, it will stop working.";
    !shared.tray.as_ref().is_some_and(DiscTray::is_in_use)
        || dialog::ask(window, &title, text, "Take out")
}

fn insert_disc(shared: &Shared, disc: PathBuf) -> std::result::Result<(), String> {
    if let Some(tray) = &shared.tray {
        let inserted = tray.insert(&disc);
        inserted.map_err(|e| format!("{} cannot be used: {e}", disc.display()))?;
    }
    if !tools_disc::is_it(&disc) {
        machines::remember_disc(&shared.folder, &disc);
    }
    change_config(shared, |config| config.disc = Some(disc))
}

/// Puts the disc with AetherVM Tools into the drive.
fn insert_tools(window: HWND, shared: &Shared) -> std::result::Result<(), String> {
    let folder = machines::home();
    let disc = folder.parent().unwrap_or(&folder);
    let disc = tools_disc::prepare(disc)
        .map_err(|e| format!("The disc cannot be made in {}: {e}", disc.display()))?;
    insert_disc(shared, disc)?;
    tell(window, shared, "Open the disc in the machine to install AetherVM Tools");
    Ok(())
}

/// Copies files that were dropped on the window to the machine's desktop.
fn send_files(window: HWND, shared: &Shared, files: Vec<PathBuf>) {
    let Some(tools) = shared.tools.get() else { return };
    let result = if shared.is_paused() {
        Err("The machine is paused. Let it go on first.".into())
    } else if !tools.is_running() {
        Err("Files can only be dragged into Windows, with AetherVM Tools. To install it, choose \
             \"Insert AetherVM Tools\" in the Devices menu and open the disc in the machine."
            .into())
    } else if !tools.takes_files() {
        Err("AetherVM Tools in the machine is too old for files. Choose \"Insert AetherVM Tools\" \
             in the Devices menu and install it again."
            .into())
    } else {
        tools.send_files(files)
    };
    match result {
        Ok(()) => show_files(window, shared),
        Err(e) => dialog::show_error(window, &e),
    }
}

fn stop_files(window: HWND) {
    let tools = SHARED.with_borrow(|shared| shared.as_ref().and_then(|it| it.tools.get().cloned()));
    if let Some(tools) = tools.filter(|tools| tools.files_progress().is_some()) {
        tools.stop_files();
        let _ = unsafe { KillTimer(window, FILES_TIMER) };
        copy_card::show_stopped();
    }
}

/// Shows how far the files are, until they have all arrived.
fn show_files(window: HWND, shared: &Shared) {
    let Some(tools) = shared.tools.get() else { return };
    let Some(progress) = tools.files_progress() else {
        let _ = unsafe { KillTimer(window, FILES_TIMER) };
        return;
    };
    if tools.is_lost() {
        tools.stop_files();
        let _ = unsafe { KillTimer(window, FILES_TIMER) };
        copy_card::hide();
        let text = "The files were not copied completely: AetherVM Tools no longer answers.";
        return dialog::show_error(window, text);
    }
    copy_card::show(progress, shared.is_paused());
    unsafe { SetTimer(window, FILES_TIMER, FILES_TIME, None) };
}

fn show_files_result(window: HWND, shared: &Shared) {
    let result = shared.files_result.lock().unwrap().take();
    match result {
        Some(Ok(())) => copy_card::show_complete(),
        Some(Err(e)) => {
            copy_card::hide();
            let text = format!("The files were not copied completely. {e}");
            dialog::show_error(window, &text);
        }
        None => {}
    }
}

/// Gives the machine what was copied on this computer. That only happens when the user comes to its
/// window, so it does not see everything.
fn offer_copied_text(window: HWND, shared: &Arc<Shared>) {
    let number = unsafe { GetClipboardSequenceNumber() };
    let is_running = shared.tools.get().is_some_and(Tools::is_running);
    if !is_running
        || number == shared.clipboard_number.load(Ordering::Relaxed)
        || !Config::load(&shared.folder).share_clipboard
    {
        return;
    }
    let (window, shared) = (window.0 as isize, Arc::clone(shared));
    // The program that has the text may take its time.
    thread::spawn(move || {
        let Ok(text) = clipboard::read_windows(window) else { return };
        shared.clipboard_number.store(number, Ordering::Relaxed);
        if let (Some(tools), Some(text)) = (shared.tools.get(), text.filter(|text| !text.is_empty()))
            && !tools.offer_text(&text.replace('\n', "\r\n"))
        {
            eprintln!("[AetherVM] The copied text is too long for the machine.");
        }
    });
}

/// Puts what was copied in the machine on this computer's clipboard, if it is the user who did it.
fn take_copied_text(window: HWND, shared: &Shared) {
    /// The text arrives a little later.
    const DELAY: Duration = Duration::from_secs(2);
    let Some(text) = shared.copied.lock().unwrap().take().filter(|text| !text.is_empty()) else {
        return;
    };
    let is_here = unsafe { GetFocus() } == window
        || LEFT.get().is_some_and(|left| left.elapsed() < DELAY);
    if !is_here || !Config::load(&shared.folder).share_clipboard {
        return;
    }
    match clipboard::write_windows(window.0 as isize, &text, false) {
        Ok(()) => {
            let number = unsafe { GetClipboardSequenceNumber() };
            shared.clipboard_number.store(number, Ordering::Relaxed);
        }
        Err(e) => eprintln!("[AetherVM] The machine's text cannot be copied: {e}"),
    }
}

/// Puts the disc of the settings into the drive, or takes the old one out. If that does not work or
/// the user does not want it after all, the settings get the old one back.
fn use_new_disc(window: HWND, shared: &Shared) {
    let Some(tray) = &shared.tray else {
        return tell(window, shared, "The disc changes at the next start");
    };
    let (new, old) = (Config::load(&shared.folder).disc, tray.disc());
    if new == old {
        return;
    }
    if tray.is_in_use() {
        manager::bring_to_front(window);
    }
    let result = match new {
        _ if !may_take_disc(window, shared, &androids::title(&shared.folder)) => {
            change_config(shared, |config| config.disc = old)
        }
        Some(disc) => {
            let inserted = insert_disc(shared, disc);
            if inserted.is_err() {
                let _ = change_config(shared, |config| config.disc = old);
            }
            inserted
        }
        None => {
            tray.eject();
            Ok(())
        }
    };
    if let Err(text) = result {
        dialog::show_error(window, &text);
    }
}

/// Moves the network cables to where the settings say. If one cannot get there, its settings get
/// the old connection back.
fn use_new_network(window: HWND, shared: &Shared) {
    let config = Config::load(&shared.folder);
    let mut has_moved = false;
    for (i, plug) in shared.plugs.get().into_iter().flatten() {
        let (old, new) = (plug.link(), config.adapters[*i].link());
        if new == old {
            continue;
        }
        let Err(e) = plug.move_to(&new) else {
            has_moved = true;
            continue;
        };
        let restored = change_config(shared, |config| config.adapters[*i].use_link(old));
        let mut text = format!("Network adapter {} keeps its connection.\n\n{e}.", i + 1);
        if let Err(e) = restored {
            text += &format!("\n\n{e}");
        }
        manager::bring_to_front(window);
        dialog::show_error(window, &text);
    }
    if has_moved {
        tell(window, shared, "The network has changed");
    }
}

/// Shares the folder of the settings, or none.
fn use_new_folder(window: HWND, shared: &Shared) {
    let folder = Config::load(&shared.folder).share();
    let (tools, linux) = (shared.tools.get(), shared.linux_folder.get());
    if let Some(tools) = tools {
        tools.share_folder(folder.clone());
    }
    if let Some(linux) = linux {
        linux.share(folder);
    }
    if tools.is_none() && linux.is_none() {
        tell(window, shared, "The folder is for the next start");
    }
}

/// Changes the machine's settings for the next start.
fn change_config(
    shared: &Shared,
    change: impl FnOnce(&mut Config),
) -> std::result::Result<(), String> {
    let mut config = Config::load(&shared.folder);
    change(&mut config);
    config.save(&shared.folder).map_err(|e| format!("The settings cannot be saved: {e}"))
}

/// Tells something in the title for a while.
fn tell(window: HWND, shared: &Shared, text: &str) {
    set_title(window, &shared.folder, text);
    unsafe { SetTimer(window, NOTICE_TIMER, NOTICE_TIME, None) };
}

fn show_state(window: HWND, shared: &Shared) {
    let _ = unsafe { KillTimer(window, NOTICE_TIMER) };
    let state = if CLOSING.get() {
        "Shutting down... Close again to switch it off"
    } else if shared.is_paused() {
        "Paused"
    } else {
        ""
    };
    set_title(window, &shared.folder, state);
}

/// Saves a picture of the machine's screen and returns its name.
fn take_screenshot(
    window: HWND,
    shared: &Shared,
    folder: &Path,
) -> std::result::Result<String, String> {
    let is_covered = shared.covers_gpu.load(Ordering::Acquire);
    let on_gpu = GPU_VIEW.with_borrow(Option::is_some) && !is_covered;
    let on_card = shared.shows_card.load(Ordering::Acquire);
    let (size, pixels) = if on_card {
        let copy = CARD_VIEW.with_borrow(|view| view.as_ref().and_then(CardView::copy));
        copy.ok_or("The screen cannot be copied.")?
    } else if on_gpu {
        copy_from_window(window, shared).ok_or("The screen cannot be copied.")?
    } else {
        let picture = shared.picture.lock().unwrap();
        (picture.size, picture.pixels.clone())
    };
    if pixels.is_empty() {
        return Err("There is nothing on the screen yet.".into());
    }
    let fail = |e: String| format!("The screenshot cannot be saved in {}: {e}", folder.display());
    let file = screenshot::new_file(folder).map_err(|e| fail(e.to_string()))?;
    screenshot::save(&file, size, &pixels).map_err(|e| fail(e.to_string()))?;
    Ok(file.file_name().unwrap_or_default().to_string_lossy().into())
}

/// Copies what the window shows of the machine's screen: its size and pixels.
fn copy_from_window(window: HWND, shared: &Shared) -> Option<((u32, u32), Vec<u8>)> {
    /// Includes what the GPU shows
    const FULL_CONTENT: u32 = 2;
    let (x, y, width, height) = placement(window, shared.size())?;
    let mut client = RECT::default();
    unsafe {
        GetClientRect(window, &mut client).ok()?;
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: client.right,
            biHeight: -client.bottom, // Top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let dc = CreateCompatibleDC(None);
        let before = SelectObject(dc, bitmap);
        let is_copied =
            PrintWindow(window, dc, PRINT_WINDOW_FLAGS(PW_CLIENTONLY.0 | FULL_CONTENT)).as_bool();
        let _ = GdiFlush();
        let line = client.right as usize * 4;
        let all = std::slice::from_raw_parts(bits as *const u8, line * client.bottom as usize);
        let (left, right) = (x as usize * 4, (x + width) as usize * 4);
        let lines = all.chunks_exact(line).skip(y as usize).take(height as usize);
        let pixels = lines.flat_map(|line| &line[left..right]).copied().collect();
        SelectObject(dc, before);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(bitmap);
        is_copied.then_some(((width as u32, height as u32), pixels))
    }
}

/// The screen a machine is asked for if its window is this large inside.
fn screen_for((width, height): (u32, u32)) -> (u32, u32) {
    (width.clamp(SMALLEST.0, LARGEST.0), height.clamp(SMALLEST.1, LARGEST.1))
}

/// Asks the machine to follow the window's new size, once the user has finished changing it.
fn plan_resize(window: HWND, shared: &Shared) {
    let size = client_size(window);
    if shared.follow_window.load(Ordering::Relaxed) && size != (0, 0) && size != KNOWN_SIZE.get() {
        // Starts anew if it is already running.
        unsafe { SetTimer(window, RESIZE_TIMER, RESIZE_TIME, None) };
    }
}

/// Tells AetherVM Tools, for graphics cards that cannot ask for a size themselves. It may start
/// later.
fn want_screen(shared: &Shared, size: Option<(u32, u32)>) {
    if let Some(tools) = shared.tools.get().filter(|_| shared.announce.get().is_none()) {
        tools.want_screen(size.map(|size| (size.0 as u16, size.1 as u16)));
    }
}

fn resize_machine(window: HWND, shared: &Shared) {
    let _ = unsafe { KillTimer(window, RESIZE_TIMER) };
    let size = client_size(window);
    if size == (0, 0) || size == KNOWN_SIZE.replace(size) {
        return;
    }
    *shared.wanted.lock().unwrap() = screen_for(size);
    if let Some(announce) = shared.announce.get() {
        announce();
    }
    want_screen(shared, Some(screen_for(size)));
}

/// How large the picture of a machine's screen is in a space.
fn picture_size(screen: (u32, u32), space: (i64, i64), stretch: bool) -> (i64, i64) {
    let screen = (screen.0 as i64, screen.1 as i64);
    let has_room = screen.0 <= space.0 && screen.1 <= space.1;
    if has_room && !stretch { screen } else { fit(screen, space) }
}

/// Where the picture is in the window: position and size.
fn placement(window: HWND, size: (u32, u32)) -> Option<(i32, i32, i32, i32)> {
    let mut client = RECT::default();
    unsafe { GetClientRect(window, &mut client).ok()? };
    let bar = bar_height(window);
    let space = (client.right as i64, (client.bottom - bar) as i64);
    let (width, height) = picture_size(size, space, STRETCH.get());
    let (x, y) = ((space.0 - width) / 2, (space.1 - height) / 2);
    (width > 0 && height > 0).then_some((x as i32, y as i32 + bar, width as i32, height as i32))
}

fn create_gpu_view(window: HWND, shared: &Shared) -> bool {
    let screen = shared.gpu_screen.lock().unwrap().take();
    let place = placement(window, shared.size());
    let (Some(screen), Some((x, y, width, height))) = (screen, place) else { return false };
    match GpuView::new(window, screen, Area { x, y, width, height }, Rotation::None) {
        Ok(view) => {
            GPU_VIEW.set(Some(view));
            place_gpu_view(window, shared);
            true
        }
        Err(e) => {
            eprintln!("[AetherVM] Copying frames from the GPU: {e}");
            false
        }
    }
}

fn create_card_view(window: HWND, shared: &Shared) -> bool {
    let Some(screen) = shared.card_screen.lock().unwrap().take() else { return false };
    match CardView::new(window, screen) {
        Ok(view) => {
            CARD_VIEW.set(Some(view));
            true
        }
        Err(e) => {
            eprintln!("[AetherVM] Copying frames from the graphics card: {e}");
            false
        }
    }
}

/// Shows or hides the pictures from VMware's graphics card.
fn place_card_view(window: HWND, shared: &Shared) {
    let size = shared.size();
    CARD_VIEW.with_borrow(|view| {
        let Some(view) = view else { return };
        if !shared.shows_card.load(Ordering::Acquire) || cover::is_shown() {
            let _ = view.hide();
        } else if let Some((x, y, width, height)) = placement(window, size) {
            let _ = view.show(Area { x, y, width, height }, size);
        }
    });
}

fn place_gpu_view(window: HWND, shared: &Shared) {
    place_card_view(window, shared);
    let Some((x, y, width, height)) = placement(window, shared.size()) else { return };
    let (picture, visible) = *shared.crop.lock().unwrap();
    GPU_VIEW.with_borrow_mut(|view| {
        if let Some(view) = view {
            if shared.covers_gpu.load(Ordering::Acquire) || cover::is_shown() {
                let _ = view.hide();
                return;
            }
            view.crop(picture, visible);
            let _ = view.place(Area { x, y, width, height }, Rotation::None);
        }
    });
}

/// Shuts the machine down like its power button, or switches it off the second time.
fn close(window: HWND, shared: &Shared) {
    pause(window, shared, false); // Otherwise it could not hear of this.
    let on_gpu = GPU_VIEW.with_borrow(Option::is_some);
    let on_card = shared.shows_card.load(Ordering::Acquire);
    let has_started = on_gpu || on_card || !shared.picture.lock().unwrap().pixels.is_empty();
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
            WM_SETTINGCHANGE => {
                fluent::colour_title_bar(window);
                machine_bar::refresh();
            }
            WM_SIZE => {
                lay_out(window, &shared);
                plan_resize(window, &shared);
                if FIT_LATER.get() && w.0 as u32 == SIZE_RESTORED {
                    announce_size(window);
                }
            }
            WM_NEW_DISC => use_new_disc(window, &shared),
            WM_USB => show_usb_events(window, &shared),
            WM_NEW_NETWORK => use_new_network(window, &shared),
            WM_NEW_SHARE => use_new_folder(window, &shared),
            // Unless another disc is in the drive already. Its settings are not worth a message.
            WM_DISC_EJECTED if shared.tray.as_ref().is_some_and(|tray| tray.disc().is_none()) => {
                let _ = change_config(&shared, |config| config.disc = None);
                tell(window, &shared, "The disc was ejected");
            }
            WM_COPIED => take_copied_text(window, &shared),
            WM_DROPFILES => {
                let files = dropped_files(HDROP(w.0 as *mut _));
                send_files(window, &shared, files);
            }
            WM_FILES_DONE => show_files_result(window, &shared),
            WM_NEW_SIZE => follow_machine(window, &shared),
            WM_ENTERSIZEMOVE => IN_USERS_HAND.set(true),
            WM_EXITSIZEMOVE => {
                IN_USERS_HAND.set(false);
                announce_size(window);
            }
            WM_CROP => {
                update_cover(window, &shared);
                place_gpu_view(window, &shared);
            }
            WM_TIMER if w.0 == RESIZE_TIMER => resize_machine(window, &shared),
            WM_TIMER if w.0 == FILES_TIMER => show_files(window, &shared),
            WM_TIMER if w.0 == NOTICE_TIMER => show_state(window, &shared),
            WM_KEYDOWN | WM_SYSKEYDOWN if is_full_screen_key(w, l) => {
                toggle_full_screen(window, &shared);
            }
            WM_GPU_SCREEN => return LRESULT(create_gpu_view(window, &shared) as isize),
            WM_CARD_SCREEN => return LRESULT(create_card_view(window, &shared) as isize),
            WM_SHOW_CARD => {
                update_cover(window, &shared);
                place_card_view(window, &shared);
                let _ = InvalidateRect(window, None, false);
            }
            WM_CLOSE | WM_SHUT_DOWN => close(window, &shared),
            WM_SWITCH_OFF => drop(DestroyWindow(window)),
            WM_DESTROY => {
                crash::leave()
            }
            _ => {
                match message {
                    WM_SETFOCUS => {
                        update_grabber(window, &shared);
                        offer_copied_text(window, &shared);
                    }
                    WM_KILLFOCUS => {
                        key_grabber::stop();
                        LEFT.set(Some(Instant::now()));
                    }
                    WM_WINDOWPOSCHANGED => copy_card::place(),
                    _ => {}
                }
                if message == WM_MOUSEMOVE {
                    show_bar_at_edge(window, &shared, l);
                }
                let handled = shared
                    .input
                    .get()
                    .filter(|_| !shared.is_paused() || is_release(message))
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

/// Takes shortcuts from Windows only while they are meant for the machine.
fn update_grabber(window: HWND, shared: &Shared) {
    let has_focus = unsafe { GetFocus() } == window;
    if has_focus && GRAB_KEYS.get() && !shared.is_paused() {
        key_grabber::start(window);
    } else {
        key_grabber::stop();
    }
}

/// Whether a pressed key is Ctrl+Alt+Enter, which the machine does not get.
fn is_full_screen_key(w: WPARAM, l: LPARAM) -> bool {
    let is_repeated = l.0 & 1 << 30 != 0;
    let is_held = |key: i32| unsafe { GetKeyState(key) } < 0;
    let is_enter = w.0 == VK_RETURN.0 as usize && !is_repeated;
    is_enter && is_held(VK_CONTROL.0 as i32) && is_held(VK_MENU.0 as i32)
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
            if let Some((x, y, width, height)) = placement(window, shared.size()) {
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
    if shared.shows_card.load(Ordering::Acquire) {
        // Only the space around the picture can be seen.
        let mut client = RECT::default();
        unsafe {
            let _ = GetClientRect(window, &mut client);
            FillRect(dc, &client, HBRUSH(GetStockObject(BLACK_BRUSH).0));
        }
        return;
    }
    DRAWN.with_borrow_mut(|drawn| {
        let picture = shared.picture.lock().unwrap();
        drawn.size = picture.size;
        drawn.pixels.clone_from(&picture.pixels);
        // The machine waits for the lock, and drawing takes much longer than copying.
        drop(picture);
        unsafe { draw_picture(window, dc, drawn) }
    })
}

unsafe fn draw_picture(window: HWND, dc: HDC, picture: &Picture) {
    let Picture { size, pixels } = picture;
    let (guest_width, guest_height) = *size;
    unsafe {
        let mut client = RECT::default();
        let _ = GetClientRect(window, &mut client);
        let black = HBRUSH(GetStockObject(BLACK_BRUSH).0);
        let Some((x, y, width, height)) = placement(window, *size) else { return };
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
        let is_scaled = (width, height) != (guest_width as i32, guest_height as i32);
        SetStretchBltMode(dc, if is_scaled { HALFTONE } else { COLORONCOLOR });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screen_is_as_large_as_the_window_within_limits() {
        assert_eq!(screen_for((1367, 771)), (1367, 771));
        assert_eq!(screen_for((200, 900)), (640, 900));
        assert_eq!(screen_for((5120, 1440)), (4095, 1440));
    }

    #[test]
    fn a_small_picture_can_keep_its_size() {
        let size = |space, stretch| picture_size((1024, 768), space, stretch);
        assert_eq!(size((2048, 1600), true), (2048, 1536));
        assert_eq!(size((2048, 1600), false), (1024, 768));
        assert_eq!(size((512, 800), false), (512, 384));
    }

    #[test]
    fn the_window_fits_the_screen_and_stays_on_the_desktop() {
        let desktop = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let place = |screen, now| fitted_place(screen, (16, 80), now, desktop);
        assert_eq!(place((1024, 768), (100, 50)), (100, 50, 1040, 848));
        // Moved back when it grows beyond the edge
        assert_eq!(place((1280, 800), (900, 500)), (624, 160, 1296, 880));
        // Made smaller with the same proportions, and never beyond the top left corner
        assert_eq!(place((3840, 1920), (-20, 300)), (0, 8, 1920, 1032));
    }
}
