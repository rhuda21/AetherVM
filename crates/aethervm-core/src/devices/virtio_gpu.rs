pub use super::gfxstream::GpuScreen;
pub use super::svga3d::dx::CardScreen;
use super::edid;
use super::virtio_pci::VirtioDevice;
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use std::collections::HashMap;
use std::ops::Range;

pub(super) const CONTROL_QUEUE: usize = 0;
const HEADER_SIZE: usize = 24;
const FLAG_FENCE: u32 = 1;
const MAX_SCANOUTS: usize = 16;
pub(super) const BYTES_PER_PIXEL: usize = 4;
/// Limit on pixel data held for the guest, across all resources.
const MAX_RESOURCE_BYTES: usize = 512 << 20;
/// Largest request read from the guest; bounds the size of a backing page list.
const MAX_REQUEST_BYTES: usize = 4 << 20;

pub(super) const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub(super) const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub(super) const CMD_RESOURCE_UNREF: u32 = 0x0102;
pub(super) const CMD_SET_SCANOUT: u32 = 0x0103;
pub(super) const CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub(super) const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub(super) const CMD_ATTACH_BACKING: u32 = 0x0106;
pub(super) const CMD_DETACH_BACKING: u32 = 0x0107;

pub(super) const CMD_GET_EDID: u32 = 0x010A;
pub(super) const F_EDID: u64 = 1 << 1;

pub(super) const RESP_OK_NODATA: u32 = 0x1100;
pub(super) const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub(super) const RESP_OK_EDID: u32 = 0x1104;
pub(super) const ERR_UNSPEC: u32 = 0x1200;
const ERR_OUT_OF_MEMORY: u32 = 0x1201;
pub(super) const ERR_INVALID_SCANOUT: u32 = 0x1202;
pub(super) const ERR_INVALID_RESOURCE: u32 = 0x1203;
pub(super) const ERR_INVALID_CONTEXT: u32 = 0x1204;
pub(super) const ERR_INVALID_PARAMETER: u32 = 0x1205;

