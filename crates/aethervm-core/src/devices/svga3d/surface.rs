//! Pictures and lists of vertices that the guest has the graphics card keep. Each has a copy in the
//! host's memory in the guest's layout. The graphics card gets its own once it needs one.

use super::device::{rect, Device, Format};
use std::ops::Range;
use std::ptr::{null, null_mut};
use windows::core::{Interface, Result};
use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL, POINT};
use windows::Win32::Graphics::Direct3D9::*;

/// A part of a picture, in pixels
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cuboid {
    pub start: [usize; 3],
    pub end: [usize; 3],
}

impl Cuboid {
    /// The part of `size` that starts at `start` and has at most `extent` pixels.
    pub fn within(size: [usize; 3], start: [u32; 3], extent: [u32; 3]) -> Option<Self> {
        let start = start.map(|val| val as usize);
        let end = [0, 1, 2].map(|i| size[i].min(start[i].saturating_add(extent[i] as usize)));
        (0..3).all(|i| start[i] < end[i]).then_some(Self { start, end })
    }

    pub fn all(size: [usize; 3]) -> Self {
        Self { start: [0; 3], end: size }
    }

    fn with(self, other: Self) -> Self {
        Self {
            start: [0, 1, 2].map(|i| self.start[i].min(other.start[i])),
            end: [0, 1, 2].map(|i| self.end[i].max(other.end[i])),
        }
    }

    pub fn size(&self) -> [usize; 3] {
        [0, 1, 2].map(|i| self.end[i] - self.start[i])
    }
}

/// One picture of a surface, which can have several sizes and sides
pub struct Image {
    pub size: [usize; 3],
    /// Bytes for each line of blocks
    line: usize,
    /// How many lines of blocks there are at each depth
    lines: usize,
    /// Empty until something is written
    bytes: Vec<u8>,
    /// What the graphics card does not have yet
    dirty: Option<Cuboid>,
    /// Whether the graphics card has drawn something that is not in `bytes`
    is_newer_there: bool,
}

impl Image {
    fn new(size: [usize; 3], format: &Format) -> Self {
        let line = size[0].div_ceil(format.block) * format.bytes;
        let lines = size[1].div_ceil(format.block);
        Self { size, line, lines, bytes: Vec::new(), dirty: None, is_newer_there: false }
    }

    fn byte_count(&self) -> usize {
        self.line * self.lines * self.size[2]
    }

    fn fill(&mut self) {
        self.bytes.resize(self.byte_count(), 0);
    }

    /// Whether nothing was ever put into it
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty() && !self.is_newer_there
    }

    pub fn is_newer_there(&self) -> bool {
        self.is_newer_there
    }
}

enum Object {
    Flat(IDirect3DTexture9),
    Cube(IDirect3DCubeTexture9),
    Volume(IDirect3DVolumeTexture9),
}

/// What the graphics card uses the bytes of a buffer for
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    Vertices,
    Indices16,
    Indices32,
}

#[derive(Clone)]
pub enum BufferObject {
    Vertices(IDirect3DVertexBuffer9),
    Indices(IDirect3DIndexBuffer9),
}

struct Buffer {
    role: Role,
    object: BufferObject,
    /// What the guest has written that is not there yet
    stale: Range<usize>,
    /// What is there and may be in use
    filled: Range<usize>,
    /// Whether something else may be in use that nobody needs afterwards
    is_spent: bool,
}

pub struct Surface {
    pub format: Format,
    is_cube: bool,
    levels: usize,
    /// All sizes of the first side, then those of the next
    pub images: Vec<Image>,
    object: Option<Object>,
    can_be_target: bool,
    buffers: Vec<Buffer>,
}

fn join(a: &Range<usize>, b: &Range<usize>) -> Range<usize> {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.clone(),
        (_, true) => a.clone(),
        _ => a.start.min(b.start)..a.end.max(b.end),
    }
}

/// Larger ones are certainly nonsense.
const LARGEST_SIDE: u32 = 16384;

