//! Turns the guest's descriptions of how to draw into the host's objects. Those only depend on the
//! description, so that all contexts share them.

use super::device::Device;
use std::collections::HashMap;
use windows::core::{Interface, Result};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;

type Known<T> = HashMap<Box<[u32]>, T>;

#[derive(Default)]
pub struct States {
    blends: Known<ID3D11BlendState1>,
    depths: Known<ID3D11DepthStencilState>,
    rasters: Known<ID3D11RasterizerState>,
    samplers: Known<ID3D11SamplerState>,
}

/// Gives what was made of a description before, or makes it.
fn get<T: Clone>(
    known: &mut Known<T>,
    about: &[u32],
    make: impl FnOnce(&mut Option<T>) -> Result<()>,
) -> Result<T> {
    // The host has no more of one kind.
    const MOST: usize = 4096;
    if let Some(object) = known.get(about) {
        return Ok(object.clone());
    }
    if known.len() == MOST {
        known.clear();
    }
    let mut made = None;
    make(&mut made)?;
    let made = made.ok_or(E_FAIL)?;
    known.insert(about.into(), made.clone());
    Ok(made)
}

/// One of the bytes that several share a number
fn byte(about: &[u32], i: usize) -> u8 {
    about[i / 4].to_le_bytes()[i % 4]
}

fn flag(about: &[u32], i: usize) -> windows::Win32::Foundation::BOOL {
    (byte(about, i) != 0).into()
}

fn float(about: &[u32], i: usize) -> f32 {
    f32::from_bits(about[i])
}

/// `is_alpha` is for the factors of opacity, where none may be about colors.
fn blend_factor(number: u8, is_alpha: bool) -> D3D11_BLEND {
    let number = match number {
        12 | 18 => 14,
        13 | 19 => 15,
        14..=17 => number + 2,
        _ => number.clamp(1, 11),
    };
    const OF_COLORS: [i32; 6] = [3, 4, 9, 10, 16, 17];
    let opacity = |number: i32| match number {
        9 | 10 => number - 2,
        _ => number + 2,
    };
    let number = number as i32;
    D3D11_BLEND(if is_alpha && OF_COLORS.contains(&number) { opacity(number) } else { number })
}

fn comparison(number: u8) -> D3D11_COMPARISON_FUNC {
    D3D11_COMPARISON_FUNC(if (1..=8).contains(&number) { number as i32 } else { 8 })
}

/// How the guest numbers the ways to put vertices together. Direct3D no longer has fans.
pub fn topology(number: u32) -> Option<D3D_PRIMITIVE_TOPOLOGY> {
    Some(match number {
        1 => D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        2 => D3D_PRIMITIVE_TOPOLOGY_POINTLIST,
        3 => D3D_PRIMITIVE_TOPOLOGY_LINELIST,
        4 => D3D_PRIMITIVE_TOPOLOGY_LINESTRIP,
        5 => D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
        7 => D3D_PRIMITIVE_TOPOLOGY_LINELIST_ADJ,
        8 => D3D_PRIMITIVE_TOPOLOGY_LINESTRIP_ADJ,
        9 => D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST_ADJ,
        10 => D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP_ADJ,
        11..=42 => {
            let first = D3D_PRIMITIVE_TOPOLOGY_1_CONTROL_POINT_PATCHLIST.0;
            D3D_PRIMITIVE_TOPOLOGY(first + number as i32 - 11)
        }
        _ => return None,
    })
}

fn blend(about: &[u32]) -> D3D11_BLEND_DESC1 {
    const FIRST: usize = 4;
    const EACH: usize = 12;
    let target = |i: usize| {
        let byte = |at: usize| byte(about, FIRST + i * EACH + at);
        let equation = |number: u8| D3D11_BLEND_OP(number.clamp(1, 5) as i32);
        let (blends, combines) = (byte(0) != 0, byte(8) != 0);
        let mut target = D3D11_RENDER_TARGET_BLEND_DESC1 {
            BlendEnable: (blends && !combines).into(),
            LogicOpEnable: combines.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_ZERO,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_ZERO,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            LogicOp: D3D11_LOGIC_OP(if combines { byte(9).min(15) as i32 } else { 4 }),
            RenderTargetWriteMask: byte(7) & 0xF,
        };
        if blends {
            target.SrcBlend = blend_factor(byte(1), false);
            target.DestBlend = blend_factor(byte(2), false);
            target.BlendOp = equation(byte(3));
            target.SrcBlendAlpha = blend_factor(byte(4), true);
            target.DestBlendAlpha = blend_factor(byte(5), true);
            target.BlendOpAlpha = equation(byte(6));
        }
        target
    };
    let targets: [_; 8] = std::array::from_fn(target);
    D3D11_BLEND_DESC1 {
        AlphaToCoverageEnable: flag(about, 0),
        // Nothing can be combined with a different way for each target.
        IndependentBlendEnable: (byte(about, 1) != 0 && !targets[0].LogicOpEnable.as_bool()).into(),
        RenderTarget: targets,
    }
}

