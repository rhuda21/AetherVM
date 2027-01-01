//! A small card over the machine's screen that shows files on their way into the machine.

use crate::fluent::{self, Align, Canvas, Colour, Font, Look, Rect, Theme};
use aethervm_core::devices::tools::FilesProgress;
use std::cell::{Cell, RefCell};
use std::f32::consts::PI;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, InvalidateRect, ScreenToClient};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM copy card");
const TIMER: usize = 1;
const FRAME_TIME: u32 = 16;
// In units of 1/96 inch. The shadow is around the card.
const SHADOW: f32 = 12.0;
const CARD: Rect = Rect::new(SHADOW, SHADOW, 340.0, 148.0);
const DISTANCE: f32 = 8.0;
const STOP: Rect = Rect::new(CARD.x + CARD.width - 36.0, CARD.y + 8.0, 28.0, 28.0);
const LEFT: f32 = CARD.x + 20.0;
const WIDTH: f32 = CARD.width - 40.0;

const COME: f32 = 0.25;
const GO: f32 = 0.2;
/// Even the smallest file is seen flying for this long, in seconds.
const SHORTEST: f32 = 0.9;
/// How long the result stays
const RESULT: f32 = 2.6;
/// How many files fly at the same time, and how long each one takes
const FLYING: usize = 3;
const FLIGHT: f32 = 1.5;

#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    Complete,
    Stopped,
}

struct Shown {
    since: Instant,
    progress: FilesProgress,
    is_paused: bool,
    speed: Speed,
    /// The length of the bar, which glides after the real one
    bar: f32,
    last_frame: Instant,
    /// What it is about to show, and since when it does
    end: Option<(End, Option<Instant>)>,
}

/// Bytes per second, evened out
struct Speed {
    last: (Instant, u64),
    /// When something arrived last
    moved: Instant,
    value: Option<f64>,
}

impl Speed {
    fn update(&mut self, now: Instant, sent: u64) {
        let time = now.duration_since(self.last.0).as_secs_f64();
        if time < 0.2 {
            return;
        }
        if sent != self.last.1 {
            self.moved = now;
        }
        let latest = sent.saturating_sub(self.last.1) as f64 / time;
        self.value = Some(self.value.map_or(latest, |value| value * 0.9 + latest * 0.1));
        self.last = (now, sent);
    }

    /// The speed, or nothing if it is not known or the machine's disk is busy for a while
    fn get(&self) -> Option<f64> {
        const BUSY: Duration = Duration::from_millis(1500);
        self.value.filter(|_| self.last.0.duration_since(self.moved) < BUSY)
    }
}

thread_local! {
    // Used by the window's thread only.
    static WINDOW: Cell<HWND> = Cell::new(HWND::default());
    static ON_STOP: Cell<Option<fn(HWND)>> = const { Cell::new(None) };
    static SHOWN: RefCell<Option<Shown>> = const { RefCell::new(None) };
    static CANVAS: RefCell<Option<Canvas>> = const { RefCell::new(None) };
    static STOP_LOOK: Cell<Look> = const { Cell::new(Look::Normal) };
}

/// Creates the card, which stays invisible at first. `on_stop` gets the owner if the user wants to
/// stop copying.
pub fn create(owner: HWND, on_stop: fn(HWND)) -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(card_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        // The machine keeps the keyboard.
        let extended = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        let window =
            CreateWindowExW(extended, CLASS, None, WS_POPUP, 0, 0, 0, 0, owner, None, instance, None)?;
        fluent::make_transparent(window);
        WINDOW.set(window);
        ON_STOP.set(Some(on_stop));
    }
    Ok(())
}

/// Shows how far the files are.
pub fn show(progress: FilesProgress, is_paused: bool) {
    let now = Instant::now();
    SHOWN.with_borrow_mut(|shown| match shown {
        Some(shown) if shown.end.is_none() => {
            shown.speed.update(now, progress.sent);
            (shown.progress, shown.is_paused) = (progress, is_paused);
        }
        _ => {
            let speed = Speed { last: (now, progress.sent), moved: now, value: None };
            let (since, last_frame) = (now, now);
            let end = None;
            *shown = Some(Shown { since, progress, is_paused, speed, bar: 0.0, last_frame, end });
        }
    });
    unsafe { SetTimer(WINDOW.get(), TIMER, FRAME_TIME, None) };
    place();
}