/// Where the guest's screen is shown.
pub trait Display: Send {
    /// The size in pixels that the guest should give its screen. It may change at any time.
    fn size(&self) -> (u32, u32);
    /// Whether the guest should see a monitor at all. That may change as well.
    fn is_plugged(&self) -> bool {
        true
    }
    /// Hands over what to call after `size` or `is_plugged` has changed.
    fn on_resize(&mut self, _announce: Box<dyn Fn() + Send + Sync>) {}
    /// Shows a new frame: tightly packed 32-bit pixels, bytes ordered blue, green, red, unused.
    fn present(&mut self, width: u32, height: u32, pixels: &[u8]);
    /// Like `present`, but only these rows differ from the frame before, which had the same size.
    fn present_rows(&mut self, width: u32, height: u32, pixels: &[u8], _changed: Range<usize>) {
        self.present(width, height, pixels);
    }
    /// Offers to show frames straight from the GPU. Returns whether the display does so from now
    /// on, instead of waiting for `present`.
    fn use_gpu_screen(&mut self, _screen: GpuScreen) -> bool {
        false
    }
    /// Tells how large the pictures on the GPU screen are, and how much of that, from the top left
    /// corner, is meant to be seen.
    fn crop_gpu_screen(&mut self, _picture: (u32, u32), _visible: (u32, u32)) {}
    /// Says whether what `present` gives should be seen instead of the GPU screen.
    fn cover_gpu_screen(&mut self, _is_covered: bool) {}
    /// Offers to show frames straight from the graphics card, for a guest with VMware's. Returns
    /// whether the display can do that whenever `show_card_screen` says so.
    fn use_card_screen(&mut self, _screen: CardScreen) -> bool {
        false
    }
    /// Shows the offered screen of this size from now on, or again what `present` gives.
    fn show_card_screen(&mut self, _size: Option<(u32, u32)>) {}
    /// Whether to describe the monitor to the guest, which then uses its exact size.
    fn is_described(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

struct Resource {
    width: usize,
    height: usize,
    /// Byte positions of blue, green and red within a pixel.
    bgr: [usize; 3],
    pixels: Vec<u8>,
    backing: Vec<Segment>,
}

/// A run of guest memory holding part of a resource, starting at byte `offset` of it.
struct Segment {
    offset: u64,
    gpa: u64,
    len: u64,
}

impl Resource {
    fn contains(&self, r: Rect) -> bool {
        r.x.checked_add(r.width).is_some_and(|end| end <= self.width)
            && r.y.checked_add(r.height).is_some_and(|end| end <= self.height)
    }

    /// Copies `rect` from the guest's backing pages, where it begins at byte `offset`.
    fn transfer(&mut self, mem: &GuestMemory, rect: Rect, offset: u64) -> Option<()> {
        let stride = self.width * BYTES_PER_PIXEL;
        for row in 0..rect.height {
            let start = (rect.y + row) * stride + rect.x * BYTES_PER_PIXEL;
            let line = &mut self.pixels[start..start + rect.width * BYTES_PER_PIXEL];
            let source = offset.checked_add((row * stride) as u64)?;
            read_backing(&self.backing, mem, source, line)?;
        }
        Some(())
    }
}

fn read_backing(
    backing: &[Segment],
    mem: &GuestMemory,
    mut offset: u64,
    mut out: &mut [u8],
) -> Option<()> {
    let mut index = backing.partition_point(|s| s.offset + s.len <= offset);
    while !out.is_empty() {
        let segment = backing.get(index)?;
        let skip = offset - segment.offset;
        let count = ((segment.len - skip) as usize).min(out.len());
        let (chunk, rest) = out.split_at_mut(count);
        mem.read_bytes((segment.gpa + skip) as usize, chunk);
        out = rest;
        offset += count as u64;
        index += 1;
    }
    Some(())
}

/// The configuration space, through which the guest learns that the screen has another size.
pub(super) struct ScreenConfig {
    bytes: [u8; 16],
    /// The size the guest was last told to look at
    size: (u32, u32),
}

impl ScreenConfig {
    const EVENTS: usize = 0;
    const CLEAR_EVENTS: usize = 4;
    const DISPLAY_CHANGED: u8 = 1;

    pub(super) fn new(size: (u32, u32), capability_sets: u32) -> Self {
        let mut bytes = [0; 16];
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes()); // Screens
        bytes[12..16].copy_from_slice(&capability_sets.to_le_bytes());
        Self { bytes, size }
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns whether the guest has to be told about this size.
    pub(super) fn update(&mut self, size: (u32, u32)) -> bool {
        if size == self.size {
            return false;
        }
        self.size = size;
        self.bytes[Self::EVENTS] |= Self::DISPLAY_CHANGED;
        true
    }

    pub(super) fn write(&mut self, offset: usize, bytes: &[u8]) {
        if let (Self::CLEAR_EVENTS, Some(events)) = (offset, bytes.first()) {
            self.bytes[Self::EVENTS] &= !events;
        }
    }
}

/// virtio-gpu device with one 2D screen. The guest renders with its CPUs; this copies its frames
/// out.
pub struct VirtioGpu {
    display: Box<dyn Display>,
    resources: HashMap<u32, Resource>,
    resource_bytes: usize,
    /// The resource on screen and the part of it that is visible.
    scanout: Option<(u32, Rect)>,
    frame: Vec<u8>,
    /// What `frame` shows
    frame_of: Option<(u32, Rect)>,
    config: ScreenConfig,
}

impl VirtioGpu {
    pub fn new(display: Box<dyn Display>) -> Self {
        let config = ScreenConfig::new(shown_size(&*display), 0);
        Self {
            display,
            resources: HashMap::new(),
            resource_bytes: 0,
            scanout: None,
            frame: Vec::new(),
            frame_of: None,
            config,
        }
    }

    /// Runs a control command. Returns the response type and any data following its header.
    fn execute(&mut self, mem: &GuestMemory, request: &Request) -> Result<(u32, Vec<u8>), u32> {
        match request.u32(0)? {
            CMD_GET_DISPLAY_INFO => return Ok((RESP_OK_DISPLAY_INFO, display_info(shown_size(&*self.display)))),
            CMD_GET_EDID => return Ok((RESP_OK_EDID, monitor(&*self.display)?)),
            CMD_RESOURCE_CREATE_2D => self.create_resource(request)?,
            CMD_RESOURCE_UNREF => self.remove_resource(request.u32(24)?)?,
            CMD_SET_SCANOUT => self.set_scanout(request)?,
            CMD_RESOURCE_FLUSH => self.flush(request)?,
            CMD_TRANSFER_TO_HOST_2D => {
                let rect = request.rect(24)?;
                let resource = self.resource(request.u32(48)?)?;
                if !resource.contains(rect) {
                    return Err(ERR_INVALID_PARAMETER);
                }
                resource
                    .transfer(mem, rect, request.u64(40)?)
                    .ok_or(ERR_INVALID_PARAMETER)?;
            }
            CMD_ATTACH_BACKING => self.attach_backing(mem, request)?,
            CMD_DETACH_BACKING => self.resource(request.u32(24)?)?.backing.clear(),
            _ => return Err(ERR_UNSPEC),
        }
        Ok((RESP_OK_NODATA, Vec::new()))
    }

    fn resource(&mut self, id: u32) -> Result<&mut Resource, u32> {
        self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE)
    }

    fn create_resource(&mut self, request: &Request) -> Result<(), u32> {
        let id = request.u32(24)?;
        if id == 0 || self.resources.contains_key(&id) {
            return Err(ERR_INVALID_RESOURCE);
        }
        let bgr = match request.u32(28)? {
            1 | 2 => [0, 1, 2],      // B8G8R8A8, B8G8R8X8
            3 | 4 => [3, 2, 1],      // A8R8G8B8, X8R8G8B8
            67 | 134 => [2, 1, 0],   // R8G8B8A8, R8G8B8X8
            68 | 121 => [1, 2, 3],   // X8B8G8R8, A8B8G8R8
            _ => return Err(ERR_INVALID_PARAMETER),
        };
        let (width, height) = (request.u32(32)? as usize, request.u32(36)? as usize);
        let size = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(BYTES_PER_PIXEL))
            .filter(|&size| size > 0)
            .ok_or(ERR_INVALID_PARAMETER)?;
        if size > MAX_RESOURCE_BYTES - self.resource_bytes {
            return Err(ERR_OUT_OF_MEMORY);
        }
        self.resource_bytes += size;
        let resource =
            Resource { width, height, bgr, pixels: vec![0; size], backing: Vec::new() };
        self.resources.insert(id, resource);
        Ok(())
    }

