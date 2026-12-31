//! The host's graphics card, reached through Direct3D 9, and what it can do in the words of the
//! guest's drivers.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr::null_mut;
use windows::core::Result;
use windows::Win32::Foundation::{E_FAIL, RECT};
use windows::Win32::Graphics::Direct3D9::*;
use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

/// How pixels of a kind are stored
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub kind: D3DFORMAT,
    /// How many pixels wide and high the smallest part is that is stored together
    pub block: usize,
    /// How many bytes that part takes
    pub bytes: usize,
    pub is_depth: bool,
}

const fn four(name: &[u8; 4]) -> D3DFORMAT {
    D3DFORMAT(u32::from_le_bytes(*name))
}

/// Not pixels, but any bytes
pub const BUFFER: u32 = 37;
/// The guest's number, the host's, the size of a block and its bytes, and the number of the entry
/// that tells the guest what can be done with it, if there is one
const FORMATS: [(u32, D3DFORMAT, usize, usize, usize); 39] = [
    (1, D3DFMT_X8R8G8B8, 1, 4, 32),
    (2, D3DFMT_A8R8G8B8, 1, 4, 33),
    (3, D3DFMT_R5G6B5, 1, 2, 38),
    (4, D3DFMT_X1R5G5B5, 1, 2, 35),
    (5, D3DFMT_A1R5G5B5, 1, 2, 36),
    (6, D3DFMT_A4R4G4B4, 1, 2, 37),
    (8, D3DFMT_D16, 1, 2, 43),
    (9, D3DFMT_D24S8, 1, 4, 44),
    (11, D3DFMT_L8, 1, 1, 42),
    (12, D3DFMT_A4L4, 1, 1, usize::MAX),
    (13, D3DFMT_L16, 1, 2, 39),
    (14, D3DFMT_A8L8, 1, 2, 40),
    (15, D3DFMT_DXT1, 4, 8, 46),
    (16, D3DFMT_DXT2, 4, 16, 47),
    (17, D3DFMT_DXT3, 4, 16, 48),
    (18, D3DFMT_DXT4, 4, 16, 49),
    (19, D3DFMT_DXT5, 4, 16, 50),
    (20, D3DFMT_V8U8, 1, 2, 53),
    (22, D3DFMT_X8L8V8U8, 1, 4, 51),
    (24, D3DFMT_A16B16G16R16F, 1, 8, 60),
    (25, D3DFMT_A32B32G32R32F, 1, 16, 61),
    (26, D3DFMT_A2R10G10B10, 1, 4, 34),
    (27, D3DFMT_V8U8, 1, 2, 53),
    (28, D3DFMT_Q8W8V8U8, 1, 4, 54),
    (29, D3DFMT_CxV8U8, 1, 2, 55),
    (30, D3DFMT_X8L8V8U8, 1, 4, 51),
    (31, D3DFMT_A2W10V10U10, 1, 4, 52),
    (32, D3DFMT_A8, 1, 1, 41),
    (33, D3DFMT_R16F, 1, 2, 56),
    (34, D3DFMT_R32F, 1, 4, 57),
    (35, D3DFMT_G16R16F, 1, 4, 58),
    (36, D3DFMT_G32R32F, 1, 8, 59),
    (38, D3DFMT_D24X8, 1, 4, 45),
    (39, D3DFMT_V16U16, 1, 4, 65),
    (40, D3DFMT_G16R16, 1, 4, 66),
    (41, D3DFMT_A16B16G16R16, 1, 8, 67),
    (118, four(b"DF16"), 1, 2, 79),
    (119, four(b"DF24"), 1, 4, 80),
    (120, four(b"INTZ"), 1, 4, 81),
];
const DEPTH_FORMATS: [u32; 6] = [8, 9, 38, 118, 119, 120];

impl Format {
    /// What the guest means by a number. Vertices and the like have single bytes.
    pub fn of(number: u32) -> Option<Self> {
        if number == BUFFER {
            return Some(Self { kind: D3DFMT_UNKNOWN, block: 1, bytes: 1, is_depth: false });
        }
        let &(_, kind, block, bytes, _) = FORMATS.iter().find(|format| format.0 == number)?;
        Some(Self { kind, block, bytes, is_depth: DEPTH_FORMATS.contains(&number) })
    }

    pub fn is_buffer(&self) -> bool {
        self.kind == D3DFMT_UNKNOWN
    }

    pub fn has_stencil(&self) -> bool {
        [D3DFMT_D24S8, four(b"INTZ")].contains(&self.kind)
    }
}

const ADAPTER: u32 = D3DADAPTER_DEFAULT;

