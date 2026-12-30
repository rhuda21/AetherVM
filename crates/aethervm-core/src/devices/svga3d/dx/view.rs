//! Ways to look at surfaces: which part shaders read or write, and which is drawn into. They stay with the
//! surface, and leave with it.

use super::device::{Device, Shape};
use super::format::Format;
use super::surface::{About, Surface};
use std::collections::HashMap;
use windows::core::Result;
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// The surface, the format, the kind of view, and up to four numbers about the part
pub type ViewOrder = [u32; 7];

// Kinds of views. Any other is a flat one.
const BUFFER: u32 = 1;
const VOLUME: u32 = 4;
const CUBE: u32 = 5;
const RAW_BUFFER: u32 = 6;

pub struct Views<T>(HashMap<ViewOrder, T>);

impl<T> Default for Views<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T: Clone> Views<T> {
    fn get(&self, about: &ViewOrder) -> Option<T> {
        self.0.get(about).cloned()
    }

    fn keep(&mut self, about: &ViewOrder, made: Option<T>) -> Result<T> {
        const MOST: usize = 1024;
        if self.0.len() == MOST {
            self.0.clear();
        }
        let made = made.ok_or(E_FAIL)?;
        self.0.insert(*about, made.clone());
        Ok(made)
    }
}

/// Guests may take pixels with opacity for some without, but the host keeps both apart.
fn fitting(about: &About, format: &Format, view: DXGI_FORMAT) -> DXGI_FORMAT {
    let has_opacity = match about.format.store {
        _ if about.format.store == format.store => return view,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => true,
        DXGI_FORMAT_B8G8R8X8_TYPELESS => false,
        _ => return view,
    };
    match view {
        DXGI_FORMAT_B8G8R8X8_UNORM if has_opacity => DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_B8G8R8X8_UNORM_SRGB if has_opacity => DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
        DXGI_FORMAT_B8G8R8A8_UNORM if !has_opacity => DXGI_FORMAT_B8G8R8X8_UNORM,
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB if !has_opacity => DXGI_FORMAT_B8G8R8X8_UNORM_SRGB,
        _ => view,
    }
}

impl About {
    /// Whether shaders see it as several pictures, even if there is only one.
    fn is_list(&self) -> bool {
        self.sides > 1 || self.is_array()
    }
}