pub fn show_complete() {
    end(End::Complete);
}

pub fn show_stopped() {
    end(End::Stopped);
}

fn end(end: End) {
    SHOWN.with_borrow_mut(|shown| {
        if let Some(shown) = shown {
            shown.end = Some((end, None));
        }
    });
}

pub fn hide() {
    SHOWN.set(None);
    unsafe {
        let _ = KillTimer(WINDOW.get(), TIMER);
        let _ = ShowWindow(WINDOW.get(), SW_HIDE);
    }
}

/// Puts the card into the corner of its owner, which may have moved.
pub fn place() {
    let window = WINDOW.get();
    if SHOWN.with_borrow(Option::is_none) {
        return;
    }
    unsafe {
        let Ok(owner) = GetWindow(window, GW_OWNER) else { return };
        if !IsWindowVisible(owner).as_bool() || IsIconic(owner).as_bool() {
            let _ = ShowWindow(window, SW_HIDE);
            return;
        }
        let mut client = RECT::default();
        let _ = GetClientRect(owner, &mut client);
        let mut corner = POINT { x: client.right, y: client.bottom };
        let _ = ClientToScreen(owner, &mut corner);
        let scale = GetDpiForWindow(owner) as f32 / 96.0;
        let [width, height] =
            [CARD.width, CARD.height].map(|size| ((size + 2.0 * SHADOW) * scale).round() as i32);
        let distance = (DISTANCE * scale) as i32;
        let (x, y) = (corner.x - width - distance, corner.y - height - distance);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW;
        let _ = SetWindowPos(window, None, x, y, width, height, flags);
    }
}

/// Slow at the end
fn ease(part: f32) -> f32 {
    1.0 - (1.0 - part.clamp(0.0, 1.0)).powi(3)
}

/// Goes a little too far and comes back
fn pop(part: f32) -> f32 {
    let part = part.clamp(0.0, 1.0) - 1.0;
    1.0 + 2.7 * part.powi(3) + 1.7 * part.powi(2)
}

fn size_text(bytes: f64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut size = bytes / 1024.0;
    let mut unit = 0;
    while size >= 1000.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    let digits = usize::from(unit > 0 && size < 10.0);
    format!("{size:.digits$} {}", UNITS[unit])
}

fn time_text(seconds: f64) -> String {
    match seconds.ceil() as u64 {
        0 | 1 => "1 second left".into(),
        seconds @ 2..=59 => format!("{seconds} seconds left"),
        60..=90 => "1 minute left".into(),
        seconds @ 91..=5400 => format!("{} minutes left", (seconds + 30) / 60),
        seconds => format!("{} hours left", (seconds + 1800) / 3600),
    }
}

/// The line below the name of the file
fn details(progress: &FilesProgress, speed: Option<f64>, is_paused: bool) -> String {
    let mut parts = Vec::new();
    if progress.count > 1 {
        parts.push(format!("{} of {} files", progress.done, progress.count));
    }
    if is_paused {
        parts.push("The machine is paused".into());
    } else if let Some(speed) = speed.filter(|&speed| speed >= 1024.0) {
        parts.push(format!("{}/s", size_text(speed)));
        parts.push(time_text(progress.total.saturating_sub(progress.sent) as f64 / speed));
    } else if progress.sent > 0 {
        parts.push("Waiting for the machine's disk...".into());
    } else {
        parts.push(size_text(progress.total as f64));
    }
    parts.join("  ·  ")
}

fn is_animated() -> bool {
    let mut on = BOOL(1);
    let place = Some(&mut on as *mut _ as *mut _);
    let flags = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    let _ = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, place, flags) };
    on.as_bool()
}