fn depth(about: &[u32]) -> D3D11_DEPTH_STENCIL_DESC {
    let face = |is_on: bool, first: usize| {
        let operation = |i: usize| {
            D3D11_STENCIL_OP(if is_on { byte(about, first + i).clamp(1, 8) as i32 } else { 1 })
        };
        D3D11_DEPTH_STENCILOP_DESC {
            StencilFailOp: operation(0),
            StencilDepthFailOp: operation(1),
            StencilPassOp: operation(2),
            StencilFunc: comparison(if is_on { byte(about, first + 3) } else { 8 }),
        }
    };
    D3D11_DEPTH_STENCIL_DESC {
        DepthEnable: flag(about, 0),
        DepthWriteMask: D3D11_DEPTH_WRITE_MASK((byte(about, 1) != 0) as i32),
        DepthFunc: comparison(byte(about, 2)),
        StencilEnable: flag(about, 3),
        StencilReadMask: byte(about, 6),
        StencilWriteMask: byte(about, 7),
        FrontFace: face(byte(about, 4) != 0, 8),
        BackFace: face(byte(about, 5) != 0, 12),
    }
}

fn raster(about: &[u32]) -> D3D11_RASTERIZER_DESC {
    const LINES: u8 = 2;
    let is_filled = byte(about, 0) > LINES;
    D3D11_RASTERIZER_DESC {
        FillMode: if is_filled { D3D11_FILL_SOLID } else { D3D11_FILL_WIREFRAME },
        CullMode: D3D11_CULL_MODE(byte(about, 1).clamp(1, 3) as i32),
        FrontCounterClockwise: flag(about, 2),
        DepthBias: about[1] as i32,
        DepthBiasClamp: float(about, 2),
        SlopeScaledDepthBias: float(about, 3),
        DepthClipEnable: flag(about, 16),
        ScissorEnable: flag(about, 17),
        MultisampleEnable: flag(about, 18),
        AntialiasedLineEnable: flag(about, 19),
    }
}

fn sampler(about: &[u32]) -> D3D11_SAMPLER_DESC {
    const LINEAR: u32 = 0x15;
    const ANISOTROPIC: u32 = 1 << 6;
    const COMPARES: u32 = 1 << 7;
    let mut filter = about[0] & (LINEAR | ANISOTROPIC | COMPARES);
    if filter & ANISOTROPIC != 0 {
        filter |= LINEAR;
    }
    let address = |i: usize| {
        let number = byte(about, 4 + i) as i32;
        // The last of the guest's is an older name for the third.
        D3D11_TEXTURE_ADDRESS_MODE(if (1..=5).contains(&number) { number } else { 3 })
    };
    D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER(filter as i32),
        AddressU: address(0),
        AddressV: address(1),
        AddressW: address(2),
        MipLODBias: float(about, 2),
        MaxAnisotropy: byte(about, 12).clamp(1, 16) as u32,
        ComparisonFunc: comparison(byte(about, 13)),
        BorderColor: std::array::from_fn(|i| float(about, 4 + i)),
        MinLOD: float(about, 8),
        MaxLOD: float(about, 9),
    }
}

/// All descriptions must be as long as their entries in the guest's tables.
impl States {
    pub fn blend(&mut self, device: &Device, about: &[u32]) -> Result<ID3D11BlendState> {
        let host: ID3D11Device1 = device.device.cast()?;
        let make = |made: &mut _| unsafe { host.CreateBlendState1(&blend(about), Some(made)) };
        get(&mut self.blends, about, make)?.cast()
    }

    pub fn depth(&mut self, device: &Device, about: &[u32]) -> Result<ID3D11DepthStencilState> {
        let host = &device.device;
        let make = |made: &mut _| unsafe { host.CreateDepthStencilState(&depth(about), Some(made)) };
        get(&mut self.depths, about, make)
    }

