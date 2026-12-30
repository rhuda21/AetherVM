//! Textures and buffers that the guest has the graphics card keep. Unlike those for DirectX 9 they
//! have no copy in the host's memory: their bytes go straight between the guest and the card.

use super::super::surface::Cuboid;
use super::device::{Device, Plan, Purpose, Shape};
use super::format::Format;
use super::view::Views;
use windows::core::Result;
use windows::Win32::Graphics::Direct3D11::*;

// What the guest wants to do with a surface
const CUBE: u64 = 1 << 0;
const VOLUME: u64 = 1 << 15;
const LINE: u64 = 1 << 18;
const LIST: u64 = 1 << 19;
const VERTICES: u64 = 1 << 20;
const INDICES: u64 = 1 << 21;
const CONSTANTS: u64 = 1 << 22;
const SHADER_READS: u64 = 1 << 23;
const TARGET: u64 = 1 << 24;
const DEPTH: u64 = 1 << 25;
const STREAM: u64 = 1 << 26;
const TO_TEXTURES: u64 = 1 << 30;
const SHADER_WRITES: u64 = 1 << 33;
const RAW: u64 = 1 << 36;
const STRUCTURED: u64 = 1 << 37;
const INDIRECT: u64 = 1 << 38;
const LEAVES_LEVELS: u64 = 1 << 39;
const BINDS: u64 = VERTICES
    | INDICES
    | CONSTANTS
    | SHADER_READS
    | TARGET
    | DEPTH
    | STREAM
    | SHADER_WRITES;

/// What the guest tells about a new surface
#[derive(Clone, Debug)]
pub struct Order {
    pub format: Format,
    pub flags: u64,
    pub levels: u32,
    pub sides: u32,
    pub samples: u32,
    pub size: [u32; 3],
    /// Of the structures in a buffer
    pub stride: u32,
}

#[derive(Clone, Debug)]
pub struct About {
    pub format: Format,
    pub shape: Shape,
    pub levels: usize,
    pub sides: usize,
    pub samples: u32,
    pub size: [usize; 3],
    flags: u64,
    stride: u32,
}

/// Something in the graphics card, with what is known about it
#[derive(Clone)]
pub struct Object {
    pub resource: ID3D11Resource,
    /// What Direct3D may use it for
    pub binds: u32,
    /// Whether Direct3D can make the smaller pictures from the largest
    pub makes_levels: bool,
}

pub struct Surface {
    pub about: About,
    object: Option<Object>,
    /// What is in a buffer that textures are filled from, as reading it back takes long
    copy: Option<Vec<u8>>,
    /// Whether the graphics card may have written something else into it
    is_written_there: bool,
    pub read_views: Views<ID3D11ShaderResourceView>,
    pub target_views: Views<ID3D11RenderTargetView>,
    pub depth_views: Views<ID3D11DepthStencilView>,
    pub write_views: Views<ID3D11UnorderedAccessView>,
}

impl About {
    fn new(order: &Order) -> Option<Self> {
        const LARGEST_SIDE: u32 = 16384;
        const LARGEST_DEPTH: u32 = 2048;
        const MOST_SIDES: u32 = 2048;
        let Order { format, flags, size, stride, .. } = *order;
        let has = |flag: u64| flags & flag != 0;
        let shape = if format.is_buffer() {
            Shape::Buffer
        } else if has(VOLUME) || size[2] > 1 {
            Shape::Volume
        } else if has(LINE) {
            Shape::Line
        } else {
            Shape::Flat
        };
        let sides = match order.sides {
            0 | 1 if has(CUBE) => 6,
            count => count.max(1),
        };
        let (levels, samples) = (order.levels.max(1), order.samples.max(1));
        let largest = match shape {
            Shape::Buffer => [i32::MAX as u32, 1, 1],
            Shape::Line => [LARGEST_SIDE, 1, 1],
            Shape::Flat => [LARGEST_SIDE, LARGEST_SIDE, 1],
            Shape::Volume => [LARGEST_DEPTH; 3],
        };
        let fits = (0..3).all(|i| (1..=largest[i]).contains(&size[i]));
        let longest = size.iter().max()?;
        let is_fine = fits
            && levels <= longest.ilog2() + 1
            && sides <= MOST_SIDES
            && (shape != Shape::Buffer || (levels, sides) == (1, 1))
            && (shape != Shape::Volume || sides == 1)
            && (shape == Shape::Flat || samples == 1)
            && samples <= 32
            && (samples == 1 || levels == 1)
            && (!has(CUBE) || (shape == Shape::Flat && sides % 6 == 0 && size[0] == size[1]));
        is_fine.then(|| Self {
            format,
            shape,
            levels: levels as usize,
            sides: sides as usize,
            samples,
            size: size.map(|side| side as usize),
            flags,
            stride,
        })
    }

