//! The part of the VMware "backdoor" interface that tells guests their clock frequencies, and what
//! VMware's graphics card can do.

use super::svga::Abilities;
use super::svga_trace;
use super::tools::Tools;
use super::vmware_messages::Messages;
use windows::Win32::System::Hypervisor::*;

/// I/O port guests read to issue a command.
pub const PORT: u16 = 0x5658;
const MAGIC: u32 = 0x564D_5868;
const CMD_GET_VERSION: u16 = 10;
const CMD_MESSAGE: u16 = 30;
const CMD_GET_HZ: u16 = 45;
const CMD_GET_GRAPHICS_ABILITIES: u16 = 75;

/// What guests can ask for: the frequencies of the clocks the hypervisor gives them, in Hz, and the
/// abilities of VMware's graphics card, if there is one. Its driver can also send messages.
pub struct HostClocks {
    pub tsc_hz: u64,
    pub apic_hz: u64,
    pub graphics: Option<Abilities>,
    pub messages: Option<Messages>,
    /// Where AetherVM's own program in the machine asks
    pub tools: Option<Tools>,
}

impl HostClocks {
    pub fn query() -> windows::core::Result<Self> {
        Ok(Self {
            tsc_hz: frequency(WHvCapabilityCodeProcessorClockFrequency)?,
            apic_hz: frequency(WHvCapabilityCodeInterruptClockFrequency)?,
            graphics: None,
            messages: None,
            tools: None,
        })
    }

    /// Where messages go, if that is what the registers ask for.
    pub fn messages(&self, eax: u32, ecx: u32) -> Option<&Messages> {
        self.messages.as_ref().filter(|_| eax == MAGIC && ecx as u16 == CMD_MESSAGE)
    }

    /// Runs the command in ECX and returns the resulting (EAX, EBX, ECX). Returns `None` if EAX
    /// lacks the magic number, meaning this is an ordinary read of an absent port.
    pub fn backdoor(&self, eax: u32, ecx: u32) -> Option<(u32, u32, u32)> {
        if eax != MAGIC {
            return None;
        }
        // The upper half tells which abilities.
        let graphics = self.graphics.and_then(|card| card.answer((ecx >> 16) as u16));
        let answer = match ecx as u16 {
            CMD_GET_VERSION => (6, MAGIC, 2),
            CMD_GET_HZ => (
                self.tsc_hz as u32,
                (self.tsc_hz >> 32) as u32,
                self.apic_hz as u32,
            ),
            CMD_GET_GRAPHICS_ABILITIES if graphics.is_some() => {
                (graphics.unwrap_or_default(), MAGIC, ecx)
            }
            _ => (u32::MAX, u32::MAX, ecx),
        };
        svga_trace::query(ecx, answer.0);
        Some(answer)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::svga::Level;

    #[test]
    fn tells_what_the_graphics_card_can_do() {
        let ask = |graphics, kind: u32| {
            let clocks = HostClocks { tsc_hz: 1, apic_hz: 1, graphics, messages: None, tools: None };
            let ecx = kind << 16 | CMD_GET_GRAPHICS_ABILITIES as u32;
            let (eax, ebx, _) = clocks.backdoor(MAGIC, ecx).unwrap();
            (ebx == MAGIC).then_some(eax)
        };
        const HAS_3D: u32 = 1 << 14;
        let with_3d = Some(Abilities::new(true, Level::default()));
        assert_ne!(ask(with_3d, 0).unwrap() & HAS_3D, 0);
        assert_eq!((ask(with_3d, 2), ask(with_3d, 3)), (Some(0x2_0001), Some(0)));
        assert_eq!(ask(with_3d, 5), None);
        let without = Some(Abilities::new(false, Level::default()));
        assert_eq!((ask(without, 0).unwrap() & HAS_3D, ask(without, 2)), (0, Some(0)));
        assert_eq!(ask(None, 0), None);
    }
}
