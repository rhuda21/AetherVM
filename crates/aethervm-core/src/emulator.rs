//! Carries out rare instructions that access devices, such as string copies, with Windows'
//! instruction emulator. `mmio` handles the common ones, faster.

use crate::cpu::Vcpu;
use crate::machine::Machine;
use std::ffi::c_void;
use windows::core::HRESULT;
use windows::Win32::Foundation::{E_FAIL, S_OK};
use windows::Win32::System::Hypervisor::*;

const EMULATION_SUCCESSFUL: u32 = 1;
const WRITE: u8 = 1;

pub struct Emulator(*mut c_void);

struct Context<'a> {
    vcpu: &'a Vcpu,
    machine: &'a Machine<'a>,
}

impl Emulator {
    pub fn new() -> windows::core::Result<Self> {
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: std::mem::size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(access_port),
            WHvEmulatorMemoryCallback: Some(access_memory),
            WHvEmulatorGetVirtualProcessorRegisters: Some(get_registers),
            WHvEmulatorSetVirtualProcessorRegisters: Some(set_registers),
            WHvEmulatorTranslateGvaPage: Some(translate),
        };
        let mut emulator = std::ptr::null_mut();
        unsafe { WHvEmulatorCreateEmulator(&callbacks, &mut emulator)? };
        Ok(Self(emulator))
    }

    /// Finishes the instruction that accesses a port or an address without memory. Returns whether
    /// that worked.
    pub fn run(
        &self,
        vcpu: &Vcpu,
        machine: &Machine,
        exit: &WHV_RUN_VP_EXIT_CONTEXT,
    ) -> windows::core::Result<bool> {
        let context = Context { vcpu, machine };
        let context = (&raw const context).cast();
        let status = unsafe {
            if exit.ExitReason == WHvRunVpExitReasonX64IoPortAccess {
                let access = &exit.Anonymous.IoPortAccess;
                WHvEmulatorTryIoEmulation(self.0, context, &exit.VpContext, access)?
            } else {
                let access = &exit.Anonymous.MemoryAccess;
                WHvEmulatorTryMmioEmulation(self.0, context, &exit.VpContext, access)?
            }
        };
        Ok(unsafe { status.AsUINT32 } & EMULATION_SUCCESSFUL != 0)
    }
}

impl Drop for Emulator {
    fn drop(&mut self) {
        let _ = unsafe { WHvEmulatorDestroyEmulator(self.0) };
    }
}

/// # Safety
/// `context` is the one that `Emulator::run` passes on, and that waits for the emulator.
unsafe fn context<'a>(context: *const c_void) -> &'a Context<'a> {
    &*context.cast()
}

unsafe extern "system" fn access_port(
    context_ptr: *const c_void,
    access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> HRESULT {
    let (machine, access) = (context(context_ptr).machine, &mut *access);
    if access.Direction == WRITE {
        machine.io_write(access.Port, access.AccessSize as u8, access.Data);
    } else {
        access.Data = machine.io_read(access.Port, access.AccessSize as u8);
    }
    S_OK
}

unsafe extern "system" fn access_memory(
    context_ptr: *const c_void,
    access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> HRESULT {
    let (machine, access) = (context(context_ptr).machine, &mut *access);
    let (gpa, size) = (access.GpaAddress, access.AccessSize);
    let bytes = &mut access.Data[..(size as usize).min(8)];
    // The other end of a copy is usually in RAM.
    let in_ram = machine.memory.contains(gpa, bytes.len() as u64);
    match (access.Direction == WRITE, in_ram) {
        (true, true) => machine.memory.write_bytes(gpa as usize, bytes),
        (false, true) => machine.memory.read_bytes(gpa as usize, bytes),
        (true, false) => {
            let mut val = [0; 8];
            val[..bytes.len()].copy_from_slice(bytes);
            machine.mmio_write(gpa, size, u64::from_le_bytes(val));
        }
        (false, false) => {
            let val = machine.mmio_read(gpa, size).to_le_bytes();
            bytes.copy_from_slice(&val[..bytes.len()]);
        }
    }
    S_OK
}

unsafe extern "system" fn get_registers(
    context_ptr: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> HRESULT {
    let vcpu = context(context_ptr).vcpu;
    for i in 0..count as usize {
        match vcpu.get_register_value(*names.add(i)) {
            Ok(value) => values.add(i).write_unaligned(value),
            Err(e) => return e.code(),
        }
    }
    S_OK
}

unsafe extern "system" fn set_registers(
    context_ptr: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> HRESULT {
    let vcpu = context(context_ptr).vcpu;
    for i in 0..count as usize {
        if let Err(e) = vcpu.set_registers(&[*names.add(i)], &[values.add(i).read_unaligned()]) {
            return e.code();
        }
    }
    S_OK
}

unsafe extern "system" fn translate(
    context_ptr: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> HRESULT {
    match context(context_ptr).vcpu.translate(gva, flags) {
        Ok((code, address)) => {
            *result = code;
            *gpa = address;
            S_OK
        }
        Err(e) if e.code().is_err() => e.code(),
        Err(_) => E_FAIL,
    }
}
