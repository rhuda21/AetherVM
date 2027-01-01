//! Draws in the style of Windows 11 (Fluent), in the user's colours. Windows offers its own
//! controls of that style only to programs that bring a large library along.
//!
//! All lengths are in units of 1/96 inch.

use std::cell::OnceCell;
use windows::Win32::Foundation::{BOOL, COLORREF, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{BeginPaint, CreateRectRgn, DeleteObject, EndPaint, PAINTSTRUCT};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{PCWSTR, Result, w};

/// Opacity, red, green and blue, as in 0xAARRGGBB.
pub type Colour = u32;

/// Corner radius of buttons and the like.
pub const RADIUS: f32 = 4.0;

/// The colours of Windows' own apps.
pub struct Theme {
    pub dark: bool,
    pub accent: Colour,
    pub on_accent: Colour,
    pub accent_disabled: Colour,
    pub on_accent_disabled: Colour,
    pub background: Colour,
    pub text: Colour,
    pub text_secondary: Colour,
    pub text_disabled: Colour,
    /// Behind the cards, to set them apart from a list of tabs
    pub layer: Colour,
    pub card: Colour,
    pub card_edge: Colour,
    pub control: Colour,
    pub control_hovered: Colour,
    pub control_pressed: Colour,
    pub control_edge: Colour,
    /// Buttons without a background of their own
    pub subtle_hovered: Colour,
    pub subtle_pressed: Colour,
    pub strong_edge: Colour,
    pub thumb: Colour,
    pub flyout: Colour,
    pub divider: Colour,
}

impl Theme {
    /// What the user has chosen in Windows' settings.
    pub fn current() -> Self {
        let mut light = [0; 4];
        let path = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
        let found = read_registry(path, w!("AppsUseLightTheme"), &mut light);
        let dark = found && light == [0; 4];

        // Eight colours of red, green, blue and an unused byte, from light to dark
        let mut palette = [0; 32];
        let path = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Accent");
        let shade = if dark { 1 } else { 4 };
        let accent = if read_registry(path, w!("AccentPalette"), &mut palette) {
            let [red, green, blue] = [0, 1, 2].map(|i| palette[shade * 4 + i]);
            u32::from_be_bytes([0xFF, red, green, blue])
        } else if dark {
            0xFF_4C_C2_FF
        } else {
            0xFF_00_67_C0
        };
        if dark { Self::dark(accent) } else { Self::light(accent) }
    }

    fn dark(accent: Colour) -> Self {
        Self {
            dark: true,
            accent,
            on_accent: 0xFF00_0000,
            accent_disabled: 0x28FF_FFFF,
            on_accent_disabled: 0x87FF_FFFF,
            background: 0xFF20_2020,
            text: 0xFFFF_FFFF,
            text_secondary: 0xC5FF_FFFF,
            text_disabled: 0x5DFF_FFFF,
            layer: 0x4C3A_3A3A,
            card: 0x0DFF_FFFF,
            card_edge: 0x1900_0000,
            control: 0x0FFF_FFFF,
            control_hovered: 0x15FF_FFFF,
            control_pressed: 0x08FF_FFFF,
            control_edge: 0x18FF_FFFF,
            subtle_hovered: 0x0FFF_FFFF,
            subtle_pressed: 0x0AFF_FFFF,
            strong_edge: 0x8BFF_FFFF,
            thumb: 0xFF45_4545,
            flyout: 0xFF2C_2C2C,
            divider: 0x15FF_FFFF,
        }
    }

    fn light(accent: Colour) -> Self {
        Self {
            dark: false,
            accent,
            on_accent: 0xFFFF_FFFF,
            accent_disabled: 0x3700_0000,
            on_accent_disabled: 0xFFFF_FFFF,
            background: 0xFFF3_F3F3,
            text: 0xE400_0000,
            text_secondary: 0x9E00_0000,
            text_disabled: 0x5C00_0000,
            layer: 0x80FF_FFFF,
            card: 0xB3FF_FFFF,
            card_edge: 0x0F00_0000,
            control: 0xB3FF_FFFF,
            control_hovered: 0x80F9_F9F9,
            control_pressed: 0x4DF9_F9F9,
            control_edge: 0x1F00_0000,
            subtle_hovered: 0x0A00_0000,
            subtle_pressed: 0x0600_0000,
            strong_edge: 0x7200_0000,
            thumb: 0xFFFF_FFFF,
            flyout: 0xFFFC_FCFC,
            divider: 0x1400_0000,
        }
    }
}

/// Reads a value of exactly this size. Returns whether it exists.
fn read_registry(path: PCWSTR, name: PCWSTR, value: &mut [u8]) -> bool {
    let mut size = value.len() as u32;
    let data = Some(value.as_mut_ptr().cast());
    let flags = RRF_RT_REG_DWORD | RRF_RT_REG_BINARY;
    let result = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, path, name, flags, None, data, Some(&mut size))
    };
    result.is_ok() && size as usize == value.len()
}