impl Shown {
    /// Goes on to `now`. Returns false once it is over.
    fn advance(&mut self, now: Instant) -> bool {
        let time = now.duration_since(self.last_frame).as_secs_f32();
        self.last_frame = now;
        let part = self.progress.sent as f32 / self.progress.total.max(1) as f32;
        let goal = if matches!(self.end, Some((End::Complete, _))) { 1.0 } else { part };
        self.bar += (goal - self.bar) * (1.0 - (-8.0 * time).exp());
        let age = now.duration_since(self.since).as_secs_f32();
        match &mut self.end {
            Some((_, Some(since))) => now.duration_since(*since) < Duration::from_secs_f32(RESULT),
            Some((end, since)) => {
                if *end == End::Stopped || age > SHORTEST {
                    *since = Some(now);
                }
                true
            }
            None => true,
        }
    }

    /// What has come to an end, and how long ago in seconds
    fn result(&self) -> Option<(End, f32)> {
        let (end, since) = self.end?;
        Some((end, self.last_frame.duration_since(since?).as_secs_f32()))
    }

    fn draw(&self, canvas: &Canvas, theme: &Theme) {
        let is_animated = is_animated();
        let age = self.last_frame.duration_since(self.since).as_secs_f32();
        let result = self.result();
        let come = if is_animated { ease(age / COME) } else { 1.0 };
        let left = result.map_or(1.0, |(_, time)| ((RESULT - time) / GO).clamp(0.0, 1.0));
        let opacity = come * left;
        let faded = |colour: Colour, by: f32| {
            let alpha = (colour >> 24) as f32 * (by * opacity).clamp(0.0, 1.0);
            colour & 0x00FF_FFFF | (alpha.round() as u32) << 24
        };
        let down = (1.0 - come) * SHADOW;
        let at = |area: Rect| Rect { y: area.y + down, ..area };

        let card = at(CARD);
        for i in 1..=8 {
            let shadow = card.grow(i as f32);
            canvas.fill(Rect { y: shadow.y + 2.0, ..shadow }, 8.0 + i as f32, faded(0x0800_0000, 1.0));
        }
        canvas.fill(card, 8.0, faded(theme.flyout, 1.0));
        canvas.outline(card, 8.0, 1.0, faded(theme.control_edge, 1.0));

        // From this computer to the machine
        let y = card.y + 36.0;
        let (start, goal) = (LEFT + 38.0, LEFT + 206.0);
        let icon = |x: f32| Rect::new(x - 14.0, y - 14.0, 28.0, 28.0);
        let secondary = faded(theme.text_secondary, 1.0);
        canvas.icon('\u{E977}', icon(start - 24.0), Font::LargeIcon, secondary);
        canvas.icon('\u{E7F4}', icon(goal + 24.0), Font::LargeIcon, secondary);
        const DOTS: usize = 9;
        for i in 0..DOTS {
            let part = (i as f32 + 0.5) / DOTS as f32;
            // A wave runs along with the files.
            let wave = (part * 2.0 * PI - age * 5.0).sin() * 0.5 + 0.5;
            let is_moving = result.is_none() && !self.is_paused && is_animated;
            let light = if is_moving { 0.35 + 0.65 * wave } else { 0.5 };
            let centre = (start + (goal - start) * part, y + 10.0);
            canvas.circle(centre, 1.25, faded(theme.text_disabled, light));
        }
        // After the end, the files that are in the air still land.
        let flown = result.map_or(0.0, |(_, time)| time);
        let is_stopped = matches!(result, Some((End::Stopped, _)));
        for i in 0..FLYING {
            let time = age - i as f32 * FLIGHT / FLYING as f32;
            let part = (time / FLIGHT).fract();
            let is_new = part * FLIGHT < flown;
            if !is_animated || self.is_paused || is_stopped || time < 0.0 || is_new {
                continue;
            }
            let way = part * part * (3.0 - 2.0 * part);
            let size = (part * PI).sin().sqrt();
            let centre = (start + (goal - start) * way, y - (part * PI).sin() * 12.0 + 4.0);
            self.draw_sheet(canvas, theme, centre, size, &faded);
        }
        if let Some((end, time)) = result {
            let size = if is_animated { pop(time / 0.35).max(0.0) } else { 1.0 };
            let (sign, colour, text) = match end {
                End::Complete => ('\u{E73E}', theme.accent, theme.on_accent),
                End::Stopped => ('\u{E711}', theme.thumb, theme.text),
            };
            let centre = (goal + 34.0, y + 10.0);
            if end == End::Complete && is_animated && time < 0.6 {
                // A ring that spreads out
                let part = time / 0.6;
                let ring = Rect::new(centre.0, centre.1, 0.0, 0.0).grow(9.0 + 13.0 * ease(part));
                canvas.outline(ring, ring.width / 2.0, 2.0, faded(theme.accent, 1.0 - part));
            }
            canvas.circle(centre, 11.0 * size, faded(theme.flyout, 1.0));
            canvas.circle(centre, 9.0 * size, faded(colour, 1.0));
            if size > 0.6 {
                let area = Rect::new(centre.0 - 9.0, centre.1 - 9.0, 18.0, 18.0);
                canvas.icon(sign, area, Font::SmallIcon, faded(text, 1.0));
            }
        }

        let progress = &self.progress;
        let files = |count: u32| if count == 1 { "1 file".into() } else { format!("{count} files") };
        let (title, text) = match result {
            Some((End::Complete, _)) => {
                let text = match progress.count {
                    0 => "It is on the machine's desktop".into(),
                    count => format!("{} on the machine's desktop", files(count)),
                };
                ("Copied".into(), text)
            }
            Some((End::Stopped, _)) => {
                ("Copying was stopped".into(), "Files that were complete stay in the machine".into())
            }
            None if progress.name.is_empty() => ("Looking at the files...".into(), String::new()),
            None => (
                format!("Copying {}", progress.name),
                details(progress, self.speed.get(), self.is_paused),
            ),
        };
        let line = |y: f32, height: f32| at(Rect::new(LEFT, CARD.y + y, WIDTH, height));
        canvas.text(&title, line(66.0, 22.0), Font::Body, Align::Left, faded(theme.text, 1.0));
        canvas.text(&text, line(88.0, 18.0), Font::Caption, Align::Left, secondary);

        let bar = line(120.0, 4.0);
        canvas.fill(bar, 2.0, faded(theme.divider, 1.0));
        let filled = Rect { width: (bar.width * self.bar).clamp(4.0, bar.width), ..bar };
        let colour = if is_stopped { theme.text_disabled } else { theme.accent };
        canvas.fill(filled, 2.0, faded(colour, 1.0));
        if result.is_none() && !self.is_paused && is_animated {
            // A light runs along the bar.
            const LIGHT: f32 = 48.0;
            let start = bar.x - LIGHT + (age / 1.6).fract() * (filled.width + LIGHT);
            for i in 0..12 {
                let left = start + i as f32 * LIGHT / 12.0;
                let right = (left + LIGHT / 12.0).min(filled.right());
                let left = left.max(filled.x);
                if right > left {
                    let light = ((i as f32 + 0.5) / 12.0 * PI).sin() * 0.45;
                    let piece = Rect { x: left, width: right - left, ..bar };
                    canvas.fill(piece, 0.0, faded(0xFFFF_FFFF, light));
                }
            }
        }

        if self.end.is_none() {
            let stop = at(STOP);
            canvas.subtle(stop, STOP_LOOK.get(), theme);
            canvas.icon('\u{E711}', stop, Font::SmallIcon, secondary);
        }
    }