impl Surface {
    /// `sizes` has the sizes of all pictures, those of the first side first.
    pub fn new(format: Format, is_cube: bool, levels: usize, sizes: &[[u32; 3]]) -> Option<Self> {
        let sides = if is_cube { 6 } else { 1 };
        if levels == 0 || levels > 15 || sizes.len() != levels * sides {
            return None;
        }
        let largest = if format.is_buffer() { i32::MAX as u32 } else { LARGEST_SIDE };
        let is_fine = |size: &[u32; 3]| {
            let all: u64 = size.iter().map(|&side| side as u64).product();
            size.iter().all(|side| (1..=largest).contains(side)) && all <= i32::MAX as u64 / 16
        };
        // Each picture is half as large as the one before.
        let follows = |(i, size): (usize, &[u32; 3])| {
            *size == sizes[0].map(|side| (side >> (i % levels)).max(1))
        };
        if !sizes.iter().all(is_fine) || !sizes.iter().enumerate().all(follows) {
            return None;
        }
        let [width, height, depth] = sizes[0];
        if is_cube && (width != height || depth != 1) {
            return None;
        }
        let make = |size: &[u32; 3]| Image::new(size.map(|side| side as usize), &format);
        let images = sizes.iter().map(make).collect();
        let (object, can_be_target, buffers) = (None, false, Vec::new());
        Some(Self { format, is_cube, levels, images, object, can_be_target, buffers })
    }

    pub fn byte_count(&self) -> usize {
        self.images.iter().map(Image::byte_count).sum()
    }

    /// Which picture is meant by a side and a level.
    pub fn index(&self, side: u32, level: u32) -> Option<usize> {
        let (side, level) = (side as usize, level as usize);
        let index = side.checked_mul(self.levels)?.checked_add(level)?;
        (level < self.levels && index < self.images.len()).then_some(index)
    }

    /// Where the lines of a part are, as the offset of each and its length. Blocks that are partly
    /// inside count.
    fn lines(&self, index: usize, part: &Cuboid) -> (impl Iterator<Item = usize>, usize) {
        let (image, Format { block, bytes, .. }) = (&self.images[index], self.format);
        let first = part.start[0] / block * bytes;
        let length = part.end[0].div_ceil(block) * bytes - first;
        let rows = part.start[1] / block..part.end[1].div_ceil(block);
        let (line, slice) = (image.line, image.line * image.lines);
        let starts = (part.start[2]..part.end[2])
            .flat_map(move |z| rows.clone().map(move |y| z * slice + y * line + first));
        (starts, length)
    }

    /// Where a part of a picture is if all pictures follow each other: the offset, the bytes for each
    /// line, and those for each depth. `first_line` is that of the largest pictures, or 0 if theirs
    /// has no room between lines.
    pub fn place(&self, index: usize, part: &Cuboid, first_line: usize) -> [usize; 3] {
        let line = |i: usize| match first_line {
            0 => self.images[i].line,
            _ if i % self.levels == 0 => first_line,
            _ => self.images[i].line,
        };
        let slice = |i: usize| line(i) * self.images[i].lines;
        let before: usize = (0..index).map(|i| slice(i) * self.images[i].size[2]).sum();
        let Format { block, bytes, .. } = self.format;
        let [x, y, z] = part.start;
        let start = before + z * slice(index) + y / block * line(index) + x / block * bytes;
        [start, line(index), slice(index)]
    }