unsafe fn set_attribute<T>(window: HWND, attribute: DWMWINDOWATTRIBUTE, value: T) -> bool {
    let size = size_of::<T>() as u32;
    unsafe { DwmSetWindowAttribute(window, attribute, &value as *const _ as *const _, size).is_ok() }
}

/// Gives a window's title bar the theme's background, to look like one piece with a toolbar.
pub fn colour_title_bar(window: HWND) {
    let theme = Theme::current();
    let [_, red, green, blue] = theme.background.to_be_bytes();
    let background = COLORREF(u32::from_le_bytes([red, green, blue, 0]));
    unsafe {
        // Older versions of Windows know neither.
        set_attribute(window, DWMWA_USE_IMMERSIVE_DARK_MODE, BOOL::from(theme.dark));
        set_attribute(window, DWMWA_CAPTION_COLOR, background);
    }
}

/// Lets the desktop's picture tint the whole window (Mica). Returns whether Windows can do that;
/// the window then has to leave its background transparent.
pub fn use_mica(window: HWND) -> bool {
    let everything =
        MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
    unsafe {
        let dark = BOOL::from(Theme::current().dark);
        set_attribute(window, DWMWA_USE_IMMERSIVE_DARK_MODE, dark);
        set_attribute(window, DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_MAINWINDOW)
            && DwmExtendFrameIntoClientArea(window, &everything).is_ok()
    }
}

/// Lets what is behind a window without a frame shine through, wherever it is drawn transparent.
pub fn make_transparent(window: HWND) {
    unsafe {
        // Blurs an area without any size, which leaves the rest just transparent.
        let nothing = CreateRectRgn(0, 0, -1, -1);
        let blur = DWM_BLURBEHIND {
            dwFlags: DWM_BB_ENABLE | DWM_BB_BLURREGION,
            fEnable: true.into(),
            hRgnBlur: nothing,
            ..Default::default()
        };
        let _ = DwmEnableBlurBehindWindow(window, &blur);
        let _ = DeleteObject(nothing);
    }
}

#[derive(Clone, Copy)]
pub enum Font {
    Caption,
    Body,
    Title,
    SmallIcon,
    Icon,
    LargeIcon,
    /// The title of a dialog
    Subtitle,
}

#[derive(Clone, Copy)]
pub enum Align {
    Left,
    Centre,
    Right,
}

struct Tools {
    factory: ID2D1Factory,
    writer: IDWriteFactory,
    /// In the order of `Font`
    fonts: [IDWriteTextFormat; 7],
}

thread_local! {
    static TOOLS: OnceCell<Tools> = const { OnceCell::new() };
}

impl Tools {
    fn new() -> Result<Self> {
        unsafe {
            let factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let writer: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut installed = None;
            writer.GetSystemFontCollection(&mut installed, false)?;
            // The first of these that exists; the last ones are on every Windows 10.
            let pick = |names: &[PCWSTR]| {
                let exists = |name: &&PCWSTR| {
                    let (mut index, mut exists) = (0, BOOL::default());
                    installed.as_ref().is_some_and(|fonts| {
                        fonts.FindFamilyName(**name, &mut index, &mut exists).is_ok()
                            && exists.as_bool()
                    })
                };
                *names.iter().find(exists).unwrap_or(&names[names.len() - 1])
            };
            let text = pick(&[w!("Segoe UI Variable Text"), w!("Segoe UI Variable"), w!("Segoe UI")]);
            let display =
                pick(&[w!("Segoe UI Variable Display"), w!("Segoe UI Variable"), w!("Segoe UI")]);
            let icons = pick(&[w!("Segoe Fluent Icons"), w!("Segoe MDL2 Assets")]);
            let font = |family: PCWSTR, weight, size| {
                let format = writer.CreateTextFormat(
                    family,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!(""),
                )?;
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                // Text that is too long ends in dots.
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    ..Default::default()
                };
                format.SetTrimming(&trimming, &writer.CreateEllipsisTrimmingSign(&format)?)?;
                Result::Ok(format)
            };
            let (normal, strong) = (DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD);
            let fonts = [
                font(text, normal, 12.0)?,
                font(text, normal, 14.0)?,
                font(display, strong, 28.0)?,
                font(icons, normal, 12.0)?,
                font(icons, normal, 16.0)?,
                font(icons, normal, 20.0)?,
                font(display, strong, 20.0)?,
            ];
            Ok(Self { factory, writer, fonts })
        }
    }
}

