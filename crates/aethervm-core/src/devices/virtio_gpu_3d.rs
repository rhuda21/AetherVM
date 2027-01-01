use super::gfxstream::{BlobArgs, Fence, Gfxstream, IoVec, ResourceArgs, FENCE, FENCE_RING_INDEX};
use super::pci::SHARED_MEMORY_BASE;
use super::virtio_gpu::*;
use super::virtio_pci::{SharedMemory, VirtioDevice};
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use std::collections::HashMap;

const F_VIRGL: u64 = 1 << 0;
const F_RESOURCE_BLOB: u64 = 1 << 3;
const F_CONTEXT_INIT: u64 = 1 << 4;

const CMD_GET_CAPSET_INFO: u32 = 0x0108;
const CMD_GET_CAPSET: u32 = 0x0109;
const CMD_CREATE_BLOB: u32 = 0x010C;
const CMD_CTX_CREATE: u32 = 0x0200;
const CMD_CTX_DESTROY: u32 = 0x0201;
const CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
const CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
const CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
const CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const CMD_SUBMIT_3D: u32 = 0x0207;
const CMD_MAP_BLOB: u32 = 0x0208;
const CMD_UNMAP_BLOB: u32 = 0x0209;

const RESP_OK_CAPSET_INFO: u32 = 0x1102;
const RESP_OK_CAPSET: u32 = 0x1103;
const RESP_OK_MAP_INFO: u32 = 0x1106;

/// The capability set of guests that send Vulkan calls.
const CAPSET_VULKAN: u32 = 3;

const BLOB_MEM_GUEST: u32 = 1;
const TARGET_TEXTURE_2D: u32 = 2;
const BIND_RENDER_TARGET: u32 = 1 << 1;
const BIND_LINEAR: u32 = 1 << 22;

const PAGE_SIZE: u64 = 0x1000;
const SHARED_MEMORY: SharedMemory = SharedMemory { id: 1, size: 8 << 30 };

struct Resource {
    format: u32,
    width: u32,
    height: u32,
    /// Whether the renderer knows it. It does not need to see blobs in guest memory.
    in_renderer: bool,
    /// Where the guest sees its memory: address and size.
    mapping: Option<(u64, u64)>,
}

/// A request that is answered once the GPU reaches a fence.
struct Waiting {
    head: u16,
    written: u32,
    fence: Fence,
}

/// virtio-gpu device that passes the guest's Vulkan calls to the host GPU.
pub struct VirtioGpu3d {
    display: Box<dyn Display>,
    /// Whether the renderer shows the frames itself.
    on_gpu_screen: bool,
    /// The size of the pictures shown, and of their visible part from the top left corner
    crop: ((u32, u32), (u32, u32)),
    /// Whether the monitor has yet to refresh since the last frame.
    showing: bool,
    /// Whether the guest has flushed a newer frame meanwhile.
    frame_waiting: bool,
    renderer: Gfxstream,
    /// The address of the shared memory window
    shared_memory: u64,
    resources: HashMap<u32, Resource>,
    contexts: Vec<u32>,
    /// The resource on screen.
    scanout: Option<u32>,
    waiting: Vec<Waiting>,
    frame: Vec<u8>,
    config: ScreenConfig,
}

/// An error code for the guest, and a message for the log.
struct Failure(u32, String);

impl From<u32> for Failure {
    fn from(code: u32) -> Self {
        Self(code, String::new())
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self(ERR_UNSPEC, message)
    }
}

type Response = Result<(u32, Vec<u8>), Failure>;

impl VirtioGpu3d {
    pub fn new(mut display: Box<dyn Display>, renderer: Gfxstream) -> Self {
        let config = ScreenConfig::new(shown_size(&*display), 1);
        let on_gpu_screen =
            renderer.screen().is_some_and(|screen| display.use_gpu_screen(screen));
        Self {
            display,
            on_gpu_screen,
            crop: Default::default(),
            showing: false,
            frame_waiting: false,
            renderer,
            shared_memory: SHARED_MEMORY_BASE,
            resources: HashMap::new(),
            contexts: Vec::new(),
            scanout: None,
            waiting: Vec::new(),
            frame: Vec::new(),
            config,
        }
    }

