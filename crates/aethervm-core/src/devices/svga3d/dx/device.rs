//! The host's graphics card, reached through Direct3D 11, and what it can do in the words of the
//! guest's drivers.

use super::format::{Format, BUFFER};
use std::cell::RefCell;
use windows::core::{Interface, Result};
use windows::Win32::Foundation::{E_FAIL, HMODULE};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// What a surface is
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    Buffer,
    /// With a width alone
    Line,
    Flat,
    Volume,
}

/// What a spare surface is for
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Purpose {
    /// The processor can reach it.
    Exchange,
    /// The graphics card draws from it.
    Source,
    /// The graphics card draws into it. Both can be needed at once.
    Target,
}

/// The shape, format, size and purpose of a spare surface
type Key = (Shape, DXGI_FORMAT, [u32; 3], Purpose);

pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext1,
    /// Whether shaders can get constants from the middle of a buffer
    pub moves_constants: bool,
    /// How many places shaders have to write into
    pub write_places: usize,
    /// The most samples that can be drawn with where there is no picture, or 0
    pub forced_samples: u32,
    /// Whether colors can be combined bit by bit
    has_logic: bool,
    spares: RefCell<Vec<(Key, ID3D11Resource)>>,
    /// Bytes on their way to the graphics card
    pub scratch: RefCell<Vec<u8>>,
}

fn create(flags: D3D11_CREATE_DEVICE_FLAG) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }?;
    Ok((device.ok_or(E_FAIL)?, context.ok_or(E_FAIL)?))
}

impl Device {
    pub fn new() -> Result<Self> {
        let usual = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        // Tests also find what Direct3D would silently ignore, where its checks are installed.
        let checked = if cfg!(test) { create(usual | D3D11_CREATE_DEVICE_DEBUG).ok() } else { None };
        let (device, context) = match checked {
            Some(both) => both,
            None => create(usual)?,
        };
        let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
        let size = size_of_val(&options) as u32;
        let to = (&raw mut options).cast();
        _ = unsafe { device.CheckFeatureSupport(D3D11_FEATURE_D3D11_OPTIONS, to, size) };
        let is_newest = unsafe { device.GetFeatureLevel() }.0 >= D3D_FEATURE_LEVEL_11_1.0;
        // Not every card has the most.
        let forces = |count: &u32| {
            let about = D3D11_RASTERIZER_DESC1 {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ForcedSampleCount: *count,
                ..Default::default()
            };
            let host = device.cast::<ID3D11Device1>();
            host.is_ok_and(|host| unsafe { host.CreateRasterizerState1(&about, None) }.is_ok())
        };
        let forced_samples = [16, 8].into_iter().find(|count| is_newest && forces(count));
        Ok(Self {
            forced_samples: forced_samples.unwrap_or(0),
            moves_constants: options.ConstantBufferOffsetting.as_bool(),
            has_logic: options.OutputMergerLogicOp.as_bool(),
            write_places: if is_newest { 64 } else { 8 },
            device,
            context: context.cast()?,
            spares: RefCell::default(),
            scratch: RefCell::default(),
        })
    }

    /// Gives a surface for a short use, which has at least the wanted size. Its contents are
    /// whatever was left there.
    pub fn spare(
        &self,
        shape: Shape,
        format: DXGI_FORMAT,
        size: [usize; 3],
        purpose: Purpose,
        is_exact: bool,
    ) -> Result<(ID3D11Resource, [usize; 3])> {
        const MOST: usize = 8;
        // Few different sizes, so that they can be used again
        const STEP: usize = 64;
        let size = match shape {
            _ if is_exact => size,
            Shape::Buffer => [size[0].next_power_of_two().max(4096), 1, 1],
            Shape::Line => [size[0].next_multiple_of(STEP), 1, 1],
            _ => [size[0].next_multiple_of(STEP), size[1].next_multiple_of(STEP), size[2]],
        };
        let key = (shape, format, size.map(|side| side as u32), purpose);
        let mut spares = self.spares.borrow_mut();
        if let Some(position) = spares.iter().position(|spare| spare.0 == key) {
            let spare = spares.remove(position);
            spares.push(spare.clone());
            return Ok((spare.1, size));
        }
        let spare = self.make_spare(key)?;
        if spares.len() == MOST {
            spares.remove(0);
        }
        spares.push((key, spare.clone()));
        Ok((spare, size))
    }

    fn make_spare(&self, (shape, format, size, purpose): Key) -> Result<ID3D11Resource> {
        let (usage, binds, access) = match purpose {
            Purpose::Exchange => {
                (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0)
            }
            Purpose::Source | Purpose::Target => {
                (D3D11_USAGE_DEFAULT, D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0, 0)
            }
        };
        let plan = Plan {
            shape,
            format,
            size,
            levels: 1,
            sides: 1,
            samples: 1,
            usage,
            binds: binds as u32,
            access: access as u32,
            misc: 0,
            stride: 0,
        };
        self.make(&plan)
    }