impl Tools {
    /// Lets `work` use the tools of this thread.
    fn with<T>(work: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        TOOLS.with(|tools| {
            if tools.get().is_none() {
                let _ = tools.set(Self::new()?);
            }
            work(tools.get().unwrap())
        })
    }

    /// Arranges a text in as many lines as it needs.
    fn lines(&self, text: &str, font: Font, width: f32) -> Result<IDWriteTextLayout> {
        const NO_LIMIT: f32 = 1e5;
        let text: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let font = &self.fonts[font as usize];
            let layout = self.writer.CreateTextLayout(&text, font, width, NO_LIMIT)?;
            layout.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
            // With dots at the end, long paths would not be split.
            layout.SetTrimming(&DWRITE_TRIMMING::default(), None)?;
            layout.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            layout.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
            Ok(layout)
        }
    }
}

/// How high a text of several lines is.
pub fn measure(text: &str, font: Font, width: f32) -> Result<f32> {
    let mut size = DWRITE_TEXT_METRICS::default();
    Tools::with(|tools| unsafe { tools.lines(text, font, width)?.GetMetrics(&mut size) })?;
    Ok(size.height.ceil())
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self { x, y, width, height }
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    pub fn contains(self, (x, y): (f32, f32)) -> bool {
        (self.x..self.right()).contains(&x) && (self.y..self.bottom()).contains(&y)
    }

    /// Moves every edge outwards, or inwards if negative.
    pub fn grow(self, by: f32) -> Self {
        Self::new(self.x - by, self.y - by, self.width + 2.0 * by, self.height + 2.0 * by)
    }
}

/// The state of a button.
#[derive(Clone, Copy, PartialEq)]
pub enum Look {
    Normal,
    Hovered,
    Pressed,
    Disabled,
}

/// A window's contents.
pub struct Canvas {
    target: ID2D1HwndRenderTarget,
    brush: ID2D1SolidColorBrush,
}

