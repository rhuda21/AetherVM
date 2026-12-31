use crate::acpi;
use crate::devices::tools::{self, ProgramMemory};
use crate::devices::vmware;
use crate::devices::vmware_messages::{Messages, Registers};
use crate::emulator::Emulator;
use crate::machine::{Exit, Machine};
use crate::memory::GuestMemory;
use crate::mmio::{self, Instruction, Operation, Register};
use crate::watch::Doing;
use std::cell::OnceCell;
use std::time::Duration;
use windows::Win32::System::Hypervisor::*;

const APIC_BASE_DEFAULT: u64 = 0xFEE0_0900; // Base 0xFEE00000 | BSP (bit 8) | Global Enable (bit 11)

/// Registers that are always 0 here.
fn is_ignored(msr: u32) -> bool {
    match msr {
        // AMD's old performance counters. Windows takes for granted that AMD's processors have them.
        0xC001_0000..=0xC001_0007 => true,
        // What the processor reports about its errors. Windows XP looks there, even in a machine.
        0x400..=0x47F => true,
        _ => false,
    }
}

/// WinHvPlatform requires register values to be 16-byte aligned, but the `windows` crate's
/// `WHV_REGISTER_VALUE` is only 8-byte aligned. Unaligned ones crash inside the DLL.
#[repr(C, align(16))]
struct Aligned16<T>(T);

/// How the processor reads the running code.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CodeMode {
    Bits16,
    Bits32,
    Bits64,
}

impl CodeMode {
    fn of(context: &WHV_VP_EXIT_CONTEXT) -> Self {
        const LONG: u16 = 1 << 13;
        const DEFAULT_32: u16 = 1 << 14;
        let attributes = unsafe { context.Cs.Anonymous.Attributes };
        if attributes & LONG != 0 {
            Self::Bits64
        } else if attributes & DEFAULT_32 != 0 {
            Self::Bits32
        } else {
            Self::Bits16
        }
    }
}

/// The fault for what a program may not do
pub const PROTECTION_FAULT: u8 = 13;

/// The memory that the running program sees
struct Program<'a> {
    vcpu: &'a Vcpu,
    memory: &'a GuestMemory,
}

impl Program<'_> {
    /// Calls `visit` with the place of each part of this memory in the machine's, as it may be
    /// scattered. Returns false if the program may not use all of it.
    fn visit(
        &self,
        address: u32,
        size: usize,
        access: WHV_TRANSLATE_GVA_FLAGS,
        mut visit: impl FnMut(usize, std::ops::Range<usize>),
    ) -> bool {
        const PAGE: usize = 0x1000;
        let mut done = 0;
        while done < size {
            let Some(at) = (address as u64).checked_add(done as u64).filter(|&at| at >> 32 == 0)
            else {
                return false;
            };
            let offset = at as usize % PAGE;
            let count = (PAGE - offset).min(size - done);
            let place = match self.vcpu.translate(at, access) {
                Ok((result, place)) if result == WHvTranslateGvaResultSuccess => {
                    place / PAGE as u64 * PAGE as u64
                }
                _ => return false,
            };
            let place = place + offset as u64;
            if !self.memory.contains(place, count as u64) {
                return false;
            }
            visit(place as usize, done..done + count);
            done += count;
        }
        true
    }
}

impl ProgramMemory for Program<'_> {
    fn read(&self, address: u32, data: &mut [u8]) -> bool {
        self.visit(address, data.len(), WHvTranslateGvaFlagValidateRead, |place, part| {
            self.memory.read_bytes(place, &mut data[part])
        })
    }

    fn write(&self, address: u32, data: &[u8]) -> bool {
        self.visit(address, data.len(), WHvTranslateGvaFlagValidateWrite, |place, part| {
            self.memory.write_bytes(place, &data[part])
        })
    }
}

pub struct Vcpu {
    partition: WHV_PARTITION_HANDLE,
    index: u32,
}

impl Vcpu {
    pub fn new(partition: WHV_PARTITION_HANDLE, index: u32) -> windows::core::Result<Self> {
        unsafe {
            WHvCreateVirtualProcessor(partition, index, 0)?;
        }
        Ok(Self { partition, index })
    }