    pub fn make(&self, plan: &Plan) -> Result<ID3D11Resource> {
        let [width, height, depth] = plan.size;
        let (levels, sides, format) = (plan.levels, plan.sides, plan.format);
        let (usage, binds, access) = (plan.usage, plan.binds, plan.access);
        unsafe {
            match plan.shape {
                Shape::Buffer => {
                    let about = D3D11_BUFFER_DESC {
                        ByteWidth: width,
                        Usage: usage,
                        BindFlags: binds,
                        CPUAccessFlags: access,
                        MiscFlags: plan.misc,
                        StructureByteStride: plan.stride,
                    };
                    let mut made = None;
                    self.device.CreateBuffer(&about, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()
                }
                Shape::Line => {
                    let about = D3D11_TEXTURE1D_DESC {
                        Width: width,
                        MipLevels: levels,
                        ArraySize: sides,
                        Format: format,
                        Usage: usage,
                        BindFlags: binds,
                        CPUAccessFlags: access,
                        MiscFlags: plan.misc,
                    };
                    let mut made = None;
                    self.device.CreateTexture1D(&about, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()
                }
                Shape::Flat => {
                    let about = D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: levels,
                        ArraySize: sides,
                        Format: format,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: plan.samples, Quality: 0 },
                        Usage: usage,
                        BindFlags: binds,
                        CPUAccessFlags: access,
                        MiscFlags: plan.misc,
                    };
                    let mut made = None;
                    self.device.CreateTexture2D(&about, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()
                }
                Shape::Volume => {
                    let about = D3D11_TEXTURE3D_DESC {
                        Width: width,
                        Height: height,
                        Depth: depth,
                        MipLevels: levels,
                        Format: format,
                        Usage: usage,
                        BindFlags: binds,
                        CPUAccessFlags: access,
                        MiscFlags: plan.misc,
                    };
                    let mut made = None;
                    self.device.CreateTexture3D(&about, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()
                }
            }
        }
    }

    /// What the graphics card can do with a format, as Direct3D's bits.
    pub fn support(&self, format: DXGI_FORMAT) -> u32 {
        unsafe { self.device.CheckFormatSupport(format) }.unwrap_or(0)
    }

    pub fn can(&self, format: DXGI_FORMAT, what: D3D11_FORMAT_SUPPORT) -> bool {
        self.support(format) & what.0 as u32 != 0
    }

    /// Lets the processor reach a spare surface. It waits until the graphics card is done with it.
    /// `reach` gets where it is, the bytes for each line, and those for each depth.
    pub fn reach(
        &self,
        spare: &ID3D11Resource,
        kind: D3D11_MAP,
        reach: impl FnOnce(*mut u8, usize, usize),
    ) -> Result<()> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(spare, 0, kind, 0, Some(&mut mapped)) }?;
        reach(mapped.pData.cast(), mapped.RowPitch as usize, mapped.DepthPitch as usize);
        unsafe { self.context.Unmap(spare, 0) };
        Ok(())
    }
}

/// How to make something in the graphics card
pub struct Plan {
    pub shape: Shape,
    pub format: DXGI_FORMAT,
    pub size: [u32; 3],
    pub levels: u32,
    pub sides: u32,
    pub samples: u32,
    pub usage: D3D11_USAGE,
    pub binds: u32,
    pub access: u32,
    pub misc: u32,
    pub stride: u32,
}

/// The number of the entry that tells the guest what can be done with a format
fn entry_of(number: u32) -> Option<u32> {
    match number {
        1..=144 => Some(number + 99),
        146..=151 => Some(number + 105),
        _ => None,
    }
}