impl Canvas {
    fn new(window: HWND, transparent: bool) -> Result<Self> {
        let alpha =
            if transparent { D2D1_ALPHA_MODE_PREMULTIPLIED } else { D2D1_ALPHA_MODE_IGNORE };
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: alpha },
            ..Default::default()
        };
        let place = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd: window,
            // What is animated over the machine's screen must not hold up its keyboard and mouse.
            presentOptions: if transparent {
                D2D1_PRESENT_OPTIONS_IMMEDIATELY
            } else {
                D2D1_PRESENT_OPTIONS_NONE
            },
            ..Default::default()
        };
        Tools::with(|tools| unsafe {
            let target = tools.factory.CreateHwndRenderTarget(&properties, &place)?;
            // The usual smoothing with coloured edges needs to know the background.
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = target.CreateSolidColorBrush(&to_d2d(0), None)?;
            Ok(Self { target, brush })
        })
    }

    fn brush(&self, colour: Colour) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&to_d2d(colour)) };
        &self.brush
    }

    pub fn fill(&self, area: Rect, radius: f32, colour: Colour) {
        unsafe { self.target.FillRoundedRectangle(&rounded(area, radius), self.brush(colour)) };
    }

    /// Draws a line of this width just inside the area's edge.
    pub fn outline(&self, area: Rect, radius: f32, width: f32, colour: Colour) {
        let area = rounded(area.grow(-width / 2.0), radius);
        unsafe { self.target.DrawRoundedRectangle(&area, self.brush(colour), width, None) };
    }

    pub fn circle(&self, (x, y): (f32, f32), radius: f32, colour: Colour) {
        let centre = D2D_POINT_2F { x, y };
        let ellipse = D2D1_ELLIPSE { point: centre, radiusX: radius, radiusY: radius };
        unsafe { self.target.FillEllipse(&ellipse, self.brush(colour)) };
    }

    /// Writes one line in the middle of the area's height.
    pub fn text(&self, text: &str, area: Rect, font: Font, align: Align, colour: Colour) {
        let text: Vec<u16> = text.encode_utf16().collect();
        let align = match align {
            Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
            Align::Centre => DWRITE_TEXT_ALIGNMENT_CENTER,
            Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
        };
        TOOLS.with(|tools| unsafe {
            let Some(tools) = tools.get() else { return };
            let font = &tools.fonts[font as usize];
            let _ = font.SetTextAlignment(align);
            self.target.DrawText(
                &text,
                font,
                &to_rect(area),
                self.brush(colour),
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        });
    }

    /// Writes a text of several lines from the top of the area. See `measure`.
    pub fn paragraphs(&self, text: &str, area: Rect, font: Font, colour: Colour) {
        let _ = Tools::with(|tools| unsafe {
            let lines = tools.lines(text, font, area.width)?;
            let corner = D2D_POINT_2F { x: area.x, y: area.y };
            let options = D2D1_DRAW_TEXT_OPTIONS_NONE;
            self.target.DrawTextLayout(corner, &lines, self.brush(colour), options);
            Ok(())
        });
    }

    /// Draws a square picture with premultiplied opacity, made to fit the area.
    pub fn picture(&self, pixels: &[u8], length: u32, area: Rect) {
        if pixels.len() != (length * length * 4) as usize {
            return;
        }
        let format = D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        };
        let properties = D2D1_BITMAP_PROPERTIES { pixelFormat: format, dpiX: 96.0, dpiY: 96.0 };
        let size = D2D_SIZE_U { width: length, height: length };
        let mode = D2D1_BITMAP_INTERPOLATION_MODE_LINEAR;
        unsafe {
            let data = Some(pixels.as_ptr().cast());
            if let Ok(picture) = self.target.CreateBitmap(size, data, length * 4, &properties) {
                self.target.DrawBitmap(&picture, Some(&to_rect(area)), 1.0, mode, None);
            }
        }
    }

    pub fn icon(&self, icon: char, area: Rect, font: Font, colour: Colour) {
        self.text(icon.encode_utf8(&mut [0; 4]), area, font, Align::Centre, colour);
    }

    /// Draws a button. The `main` one of a window or card has the accent colour.
    pub fn button(&self, area: Rect, text: &str, main: bool, look: Look, theme: &Theme) {
        let accent = |opacity: u32| theme.accent & 0x00FF_FFFF | opacity << 24;
        let (fill, colour) = match (main, look) {
            (true, Look::Normal) => (accent(0xFF), theme.on_accent),
            (true, Look::Hovered) => (accent(0xE6), theme.on_accent),
            (true, Look::Pressed) => (accent(0xCC), theme.on_accent),
            (true, Look::Disabled) => (theme.accent_disabled, theme.on_accent_disabled),
            (false, Look::Normal) => (theme.control, theme.text),
            (false, Look::Hovered) => (theme.control_hovered, theme.text),
            (false, Look::Pressed) => (theme.control_pressed, theme.text_secondary),
            (false, Look::Disabled) => (theme.control_pressed, theme.text_disabled),
        };
        self.fill(area, RADIUS, fill);
        if !main {
            self.outline(area, RADIUS, 1.0, theme.control_edge);
        }
        self.text(text, area, Font::Body, Align::Centre, colour);
    }

    /// Draws the background of a button or line that only shows itself under the mouse.
    pub fn subtle(&self, area: Rect, look: Look, theme: &Theme) {
        match look {
            Look::Hovered => self.fill(area, RADIUS, theme.subtle_hovered),
            Look::Pressed => self.fill(area, RADIUS, theme.subtle_pressed),
            Look::Normal | Look::Disabled => {}
        }
    }

    /// Draws a line of a list of sections or tabs.
    pub fn tab(&self, area: Rect, icon: char, title: &str, chosen: bool, look: Look, theme: &Theme) {
        let look = if chosen && look != Look::Pressed { Look::Hovered } else { look };
        self.subtle(area, look, theme);
        if chosen {
            self.mark(area, theme);
        }
        self.icon(icon, Rect { width: 44.0, ..area }, Font::Icon, theme.text);
        let text = Rect { x: area.x + 44.0, width: area.width - 48.0, ..area };
        self.text(title, text, Font::Body, Align::Left, theme.text);
    }

    /// Marks the chosen line of a list.
    pub fn mark(&self, area: Rect, theme: &Theme) {
        let mark = Rect::new(area.x, area.y + (area.height - 16.0) / 2.0, 3.0, 16.0);
        self.fill(mark, 1.5, theme.accent);
    }

    /// Draws a line of an open list or menu.
    pub fn list_line(
        &self,
        area: Rect,
        text: &str,
        chosen: bool,
        focused: bool,
        look: Look,
        theme: &Theme,
    ) {
        let look = if chosen && look != Look::Pressed { Look::Hovered } else { look };
        self.subtle(area, look, theme);
        if chosen {
            self.mark(area, theme);
        }
        if focused {
            self.outline(area, RADIUS, 2.0, theme.text);
        }
        let text_area = Rect { x: area.x + 11.0, width: area.width - 16.0, ..area };
        self.text(text, text_area, Font::Body, Align::Left, theme.text);
    }

    /// Draws a box that opens a list, with what is chosen.
    pub fn drop_down(&self, area: Rect, text: &str, look: Look, theme: &Theme) {
        let (fill, colour) = match look {
            Look::Normal => (theme.control, theme.text),
            Look::Hovered => (theme.control_hovered, theme.text),
            Look::Pressed => (theme.control_pressed, theme.text_secondary),
            Look::Disabled => (theme.control_pressed, theme.text_disabled),
        };
        self.fill(area, RADIUS, fill);
        self.outline(area, RADIUS, 1.0, theme.control_edge);
        let text_area = Rect { x: area.x + 11.0, width: area.width - 40.0, ..area };
        self.text(text, text_area, Font::Body, Align::Left, colour);
        let arrow = Rect { x: area.right() - 32.0, width: 32.0, ..area };
        let colour = if look == Look::Disabled { colour } else { theme.text_secondary };
        self.icon('\u{E70D}', arrow, Font::SmallIcon, colour);
    }

    /// Draws a switch, with its state in words to its left.
    pub fn switch(&self, area: Rect, on: bool, look: Look, theme: &Theme) {
        let enabled = look != Look::Disabled;
        let pick = |usual, disabled| if enabled { usual } else { disabled };
        let radius = area.height / 2.0;
        let (text, x, colour) = if on {
            self.fill(area, radius, pick(theme.accent, theme.accent_disabled));
            ("On", area.right() - 10.0, pick(theme.on_accent, theme.on_accent_disabled))
        } else {
            self.fill(area, radius, theme.control);
            self.outline(area, radius - 0.5, 1.0, pick(theme.strong_edge, theme.text_disabled));
            ("Off", area.x + 10.0, pick(theme.text_secondary, theme.text_disabled))
        };
        let knob = if matches!(look, Look::Hovered | Look::Pressed) { 7.0 } else { 6.0 };
        self.circle((x, area.y + radius), knob, colour);
        let label = Rect { x: area.x - 52.0, width: 40.0, ..area };
        let colour = pick(theme.text, theme.text_disabled);
        self.text(text, label, Font::Body, Align::Right, colour);
    }

    /// Draws the background of a list or menu that is over everything else.
    pub fn flyout(&self, area: Rect, theme: &Theme) {
        // A soft shadow
        for i in 1..=8 {
            let shadow = area.grow(i as f32);
            let shadow = Rect { y: shadow.y + 3.0, ..shadow };
            self.fill(shadow, 8.0 + i as f32, 0x0800_0000);
        }
        self.fill(area, 8.0, theme.flyout);
        self.outline(area, 8.0, 1.0, theme.control_edge);
    }
}