    fn remove_resource(&mut self, id: u32) -> Result<(), u32> {
        let resource = self.resources.remove(&id).ok_or(ERR_INVALID_RESOURCE)?;
        self.resource_bytes -= resource.pixels.len();
        self.frame_of = None; // Another one may get the same number.
        self.scanout = self.scanout.filter(|&(shown, _)| shown != id);
        Ok(())
    }

    fn attach_backing(&mut self, mem: &GuestMemory, request: &Request) -> Result<(), u32> {
        let count = request.u32(28)? as usize;
        let mut backing = Vec::new();
        let mut offset = 0;
        for i in 0..count {
            let entry = 32 + i * 16;
            let (gpa, len) = (request.u64(entry)?, request.u32(entry + 8)? as u64);
            if !mem.contains(gpa, len) {
                return Err(ERR_INVALID_PARAMETER);
            }
            backing.push(Segment { offset, gpa, len });
            offset += len;
        }
        self.resource(request.u32(24)?)?.backing = backing;
        Ok(())
    }

    fn set_scanout(&mut self, request: &Request) -> Result<(), u32> {
        let rect = request.rect(24)?;
        if request.u32(40)? != 0 {
            return Err(ERR_INVALID_SCANOUT);
        }
        let id = request.u32(44)?;
        if id == 0 {
            self.scanout = None; // Screen off
            return Ok(());
        }
        if rect.width == 0 || rect.height == 0 || !self.resource(id)?.contains(rect) {
            return Err(ERR_INVALID_PARAMETER);
        }
        self.scanout = Some((id, rect));
        Ok(())
    }

    fn flush(&mut self, request: &Request) -> Result<(), u32> {
        let id = request.u32(40)?;
        let resource = self.resources.get(&id).ok_or(ERR_INVALID_RESOURCE)?;
        let Some((_, rect)) = self.scanout.filter(|&(shown, _)| shown == id) else {
            return Ok(());
        };
        let line_size = rect.width * BYTES_PER_PIXEL;
        let is_new = self.frame_of != Some((id, rect));
        let rows = if is_new {
            self.frame_of = Some((id, rect));
            self.frame.clear();
            self.frame.resize(rect.height * line_size, 0xFF);
            0..rect.height
        } else {
            let changed = request.rect(24)?;
            let row = |y: usize| y.saturating_sub(rect.y).min(rect.height);
            row(changed.y)..row(changed.y.saturating_add(changed.height))
        };
        let [blue, green, red] = resource.bgr;
        for row in rows.clone() {
            let start = ((rect.y + row) * resource.width + rect.x) * BYTES_PER_PIXEL;
            let line = &resource.pixels[start..start + line_size];
            let target = &mut self.frame[row * line_size..][..line_size];
            if resource.bgr == [0, 1, 2] {
                target.copy_from_slice(line);
            } else {
                let pixels = target.chunks_exact_mut(BYTES_PER_PIXEL);
                for (target, p) in pixels.zip(line.chunks_exact(BYTES_PER_PIXEL)) {
                    target.copy_from_slice(&[p[blue], p[green], p[red], 0xFF]);
                }
            }
        }
        let (width, height) = (rect.width as u32, rect.height as u32);
        if is_new {
            self.display.present(width, height, &self.frame);
        } else if !rows.is_empty() {
            self.display.present_rows(width, height, &self.frame, rows);
        }
        Ok(())
    }
}

