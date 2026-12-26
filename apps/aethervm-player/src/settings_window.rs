//! The window in which the user changes the settings.

use crate::settings::{self, Settings};
use std::cell::RefCell;
use std::path::PathBuf;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Result, w};

const SCREENS: [((u32, u32), &str); 6] = [
    ((720, 1280), "phone"),
    ((900, 1600), "phone"),
    ((1080, 1920), "phone, sharper but slower"),
    ((1280, 720), "tablet"),
    ((1600, 900), "tablet"),
    ((1920, 1080), "tablet, sharper but slower"),
];
const MEMORY_SIZES: [u32; 5] = [2, 3, 4, 6, 8];
const DENSITIES: [u32; 6] = [160, 200, 240, 320, 400, 480];

// In units of 1/96 inch
const MARGIN: i32 = 16;
const ROW: i32 = 36;
const LABEL_WIDTH: i32 = 120;
const BOX_WIDTH: i32 = 250;
const CONTROL_HEIGHT: i32 = 26;
const BUTTON_WIDTH: i32 = 90;

const ROWS: [&str; 5] =
    ["Processor cores", "Memory", "Screen", "Text and icon size", "Graphics"];

/// Something to choose, with how it is shown.
type Choices<T> = Vec<(T, String)>;

struct State {
    window: HWND,
    boxes: [HWND; ROWS.len()],
    cores: Choices<u32>,
    memory: Choices<u32>,
    screens: Choices<(u32, u32)>,
    densities: Choices<Option<u32>>,
    graphics: Choices<bool>,
    saved: Settings,
    path: PathBuf,
    /// Learns that Android should start again.
    restart: fn(HWND),
    font: HFONT,
}