    fn has(&self, flag: u64) -> bool {
        self.flags & flag != 0
    }

    /// Whether Direct3D only copies whole pictures of it.
    pub fn is_whole(&self) -> bool {
        self.is_depth() || self.samples > 1
    }

    pub fn is_cube(&self) -> bool {
        self.has(CUBE)
    }

    /// Whether the guest sees it as a list of pictures.
    pub fn is_array(&self) -> bool {
        self.has(LIST)
    }

    pub fn is_depth(&self) -> bool {
        self.has(DEPTH) || self.format.is_depth()
    }

    pub fn count(&self) -> usize {
        self.levels * self.sides
    }

    pub fn size_of(&self, index: usize) -> [usize; 3] {
        self.size.map(|side| (side >> (index % self.levels)).max(1))
    }

    /// The bytes for each line, how many lines there are, and how many depths.
    fn layout(&self, index: usize) -> [usize; 3] {
        let [width, height, depth] = self.size_of(index);
        let Format { block, bytes, .. } = self.format;
        [width.div_ceil(block) * bytes, height.div_ceil(self.format.block_lines()), depth]
    }

    pub fn byte_count(&self) -> usize {
        let sizes = (0..self.levels).map(|i| self.layout(i).iter().product::<usize>());
        sizes.fold(0usize, |sum, size| sum.saturating_add(size))
            .saturating_mul(self.sides * self.samples as usize)
    }

    /// Where a part of a picture is if all pictures follow each other: the offset, the bytes for each
    /// line, and those for each depth. `first_line` is that of the largest pictures, or 0 if theirs
    /// has no room between lines.
    pub fn place(&self, index: usize, part: &Cuboid, first_line: usize) -> [usize; 3] {
        let line = |i: usize| match first_line {
            0 => self.layout(i)[0],
            _ if i % self.levels == 0 => first_line,
            _ => self.layout(i)[0],
        };
        let slice = |i: usize| line(i) * self.layout(i)[1];
        let whole = |i: usize| slice(i) * self.layout(i)[2];
        let level = index % self.levels;
        let side: usize = (0..self.levels).map(whole).sum();
        let before = index / self.levels * side + (0..level).map(whole).sum::<usize>();
        let Format { block, bytes, .. } = self.format;
        let [x, y, z] = part.start;
        let y = y / self.format.block_lines();
        let start = before + z * slice(level) + y * line(level) + x / block * bytes;
        [start, line(level), slice(level)]
    }

    /// Makes a part larger until it has whole blocks, or all if that is needed.
    pub fn widen(&self, index: usize, part: &Cuboid) -> Cuboid {
        let blocks = [self.format.block, self.format.block_lines(), 1];
        if self.is_whole() {
            return Cuboid::all(self.size_of(index));
        }
        Cuboid {
            start: [0, 1, 2].map(|i| part.start[i] / blocks[i] * blocks[i]),
            end: [0, 1, 2].map(|i| part.end[i].next_multiple_of(blocks[i])),
        }
    }

    /// How many bytes a line of a part takes, and how many lines it has. It must have whole blocks.
    fn rows(&self, part: &Cuboid) -> (usize, usize) {
        let Format { block, bytes, .. } = self.format;
        let [width, height, _] = part.size();
        (width.div_ceil(block) * bytes, height.div_ceil(self.format.block_lines()))
    }