    fn execute(&mut self, mem: &GuestMemory, request: &Request) -> Response {
        let context = request.u32(16)?;
        match request.u32(0)? {
            CMD_GET_DISPLAY_INFO => {
                return Ok((RESP_OK_DISPLAY_INFO, display_info(shown_size(&*self.display))));
            }
            CMD_GET_EDID => return Ok((RESP_OK_EDID, monitor(&*self.display)?)),
            CMD_GET_CAPSET_INFO => {
                if request.u32(24)? != 0 {
                    return Err(ERR_INVALID_PARAMETER.into());
                }
                let (version, data) = self.renderer.capability_set(CAPSET_VULKAN);
                let info = [CAPSET_VULKAN, version, data.len() as u32, 0];
                return Ok((RESP_OK_CAPSET_INFO, info.map(u32::to_le_bytes).concat()));
            }
            CMD_GET_CAPSET => {
                if request.u32(24)? != CAPSET_VULKAN {
                    return Err(ERR_INVALID_PARAMETER.into());
                }
                return Ok((RESP_OK_CAPSET, self.renderer.capability_set(CAPSET_VULKAN).1));
            }
            CMD_RESOURCE_CREATE_2D => {
                let [id, format, width, height] = request.u32s(24)?;
                let args = [
                    id, TARGET_TEXTURE_2D, format, BIND_RENDER_TARGET, width, height, 1, 1, 0, 0, 0,
                ];
                self.create_resource(args)?;
            }
            CMD_RESOURCE_CREATE_3D => self.create_resource(request.u32s(24)?)?,
            CMD_CREATE_BLOB => self.create_blob(mem, context, request)?,
            CMD_RESOURCE_UNREF => self.remove_resource(mem, request.u32(24)?)?,
            CMD_ATTACH_BACKING => {
                let id = self.known(request.u32(24)?)?;
                let backing = guest_memory(mem, request, request.u32(28)?, 32)?;
                // Guest RAM outlives the renderer.
                unsafe { self.renderer.attach_backing(id, &backing)? };
            }
            CMD_DETACH_BACKING => {
                let id = self.known(request.u32(24)?)?;
                self.renderer.detach_backing(id);
            }
            CMD_SET_SCANOUT => {
                if request.u32(40)? != 0 {
                    return Err(ERR_INVALID_SCANOUT.into());
                }
                let id = request.u32(44)?;
                self.scanout = if id == 0 { None } else { Some(self.known(id)?) };
                let [width, height] = request.u32s(32)?;
                if id != 0 && width > 0 && height > 0 {
                    let picture = (self.resources[&id].width, self.resources[&id].height);
                    let visible = (width.min(picture.0), height.min(picture.1));
                    if self.crop != (picture, visible) {
                        self.crop = (picture, visible);
                        if self.on_gpu_screen {
                            self.display.crop_gpu_screen(picture, visible);
                        }
                    }
                }
            }
            CMD_RESOURCE_FLUSH => self.flush(request.u32(40)?)?,
            CMD_TRANSFER_TO_HOST_2D => {
                let [x, y, width, height] = request.u32s(24)?;
                let id = self.known(request.u32(48)?)?;
                let area = [x, y, 0, width, height, 1];
                self.renderer.transfer_to_host(id, &area, request.u64(40)?)?;
            }
            CMD_TRANSFER_TO_HOST_3D => {
                let id = self.known(request.u32(56)?)?;
                self.renderer.transfer_to_host(id, &request.u32s(24)?, request.u64(48)?)?;
            }
            CMD_TRANSFER_FROM_HOST_3D => {
                let id = self.known(request.u32(56)?)?;
                self.renderer.transfer_from_host(id, &request.u32s(24)?, request.u64(48)?)?;
            }
            CMD_CTX_CREATE => {
                let name = request.bytes(32, (request.u32(24)? as usize).min(64))?;
                self.renderer.create_context(context, name, request.u32(28)?)?;
                self.contexts.push(context);
            }
            CMD_CTX_DESTROY => {
                self.known_context(context)?;
                self.contexts.retain(|&c| c != context);
                self.renderer.destroy_context(context);
            }
            CMD_CTX_ATTACH_RESOURCE => {
                self.known_context(context)?;
                // Blobs in guest memory have nothing to attach.
                if let Ok(id) = self.known(request.u32(24)?) {
                    self.renderer.attach_to_context(context, id);
                }
            }
            CMD_CTX_DETACH_RESOURCE => {
                self.known_context(context)?;
                if let Ok(id) = self.known(request.u32(24)?) {
                    self.renderer.detach_from_context(context, id);
                }
            }
            CMD_SUBMIT_3D => {
                self.known_context(context)?;
                let size = request.u32(24)? as usize;
                if size > 0 {
                    self.renderer.submit(context, request.bytes(32, size)?)?;
                }
            }
            CMD_MAP_BLOB => {
                let caching = self.map_blob(mem, request.u32(24)?, request.u64(32)?)?;
                return Ok((RESP_OK_MAP_INFO, [caching, 0].map(u32::to_le_bytes).concat()));
            }
            CMD_UNMAP_BLOB => self.unmap_blob(mem, request.u32(24)?)?,
            _ => return Err(ERR_UNSPEC.into()),
        }
        Ok((RESP_OK_NODATA, Vec::new()))
    }

