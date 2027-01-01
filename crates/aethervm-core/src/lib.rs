pub mod acpi;
pub mod boot;
mod clock;
pub mod cpu;
pub mod devices;
pub mod disk;
mod emulator;
pub mod memory;
mod machine;
mod mmio;
mod network;
mod smbios;
mod speaker;
mod usb_host;
mod wake;
mod watch;

pub type Result<T> = windows::core::Result<T>;

use cpu::Vcpu;
use devices::flash::Flash;
use devices::tpm::Tpm;
use devices::fw_cfg::FwCfg;
use devices::hard_disk::HardDisk;
use devices::ioapic::OldController;
use devices::pci::{I440FX_IDE, I440FX_USB, PciBus};
use devices::pcnet::Pcnet;
use devices::ac97::Ac97;
use devices::folder_9p::Shared;
use devices::tools::Tools;
use devices::ahci::{Ahci, Unit};
use devices::ide::{self, Ide};
use devices::basic_display::BasicDisplay;
use devices::cd_drive::CdDrive;
use devices::e1000e::{E1000e, Model};
use devices::ps2::Ps2Keyboard;
use devices::svga::Svga;
use devices::vga::Vga;
pub use devices::svga::Level as SvgaLevel;
use devices::svga3d;
pub use devices::svga3d::record::record_to as record_graphics_to;
pub use devices::usb_ip::UsbId;
pub use clock::Pauser;
pub use usb_host::{HostUsbDevice, usb_devices, usb_program};
use devices::usb_ip;
pub use devices::usb_port::{UsbEvent, UsbPort};
use devices::usb_sound::UsbSound;
use devices::sound_blaster::SoundBlaster;
use devices::uhci::Uhci;
use devices::xhci::Xhci;
use devices::virtio_9p::Virtio9p;
use devices::virtio_blk::VirtioBlk;
use devices::virtio_console::{ConsoleInput, VirtioConsole};
use devices::gfxstream::Gfxstream;
use devices::virtio_gpu::{Display, VirtioGpu};
use devices::virtio_gpu_3d::VirtioGpu3d;
use devices::virtio_input::{Keyboard, Mouse, Pointer, Touchscreen, VirtioInput};
use devices::virtio_net::{Cable, Network, VirtioNet};
use devices::virtio_pci::{VirtioDevice, VirtioPci};
use devices::virtio_rng::VirtioRng;
use devices::virtio_vga::{self, SharedDisplay, VirtioVga};
use devices::virtio_snd::{Playback, VirtioSnd};
use devices::vmware::HostClocks;
use devices::vmware_messages::Messages;
use machine::{FirmwareDevices, Machine};
pub use machine::{Exit, TroubleSink};
use memory::{GuestMemory, HostMemory};
pub use network::bridge::{adapters as network_adapters, is_available as can_bridge};
pub use network::GuestNetwork;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use wake::{WakeQueue, Waker};
pub use watch::Trouble;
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
    /// An AMD PCnet-PCI II, which systems from Windows 95 to XP know
    Pcnet,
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
    kind: FirmwareKind,
    keyboard: Ps2Keyboard,
}

enum FirmwareKind {
    Uefi(Mutex<Flash>),
    /// It is in memory, and has a part for the graphics card.
    Bios { _rom: HostMemory, screen: Vec<u8> },
}

