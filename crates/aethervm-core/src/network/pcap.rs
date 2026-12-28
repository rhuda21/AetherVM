//! The few functions of Npcap that a bridge needs. Its library is looked up while running, so
//! AetherVM works without it.

use super::sys;
use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr, CString};
use std::io;
use std::sync::OnceLock;
use std::time::Duration;
use windows::core::{s, HSTRING, PCSTR};
use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
};
use windows::Win32::System::Threading::WaitForSingleObject;

const PROMISCUOUS: c_int = 1;
/// Leaves out what this handle sends. The driver then keeps that from Windows as well.
const NO_CAPTURE_LOCAL: c_int = 8;
/// Passes frames on at once instead of collecting them.
const MAX_RESPONSIVENESS: c_int = 16;

const ERROR_SIZE: usize = 256;
/// The longest frame Windows hands to a card
const SNAPSHOT: c_int = 256 * 1024;
const KERNEL_BUFFER: c_int = 4 * 1024 * 1024;

type Pcap = *mut c_void;

#[repr(C)]
struct FrameHeader {
    seconds: c_long,
    microseconds: c_long,
    captured: c_uint,
    len: c_uint,
}

#[repr(C)]
struct Program {
    len: c_uint,
    instructions: *mut c_void,
}

struct Library {
    open: unsafe extern "C" fn(
        *const c_char,
        c_int,
        c_int,
        c_int,
        *const c_void,
        *mut c_char,
    ) -> Pcap,
    close: unsafe extern "C" fn(Pcap),
    set_buffer: unsafe extern "C" fn(Pcap, c_int) -> c_int,
    set_nonblocking: unsafe extern "C" fn(Pcap, c_int, *mut c_char) -> c_int,
    event: unsafe extern "C" fn(Pcap) -> HANDLE,
    next: unsafe extern "C" fn(Pcap, *mut *const FrameHeader, *mut *const u8) -> c_int,
    send: unsafe extern "C" fn(Pcap, *const u8, c_int) -> c_int,
    compile: unsafe extern "C" fn(Pcap, *mut Program, *const c_char, c_int, c_uint) -> c_int,
    set_filter: unsafe extern "C" fn(Pcap, *mut Program) -> c_int,
    free_code: unsafe extern "C" fn(*mut Program),
    error: unsafe extern "C" fn(Pcap) -> *const c_char,
}

impl Library {
    fn load() -> Option<Self> {
        /// The type of the field decides what the function looks like.
        unsafe fn find<F: Copy>(module: HMODULE, name: PCSTR) -> Option<F> {
            const { assert!(size_of::<F>() == size_of::<usize>()) };
            GetProcAddress(module, name).map(|function| std::mem::transmute_copy(&function))
        }
        let path = sys::system_directory()?.join("Npcap").join("wpcap.dll");
        // Its other library lies beside it.
        let path = HSTRING::from(path.as_path());
        unsafe {
            let module = LoadLibraryExW(&path, None, LOAD_WITH_ALTERED_SEARCH_PATH).ok()?;
            Some(Self {
                open: find(module, s!("pcap_open"))?,
                close: find(module, s!("pcap_close"))?,
                set_buffer: find(module, s!("pcap_setbuff"))?,
                set_nonblocking: find(module, s!("pcap_setnonblock"))?,
                event: find(module, s!("pcap_getevent"))?,
                next: find(module, s!("pcap_next_ex"))?,
                send: find(module, s!("pcap_sendpacket"))?,
                compile: find(module, s!("pcap_compile"))?,
                set_filter: find(module, s!("pcap_setfilter"))?,
                free_code: find(module, s!("pcap_freecode"))?,
                error: find(module, s!("pcap_geterr"))?,
            })
        }
    }

    fn get() -> Option<&'static Self> {
        static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
        LIBRARY.get_or_init(Self::load).as_ref()
    }
}

pub fn is_installed() -> bool {
    Library::get().is_some()
}

/// An opened network card. One thread may receive while others send and set the filter.
pub struct Handle {
    library: &'static Library,
    pcap: Pcap,
}

// The library keeps no data of a thread, and sending and filters go straight to the driver.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    /// Opens the card with an ID like `{01234567-...}`. A `quiet` handle does not receive what it
    /// sends, and neither does Windows.
    pub fn open(id: &str, promiscuous: bool, quiet: bool) -> io::Result<Self> {
        let library = Library::get().ok_or_else(|| io::Error::other("Npcap is not installed"))?;
        let source = CString::new(format!("rpcap://\\Device\\NPF_{id}"))?;
        let mut flags = MAX_RESPONSIVENESS;
        if promiscuous {
            flags |= PROMISCUOUS;
        }
        if quiet {
            flags |= NO_CAPTURE_LOCAL;
        }
        let mut error = [0 as c_char; ERROR_SIZE];
        unsafe {
            let pcap = (library.open)(
                source.as_ptr(),
                SNAPSHOT,
                flags,
                1,
                std::ptr::null(),
                error.as_mut_ptr(),
            );
            if pcap.is_null() {
                return Err(message(error.as_ptr()));
            }
            let handle = Self { library, pcap };
            handle.check((library.set_buffer)(pcap, KERNEL_BUFFER))?;
            if (library.set_nonblocking)(pcap, 1, error.as_mut_ptr()) != 0 {
                return Err(message(error.as_ptr()));
            }
            Ok(handle)
        }
    }

    fn check(&self, result: c_int) -> io::Result<()> {
        if result == 0 {
            return Ok(());
        }
        Err(unsafe { message((self.library.error)(self.pcap)) })
    }

    /// Lets the driver drop all other frames.
    pub fn set_filter(&self, filter: &str) -> io::Result<()> {
        const NETMASK_UNKNOWN: c_uint = u32::MAX;
        let filter = CString::new(filter)?;
        let mut program = Program { len: 0, instructions: std::ptr::null_mut() };
        unsafe {
            let compile = self.library.compile;
            self.check(compile(self.pcap, &mut program, filter.as_ptr(), 1, NETMASK_UNKNOWN))?;
            let result = self.check((self.library.set_filter)(self.pcap, &mut program));
            (self.library.free_code)(&mut program);
            result
        }
    }

    /// Waits until there may be frames.
    pub fn wait(&self, longest: Duration) {
        unsafe {
            WaitForSingleObject((self.library.event)(self.pcap), longest.as_millis() as u32);
        }
    }

    /// Takes a frame if there is one.
    pub fn receive(&self) -> io::Result<Option<Vec<u8>>> {
        let mut header = std::ptr::null();
        let mut data = std::ptr::null();
        unsafe {
            match (self.library.next)(self.pcap, &mut header, &mut data) {
                0 => Ok(None),
                1 => {
                    let len = (*header).captured as usize;
                    Ok(Some(std::slice::from_raw_parts(data, len).to_vec()))
                }
                _ => Err(message((self.library.error)(self.pcap))),
            }
        }
    }

    /// Sends a frame. It is lost if that fails, like on a real cable.
    pub fn send(&self, frame: &[u8]) {
        unsafe { (self.library.send)(self.pcap, frame.as_ptr(), frame.len() as c_int) };
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { (self.library.close)(self.pcap) };
    }
}

unsafe fn message(text: *const c_char) -> io::Error {
    io::Error::other(CStr::from_ptr(text).to_string_lossy().into_owned())
}