    /// Checks that the renderer has a resource with this ID, and returns the ID.
    fn known(&self, id: u32) -> Result<u32, u32> {
        match self.resources.get(&id) {
            Some(resource) if resource.in_renderer => Ok(id),
            _ => Err(ERR_INVALID_RESOURCE),
        }
    }

    fn known_context(&self, id: u32) -> Result<(), u32> {
        if self.contexts.contains(&id) { Ok(()) } else { Err(ERR_INVALID_CONTEXT) }
    }

    fn check_new(&self, id: u32) -> Result<(), u32> {
        if id == 0 || self.resources.contains_key(&id) {
            return Err(ERR_INVALID_RESOURCE);
        }
        Ok(())
    }

    fn create_resource(&mut self, mut args: ResourceArgs) -> Result<(), Failure> {
        let [id, target, format, bind, width, height, ..] = args;
        self.check_new(id)?;
        // AMD GPUs keep track of cleared areas outside the picture itself, and that is lost when
        // one app draws a picture and another shows it: old contents flash up. Plain row-by-row
        // pictures have no such record.
        if target == TARGET_TEXTURE_2D && bind & BIND_RENDER_TARGET != 0 {
            args[3] |= BIND_LINEAR;
        }
        self.renderer.create_resource(&args)?;
        let resource = Resource { format, width, height, in_renderer: true, mapping: None };
        self.resources.insert(id, resource);
        Ok(())
    }

    fn create_blob(
        &mut self,
        mem: &GuestMemory,
        context: u32,
        request: &Request,
    ) -> Result<(), Failure> {
        let [id, memory, flags, entries] = request.u32s(24)?;
        self.check_new(id)?;
        let backing = guest_memory(mem, request, entries, 56)?;
        let in_renderer = context != 0 || memory != BLOB_MEM_GUEST;
        if in_renderer {
            let args = BlobArgs { memory, flags, id: request.u64(40)?, size: request.u64(48)? };
            self.renderer.create_blob(context, id, &args, &backing)?;
        }
        let resource = Resource { format: 0, width: 0, height: 0, in_renderer, mapping: None };
        self.resources.insert(id, resource);
        Ok(())
    }

    fn remove_resource(&mut self, mem: &GuestMemory, id: u32) -> Result<(), Failure> {
        if self.resources.get(&id).ok_or(ERR_INVALID_RESOURCE)?.mapping.is_some() {
            self.unmap_blob(mem, id)?;
        }
        if self.resources.remove(&id).is_some_and(|r| r.in_renderer) {
            self.renderer.destroy_resource(id);
        }
        self.scanout = self.scanout.filter(|&shown| shown != id);
        Ok(())
    }