/// The byte positions of blue, green and red within a pixel of a virtio-gpu format.
pub(super) fn color_order(format: u32) -> Option<[usize; 3]> {
    Some(match format {
        1 | 2 => [0, 1, 2],    // B8G8R8A8, B8G8R8X8
        3 | 4 => [3, 2, 1],    // A8R8G8B8, X8R8G8B8
        67 | 134 => [2, 1, 0], // R8G8B8A8, R8G8B8X8
        68 | 121 => [1, 2, 3], // X8B8G8R8, A8B8G8R8
        _ => return None,
    })
}

/// The features that depend on the display.
pub(super) fn monitor_feature(display: &dyn Display) -> u64 {
    if monitor(display).is_ok() { F_EDID } else { 0 }
}

/// The answer to a request for the monitor's description.
pub(super) fn monitor(display: &dyn Display) -> Result<Vec<u8>, u32> {
    let (width, height) = display.size();
    let edid = Some(display)
        .filter(|display| display.is_described())
        .and_then(|_| edid::describe(width, height))
        .ok_or(ERR_UNSPEC)?;
    let mut answer = vec![0u8; 8 + 1024];
    answer[0..4].copy_from_slice(&(edid.len() as u32).to_le_bytes());
    answer[8..8 + edid.len()].copy_from_slice(&edid);
    Ok(answer)
}

/// The size of the monitor, or nothing if there is none.
pub(super) fn shown_size(display: &dyn Display) -> (u32, u32) {
    if display.is_plugged() { display.size() } else { (0, 0) }
}