impl Surface {
    /// For shaders that read it. The numbers are the largest level, the first side, and how many
    /// levels and sides; or the first element and how many, and whether they are plain bytes. The
    /// shader may want a kind of texture, as Direct3D's instructions count them.
    pub fn read_view(
        &mut self,
        device: &Device,
        about: &ViewOrder,
        wanted: Option<u32>,
    ) -> Result<ID3D11ShaderResourceView> {
        let mut key = *about;
        key[2] |= wanted.unwrap_or(0) << 16;
        if let Some(view) = self.read_views.get(&key) {
            return Ok(view);
        }
        let object = self.object(device)?;
        let [_, number, kind, first, second, third, fourth] = *about;
        let is_raw = self.about.shape == Shape::Buffer && kind == RAW_BUFFER && third & 1 != 0;
        let view_format = if is_raw {
            DXGI_FORMAT_R32_TYPELESS
        } else {
            let format = Format::of(number).ok_or(E_INVALIDARG)?;
            fitting(&self.about, &format, format.reading().ok_or(E_INVALIDARG)?)
        };
        let mut view =
            D3D11_SHADER_RESOURCE_VIEW_DESC { Format: view_format, ..Default::default() };
        let part = &mut view.Anonymous;
        // What the shader reads as one picture must not be a list, and the other way around.
        let is_list = match wanted {
            Some(2..=4) => false,
            Some(7..=9) => true,
            _ => self.about.is_list(),
        };
        let is_cube = kind == CUBE && !matches!(wanted, Some(3 | 8));
        let (levels, sides) = (self.about.levels as u32, self.about.sides as u32);
        let level_count = third.min(levels.saturating_sub(first));
        let side_count = fourth.min(sides.saturating_sub(second));
        view.ViewDimension = match self.about.shape {
            Shape::Buffer if is_raw => {
                part.BufferEx = D3D11_BUFFEREX_SRV {
                    FirstElement: first,
                    NumElements: second,
                    Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
                };
                D3D_SRV_DIMENSION_BUFFEREX
            }
            Shape::Buffer if [BUFFER, RAW_BUFFER].contains(&kind) => {
                part.Buffer = D3D11_BUFFER_SRV {
                    Anonymous1: D3D11_BUFFER_SRV_0 { FirstElement: first },
                    Anonymous2: D3D11_BUFFER_SRV_1 { NumElements: second },
                };
                D3D_SRV_DIMENSION_BUFFER
            }
            Shape::Buffer => return Err(E_INVALIDARG.into()),
            Shape::Volume => {
                part.Texture3D =
                    D3D11_TEX3D_SRV { MostDetailedMip: first, MipLevels: level_count };
                D3D_SRV_DIMENSION_TEXTURE3D
            }
            Shape::Line if is_list => {
                part.Texture1DArray = D3D11_TEX1D_ARRAY_SRV {
                    MostDetailedMip: first,
                    MipLevels: level_count,
                    FirstArraySlice: second,
                    ArraySize: side_count,
                };
                D3D_SRV_DIMENSION_TEXTURE1DARRAY
            }
            Shape::Line => {
                part.Texture1D =
                    D3D11_TEX1D_SRV { MostDetailedMip: first, MipLevels: level_count };
                D3D_SRV_DIMENSION_TEXTURE1D
            }
            Shape::Flat if self.about.samples > 1 && is_list => {
                part.Texture2DMSArray =
                    D3D11_TEX2DMS_ARRAY_SRV { FirstArraySlice: second, ArraySize: side_count };
                D3D_SRV_DIMENSION_TEXTURE2DMSARRAY
            }
            Shape::Flat if self.about.samples > 1 => D3D_SRV_DIMENSION_TEXTURE2DMS,
            Shape::Flat if is_cube && (wanted == Some(10) || wanted.is_none() && sides > 6) => {
                part.TextureCubeArray = D3D11_TEXCUBE_ARRAY_SRV {
                    MostDetailedMip: first,
                    MipLevels: level_count,
                    First2DArrayFace: second,
                    NumCubes: side_count / 6,
                };
                D3D_SRV_DIMENSION_TEXTURECUBEARRAY
            }
            Shape::Flat if is_cube => {
                part.TextureCube =
                    D3D11_TEXCUBE_SRV { MostDetailedMip: first, MipLevels: level_count };
                D3D_SRV_DIMENSION_TEXTURECUBE
            }
            Shape::Flat if is_list => {
                part.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
                    MostDetailedMip: first,
                    MipLevels: level_count,
                    FirstArraySlice: second,
                    ArraySize: side_count,
                };
                D3D_SRV_DIMENSION_TEXTURE2DARRAY
            }
            Shape::Flat => {
                part.Texture2D =
                    D3D11_TEX2D_SRV { MostDetailedMip: first, MipLevels: level_count };
                D3D_SRV_DIMENSION_TEXTURE2D
            }
        };
        let mut made = None;
        let resource = &object.resource;
        unsafe { device.device.CreateShaderResourceView(resource, Some(&view), Some(&mut made)) }?;
        self.read_views.keep(&key, made)
    }

    /// To draw into it. The numbers are the level, and the first side or depth and how many; or the
    /// first element and how many.
    pub fn target_view(&mut self, device: &Device, about: &ViewOrder) -> Result<ID3D11RenderTargetView> {
        let object = self.target(device)?;
        if let Some(view) = self.target_views.get(about) {
            return Ok(view);
        }
        let [_, number, kind, first, second, third, _] = *about;
        let format = Format::of(number).filter(|format| !format.is_depth()).ok_or(E_INVALIDARG)?;
        let view_format = fitting(&self.about, &format, format.reading().ok_or(E_INVALIDARG)?);
        let mut view = D3D11_RENDER_TARGET_VIEW_DESC { Format: view_format, ..Default::default() };
        let part = &mut view.Anonymous;
        let side_count = third.min((self.about.sides as u32).saturating_sub(second));
        view.ViewDimension = match self.about.shape {
            Shape::Buffer if kind == BUFFER => {
                part.Buffer = D3D11_BUFFER_RTV {
                    Anonymous1: D3D11_BUFFER_RTV_0 { FirstElement: first },
                    Anonymous2: D3D11_BUFFER_RTV_1 { NumElements: second },
                };
                D3D11_RTV_DIMENSION_BUFFER
            }
            Shape::Buffer => return Err(E_INVALIDARG.into()),
            Shape::Volume if kind == VOLUME => {
                part.Texture3D =
                    D3D11_TEX3D_RTV { MipSlice: first, FirstWSlice: second, WSize: third };
                D3D11_RTV_DIMENSION_TEXTURE3D
            }
            Shape::Volume => return Err(E_INVALIDARG.into()),
            Shape::Line => {
                part.Texture1DArray = D3D11_TEX1D_ARRAY_RTV {
                    MipSlice: first,
                    FirstArraySlice: second,
                    ArraySize: side_count,
                };
                D3D11_RTV_DIMENSION_TEXTURE1DARRAY
            }
            Shape::Flat if self.about.samples > 1 => {
                part.Texture2DMSArray =
                    D3D11_TEX2DMS_ARRAY_RTV { FirstArraySlice: second, ArraySize: side_count };
                D3D11_RTV_DIMENSION_TEXTURE2DMSARRAY
            }
            Shape::Flat => {
                part.Texture2DArray = D3D11_TEX2D_ARRAY_RTV {
                    MipSlice: first,
                    FirstArraySlice: second,
                    ArraySize: side_count,
                };
                D3D11_RTV_DIMENSION_TEXTURE2DARRAY
            }
        };
        let mut made = None;
        let resource = &object.resource;
        unsafe { device.device.CreateRenderTargetView(resource, Some(&view), Some(&mut made)) }?;
        self.target_views.keep(about, made)
    }

    /// For shaders that write anywhere into it. The numbers are the level, and the first side or depth
    /// and how many; or the first element, how many, and what kind of buffer it is. The shader may
    /// want a kind of texture, like for reading.
    pub fn write_view(
        &mut self,
        device: &Device,
        about: &ViewOrder,
        wanted: Option<u32>,
    ) -> Result<ID3D11UnorderedAccessView> {
        let object = self.target(device)?;
        // Each view counts structures by itself, so there must be one for each buffer.
        let wanted = wanted.filter(|_| self.about.shape != Shape::Buffer);
        let mut key = *about;
        key[2] |= wanted.unwrap_or(0) << 16;
        if let Some(view) = self.write_views.get(&key) {
            return Ok(view);
        }
        let [_, number, _, first, second, third, _] = *about;
        const RAW: u32 = D3D11_BUFFER_UAV_FLAG_RAW.0 as u32;
        let view_format = if self.about.shape == Shape::Buffer && third & RAW != 0 {
            DXGI_FORMAT_R32_TYPELESS
        } else {
            let format = Format::of(number).filter(|format| !format.is_depth());
            let format = format.ok_or(E_INVALIDARG)?;
            fitting(&self.about, &format, format.reading().ok_or(E_INVALIDARG)?)
        };
        let mut view =
            D3D11_UNORDERED_ACCESS_VIEW_DESC { Format: view_format, ..Default::default() };
        let part = &mut view.Anonymous;
        let is_list = match wanted {
            Some(2 | 3) => false,
            Some(7 | 8) => true,
            _ => self.about.is_list(),
        };
        let side_count = third.min((self.about.sides as u32).saturating_sub(second));
        view.ViewDimension = match self.about.shape {
            Shape::Buffer => {
                part.Buffer =
                    D3D11_BUFFER_UAV { FirstElement: first, NumElements: second, Flags: third };
                D3D11_UAV_DIMENSION_BUFFER
            }
            Shape::Volume => {
                part.Texture3D =
                    D3D11_TEX3D_UAV { MipSlice: first, FirstWSlice: second, WSize: third };
                D3D11_UAV_DIMENSION_TEXTURE3D
            }
            Shape::Line if is_list => {
                part.Texture1DArray = D3D11_TEX1D_ARRAY_UAV {
                    MipSlice: first,
                    FirstArraySlice: second,
                    ArraySize: side_count,
                };
                D3D11_UAV_DIMENSION_TEXTURE1DARRAY
            }
            Shape::Line => {
                part.Texture1D = D3D11_TEX1D_UAV { MipSlice: first };
                D3D11_UAV_DIMENSION_TEXTURE1D
            }
            Shape::Flat if is_list => {
                part.Texture2DArray = D3D11_TEX2D_ARRAY_UAV {
                    MipSlice: first,
                    FirstArraySlice: second,
                    ArraySize: side_count,
                };
                D3D11_UAV_DIMENSION_TEXTURE2DARRAY
            }
            Shape::Flat => {
                part.Texture2D = D3D11_TEX2D_UAV { MipSlice: first };
                D3D11_UAV_DIMENSION_TEXTURE2D
            }
        };
        let mut made = None;
        let resource = &object.resource;
        unsafe { device.device.CreateUnorderedAccessView(resource, Some(&view), Some(&mut made)) }?;
        self.write_views.keep(&key, made)
    }

    /// For depths. The numbers are the level, the first side, how many, and what stays unchanged.
    pub fn depth_view(&mut self, device: &Device, about: &ViewOrder) -> Result<ID3D11DepthStencilView> {
        let object = self.target(device)?;
        if let Some(view) = self.depth_views.get(about) {
            return Ok(view);
        }
        let [_, number, _, first, second, third, kept] = *about;
        let format = Format::of(number).and_then(|format| format.depth()).ok_or(E_INVALIDARG)?;
        let mut view = D3D11_DEPTH_STENCIL_VIEW_DESC { Format: format, ..Default::default() };
        view.Flags = kept & 0b11; // Depths, and stencils
        let part = &mut view.Anonymous;
        let side_count = third.min((self.about.sides as u32).saturating_sub(second));
        view.ViewDimension = match self.about.shape {
            Shape::Buffer | Shape::Volume => return Err(E_INVALIDARG.into()),
            Shape::Line => {
                part.Texture1DArray = D3D11_TEX1D_ARRAY_DSV {
                    MipSlice: first,
                    FirstArraySlice: second,
                    ArraySize: side_count,
                };
                D3D11_DSV_DIMENSION_TEXTURE1DARRAY
            }
            Shape::Flat if self.about.samples > 1 => {
                part.Texture2DMSArray =
                    D3D11_TEX2DMS_ARRAY_DSV { FirstArraySlice: second, ArraySize: side_count };
                D3D11_DSV_DIMENSION_TEXTURE2DMSARRAY
            }
            Shape::Flat => {
                part.Texture2DArray = D3D11_TEX2D_ARRAY_DSV {
                    MipSlice: first,
                    FirstArraySlice: second,
                    ArraySize: side_count,
                };
                D3D11_DSV_DIMENSION_TEXTURE2DARRAY
            }
        };
        let mut made = None;
        let resource = &object.resource;
        unsafe { device.device.CreateDepthStencilView(resource, Some(&view), Some(&mut made)) }?;
        self.depth_views.keep(about, made)
    }
}