    pub fn setup_long_mode(
        &self,
        pml4_addr: u64,
        entry_rip: u64,
        rsp: u64,
        rsi: u64,
    ) -> windows::core::Result<()> {
        let mut cs = WHV_REGISTER_VALUE::default();
        cs.Segment = WHV_X64_SEGMENT_REGISTER {
            Base: 0,
            Limit: 0xFFFF_FFFF,
            Selector: 0x08,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0x209B },
        };

        let mut data_seg = WHV_REGISTER_VALUE::default();
        data_seg.Segment = WHV_X64_SEGMENT_REGISTER {
            Base: 0,
            Limit: 0xFFFF_FFFF,
            Selector: 0x10,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0xC093 },
        };

        let names = [
            WHvX64RegisterCr3,
            WHvX64RegisterCr4,
            WHvX64RegisterEfer,
            WHvX64RegisterCr0,
            WHvX64RegisterCs,
            WHvX64RegisterDs,
            WHvX64RegisterEs,
            WHvX64RegisterSs,
            WHvX64RegisterRip,
            WHvX64RegisterRsp,
            WHvX64RegisterRsi,
            WHvX64RegisterRflags,
            WHvX64RegisterApicBase,
        ];

        let values = [
            WHV_REGISTER_VALUE { Reg64: pml4_addr },
            WHV_REGISTER_VALUE { Reg64: 1 << 5 },
            WHV_REGISTER_VALUE {
                Reg64: (1 << 8) | (1 << 10),
            },
            WHV_REGISTER_VALUE {
                Reg64: (1 << 0) | (1 << 31),
            },
            cs,
            data_seg,
            data_seg,
            data_seg,
            WHV_REGISTER_VALUE { Reg64: entry_rip },
            WHV_REGISTER_VALUE { Reg64: rsp },
            WHV_REGISTER_VALUE { Reg64: rsi },
            WHV_REGISTER_VALUE { Reg64: 0x2 },
            WHV_REGISTER_VALUE {
                Reg64: APIC_BASE_DEFAULT,
            },
        ];

        self.set_registers(&names, &values)?;
        Ok(())
    }

    /// Marks this as the processor that starts, at the usual place just below 4 GB.
    pub fn setup_reset(&self) -> windows::core::Result<()> {
        // It runs in 16-bit mode, but its first code segment lies at the end of 32-bit memory. The
        // Hypervisor Platform puts it at the end of the first megabyte.
        let mut cs = WHV_REGISTER_VALUE::default();
        cs.Segment = WHV_X64_SEGMENT_REGISTER {
            Base: 0xFFFF_0000,
            Limit: 0xFFFF,
            Selector: 0xF000,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0x9B },
        };
        self.set_registers(
            &[WHvX64RegisterCs, WHvX64RegisterRip, WHvX64RegisterApicBase],
            &[cs, reg64(0xFFF0), reg64(APIC_BASE_DEFAULT)],
        )
    }

    fn read_register(&self, reg: Register) -> windows::core::Result<u64> {
        let val = self.get_register(gpr_name(reg.index))?;
        Ok(val >> if reg.high_byte { 8 } else { 0 })
    }

    fn get_register(&self, name: WHV_REGISTER_NAME) -> windows::core::Result<u64> {
        Ok(unsafe { self.get_register_value(name)?.Reg64 })
    }

    pub fn get_register_value(
        &self,
        name: WHV_REGISTER_NAME,
    ) -> windows::core::Result<WHV_REGISTER_VALUE> {
        let mut val = Aligned16(WHV_REGISTER_VALUE::default());
        unsafe {
            WHvGetVirtualProcessorRegisters(self.partition, self.index, &name, 1, &mut val.0)?;
        }
        Ok(val.0)
    }

    /// Finds the physical page behind a virtual address, in whatever mode the CPU is.
    pub fn translate(
        &self,
        gva: u64,
        flags: WHV_TRANSLATE_GVA_FLAGS,
    ) -> windows::core::Result<(WHV_TRANSLATE_GVA_RESULT_CODE, u64)> {
        let mut result = WHV_TRANSLATE_GVA_RESULT::default();
        let mut gpa = 0;
        unsafe {
            WHvTranslateGva(self.partition, self.index, gva, flags, &mut result, &mut gpa)?;
        }
        Ok((result.ResultCode, gpa))
    }

    pub fn set_registers(
        &self,
        names: &[WHV_REGISTER_NAME],
        values: &[WHV_REGISTER_VALUE],
    ) -> windows::core::Result<()> {
        assert_eq!(names.len(), values.len());
        let mut aligned = Aligned16([WHV_REGISTER_VALUE::default(); 16]);
        aligned.0[..values.len()].copy_from_slice(values);
        unsafe {
            WHvSetVirtualProcessorRegisters(
                self.partition,
                self.index,
                names.as_ptr(),
                names.len() as u32,
                aligned.0.as_ptr(),
            )
        }
    }

    /// The value a store instruction writes to memory.
    fn store_value(&self, instr: &Instruction) -> windows::core::Result<u64> {
        let val = match instr.op {
            Operation::StoreImm(imm) => imm,
            Operation::Store(reg) => self.read_register(reg)?,
            Operation::Load { .. } => unreachable!("load decoded for a write access"),
        };
        Ok(val & mmio::size_mask(instr.size))
    }

    /// Completes a load instruction by placing `val` in its destination register.
    fn finish_load(&self, instr: &Instruction, val: u64) -> windows::core::Result<()> {
        let Operation::Load { reg, reg_size, extend } = instr.op else {
            unreachable!("store decoded for a read access");
        };
        let mut val = val & mmio::size_mask(instr.size);
        if extend == Some(true) {
            let shift = 64 - instr.size as u32 * 8;
            val = (((val << shift) as i64) >> shift) as u64;
        }
        let shift = if reg.high_byte { 8 } else { 0 };
        let mask = mmio::size_mask(reg_size);
        // 32-bit results clear the upper half of the register; narrower ones leave it alone.
        let kept = if reg_size >= 4 {
            0
        } else {
            self.read_register(Register { high_byte: false, ..reg })? & !(mask << shift)
        };
        let val = WHV_REGISTER_VALUE { Reg64: kept | ((val & mask) << shift) };
        self.set_registers(&[gpr_name(reg.index)], &[val])
    }

    /// Makes the current or next run of this CPU return.
    pub fn cancel(&self) {
        let _ = unsafe { WHvCancelRunVirtualProcessor(self.partition, self.index, 0) };
    }

    /// Runs the CPU until the guest or another CPU stops the machine.
    pub fn run_loop(&self, machine: &Machine) -> windows::core::Result<()> {
        let emulator = OnceCell::new();
        let emulate = |exit: &WHV_RUN_VP_EXIT_CONTEXT| {
            if emulator.get().is_none() {
                let _ = emulator.set(Emulator::new()?);
            }
            emulator.get().unwrap().run(self, machine, exit)
        };
        // Whether the CPU can be interrupted now, and whether it was asked to tell when it can
        let (mut is_open, mut has_asked) = (false, false);
        let mut exits = 0;
        while !machine.stopping() {
            machine.pauser.wait();
            if self.index == 0 && machine.has_old_interrupt() {
                // The CPU may have stopped before it took the last one.
                if is_open && !self.has_pending_event()? {
                    if let Some(vector) = machine.take_old_interrupt() {
                        self.interrupt(vector)?;
                    }
                } else if !has_asked {
                    has_asked = true;
                    self.ask_for_chance()?;
                    machine.look_again_soon();
                }
            }
            let mut exit = WHV_RUN_VP_EXIT_CONTEXT::default();
            unsafe {
                WHvRunVirtualProcessor(
                    self.partition,
                    self.index,
                    &mut exit as *mut _ as *mut _,
                    std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                )?;
            }
            let rip = exit.VpContext.Rip;
            is_open = can_interrupt(&exit);
            let next_rip = rip + (exit.VpContext._bitfield & 0xF) as u64;

            if exit.ExitReason != WHvRunVpExitReasonCanceled {
                exits += 1;
            }
            let keep_running = match exit.ExitReason {
                r if r == WHvRunVpExitReasonCanceled => {
                    if machine.is_watched() {
                        machine.note_cpu(self.index, self.look(&exit.VpContext, exits)?);
                    }
                    true
                }
                r if r == WHvRunVpExitReasonX64InterruptWindow => {
                    has_asked = false;
                    true
                }
                r if r == WHvRunVpExitReasonX64Halt => {
                    let interrupts_enabled = (exit.VpContext.Rflags & (1 << 9)) != 0;
                    if self.index == 0 && !interrupts_enabled {
                        machine.fail("Its system has stopped for good.".into());
                        false
                    } else {
                        // Other CPUs also halt for good when the guest takes them offline.
                        std::thread::sleep(Duration::from_millis(2));
                        true
                    }
                }
                r if r == WHvRunVpExitReasonMemoryAccess => {
                    let access = unsafe { &exit.Anonymous.MemoryAccess };
                    let mode = CodeMode::of(&exit.VpContext);
                    let done = self.handle_mmio(machine, access, rip, mode)? || emulate(&exit)?;
                    if !done {
                        machine.fail(format!(
                            "It used an instruction that AetherVM does not know, at 0x{rip:X} for \
                             address 0x{:X}.",
                            access.Gpa
                        ));
                    }
                    done
                }
                r if r == WHvRunVpExitReasonX64IoPortAccess => {
                    let access = unsafe { &exit.Anonymous.IoPortAccess };
                    const STRING: u32 = 1 << 4;
                    if unsafe { access.AccessInfo.AsUINT32 } & STRING != 0 {
                        self.handle_io_string(machine, &exit.VpContext, access, next_rip)?
                            || emulate(&exit)?
                    } else {
                        self.handle_io(machine, access, next_rip)?
                    }
                }
                r if r == WHvRunVpExitReasonX64ApicEoi => {
                    let eoi = unsafe { &exit.Anonymous.ApicEoi };
                    machine.end_of_interrupt(eoi.InterruptVector as u8);
                    true
                }
                r if r == WHvRunVpExitReasonX64Cpuid => {
                    self.handle_cpuid(unsafe { &exit.Anonymous.CpuidAccess }, next_rip)?;
                    true
                }
                r if r == WHvRunVpExitReasonException => {
                    let fault = unsafe { &exit.Anonymous.VpException };
                    if !self.ask_as_program(machine, &exit.VpContext, fault)? {
                        let has_code = unsafe { fault.ExceptionInfo.AsUINT32 } & 1 != 0;
                        self.fail(fault.ExceptionType, has_code.then_some(fault.ErrorCode))?;
                    }
                    true
                }
                r if r == WHvRunVpExitReasonX64MsrAccess => {
                    self.handle_msr(unsafe { &exit.Anonymous.MsrAccess }, next_rip)?;
                    true
                }
                // A real PC would start again, but often only to get here again.
                r if r == WHvRunVpExitReasonUnrecoverableException => {
                    machine.fail(format!(
                        "Its system made an error that it could not handle itself (triple fault, \
                         CPU {} at 0x{rip:X}).",
                        self.index
                    ));
                    false
                }
                other => {
                    machine.fail(format!(
                        "CPU {} did something that AetherVM does not support ({other:?} at \
                         0x{rip:X}).",
                        self.index
                    ));
                    false
                }
            };
            if !keep_running {
                break;
            }
        }
        Ok(())
    }

    /// Finds out whether the CPU can go on.
    fn look(&self, context: &WHV_VP_EXIT_CONTEXT, exits: u64) -> windows::core::Result<Doing> {
        const NOT_STARTED: u64 = 1 << 0;
        const HALTED: u64 = 1 << 1;
        const TAKES_INTERRUPTS: u64 = 1 << 9;
        const HIGHEST_PRIORITY: u64 = 15;
        let activity = self.get_register(WHvRegisterInternalActivityState)?;
        if activity & NOT_STARTED != 0 {
            return Ok(Doing::NotStarted);
        }
        let is_open = context.Rflags & TAKES_INTERRUPTS != 0;
        Ok(if activity & HALTED != 0 {
            if is_open { Doing::Fine } else { Doing::Asleep }
        } else if is_open && self.get_register(WHvX64RegisterCr8)? < HIGHEST_PRIORITY {
            Doing::Fine
        } else {
            let base = context.Cs.Base;
            Doing::Uninterruptible { page: base.wrapping_add(context.Rip) >> 12, exits }
        })
    }

    /// Returns false if this is not one of the usual instructions.
    fn handle_mmio(
        &self,
        machine: &Machine,
        access: &WHV_MEMORY_ACCESS_CONTEXT,
        rip: u64,
        mode: CodeMode,
    ) -> windows::core::Result<bool> {
        if mode == CodeMode::Bits16 {
            return Ok(false);
        }
        let gpa = access.Gpa;
        let is_write = unsafe { access.AccessInfo.Anonymous._bitfield & 0x3 } == 1;

        let mut fetched = [0u8; 16];
        let bytes: &[u8] = if access.InstructionByteCount > 0 {
            &access.InstructionBytes[..access.InstructionByteCount as usize]
        } else if mode == CodeMode::Bits64 {
            let cr3 = self.get_register(WHvX64RegisterCr3)?;
            let n = machine.memory.read_virtual(cr3, rip, &mut fetched);
            &fetched[..n]
        } else {
            return Ok(false);
        };
        // 32-bit code looks the same here, unless it has 16-bit addresses.
        if mode == CodeMode::Bits32 && bytes.iter().take(2).any(|&byte| byte == 0x67) {
            return Ok(false);
        }

        let instr = mmio::decode(bytes)
            .filter(|i| matches!(i.op, Operation::Load { .. }) != is_write);
        let Some(instr) = instr else {
            return Ok(false);
        };

        if is_write {
            machine.mmio_write(gpa, instr.size, self.store_value(&instr)?);
        } else {
            self.finish_load(&instr, machine.mmio_read(gpa, instr.size))?;
        }
        self.set_registers(&[WHvX64RegisterRip], &[reg64(rip + instr.len as u64)])?;
        Ok(true)
    }

    /// Returns false if the guest asked for a reboot or to be switched off.
    fn handle_io(
        &self,
        machine: &Machine,
        io: &WHV_X64_IO_PORT_ACCESS_CONTEXT,
        next_rip: u64,
    ) -> windows::core::Result<bool> {
        let info = unsafe { io.AccessInfo.Anonymous._bitfield };
        let is_write = (info & 1) != 0;
        let size = ((info >> 1) & 0x7) as u8;

        if is_write {
            // The keyboard controller's reset line, selected by `reboot=k`, or the chipset's
            let resets = match io.PortNumber {
                0x64 => io.Rax as u8 == 0xFE,
                0xCF9 => size == 1 && io.Rax as u8 & 4 != 0,
                _ => false,
            };
            if resets {
                println!("\n[AetherVM] Guest requested a reboot.");
                machine.set_exit(Exit::Reboot);
                return Ok(false);
            }
            if io.PortNumber == acpi::PM1_CONTROL && io.Rax as u32 & acpi::SLEEP_ENABLE != 0 {
                println!("\n[AetherVM] Guest switched itself off.");
                machine.set_exit(Exit::PowerOff);
                return Ok(false);
            }
            machine.io_write(io.PortNumber, size, io.Rax as u32);
            self.set_registers(&[WHvX64RegisterRip], &[reg64(next_rip)])?;
            return Ok(true);
        }

        if io.PortNumber == vmware::PORT && self.ask_vmware(machine, io.Rax as u32, next_rip)? {
            return Ok(true);
        }

        let val = machine.io_read(io.PortNumber, size) as u64;
        let mask = mmio::size_mask(size);
        // 32-bit results clear the upper half of RAX; narrower ones leave the rest alone.
        let kept = if size == 4 { 0 } else { io.Rax & !mask };
        self.set_registers(
            &[WHvX64RegisterRax, WHvX64RegisterRip],
            &[reg64(kept | (val & mask)), reg64(next_rip)],
        )?;
        Ok(true)
    }

    /// Moves many values between a port and memory at once. Returns false if that is not the usual
    /// case, and nothing has been done.
    fn handle_io_string(
        &self,
        machine: &Machine,
        context: &WHV_VP_EXIT_CONTEXT,
        io: &WHV_X64_IO_PORT_ACCESS_CONTEXT,
        next_rip: u64,
    ) -> windows::core::Result<bool> {
        const REPEATED: u32 = 1 << 5;
        const BACKWARDS: u64 = 1 << 10;
        const PAGE: u64 = 0x1000;
        const MOST: u64 = 1 << 20;
        let info = unsafe { io.AccessInfo.AsUINT32 };
        let (is_write, size) = (info & 1 != 0, (info >> 1) & 7);
        let code = &io.InstructionBytes[..(io.InstructionByteCount as usize).min(16)];
        let Some(end) = code.iter().position(|byte| matches!(byte, 0x6C..=0x6F)) else {
            return Ok(false);
        };
        let prefixes = &code[..end];
        let is_usual = prefixes.iter().all(|byte| matches!(byte, 0x66 | 0x67 | 0xF2 | 0xF3));
        if !is_usual || context.Rflags & BACKWARDS != 0 {
            return Ok(false);
        }
        let changes_size = prefixes.contains(&0x67);
        let mask = match (CodeMode::of(context), changes_size) {
            (CodeMode::Bits64, false) => u64::MAX,
            (CodeMode::Bits16, false) | (CodeMode::Bits32, true) => 0xFFFF,
            _ => 0xFFFF_FFFF,
        };
        let count = if info & REPEATED != 0 { io.Rcx & mask } else { 1 };
        let (register, index, segment) = if is_write {
            (WHvX64RegisterRsi, io.Rsi, &io.Ds)
        } else {
            (WHvX64RegisterRdi, io.Rdi, &io.Es)
        };
        let len = count.saturating_mul(size as u64);
        let first = index & mask;
        if len == 0 || len > MOST || first.checked_add(len).is_none_or(|end| end - 1 > mask) {
            return Ok(false);
        }
        let start = if mask == u64::MAX { first } else { (segment.Base + first) & 0xFFFF_FFFF };
        // All pages must be there before anything happens.
        let access = if is_write { WHvTranslateGvaFlagValidateRead } else { WHvTranslateGvaFlagValidateWrite };
        let mut parts = Vec::new();
        let mut done = 0;
        while done < len {
            let address = start + done;
            let part = (PAGE - address % PAGE).min(len - done);
            let (result, gpa) = self.translate(address, access)?;
            if result != WHvTranslateGvaResultSuccess || !machine.memory.contains(gpa, part) {
                return Ok(false);
            }
            parts.push((gpa as usize, part as usize));
            done += part;
        }
        let mut data = vec![0; len as usize];
        let mut rest = &mut data[..];
        if is_write {
            for &(gpa, len) in &parts {
                let (part, after) = rest.split_at_mut(len);
                machine.memory.read_bytes(gpa, part);
                rest = after;
            }
            if !machine.io_write_often(io.PortNumber, size as u8, &data) {
                return Ok(false);
            }
        } else {
            if !machine.io_read_often(io.PortNumber, size as u8, rest) {
                return Ok(false);
            }
            let mut rest = &data[..];
            for &(gpa, len) in &parts {
                let (part, after) = rest.split_at(len);
                machine.memory.write_bytes(gpa, part);
                rest = after;
            }
        }
        let keep = if mask == 0xFFFF { !mask } else { 0 };
        let moved = index & keep | (first + len) & mask;
        let left = if info & REPEATED != 0 { io.Rcx & keep } else { io.Rcx };
        self.set_registers(
            &[register, WHvX64RegisterRcx, WHvX64RegisterRip],
            &[moved, left, next_rip].map(reg64),
        )?;
        Ok(true)
    }

    /// Has the CPU stop as soon as it can be interrupted.
    fn ask_for_chance(&self) -> windows::core::Result<()> {
        const INTERRUPT: u64 = 1 << 1;
        self.set_registers(&[WHvX64RegisterDeliverabilityNotifications], &[reg64(INTERRUPT)])
    }

    /// Whether an interrupt that was given to the CPU has not reached the guest yet.
    fn has_pending_event(&self) -> windows::core::Result<bool> {
        Ok(self.get_register(WHvRegisterPendingEvent)? & 1 != 0)
    }

    /// Interrupts the CPU like the old interrupt controller does, past the local APIC.
    fn interrupt(&self, vector: u8) -> windows::core::Result<()> {
        const PENDING: u64 = 1;
        const EXTERNAL: u64 = 5 << 1;
        let mut event = WHV_REGISTER_VALUE::default();
        event.Reg128.Anonymous.Low64 = PENDING | EXTERNAL | (vector as u64) << 8;
        // It does not wake a CPU that sleeps.
        let names = [WHvRegisterPendingEvent, WHvRegisterInternalActivityState];
        self.set_registers(&names, &[event, reg64(0)])
    }

    /// Answers a question to VMware's query port, or one of AetherVM's own program there. Returns
    /// false if it is none.
    fn ask_vmware(&self, machine: &Machine, eax: u32, next_rip: u64) -> windows::core::Result<bool> {
        let ecx = self.get_register(WHvX64RegisterRcx)? as u32;
        if let Some(tools) = machine.clocks.tools.as_ref().filter(|_| eax == tools::MAGIC) {
            let answer = tools.answer(ecx, &Program { vcpu: self, memory: machine.memory });
            let names = [WHvX64RegisterRax, WHvX64RegisterRip];
            self.set_registers(&names, &[reg64(answer as u64), reg64(next_rip)])?;
            return Ok(true);
        }
        if let Some(messages) = machine.clocks.messages(eax, ecx) {
            self.pass_message(messages, ecx, next_rip)?;
            return Ok(true);
        }
        let Some((eax, ebx, ecx)) = machine.clocks.backdoor(eax, ecx) else { return Ok(false) };
        let names = [WHvX64RegisterRax, WHvX64RegisterRbx, WHvX64RegisterRcx, WHvX64RegisterRip];
        let values = [eax as u64, ebx as u64, ecx as u64, next_rip].map(reg64);
        self.set_registers(&names, &values)?;
        Ok(true)
    }

    /// Answers a question to VMware's query port that a program asks. Programs may not use ports,
    /// but VMware lets them use this one, and those of its graphics driver count on that. AetherVM's
    /// own program asks there too. Returns false if the fault is another one.
    fn ask_as_program(
        &self,
        machine: &Machine,
        context: &WHV_VP_EXIT_CONTEXT,
        fault: &WHV_VP_EXCEPTION_CONTEXT,
    ) -> windows::core::Result<bool> {
        const READ_PORT: u8 = 0xED; // in eax, dx
        let is_program = context.Cs.Selector & 3 == 3;
        if fault.ExceptionType != PROTECTION_FAULT
            || !is_program
            || self.get_register(WHvX64RegisterRdx)? as u16 != vmware::PORT
        {
            return Ok(false);
        }
        let mut instruction = [0];
        if fault.InstructionByteCount > 0 {
            instruction[0] = fault.InstructionBytes[0];
        } else if CodeMode::of(context) == CodeMode::Bits64 {
            let cr3 = self.get_register(WHvX64RegisterCr3)?;
            machine.memory.read_virtual(cr3, context.Rip, &mut instruction);
        } else {
            let program = Program { vcpu: self, memory: machine.memory };
            program.read(context.Rip as u32, &mut instruction);
        }
        if instruction[0] != READ_PORT {
            return Ok(false);
        }
        let eax = self.get_register(WHvX64RegisterRax)? as u32;
        self.ask_vmware(machine, eax, context.Rip + 1)
    }

    /// Runs a step of sending or receiving a message, which leaves EAX alone.
    fn pass_message(
        &self,
        messages: &Messages,
        ecx: u32,
        next_rip: u64,
    ) -> windows::core::Result<()> {
        let get = |name| self.get_register(name).map(|val| val as u32);
        let after = messages.step(Registers {
            ebx: get(WHvX64RegisterRbx)?,
            ecx,
            edx: get(WHvX64RegisterRdx)?,
            esi: get(WHvX64RegisterRsi)?,
            edi: get(WHvX64RegisterRdi)?,
        });
        let names = [
            WHvX64RegisterRbx,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRsi,
            WHvX64RegisterRdi,
            WHvX64RegisterRip,
        ];
        let Registers { ebx, ecx, edx, esi, edi } = after;
        let [ebx, ecx, edx, esi, edi] = [ebx, ecx, edx, esi, edi].map(|val| reg64(val as u64));
        self.set_registers(&names, &[ebx, ecx, edx, esi, edi, reg64(next_rip)])
    }

    fn handle_cpuid(
        &self,
        cpuid: &WHV_X64_CPUID_ACCESS_CONTEXT,
        next_rip: u64,
    ) -> windows::core::Result<()> {
        let mut rax = cpuid.DefaultResultRax;
        let mut rcx = cpuid.DefaultResultRcx;
        let mut rdx = cpuid.DefaultResultRdx;
        if cpuid.Rax == 1 {
            rcx &= !(1 << 21); // Disable x2APIC (use xAPIC)
            rcx |= 1 << 31; // Advertise Hypervisor Present bit
            rdx |= 1 << 9; // Advertise on-chip APIC
        } else if cpuid.Rax == 6 {
            // The APIC's timer never stops. The hypervisor does not tell, and Windows 11 24H2 does
            // not start without a timer of which it knows that.
            rax |= 1 << 2;
        }
        let names = [
            WHvX64RegisterRax,
            WHvX64RegisterRbx,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRip,
        ];
        let values = [rax, cpuid.DefaultResultRbx, rcx, rdx, next_rip];
        self.set_registers(&names, &values.map(reg64))
    }

    /// Lets the current instruction fail with a general protection fault.
    fn refuse(&self) -> windows::core::Result<()> {
        self.fail(PROTECTION_FAULT, Some(0))
    }

    /// Lets the current instruction fail with the given fault and its error code, if it has one.
    fn fail(&self, fault: u8, code: Option<u32>) -> windows::core::Result<()> {
        const PENDING: u64 = 1;
        const EXCEPTION: u64 = 3 << 1;
        const HAS_CODE: u64 = 1 << 4;
        let code = code.map_or(0, |code| HAS_CODE | (code as u64) << 32);
        let event = PENDING | EXCEPTION | (fault as u64) << 16 | code;
        self.set_registers(&[WHvRegisterPendingInterruption], &[reg64(event)])
    }

    fn handle_msr(
        &self,
        msr: &WHV_X64_MSR_ACCESS_CONTEXT,
        next_rip: u64,
    ) -> windows::core::Result<()> {
        const APIC_BASE: u32 = 0x1B;
        let is_write = unsafe { msr.AccessInfo.Anonymous._bitfield & 1 } != 0;
        if is_write {
            if msr.MsrNumber == APIC_BASE {
                let val = (msr.Rdx << 32) | (msr.Rax & 0xFFFF_FFFF);
                self.set_registers(&[WHvX64RegisterApicBase], &[reg64(val)])?;
            } else if !is_ignored(msr.MsrNumber) {
                return self.refuse();
            }
            return self.set_registers(&[WHvX64RegisterRip], &[reg64(next_rip)]);
        }
        let val = match msr.MsrNumber {
            APIC_BASE => self.get_register(WHvX64RegisterApicBase)?,
            number if is_ignored(number) => 0,
            _ => return self.refuse(),
        };
        self.set_registers(
            &[WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip],
            &[val & 0xFFFF_FFFF, val >> 32, next_rip].map(reg64),
        )
    }
}

