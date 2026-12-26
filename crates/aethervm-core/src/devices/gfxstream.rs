//! Bindings to Google's gfxstream renderer, which runs the guest's Vulkan calls on the host GPU.
//!
//! The renderer is a DLL that ships with the Android emulator. Its interface is described in
//! `virtio-gpu-gfxstream-renderer.h` in the gfxstream project.

use crate::wake::Waker;
use std::ffi::{c_char, c_void, CStr};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;
use windows::core::{Error, Result, HRESULT, PCSTR, PCWSTR};
use windows::Win32::Foundation::{E_FAIL, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
};

const PARAM_USER_DATA: u64 = 1;
const PARAM_RENDERER_FLAGS: u64 = 2;
const PARAM_FENCE_CALLBACK: u64 = 3;
const PARAM_WIDTH: u64 = 4;
const PARAM_HEIGHT: u64 = 5;
const PARAM_DEBUG_CALLBACK: u64 = 6;
const PARAM_FEATURES: u64 = 11;

const FLAG_SURFACELESS: u64 = 1 << 3;
const FLAG_VULKAN: u64 = 1 << 5;

const DEBUG_WARN: u32 = 2;

#[repr(C)]
struct Param {
    key: u64,
    value: u64,
}

#[repr(C)]
struct DebugMessage {
    kind: u32,
    message: *const c_char,
}

pub const FENCE: u32 = 1 << 0;
pub const FENCE_RING_INDEX: u32 = 1 << 1;

/// A point in the work sent to the GPU. Fences on the same timeline complete in order.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Fence {
    pub flags: u32,
    pub id: u64,
    pub context: u32,
    pub ring: u8,
}

impl Fence {
    /// The context and ring the fence belongs to, or `None` for the global timeline.
    pub fn timeline(&self) -> Option<(u32, u8)> {
        (self.flags & FENCE_RING_INDEX != 0).then_some((self.context, self.ring))
    }
}

/// A piece of host memory. Those passed here point into guest RAM.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoVec {
    pub base: *mut c_void,
    pub len: usize,
}

/// Handle, target, format, bind, width, height, depth, array size, last level, samples, flags.
/// The guest's command holds the same fields in the same order.
pub type ResourceArgs = [u32; 11];

/// X, y, z, width, height, depth.
pub type TransferBox = [u32; 6];

#[repr(C)]
pub struct BlobArgs {
    pub memory: u32,
    pub flags: u32,
    pub id: u64,
    pub size: u64,
}

#[repr(C)]
struct Command {
    context: u32,
    size: u32,
    data: *const u8,
    in_fence_count: u32,
    in_fences: *const c_void,
}

/// What the renderer's callbacks use.
struct Callbacks {
    finished: Mutex<Vec<Fence>>,
    waker: Waker,
}

