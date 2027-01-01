//! Microsoft's TPM 2.0 as a library that AetherVM loads for machines that have a TPM.
//!
//! The code behind it keeps everything in global variables, so there is one TPM per process.

use ms_tpm_20_ref::{DynResult, InitKind, MsTpm20RefPlatform, PlatformCallbacks};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Keeps what the TPM remembers without power. Returns whether that worked.
type Save = unsafe extern "C" fn(context: *mut c_void, state: *const u8, size: usize) -> bool;

static TPM: Mutex<Option<MsTpm20RefPlatform>> = Mutex::new(None);

struct Callbacks {
    save: Save,
    context: *mut c_void,
    started: Instant,
}

// SAFETY: `aethervm_tpm_start` demands that the context can be used on any thread.
unsafe impl Send for Callbacks {}

impl PlatformCallbacks for Callbacks {
    fn commit_nv_state(&mut self, state: &[u8]) -> DynResult<()> {
        let saved = unsafe { (self.save)(self.context, state.as_ptr(), state.len()) };
        saved.then_some(()).ok_or_else(|| "the state could not be saved".into())
    }

    fn get_crypt_random(&mut self, buf: &mut [u8]) -> DynResult<usize> {
        getrandom::fill(buf).map_err(|e| e.to_string())?;
        Ok(buf.len())
    }

    fn monotonic_timer(&mut self) -> Duration {
        self.started.elapsed()
    }

    fn get_unique_value(&self) -> &'static [u8] {
        b"AetherVM"
    }
}

fn lock() -> MutexGuard<'static, Option<MsTpm20RefPlatform>> {
    TPM.lock().unwrap_or_else(|e| e.into_inner())
}

/// Switches the TPM on with the state that was saved last, or makes a new one if `size` is 0.
/// Returns whether that worked.
///
/// # Safety
/// `state` must have `size` bytes, and `save` must accept `context` on any thread until
/// `aethervm_tpm_stop` has returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn aethervm_tpm_start(
    state: *const u8,
    size: usize,
    save: Save,
    context: *mut c_void,
) -> bool {
    let start = || {
        let mut tpm = lock();
        *tpm = None;
        let kind = if size == 0 {
            InitKind::ColdInit
        } else {
            let state = unsafe { std::slice::from_raw_parts(state, size) };
            InitKind::ColdInitWithPersistentState { nvmem_blob: state.into() }
        };
        let callbacks = Callbacks { save, context, started: Instant::now() };
        *tpm = MsTpm20RefPlatform::initialize(Box::new(callbacks), kind).ok();
        tpm.is_some()
    };
    catch_unwind(AssertUnwindSafe(start)).unwrap_or(false)
}

/// Runs a command and returns the size of its answer, or 0 if there is none.
///
/// # Safety
/// `command` must have `size` bytes and `answer` `room` bytes, and they must not overlap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn aethervm_tpm_run(
    command: *const u8,
    size: usize,
    answer: *mut u8,
    room: usize,
) -> usize {
    let run = || {
        let mut command = unsafe { std::slice::from_raw_parts(command, size) }.to_vec();
        let answer = unsafe { std::slice::from_raw_parts_mut(answer, room) };
        let mut tpm = lock();
        tpm.as_mut().and_then(|tpm| tpm.execute_command(&mut command, answer).ok()).unwrap_or(0)
    };
    catch_unwind(AssertUnwindSafe(run)).unwrap_or(0)
}

/// Switches the TPM off.
#[unsafe(no_mangle)]
pub extern "C" fn aethervm_tpm_stop() {
    let _ = catch_unwind(|| *lock() = None);
}