    /// Draws a small sheet of paper.
    fn draw_sheet(
        &self,
        canvas: &Canvas,
        theme: &Theme,
        (x, y): (f32, f32),
        size: f32,
        faded: &impl Fn(Colour, f32) -> Colour,
    ) {
        let (width, height) = (14.0 * size, 18.0 * size);
        let sheet = Rect::new(x - width / 2.0, y - height / 2.0, width, height);
        canvas.fill(sheet.grow(1.0), 2.5, faded(theme.flyout, size));
        canvas.fill(sheet, 2.0, faded(theme.accent, size));
        for (i, length) in [0.6, 0.6, 0.35].into_iter().enumerate() {
            let y = sheet.y + height * (0.28 + 0.2 * i as f32);
            let line = Rect::new(sheet.x + width * 0.2, y, width * length, 1.5 * size);
            canvas.fill(line, 0.0, faded(theme.on_accent, 0.75 * size));
        }
    }
}

fn set_stop_look(look: Look) {
    STOP_LOOK.set(look);
}

/// The place of a mouse message in the window
fn place_of(l: LPARAM) -> (i32, i32) {
    (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32)
}

/// Whether the mouse is on the button.
fn is_on_stop(window: HWND, (x, y): (i32, i32)) -> bool {
    let scale = 96.0 / unsafe { GetDpiForWindow(window) }.max(1) as f32;
    let place = (x as f32 * scale, y as f32 * scale);
    STOP.contains(place) && SHOWN.with_borrow(|shown| shown.as_ref().is_some_and(|it| it.end.is_none()))
}