thread_local! {
    // Used by the window's thread only.
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Shows the settings stored at `path`. `restart` is called with `owner` if the user wants to use
/// changed settings at once.
pub fn open(owner: HWND, path: PathBuf, restart: fn(HWND)) -> Result<()> {
    if let Some(window) = STATE.with_borrow(|state| state.as_ref().map(|state| state.window)) {
        let _ = unsafe { SetForegroundWindow(window) };
        return Ok(());
    }
    let saved = Settings::load(&path);
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(settings_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as isize as *mut _),
            lpszClassName: w!("AetherVM settings"),
            ..Default::default()
        };
        RegisterClassW(&class);

        let dpi = GetDpiForWindow(owner);
        let scale = |length: i32| length * dpi as i32 / 96;
        let width = scale(3 * MARGIN + LABEL_WIDTH + BOX_WIDTH);
        let height = scale(3 * MARGIN + (ROWS.len() as i32 + 1) * ROW + CONTROL_HEIGHT);
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let mut outer = RECT { left: 0, top: 0, right: width, bottom: height };
        AdjustWindowRectExForDpi(&mut outer, style, false, WS_EX_DLGMODALFRAME, dpi)?;
        let (outer_width, outer_height) = (outer.right - outer.left, outer.bottom - outer.top);
        let (x, y) = centre(owner, outer_width, outer_height);
        let window = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            w!("AetherVM settings"),
            w!("AetherVM settings"),
            style,
            x,
            y,
            outer_width,
            outer_height,
            owner,
            None,
            instance,
            None,
        )?;

        let mut metrics =
            NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some(&mut metrics as *mut _ as *mut _),
            0,
            dpi,
        )?;
        let font = CreateFontIndirectW(&metrics.lfMessageFont);

        let add = |class, text: &str, style: WINDOW_STYLE, id: i32, area: [i32; 4]| {
            let [x, y, width, height] = area.map(scale);
            let control = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                width,
                height,
                window,
                HMENU(id as isize as *mut _),
                instance,
                None,
            )?;
            SendMessageW(control, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            Result::Ok(control)
        };
        let mut boxes = [HWND::default(); ROWS.len()];
        for (i, label) in ROWS.iter().enumerate() {
            let y = MARGIN + i as i32 * ROW;
            add(w!("STATIC"), label, WINDOW_STYLE(0), -1, [MARGIN, y + 4, LABEL_WIDTH, 20])?;
            let style = WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32);
            let area = [2 * MARGIN + LABEL_WIDTH, y, BOX_WIDTH, 300]; // Includes the open list
            boxes[i] = add(w!("COMBOBOX"), "", style, -1, area)?;
        }
        let y = MARGIN + ROWS.len() as i32 * ROW;
        let note = "Changes take effect when Android starts again.";
        let whole = LABEL_WIDTH + MARGIN + BOX_WIDTH;
        add(w!("STATIC"), note, WINDOW_STYLE(0), -1, [MARGIN, y + 4, whole, 20])?;
        let y = y + ROW + MARGIN;
        let right = MARGIN + whole;
        for (text, id, style, x) in [
            ("Save", IDOK.0, BS_DEFPUSHBUTTON, right - 2 * BUTTON_WIDTH - 8),
            ("Cancel", IDCANCEL.0, BS_PUSHBUTTON, right - BUTTON_WIDTH),
        ] {
            let style = WS_TABSTOP | WINDOW_STYLE(style as u32);
            add(w!("BUTTON"), text, style, id, [x, y, BUTTON_WIDTH, CONTROL_HEIGHT])?;
        }

        let state = State {
            window,
            boxes,
            cores: with_current(
                (1..=settings::host_threads().min(aethervm_core::VirtualMachine::MAX_CPUS))
                    .map(|cores| (cores, cores.to_string()))
                    .collect(),
                saved.cores,
                |cores| cores.to_string(),
            ),
            memory: with_current(
                // Windows needs some memory too.
                (MEMORY_SIZES.into_iter().filter(|&size| size == 2 || 2 * size <= host_memory()))
                    .map(|size| (size, format!("{size} GB")))
                    .collect(),
                saved.memory_gb,
                |size| format!("{size} GB"),
            ),
            screens: with_current(
                SCREENS
                    .into_iter()
                    .map(|((w, h), kind)| ((w, h), format!("{w} × {h} ({kind})")))
                    .collect(),
                saved.screen,
                |(w, h)| format!("{w} × {h}"),
            ),
            densities: with_current(
                std::iter::once((None, "Automatic".into()))
                    .chain(DENSITIES.map(|dpi| (Some(dpi), describe_density(dpi))))
                    .collect(),
                saved.density,
                |dpi| dpi.map(describe_density).unwrap_or_default(),
            ),
            graphics: vec![
                (true, "Graphics card (fast)".into()),
                (false, "Processor (slow, if there are problems)".into()),
            ],
            saved,
            path,
            restart,
            font,
        };
        fill(boxes[0], &state.cores, state.saved.cores);
        fill(boxes[1], &state.memory, state.saved.memory_gb);
        fill(boxes[2], &state.screens, state.saved.screen);
        fill(boxes[3], &state.densities, state.saved.density);
        fill(boxes[4], &state.graphics, state.saved.use_gpu);
        STATE.set(Some(state));
        let _ = ShowWindow(window, SW_SHOW);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(boxes[0]);
        Ok(())
    }
}

/// Handles keys like Tab and Enter in the window. Returns whether the message was one of them.
pub fn handle_key(message: &MSG) -> bool {
    let window = STATE.with_borrow(|state| state.as_ref().map(|state| state.window));
    window.is_some_and(|window| unsafe { IsDialogMessageW(window, message).as_bool() })
}

fn describe_density(dpi: u32) -> String {
    let hint = match dpi {
        160 => " (smallest)",
        480 => " (largest)",
        _ => "",
    };
    format!("{dpi} dpi{hint}")
}

/// Adds the current value to the choices if the user has set an unusual one in the file.
fn with_current<T: PartialEq + Copy>(
    mut choices: Choices<T>,
    current: T,
    describe: impl Fn(T) -> String,
) -> Choices<T> {
    if !choices.iter().any(|(value, _)| *value == current) {
        choices.push((current, describe(current)));
    }
    choices
}