    pub fn raster(&mut self, device: &Device, about: &[u32]) -> Result<ID3D11RasterizerState> {
        const FORCED: usize = 7;
        let host = &device.device;
        // Direct3D knows these numbers of samples.
        let count = match about.get(FORCED).map_or(0, |count| count & 0xFF) {
            0 | 1 => 0,
            2..=4 => device.forced_samples.min(4),
            5..=8 => device.forced_samples.min(8),
            _ => device.forced_samples,
        };
        let make = |made: &mut Option<ID3D11RasterizerState>| unsafe {
            let plain = raster(about);
            if count == 0 {
                return host.CreateRasterizerState(&plain, Some(made));
            }
            let about = D3D11_RASTERIZER_DESC1 {
                FillMode: plain.FillMode,
                CullMode: plain.CullMode,
                FrontCounterClockwise: plain.FrontCounterClockwise,
                DepthBias: plain.DepthBias,
                DepthBiasClamp: plain.DepthBiasClamp,
                SlopeScaledDepthBias: plain.SlopeScaledDepthBias,
                DepthClipEnable: plain.DepthClipEnable,
                ScissorEnable: plain.ScissorEnable,
                MultisampleEnable: plain.MultisampleEnable,
                AntialiasedLineEnable: plain.AntialiasedLineEnable,
                ForcedSampleCount: count,
            };
            let mut newer = None;
            let host: ID3D11Device1 = host.cast()?;
            host.CreateRasterizerState1(&about, Some(&mut newer))?;
            *made = newer.map(Into::into);
            Ok(())
        };
        get(&mut self.rasters, about, make)
    }

    pub fn sampler(&mut self, device: &Device, about: &[u32]) -> Result<ID3D11SamplerState> {
        let host = &device.device;
        let make = |made: &mut _| unsafe { host.CreateSamplerState(&sampler(about), Some(made)) };
        get(&mut self.samplers, about, make)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_ways_to_blend() {
        // Color factors: source's opacity and the rest of it; those of opacity are about colors.
        let words = |bytes: [u8; 12]| -> Vec<u32> {
            bytes.chunks(4).map(|word| u32::from_le_bytes(word.try_into().unwrap())).collect()
        };
        let mut about = vec![1 << 8];
        about.extend(words([1, 5, 6, 1, 3, 10, 5, 0xF, 0, 0, 0, 0]));
        about.extend(words([0, 0, 0, 0, 0, 0, 0, 0x3, 1, 6, 0, 0]));
        about.resize(32, 0);
        let blend = blend(&about);
        let [first, second] = [0, 1].map(|i| blend.RenderTarget[i]);
        assert!(blend.IndependentBlendEnable.as_bool() && first.BlendEnable.as_bool());
        assert_eq!((first.SrcBlend, first.DestBlend), (D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA));
        assert_eq!(first.SrcBlendAlpha, D3D11_BLEND_SRC_ALPHA);
        assert_eq!(first.DestBlendAlpha, D3D11_BLEND_INV_DEST_ALPHA);
        assert_eq!((first.BlendOpAlpha, first.RenderTargetWriteMask), (D3D11_BLEND_OP_MAX, 0xF));
        assert_eq!((second.LogicOp, second.RenderTargetWriteMask), (D3D11_LOGIC_OP_AND, 3));
        assert_eq!(blend_factor(12, true), D3D11_BLEND_BLEND_FACTOR);
        assert_eq!(blend_factor(19, false), D3D11_BLEND_INV_BLEND_FACTOR);
        assert_eq!(blend_factor(14, false), D3D11_BLEND_SRC1_COLOR);
        assert_eq!(blend_factor(15, true), D3D11_BLEND_INV_SRC1_ALPHA);
    }

    #[test]
    fn makes_states_of_anything() {
        let Ok(device) = Device::new() else { return };
        let mut states = States::default();
        for val in [0, 1, 0x0101_0101, 0x0305_0702, u32::MAX] {
            // Numbers that are none are refused, which must do no harm.
            _ = states.sampler(&device, &[val; 16]);
            _ = states.raster(&device, &[val; 8]);
            states.blend(&device, &[val; 32]).unwrap();
            states.depth(&device, &[val; 4]).unwrap();
        }
        let same = [0; 2].map(|_| states.depth(&device, &[1; 4]).unwrap());
        assert_eq!((same[0] == same[1], states.depths.len()), (true, 5));
        assert_eq!(topology(1), Some(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST));
        assert_eq!(topology(42), Some(D3D_PRIMITIVE_TOPOLOGY_32_CONTROL_POINT_PATCHLIST));
        assert_eq!((topology(0), topology(6), topology(43)), (None, None, None));
    }
}
