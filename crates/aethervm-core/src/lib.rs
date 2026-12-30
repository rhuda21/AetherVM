pub mod acpi;
pub mod boot;
pub mod cpu;
pub mod devices;
mod emulator;
pub mod memory;
mod machine;
mod mmio;
mod network;
mod smbios;
mod speaker;
mod wake;

pub type Result<T> = windows::core::Result<T>;

use cpu::Vcpu;
use devices::flash::Flash;
use devices::fw_cfg::FwCfg;
use devices::hard_disk::HardDisk;
use devices::pci::PciBus;
use devices::ahci::{Ahci, Unit};
use devices::basic_display::BasicDisplay;
use devices::cd_drive::CdDrive;
use devices::e1000e::{E1000e, Model};
use devices::ps2::Ps2Keyboard;
use devices::svga::Svga;
pub use devices::svga::Level as SvgaLevel;
use devices::svga3d;
pub use devices::svga3d::record::record_to as record_graphics_to;
use devices::usb_sound::UsbSound;
use devices::xhci::Xhci;
use devices::virtio_blk::VirtioBlk;
use devices::virtio_console::{ConsoleInput, VirtioConsole};
use devices::gfxstream::Gfxstream;
use devices::virtio_gpu::{Display, VirtioGpu};
use devices::virtio_gpu_3d::VirtioGpu3d;
use devices::virtio_input::{Keyboard, Mouse, Pointer, Touchscreen, VirtioInput};
use devices::virtio_net::{Cable, Network, VirtioNet};
use devices::virtio_pci::{VirtioDevice, VirtioPci};
use devices::virtio_rng::VirtioRng;
use devices::virtio_snd::{Playback, VirtioSnd};
use devices::vmware::HostClocks;
use devices::vmware_messages::Messages;
use machine::{FirmwareDevices, Machine};
pub use machine::Exit;
use memory::GuestMemory;
pub use network::bridge::{adapters as network_adapters, is_available as can_bridge};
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

/// The speed of the APIC timers that OVMF is built for
const FIRMWARE_APIC_HZ: u64 = 1_000_000_000;

/// Where the firmware can look for a system.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BootDevice {
    Disc,
    Disk,
    /// A PXE server
    Network,
}

/// The kinds of network cards.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NetworkCard {
    /// The fastest, but not every system has a driver for it
    Virtio,
    /// An Intel 82574L, for newer systems without a driver for the first
    Intel82574,
    /// An Intel 82540EM, which older systems know too
    Intel82540,
}

/// What the cable of a network card leads to.
#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    Unplugged,
    /// The host's internet connection
    Shared,
    /// The same network as the computer, where the card is a device of its own. It is reached
    /// through the host's card of this name, or the one with the internet connection.
    Bridged(Option<String>),
}

/// The cable of a network card, which can be moved to another network while the machine runs.
pub struct Plug {
    cable: Arc<Cable>,
    mac: [u8; 6],
    link: Mutex<Link>,
}

impl Plug {
    /// What the cable leads to now.
    pub fn link(&self) -> Link {
        self.link.lock().unwrap().clone()
    }

    /// Moves the cable. If that fails, everything stays as it was.
    pub fn move_to(&self, link: &Link) -> std::io::Result<()> {
        let mut now = self.link.lock().unwrap();
        if *now != *link {
            let network = start_network(&self.cable, self.mac, link)?;
            self.cable.reconnect(network);
            *now = link.clone();
        }
        Ok(())
    }
}

fn start_network(
    cable: &Arc<Cable>,
    mac: [u8; 6],
    link: &Link,
) -> std::io::Result<Option<Arc<dyn Network>>> {
    let cable = Arc::clone(cable);
    Ok(match link {
        Link::Unplugged => None,
        Link::Shared => Some(network::start_router(cable)?.network()),
        Link::Bridged(adapter) => Some(network::bridge::start(cable, mac, adapter.as_deref())?),
    })
}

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
    /// The kinds of devices in the order the firmware should try them
    boot_order: Vec<BootDevice>,
    /// The machine's number (UUID), which systems and network servers may ask for
    id: [u8; 16],
    /// The driver with which the firmware can use an Intel network card
    intel_rom: Option<Vec<u8>>,
    usb_sound: bool,
    /// The devices it can start from, by their place
    boot_places: Vec<(BootDevice, String)>,
    /// How many bridged network cards there are, whose places come first
    bridged_count: usize,
    clocks: HostClocks,
    wake_queue: Arc<WakeQueue>,
    /// Queues of the devices that have their own thread.
    device_queues: Vec<Arc<WakeQueue>>,
}