    /// Finds a way to make it that the graphics card knows.
    fn plan(&self, device: &Device) -> Plan {
        let mut binds = 0;
        for (flag, bind) in [
            (VERTICES, D3D11_BIND_VERTEX_BUFFER),
            (INDICES, D3D11_BIND_INDEX_BUFFER),
            (CONSTANTS, D3D11_BIND_CONSTANT_BUFFER),
            (SHADER_READS, D3D11_BIND_SHADER_RESOURCE),
            (TARGET, D3D11_BIND_RENDER_TARGET),
            (DEPTH, D3D11_BIND_DEPTH_STENCIL),
            (STREAM, D3D11_BIND_STREAM_OUTPUT),
            (SHADER_WRITES, D3D11_BIND_UNORDERED_ACCESS),
        ] {
            if self.has(flag) {
                binds |= bind.0 as u32;
            }
        }
        let (reads, target) =
            (D3D11_BIND_SHADER_RESOURCE.0 as u32, D3D11_BIND_RENDER_TARGET.0 as u32);
        let constants = D3D11_BIND_CONSTANT_BUFFER.0 as u32;
        let (mut misc, mut stride) = (0, 0);
        let mut size = self.size;
        if self.shape == Shape::Buffer {
            // Constants must have a buffer of their own.
            if binds != constants {
                binds &= !constants;
            }
            size[0] = size[0].next_multiple_of(16);
            let has_views = binds & (reads | D3D11_BIND_UNORDERED_ACCESS.0 as u32) != 0;
            if self.has(STRUCTURED) && has_views && self.stride > 0 {
                misc |= D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0;
                stride = self.stride;
                size[0] = self.size[0].next_multiple_of(stride as usize);
            } else if self.has(RAW) && has_views {
                misc |= D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0;
            }
            if self.has(INDIRECT) {
                misc |= D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS.0;
            }
        } else {
            let can = |what| device.can(self.format.plain().unwrap_or(self.format.view), what);
            if self.is_depth() {
                binds |= D3D11_BIND_DEPTH_STENCIL.0 as u32;
                binds &= !target;
            } else if can(D3D11_FORMAT_SUPPORT_SHADER_SAMPLE) {
                binds |= reads; // Copies may need it.
            }
            // Older drivers do not tell what they want.
            let is_silent = self.flags & BINDS == 0 || self.samples > 1;
            if is_silent && !self.is_depth() && can(D3D11_FORMAT_SUPPORT_RENDER_TARGET) {
                binds |= target;
            }
            if self.has(CUBE) {
                misc |= D3D11_RESOURCE_MISC_TEXTURECUBE.0;
            }
            let is_drawn = binds & (reads | target) == reads | target;
            if self.levels > 1 && is_drawn && can(D3D11_FORMAT_SUPPORT_MIP_AUTOGEN) {
                misc |= D3D11_RESOURCE_MISC_GENERATE_MIPS.0;
            }
            if self.has(LEAVES_LEVELS) {
                misc |= D3D11_RESOURCE_MISC_RESOURCE_CLAMP.0;
            }
            // The largest picture must have whole blocks.
            size[0] = size[0].next_multiple_of(self.format.block);
            size[1] = size[1].next_multiple_of(self.format.block_lines());
        }
        Plan {
            shape: self.shape,
            format: self.format.store,
            size: size.map(|side| side as u32),
            levels: self.levels as u32,
            sides: self.sides as u32,
            samples: self.samples,
            usage: D3D11_USAGE_DEFAULT,
            binds,
            access: 0,
            misc: misc as u32,
            stride,
        }
    }
}

pub fn area(part: &Cuboid) -> D3D11_BOX {
    let ([left, top, front], [right, bottom, back]) = (part.start, part.end);
    D3D11_BOX {
        left: left as u32,
        top: top as u32,
        front: front as u32,
        right: right as u32,
        bottom: bottom as u32,
        back: back as u32,
    }
}

impl Surface {
    pub fn new(order: &Order) -> Option<Self> {
        let about = About::new(order)?;
        Some(Self {
            about,
            object: None,
            copy: None,
            is_written_there: false,
            read_views: Views::default(),
            target_views: Views::default(),
            depth_views: Views::default(),
            write_views: Views::default(),
        })
    }