extern "system" fn card_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_PAINT => {
            let theme = Theme::current();
            CANVAS.with_borrow_mut(|canvas| {
                fluent::paint(window, canvas, None, |canvas| {
                    SHOWN.with_borrow(|shown| {
                        if let Some(shown) = shown {
                            shown.draw(canvas, &theme);
                        }
                    });
                });
            });
        }
        WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
        WM_TIMER => {
            let goes_on = SHOWN.with_borrow_mut(|shown| {
                shown.as_mut().is_some_and(|shown| shown.advance(Instant::now()))
            });
            if goes_on {
                let _ = unsafe { InvalidateRect(window, None, false) };
            } else {
                hide();
            }
        }
        // Everything but the button belongs to the machine's screen below.
        WM_NCHITTEST => {
            let mut place = POINT { x: l.0 as i16 as i32, y: (l.0 >> 16) as i16 as i32 };
            let _ = unsafe { ScreenToClient(window, &mut place) };
            let hits = is_on_stop(window, (place.x, place.y));
            return LRESULT(if hits { HTCLIENT as isize } else { HTTRANSPARENT as isize });
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let is_pressed = STOP_LOOK.get() == Look::Pressed;
            set_stop_look(match is_on_stop(window, place_of(l)) {
                true if is_pressed => Look::Pressed,
                true => Look::Hovered,
                false => Look::Normal,
            });
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: window,
                dwHoverTime: 0,
            };
            let _ = unsafe { TrackMouseEvent(&mut track) };
        }
        WM_MOUSELEAVE => set_stop_look(Look::Normal),
        WM_LBUTTONDOWN if is_on_stop(window, place_of(l)) => set_stop_look(Look::Pressed),
        WM_LBUTTONUP => {
            if STOP_LOOK.replace(Look::Normal) == Look::Pressed
                && is_on_stop(window, place_of(l))
                && let (Some(stop), Ok(owner)) = (ON_STOP.get(), unsafe { GetWindow(window, GW_OWNER) })
            {
                stop(owner);
            }
        }
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(sent: u64) -> FilesProgress {
        FilesProgress { name: "a.txt".into(), sent, total: 100 << 20, done: 1, count: 3 }
    }

    #[test]
    fn details_are_easy_to_read() {
        let speed = Some(12.5 * 1048576.0);
        let text = details(&progress(50 << 20), speed, false);
        assert_eq!(text, "1 of 3 files  ·  12 MB/s  ·  4 seconds left");
        assert_eq!(details(&progress(0), None, false), "1 of 3 files  ·  100 MB");
        assert_eq!(details(&progress(0), speed, true), "1 of 3 files  ·  The machine is paused");
        assert_eq!([0.0, 2048.0, 1.5e9].map(size_text), ["0 KB", "2 KB", "1.4 GB"]);
        assert_eq!([0.2, 75.0, 300.0].map(time_text), ["1 second left", "1 minute left", "5 minutes left"]);
    }

    #[test]
    fn the_result_waits_for_the_first_file_and_goes_away() {
        let start = Instant::now();
        let mut shown = Shown {
            since: start,
            progress: progress(100 << 20),
            is_paused: false,
            speed: Speed { last: (start, 0), moved: start, value: None },
            bar: 0.0,
            last_frame: start,
            end: Some((End::Complete, None)),
        };
        let mut at = |time: f32| (shown.advance(start + Duration::from_secs_f32(time)), shown.result());
        assert_eq!(at(0.1), (true, None));
        assert!(matches!(at(1.0), (true, Some((End::Complete, _)))));
        assert!(at(2.0).0 && !at(4.0).0);
        assert!(shown.bar > 0.99 && shown.bar <= 1.0);
    }
}