    /// Makes a blob's host memory appear in the shared memory window. Returns its caching mode.
    fn map_blob(&mut self, mem: &GuestMemory, id: u32, offset: u64) -> Result<u32, Failure> {
        self.known(id)?;
        if self.resources[&id].mapping.is_some() {
            return Err(ERR_INVALID_PARAMETER.into());
        }
        let (address, size, caching) = self.renderer.map(id)?;
        let size = size.next_multiple_of(PAGE_SIZE);
        let fits = offset.checked_add(size).is_some_and(|end| end <= SHARED_MEMORY.size);
        if !fits || offset % PAGE_SIZE != 0 || address as u64 % PAGE_SIZE != 0 {
            self.renderer.unmap(id);
            return Err(Failure(
                ERR_INVALID_PARAMETER,
                format!("blob of {size:#x} bytes at {address:?} cannot be mapped at {offset:#x}"),
            ));
        }
        let gpa = self.shared_memory + offset;
        // The renderer keeps the memory until the blob is unmapped.
        if let Err(e) = unsafe { mem.map_host_memory(gpa, address, size) } {
            self.renderer.unmap(id);
            return Err(format!("cannot map {size:#x} bytes at {address:?}: {e}").into());
        }
        self.resources.get_mut(&id).unwrap().mapping = Some((gpa, size));
        Ok(caching)
    }

    fn unmap_blob(&mut self, mem: &GuestMemory, id: u32) -> Result<(), Failure> {
        let resource = self.resources.get_mut(&id).ok_or(ERR_INVALID_RESOURCE)?;
        let (gpa, size) = resource.mapping.take().ok_or(ERR_INVALID_PARAMETER)?;
        mem.unmap_host_memory(gpa, size);
        self.renderer.unmap(id);
        Ok(())
    }

    /// Shows the newest frame unless the GPU screen is still busy with one.
    fn show_waiting_frame(&mut self) -> Result<(), Failure> {
        if self.showing || !self.frame_waiting {
            return Ok(());
        }
        self.frame_waiting = false;
        if let Some(id) = self.scanout {
            self.renderer.show(id)?;
            self.showing = true;
        }
        Ok(())
    }

    fn flush(&mut self, id: u32) -> Result<(), Failure> {
        self.known(id)?;
        if self.scanout != Some(id) {
            return Ok(());
        }
        if self.on_gpu_screen {
            self.frame_waiting = true;
            return self.show_waiting_frame();
        }
        let Resource { format, width, height, .. } = self.resources[&id];
        self.frame.resize(width as usize * height as usize * BYTES_PER_PIXEL, 0);
        self.renderer.read_image(id, width, height, &mut self.frame)?;
        let [blue, green, red] = color_order(format).ok_or(ERR_INVALID_PARAMETER)?;
        if [blue, green, red] != [0, 1, 2] {
            for p in self.frame.chunks_exact_mut(BYTES_PER_PIXEL) {
                p.copy_from_slice(&[p[blue], p[green], p[red], 0xFF]);
            }
        }
        // The guest's pictures may be larger than its screen.
        let (_, (visible_width, visible_height)) = self.crop;
        if (visible_width, visible_height) != (width, height) {
            let [row, visible_row] = [width, visible_width].map(|w| w as usize * BYTES_PER_PIXEL);
            for y in 1..visible_height as usize {
                self.frame.copy_within(y * row..y * row + visible_row, y * visible_row);
            }
            self.frame.truncate(visible_row * visible_height as usize);
        }
        self.display.present(visible_width, visible_height, &self.frame);
        Ok(())
    }
}

