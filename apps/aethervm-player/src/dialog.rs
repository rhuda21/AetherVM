//! Messages and questions, in the style of AetherVM's other windows.

use crate::fluent::{self, Align, Canvas, Font, Look, RADIUS, Rect, Theme};
use crate::manager::to_pixels;
use crate::settings_window;
use std::cell::RefCell;
use std::path::PathBuf;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM dialog");
/// The height of a line in a list, and how many are seen at once
const ROW_HEIGHT: f32 = 44.0;
const MOST_ROWS: usize = 6;
const LIST_GAP: f32 = 12.0;
const LINK: &str = "Show the log";

// In units of 1/96 inch
const WIDTH: f32 = 460.0;
const MARGIN: f32 = 24.0;
const TOP: f32 = 16.0;
/// Where the text starts, beside the icon
const LEFT: f32 = 64.0;
const TEXT_WIDTH: f32 = WIDTH - LEFT - MARGIN;
const FOOTER: f32 = 72.0;
const BUTTON_HEIGHT: f32 = 32.0;
const BUTTON_DISTANCE: f32 = 8.0;
/// A single button does not take the whole width.
const WIDEST_BUTTON: f32 = 202.0;
/// Longer texts would not fit on small screens.
const LONGEST_TEXT: usize = 1000;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Info,
    Question,
    Warning,
    Error,
}

/// A message with one to three buttons.
#[derive(Clone)]
pub struct Dialog {
    pub kind: Kind,
    pub title: String,
    pub text: String,
    pub buttons: Vec<&'static str>,
    /// The button for Enter
    pub usual: usize,
    /// A file with more about it, which the user can open.
    pub log: Option<PathBuf>,
}

/// Tells the user that something did not work. If `text` has several paragraphs, the first one is
/// the title.
pub fn show_error(owner: HWND, text: &str) {
    let (title, text) = split(text);
    show(
        owner,
        Dialog {
            kind: Kind::Warning,
            title: title.into(),
            text: text.into(),
            buttons: vec!["OK"],
            usual: 0,
            log: None,
        },
    );
}

pub fn show_info(owner: HWND, title: &str, text: &str) {
    show(
        owner,
        Dialog {
            kind: Kind::Info,
            title: title.into(),
            text: text.into(),
            buttons: vec!["OK"],
            usual: 0,
            log: None,
        },
    );
}

/// Asks before something that may do harm. `yes` is the button that does it; Enter does not.
pub fn ask(owner: HWND, title: &str, text: &str, yes: &'static str) -> bool {
    let dialog = Dialog {
        kind: Kind::Question,
        title: title.into(),
        text: text.into(),
        buttons: vec![yes, "Cancel"],
        usual: 1,
        log: None,
    };
    show(owner, dialog) == Some(0)
}

/// The first paragraph and the rest
fn split(text: &str) -> (&str, &str) {
    match text.split_once("\n\n") {
        Some((title, rest)) => (title.trim_end_matches('.'), rest),
        None => ("Something did not work", text),
    }
}