/// What can be done with surfaces of a format.
fn format_abilities(device: &Device, number: u32, format: &Format) -> u32 {
    const VERTICES: u32 = 1 << 8;
    const ONLY_COPIED: [u32; 2] = [42, 97];
    if ONLY_COPIED.contains(&number) {
        return 1;
    }
    if format.is_buffer() {
        return 1 | VERTICES;
    }
    let has = device.support(format.view);
    let is_flat = has & D3D11_FORMAT_SUPPORT_TEXTURE2D.0 as u32 != 0;
    // Shaders can read the depths from the time of DirectX 9 as they are. Films are only for copying.
    let is_older_depth = matches!(number, 8 | 9 | 38 | 118..=120);
    let is_film = format.view == DXGI_FORMAT_YUY2;
    let is_read = D3D11_FORMAT_SUPPORT_SHADER_SAMPLE.0 | D3D11_FORMAT_SUPPORT_SHADER_LOAD.0;
    let samples = unsafe { device.device.CheckMultisampleQualityLevels(format.view, 4) };
    let bit = |is_there: bool, bit: u32| if is_there { 1 << bit } else { 0 };
    let is = |what: i32, number: u32| bit(has & what as u32 != 0, number);
    bit(has != 0, 0)
        | bit(is_older_depth || has & is_read as u32 != 0 && !is_film, 1)
        | is(D3D11_FORMAT_SUPPORT_RENDER_TARGET.0, 2)
        | is(D3D11_FORMAT_SUPPORT_DEPTH_STENCIL.0, 3)
        | is(D3D11_FORMAT_SUPPORT_BLENDABLE.0, 4)
        | is(D3D11_FORMAT_SUPPORT_MIP.0, 5)
        | bit(is_flat, 6)
        | is(D3D11_FORMAT_SUPPORT_TEXTURE3D.0, 7)
        | is(D3D11_FORMAT_SUPPORT_IA_VERTEX_BUFFER.0, 8)
        | bit(samples.is_ok_and(|kinds| kinds > 0), 9)
}

/// Lists what the host's graphics card can do beyond DirectX 9, as numbers with their values. The
/// guest asks for them one by one. Fails if there is no Direct3D 11.
pub fn abilities() -> Result<Vec<[u32; 2]>> {
    const CONTEXTS: u32 = 95;
    const VERTEX_BUFFERS: u32 = 97;
    const CONSTANT_BUFFERS: u32 = 98;
    const TARGETS: u32 = 64;
    const LOGIC: u32 = 248;
    let device = Device::new()?;
    // Cards count one more place for constants, which programs cannot use.
    let mut entries = vec![[CONTEXTS, 1], [VERTEX_BUFFERS, 32], [CONSTANT_BUFFERS, 15]];
    entries.extend([[TARGETS, 8], [LOGIC, device.has_logic as u32]]);
    let buffer = Format::of(BUFFER).map(|format| (BUFFER, format));
    // DirectX 10.1 and 11, and several samples for each pixel
    const NEWER: u32 = 244;
    const NEWEST: u32 = 258;
    const SAMPLES: [(u32, u32); 3] = [(245, 2), (246, 4), (259, 8)];
    const ALL_QUALITIES: u32 = 247;
    entries.extend([[NEWER, 1], [ALL_QUALITIES, 1], [NEWEST, 1]]);
    // Linux only has OpenGL 4.3, and so computing, if every kind of shader can write.
    const WRITES_EVERYWHERE: u32 = 261;
    // It also wants to draw with several samples where there is no picture.
    const FORCED_SAMPLES: u32 = 260;
    let is_newest = device.write_places > 8;
    entries.push([WRITES_EVERYWHERE, is_newest as u32]);
    entries.push([FORCED_SAMPLES, device.forced_samples]);
    for (entry, count) in SAMPLES {
        let kinds = [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT].map(|format| {
            unsafe { device.device.CheckMultisampleQualityLevels(format, count) }.unwrap_or(0)
        });
        entries.push([entry, kinds.iter().all(|&kinds| kinds > 0) as u32]);
    }
    for (number, format) in Format::all().chain(buffer) {
        if let Some(entry) = entry_of(number) {
            entries.push([entry, format_abilities(&device, number, &format)]);
        }
    }
    // DirectX 9 is there as well, and has some kinds that newer ones do not.
    let older = super::super::newer_abilities().unwrap_or_default();
    for (number, abilities) in older {
        if let Some(entry) = entry_of(number).filter(|_| Format::of(number).is_none()) {
            entries.push([entry, abilities]);
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_what_the_card_can_do() {
        let Ok(entries) = abilities() else { return };
        let of = |number: u32| {
            let entry = entries.iter().find(|entry| entry[0] == entry_of(number).unwrap());
            entry.map_or(0, |entry| entry[1])
        };
        const DRAWN: u32 = 1 | 1 << 1 | 1 << 2;
        assert_eq!(of(141) & DRAWN, DRAWN); // Usual pixels
        assert_eq!(of(141) >> 3 & 1, 0);
        assert_ne!(of(80) & 1 << 3, 0); // Depth
        assert_eq!(of(136) & DRAWN, 0b11); // Blocks can be read, but not drawn.
        assert_ne!(of(37) & 1 << 8, 0);
        assert_eq!((entry_of(145), entry_of(144), entry_of(146)), (None, Some(243), Some(251)));
        let mut numbers: Vec<_> = entries.iter().map(|entry| entry[0]).collect();
        numbers.sort();
        assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
