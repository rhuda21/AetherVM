pub mod acpi;
pub mod boot;
pub mod cpu;
pub mod devices;
pub mod memory;

pub type Result<T> = windows::core::Result<T>;

use cpu::Vcpu;
use devices::serial::SerialConsole;
use memory::GuestMemory;
use windows::Win32::System::Hypervisor::*;

const PML4_ADDR: usize = 0x9000;
const PDPT_ADDR: usize = 0xA000;
const PD_BASE_ADDR: usize = 0xB000;

pub struct VirtualMachine {
    partition: WHV_PARTITION_HANDLE,
    pub memory: GuestMemory,
    vcpu: Vcpu,
}

impl VirtualMachine {
    pub fn new(ram_size: usize) -> Result<Self> {
        unsafe {
            let partition = WHvCreatePartition()?;

            // 1. Set vCPU count = 1
            let prop = WHV_PARTITION_PROPERTY { ProcessorCount: 1 };
            WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeProcessorCount,
                &prop as *const _ as *const _,
                std::mem::size_of::<WHV_PARTITION_PROPERTY>() as u32,
            )?;

            // 2. Enable WHPX built-in xAPIC
            let apic_prop = WHV_PARTITION_PROPERTY {
                LocalApicEmulationMode: WHvX64LocalApicEmulationModeXApic,
            };
            WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeLocalApicEmulationMode,
                &apic_prop as *const _ as *const _,
                std::mem::size_of::<WHV_PARTITION_PROPERTY>() as u32,
            )?;

            // 3. Intercept CPUID leaf 1 so cpu.rs sets ECX bit 31 (HYPERVISOR present)
            let cpuid_exits: [u32; 1] = [1];
            WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeCpuidExitList,
                cpuid_exits.as_ptr() as *const _,
                std::mem::size_of_val(&cpuid_exits) as u32,
            )?;

            // 4. Inject Hypervisor CPUID leaves (0x40000000 & 0x40000010) directly into WHPX
            let cpuid_results = [
                WHV_X64_CPUID_RESULT {
                    Function: 0x4000_0000,
                    Reserved: [0; 3],
                    Eax: 0x4000_0010,
                    Ebx: u32::from_le_bytes(*b"VMwa"),
                    Ecx: u32::from_le_bytes(*b"reVM"),
                    Edx: u32::from_le_bytes(*b"ware"),
                },
                WHV_X64_CPUID_RESULT {
                    Function: 0x4000_0010,
                    Reserved: [0; 3],
                    Eax: 3_000_000,
                    Ebx: 1_000_000,
                    Ecx: 0,
                    Edx: 0,
                },
            ];
            WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeCpuidResultList,
                cpuid_results.as_ptr() as *const _,
                std::mem::size_of_val(&cpuid_results) as u32,
            )?;

            WHvSetupPartition(partition)?;

            let memory = GuestMemory::new(partition, ram_size)?;
            let vcpu = Vcpu::new(partition, 0)?;

            Ok(Self {
                partition,
                memory,
                vcpu,
            })
        }
    }

    /// Maps the first 4 GB of GPA 1:1 using 2 MB huge pages, writes ACPI MADT/FADT/DSDT tables,
    /// and switches vCPU 0 to 64-bit Long Mode.
    pub fn init_long_mode(&self, entry_rip: u64, stack_rsp: u64, rsi: u64) -> Result<()> {
        const PAGE_PRESENT: u64 = 1 << 0;
        const PAGE_WRITABLE: u64 = 1 << 1;
        const PAGE_HUGE_2MB: u64 = 1 << 7;

        self.memory
            .write_u64(PML4_ADDR, (PDPT_ADDR as u64) | PAGE_PRESENT | PAGE_WRITABLE);

        for pdpt_idx in 0..4usize {
            let pd_addr = PD_BASE_ADDR + pdpt_idx * 0x1000;
            self.memory.write_u64(
                PDPT_ADDR + pdpt_idx * 8,
                (pd_addr as u64) | PAGE_PRESENT | PAGE_WRITABLE,
            );

            for pd_idx in 0..512usize {
                let phys_addr = ((pdpt_idx * 512 + pd_idx) as u64) * 0x20_0000;
                self.memory.write_u64(
                    pd_addr + pd_idx * 8,
                    phys_addr | PAGE_PRESENT | PAGE_WRITABLE | PAGE_HUGE_2MB,
                );
            }
        }

        acpi::write_acpi_tables(&self.memory);

        self.vcpu
            .setup_long_mode(PML4_ADDR as u64, entry_rip, stack_rsp, rsi)
    }

    pub fn boot(&self) -> Result<()> {
        let mut serial = SerialConsole::new(self.partition, 0);
        self.vcpu.run_loop(&self.memory, &mut serial)
    }
}

impl Drop for VirtualMachine {
    fn drop(&mut self) {
        unsafe {
            let _ = WHvDeletePartition(self.partition);
        }
    }
}