fn shorten(text: &str) -> String {
    let mut short: String = text.chars().take(LONGEST_TEXT).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

/// What the user can click
#[derive(Clone, Copy, PartialEq)]
enum Control {
    Button(usize),
    Link,
    Row(usize),
}

struct Page {
    dialog: Dialog,
    /// A list to choose from, each line with a remark
    rows: Vec<(String, String)>,
    chosen: usize,
    /// The first line that is seen
    first: usize,
    title_height: f32,
    text_height: f32,
    hovered: Option<Control>,
    pressed: Option<Control>,
    focus: Control,
    show_focus: bool,
}

impl Page {
    fn new(mut dialog: Dialog, rows: Vec<(String, String)>) -> Result<Self> {
        dialog.text = shorten(&dialog.text);
        Ok(Self {
            title_height: fluent::measure(&dialog.title, Font::Subtitle, TEXT_WIDTH)?,
            text_height: match dialog.text.is_empty() {
                true => 0.0,
                false => fluent::measure(&dialog.text, Font::Body, TEXT_WIDTH)?,
            },
            focus: Control::Button(dialog.usual),
            dialog,
            rows,
            chosen: 0,
            first: 0,
            hovered: None,
            pressed: None,
            show_focus: false,
        })
    }

    fn text_top(&self) -> f32 {
        TOP + self.title_height + 8.0
    }

    fn link(&self) -> Option<Rect> {
        self.dialog.log.as_ref()?;
        Some(Rect::new(LEFT - 8.0, self.text_top() + self.text_height + 8.0, 104.0, 28.0))
    }

    fn footer(&self) -> f32 {
        let rows = self.rows.len().min(MOST_ROWS);
        let above = self.link().map_or(self.text_top() + self.text_height, Rect::bottom);
        let list = if rows == 0 { 0.0 } else { LIST_GAP + rows as f32 * ROW_HEIGHT };
        above + list + MARGIN
    }

    fn row(&self, i: usize) -> Rect {
        let rows = self.rows.len().min(MOST_ROWS);
        let top = self.footer() - MARGIN - rows as f32 * ROW_HEIGHT;
        let y = top + (i as f32 - self.first as f32) * ROW_HEIGHT;
        Rect::new(LEFT, y + 2.0, TEXT_WIDTH, ROW_HEIGHT - 4.0)
    }

    fn is_seen(&self, i: usize) -> bool {
        (self.first..self.first + MOST_ROWS).contains(&i)
    }

    fn scroll(&mut self, by: isize) {
        let last = self.rows.len().saturating_sub(MOST_ROWS);
        self.first = self.first.saturating_add_signed(by).min(last);
        self.hovered = None;
    }

    fn height(&self) -> f32 {
        self.footer() + FOOTER
    }

    fn button(&self, i: usize) -> Rect {
        let count = self.dialog.buttons.len() as f32;
        let space = WIDTH - 2.0 * MARGIN - (count - 1.0) * BUTTON_DISTANCE;
        let width = (space / count).min(WIDEST_BUTTON);
        // The last one is at the right.
        let from_right = (count - i as f32) * (width + BUTTON_DISTANCE) - BUTTON_DISTANCE;
        let y = self.footer() + (FOOTER - BUTTON_HEIGHT) / 2.0;
        Rect::new(WIDTH - MARGIN - from_right, y, width, BUTTON_HEIGHT)
    }

    fn area(&self, control: Control) -> Rect {
        match control {
            Control::Button(i) => self.button(i),
            Control::Link => self.link().unwrap_or_default(),
            Control::Row(i) => self.row(i),
        }
    }

    /// In the order of the Tab key
    fn controls(&self) -> Vec<Control> {
        let buttons = (0..self.dialog.buttons.len()).map(Control::Button);
        let rows = (0..self.rows.len()).map(Control::Row);
        self.link().map(|_| Control::Link).into_iter().chain(rows).chain(buttons).collect()
    }

    fn control_at(&self, point: (f32, f32)) -> Option<Control> {
        self.controls().into_iter().find(|&control| {
            let is_seen = !matches!(control, Control::Row(i) if !self.is_seen(i));
            is_seen && self.area(control).contains(point)
        })
    }

    fn release(&mut self, point: (f32, f32)) -> Option<Control> {
        let pressed = self.pressed.take();
        pressed.filter(|_| pressed == self.control_at(point))
    }

    /// Returns what the user has chosen with it. Escape is not seen here.
    fn press_key(&mut self, key: VIRTUAL_KEY, back: bool) -> Option<Control> {
        let step = match key {
            VK_RETURN | VK_SPACE => return Some(self.focus),
            VK_TAB if back => -1,
            VK_LEFT | VK_UP => -1,
            VK_TAB | VK_RIGHT | VK_DOWN => 1,
            _ => return None,
        };
        let mut controls = self.controls();
        // The arrows go through the list. Tab leaves it, so that the choice stays.
        if key == VK_TAB {
            let chosen = self.chosen;
            controls.retain(|control| !matches!(control, Control::Row(i) if *i != chosen));
        }
        let now = controls.iter().position(|&control| control == self.focus).unwrap_or(0) as isize;
        self.focus = controls[(now + step).rem_euclid(controls.len() as isize) as usize];
        self.show_focus = true;
        if let Control::Row(i) = self.focus {
            self.chosen = i;
            self.first = self.first.clamp((i + 1).saturating_sub(MOST_ROWS), i);
        }
        None
    }

    fn look(&self, control: Control) -> Look {
        match (self.pressed, self.hovered) {
            (Some(pressed), hovered) if pressed == control && hovered == Some(control) => {
                Look::Pressed
            }
            (None, Some(hovered)) if hovered == control => Look::Hovered,
            _ => Look::Normal,
        }
    }

    fn draw(&self, canvas: &Canvas, theme: &Theme) {
        // A window's contents are lighter than the strip with the buttons.
        let body = Rect::new(0.0, 0.0, WIDTH, self.footer());
        canvas.fill(body, 0.0, theme.layer);
        canvas.fill(Rect::new(0.0, body.height - 1.0, WIDTH, 1.0), 0.0, theme.divider);
        let (icon, colour) = match self.dialog.kind {
            Kind::Info => ('\u{E946}', theme.accent),
            Kind::Question => ('\u{E9CE}', theme.accent),
            Kind::Warning => ('\u{E7BA}', if theme.dark { 0xFFFC_E100 } else { 0xFF9D_5D00 }),
            Kind::Error => ('\u{EA39}', if theme.dark { 0xFFFF_99A4 } else { 0xFFC4_2B1C }),
        };
        canvas.icon(icon, Rect::new(MARGIN, TOP + 2.0, 24.0, 24.0), Font::LargeIcon, colour);
        let title = Rect::new(LEFT, TOP, TEXT_WIDTH, self.title_height);
        canvas.paragraphs(&self.dialog.title, title, Font::Subtitle, theme.text);
        let text = Rect::new(LEFT, self.text_top(), TEXT_WIDTH, self.text_height);
        canvas.paragraphs(&self.dialog.text, text, Font::Body, theme.text);
        if let Some(area) = self.link() {
            canvas.subtle(area, self.look(Control::Link), theme);
            canvas.text(LINK, area, Font::Body, Align::Centre, theme.accent);
        }
        for (i, (text, remark)) in self.rows.iter().enumerate().filter(|(i, _)| self.is_seen(*i)) {
            let area = self.row(i);
            if i == self.chosen {
                canvas.fill(area, RADIUS, theme.subtle_hovered);
                canvas.mark(area, theme);
            } else {
                canvas.subtle(area, self.look(Control::Row(i)), theme);
            }
            let line = Rect { x: area.x + 14.0, width: area.width - 104.0, ..area };
            canvas.text(text, line, Font::Body, Align::Left, theme.text);
            let line = Rect { x: area.right() - 90.0, width: 80.0, ..area };
            canvas.text(remark, line, Font::Caption, Align::Left, theme.text_secondary);
        }
        for (i, text) in self.dialog.buttons.iter().enumerate() {
            let look = self.look(Control::Button(i));
            canvas.button(self.button(i), text, i == self.dialog.usual, look, theme);
        }
        if self.show_focus {
            canvas.outline(self.area(self.focus).grow(3.0), RADIUS + 2.0, 2.0, theme.text);
        }
    }
}

struct State {
    page: Page,
    canvas: Option<Canvas>,
    answer: Option<usize>,
    done: bool,
}

/// Shows a dialog and waits for the answer: the number of a button, or nothing if the user closes
/// it. The owner, if any, takes no input meanwhile.
pub fn show(owner: HWND, dialog: Dialog) -> Option<usize> {
    show_list(owner, dialog, Vec::new()).map(|(button, _)| button)
}

/// Does the same with a list in it, and also returns which line is chosen.
pub fn show_list(
    owner: HWND,
    dialog: Dialog,
    rows: Vec<(String, String)>,
) -> Option<(usize, usize)> {
    let before =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let answer = show_window(owner, &dialog, rows).unwrap_or_else(|e| {
        eprintln!("[AetherVM] Cannot show a dialog: {e}");
        show_plain(owner, &dialog).map(|button| (button, 0))
    });
    unsafe { SetThreadDpiAwarenessContext(before) };
    answer
}

/// Windows' own message box, in case that the graphics card cannot draw
fn show_plain(owner: HWND, dialog: &Dialog) -> Option<usize> {
    let mut text = format!("{}\n\n{}", dialog.title, dialog.text);
    let buttons = match dialog.buttons.len() {
        1 => MB_OK,
        count => {
            for (name, does) in ["Yes", "No", "Cancel"].iter().zip(&dialog.buttons) {
                text += &format!("\n{name}: {does}");
            }
            if count == 2 { MB_YESNO } else { MB_YESNOCANCEL }
        }
    };
    let text = HSTRING::from(text);
    match unsafe { MessageBoxW(owner, &text, w!("AetherVM"), buttons | MB_ICONWARNING) } {
        IDOK | IDYES => Some(0),
        IDNO => Some(1),
        _ => (dialog.buttons.len() > 2).then_some(2),
    }
}

fn show_window(
    owner: HWND,
    dialog: &Dialog,
    rows: Vec<(String, String)>,
) -> Result<Option<(usize, usize)>> {
    let page = Page::new(dialog.clone(), rows)?;
    let height = page.height();
    let state = RefCell::new(State { page, canvas: None, answer: None, done: false });
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(dialog_proc),
            hInstance: instance.into(),
            hIcon: LoadIconW(instance, PCWSTR(1 as *const _)).unwrap_or_default(), // See build.rs
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let has_owner = IsWindowVisible(owner).as_bool();
        let owner = if has_owner { owner } else { HWND::default() };
        let dpi = if has_owner { GetDpiForWindow(owner) } else { GetDpiForSystem() };
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let [right, bottom] = [WIDTH, height].map(|length| to_pixels(length, dpi));
        let mut outer = RECT { left: 0, top: 0, right, bottom };
        AdjustWindowRectExForDpi(&mut outer, style, false, WINDOW_EX_STYLE(0), dpi)?;
        let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
        let is_minimized = has_owner && IsIconic(owner).as_bool();
        let around = if has_owner && !is_minimized { owner } else { GetDesktopWindow() };
        let (x, y) = settings_window::centre(around, width, height);
        let window = CreateWindowExW(
            // Without an owner it needs a place in the taskbar, or it could get lost.
            if has_owner { WINDOW_EX_STYLE(0) } else { WS_EX_APPWINDOW },
            CLASS,
            w!("AetherVM"),
            style,
            x,
            y,
            width,
            height,
            owner,
            None,
            instance,
            None,
        )?;
        // The state lives until the loop below has ended, and the window ends with it.
        SetWindowLongPtrW(window, GWLP_USERDATA, &state as *const _ as isize);
        fluent::colour_title_bar(window);
        // It stays disabled if another dialog is open already.
        let was_enabled = has_owner && !EnableWindow(owner, false).as_bool();
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetForegroundWindow(window);
        let _ = MessageBeep(match dialog.kind {
            Kind::Info | Kind::Question => MB_ICONINFORMATION,
            Kind::Warning => MB_ICONWARNING,
            Kind::Error => MB_ICONERROR,
        });
        let mut message = MSG::default();
        while !state.borrow().done {
            if GetMessageW(&mut message, None, 0, 0).0 <= 0 {
                PostQuitMessage(message.wParam.0 as i32); // For the loop outside
                break;
            }
            DispatchMessageW(&message);
        }
        // First, or Windows would bring another program to the front.
        if was_enabled {
            let _ = EnableWindow(owner, true);
        }
        SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        let _ = DestroyWindow(window);
    }
    let state = state.into_inner();
    Ok(state.answer.map(|button| (button, state.page.chosen)))
}

