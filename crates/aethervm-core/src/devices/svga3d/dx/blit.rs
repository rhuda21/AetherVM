//! Copies pictures by drawing them, which can change their size and format.

use super::device::{Device, Purpose, Shape};
use super::surface::{area, About, Object};
use super::super::surface::Cuboid;
use windows::core::{s, Result, PCSTR};
use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;

/// One triangle that covers everything, with a chosen part of the picture on it
const PROGRAM: &str = "
cbuffer Constants : register(b0) { float4 area; };
Texture2DArray picture : register(t0);
SamplerState filtering : register(s0);
struct Point { float4 place : SV_Position; float2 from : TEXCOORD; };

Point vertices(uint number : SV_VertexID) {
    float2 at = float2(number << 1 & 2, number & 2);
    Point result;
    result.place = float4(at.x * 2 - 1, 1 - at.y * 2, 0, 1);
    result.from = area.xy + at * area.zw;
    return result;
}

float4 pixels(Point from) : SV_Target {
    return picture.SampleLevel(filtering, float3(from.from, 0), 0);
}
";

pub struct Blitter {
    vertices: ID3D11VertexShader,
    pixels: ID3D11PixelShader,
    /// The nearest pixel, and a mix of those around
    samplers: [ID3D11SamplerState; 2],
    constants: ID3D11Buffer,
}

/// A picture, and the part of it that is meant
pub struct Place<'a> {
    pub object: &'a Object,
    pub about: &'a About,
    pub index: usize,
    pub part: Cuboid,
}