    /// Whether nothing was ever put into it
    pub fn is_empty(&self) -> bool {
        self.object.is_none() && self.copy.is_none()
    }

    /// Which picture is meant by a side and a level.
    pub fn index(&self, side: u32, level: u32) -> Option<usize> {
        let (side, level) = (side as usize, level as usize);
        let is_there = side < self.about.sides && level < self.about.levels;
        is_there.then(|| side * self.about.levels + level)
    }

    /// Gives what the graphics card has, and makes it at the first time.
    pub fn object(&mut self, device: &Device) -> Result<Object> {
        if let Some(object) = &self.object {
            return Ok(object.clone());
        }
        let plan = self.about.plan(device);
        let makes_levels = plan.misc & D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32 != 0;
        let object = Object { resource: device.make(&plan)?, binds: plan.binds, makes_levels };
        Ok(self.object.insert(object).clone())
    }

    /// The same, to change it there.
    pub fn target(&mut self, device: &Device) -> Result<Object> {
        self.is_written_there = true;
        self.copy = None;
        self.object(device)
    }

    /// Has `read` fill the lines of a part. It gets the number of the line within the depth, that of
    /// the depth, and the bytes. The part gets larger if only that can be changed. Where it then
    /// starts is what `begin` is told.
    pub fn write<R: FnMut(usize, usize, &mut [u8]) -> bool>(
        &mut self,
        device: &Device,
        index: usize,
        part: &Cuboid,
        begin: impl FnOnce(&Cuboid) -> R,
    ) -> Result<bool> {
        const LARGEST_COPY: usize = 64 << 20;
        let object = self.object(device)?;
        let about = &self.about;
        if about.samples > 1 {
            return Ok(true); // The guest has no way to give these.
        }
        let part = about.widen(index, part);
        let mut read = begin(&part);
        let (length, rows) = about.rows(&part);
        let slice = length * rows;
        let mut bytes = device.scratch.borrow_mut();
        bytes.clear();
        bytes.resize(slice * part.size()[2], 0);
        let mut is_done = true;
        for z in 0..part.size()[2] {
            for row in 0..rows {
                is_done &= read(row, z, &mut bytes[z * slice + row * length..][..length]);
            }
        }
        if about.shape == Shape::Buffer && about.has(TO_TEXTURES) && !self.is_written_there {
            let size = about.size[0];
            if size <= LARGEST_COPY {
                let copy = self.copy.get_or_insert_with(|| vec![0; size]);
                copy[part.start[0]..part.end[0]].copy_from_slice(&bytes[..length]);
            }
        }
        let (resource, sub) = (&object.resource, index as u32);
        let (length, slice) = (length as u32, slice as u32);
        // Direct3D cannot change parts of depths. AMD's driver says that it can for constants, but
        // then ignores it.
        let is_constants = object.binds & D3D11_BIND_CONSTANT_BUFFER.0 as u32 != 0;
        if self.about.is_depth() || is_constants {
            let format = self.about.format.store;
            let (size, shape, purpose) = (part.size(), self.about.shape, Purpose::Exchange);
            let (spare, _) = device.spare(shape, format, size, purpose, !is_constants)?;
            device.reach(&spare, D3D11_MAP_WRITE, |to, line, _| {
                for (row, from) in bytes[..slice as usize].chunks_exact(length as usize).enumerate() {
                    let to = unsafe { to.add(row * line) };
                    unsafe { to.copy_from_nonoverlapping(from.as_ptr(), from.len()) };
                }
            })?;
            let (x, all) = (part.start[0] as u32, area(&Cuboid::all(size)));
            let all = is_constants.then_some(&raw const all);
            unsafe { device.context.CopySubresourceRegion(resource, sub, x, 0, 0, &spare, 0, all) };
            return Ok(is_done);
        }
        let place = area(&part);
        let from = bytes.as_ptr().cast();
        unsafe {
            device.context.UpdateSubresource(resource, sub, Some(&place), from, length, slice);
        }
        Ok(is_done)
    }