/// The kinds of USB controllers. There is none for USB 2.0, as neither the mouse nor the sound card
/// is that fast: real boards with USB 2.0 connect such devices to a USB 1.1 controller too.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UsbVersion {
    /// UHCI, known to every system with USB
    Usb1,
    /// xHCI, known to Windows since version 8
    Usb3,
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
    /// Texts for the system that the firmware passes on
    notes: Vec<String>,
    /// The driver with which the firmware can use an Intel or AMD network card
    network_rom: Option<Vec<u8>>,
    /// The name of the part of the BIOS for the graphics card
    screen_file: &'static str,
    usb_sound: bool,
    usb_version: Option<UsbVersion>,
    needs_usb_port: bool,
    usb_port: Option<UsbPort>,
    old_sound: Option<Mutex<SoundBlaster>>,
    tpm: Option<Mutex<Tpm>>,
    /// The devices it can start from, by their place
    boot_places: Vec<(BootDevice, String)>,
    /// How many bridged network cards there are, whose places come first
    bridged_count: usize,
    clocks: HostClocks,
    pauser: Pauser,
    wake_queue: Arc<WakeQueue>,
    /// Queues of the devices that have their own thread.
    device_queues: Vec<Arc<WakeQueue>>,
    on_trouble: Option<TroubleSink>,
    failure: Option<String>,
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
        Self::create(ram_size, cpu_count, false)
    }

    /// Like `new`, but the machine's processors can run virtual machines themselves. Not every
    /// computer can do that.
    pub fn with_nesting(ram_size: usize, cpu_count: u32) -> Result<Self> {
        Self::create(ram_size, cpu_count, true)
    }

    fn create(ram_size: usize, cpu_count: u32, nested: bool) -> Result<Self> {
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

            if nested {
                let prop = WHV_PARTITION_PROPERTY { NestedVirtualization: true.into() };
                WHvSetPartitionProperty(
                    partition,
                    WHvPartitionPropertyCodeNestedVirtualization,
                    &prop as *const _ as *const _,
                    std::mem::size_of::<windows::Win32::Foundation::BOOL>() as u32,
                )?;
            }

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
                notes: Vec::new(),
                network_rom: None,
                screen_file: Vga::ROM_FILE,
                usb_sound: false,
                usb_version: None,
                needs_usb_port: false,
                usb_port: None,
                old_sound: None,
            tpm: None,
                boot_places: Vec::new(),
                bridged_count: 0,
                clocks,
                pauser: Pauser::new(partition, cpu_count),
                wake_queue: Arc::default(),
                device_queues: Vec::new(),
                on_trouble: None,
                failure: None,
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
        self.firmware = Some(Firmware { kind: FirmwareKind::Uefi(flash), keyboard });
        Ok(())
    }

    /// Gives a machine with UEFI firmware a TPM 2.0. `library` is the path of `aethervm_tpm.dll`,
    /// and `state` the file that keeps the keys.
    pub fn attach_tpm(&mut self, library: &Path, state: &Path) -> std::io::Result<()> {
        self.tpm = Some(Mutex::new(Tpm::open(library, state)?));
        Ok(())
    }

    /// Makes the machine start like an older PC, with a BIOS (SeaBIOS): `code` is its program, and
    /// `screen` the part for the graphics card, of which each needs another one. Call this before attaching devices.
    pub fn install_bios(&mut self, code: &[u8], screen: Vec<u8>) -> Result<()> {
        const END: u64 = 1 << 32;
        /// The last part is also at the end of the first megabyte.
        const OLD_SIZE: usize = 0x2_0000;
        const OLD_END: usize = 0x10_0000;
        assert_eq!(self.pci.device_count(), 0);
        assert!(code.len() >= OLD_SIZE && code.len() % 0x1000 == 0, "not a BIOS");
        self.memory.make_room_for_old_screen()?;
        let rom = HostMemory::new(code.len())?;
        rom.write(0, code);
        self.memory.mapper().map_rom(END - code.len() as u64, &rom)?;
        self.memory.write_bytes(OLD_END - OLD_SIZE, &code[code.len() - OLD_SIZE..]);
        self.pci.become_i440fx();
        let partition = self.partition;
        let notify = move || {
            // It looks at the interrupt controller before it goes on.
            let _ = unsafe { WHvCancelRunVirtualProcessor(partition, 0, 0) };
        };
        self.pci.io_apic().lock().unwrap().old = Some(OldController::new(Box::new(notify)));
        let keyboard = Ps2Keyboard::new(Waker::new(&self.wake_queue, machine::LEGACY_SOURCE));
        self.firmware = Some(Firmware { kind: FirmwareKind::Bios { _rom: rom, screen }, keyboard });
        Ok(())
    }

    fn has_bios(&self) -> bool {
        matches!(&self.firmware, Some(Firmware { kind: FirmwareKind::Bios { .. }, .. }))
    }

    /// Attaches a CD/DVD drive, a raw disk image or both to the disk controller of old boards. Only
    /// a machine with a BIOS has it.
    pub fn attach_ide(&mut self, drive: Option<CdDrive>, disk: Option<&Path>) -> std::io::Result<()> {
        assert!(self.has_bios());
        let disk = disk.map(|path| self.open_hard_disk(path)).transpose()?;
        // Each has a cable of its own, as usual.
        let place = |channel: u32| format!("/pci@i0cf8/ide@1,1/drive@{channel}/disk@0");
        if disk.is_some() {
            self.boot_places.push((BootDevice::Disk, place(0)));
        }
        if drive.is_some() {
            self.boot_places.push((BootDevice::Disc, place(1)));
        }
        let controller = Ide::new([disk.map(ide::Unit::Disk), drive.map(ide::Unit::Drive)]);
        self.pci.attach_to_i440fx(I440FX_IDE, controller);
        Ok(())
    }

    /// Opens a disk for the controller that is attached next.
    fn open_hard_disk(&mut self, path: &Path) -> std::io::Result<HardDisk> {
        let queue = Arc::new(WakeQueue::default());
        let waker = Waker::new(&queue, self.pci.device_count());
        let disk = HardDisk::open(path, move || waker.wake())?;
        self.device_queues.push(queue);
        Ok(disk)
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
        let disk = disk.map(|path| self.open_hard_disk(path)).transpose()?;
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
        if self.has_bios() {
            let slot = self.pci.attach(controller, None);
            for (port, kind) in kinds.into_iter().enumerate() {
                self.boot_places.push((kind, format!("/pci@i0cf8/*@{slot:x}/drive@{port}/disk@0")));
            }
            return Ok(());
        }
        self.pci.attach_to_board(FUNCTION, controller);
        for (port, kind) in kinds.into_iter().enumerate() {
            let place = format!("/pci@i0cf8/pci8086,2922@1f,{FUNCTION}/drive@{port}/disk@0");
            self.boot_places.push((kind, place));
        }
        Ok(())
    }

    /// Gives Intel and AMD network cards that are attached from now on a driver for the firmware, which has
    /// none of its own. Each model needs another one. Without it, the firmware cannot start from
    /// the network with them.
    pub fn set_network_rom(&mut self, rom: Vec<u8>) {
        self.network_rom = Some(rom);
    }

    /// Gives the machine its number (UUID). It should stay the same, and differ from others.
    pub fn set_id(&mut self, id: [u8; 16]) {
        self.id = id;
    }

    /// Leaves a text for the system, which the firmware passes on. Linux' systemd takes settings
    /// that way.
    pub fn add_note(&mut self, text: String) {
        self.notes.push(text);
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
        let (resized, doorbell) = (waker(), waker());
        display.on_resize(Box::new(move || resized.wake()));
        if self.has_bios() {
            let display = SharedDisplay::new(display);
            let card = VirtioGpu3d::new(Box::new(display.clone()), renderer);
            let attached = self.attach_virtio_vga(card, display.clone(), waker(), Some(doorbell));
            attached.map_err(|e| (Box::new(display) as Box<dyn Display>, e))?;
        } else {
            let device = VirtioPci::new(Box::new(VirtioGpu3d::new(display, renderer)));
            self.pci.attach(device, Some(doorbell));
        }
        self.device_queues.push(queue);
        Ok(())
    }

    /// Attaches a screen (`/dev/dri/card0` in the guest).
    pub fn attach_display(&mut self, mut display: Box<dyn Display>) -> Result<()> {
        let resized = self.next_waker();
        display.on_resize(Box::new(move || resized.wake()));
        if !self.has_bios() {
            self.attach(VirtioGpu::new(display));
            return Ok(());
        }
        let queue = Arc::new(WakeQueue::default());
        let waker = Waker::new(&queue, self.pci.device_count());
        let display = SharedDisplay::new(display);
        let card = VirtioGpu::new(Box::new(display.clone()));
        self.attach_virtio_vga(card, display, waker, None)?;
        self.device_queues.push(queue);
        Ok(())
    }

    /// Attaches a Virtio graphics card that a BIOS can use too.
    fn attach_virtio_vga(
        &mut self,
        card: impl VirtioDevice + 'static,
        display: SharedDisplay,
        waker: Waker,
        doorbell: Option<Waker>,
    ) -> Result<()> {
        let virtio = VirtioPci::new_at(Box::new(card), virtio_vga::WINDOW_BAR);
        let card = VirtioVga::new(virtio, display, self.memory.mapper(), waker)?;
        self.pci.attach(card, doorbell);
        self.screen_file = VirtioVga::ROM_FILE;
        Ok(())
    }

    /// Attaches a screen with a simple graphics card, which works with systems that have no driver
    /// for the other one. The firmware chooses its size once.
    pub fn attach_basic_display(&mut self, display: Box<dyn Display>) -> Result<()> {
        let queue = Arc::new(WakeQueue::default());
        let waker = Waker::new(&queue, self.pci.device_count());
        if self.has_bios() {
            self.pci.attach(Vga::new(display, self.memory.mapper(), waker)?, None);
        } else {
            self.pci.attach(BasicDisplay::new(display, self.memory.mapper(), waker)?, None);
        }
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
        let mut card = Svga::new(display, mappers, waker, abilities, more, level)?;
        if self.has_bios() {
            card.become_old();
            self.screen_file = Svga::ROM_FILE;
        }
        self.clocks.graphics = Some(card.abilities());
        self.clocks.messages = Some(Messages::default());
        if let Err(e) = self.catch_questions() {
            eprintln!("[AetherVM] Programs of VMware's graphics driver cannot run: {e}");
        }
        self.pci.attach(card, None);
        self.device_queues.push(queue);
        Ok(())
    }

    /// Lets AetherVM's own program in a Windows machine talk with this computer.
    pub fn attach_tools(&mut self) -> Result<Tools> {
        self.catch_questions()?;
        let tools = self.clocks.tools.get_or_insert_default();
        if let Some(messages) = &self.clocks.messages {
            tools.connect_vmware(messages.clone());
        }
        Ok(tools.clone())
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
        // Old systems know only the other one, and would ask for a driver.
        if !self.has_bios() {
            self.attach(device);
        }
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
        if self.firmware.is_some() || self.usb_sound || self.needs_usb_port {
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
            let mouse = match self.usb_version() {
                UsbVersion::Usb1 => {
                    let (controller, mouse) = Uhci::new(waker, sound);
                    if self.has_bios() {
                        self.pci.attach_to_i440fx(I440FX_USB, controller);
                    } else {
                        self.pci.attach(controller, None);
                    }
                    mouse
                }
                UsbVersion::Usb3 => {
                    let port = UsbPort::new(usb_ip::SERVER, waker.clone());
                    self.usb_port = Some(port.clone());
                    let (controller, mouse) = Xhci::new(waker, sound, port);
                    self.pci.attach(controller, None);
                    mouse
                }
            };
            self.device_queues.push(queue);
            usb = Some(mouse);
        }
        let (device, mouse) = VirtioInput::mouse(self.next_waker(), usb);
        if !self.has_bios() {
            self.attach(device);
        }
        mouse
    }

    /// Lets Linux use a folder of this computer, which has the name `virtio_9p::TAG` there. What is
    /// shared can change at any time.
    pub fn attach_linux_folder(&mut self) -> Shared {
        let shared = Shared::default();
        self.attach(Virtio9p::new(shared.clone(), self.next_waker()));
        shared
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
            _ => {
                let slot = if kind == NetworkCard::Pcnet {
                    self.pci.attach(Pcnet::new(mac, cable, waker), None)
                } else {
                    let is_old = kind == NetworkCard::Intel82540;
                    let model = if is_old { Model::I82540 } else { Model::I82574 };
                    self.pci.attach(E1000e::new(model, mac, cable, waker), None)
                };
                if let Some(rom) = self.network_rom.clone() {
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

    /// Chooses the USB controller, which otherwise fits the board. It comes with the mouse, which must
    /// be attached after this.
    pub fn use_usb_version(&mut self, version: UsbVersion) {
        self.usb_version = Some(version);
    }

    fn usb_version(&self) -> UsbVersion {
        let usual = if self.has_bios() { UsbVersion::Usb1 } else { UsbVersion::Usb3 };
        self.usb_version.unwrap_or(usual)
    }

    /// Makes sure that there is a USB controller, even if nothing else needs it. The mouse must be
    /// attached after this.
    pub fn need_usb_port(&mut self) {
        self.needs_usb_port = true;
    }

    /// The port for a USB device of this computer, which Windows cannot use while the machine has
    /// it. The program usbipd-win must run and share the device. Only the controller for USB 3.0
    /// has such a port, and the mouse must be attached before.
    pub fn usb_port(&self) -> Option<UsbPort> {
        self.usb_port.clone()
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

    /// Attaches an AC'97 sound card, for which systems from Windows 2000 to XP have a driver.
    pub fn attach_ac97(&mut self) -> std::io::Result<()> {
        let queue = Arc::new(WakeQueue::default());
        let waker = Waker::new(&queue, self.pci.device_count());
        let playback = Playback::new(waker.clone());
        speaker::start(Arc::clone(&playback))?;
        self.pci.attach(Ac97::new(playback, waker), None);
        self.device_queues.push(queue);
        Ok(())
    }

    /// Attaches a Sound Blaster 16, for the oldest systems. Only a machine with a BIOS has it.
    pub fn attach_sound_blaster(&mut self) -> std::io::Result<()> {
        assert!(self.has_bios());
        let queue = Arc::new(WakeQueue::default());
        let waker = Waker::new(&queue, machine::SOUND_SOURCE);
        let playback = Playback::new(waker.clone());
        speaker::start(Arc::clone(&playback))?;
        self.old_sound = Some(Mutex::new(SoundBlaster::new(playback, waker)));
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
        let reader = if self.has_bios() { acpi::Reader::Bios } else { acpi::Reader::Uefi };
        let devices = acpi::Devices {
            sound_blaster: self.old_sound.is_some(),
            tpm: self.tpm.is_some(),
        };
        files.extend(acpi::firmware_files(&self.memory, cpu_count, reader, devices));
        if let Some(Firmware { kind: FirmwareKind::Bios { screen, .. }, .. }) = &self.firmware {
            files.push((self.screen_file, screen.clone()));
        }
        files.extend(smbios::firmware_files(&self.memory, cpu_count, self.id, &self.notes));
        FwCfg::new(cpu_count as u16, files)
    }

    /// Runs the guest until it stops, and tells why it did.
    pub fn boot(&mut self) -> Result<Exit> {
        if self.firmware.is_some() {
            self.vcpus[0].setup_reset()?;
        }
        let firmware = self.firmware.as_ref().map(|firmware| FirmwareDevices {
            flash: match &firmware.kind {
                FirmwareKind::Uefi(flash) => Some(flash),
                FirmwareKind::Bios { .. } => None,
            },
            config: Mutex::new(self.describe_to_firmware()),
            keyboard: &firmware.keyboard,
            sound: self.old_sound.as_ref(),
            tpm: self.tpm.as_ref(),
        });
        let machine = Machine::new(
            &self.memory,
            &self.pci,
            &self.clocks,
            &self.wake_queue,
            &self.device_queues,
            firmware,
            self.vcpus.len(),
            self.on_trouble.as_ref(),
            &self.pauser,
        );
        machine.run(&self.vcpus)?;
        let failure = machine.failure();
        let exit = machine.exit();
        self.failure = failure;
        Ok(exit)
    }

    /// Pauses the machine and lets it go on, from any thread.
    pub fn pauser(&self) -> Pauser {
        self.pauser.clone()
    }

    /// Calls `tell` once if the machine gets to a point where it cannot go on by itself. It keeps
    /// running.
    pub fn on_trouble(&mut self, tell: TroubleSink) {
        self.on_trouble = Some(tell);
    }

    /// What went wrong if it ended with `Exit::Failed`
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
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