macro_rules! api {
    ($($field:ident = $symbol:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Api {
            $($field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Api {
            unsafe fn load(library: HMODULE) -> Result<Self> {
                Ok(Self {
                    $($field: {
                        let name = PCSTR(concat!("stream_renderer_", $symbol, "\0").as_ptr());
                        let address = GetProcAddress(library, name).ok_or_else(|| {
                            Error::new(E_FAIL, concat!("stream_renderer_", $symbol, " is missing"))
                        })?;
                        std::mem::transmute::<
                            unsafe extern "system" fn() -> isize,
                            unsafe extern "C" fn($($arg),*) $(-> $ret)?,
                        >(address)
                    },)*
                })
            }
        }
    };
}

api! {
    init = "init": fn(*const Param, u64) -> i32;
    get_cap_set = "get_cap_set": fn(u32, *mut u32, *mut u32);
    fill_caps = "fill_caps": fn(u32, u32, *mut c_void);
    context_create = "context_create": fn(u32, u32, *const c_char, u32) -> i32;
    context_destroy = "context_destroy": fn(u32);
    ctx_attach = "ctx_attach_resource": fn(i32, i32);
    ctx_detach = "ctx_detach_resource": fn(i32, i32);
    resource_create = "resource_create": fn(*const ResourceArgs, *const IoVec, u32) -> i32;
    create_blob = "create_blob":
        fn(u32, u32, *const BlobArgs, *const IoVec, u32, *const c_void) -> i32;
    resource_unref = "resource_unref": fn(u32);
    attach_iov = "resource_attach_iov": fn(i32, *const IoVec, i32) -> i32;
    detach_iov = "resource_detach_iov": fn(i32, *mut *mut IoVec, *mut i32);
    map = "resource_map": fn(u32, *mut *mut c_void, *mut u64) -> i32;
    unmap = "resource_unmap": fn(u32) -> i32;
    map_info = "resource_map_info": fn(u32, *mut u32) -> i32;
    submit = "submit_cmd": fn(*const Command) -> i32;
    create_fence = "create_fence": fn(*const Fence) -> i32;
    read = "transfer_read_iov":
        fn(u32, u32, u32, u32, u32, *const TransferBox, u64, *const IoVec, i32) -> i32;
    write = "transfer_write_iov":
        fn(u32, u32, i32, u32, u32, *const TransferBox, u64, *const IoVec, u32) -> i32;
}

/// The renderer keeps global state and expects one caller at a time, so there is only ever one
/// of these, and it cannot be shared between threads.
pub struct Gfxstream {
    api: Api,
    callbacks: &'static Callbacks,
}

extern "C" fn on_fence(callbacks: *const Callbacks, fence: *const Fence) {
    // The renderer may call this from inside create_fence, so it must not do more than this.
    unsafe {
        (*callbacks).finished.lock().unwrap().push(*fence);
        (*callbacks).waker.wake();
    }
}

extern "C" fn on_message(_: *const Callbacks, message: *const DebugMessage) {
    unsafe {
        if (*message).kind <= DEBUG_WARN {
            let text = CStr::from_ptr((*message).message).to_string_lossy();
            eprintln!("[gfxstream] {}", text.trim_end());
        }
    }
}

fn check(result: i32, action: &str) -> std::result::Result<(), String> {
    if result == 0 { Ok(()) } else { Err(format!("cannot {action} (error {result})")) }
}

impl Gfxstream {
    /// Loads the DLL and starts the renderer on the host's GPU. `waker` is called whenever a
    /// fence completes. This may only succeed once per process.
    pub fn start(library: &Path, width: u32, height: u32, waker: Waker) -> Result<Self> {
        let path: Vec<u16> = library.as_os_str().encode_wide().chain([0]).collect();
        let api = unsafe {
            // The DLL finds the others it needs in its own directory.
            let library =
                LoadLibraryExW(PCWSTR(path.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH)?;
            Api::load(library)?
        };
        // Never freed: the renderer's threads may use it until the process ends.
        let callbacks: &'static Callbacks =
            Box::leak(Box::new(Callbacks { finished: Mutex::default(), waker }));
        // GlDirectMem stops the renderer from importing all memory from the host, which would hide
        // the memory of AMD GPUs from the guest. Android's UI toolkit needs the second queue that
        // VulkanVirtualQueue adds on GPUs with only one.
        let features = c"MinimalLogging:enabled,GlDirectMem:enabled,VulkanVirtualQueue:enabled";
        let params = [
            (PARAM_USER_DATA, callbacks as *const Callbacks as u64),
            (PARAM_RENDERER_FLAGS, FLAG_VULKAN | FLAG_SURFACELESS),
            (PARAM_FENCE_CALLBACK, on_fence as *const () as u64),
            (PARAM_WIDTH, width as u64),
            (PARAM_HEIGHT, height as u64),
            (PARAM_DEBUG_CALLBACK, on_message as *const () as u64),
            (PARAM_FEATURES, features.as_ptr() as u64),
        ]
        .map(|(key, value)| Param { key, value });
        match unsafe { (api.init)(params.as_ptr(), params.len() as u64) } {
            0 => Ok(Self { api, callbacks }),
            code => Err(Error::new(HRESULT(code), "the renderer did not start")),
        }
    }

    /// Takes the fences completed since the last call.
    pub fn finished_fences(&self) -> Vec<Fence> {
        std::mem::take(&mut self.callbacks.finished.lock().unwrap())
    }

    /// The maximum version and the data of a capability set.
    pub fn capability_set(&self, id: u32) -> (u32, Vec<u8>) {
        let (mut version, mut size) = (0, 0);
        unsafe {
            (self.api.get_cap_set)(id, &mut version, &mut size);
            let mut data = vec![0u8; size as usize];
            (self.api.fill_caps)(id, version, data.as_mut_ptr() as *mut _);
            (version, data)
        }
    }

    pub fn create_context(
        &self,
        context: u32,
        name: &[u8],
        context_init: u32,
    ) -> std::result::Result<(), String> {
        let result = unsafe {
            (self.api.context_create)(
                context,
                name.len() as u32,
                name.as_ptr() as *const _,
                context_init,
            )
        };
        check(result, "create a context")
    }

    pub fn destroy_context(&self, context: u32) {
        unsafe { (self.api.context_destroy)(context) }
    }

    pub fn attach_to_context(&self, context: u32, resource: u32) {
        unsafe { (self.api.ctx_attach)(context as i32, resource as i32) }
    }

    pub fn detach_from_context(&self, context: u32, resource: u32) {
        unsafe { (self.api.ctx_detach)(context as i32, resource as i32) }
    }

    pub fn create_resource(&self, args: &ResourceArgs) -> std::result::Result<(), String> {
        let result = unsafe { (self.api.resource_create)(args, std::ptr::null(), 0) };
        check(result, "create a resource")
    }

    pub fn create_blob(
        &self,
        context: u32,
        resource: u32,
        args: &BlobArgs,
        backing: &[IoVec],
    ) -> std::result::Result<(), String> {
        let result = unsafe {
            (self.api.create_blob)(
                context,
                resource,
                args,
                backing.as_ptr(),
                backing.len() as u32,
                std::ptr::null(),
            )
        };
        check(result, "create a memory blob")
    }

    pub fn destroy_resource(&self, resource: u32) {
        unsafe { (self.api.resource_unref)(resource) }
    }

    /// # Safety
    /// `backing` must stay valid until it is detached or the resource is destroyed.
    pub unsafe fn attach_backing(
        &self,
        resource: u32,
        backing: &[IoVec],
    ) -> std::result::Result<(), String> {
        let result =
            (self.api.attach_iov)(resource as i32, backing.as_ptr(), backing.len() as i32);
        check(result, "attach memory to a resource")
    }

    pub fn detach_backing(&self, resource: u32) {
        let none = std::ptr::null_mut();
        unsafe { (self.api.detach_iov)(resource as i32, none, std::ptr::null_mut()) }
    }

    /// Returns the address, size and caching mode of a blob's memory. It stays valid until
    /// `unmap`.
    pub fn map(&self, resource: u32) -> std::result::Result<(*mut c_void, u64, u32), String> {
        let (mut address, mut size, mut caching) = (std::ptr::null_mut(), 0, 0);
        unsafe {
            check((self.api.map)(resource, &mut address, &mut size), "map a blob")?;
            check((self.api.map_info)(resource, &mut caching), "query a blob")?;
        }
        Ok((address, size, caching))
    }

    pub fn unmap(&self, resource: u32) {
        unsafe { (self.api.unmap)(resource) };
    }

    pub fn submit(&self, context: u32, commands: &[u8]) -> std::result::Result<(), String> {
        let command = Command {
            context,
            size: commands.len() as u32,
            data: commands.as_ptr(),
            in_fence_count: 0,
            in_fences: std::ptr::null(),
        };
        check(unsafe { (self.api.submit)(&command) }, "run commands")
    }

    pub fn create_fence(&self, fence: &Fence) -> std::result::Result<(), String> {
        check(unsafe { (self.api.create_fence)(fence) }, "create a fence")
    }

    /// Copies from a resource to its guest backing.
    pub fn transfer_from_host(
        &self,
        resource: u32,
        area: &TransferBox,
        offset: u64,
    ) -> std::result::Result<(), String> {
        let none = std::ptr::null();
        let result = unsafe { (self.api.read)(resource, 0, 0, 0, 0, area, offset, none, 0) };
        check(result, "read a resource")
    }

    /// Copies from a resource's guest backing to it.
    pub fn transfer_to_host(
        &self,
        resource: u32,
        area: &TransferBox,
        offset: u64,
    ) -> std::result::Result<(), String> {
        let none = std::ptr::null();
        let result = unsafe { (self.api.write)(resource, 0, 0, 0, 0, area, offset, none, 0) };
        check(result, "write a resource")
    }

    /// Copies a whole image into `pixels`, which must have the size of the image.
    pub fn read_image(
        &self,
        resource: u32,
        width: u32,
        height: u32,
        pixels: &mut [u8],
    ) -> std::result::Result<(), String> {
        let area = [0, 0, 0, width, height, 1];
        let target = IoVec { base: pixels.as_mut_ptr() as *mut _, len: pixels.len() };
        let result = unsafe { (self.api.read)(resource, 0, 0, 0, 0, &area, 0, &target, 1) };
        check(result, "read an image")
    }
}
