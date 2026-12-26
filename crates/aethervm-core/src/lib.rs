pub mod acpi;
pub mod boot;
pub mod cpu;
pub mod devices;
pub mod memory;
mod machine;
mod mmio;
mod network;
mod speaker;
mod wake;

pub type Result<T> = windows::core::Result<T>;

use cpu::Vcpu;
use devices::pci::PciBus;
use devices::virtio_blk::VirtioBlk;
use devices::virtio_console::{ConsoleInput, VirtioConsole};
use devices::gfxstream::Gfxstream;
use devices::virtio_gpu::{Display, VirtioGpu};
use devices::virtio_gpu_3d::VirtioGpu3d;
use devices::virtio_input::{Keyboard, Mouse, Touchscreen, VirtioInput};
use devices::virtio_net::{Cable, VirtioNet};
use devices::virtio_pci::{VirtioDevice, VirtioPci};
use devices::virtio_rng::VirtioRng;
use devices::virtio_snd::{Playback, VirtioSnd};
use devices::vmware::HostClocks;
use machine::Machine;
pub use machine::Exit;
use memory::GuestMemory;
pub use network::GuestNetwork;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use wake::{WakeQueue, Waker};
use windows::Win32::System::Hypervisor::*;

const PML4_ADDR: usize = 0x9000;
const PDPT_ADDR: usize = 0xA000;
const PD_BASE_ADDR: usize = 0xB000;

pub struct VirtualMachine {
    partition: WHV_PARTITION_HANDLE,
    vcpus: Vec<Vcpu>,
    /// Dropped before the memory, which devices may still refer to.
    pci: PciBus,
    pub memory: GuestMemory,
    clocks: HostClocks,
    wake_queue: Arc<WakeQueue>,
    /// Queues of the devices that have their own thread.
    device_queues: Vec<Arc<WakeQueue>>,
}

impl VirtualMachine {
    /// The most CPUs a VM can have.
    pub const MAX_CPUS: u32 = acpi::MAX_CPUS;
    /// The most RAM a VM can have, in bytes.
    pub const MAX_RAM: usize = 8 << 30;

    pub fn new(ram_size: usize, cpu_count: u32) -> Result<Self> {
        assert!((1..=Self::MAX_CPUS).contains(&cpu_count));
        assert!(ram_size <= Self::MAX_RAM, "Guest RAM would overlap the shared memory window");
        unsafe {
            let partition = WHvCreatePartition()?;

            // 1. Set the vCPU count
            let prop = WHV_PARTITION_PROPERTY { ProcessorCount: cpu_count };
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

            // CPUID exits only happen if they are enabled here as well as listed below.
            let mut exits = WHV_PARTITION_PROPERTY::default();
            exits.ExtendedVmExits.AsUINT64 = 1; // X64CpuidExit
            WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeExtendedVmExits,
                &exits as *const _ as *const _,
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

            // 4. Present the VMware CPUID leaves. Guests then ask for the TSC and APIC timer
            //    frequencies through the VMware backdoor port (see devices/vmware.rs), which they
            //    need because there is no PIT or HPET to calibrate against.
            let clocks = HostClocks::query()?;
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
                    Eax: (clocks.tsc_hz / 1000) as u32,
                    Ebx: (clocks.apic_hz / 1000) as u32,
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
            let vcpus = (0..cpu_count)
                .map(|index| Vcpu::new(partition, index))
                .collect::<Result<_>>()?;

            Ok(Self {
                partition,
                memory,
                vcpus,
                pci: PciBus::new(machine::interrupt_sink(partition)),
                clocks,
                wake_queue: Arc::default(),
                device_queues: Vec::new(),
            })
        }
    }

    /// Attaches a raw disk image as the next virtio-blk device (`/dev/vda`, `/dev/vdb`, ...).
    pub fn attach_disk(&mut self, path: &Path, read_only: bool) -> std::io::Result<()> {
        let serial = format!("aethervm-disk{}", self.pci.device_count());
        let disk = VirtioBlk::open(path, read_only, &serial)?;
        self.attach(disk);
        Ok(())
    }

    /// Attaches a screen like `attach_display`, with 3D acceleration on the host's GPU. `renderer`
    /// is the path of `libgfxstream_backend.dll`. Returns the display if that does not start.
    pub fn attach_accelerated_display(
        &mut self,
        display: Box<dyn Display>,
        renderer: &Path,
    ) -> std::result::Result<(), (Box<dyn Display>, windows::core::Error)> {
        let queue = Arc::new(WakeQueue::default());
        let waker = || Waker::new(&queue, self.pci.device_count());
        let (width, height) = display.size();
        let renderer = match Gfxstream::start(renderer, width, height, waker()) {
            Ok(renderer) => renderer,
            Err(e) => return Err((display, e)),
        };
        let device = VirtioPci::new(Box::new(VirtioGpu3d::new(display, renderer)));
        let doorbell = waker();
        self.pci.attach(device, Some(doorbell));
        self.device_queues.push(queue);
        Ok(())
    }

