use crate::devices::serial::SerialConsole;
use crate::memory::GuestMemory;
use std::time::{Duration, Instant};
use windows::Win32::System::Hypervisor::*;

const APIC_BASE_DEFAULT: u64 = 0xFEE0_0900; // Base 0xFEE00000 | BSP (bit 8) | Global Enable (bit 11)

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
        unsafe {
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

            WHvSetVirtualProcessorRegisters(
                self.partition,
                self.index,
                names.as_ptr(),
                names.len() as u32,
                values.as_ptr(),
            )?;
        }
        Ok(())
    }

    fn inject_irq(&self, vector: u32) -> windows::core::Result<()> {
        if vector < 0x20 {
            return Ok(());
        }
        let mut ctrl = WHV_INTERRUPT_CONTROL::default();
        ctrl._bitfield = 0;
        ctrl.Destination = self.index;
        ctrl.Vector = vector;

        unsafe {
            WHvRequestInterrupt(
                self.partition,
                &ctrl,
                std::mem::size_of::<WHV_INTERRUPT_CONTROL>() as u32,
            )
        }
    }

    pub fn run_loop(&self, mem: &GuestMemory, serial: &mut SerialConsole) -> windows::core::Result<()> {
        let mut apic_base: u64 = APIC_BASE_DEFAULT;
        let mut ioapic_reg_sel: u32 = 0;
        let mut ioapic_redir = [0x0001_0000u64; 24];
        let mut logged_irq4 = false;
        let mut prev_irq_pending = false;
        let mut last_irq_inject = Instant::now();
        let boot_time = Instant::now();

        unsafe {
            loop {
                let irq4_entry = ioapic_redir[4];
                let irq4_masked = (irq4_entry & (1 << 16)) != 0;
                let irq4_vector = (irq4_entry & 0xFF) as u32;

                if !irq4_masked && irq4_vector >= 0x20 && !logged_irq4 {
                    logged_irq4 = true;
                    println!(
                        "[AetherVM] IOAPIC IRQ4 routed -> vector 0x{:02X} (raw=0x{:016X})",
                        irq4_vector, irq4_entry
                    );
                }

                let cur_irq_pending = serial.has_pending_irq();
                if !irq4_masked && cur_irq_pending {
                    if !prev_irq_pending || last_irq_inject.elapsed() >= Duration::from_millis(5) {
                        let _ = self.inject_irq(irq4_vector);
                        last_irq_inject = Instant::now();
                    }
                }
                prev_irq_pending = cur_irq_pending;

                let mut exit_ctx = WHV_RUN_VP_EXIT_CONTEXT::default();
                WHvRunVirtualProcessor(
                    self.partition,
                    self.index,
                    &mut exit_ctx as *mut _ as *mut _,
                    std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                )?;

                let mut instr_len = (exit_ctx.VpContext._bitfield & 0xF) as u64;
                let rip = exit_ctx.VpContext.Rip;

                match exit_ctx.ExitReason {
                    r if r == WHvRunVpExitReasonX64Halt => {
                        if !irq4_masked && serial.has_pending_irq() {
                            let _ = self.inject_irq(irq4_vector);
                            last_irq_inject = Instant::now();
                            continue;
                        }
                        let rflags = exit_ctx.VpContext.Rflags;
                        if (rflags & (1 << 9)) != 0 {
                            std::thread::sleep(Duration::from_millis(2));
                            if !irq4_masked && serial.has_pending_irq() {
                                let _ = self.inject_irq(irq4_vector);
                                last_irq_inject = Instant::now();
                            }
                            continue;
                        }
                        println!("\n[AetherVM] 64-bit guest halted cleanly.");
                        break;
                    }
                    r if r == WHvRunVpExitReasonMemoryAccess => {
                        let mem_access = exit_ctx.Anonymous.MemoryAccess;
                        let gpa = mem_access.Gpa;
                        let is_write = (mem_access.AccessInfo.Anonymous._bitfield & 0x3) == 1;

                        let mut fetched = [0u8; 16];
                        let bytes: &[u8] = if mem_access.InstructionByteCount > 0 {
                            &mem_access.InstructionBytes[..mem_access.InstructionByteCount as usize]
                        } else {
                            let mut cr3_val = WHV_REGISTER_VALUE::default();
                            let _ = WHvGetVirtualProcessorRegisters(
                                self.partition,
                                self.index,
                                &WHvX64RegisterCr3,
                                1,
                                &mut cr3_val,
                            );
                            let n = mem.read_virtual(cr3_val.Reg64, rip, &mut fetched);
                            &fetched[..n]
                        };

                        if (0xFEC0_0000..0xFEC0_1000).contains(&gpa) {
                            let offset = gpa & 0xFFF;
                            if is_write {
                                let (val, decoded_len) =
                                    decode_mmio_write_u32(self.partition, self.index, bytes);
                                if instr_len == 0 && decoded_len > 0 {
                                    instr_len = decoded_len as u64;
                                }
                                if offset == 0x00 {
                                    ioapic_reg_sel = val;
                                } else if offset == 0x10 {
                                    if let 0x10..=0x3F = ioapic_reg_sel {
                                        let pin = ((ioapic_reg_sel - 0x10) / 2) as usize;
                                        if pin < 24 {
                                            if (ioapic_reg_sel & 1) == 0 {
                                                ioapic_redir[pin] = (ioapic_redir[pin]
                                                    & 0xFFFF_FFFF_0000_0000)
                                                    | (val as u64);
                                            } else {
                                                ioapic_redir[pin] = (ioapic_redir[pin]
                                                    & 0x0000_0000_FFFF_FFFF)
                                                    | ((val as u64) << 32);
                                            }
                                        }
                                    }
                                } else if offset == 0x40 {
                                    prev_irq_pending = false;
                                }
                            } else {
                                let read_val: u32 = if offset == 0x00 {
                                    ioapic_reg_sel
                                } else if offset == 0x10 {
                                    match ioapic_reg_sel {
                                        0x00 => 0x0000_0000,
                                        0x01 => 0x0017_0011,
                                        0x02 => 0x0000_0000,
                                        0x10..=0x3F => {
                                            let pin = ((ioapic_reg_sel - 0x10) / 2) as usize;
                                            if pin < 24 {
                                                if (ioapic_reg_sel & 1) == 0 {
                                                    ioapic_redir[pin] as u32
                                                } else {
                                                    (ioapic_redir[pin] >> 32) as u32
                                                }
                                            } else {
                                                0
                                            }
                                        }
                                        _ => 0,
                                    }
                                } else {
                                    0
                                };
                                let decoded_len =
                                    apply_mmio_read_u32(self.partition, self.index, bytes, read_val);
                                if instr_len == 0 && decoded_len > 0 {
                                    instr_len = decoded_len as u64;
                                }
                            }
                        } else if instr_len == 0 {
                            let (_, decoded_len) =
                                decode_mmio_write_u32(self.partition, self.index, bytes);
                            instr_len = if decoded_len > 0 { decoded_len as u64 } else { 2 };
                        }

                        let val = WHV_REGISTER_VALUE {
                            Reg64: rip + instr_len,
                        };
                        WHvSetVirtualProcessorRegisters(
                            self.partition,
                            self.index,
                            &WHvX64RegisterRip,
                            1,
                            &val,
                        )?;
                    }
                    r if r == WHvRunVpExitReasonX64IoPortAccess => {
                        let io = exit_ctx.Anonymous.IoPortAccess;
                        let is_write = (io.AccessInfo.Anonymous._bitfield & 1) != 0;
                        let access_size = (io.AccessInfo.Anonymous._bitfield >> 1) & 0x7;
                        let next_rip = rip + instr_len;

                        if !is_write {
                            let new_rax = if (0x3F8..=0x3FF).contains(&io.PortNumber) {
                                let res = serial.handle_io(io.PortNumber, false, 0);
                                (io.Rax & !0xFF) | (res as u64)
                            } else if io.PortNumber == 0x600 {
                                io.Rax & !0xFFFF
                            } else if io.PortNumber == 0x604 {
                                (io.Rax & !0xFFFF) | 0x0001
                            } else if io.PortNumber == 0x608 {
                                let ticks = ((boot_time.elapsed().as_nanos() * 3_579_545)
                                    / 1_000_000_000) as u32;
                                ticks as u64
                            } else {
                                match access_size {
                                    1 => (io.Rax & !0xFF) | 0xFF,
                                    2 => (io.Rax & !0xFFFF) | 0xFFFF,
                                    4 => 0xFFFF_FFFF,
                                    _ => u64::MAX,
                                }
                            };

                            let names = [WHvX64RegisterRax, WHvX64RegisterRip];
                            let values = [
                                WHV_REGISTER_VALUE { Reg64: new_rax },
                                WHV_REGISTER_VALUE { Reg64: next_rip },
                            ];
                            WHvSetVirtualProcessorRegisters(
                                self.partition,
                                self.index,
                                names.as_ptr(),
                                2,
                                values.as_ptr(),
                            )?;
                        } else {
                            if (0x3F8..=0x3FF).contains(&io.PortNumber) {
                                serial.handle_io(io.PortNumber, true, io.Rax as u8);
                            }
                            let val = WHV_REGISTER_VALUE { Reg64: next_rip };
                            WHvSetVirtualProcessorRegisters(
                                self.partition,
                                self.index,
                                &WHvX64RegisterRip,
                                1,
                                &val,
                            )?;
                        }
                    }
                    r if r == WHvRunVpExitReasonX64Cpuid => {
                        let cpuid = exit_ctx.Anonymous.CpuidAccess;
                        let mut rcx = cpuid.DefaultResultRcx;
                        let mut rdx = cpuid.DefaultResultRdx;
                        let next_rip = rip + instr_len;

                        if cpuid.Rax == 1 {
                            rcx &= !(1 << 21); // Disable x2APIC (use xAPIC)
                            rcx |= 1 << 24;    // Advertise TSC-Deadline timer
                            rcx |= 1 << 31;    // Advertise Hypervisor Present bit
                            rdx |= 1 << 9;     // Advertise on-chip APIC
                        }

                        let names = [
                            WHvX64RegisterRax,
                            WHvX64RegisterRbx,
                            WHvX64RegisterRcx,
                            WHvX64RegisterRdx,
                            WHvX64RegisterRip,
                        ];
                        let values = [
                            WHV_REGISTER_VALUE {
                                Reg64: cpuid.DefaultResultRax,
                            },
                            WHV_REGISTER_VALUE {
                                Reg64: cpuid.DefaultResultRbx,
                            },
                            WHV_REGISTER_VALUE { Reg64: rcx },
                            WHV_REGISTER_VALUE { Reg64: rdx },
                            WHV_REGISTER_VALUE { Reg64: next_rip },
                        ];
                        WHvSetVirtualProcessorRegisters(
                            self.partition,
                            self.index,
                            names.as_ptr(),
                            names.len() as u32,
                            values.as_ptr(),
                        )?;
                    }
                    r if r == WHvRunVpExitReasonX64MsrAccess => {
                        let msr = exit_ctx.Anonymous.MsrAccess;
                        let is_write = (msr.AccessInfo.Anonymous._bitfield & 1) != 0;
                        let next_rip = rip + instr_len;

                        if is_write {
                            if msr.MsrNumber == 0x1B {
                                apic_base = (msr.Rdx << 32) | (msr.Rax & 0xFFFF_FFFF);
                                let names = [WHvX64RegisterApicBase, WHvX64RegisterRip];
                                let values = [
                                    WHV_REGISTER_VALUE { Reg64: apic_base },
                                    WHV_REGISTER_VALUE { Reg64: next_rip },
                                ];
                                WHvSetVirtualProcessorRegisters(
                                    self.partition,
                                    self.index,
                                    names.as_ptr(),
                                    2,
                                    values.as_ptr(),
                                )?;
                            } else {
                                let val = WHV_REGISTER_VALUE { Reg64: next_rip };
                                WHvSetVirtualProcessorRegisters(
                                    self.partition,
                                    self.index,
                                    &WHvX64RegisterRip,
                                    1,
                                    &val,
                                )?;
                            }
                        } else {
                            let msr_val = if msr.MsrNumber == 0x1B { apic_base } else { 0 };
                            let names = [WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip];
                            let values = [
                                WHV_REGISTER_VALUE {
                                    Reg64: msr_val & 0xFFFF_FFFF,
                                },
                                WHV_REGISTER_VALUE {
                                    Reg64: msr_val >> 32,
                                },
                                WHV_REGISTER_VALUE { Reg64: next_rip },
                            ];
                            WHvSetVirtualProcessorRegisters(
                                self.partition,
                                self.index,
                                names.as_ptr(),
                                names.len() as u32,
                                values.as_ptr(),
                            )?;
                        }
                    }
                    r if r == WHvRunVpExitReasonCanceled => {
                        continue;
                    }
                    other => {
                        println!(
                            "\n[AetherVM] Unhandled VM exit: {:?} at RIP=0x{:X}",
                            other, exit_ctx.VpContext.Rip
                        );
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

fn reg_from_modrm(reg_idx: u8) -> WHV_REGISTER_NAME {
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

fn modrm_operand_len(bytes: &[u8], modrm_idx: usize) -> usize {
    if modrm_idx >= bytes.len() {
        return 0;
    }
    let modrm = bytes[modrm_idx];
    let md = (modrm >> 6) & 3;
    let rm = modrm & 7;
    let mut len = modrm_idx + 1;
    if md != 3 && rm == 4 {
        len += 1;
    }
    match md {
        0 => {
            if rm == 5 || (rm == 4 && modrm_idx + 1 < bytes.len() && (bytes[modrm_idx + 1] & 7) == 5) {
                len += 4;
            }
        }
        1 => len += 1,
        2 => len += 4,
        _ => {}
    }
    len
}

fn decode_mmio_write_u32(
    partition: WHV_PARTITION_HANDLE,
    vcpu: u32,
    bytes: &[u8],
) -> (u32, usize) {
    let mut i = 0;
    let mut rex = 0u8;
    while i < bytes.len() && (bytes[i] == 0x66 || bytes[i] == 0x67 || (bytes[i] & 0xF0) == 0x40) {
        if (bytes[i] & 0xF0) == 0x40 {
            rex = bytes[i];
        }
        i += 1;
    }
    if i >= bytes.len() {
        return (0, 0);
    }
    match bytes[i] {
        0x89 if i + 1 < bytes.len() => {
            let modrm = bytes[i + 1];
            let reg_idx = ((modrm >> 3) & 7) | (((rex >> 2) & 1) << 3);
            let reg_name = reg_from_modrm(reg_idx);
            let total_len = modrm_operand_len(bytes, i + 1);
            let mut val = WHV_REGISTER_VALUE::default();
            unsafe {
                let _ = WHvGetVirtualProcessorRegisters(partition, vcpu, &reg_name, 1, &mut val);
                (val.Reg32, total_len)
            }
        }
        0xC7 if i + 1 < bytes.len() => {
            let imm_off = modrm_operand_len(bytes, i + 1);
            if imm_off + 4 <= bytes.len() {
                let val = u32::from_le_bytes([
                    bytes[imm_off],
                    bytes[imm_off + 1],
                    bytes[imm_off + 2],
                    bytes[imm_off + 3],
                ]);
                (val, imm_off + 4)
            } else {
                (0, 0)
            }
        }
        _ => (0, 0),
    }
}

fn apply_mmio_read_u32(
    partition: WHV_PARTITION_HANDLE,
    vcpu: u32,
    bytes: &[u8],
    value: u32,
) -> usize {
    let mut i = 0;
    let mut rex = 0u8;
    while i < bytes.len() && (bytes[i] == 0x66 || bytes[i] == 0x67 || (bytes[i] & 0xF0) == 0x40) {
        if (bytes[i] & 0xF0) == 0x40 {
            rex = bytes[i];
        }
        i += 1;
    }
    if i + 1 < bytes.len() && bytes[i] == 0x8B {
        let modrm = bytes[i + 1];
        let reg_idx = ((modrm >> 3) & 7) | (((rex >> 2) & 1) << 3);
        let reg_name = reg_from_modrm(reg_idx);
        let total_len = modrm_operand_len(bytes, i + 1);
        let reg_val = WHV_REGISTER_VALUE {
            Reg64: value as u64,
        };
        unsafe {
            let _ = WHvSetVirtualProcessorRegisters(partition, vcpu, &reg_name, 1, &reg_val);
        }
        return total_len;
    }
    0
}