    /// Has `write` fill the lines of a part. It gets the number of the line within the slice, that of
    /// the slice, and the bytes.
    pub fn write(
        &mut self,
        device: &Device,
        index: usize,
        part: &Cuboid,
        is_fresh: bool,
        mut write: impl FnMut(usize, usize, &mut [u8]) -> bool,
    ) -> bool {
        let covers_all = *part == Cuboid::all(self.images[index].size);
        if self.images[index].is_newer_there && self.images[index].dirty.is_some() {
            // Otherwise the parts between both would overwrite what was drawn.
            _ = self.upload_image(device, index);
        }
        self.images[index].fill();
        let (starts, length) = self.lines(index, part);
        let per_slice = part.end[1].div_ceil(self.format.block) - part.start[1] / self.format.block;
        let mut is_done = true;
        for (i, start) in starts.enumerate() {
            let line = &mut self.images[index].bytes[start..start + length];
            is_done &= write(i % per_slice, i / per_slice, line);
        }
        let image = &mut self.images[index];
        image.is_newer_there &= !covers_all;
        if self.format.is_buffer() {
            let written = part.start[0]..part.end[0];
            for buffer in &mut self.buffers {
                if is_fresh {
                    // The guest needs nothing of what was there before.
                    (buffer.stale, buffer.filled, buffer.is_spent) = (0..0, 0..0, true);
                }
                buffer.stale = join(&buffer.stale, &written);
            }
        } else {
            image.dirty = Some(image.dirty.map_or(*part, |old| old.with(*part)));
        }
        is_done
    }

    /// Has `read` see the lines of a part, like `write`.
    pub fn read(
        &mut self,
        device: &Device,
        index: usize,
        part: &Cuboid,
        mut read: impl FnMut(usize, usize, &[u8]) -> bool,
    ) -> Result<bool> {
        self.download(device, index)?;
        self.images[index].fill();
        let (starts, length) = self.lines(index, part);
        let per_slice = part.end[1].div_ceil(self.format.block) - part.start[1] / self.format.block;
        let mut is_done = true;
        for (i, start) in starts.enumerate() {
            let line = &self.images[index].bytes[start..start + length];
            is_done &= read(i % per_slice, i / per_slice, line);
        }
        Ok(is_done)
    }

    fn make_object(&mut self, device: &Device) -> Result<()> {
        if self.object.is_some() {
            return Ok(());
        }
        let Format { kind, block, is_depth, .. } = self.format;
        let [width, height, depth] = self.images[0].size.map(|side| side as u32);
        let levels = self.levels as u32;
        let is_volume = depth > 1;
        // Some kinds cannot be copied to in parts, but the memory of these can be reached.
        let usage = if is_depth {
            D3DUSAGE_DEPTHSTENCIL
        } else if is_volume || block > 1 {
            D3DUSAGE_DYNAMIC
        } else if device.can_render(kind, self.is_cube) {
            self.can_be_target = true;
            D3DUSAGE_RENDERTARGET
        } else {
            0
        };
        let (usage, pool, host) = (usage as u32, D3DPOOL_DEFAULT, &device.device);
        self.object = Some(unsafe {
            if self.is_cube {
                let mut cube = None;
                host.CreateCubeTexture(width, levels, usage, kind, pool, &mut cube, null_mut())?;
                Object::Cube(cube.ok_or(E_FAIL)?)
            } else if is_volume {
                let mut volume = None;
                let made = &mut volume;
                host.CreateVolumeTexture(
                    width, height, depth, levels, usage, kind, pool, made, null_mut(),
                )?;
                Object::Volume(volume.ok_or(E_FAIL)?)
            } else {
                let mut flat = None;
                let made = &mut flat;
                host.CreateTexture(width, height, levels, usage, kind, pool, made, null_mut())?;
                Object::Flat(flat.ok_or(E_FAIL)?)
            }
        });
        Ok(())
    }

    /// The picture in the graphics card, without looking whether it has everything.
    fn host_surface(&self, index: usize) -> Result<IDirect3DSurface9> {
        let level = (index % self.levels) as u32;
        match self.object.as_ref().ok_or(E_FAIL)? {
            Object::Flat(flat) => unsafe { flat.GetSurfaceLevel(level) },
            Object::Cube(cube) => unsafe {
                cube.GetCubeMapSurface(D3DCUBEMAP_FACES((index / self.levels) as i32), level)
            },
            Object::Volume(_) => Err(E_NOTIMPL.into()),
        }
    }