    /// Has `take` see the lines of a part, like `write`.
    pub fn read<T: FnMut(usize, usize, &[u8]) -> bool>(
        &mut self,
        device: &Device,
        index: usize,
        part: &Cuboid,
        begin: impl FnOnce(&Cuboid) -> T,
    ) -> Result<bool> {
        if self.about.samples > 1 {
            return Ok(true);
        }
        let part = self.about.widen(index, part);
        let (length, rows) = self.about.rows(&part);
        let mut take = begin(&part);
        if let Some(copy) = &self.copy {
            return Ok(take(0, 0, &copy[part.start[0]..part.end[0]]));
        }
        let object = self.object(device)?;
        let about = &self.about;
        let (format, purpose, is_whole) =
            (about.format.store, Purpose::Exchange, about.is_whole());
        let (spare, _) = device.spare(about.shape, format, part.size(), purpose, is_whole)?;
        let (sub, place) = (index as u32, area(&part));
        let place = (!is_whole).then_some(&raw const place);
        unsafe {
            device.context.CopySubresourceRegion(&spare, 0, 0, 0, 0, &object.resource, sub, place);
        }
        let mut is_done = true;
        device.reach(&spare, D3D11_MAP_READ, |from, line, slice| {
            for z in 0..part.size()[2] {
                for row in 0..rows {
                    let from = unsafe { from.add(z * slice + row * line) };
                    is_done &= take(row, z, unsafe { std::slice::from_raw_parts(from, length) });
                }
            }
        })?;
        Ok(is_done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(format: u32, flags: u64, levels: u32, sides: u32, size: [u32; 3]) -> Order {
        let format = Format::of(format).unwrap();
        Order { format, flags, levels, sides, samples: 0, size, stride: 0 }
    }

    #[test]
    fn refuses_orders_that_make_no_sense() {
        let is_fine = |order: &Order| Surface::new(order).is_some();
        assert!(is_fine(&order(141, 0, 5, 1, [16, 16, 1])));
        assert!(!is_fine(&order(141, 0, 6, 1, [16, 16, 1])));
        assert!(!is_fine(&order(141, 0, 1, 1, [0, 16, 1])));
        assert!(!is_fine(&order(141, 0, 1, 1, [u32::MAX, u32::MAX, 1])));
        assert!(!is_fine(&order(141, 0, 1, u32::MAX, [4, 4, 1])));
        assert!(!is_fine(&order(141, CUBE, 1, 6, [4, 5, 1])));
        assert!(!is_fine(&order(141, CUBE, 1, 7, [4, 4, 1])));
        assert!(!is_fine(&order(141, VOLUME, 1, 2, [4, 4, 4])));
        assert!(!is_fine(&order(37, 0, 1, 1, [4, 4, 1])));
        assert!(!is_fine(&Order { samples: 4, ..order(141, 0, 2, 1, [4, 4, 1]) }));
        let cube = Surface::new(&order(141, CUBE, 2, 1, [4, 4, 1])).unwrap();
        assert_eq!((cube.index(5, 1), cube.index(6, 0), cube.index(0, 2)), (Some(11), None, None));
        assert_eq!(cube.about.byte_count(), 6 * (64 + 16));
    }

    #[test]
    fn finds_pictures_that_follow_each_other() {
        // Blocks of 4 pixels with 8 bytes, in two sizes for each of six sides
        let surface = Surface::new(&order(136, CUBE, 2, 6, [16, 16, 1])).unwrap();
        let part = Cuboid::within([8, 8, 1], [4, 4, 0], [4, 4, 1]).unwrap();
        let side = 4 * 4 * 8 + 2 * 2 * 8;
        assert_eq!(surface.about.place(3, &part, 0), [side + 4 * 4 * 8 + 2 * 8 + 8, 16, 32]);
        assert_eq!(surface.about.place(1, &part, 40), [4 * 40 + 2 * 8 + 8, 16, 32]);
        let part = surface.about.widen(0, &Cuboid { start: [5, 3, 0], end: [6, 9, 1] });
        assert_eq!(part, Cuboid { start: [4, 0, 0], end: [8, 12, 1] });
    }
}