/// Reads a list of guest memory ranges that starts at byte `offset` of the request.
fn guest_memory(
    mem: &GuestMemory,
    request: &Request,
    count: u32,
    offset: usize,
) -> Result<Vec<IoVec>, u32> {
    let mut ranges = Vec::new();
    for i in 0..count as usize {
        let entry = offset + i * 16;
        let (gpa, len) = (request.u64(entry)?, request.u32(entry + 8)? as usize);
        let base = mem.host_address(gpa, len as u64).ok_or(ERR_INVALID_PARAMETER)?;
        ranges.push(IoVec { base: base as *mut _, len });
    }
    Ok(ranges)
}

impl VirtioDevice for VirtioGpu3d {
    fn device_type(&self) -> u16 {
        16
    }

    fn pci_class(&self) -> u32 {
        0x03_8000 // Display controller, not VGA compatible
    }

    fn features(&self) -> u64 {
        F_VIRGL | F_RESOURCE_BLOB | F_CONTEXT_INIT | monitor_feature(&*self.display)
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

    fn shared_memory(&self) -> Option<SharedMemory> {
        Some(SHARED_MEMORY)
    }

    fn place_shared_memory(&mut self, address: u64) {
        self.shared_memory = address;
    }

    fn reset(&mut self, mem: &GuestMemory) {
        self.waiting.clear();
        self.scanout = None;
        self.frame_waiting = false;
        for context in self.contexts.drain(..) {
            self.renderer.destroy_context(context);
        }
        for (id, resource) in self.resources.drain() {
            if let Some((gpa, size)) = resource.mapping {
                mem.unmap_host_memory(gpa, size);
                self.renderer.unmap(id);
            }
            if resource.in_renderer {
                self.renderer.destroy_resource(id);
            }
        }
    }

    fn process(
        &mut self,
        queue: usize,
        mem: &GuestMemory,
        head: u16,
        chain: &[Descriptor],
    ) -> Option<u32> {
        let request = Request::read(mem, chain);
        let mut result = if queue == CONTROL_QUEUE {
            self.execute(mem, &request)
        } else {
            Ok((RESP_OK_NODATA, Vec::new())) // Android never shows a hardware cursor
        };

        let mut wait_for = None;
        let header = request.fence().filter(|_| queue == CONTROL_QUEUE);
        if let (Ok(_), Some(header)) = (&result, header) {
            let flags = u32::from_le_bytes(header[0..4].try_into().unwrap());
            let fence = Fence {
                flags: flags & (FENCE | FENCE_RING_INDEX),
                id: u64::from_le_bytes(header[4..12].try_into().unwrap()),
                context: u32::from_le_bytes(header[12..16].try_into().unwrap()),
                ring: header[16],
            };
            match self.renderer.create_fence(&fence) {
                Ok(()) => wait_for = Some(fence),
                Err(message) => result = Err(message.into()),
            }
        }

        let (kind, data) = result.unwrap_or_else(|Failure(code, message)| {
            let command = request.u32(0).unwrap_or(0);
            eprintln!("[AetherVM] virtio-gpu command {command:#x} failed: {code:#x} {message}");
            (code, Vec::new())
        });
        let written = write_response(mem, chain, &request, kind, data);
        match wait_for {
            Some(fence) => {
                self.waiting.push(Waiting { head, written, fence });
                None
            }
            None => Some(written),
        }
    }

    fn take_finished(&mut self, _mem: &GuestMemory) -> Vec<(usize, u16, u32)> {
        let mut finished = Vec::new();
        if self.renderer.ready_to_show() {
            self.showing = false;
            if let Err(Failure(_, message)) = self.show_waiting_frame() {
                eprintln!("[AetherVM] Cannot show a frame: {message}");
            }
        }
        if self.frame_waiting {
            return finished; // The guest must not get to draw into that frame again yet
        }
        for done in self.renderer.finished_fences() {
            self.waiting.retain(|w| {
                let reached =
                    w.fence.timeline() == done.timeline() && w.fence.id <= done.id;
                if reached {
                    finished.push((CONTROL_QUEUE, w.head, w.written));
                }
                !reached
            });
        }
        finished
    }
}