    fn upload_image(&mut self, device: &Device, index: usize) -> Result<()> {
        self.make_object(device)?;
        let Some(part) = self.images[index].dirty.take() else { return Ok(()) };
        if self.format.is_depth {
            return Ok(()); // There is no way, and guests start by clearing it.
        }
        let Format { kind, block, .. } = self.format;
        let image = &self.images[index];
        // Whole blocks, or up to the end
        let round = |i: usize| part.start[i] / block * block;
        let part = Cuboid {
            start: [round(0), round(1), part.start[2]],
            end: [0, 1, 2].map(|i| match i {
                2 => part.end[2],
                _ => part.end[i].next_multiple_of(block).min(image.size[i]),
            }),
        };
        let (starts, length) = self.lines(index, &part);
        let rows = part.end[1].div_ceil(block) - part.start[1] / block;
        let copy = |to: *mut u8, line: i32, slice: i32| {
            for (i, start) in starts.enumerate() {
                let to_start = i / rows * slice as usize + i % rows * line as usize;
                let from = &image.bytes[start..start + length];
                unsafe { to.add(to_start).copy_from_nonoverlapping(from.as_ptr(), length) };
            }
        };
        let level = (index % self.levels) as u32;
        let area = rect(part.start[0], part.start[1], part.end[0], part.end[1]);
        let mut locked = D3DLOCKED_RECT::default();
        unsafe {
            match self.object.as_ref().ok_or(E_FAIL)? {
                Object::Volume(volume) => {
                    let place = D3DBOX {
                        Left: part.start[0] as u32,
                        Top: part.start[1] as u32,
                        Right: part.end[0] as u32,
                        Bottom: part.end[1] as u32,
                        Front: part.start[2] as u32,
                        Back: part.end[2] as u32,
                    };
                    let mut locked = D3DLOCKED_BOX::default();
                    volume.LockBox(level, &mut locked, &place, 0)?;
                    copy(locked.pBits.cast(), locked.RowPitch, locked.SlicePitch);
                    volume.UnlockBox(level)
                }
                Object::Flat(flat) if block > 1 => {
                    flat.LockRect(level, &mut locked, &area, 0)?;
                    copy(locked.pBits.cast(), locked.Pitch, 0);
                    flat.UnlockRect(level)
                }
                Object::Cube(cube) if block > 1 => {
                    let side = D3DCUBEMAP_FACES((index / self.levels) as i32);
                    cube.LockRect(side, level, &mut locked, &area, 0)?;
                    copy(locked.pBits.cast(), locked.Pitch, 0);
                    cube.UnlockRect(side, level)
                }
                _ => {
                    // Few different sizes, so that they can be used again
                    let [width, height, _] = part.size();
                    let round = |side: usize| side.next_power_of_two().max(16) as u32;
                    let spare = device.spare(kind, round(width), round(height))?;
                    spare.LockRect(&mut locked, null(), 0)?;
                    copy(locked.pBits.cast(), locked.Pitch, 0);
                    spare.UnlockRect()?;
                    let to = POINT { x: area.left, y: area.top };
                    let host = self.host_surface(index)?;
                    device.device.UpdateSurface(&spare, &rect(0, 0, width, height), &host, &to)
                }
            }
        }
    }

    /// Takes over what the graphics card has drawn.
    fn download(&mut self, device: &Device, index: usize) -> Result<()> {
        if !self.images[index].is_newer_there || self.format.is_depth {
            return Ok(());
        }
        self.upload_image(device, index)?;
        let from = self.host_surface(index)?;
        let image = &mut self.images[index];
        image.fill();
        let length = image.line;
        device.read_back(&from, |bytes, line| {
            for (to, from) in image.bytes.chunks_exact_mut(length).zip(bytes.chunks(line)) {
                to.copy_from_slice(&from[..length]);
            }
        })?;
        image.is_newer_there = false;
        Ok(())
    }

