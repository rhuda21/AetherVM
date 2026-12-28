//! A Vulkan layer that sits between gfxstream and the graphics driver of Windows.
//!
//! gfxstream's driver for Linux shares pictures between programs with Linux's own extensions. It
//! mostly handles them inside the guest, but still names them to the host, where Windows' drivers
//! refuse them. This layer leaves them out, answers the questions about them, and translates what
//! they ask of pictures into what Windows' drivers know.

#![allow(non_snake_case)]

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::mem::transmute;
use std::ptr::null_mut;
use std::sync::Mutex;

type Handle = *mut c_void;
type Function = Option<unsafe extern "system" fn()>;
type GetProcAddr = unsafe extern "system" fn(Handle, *const c_char) -> Function;

const SUCCESS: i32 = 0;
const INCOMPLETE: i32 = 5;
const ERROR_INITIALIZATION_FAILED: i32 = -3;
const ERROR_FORMAT_NOT_SUPPORTED: i32 = -11;

/// Extensions that only Linux drivers have
const LINUX_ONLY: [&CStr; 3] =
    [c"VK_KHR_external_memory_fd", c"VK_EXT_external_memory_dma_buf", FORMAT_MODIFIERS];

/// How every extendable Vulkan structure starts
#[repr(C)]
struct Header {
    kind: u32,
    next: *mut Header,
}

#[repr(C)]
struct NegotiateInterface {
    header: Header,
    version: u32,
    get_instance_proc_addr: Option<GetProcAddr>,
    get_device_proc_addr: Option<GetProcAddr>,
    get_physical_device_proc_addr: Option<GetProcAddr>,
}

const LOADER_INSTANCE_CREATE_INFO: u32 = 47;
const LOADER_DEVICE_CREATE_INFO: u32 = 48;
const LAYER_LINK_INFO: u32 = 0;

/// Where the loader tells which layer or driver comes next
#[repr(C)]
struct LayerCreateInfo {
    header: Header,
    function: u32,
    link: *mut Link,
}

#[repr(C)]
struct Link {
    next: *mut Link,
    get_instance_proc_addr: GetProcAddr,
    /// For instances, that of physical devices instead
    get_device_proc_addr: GetProcAddr,
}

#[repr(C)]
struct InstanceCreateInfo {
    header: Header,
    flags: u32,
    application: *const ApplicationInfo,
}