fn fill<T: PartialEq>(list: HWND, choices: &Choices<T>, current: T) {
    unsafe {
        for (_, text) in choices {
            let text = HSTRING::from(text);
            SendMessageW(list, CB_ADDSTRING, WPARAM(0), LPARAM(text.as_ptr() as isize));
        }
        let selected = choices.iter().position(|(value, _)| *value == current).unwrap_or(0);
        SendMessageW(list, CB_SETCURSEL, WPARAM(selected), LPARAM(0));
    }
}

fn chosen<T: Copy>(list: HWND, choices: &Choices<T>, otherwise: T) -> T {
    let selected = unsafe { SendMessageW(list, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    choices.get(selected as usize).map_or(otherwise, |(value, _)| *value)
}

/// The host's memory in GB.
fn host_memory() -> u32 {
    let mut status =
        MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let _ = unsafe { GlobalMemoryStatusEx(&mut status) };
    // A little is always missing.
    (status.ullTotalPhys as f64 / (1u64 << 30) as f64).round() as u32
}

/// Where a window has to be to have the same centre as another one, but stay on the desktop.
unsafe fn centre(other: HWND, width: i32, height: i32) -> (i32, i32) {
    unsafe {
        let mut area = RECT::default();
        let _ = GetWindowRect(other, &mut area);
        let monitor = MonitorFromWindow(other, MONITOR_DEFAULTTONEAREST);
        let mut info =
            MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let desktop = info.rcWork;
        let x = (area.left + area.right - width) / 2;
        let y = (area.top + area.bottom - height) / 2;
        (
            x.min(desktop.right - width).max(desktop.left),
            y.min(desktop.bottom - height).max(desktop.top),
        )
    }
}

/// Stores the user's choices. Returns whether they differ from before, or `None` on failure.
fn save() -> Option<bool> {
    let (window, result) = STATE.with_borrow(|state| {
        let state = state.as_ref()?;
        let old = &state.saved;
        let new = Settings {
            cores: chosen(state.boxes[0], &state.cores, old.cores),
            memory_gb: chosen(state.boxes[1], &state.memory, old.memory_gb),
            screen: chosen(state.boxes[2], &state.screens, old.screen),
            density: chosen(state.boxes[3], &state.densities, old.density),
            use_gpu: chosen(state.boxes[4], &state.graphics, old.use_gpu),
        };
        Some((state.window, new.save(&state.path).map(|()| new != *old)))
    })?;
    match result {
        Ok(changed) => Some(changed),
        Err(e) => {
            let text = HSTRING::from(format!("The settings cannot be saved: {e}"));
            unsafe { MessageBoxW(window, &text, w!("AetherVM"), MB_OK | MB_ICONWARNING) };
            None
        }
    }
}

extern "system" fn settings_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match message {
            WM_COMMAND if w.0 as i32 & 0xFFFF == IDOK.0 => {
                let Some(changed) = save() else { return LRESULT(0) };
                let target = STATE.with_borrow(|state| {
                    let state = state.as_ref()?;
                    Some((GetWindow(window, GW_OWNER).ok()?, state.restart))
                });
                if changed && let Some((owner, restart)) = target {
                    let text = w!("The settings are saved. Restart Android now to use them?");
                    let style = MB_YESNO | MB_ICONQUESTION;
                    if MessageBoxW(window, text, w!("AetherVM"), style) == IDYES {
                        restart(owner);
                    }
                }
                let _ = DestroyWindow(window);
            }
            WM_COMMAND if w.0 as i32 & 0xFFFF == IDCANCEL.0 => {
                let _ = DestroyWindow(window);
            }
            WM_DESTROY => {
                if let Some(state) = STATE.take() {
                    let _ = DeleteObject(state.font);
                }
            }
            _ => return DefWindowProcW(window, message, w, l),
        }
    }
    LRESULT(0)
}