extern "system" fn dialog_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let state = unsafe {
        (GetWindowLongPtrW(window, GWLP_USERDATA) as *const RefCell<State>).as_ref()
    };
    let Some(state) = state else {
        return unsafe { DefWindowProcW(window, message, w, l) };
    };
    let point = || {
        let scale = 96.0 / unsafe { GetDpiForWindow(window) } as f32;
        (l.0 as i16 as f32 * scale, (l.0 >> 16) as i16 as f32 * scale)
    };
    let redraw = || {
        let _ = unsafe { InvalidateRect(window, None, false) };
    };
    let choose = |control: Option<Control>| match control {
        Some(Control::Button(i)) => {
            let mut state = state.borrow_mut();
            (state.answer, state.done) = (Some(i), true);
        }
        Some(Control::Link) => {
            let log = state.borrow().page.dialog.log.clone().unwrap_or_default();
            let log = HSTRING::from(format!("\"{}\"", log.display()));
            // Logs may be named so that Windows does not know a program for them.
            unsafe { ShellExecuteW(None, w!("open"), w!("notepad.exe"), &log, None, SW_SHOWNORMAL) };
        }
        Some(Control::Row(i)) => state.borrow_mut().page.chosen = i,
        None => {}
    };
    unsafe {
        match message {
            WM_PAINT => {
                let State { page, canvas, .. } = &mut *state.borrow_mut();
                let theme = Theme::current();
                fluent::paint(window, canvas, Some(theme.background), |it| page.draw(it, &theme));
            }
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_SETTINGCHANGE => {
                fluent::colour_title_bar(window); // Perhaps the theme
                redraw();
            }
            WM_DPICHANGED => {
                // Moved to a monitor with another scale. Windows suggests a fitting size.
                if let Some(area) = (l.0 as *const RECT).as_ref() {
                    let (width, height) = (area.right - area.left, area.bottom - area.top);
                    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                    let _ = SetWindowPos(window, None, area.left, area.top, width, height, flags);
                }
                redraw();
            }
            WM_MOUSEMOVE => {
                let page = &mut state.borrow_mut().page;
                page.hovered = page.control_at(point());
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
                redraw();
            }
            WM_MOUSEWHEEL => {
                let up = (w.0 >> 16) as i16 > 0;
                state.borrow_mut().page.scroll(if up { -1 } else { 1 });
                redraw();
            }
            WM_MOUSELEAVE => {
                state.borrow_mut().page.hovered = None;
                redraw();
            }
            WM_LBUTTONDOWN => {
                let page = &mut state.borrow_mut().page;
                page.pressed = page.control_at(point());
                page.hovered = page.pressed;
                page.show_focus = false;
                redraw();
            }
            WM_LBUTTONUP => {
                let chosen = state.borrow_mut().page.release(point());
                choose(chosen);
                redraw();
            }
            WM_KEYDOWN if w.0 == VK_ESCAPE.0 as usize => state.borrow_mut().done = true,
            WM_KEYDOWN => {
                // A key that is still held from before must not answer.
                let is_repeated = l.0 & (1 << 30) != 0;
                let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
                let key = VIRTUAL_KEY(w.0 as u16);
                if !is_repeated || matches!(key, VK_TAB | VK_LEFT | VK_RIGHT) {
                    let chosen = state.borrow_mut().page.press_key(key, back);
                    redraw();
                    choose(chosen);
                }
            }
            WM_CLOSE | WM_DESTROY => state.borrow_mut().done = true,
            _ => return DefWindowProcW(window, message, w, l),
        }
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(buttons: Vec<&'static str>, log: Option<PathBuf>) -> Page {
        let usual = buttons.len() - 1;
        let (title, text) = ("A title".to_string(), "A text.\n\nAnd more".to_string());
        Page::new(Dialog { kind: Kind::Error, title, text, buttons, usual, log }, Vec::new()).unwrap()
    }

    #[test]
    fn everything_has_its_place() {
        for count in 1..=3 {
            let page = page(vec!["Do it"; count], Some("log.txt".into()));
            let controls = page.controls();
            assert_eq!(controls.len(), count + 1);
            for pair in controls.windows(2) {
                let [a, b] = [page.area(pair[0]), page.area(pair[1])];
                assert!(a.bottom() <= b.y || a.right() < b.x);
            }
            for control in controls {
                let area = page.area(control);
                assert!(area.x >= MARGIN && area.right() <= WIDTH - MARGIN);
                assert!(area.bottom() < page.height());
                assert!(page.control_at((area.x + 1.0, area.y + 1.0)) == Some(control));
            }
        }
    }

    #[test]
    fn keys_choose_a_button() {
        let mut page = page(vec!["Delete", "Cancel"], None);
        assert!(page.press_key(VK_RETURN, false) == Some(Control::Button(1)));
        assert!(page.press_key(VK_TAB, false).is_none());
        assert!(page.press_key(VK_RETURN, false) == Some(Control::Button(0)));
        page.press_key(VK_TAB, true);
        assert!(page.press_key(VK_SPACE, false) == Some(Control::Button(1)));
        // Letting go elsewhere does nothing.
        let (x, y) = (page.button(0).x + 1.0, page.button(0).y + 1.0);
        page.pressed = page.control_at((x, y));
        assert!(page.release((0.0, 0.0)).is_none());
        page.pressed = page.control_at((x, y));
        assert!(page.release((x, y)) == Some(Control::Button(0)));
    }

    #[test]
    fn a_list_scrolls_with_the_keyboard() {
        let mut page = page(vec!["Take", "Go back", "Delete"], None);
        let height = page.height();
        page.rows = vec![("Name".into(), "1 GB".into()); 9];
        assert_eq!(page.height(), height + LIST_GAP + MOST_ROWS as f32 * ROW_HEIGHT);
        page.focus = Control::Row(0);
        for _ in 0..8 {
            page.press_key(VK_DOWN, false);
        }
        assert_eq!((page.chosen, page.first), (8, 3));
        assert!(page.row(3).y > page.text_top() + page.text_height);
        assert!(page.row(8).bottom() < page.footer());
        // Lines that are scrolled out cannot be hit; the buttons keep the choice.
        let above = page.row(2);
        assert!(page.control_at((above.x + 5.0, above.y + 5.0)).is_none());
        page.press_key(VK_DOWN, false);
        assert!(page.press_key(VK_RETURN, false) == Some(Control::Button(0)) && page.chosen == 8);
        page.focus = Control::Row(4);
        page.chosen = 4;
        page.press_key(VK_TAB, false);
        page.press_key(VK_TAB, false);
        assert!(page.press_key(VK_RETURN, false) == Some(Control::Button(1)) && page.chosen == 4);
        page.press_key(VK_TAB, true);
        page.press_key(VK_TAB, true);
        assert!(page.focus == Control::Row(4));
        page.scroll(-9);
        page.scroll(2);
        assert_eq!(page.first, 2);
    }

    #[test]
    fn long_texts_take_more_lines() {
        let short = fluent::measure("Word", Font::Body, 200.0).unwrap();
        let long = fluent::measure(&"Word ".repeat(100), Font::Body, 200.0).unwrap();
        let path = fluent::measure(&"x".repeat(300), Font::Body, 200.0).unwrap();
        assert!(long > 5.0 * short && path > 3.0 * short);
        assert_eq!(shorten(&"ü".repeat(2000)).chars().count(), LONGEST_TEXT + 1);
    }

    #[test]
    fn the_first_paragraph_is_the_title() {
        assert_eq!(split("Cannot install a.apk.\n\nIt is broken."), ("Cannot install a.apk", "It is broken."));
        assert_eq!(split("No.").1, "No.");
    }
}