#[repr(C)]
struct ApplicationInfo {
    header: Header,
    name: *const c_char,
    version: u32,
    engine: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DeviceCreateInfo {
    kind: u32,
    next: *const Header,
    flags: u32,
    queue_count: u32,
    queues: *const c_void,
    layer_count: u32,
    layers: *const *const c_char,
    extension_count: u32,
    extensions: *const *const c_char,
    features: *const c_void,
}

const FORMAT_MODIFIERS: &CStr = c"VK_EXT_image_drm_format_modifier";

const DRM_FORMAT_MODIFIER_LIST: u32 = 1_000_158_000;
const QUERIED_MODIFIER: u32 = 1_000_158_002;
const DRM_FORMAT_MODIFIER_LIST_2: u32 = 1_000_158_006;
const TILING_LINEAR: i32 = 1;
const TILING_MODIFIER: i32 = 1_000_158_000;
const EXTERNAL_IMAGE_INFO: u32 = 1_000_071_000;
const EXTERNAL_IMAGE_PROPERTIES: u32 = 1_000_071_001;
const EXTERNAL_MEMORY_IMAGE: u32 = 1_000_072_001;
const OPAQUE_FD: u32 = 1;
const OPAQUE_WIN32: u32 = 2;
const DMA_BUF: u32 = 0x200;
const ASPECT_COLOR: u32 = 1;
const ASPECT_MEMORY_PLANE_0: u32 = 0x80;
const DRIVER_PROPERTIES: u32 = 1_000_196_000;
const VULKAN_1_2_PROPERTIES: u32 = 52;
const DRIVER_NVK: u32 = 24;
/// Rows of pixels one after another
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

#[repr(C)]
struct FormatProperties2 {
    header: Header,
    linear: u32,
    optimal: u32,
    buffer: u32,
}

#[repr(C)]
struct ModifierList {
    header: Header,
    count: u32,
    modifiers: *mut Modifier,
}

#[repr(C)]
struct Modifier {
    modifier: u64,
    planes: u32,
    features: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ExtensionProperties {
    name: [c_char; 256],
    version: u32,
}

#[repr(C)]
struct Modifier2 {
    modifier: u64,
    planes: u32,
    features: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageCreateInfo {
    kind: u32,
    next: *mut Header,
    flags: u32,
    image_type: i32,
    format: i32,
    extent: [u32; 3],
    mip_levels: u32,
    layers: u32,
    samples: u32,
    tiling: i32,
    usage: u32,
    sharing: i32,
    family_count: u32,
    families: *const u32,
    layout: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageFormatInfo {
    kind: u32,
    next: *mut Header,
    format: i32,
    image_type: i32,
    tiling: i32,
    usage: u32,
    flags: u32,
}

/// The structures about external memory that start with the kinds of handles
#[repr(C)]
struct HandleTypes {
    header: Header,
    types: u32,
}

/// Both structures about the driver start with its number.
#[repr(C)]
struct DriverProperties {
    header: Header,
    driver: u32,
}

#[repr(C)]
struct ExternalProperties {
    header: Header,
    features: u32,
    export_from_imported: u32,
    compatible: u32,
}

#[repr(C)]
struct ImageModifier {
    header: Header,
    modifier: u64,
}

type CreateImage =
    unsafe extern "system" fn(Handle, *const ImageCreateInfo, *const c_void, *mut u64) -> i32;
type GetImageFormat =
    unsafe extern "system" fn(Handle, *const ImageFormatInfo, *mut Header) -> i32;
type GetLayout = unsafe extern "system" fn(Handle, u64, *const [u32; 3], *mut c_void);
type GetProperties = unsafe extern "system" fn(Handle, *mut Header);
type CreateInstance = unsafe extern "system" fn(*const Header, *const c_void, *mut Handle) -> i32;
type CreateDevice =
    unsafe extern "system" fn(Handle, *const DeviceCreateInfo, *const c_void, *mut Handle) -> i32;
type GetExtensions =
    unsafe extern "system" fn(Handle, *const c_char, *mut u32, *mut ExtensionProperties) -> i32;
type Destroy = unsafe extern "system" fn(Handle, *const c_void);
type GetFormat2 = unsafe extern "system" fn(Handle, i32, *mut FormatProperties2);

/// The next layer's or the driver's functions. All but `next` must be looked up while the instance
/// is made: later on, the loader answers with this layer's own.
#[derive(Clone, Copy)]
struct Instance {
    handle: usize,
    next: GetProcAddr,
    destroy: Function,
    create_device: Function,
    /// Whether Zink, Mesa's OpenGL on top of Vulkan, made it
    for_zink: bool,
    get_properties: Function,
    get_format: Function,
    get_image_format: Function,
    get_device_extensions: Function,
}

/// By dispatch table, which an instance shares with its physical devices
static INSTANCES: Mutex<Option<HashMap<usize, Instance>>> = Mutex::new(None);
static DEVICES: Mutex<Option<HashMap<usize, GetProcAddr>>> = Mutex::new(None);

/// Every dispatchable handle points to a pointer to its dispatch table.
unsafe fn dispatch_table(handle: Handle) -> usize {
    unsafe { *(handle as *const usize) }
}

/// Finds what was kept for an instance or physical device.
unsafe fn instance_of(handle: Handle) -> Option<Instance> {
    let table = unsafe { dispatch_table(handle) };
    INSTANCES.lock().unwrap().as_ref()?.get(&table).copied()
}

/// Finds the loader's link for this layer, and moves it on for the next one.
unsafe fn take_link(mut info: *mut Header, kind: u32) -> Option<(GetProcAddr, GetProcAddr)> {
    unsafe {
        while !info.is_null() {
            let layer = info as *mut LayerCreateInfo;
            if (*info).kind == kind && (*layer).function == LAYER_LINK_INFO {
                let link = (*layer).link;
                (*layer).link = (*link).next;
                return Some(((*link).get_instance_proc_addr, (*link).get_device_proc_addr));
            }
            info = (*info).next;
        }
        None
    }
}

unsafe fn is_zink(info: *const Header) -> bool {
    unsafe {
        let application = (*(info as *const InstanceCreateInfo)).application;
        !application.is_null()
            && !(*application).engine.is_null()
            && CStr::from_ptr((*application).engine) == c"mesa zink"
    }
}

unsafe extern "system" fn create_instance(
    info: *const Header,
    allocator: *const c_void,
    instance: *mut Handle,
) -> i32 {
    unsafe {
        let Some((next, _)) = take_link((*info).next, LOADER_INSTANCE_CREATE_INFO) else {
            return ERROR_INITIALIZATION_FAILED;
        };
        let Some(create) = next(null_mut(), c"vkCreateInstance".as_ptr()) else {
            return ERROR_INITIALIZATION_FAILED;
        };
        let result = transmute::<_, CreateInstance>(create)(info, allocator, instance);
        if result == SUCCESS {
            let find = |name: &CStr| next(*instance, name.as_ptr());
            let entry = Instance {
                handle: *instance as usize,
                next,
                destroy: find(c"vkDestroyInstance"),
                create_device: find(c"vkCreateDevice"),
                for_zink: is_zink(info),
                // Drivers without the promoted name have the extension's.
                get_properties: find(c"vkGetPhysicalDeviceProperties2")
                    .or_else(|| find(c"vkGetPhysicalDeviceProperties2KHR")),
                get_format: find(c"vkGetPhysicalDeviceFormatProperties2")
                    .or_else(|| find(c"vkGetPhysicalDeviceFormatProperties2KHR")),
                get_image_format: find(c"vkGetPhysicalDeviceImageFormatProperties2")
                    .or_else(|| find(c"vkGetPhysicalDeviceImageFormatProperties2KHR")),
                get_device_extensions: find(c"vkEnumerateDeviceExtensionProperties"),
            };
            let table = dispatch_table(*instance);
            INSTANCES.lock().unwrap().get_or_insert_default().insert(table, entry);
        }
        result
    }
}

unsafe extern "system" fn destroy_instance(instance: Handle, allocator: *const c_void) {
    unsafe {
        if instance.is_null() {
            return;
        }
        let destroy = instance_of(instance).and_then(|instance| instance.destroy);
        let table = dispatch_table(instance);
        if let Some(instances) = INSTANCES.lock().unwrap().as_mut() {
            instances.remove(&table);
        }
        if let Some(destroy) = destroy {
            transmute::<_, Destroy>(destroy)(instance, allocator);
        }
    }
}

unsafe extern "system" fn create_device(
    physical: Handle,
    info: *const DeviceCreateInfo,
    allocator: *const c_void,
    device: *mut Handle,
) -> i32 {
    unsafe {
        let links = take_link((*info).next as *mut Header, LOADER_DEVICE_CREATE_INFO);
        let create = instance_of(physical).and_then(|instance| instance.create_device);
        let (Some((_, next)), Some(create)) = (links, create) else {
            return ERROR_INITIALIZATION_FAILED;
        };
        let mut info = *info;
        let mut extensions = Vec::new();
        for i in 0..info.extension_count as usize {
            let name = *info.extensions.add(i);
            if !LINUX_ONLY.contains(&CStr::from_ptr(name)) {
                extensions.push(name);
            }
        }
        info.extension_count = extensions.len() as u32;
        info.extensions = extensions.as_ptr();
        let result = transmute::<_, CreateDevice>(create)(physical, &info, allocator, device);
        if result == SUCCESS {
            let table = dispatch_table(*device);
            DEVICES.lock().unwrap().get_or_insert_default().insert(table, next);
        }
        result
    }
}

unsafe extern "system" fn destroy_device(device: Handle, allocator: *const c_void) {
    unsafe {
        if device.is_null() {
            return;
        }
        let destroy = get_next_device_function(device, c"vkDestroyDevice".as_ptr());
        let table = dispatch_table(device);
        if let Some(devices) = DEVICES.lock().unwrap().as_mut() {
            devices.remove(&table);
        }
        if let Some(destroy) = destroy {
            transmute::<_, Destroy>(destroy)(device, allocator);
        }
    }
}

/// Hides the extensions that this layer declares but the one it stands in for, so that gfxstream
/// does not use them itself.
unsafe extern "system" fn get_device_extensions(
    physical: Handle,
    layer: *const c_char,
    count: *mut u32,
    extensions: *mut ExtensionProperties,
) -> i32 {
    unsafe {
        let next = instance_of(physical).and_then(|instance| instance.get_device_extensions);
        let Some(next) = next else { return ERROR_INITIALIZATION_FAILED };
        let next: GetExtensions = transmute(next);
        let mut total = 0;
        let mut result = next(physical, layer, &mut total, null_mut());
        if result != SUCCESS {
            return result;
        }
        let mut all = vec![ExtensionProperties { name: [0; 256], version: 0 }; total as usize];
        result = next(physical, layer, &mut total, all.as_mut_ptr());
        if result != SUCCESS {
            return result;
        }
        all.truncate(total as usize);
        all.retain(|e| !LINUX_ONLY.contains(&CStr::from_ptr(e.name.as_ptr())));
        if layer.is_null() {
            // Without it, gfxstream's driver for Linux refuses to share pictures at all.
            let mut own = ExtensionProperties { name: [0; 256], version: 2 };
            for (to, &from) in own.name.iter_mut().zip(FORMAT_MODIFIERS.to_bytes()) {
                *to = from as c_char;
            }
            all.push(own);
        }
        if extensions.is_null() {
            *count = all.len() as u32;
            return SUCCESS;
        }
        let fitting = all.len().min(*count as usize);
        extensions.copy_from_nonoverlapping(all.as_ptr(), fitting);
        *count = fitting as u32;
        if fitting < all.len() { INCOMPLETE } else { SUCCESS }
    }
}

/// Linux's kernel cannot tell the layout of pictures for a virtual screen, and Zink accepts such
/// pictures only from drivers it knows. Here all shared pictures have the same layout, which is what
/// Zink then assumes, so it gets the number of a driver it accepts.
unsafe extern "system" fn get_properties(physical: Handle, properties: *mut Header) {
    unsafe {
        let Some(instance) = instance_of(physical) else { return };
        let Some(next) = instance.get_properties else { return };
        transmute::<_, GetProperties>(next)(physical, properties);
        if instance.for_zink {
            for kind in [DRIVER_PROPERTIES, VULKAN_1_2_PROPERTIES] {
                if let Some(driver) = find_structure(properties, kind) {
                    (*(driver as *mut DriverProperties)).driver = DRIVER_NVK;
                }
            }
        }
    }
}

/// Adds the one layout of shared pictures that needs no Linux driver.
unsafe extern "system" fn get_format(
    physical: Handle,
    format: i32,
    properties: *mut FormatProperties2,
) {
    unsafe {
        let next = instance_of(physical).and_then(|instance| instance.get_format);
        let Some(next) = next else { return };
        transmute::<_, GetFormat2>(next)(physical, format, properties);
        let features = (*properties).linear;
        let mut item = (*properties).header.next;
        while !item.is_null() {
            if (*item).kind == DRM_FORMAT_MODIFIER_LIST {
                let list = &mut *(item as *mut ModifierList);
                if list.modifiers.is_null() {
                    list.count = (features != 0) as u32;
                } else if list.count > 0 && features != 0 {
                    let modifier = DRM_FORMAT_MOD_LINEAR;
                    *list.modifiers = Modifier { modifier, planes: 1, features };
                    list.count = 1;
                } else {
                    list.count = 0;
                }
            }
            if (*item).kind == DRM_FORMAT_MODIFIER_LIST_2 {
                let list = &mut *(item as *mut ModifierList);
                if !list.modifiers.is_null() && list.count > 0 && features != 0 {
                    let modifier = DRM_FORMAT_MOD_LINEAR;
                    let features = features as u64;
                    *(list.modifiers as *mut Modifier2) = Modifier2 { modifier, planes: 1, features };
                }
                list.count = (features != 0) as u32;
            }
            item = (*item).next;
        }
    }
}

/// Replaces Linux's kinds of memory handles by the one of Windows.
fn windows_handles(types: u32) -> u32 {
    if types & (DMA_BUF | OPAQUE_FD) == 0 {
        return types;
    }
    types & !(DMA_BUF | OPAQUE_FD) | OPAQUE_WIN32
}

unsafe fn find_structure(mut item: *mut Header, kind: u32) -> Option<*mut Header> {
    unsafe {
        while !item.is_null() {
            if (*item).kind == kind {
                return Some(item);
            }
            item = (*item).next;
        }
        None
    }
}

/// Changes the handle types in a structure while `call` runs.
unsafe fn with_windows_handles<T>(
    chain: *mut Header,
    kind: u32,
    call: impl FnOnce(u32) -> T,
) -> T {
    unsafe {
        let Some(item) = find_structure(chain, kind) else { return call(0) };
        let handles = item as *mut HandleTypes;
        let types = (*handles).types;
        (*handles).types = windows_handles(types);
        let result = call(types);
        (*handles).types = types;
        result
    }
}

/// Windows' drivers do not know layouts by Linux's numbers, but the only one offered is the same as
/// theirs without tiles.
unsafe extern "system" fn create_image(
    device: Handle,
    info: *const ImageCreateInfo,
    allocator: *const c_void,
    image: *mut u64,
) -> i32 {
    unsafe {
        let Some(create) = get_next_device_function(device, c"vkCreateImage".as_ptr()) else {
            return ERROR_INITIALIZATION_FAILED;
        };
        let create: CreateImage = transmute(create);
        let mut info = *info;
        if info.tiling == TILING_MODIFIER {
            info.tiling = TILING_LINEAR;
        }
        // Drivers skip structures they do not know, so the ones with layouts can stay.
        with_windows_handles(info.next, EXTERNAL_MEMORY_IMAGE, |_| {
            create(device, &info, allocator, image)
        })
    }
}

unsafe extern "system" fn get_image_format(
    physical: Handle,
    info: *const ImageFormatInfo,
    properties: *mut Header,
) -> i32 {
    unsafe {
        let next = instance_of(physical).and_then(|instance| instance.get_image_format);
        let Some(next) = next else { return ERROR_INITIALIZATION_FAILED };
        let next: GetImageFormat = transmute(next);
        let mut info = *info;
        if info.tiling == TILING_MODIFIER {
            let queried = find_structure(info.next, QUERIED_MODIFIER);
            if queried.is_some_and(|q| (*(q as *mut ImageModifier)).modifier != 0) {
                return ERROR_FORMAT_NOT_SUPPORTED;
            }
            info.tiling = TILING_LINEAR;
        }
        with_windows_handles(info.next, EXTERNAL_IMAGE_INFO, |types| {
            let result = next(physical, &info, properties);
            if windows_handles(types) != types
                && let Some(answer) = find_structure(properties, EXTERNAL_IMAGE_PROPERTIES)
            {
                let answer = &mut *(answer as *mut ExternalProperties);
                answer.compatible = types;
                answer.export_from_imported = types;
            }
            result
        })
    }
}

unsafe extern "system" fn get_image_modifier(_: Handle, _: u64, answer: *mut ImageModifier) -> i32 {
    unsafe { (*answer).modifier = DRM_FORMAT_MOD_LINEAR };
    SUCCESS
}

unsafe extern "system" fn get_layout(
    device: Handle,
    image: u64,
    part: *const [u32; 3],
    layout: *mut c_void,
) {
    unsafe {
        let next = get_next_device_function(device, c"vkGetImageSubresourceLayout".as_ptr());
        let Some(next) = next else { return };
        let mut part = *part;
        if part[0] == ASPECT_MEMORY_PLANE_0 {
            part[0] = ASPECT_COLOR;
        }
        transmute::<_, GetLayout>(next)(device, image, &part, layout);
    }
}

fn own_function(name: &CStr) -> Function {
    let address = match name.to_bytes() {
        b"vkGetInstanceProcAddr" => get_instance_function as *const (),
        b"vkGetDeviceProcAddr" => get_device_function as *const (),
        b"vkCreateInstance" => create_instance as *const (),
        b"vkDestroyInstance" => destroy_instance as *const (),
        b"vkCreateDevice" => create_device as *const (),
        b"vkDestroyDevice" => destroy_device as *const (),
        b"vkEnumerateDeviceExtensionProperties" => get_device_extensions as *const (),
        b"vkGetPhysicalDeviceFormatProperties2" | b"vkGetPhysicalDeviceFormatProperties2KHR" => {
            get_format as *const ()
        }
        b"vkGetPhysicalDeviceProperties2" | b"vkGetPhysicalDeviceProperties2KHR" => {
            get_properties as *const ()
        }
        b"vkGetPhysicalDeviceImageFormatProperties2"
        | b"vkGetPhysicalDeviceImageFormatProperties2KHR" => get_image_format as *const (),
        b"vkCreateImage" => create_image as *const (),
        b"vkGetImageSubresourceLayout" => get_layout as *const (),
        b"vkGetImageDrmFormatModifierPropertiesEXT" => get_image_modifier as *const (),
        _ => return None,
    };
    unsafe { transmute(address) }
}

unsafe extern "system" fn get_instance_function(instance: Handle, name: *const c_char) -> Function {
    unsafe {
        let name = CStr::from_ptr(name);
        own_function(name).or_else(|| {
            if instance.is_null() {
                return None;
            }
            let instance = instance_of(instance)?;
            (instance.next)(instance.handle as Handle, name.as_ptr())
        })
    }
}

unsafe fn get_next_device_function(device: Handle, name: *const c_char) -> Function {
    unsafe {
        let table = dispatch_table(device);
        let next = *DEVICES.lock().unwrap().as_ref()?.get(&table)?;
        next(device, name)
    }
}

unsafe extern "system" fn get_device_function(device: Handle, name: *const c_char) -> Function {
    unsafe {
        match CStr::from_ptr(name).to_bytes() {
            b"vkGetDeviceProcAddr"
            | b"vkDestroyDevice"
            | b"vkCreateImage"
            | b"vkGetImageSubresourceLayout"
            | b"vkGetImageDrmFormatModifierPropertiesEXT" => own_function(CStr::from_ptr(name)),
            _ => get_next_device_function(device, name),
        }
    }
}

/// The first function the loader calls.
///
/// # Safety
/// Only for Vulkan's loader.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vkNegotiateLoaderLayerInterfaceVersion(
    interface: *mut c_void,
) -> i32 {
    unsafe {
        let interface = &mut *(interface as *mut NegotiateInterface);
        if interface.version < 2 {
            return ERROR_INITIALIZATION_FAILED;
        }
        interface.version = 2;
        interface.get_instance_proc_addr = Some(get_instance_function);
        interface.get_device_proc_addr = Some(get_device_function);
        interface.get_physical_device_proc_addr = None;
        SUCCESS
    }
}