pub(super) fn compile(program: &str, name: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code = None;
    let (from, size) = (program.as_ptr().cast(), program.len());
    unsafe {
        D3DCompile(from, size, None, None, None, name, target, 0, 0, &mut code, None)?;
        let code = code.ok_or(E_FAIL)?;
        let (start, size) = (code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        Ok(std::slice::from_raw_parts(start, size).to_vec())
    }
}

impl Blitter {
    pub fn new(device: &Device) -> Result<Self> {
        let host = &device.device;
        let sampler = |filter| {
            let about = D3D11_SAMPLER_DESC {
                Filter: filter,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut made = None;
            unsafe { host.CreateSamplerState(&about, Some(&mut made)) }?;
            made.ok_or(windows::core::Error::from(E_FAIL))
        };
        let about = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let (mut vertices, mut pixels, mut constants) = (None, None, None);
        unsafe {
            let code = compile(PROGRAM, s!("vertices"), s!("vs_5_0"))?;
            host.CreateVertexShader(&code, None, Some(&mut vertices))?;
            let code = compile(PROGRAM, s!("pixels"), s!("ps_5_0"))?;
            host.CreatePixelShader(&code, None, Some(&mut pixels))?;
            host.CreateBuffer(&about, None, Some(&mut constants))?;
        }
        Ok(Self {
            vertices: vertices.ok_or(E_FAIL)?,
            pixels: pixels.ok_or(E_FAIL)?,
            samplers: [
                sampler(D3D11_FILTER_MIN_MAG_MIP_POINT)?,
                sampler(D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT)?,
            ],
            constants: constants.ok_or(E_FAIL)?,
        })
    }

    /// Fails if the graphics card cannot draw from or to such pictures. It ends with nothing chosen
    /// for drawing.
    pub fn draw(&self, device: &Device, from: &Place, to: &Place, is_smooth: bool) -> Result<()> {
        let is_known = |place: &Place| place.about.shape == Shape::Flat && place.about.samples == 1;
        let formats = (from.about.format.plain(), to.about.format.plain());
        let (Some(from_format), Some(to_format), true) =
            (formats.0, formats.1, is_known(from) && is_known(to))
        else {
            return Err(E_NOTIMPL.into());
        };
        let host = &device.device;
        let context = &device.context;
        let (reads, target) =
            (D3D11_BIND_SHADER_RESOURCE.0 as u32, D3D11_BIND_RENDER_TARGET.0 as u32);
        let drawing = |about: &About, size, purpose| {
            device.spare(Shape::Flat, about.format.store, size, purpose, false)
        };
        // Nothing can be read and drawn at the same time.
        let is_same = from.object.resource == to.object.resource;
        let mut source = from.object.resource.clone();
        let (mut level, mut side) = (from.index % from.about.levels, from.index / from.about.levels);
        let (mut start, mut size) = (from.part.start, from.about.size_of(from.index));
        let format = from.about.format;
        // What the graphics card has is as large as its blocks.
        size[0] = size[0].next_multiple_of(format.block);
        size = [size[0], size[1].next_multiple_of(format.block_lines()), 1];
        if is_same || from.object.binds & reads == 0 {
            let part = from.about.widen(from.index, &from.part);
            let (spare, spare_size) = drawing(from.about, part.size(), Purpose::Source)?;
            let place = area(&part);
            let sub = from.index as u32;
            unsafe {
                context.CopySubresourceRegion(&spare, 0, 0, 0, 0, &source, sub, Some(&place));
            }
            start = [0, 1, 2].map(|i| start[i] - part.start[i]);
            (source, size, level, side) = (spare, spare_size, 0, 0);
        }
        let (mut goal, mut to_level, mut to_side) =
            (to.object.resource.clone(), to.index % to.about.levels, to.index / to.about.levels);
        let mut corner = to.part.start;
        let is_indirect = to.object.binds & target == 0;
        if is_indirect {
            let (spare, _) = drawing(to.about, to.part.size(), Purpose::Target)?;
            (goal, to_level, to_side, corner) = (spare, 0, 0, [0; 3]);
        }

        let read = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: from_format,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2DARRAY,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                    MostDetailedMip: level as u32,
                    MipLevels: 1,
                    FirstArraySlice: side as u32,
                    ArraySize: 1,
                },
            },
        };
        let draw = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: to_format,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2DARRAY,
            Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                Texture2DArray: D3D11_TEX2D_ARRAY_RTV {
                    MipSlice: to_level as u32,
                    FirstArraySlice: to_side as u32,
                    ArraySize: 1,
                },
            },
        };
        let extent = from.part.size();
        let over = |val: usize, all: usize| val as f32 / all as f32;
        let constants = [
            over(start[0], size[0]),
            over(start[1], size[1]),
            over(extent[0], size[0]),
            over(extent[1], size[1]),
        ];
        let [width, height, _] = to.part.size();
        let viewport = D3D11_VIEWPORT {
            TopLeftX: corner[0] as f32,
            TopLeftY: corner[1] as f32,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let (mut read_view, mut draw_view) = (None, None);
        unsafe {
            host.CreateShaderResourceView(&source, Some(&read), Some(&mut read_view))?;
            host.CreateRenderTargetView(&goal, Some(&draw), Some(&mut draw_view))?;
            context.ClearState();
            let bytes = constants.as_ptr().cast();
            context.UpdateSubresource(&self.constants, 0, None, bytes, 0, 0);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertices, None);
            context.GSSetShader(None, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShader(&self.pixels, None);
            context.PSSetSamplers(0, Some(&[Some(self.samplers[is_smooth as usize].clone())]));
            context.PSSetShaderResources(0, Some(&[read_view]));
            context.RSSetViewports(Some(&[viewport]));
            context.OMSetRenderTargets(Some(&[draw_view]), None);
            context.Draw(3, 0);
            context.ClearState();
            if is_indirect {
                let place = area(&Cuboid::all([width, height, 1]));
                let [x, y, _] = to.part.start.map(|val| val as u32);
                let (resource, sub) = (&to.object.resource, to.index as u32);
                context.CopySubresourceRegion(resource, sub, x, y, 0, &goal, 0, Some(&place));
            }
        }
        Ok(())
    }
}
