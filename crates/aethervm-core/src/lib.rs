pub mod acpi;
pub mod boot;
pub mod cpu;
pub mod devices;
mod emulator;
pub mod memory;
mod machine;
mod mmio;
mod network;
mod speaker;
mod wake;

pub type Result<T> = windows::core::Result<T>;

use cpu::Vcpu;
use devices::flash::Flash;
use devices::fw_cfg::FwCfg;
use devices::pci::PciBus;
use devices::ahci::Ahci;
use devices::cd_drive::{CdDrive, DiscTray};
use devices::ps2::Ps2Keyboard;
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
use machine::{FirmwareDevices, Machine};
pub use machine::Exit;
use memory::GuestMemory;
pub use network::GuestNetwork;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use wake::{WakeQueue, Waker};
use windows::Win32::System::Hypervisor::*;

const PML4_ADDR: usize = 0x9000;
const PDPT_ADDR: usize = 0xA000;
const PD_BASE_ADDR: usize = 0xB000;

/// How long the firmware waits for a key that opens its menu, in milliseconds
const FIRMWARE_WAIT: u16 = 1000;

/// What starts the machine if it is not started inside a kernel
struct Firmware {
    flash: Mutex<Flash>,
    keyboard: Ps2Keyboard,
}

pub struct VirtualMachine {
    partition: WHV_PARTITION_HANDLE,
    vcpus: Vec<Vcpu>,
    /// Dropped before the memory, which devices may still refer to.
    pci: PciBus,
    pub memory: GuestMemory,
    firmware: Option<Firmware>,
    /// The disks and discs in the order the firmware should try them, by their place
    start_order: Vec<String>,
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
                firmware: None,
                start_order: Vec::new(),
                clocks,
                wake_queue: Arc::default(),
                device_queues: Vec::new(),
            })
        }
    }

    /// Makes the machine start like a real PC, with UEFI firmware (OVMF): `code` is its program, and
    /// `settings` the file with what it remembers. Call this before attaching devices.
    pub fn install_firmware(&mut self, code: &[u8], settings: &Path) -> std::io::Result<()> {
        assert_eq!(self.pci.device_count(), 0);
        self.pci.become_q35();
        let flash = Mutex::new(Flash::new(&self.memory, code, settings)?);
        let keyboard = Ps2Keyboard::new(Waker::new(&self.wake_queue, machine::LEGACY_SOURCE));
        self.firmware = Some(Firmware { flash, keyboard });
        Ok(())
    }

    /// Attaches a raw disk image as the next virtio-blk device (`/dev/vda`, `/dev/vdb`, ...).
    pub fn attach_disk(&mut self, path: &Path, read_only: bool) -> std::io::Result<()> {
        let serial = format!("aethervm-disk{}", self.pci.device_count());
        let disk = VirtioBlk::open(path, read_only, &serial)?;
        let slot = self.pci.attach(VirtioPci::new(Box::new(disk)), None);
        self.start_order.push(format!("/pci@i0cf8/scsi@{slot:x}/disk@0,0"));
        Ok(())
    }

    /// Attaches a CD/DVD drive with a disc image in it, or none. It needs the firmware's
    /// kind of machine.
    pub fn attach_disc_drive(&mut self, image: Option<&Path>) -> std::io::Result<DiscTray> {
        const SATA_FUNCTION: u32 = 2;
        let drive = CdDrive::new(image)?;
        let tray = drive.tray();
        self.pci.attach_to_board(SATA_FUNCTION, Ahci::new(drive));
        // Before the disks, as systems are installed from discs
        self.start_order.insert(0, "/pci@i0cf8/pci8086,2922@1f,2/drive@0/disk@0".to_owned());
        Ok(tray)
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
        let mut display = display;
        let resized = waker();
        display.on_resize(Box::new(move || resized.wake()));
        let device = VirtioPci::new(Box::new(VirtioGpu3d::new(display, renderer)));
        let doorbell = waker();
        self.pci.attach(device, Some(doorbell));
        self.device_queues.push(queue);
        Ok(())
    }

    /// Attaches a screen (`/dev/dri/card0` in the guest).
    pub fn attach_display(&mut self, mut display: Box<dyn Display>) {
        let resized = self.next_waker();
        display.on_resize(Box::new(move || resized.wake()));
        self.attach(VirtioGpu::new(display));
    }

    pub fn attach_keyboard(&mut self) -> Keyboard {
        let old = self.firmware.as_ref().map(|firmware| firmware.keyboard.clone());
        let (device, keyboard) = VirtioInput::keyboard(self.next_waker(), old);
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

    /// What the firmware needs to know about the machine.
    fn describe_to_firmware(&self) -> FwCfg {
        let cpu_count = self.vcpus.len() as u32;
        const RAM: u32 = 1;
        let ram = self.memory.regions().flat_map(|(start, size)| {
            [&start.to_le_bytes()[..], &size.to_le_bytes(), &RAM.to_le_bytes()].concat()
        });
        let mut files = vec![
            ("etc/e820", ram.collect()),
            ("bootorder", (self.start_order.join("\n") + "\0").into_bytes()),
            ("etc/boot-menu-wait", FIRMWARE_WAIT.to_le_bytes().to_vec()),
        ];
        files.extend(acpi::firmware_files(&self.memory, cpu_count));
        FwCfg::new(cpu_count as u16, files)
    }

    /// Runs the guest until it stops, and tells why it did.
    pub fn boot(&mut self) -> Result<Exit> {
        if self.firmware.is_some() {
            self.vcpus[0].setup_reset()?;
        }
        let firmware = self.firmware.as_ref().map(|firmware| FirmwareDevices {
            flash: &firmware.flash,
            config: Mutex::new(self.describe_to_firmware()),
            keyboard: &firmware.keyboard,
        });
        let machine = Machine::new(
            self.partition,
            &self.memory,
            &self.pci,
            &self.clocks,
            &self.wake_queue,
            &self.device_queues,
            firmware,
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