/// Describes the only screen, which is on unless its size is 0.
pub(super) fn display_info((width, height): (u32, u32)) -> Vec<u8> {
    let mut info = vec![0u8; MAX_SCANOUTS * 24];
    for (i, value) in [0, 0, width, height, (width > 0) as u32].into_iter().enumerate() {
        info[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    info
}

impl VirtioDevice for VirtioGpu {
    /// The firmware's pictures must not be in the way of the system's. The screen keeps the last
    /// one until there is another.
    fn reset(&mut self, _mem: &GuestMemory) {
        self.resources.clear();
        self.resource_bytes = 0;
        self.scanout = None;
        self.frame_of = None;
    }

    fn device_type(&self) -> u16 {
        16
    }

    fn pci_class(&self) -> u32 {
        0x03_8000 // Display controller, not VGA compatible
    }

    fn features(&self) -> u64 {
        monitor_feature(&*self.display)
    }

    fn config(&self) -> &[u8] {
        self.config.bytes()
    }

    fn write_config(&mut self, offset: usize, bytes: &[u8]) {
        self.config.write(offset, bytes);
    }

    fn take_config_change(&mut self) -> bool {
        self.config.update(shown_size(&*self.display))
    }

    fn queue_count(&self) -> usize {
        2 // Control and cursor
    }

    fn process(
        &mut self,
        queue: usize,
        mem: &GuestMemory,
        _head: u16,
        chain: &[Descriptor],
    ) -> Option<u32> {
        let request = Request::read(mem, chain);
        let result = if queue == CONTROL_QUEUE {
            self.execute(mem, &request)
        } else {
            Ok((RESP_OK_NODATA, Vec::new())) // Android never shows a hardware cursor
        };
        let (kind, data) = result.unwrap_or_else(|error| {
            let command = request.u32(0).unwrap_or(0);
            eprintln!("[AetherVM] virtio-gpu command {command:#x} failed: {error:#x}");
            (error, Vec::new())
        });

        Some(write_response(mem, chain, &request, kind, data))
    }
}

/// Writes the answer to `request` and returns its size.
pub(super) fn write_response(
    mem: &GuestMemory,
    chain: &[Descriptor],
    request: &Request,
    kind: u32,
    data: Vec<u8>,
) -> u32 {
    let mut response = vec![0u8; HEADER_SIZE];
    response[0..4].copy_from_slice(&kind.to_le_bytes());
    // Echoing the fence tells the driver that the request is complete.
    if let Some(fence) = request.fence() {
        response[4..HEADER_SIZE].copy_from_slice(fence);
    }
    response.extend(data);
    write_chain(mem, chain, &response)
}

/// The device-readable part of a command, gathered from its descriptors.
pub(super) struct Request(Vec<u8>);

impl Request {
    pub(super) fn read(mem: &GuestMemory, chain: &[Descriptor]) -> Self {
        let mut bytes = Vec::new();
        for desc in chain.iter().filter(|d| !d.device_writable()) {
            let start = bytes.len();
            let len = (desc.len as usize).min(MAX_REQUEST_BYTES - start);
            bytes.resize(start + len, 0);
            mem.read_bytes(desc.addr as usize, &mut bytes[start..]);
        }
        Self(bytes)
    }

    pub(super) fn u32(&self, offset: usize) -> Result<u32, u32> {
        let bytes = self.0.get(offset..offset + 4).ok_or(ERR_INVALID_PARAMETER)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    pub(super) fn u64(&self, offset: usize) -> Result<u64, u32> {
        Ok(self.u32(offset)? as u64 | (self.u32(offset + 4)? as u64) << 32)
    }

    pub(super) fn u32s<const N: usize>(&self, offset: usize) -> Result<[u32; N], u32> {
        let mut values = [0; N];
        for (i, value) in values.iter_mut().enumerate() {
            *value = self.u32(offset + i * 4)?;
        }
        Ok(values)
    }

    pub(super) fn bytes(&self, offset: usize, len: usize) -> Result<&[u8], u32> {
        self.0.get(offset..).and_then(|rest| rest.get(..len)).ok_or(ERR_INVALID_PARAMETER)
    }

    fn rect(&self, offset: usize) -> Result<Rect, u32> {
        Ok(Rect {
            x: self.u32(offset)? as usize,
            y: self.u32(offset + 4)? as usize,
            width: self.u32(offset + 8)? as usize,
            height: self.u32(offset + 12)? as usize,
        })
    }

    /// The header fields after the type, if they request a fence.
    pub(super) fn fence(&self) -> Option<&[u8]> {
        let fenced = self.u32(4).ok()? & FLAG_FENCE != 0;
        self.0.get(4..HEADER_SIZE).filter(|_| fenced)
    }
}

/// Writes `data` across the device-writable descriptors and returns the bytes written.
fn write_chain(mem: &GuestMemory, chain: &[Descriptor], mut data: &[u8]) -> u32 {
    let mut written = 0;
    for desc in chain.iter().filter(|d| d.device_writable()) {
        let (part, rest) = data.split_at(data.len().min(desc.len as usize));
        mem.write_bytes(desc.addr as usize, part);
        written += part.len() as u32;
        data = rest;
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_monitor_can_be_unplugged() {
        struct Monitor(bool);
        impl Display for Monitor {
            fn size(&self) -> (u32, u32) {
                (800, 600)
            }
            fn is_plugged(&self) -> bool {
                self.0
            }
            fn present(&mut self, _: u32, _: u32, _: &[u8]) {}
        }
        let info = |plugged| display_info(shown_size(&Monitor(plugged)))[8..20].to_vec();
        assert_eq!(info(true), [32, 3, 0, 0, 88, 2, 0, 0, 1, 0, 0, 0]);
        assert_eq!(info(false), [0; 12]);
        let mut config = ScreenConfig::new(shown_size(&Monitor(true)), 0);
        assert!(config.update(shown_size(&Monitor(false))));
        assert!(config.update(shown_size(&Monitor(true))));
    }

    #[test]
    fn a_new_size_is_announced_once() {
        let mut config = ScreenConfig::new((1280, 800), 0);
        assert!(!config.update((1280, 800)));
        assert!(config.update((1000, 700)));
        assert!(!config.update((1000, 700)));
        assert_eq!(config.bytes()[..4], [1, 0, 0, 0]);
        config.write(4, &[1, 0, 0, 0]);
        assert_eq!(config.bytes(), [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    }
}