fn can(d3d: &IDirect3D9Ex, usage: i32, kind: D3DRESOURCETYPE, format: D3DFORMAT) -> bool {
    let (real, screen) = (D3DDEVTYPE_HAL, D3DFMT_X8R8G8B8);
    // It succeeds with another number if only making smaller copies of itself fails.
    unsafe { d3d.CheckDeviceFormat(ADAPTER, real, screen, usage as u32, kind, format) }.is_ok()
}

/// What can be done with pictures of a kind.
fn format_abilities(d3d: &IDirect3D9Ex, format: D3DFORMAT) -> u32 {
    let is = |usage: i32| can(d3d, usage, D3DRTYPE_TEXTURE, format);
    let mut abilities = 0;
    let mut add = |is_there: bool, bits: u32| {
        if is_there {
            abilities |= bits;
        }
    };
    let is_texture = is(0);
    let is_target = is(D3DUSAGE_RENDERTARGET);
    add(is_texture, 1 << 0 | 1 << 14);
    add(can(d3d, 0, D3DRTYPE_VOLUMETEXTURE, format), 1 << 1);
    add(can(d3d, 0, D3DRTYPE_CUBETEXTURE, format), 1 << 2);
    add(is_target, 1 << 3 | 1 << 4 | 1 << 8);
    add(is(D3DUSAGE_DEPTHSTENCIL), 1 << 6 | 1 << 7);
    // Windows Vista uses no 3D at all if a format with transparency claims to be for screens.
    let is_for_screens = [D3DFMT_X8R8G8B8, D3DFMT_R5G6B5].contains(&format);
    add(is_for_screens, 1 << 10 | 1 << 11);
    add(is_texture && is(D3DUSAGE_QUERY_SRGBREAD), 1 << 15);
    add(is_texture && !is(D3DUSAGE_QUERY_FILTER), 1 << 18);
    add(is_target && is(D3DUSAGE_QUERY_SRGBWRITE), 1 << 20);
    let blends = is(D3DUSAGE_RENDERTARGET | D3DUSAGE_QUERY_POSTPIXELSHADER_BLENDING);
    add(is_target && !blends, 1 << 21);
    abilities
}

/// What can be done with each kind of pixels, the way that cards for DirectX 10 tell it
pub fn newer_abilities() -> Result<Vec<(u32, u32)>> {
    let d3d = unsafe { Direct3DCreate9Ex(D3D_SDK_VERSION) }?;
    let abilities = |format: D3DFORMAT| {
        let is = |usage: i32| can(&d3d, usage, D3DRTYPE_TEXTURE, format);
        let blends = D3DUSAGE_RENDERTARGET | D3DUSAGE_QUERY_POSTPIXELSHADER_BLENDING;
        let bits = [
            (is(0), 1 << 0 | 1 << 1),
            (is(D3DUSAGE_RENDERTARGET), 1 << 2),
            (is(D3DUSAGE_DEPTHSTENCIL), 1 << 3),
            (is(blends), 1 << 4),
            (is(D3DUSAGE_QUERY_WRAPANDMIP), 1 << 5),
            // DirectX 9 has no lists of pictures but cubes.
            (can(&d3d, 0, D3DRTYPE_CUBETEXTURE, format), 1 << 6),
            (can(&d3d, 0, D3DRTYPE_VOLUMETEXTURE, format), 1 << 7),
        ];
        bits.iter().filter(|bit| bit.0).fold(0, |all, bit| all | bit.1)
    };
    Ok(FORMATS.iter().map(|format| (format.0, abilities(format.1))).collect())
}

const ENTRY_COUNT: usize = 92;
/// Tells the guest that what follows are numbered abilities
const RECORD_KIND: u32 = 0x100;