/// The one among the exits of a virtual machine that are off at first
const FAULT_EXITS: u64 = 1 << 2;

/// What the hypervisor can do, or 0 if it does not tell.
fn capability(code: WHV_CAPABILITY_CODE) -> u64 {
    let mut val = 0u64;
    let size = std::mem::size_of::<u64>() as u32;
    match unsafe { WHvGetCapability(code, &mut val as *mut _ as *mut _, size, None) } {
        Ok(()) => val,
        Err(_) => 0,
    }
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

            // CPUID exits only happen if they are enabled here as well as listed below. The others
            // are for MSRs that the hypervisor does not know, which would crash a Windows guest.
            let mut exits = WHV_PARTITION_PROPERTY::default();
            exits.ExtendedVmExits.AsUINT64 = 3; // X64CpuidExit, X64MsrExit
            // Faults only exit once `catch_questions` asks for it.
            if capability(WHvCapabilityCodeExtendedVmExits) & FAULT_EXITS != 0 {
                exits.ExtendedVmExits.AsUINT64 |= FAULT_EXITS;
            }
            WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeExtendedVmExits,
                &exits as *const _ as *const _,
                std::mem::size_of::<WHV_PARTITION_PROPERTY>() as u32,
            )?;

            // 3. Intercept the CPUID leaves that cpu.rs changes
            let cpuid_exits: [u32; 2] = [1, 6];
            WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeCpuidExitList,
                cpuid_exits.as_ptr() as *const _,
                std::mem::size_of_val(&cpuid_exits) as u32,
            )?;

            // 4. Present the VMware CPUID leaves. Guests then ask for the TSC and APIC timer
            //    frequencies through the VMware backdoor port (see devices/vmware.rs), which they
            //    need because there is no PIT or HPET to calibrate against.
            let mut clocks = HostClocks::query()?;
            // The firmware does not ask, and takes this speed for granted. With Windows' usual
            // 200 MHz all its waiting takes five times as long.
            let speed = WHV_PARTITION_PROPERTY { InterruptClockFrequency: FIRMWARE_APIC_HZ };
            let result = WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeInterruptClockFrequency,
                &speed as *const _ as *const _,
                std::mem::size_of::<u64>() as u32,
            );
            if result.is_ok() {
                clocks.apic_hz = FIRMWARE_APIC_HZ;
            }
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
                boot_order: vec![BootDevice::Disc, BootDevice::Disk],
                id: [0; 16],
                intel_rom: None,
                usb_sound: false,
                boot_places: Vec::new(),
                bridged_count: 0,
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
        self.boot_places.push((BootDevice::Disk, format!("/pci@i0cf8/scsi@{slot:x}/disk@0,0")));
        Ok(())
    }

    /// Attaches a SATA controller with a CD/DVD drive, a raw disk image (`/dev/sda`) or both. Every
    /// system has a driver for it.
    pub fn attach_sata(
        &mut self,
        drive: Option<CdDrive>,
        disk: Option<&Path>,
    ) -> std::io::Result<()> {
        const FUNCTION: u32 = 2;
        let drive = drive.map(|drive| (BootDevice::Disc, Unit::Drive(drive)));
        let disk = disk.map(HardDisk::open).transpose()?;
        let disk = disk.map(|disk| (BootDevice::Disk, Unit::Disk(disk)));
        let (kinds, units): (Vec<_>, Vec<_>) = [drive, disk].into_iter().flatten().unzip();
        if units.is_empty() {
            return Ok(());
        }
        let controller = Ahci::new(units);
        if self.firmware.is_none() {
            self.pci.attach(controller, None);
            return Ok(());
        }
        self.pci.attach_to_board(FUNCTION, controller);
        for (port, kind) in kinds.into_iter().enumerate() {
            let place = format!("/pci@i0cf8/pci8086,2922@1f,{FUNCTION}/drive@{port}/disk@0");
            self.boot_places.push((kind, place));
        }
        Ok(())
    }

    /// Gives Intel network cards that are attached from now on a driver for the firmware, which has
    /// none of its own. Each model needs another one. Without it, the firmware cannot start from
    /// the network with them.
    pub fn set_intel_rom(&mut self, rom: Vec<u8>) {
        self.intel_rom = Some(rom);
    }

    /// Gives the machine its number (UUID). It should stay the same, and differ from others.
    pub fn set_id(&mut self, id: [u8; 16]) {
        self.id = id;
    }

    /// Tells the firmware where to look for a system, and in which order.
    pub fn set_boot_order(&mut self, order: &[BootDevice]) {
        self.boot_order = order.to_vec();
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

    /// Attaches a screen with a simple graphics card, which works with systems that have no driver
    /// for the other one. The firmware chooses its size once.
    pub fn attach_basic_display(&mut self, display: Box<dyn Display>) -> Result<()> {
        let queue = Arc::new(WakeQueue::default());
        let waker = Waker::new(&queue, self.pci.device_count());
        let device = BasicDisplay::new(display, self.memory.mapper(), waker)?;
        self.pci.attach(device, None);
        self.device_queues.push(queue);
        Ok(())
    }

    /// Attaches a screen with a graphics card like the one of VMware's machines. Linux has a driver
    /// for it, and Windows can get one. With `has_3d`, the guest can draw with the host's graphics
    /// card, if that is good enough.
    pub fn attach_svga_display(
        &mut self,
        display: Box<dyn Display>,
        has_3d: bool,
        level: SvgaLevel,
    ) -> Result<()> {
        let abilities = if has_3d { svga3d::abilities() } else { Ok(Vec::new()) };
        let abilities = abilities.unwrap_or_else(|e| {
            eprintln!("[AetherVM] No 3D: {e}");
            Vec::new()
        });
        let (mut level, mut more) = (level, Vec::new());
        if level == SvgaLevel::DirectX11 && !abilities.is_empty() {
            match svga3d::dx::abilities() {
                Ok(entries) => more = entries,
                Err(e) => {
                    eprintln!("[AetherVM] No DirectX 11: {e}");
                    level = SvgaLevel::SharedMemory;
                }
            }
        }
        let queue = Arc::new(WakeQueue::default());
        let waker = Waker::new(&queue, self.pci.device_count());
        let mappers = [self.memory.mapper(), self.memory.mapper()];
        let card = Svga::new(display, mappers, waker, abilities, more, level)?;
        self.clocks.graphics = Some(card.abilities());
        self.clocks.messages = Some(Messages::default());
        if let Err(e) = self.catch_questions() {
            eprintln!("[AetherVM] Programs of VMware's graphics driver cannot run: {e}");
        }
        self.pci.attach(card, None);
        self.device_queues.push(queue);
        Ok(())
    }

    /// Has the CPUs stop when a program does what it may not, as it could be a question to VMware's
    /// query port.
    fn catch_questions(&self) -> Result<()> {
        let prop = WHV_PARTITION_PROPERTY { ExceptionExitBitmap: 1 << cpu::PROTECTION_FAULT };
        unsafe {
            WHvSetPartitionProperty(
                self.partition,
                WHvPartitionPropertyCodeExceptionExitBitmap,
                &prop as *const _ as *const _,
                std::mem::size_of::<u64>() as u32,
            )
        }
    }

    pub fn attach_keyboard(&mut self) -> Keyboard {
        let old = self.firmware.as_ref().map(|firmware| firmware.keyboard.clone());
        let (device, keyboard) = VirtioInput::keyboard(self.next_waker(), old);
        self.attach(device);
        keyboard
    }

    /// Attaches a keyboard with a mouse that moves the pointer from where it is.
    pub fn attach_keyboard_with_pointer(&mut self) -> (Keyboard, Pointer) {
        let (device, keyboard, pointer) = VirtioInput::keyboard_with_pointer(self.next_waker());
        self.attach(device);
        (keyboard, pointer)
    }

    /// Attaches a touchscreen covering a screen of the given size in pixels.
    pub fn attach_touchscreen(&mut self, width: u32, height: u32) -> Touchscreen {
        let (device, touchscreen) = VirtioInput::touchscreen(width, height, self.next_waker());
        self.attach(device);
        touchscreen
    }

    /// Attaches a mouse that points at places on the screen, given in units of `Mouse::RANGE`.
    pub fn attach_mouse(&mut self) -> Mouse {
        let mut usb = None;
        if self.firmware.is_some() || self.usb_sound {
            let queue = Arc::new(WakeQueue::default());
            let waker = Waker::new(&queue, self.pci.device_count());
            let sound = self.usb_sound.then(|| Playback::new(waker.clone()));
            let sound = sound.and_then(|playback| match speaker::start(Arc::clone(&playback)) {
                Ok(()) => Some(UsbSound::new(playback)),
                Err(e) => {
                    eprintln!("[AetherVM] No sound: {e}");
                    None
                }
            });
            let (controller, mouse) = Xhci::new(waker, sound);
            self.pci.attach(controller, None);
            self.device_queues.push(queue);
            usb = Some(mouse);
        }
        let (device, mouse) = VirtioInput::mouse(self.next_waker(), usb);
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
        // Locally administered. Nobody but this computer sees it.
        let mac = [0x02, 0x41, 0x56, 0x4D, 0x00, self.pci.device_count() as u8];
        let (_, network) = self.attach_card(NetworkCard::Virtio, mac, |cable| {
            let network = if connected { Some(network::start_router(cable)?) } else { None };
            Ok((network.as_ref().map(GuestNetwork::network), network))
        })?;
        Ok(network)
    }

    /// Attaches an Ethernet card of a `kind` whose cable can be moved later. `mac` must differ
    /// from that of everything else on the networks it is bridged to.
    pub fn attach_movable_card(
        &mut self,
        kind: NetworkCard,
        mac: [u8; 6],
        link: Link,
    ) -> std::io::Result<Plug> {
        let (cable, ()) =
            self.attach_card(kind, mac, |cable| Ok((start_network(&cable, mac, &link)?, ())))?;
        if matches!(link, Link::Bridged(_)) {
            // The firmware tries these first, as only they can have a server to start from.
            let place = self.boot_places.pop().expect("just attached");
            self.boot_places.insert(self.bridged_count, place);
            self.bridged_count += 1;
        }
        Ok(Plug { cable, mac, link: Mutex::new(link) })
    }

    fn attach_card<T>(
        &mut self,
        kind: NetworkCard,
        mac: [u8; 6],
        connect: impl FnOnce(Arc<Cable>) -> std::io::Result<(Option<Arc<dyn Network>>, T)>,
    ) -> std::io::Result<(Arc<Cable>, T)> {
        let index = self.pci.device_count();
        let queue = Arc::new(WakeQueue::default());
        let cable = Cable::new(Waker::new(&queue, index));
        let (network, result) = connect(Arc::clone(&cable))?;
        cable.connect(network);
        let plug = Arc::clone(&cable);
        let waker = Waker::new(&queue, index);
        let slot = match kind {
            NetworkCard::Virtio => {
                let device = VirtioPci::new(Box::new(VirtioNet::new(mac, cable)));
                self.pci.attach(device, Some(waker))
            }
            NetworkCard::Intel82574 | NetworkCard::Intel82540 => {
                let is_old = kind == NetworkCard::Intel82540;
                let model = if is_old { Model::I82540 } else { Model::I82574 };
                let device = E1000e::new(model, mac, cable, waker);
                let slot = self.pci.attach(device, None);
                if let Some(rom) = self.intel_rom.clone() {
                    self.pci.add_rom(rom);
                }
                slot
            }
        };
        let place = format!("/pci@i0cf8/ethernet@{slot:x}/ethernet-phy@0");
        self.boot_places.push((BootDevice::Network, place));
        self.device_queues.push(queue);
        Ok((plug, result))
    }

    /// Adds a USB sound card to the controller that comes with the mouse, which must be attached
    /// after this. Windows has a driver for it.
    pub fn use_usb_sound_card(&mut self) {
        self.usb_sound = true;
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
        let mut places = Vec::new();
        for kind in &self.boot_order {
            let of_kind = self.boot_places.iter().filter(|(known, _)| known == kind);
            places.extend(of_kind.map(|(_, place)| place.as_str()));
        }
        let mut files = vec![
            ("etc/e820", ram.collect()),
            ("bootorder", (places.join("\n") + "\0").into_bytes()),
            ("etc/boot-menu-wait", FIRMWARE_WAIT.to_le_bytes().to_vec()),
        ];
        files.extend(acpi::firmware_files(&self.memory, cpu_count));
        files.extend(smbios::firmware_files(&self.memory, cpu_count, self.id));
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
        self.pci.detach_all(); // They may have memory in the partition.
        unsafe {
            let _ = WHvDeletePartition(self.partition);
        }
    }
}