    /// Gives all of it to be used as a texture.
    pub fn texture(&mut self, device: &Device) -> Result<IDirect3DBaseTexture9> {
        self.make_object(device)?;
        for index in 0..self.images.len() {
            if self.images[index].dirty.is_some() {
                self.upload_image(device, index)?;
            }
        }
        match self.object.as_ref().ok_or(E_FAIL)? {
            Object::Flat(flat) => flat.cast(),
            Object::Cube(cube) => cube.cast(),
            Object::Volume(volume) => volume.cast(),
        }
    }

    /// Whether the graphics card can draw into it or copy into it.
    pub fn is_target(&mut self, device: &Device) -> bool {
        !self.format.is_buffer() && self.make_object(device).is_ok() && self.can_be_target
    }

    /// Gives a picture for the graphics card to copy from.
    pub fn source(&mut self, device: &Device, index: usize) -> Result<IDirect3DSurface9> {
        self.upload_image(device, index)?;
        self.host_surface(index)
    }

    /// Gives a picture for the graphics card to draw into.
    pub fn target(&mut self, device: &Device, index: usize) -> Result<IDirect3DSurface9> {
        let surface = self.source(device, index)?;
        self.images[index].is_newer_there = true;
        Ok(surface)
    }

    /// Remembers that the graphics card draws into a picture again.
    pub fn draw_again(&mut self, device: &Device, index: usize) -> Result<()> {
        if self.images[index].dirty.is_some() {
            self.upload_image(device, index)?;
        }
        self.images[index].is_newer_there = true;
        Ok(())
    }

    /// Gives its bytes as vertices or their numbers.
    pub fn buffer(&mut self, device: &Device, role: Role) -> Result<BufferObject> {
        if !self.format.is_buffer() {
            return Err(E_FAIL.into());
        }
        self.images[0].fill();
        let bytes = &self.images[0].bytes;
        let position = self.buffers.iter().position(|buffer| buffer.role == role);
        let position = match position {
            Some(position) => position,
            None => {
                let object = make_buffer(device, role, bytes.len() as u32)?;
                let new = Buffer { role, object, stale: 0..bytes.len(), filled: 0..0, is_spent: false };
                self.buffers.push(new);
                self.buffers.len() - 1
            }
        };
        let buffer = &mut self.buffers[position];
        if !buffer.stale.is_empty() {
            let Range { start, end } = buffer.stale.clone();
            // What is in use must not change, so then all goes into a new place.
            let is_apart = end <= buffer.filled.start || start >= buffer.filled.end;
            let (part, flags) = match is_apart && !buffer.is_spent {
                true => (start..end, D3DLOCK_NOOVERWRITE),
                false => (join(&buffer.filled, &buffer.stale), D3DLOCK_DISCARD),
            };
            let from = &bytes[part.clone()];
            let (at, size, flags) = (part.start as u32, part.len() as u32, flags as u32);
            let mut to = null_mut();
            unsafe {
                match &buffer.object {
                    BufferObject::Vertices(object) => {
                        object.Lock(at, size, &mut to, flags)?;
                        to.cast::<u8>().copy_from_nonoverlapping(from.as_ptr(), from.len());
                        object.Unlock()?;
                    }
                    BufferObject::Indices(object) => {
                        object.Lock(at, size, &mut to, flags)?;
                        to.cast::<u8>().copy_from_nonoverlapping(from.as_ptr(), from.len());
                        object.Unlock()?;
                    }
                }
            }
            buffer.filled = join(&buffer.filled, &part);
            (buffer.stale, buffer.is_spent) = (0..0, false);
        }
        Ok(buffer.object.clone())
    }
}