/// Lists what the host's graphics card can do, the way the guest finds it in the ring's memory.
/// Fails if that is too little.
pub fn abilities() -> Result<Vec<u32>> {
    let d3d = unsafe { Direct3DCreate9Ex(D3D_SDK_VERSION) }?;
    let mut caps = D3DCAPS9::default();
    unsafe { d3d.GetDeviceCaps(ADAPTER, D3DDEVTYPE_HAL, &mut caps) }?;
    const SHADERS_3: u32 = 0x300;
    if caps.VertexShaderVersion & 0xFFFF < SHADERS_3 || caps.PixelShaderVersion & 0xFFFF < SHADERS_3
    {
        return Err(E_FAIL.into());
    }
    let mut entries = [0; ENTRY_COUNT];
    const VERTEX_SHADERS_3: u32 = 7;
    const PIXEL_SHADERS_3: u32 = 13;
    let targets = caps.NumSimultaneousRTs.min(super::TARGETS as u32);
    for (entry, val) in [
        (0, 1), // 3D
        (1, caps.MaxActiveLights.min(8)),
        (2, caps.MaxSimultaneousTextures.min(8)),
        (3, caps.MaxUserClipPlanes.min(super::CLIP_PLANES as u32)),
        (4, VERTEX_SHADERS_3),
        (5, 1),
        (6, PIXEL_SHADERS_3),
        (7, 1),
        (8, targets),
        (9, 1),
        (10, 1),
        (11, 4),
        (12, 1),
        (13, 1),
        (14, 1),
        (15, 1), // Counting visible pixels
        (16, 1),
        (17, caps.MaxPointSize.to_bits()),
        (18, super::SAMPLERS as u32),
        (19, caps.MaxTextureWidth),
        (20, caps.MaxTextureHeight),
        (21, caps.MaxVolumeExtent),
        (22, caps.MaxTextureRepeat),
        (23, caps.MaxTextureAspectRatio),
        (24, caps.MaxAnisotropy),
        (25, caps.MaxPrimitiveCount),
        (26, caps.MaxVertexIndex),
        (27, caps.MaxVertexShader30InstructionSlots),
        (28, caps.MaxPixelShader30InstructionSlots),
        (29, 32),
        (30, 32),
        (31, (1 << 26) - 1),
        (64, targets),
        (77, super::MOST_CONTEXTS as u32),
        (78, super::MOST_SURFACES as u32),
        (89, 1f32.to_bits()),
        (90, 1f32.to_bits()),
    ] {
        entries[entry] = val;
    }
    for (_, format, _, _, entry) in FORMATS {
        if let Some(place) = entries.get_mut(entry) {
            *place = format_abilities(&d3d, format);
        }
    }
    let mut record = vec![2 + 2 * ENTRY_COUNT as u32, RECORD_KIND];
    record.extend(entries.iter().enumerate().flat_map(|(i, &val)| [i as u32, val]));
    record.push(0); // Nothing follows
    Ok(record)
}

/// A place in the host's memory that the graphics card copies from or to
type Spare = ((D3DFORMAT, u32, u32), IDirect3DSurface9);

pub struct Device {
    d3d: IDirect3D9Ex,
    pub device: IDirect3DDevice9Ex,
    in_scene: Cell<bool>,
    spares: RefCell<Vec<Spare>>,
    targets: RefCell<Vec<Spare>>,
    renderable: RefCell<HashMap<(u32, bool), bool>>,
}

impl Device {
    pub fn new() -> Result<Self> {
        let d3d = unsafe { Direct3DCreate9Ex(D3D_SDK_VERSION) }?;
        let window = unsafe { GetDesktopWindow() };
        // Nothing is ever shown through it.
        let mut present = D3DPRESENT_PARAMETERS {
            BackBufferWidth: 1,
            BackBufferHeight: 1,
            BackBufferFormat: D3DFMT_X8R8G8B8,
            BackBufferCount: 1,
            SwapEffect: D3DSWAPEFFECT_DISCARD,
            hDeviceWindow: window,
            Windowed: true.into(),
            ..Default::default()
        };
        let behavior = D3DCREATE_HARDWARE_VERTEXPROCESSING
            | D3DCREATE_MULTITHREADED
            | D3DCREATE_FPU_PRESERVE
            | D3DCREATE_NOWINDOWCHANGES;
        let mut device = None;
        unsafe {
            d3d.CreateDeviceEx(
                ADAPTER,
                D3DDEVTYPE_HAL,
                window,
                behavior as u32,
                &mut present,
                null_mut(),
                &mut device,
            )
        }?;
        Ok(Self {
            d3d,
            device: device.ok_or(E_FAIL)?,
            in_scene: Cell::new(false),
            spares: RefCell::default(),
            targets: RefCell::default(),
            renderable: RefCell::default(),
        })
    }

    /// Drawing has to happen in a scene, and some copying outside of it.
    pub fn set_scene(&self, wanted: bool) {
        if self.in_scene.replace(wanted) != wanted {
            let done = match wanted {
                true => unsafe { self.device.BeginScene() },
                false => unsafe { self.device.EndScene() },
            };
            self.in_scene.set(wanted == done.is_ok());
        }
    }

    /// Whether the graphics card can draw into a picture of this kind.
    pub fn can_render(&self, format: D3DFORMAT, is_cube: bool) -> bool {
        *self.renderable.borrow_mut().entry((format.0, is_cube)).or_insert_with(|| {
            let kind = if is_cube { D3DRTYPE_CUBETEXTURE } else { D3DRTYPE_TEXTURE };
            can(&self.d3d, D3DUSAGE_RENDERTARGET, kind, format)
        })
    }