    /// Attaches a screen (`/dev/dri/card0` in the guest).
    pub fn attach_display(&mut self, display: Box<dyn Display>) {
        self.attach(VirtioGpu::new(display));
    }

    pub fn attach_keyboard(&mut self) -> Keyboard {
        let (device, keyboard) = VirtioInput::keyboard(self.next_waker());
        self.attach(device);
        keyboard
    }

    /// Attaches a touchscreen covering a screen of the given size in pixels.
    pub fn attach_touchscreen(&mut self, width: u32, height: u32) -> Touchscreen {
        let (device, touchscreen) = VirtioInput::touchscreen(width, height, self.next_waker());
        self.attach(device);
        touchscreen
    }

    /// Attaches a mouse that points at places on the screen, given in units of `Mouse::RANGE`.
    pub fn attach_mouse(&mut self) -> Mouse {
        let (device, mouse) = VirtioInput::mouse(self.next_waker());
        self.attach(device);
        mouse
    }

    /// Attaches a hardware random number generator.
    pub fn attach_rng(&mut self) {
        self.attach(VirtioRng);
    }

    /// Attaches an Ethernet card. If it is `connected`, the guest can use the host's internet
    /// connection through it, and the host can reach the guest through the returned network;
    /// otherwise its cable is unplugged.
    pub fn attach_network_card(
        &mut self,
        connected: bool,
    ) -> std::io::Result<Option<GuestNetwork>> {
        let index = self.pci.device_count();
        let queue = Arc::new(WakeQueue::default());
        let cable = Cable::new(Waker::new(&queue, index));
        let network =
            if connected { Some(network::start_router(Arc::clone(&cable))?) } else { None };
        let mac = [0x02, 0x41, 0x56, 0x4D, 0x00, index as u8]; // Locally administered
        let router = network.as_ref().map(GuestNetwork::network);
        let device = VirtioPci::new(Box::new(VirtioNet::new(mac, cable, router)));
        self.pci.attach(device, Some(Waker::new(&queue, index)));
        self.device_queues.push(queue);
        Ok(network)
    }

    /// Attaches a sound card that plays on the host's default output device.
    pub fn attach_sound_card(&mut self) -> std::io::Result<()> {
        let index = self.pci.device_count();
        let queue = Arc::new(WakeQueue::default());
        let playback = Playback::new(Waker::new(&queue, index));
        speaker::start(Arc::clone(&playback))?;
        let device = VirtioPci::new(Box::new(VirtioSnd::new(playback)));
        self.pci.attach(device, Some(Waker::new(&queue, index)));
        self.device_queues.push(queue);
        Ok(())
    }

    /// The waker for the device that is attached next.
    fn next_waker(&self) -> Waker {
        Waker::new(&self.wake_queue, self.pci.device_count())
    }

    fn attach(&mut self, device: impl VirtioDevice + 'static) {
        self.pci.attach(VirtioPci::new(Box::new(device)), None);
    }

    /// Attaches a console as the next `/dev/hvc0`, `/dev/hvc1`, ... in the guest. Returns the
    /// writer that sends input to it.
    pub fn attach_console(&mut self, output: Box<dyn Write + Send>) -> ConsoleInput {
        let (console, input) = VirtioConsole::new(output, self.next_waker());
        self.attach(console);
        input
    }

    /// Maps the first 4 GB of GPA 1:1 using 2 MB huge pages, writes ACPI MADT/FADT/DSDT tables,
    /// and switches vCPU 0 to 64-bit Long Mode. The guest starts the others itself.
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

        acpi::write_acpi_tables(&self.memory, self.vcpus.len() as u32);

        self.vcpus[0]
            .setup_long_mode(PML4_ADDR as u64, entry_rip, stack_rsp, rsi)
    }

    /// Runs the guest until it stops, and tells why it did.
    pub fn boot(&mut self) -> Result<Exit> {
        let machine = Machine::new(
            self.partition,
            &self.memory,
            &self.pci,
            &self.clocks,
            &self.wake_queue,
            &self.device_queues,
        );
        machine.run(&self.vcpus)?;
        Ok(machine.exit())
    }
}

impl Drop for VirtualMachine {
    fn drop(&mut self) {
        unsafe {
            let _ = WHvDeletePartition(self.partition);
        }
    }
}