/// The size of a window's inside
pub fn size_of_window(window: HWND) -> (f32, f32) {
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut client) };
    let scale = 96.0 / unsafe { GetDpiForWindow(window) }.max(1) as f32;
    (client.right as f32 * scale, client.bottom as f32 * scale)
}

/// Answers WM_PAINT. `canvas` is kept from one time to the next. Without a `background` the window
/// is transparent.
pub fn paint(
    window: HWND,
    canvas: &mut Option<Canvas>,
    background: Option<Colour>,
    draw: impl FnOnce(&Canvas),
) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        BeginPaint(window, &mut paint);
        let result = (|| {
            if canvas.is_none() {
                *canvas = Some(Canvas::new(window, background.is_none())?);
            }
            let surface = canvas.as_ref().unwrap();
            let mut client = RECT::default();
            GetClientRect(window, &mut client)?;
            let dpi = GetDpiForWindow(window) as f32;
            let size = D2D_SIZE_U { width: client.right as u32, height: client.bottom as u32 };
            surface.target.Resize(&size)?;
            surface.target.SetDpi(dpi, dpi);
            surface.target.BeginDraw();
            surface.target.Clear(Some(&to_d2d(background.unwrap_or(0))));
            draw(surface);
            surface.target.EndDraw(None, None)
        })();
        let _ = EndPaint(window, &paint);
        if let Err(e) = result {
            // The GPU was reset, for example. The next time starts afresh.
            *canvas = None;
            eprintln!("[AetherVM] Cannot draw a window: {e}");
        }
    }
}

fn to_d2d(colour: Colour) -> D2D1_COLOR_F {
    let [a, r, g, b] = colour.to_be_bytes().map(|part| part as f32 / 255.0);
    D2D1_COLOR_F { r, g, b, a }
}

fn to_rect(area: Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: area.x, top: area.y, right: area.right(), bottom: area.bottom() }
}

fn rounded(area: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: to_rect(area), radiusX: radius, radiusY: radius }
}
