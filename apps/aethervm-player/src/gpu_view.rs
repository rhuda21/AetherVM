//! Shows the GPU's pictures in a window, turned the way Android holds its screen.
//!
//! The renderer can only draw upright into a window. So it draws into a hidden one, and Windows
//! composes that one's contents, turned, into the visible window. All of that stays on the GPU.

use crate::rotation::Rotation;
use aethervm_core::devices::virtio_gpu::{CardScreen, GpuScreen};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{BOOL, COLORREF, E_FAIL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{IUnknown, Interface, Result, w};

/// A part of the visible window, in pixels.
#[derive(Clone, Copy)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub struct GpuView {
    screen: GpuScreen,
    /// The window the renderer draws into
    hidden: HWND,
    device: IDCompositionDesktopDevice,
    visual: IDCompositionVisual2,
    /// The size of the renderer's pictures, and of the part to show
    crop: ((u32, u32), (u32, u32)),
    /// Dropping it would end the display.
    target: IDCompositionTarget,
}

impl GpuView {
    /// Shows `screen` in `window`, which must belong to the calling thread.
    pub fn new(window: HWND, screen: GpuScreen, area: Area, rotation: Rotation) -> Result<Self> {
        unsafe {
            let hidden = create_hidden_window()?;
            let device: IDCompositionDesktopDevice =
                DCompositionCreateDevice2(None::<&IUnknown>)?;
            let target = device.CreateTargetForHwnd(window, true)?;
            let visual = device.CreateVisual()?;
            visual.SetContent(&device.CreateSurfaceFromHwnd(hidden)?)?;
            // Turning by right angles needs no smoothing.
            visual.SetBitmapInterpolationMode(
                DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            )?;
            let crop = ((1, 1), (1, 1));
            let view = Self { screen, hidden, device, visual, crop, target };
            view.place(area, rotation)?;
            if GetWindow(hidden, GW_CHILD).is_err() {
                return Err(E_FAIL.into()); // The renderer refused.
            }
            Ok(view)
        }
    }

    /// Shows only the top left part of the pictures, once `place` is called.
    pub fn crop(&mut self, picture: (u32, u32), visible: (u32, u32)) {
        self.crop = (picture, visible);
    }

    /// Moves the picture to `area`.
    pub fn place(&self, area: Area, rotation: Rotation) -> Result<()> {
        let (width, height) = rotation.turn_size((area.width, area.height));
        // Where the hidden window's corner and axes end up
        let (right, bottom) = (area.width as f32, area.height as f32);
        let [m11, m12, m21, m22, x, y] = match rotation {
            Rotation::None => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            Rotation::Quarter => [0.0, -1.0, 1.0, 0.0, 0.0, bottom],
            Rotation::Half => [-1.0, 0.0, 0.0, -1.0, right, bottom],
            Rotation::ThreeQuarters => [0.0, 1.0, -1.0, 0.0, right, 0.0],
        };
        let transform = Matrix3x2 {
            M11: m11,
            M12: m12,
            M21: m21,
            M22: m22,
            M31: x + area.x as f32,
            M32: y + area.y as f32,
        };
        unsafe {
            let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
            SetWindowPos(self.hidden, None, 0, 0, width, height, flags)?;
            // The hidden window cuts off what does not fit.
            let (picture, visible) = self.crop;
            let whole = |length: i32, picture: u32, visible: u32| {
                (length as i64 * picture as i64 / visible as i64) as i32
            };
            let whole_width = whole(width, picture.0, visible.0);
            let whole_height = whole(height, picture.1, visible.1);
            self.screen.place(self.hidden.0, 0, 0, whole_width, whole_height);
            self.visual.SetTransform2(&transform)?;
            self.target.SetRoot(&self.visual)?;
            self.device.cast::<IDCompositionDevice2>()?.Commit()
        }
    }

    /// Uncovers the window until `place` is called.
    pub fn hide(&self) -> Result<()> {
        unsafe {
            self.target.SetRoot(None)?;
            self.device.cast::<IDCompositionDevice2>()?.Commit()
        }
    }
}

/// Shows the pictures of VMware's graphics card, straight from the host's.
pub struct CardView {
    screen: CardScreen,
    device: IDCompositionDesktopDevice,
    visual: IDCompositionVisual2,
    target: IDCompositionTarget,
}

impl CardView {
    /// Prepares to show `screen` in `window`, which must belong to the calling thread.
    pub fn new(window: HWND, screen: CardScreen) -> Result<Self> {
        unsafe {
            let device: IDCompositionDesktopDevice =
                DCompositionCreateDevice2(None::<&IUnknown>)?;
            let target = device.CreateTargetForHwnd(window, true)?;
            let visual = device.CreateVisual()?;
            visual.SetContent(&screen.content())?;
            Ok(Self { screen, device, visual, target })
        }
    }

    /// Shows the pictures, which have this size, in `area`.
    pub fn show(&self, area: Area, size: (u32, u32)) -> Result<()> {
        let is_scaled = (area.width as u32, area.height as u32) != size;
        let transform = Matrix3x2 {
            M11: area.width as f32 / size.0 as f32,
            M12: 0.0,
            M21: 0.0,
            M22: area.height as f32 / size.1 as f32,
            M31: area.x as f32,
            M32: area.y as f32,
        };
        unsafe {
            self.visual.SetBitmapInterpolationMode(if is_scaled {
                DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR
            } else {
                DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
            })?;
            self.visual.SetTransform2(&transform)?;
            self.target.SetRoot(&self.visual)?;
            self.commit()
        }
    }

    /// Uncovers the window.
    pub fn hide(&self) -> Result<()> {
        unsafe { self.target.SetRoot(None)? };
        self.commit()
    }

    fn commit(&self) -> Result<()> {
        unsafe { self.device.cast::<IDCompositionDevice2>()?.Commit() }
    }

    /// The size and pixels of what is shown
    pub fn copy(&self) -> Option<((u32, u32), Vec<u8>)> {
        self.screen.copy()
    }
}

unsafe fn create_hidden_window() -> Result<HWND> {
    extern "system" fn proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, message, w, l) }
    }
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("AetherVM screen"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            // Windows only composes the contents of layered windows elsewhere.
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            w!("AetherVM screen"),
            w!(""),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            1,
            1,
            None,
            None,
            instance,
            None,
        )?;
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
        let cloak = BOOL::from(true);
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            &cloak as *const _ as *const _,
            size_of::<BOOL>() as u32,
        )?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(hwnd)
    }
}