fn make_buffer(device: &Device, role: Role, size: u32) -> Result<BufferObject> {
    let usage = (D3DUSAGE_DYNAMIC | D3DUSAGE_WRITEONLY) as u32;
    let (pool, host) = (D3DPOOL_DEFAULT, &device.device);
    let format = match role {
        Role::Vertices => {
            let mut buffer = None;
            unsafe { host.CreateVertexBuffer(size, usage, 0, pool, &mut buffer, null_mut()) }?;
            return Ok(BufferObject::Vertices(buffer.ok_or(E_FAIL)?));
        }
        Role::Indices16 => D3DFMT_INDEX16,
        Role::Indices32 => D3DFMT_INDEX32,
    };
    let mut buffer = None;
    unsafe { host.CreateIndexBuffer(size, usage, format, pool, &mut buffer, null_mut()) }?;
    Ok(BufferObject::Indices(buffer.ok_or(E_FAIL)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_sizes_that_make_no_sense() {
        let new = |format, is_cube, levels, sizes: &[[u32; 3]]| {
            Surface::new(Format::of(format).unwrap(), is_cube, levels, sizes)
        };
        assert_eq!(new(2, false, 2, &[[5, 3, 1], [2, 1, 1]]).unwrap().byte_count(), 60 + 8);
        assert_eq!(new(15, false, 1, &[[5, 3, 1]]).unwrap().byte_count(), 16);
        assert_eq!(new(37, false, 1, &[[100, 1, 1]]).unwrap().byte_count(), 100);
        assert!(new(2, false, 2, &[[5, 3, 1], [5, 3, 1]]).is_none());
        assert!(new(2, false, 0, &[]).is_none());
        assert!(new(2, false, 1, &[[0, 3, 1]]).is_none());
        assert!(new(2, false, 1, &[[u32::MAX, u32::MAX, 1]]).is_none());
        assert!(new(2, true, 1, &[[4, 4, 1]; 5]).is_none());
        assert!(new(2, true, 1, &[[4, 5, 1]; 6]).is_none());
        let cube = new(2, true, 2, &[[4, 4, 1], [2, 2, 1]].repeat(6)).unwrap();
        assert_eq!(cube.index(5, 1), Some(11));
        assert_eq!((cube.index(6, 0), cube.index(0, 2), cube.index(u32::MAX, 0)), (None, None, None));
    }

    #[test]
    fn finds_pictures_that_follow_each_other() {
        // Blocks of 4 pixels with 8 bytes, in two sizes for each of six sides
        let format = Format::of(15).unwrap();
        let sizes: Vec<_> = (0..12).map(|i| [16 >> (i % 2), 16 >> (i % 2), 1]).collect();
        let surface = Surface::new(format, true, 2, &sizes).unwrap();
        let part = Cuboid::within([8, 8, 1], [4, 4, 0], [4, 4, 1]).unwrap();
        let side = 4 * 4 * 8 + 2 * 2 * 8;
        assert_eq!(surface.place(3, &part, 0), [side + 4 * 4 * 8 + 2 * 8 + 8, 16, 32]);
        assert_eq!(surface.place(1, &part, 40), [4 * 40 + 2 * 8 + 8, 16, 32]);
    }

    #[test]
    fn finds_the_lines_of_a_part() {
        let size = [[10, 6, 2]];
        let surface = Surface::new(Format::of(2).unwrap(), false, 1, &size).unwrap();
        let part = Cuboid::within([10, 6, 2], [8, 4, 1], [100, 1, 1]).unwrap();
        let (starts, length) = surface.lines(0, &part);
        assert_eq!((starts.collect::<Vec<_>>(), length), (vec![240 + 160 + 32], 8));
        let surface = Surface::new(Format::of(15).unwrap(), false, 1, &[[10, 6, 1]]).unwrap();
        let part = Cuboid::within([10, 6, 1], [4, 0, 0], [6, 6, 1]).unwrap();
        let (starts, length) = surface.lines(0, &part);
        assert_eq!((starts.collect::<Vec<_>>(), length), (vec![8, 32], 16));
        assert_eq!(Cuboid::within([10, 6, 1], [10, 0, 0], [1, 1, 1]), None);
        assert_eq!(Cuboid::within([10, 6, 1], [u32::MAX, 0, 0], [u32::MAX, 1, 1]), None);
    }
}