/// Whether an interrupt can be given to the CPU after this exit.
fn can_interrupt(exit: &WHV_RUN_VP_EXIT_CONTEXT) -> bool {
    const ALLOWED: u64 = 1 << 9;
    const IS_PENDING: u16 = 1 << 6;
    const JUST_ALLOWED: u16 = 1 << 12;
    let context = &exit.VpContext;
    let state = unsafe { context.ExecutionState.AsUINT16 };
    // The others may lead to a fault, which comes first.
    let is_simple = [
        WHvRunVpExitReasonCanceled,
        WHvRunVpExitReasonX64InterruptWindow,
        WHvRunVpExitReasonX64IoPortAccess,
    ];
    is_simple.contains(&exit.ExitReason)
        && context.Rflags & ALLOWED != 0
        && state & (IS_PENDING | JUST_ALLOWED) == 0
}

fn reg64(val: u64) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE { Reg64: val }
}

fn gpr_name(reg_idx: u8) -> WHV_REGISTER_NAME {
    match reg_idx & 0xF {
        0 => WHvX64RegisterRax,
        1 => WHvX64RegisterRcx,
        2 => WHvX64RegisterRdx,
        3 => WHvX64RegisterRbx,
        4 => WHvX64RegisterRsp,
        5 => WHvX64RegisterRbp,
        6 => WHvX64RegisterRsi,
        7 => WHvX64RegisterRdi,
        8 => WHvX64RegisterR8,
        9 => WHvX64RegisterR9,
        10 => WHvX64RegisterR10,
        11 => WHvX64RegisterR11,
        12 => WHvX64RegisterR12,
        13 => WHvX64RegisterR13,
        14 => WHvX64RegisterR14,
        _ => WHvX64RegisterR15,
    }
}