    /// Takes something from a list of what was used last, or makes it.
    fn reuse(
        list: &RefCell<Vec<Spare>>,
        key: (D3DFORMAT, u32, u32),
        make: impl FnOnce(*mut Option<IDirect3DSurface9>) -> Result<()>,
    ) -> Result<IDirect3DSurface9> {
        const MOST: usize = 12;
        /// Copying from one of them goes on for a while, so there are several alike.
        const ALIKE: usize = 3;
        let mut list = list.borrow_mut();
        let alike = list.iter().filter(|spare| spare.0 == key).count();
        if alike == ALIKE {
            let oldest = list.iter().position(|spare| spare.0 == key).unwrap_or(0);
            let spare = list.remove(oldest);
            list.push(spare.clone());
            return Ok(spare.1);
        }
        let mut surface = None;
        make(&mut surface)?;
        let surface: IDirect3DSurface9 = surface.ok_or(E_FAIL)?;
        if list.len() == MOST {
            list.remove(0);
        }
        list.push((key, surface.clone()));
        Ok(surface)
    }

    /// Gives a picture in the host's memory.
    pub fn spare(&self, format: D3DFORMAT, width: u32, height: u32) -> Result<IDirect3DSurface9> {
        Self::reuse(&self.spares, (format, width, height), |surface| unsafe {
            let place = D3DPOOL_SYSTEMMEM;
            self.device.CreateOffscreenPlainSurface(width, height, format, place, surface, null_mut())
        })
    }

    /// Gives a picture to draw into.
    pub fn target(&self, format: D3DFORMAT, width: u32, height: u32) -> Result<IDirect3DSurface9> {
        Self::reuse(&self.targets, (format, width, height), |surface| unsafe {
            let samples = D3DMULTISAMPLE_NONE;
            self.device
                .CreateRenderTarget(width, height, format, samples, 0, false, surface, null_mut())
        })
    }

    /// Reads all of a picture that the graphics card has drawn, and has `take` see its bytes and how
    /// many there are for each line.
    pub fn read_back(&self, from: &IDirect3DSurface9, take: impl FnOnce(&[u8], usize)) -> Result<()> {
        let mut about = D3DSURFACE_DESC::default();
        unsafe { from.GetDesc(&mut about) }?;
        let spare = self.spare(about.Format, about.Width, about.Height)?;
        let mut locked = D3DLOCKED_RECT::default();
        unsafe {
            self.device.GetRenderTargetData(from, &spare)?;
            spare.LockRect(&mut locked, std::ptr::null(), D3DLOCK_READONLY as u32)?;
            let line = locked.Pitch as usize;
            // The formats that can be drawn into have no blocks.
            let bytes = std::slice::from_raw_parts(locked.pBits.cast(), line * about.Height as usize);
            take(bytes, line);
            spare.UnlockRect()
        }
    }
}

pub fn rect(left: usize, top: usize, right: usize, bottom: usize) -> RECT {
    RECT { left: left as i32, top: top as i32, right: right as i32, bottom: bottom as i32 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Direct3D 9 of Windows turns off a card that breaks these rules.
    #[test]
    fn windows_accepts_the_formats() {
        const DISPLAY_MODE: u32 = 1 << 10;
        const ACCELERATION: u32 = 1 << 11;
        let Ok(d3d) = (unsafe { Direct3DCreate9Ex(D3D_SDK_VERSION) }) else { return };
        for (_, format, ..) in FORMATS {
            let abilities = format_abilities(&d3d, format);
            let has = |bit| abilities & bit != 0;
            assert_eq!(has(ACCELERATION), has(DISPLAY_MODE));
            let is_opaque = [D3DFMT_X8R8G8B8, D3DFMT_R5G6B5].contains(&format);
            assert!(is_opaque || !has(ACCELERATION), "{format:?}");
        }
    }

    #[test]
    fn formats_have_sensible_sizes() {
        for (number, _, block, bytes, entry) in FORMATS {
            let format = Format::of(number).unwrap();
            assert_eq!((format.block, format.bytes), (block, bytes));
            assert!(entry == usize::MAX || (32..ENTRY_COUNT).contains(&entry));
            assert!(!format.is_buffer());
        }
        assert!(Format::of(BUFFER).unwrap().is_buffer());
        assert_eq!(Format::of(0), None);
        assert_eq!(Format::of(12345), None);
    }
}
