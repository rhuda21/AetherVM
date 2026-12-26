//! The part of the VMware "backdoor" interface that tells guests their clock frequencies.

use windows::Win32::System::Hypervisor::*;

/// I/O port guests read to issue a command.
pub const PORT: u16 = 0x5658;
const MAGIC: u32 = 0x564D_5868;
const CMD_GET_VERSION: u16 = 10;
const CMD_GET_HZ: u16 = 45;

/// Frequencies of the clocks the hypervisor gives the guest, in Hz.
pub struct HostClocks {
    pub tsc_hz: u64,
    pub apic_hz: u64,
}

impl HostClocks {
    pub fn query() -> windows::core::Result<Self> {
        Ok(Self {
            tsc_hz: frequency(WHvCapabilityCodeProcessorClockFrequency)?,
            apic_hz: frequency(WHvCapabilityCodeInterruptClockFrequency)?,
        })
    }

    /// Runs the command in ECX and returns the resulting (EAX, EBX, ECX). Returns `None` if EAX
    /// lacks the magic number, meaning this is an ordinary read of an absent port.
    pub fn backdoor(&self, eax: u32, ecx: u32) -> Option<(u32, u32, u32)> {
        if eax != MAGIC {
            return None;
        }
        Some(match ecx as u16 {
            CMD_GET_VERSION => (6, MAGIC, 2),
            CMD_GET_HZ => (
                self.tsc_hz as u32,
                (self.tsc_hz >> 32) as u32,
                self.apic_hz as u32,
            ),
            _ => (u32::MAX, u32::MAX, ecx),
        })
    }
}

fn frequency(code: WHV_CAPABILITY_CODE) -> windows::core::Result<u64> {
    let mut hz = 0u64;
    unsafe {
        WHvGetCapability(
            code,
            &mut hz as *mut _ as *mut _,
            std::mem::size_of::<u64>() as u32,
            None,
        )?;
    }
    Ok(hz)
}
