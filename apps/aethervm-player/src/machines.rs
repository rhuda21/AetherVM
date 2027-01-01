//! Virtual machines for other systems than Android. Each one is a folder in `images/machines` with
//! its disk and a file with its settings.
//!
//! They run Linux, from a disc image or from their own disk; see `linux_boot`. Other systems, and
//! Linux where that does not find it, start with firmware like on a real PC.

use crate::linux_folder;
use crate::androids;
use crate::controls;
use crate::crash::{self, Guest};
use crate::disk_image;
use crate::gpu;
use crate::linux_boot::{self, Linux};
use crate::machine_screen::Screen;
use crate::manager::start_with_output;
use crate::secure_boot;
use crate::identity;
use aethervm_core::boot::load_linux_bzimage;
use aethervm_core::devices::cd_drive::CdDrive;
use aethervm_core::devices::tools::SharedFolder;
use aethervm_core::devices::virtio_9p::TAG;
use aethervm_core::{BootDevice, Exit, Link, NetworkCard, SvgaLevel, UsbId, UsbVersion, VirtualMachine};
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const MACHINES_FOLDER: &str = "machines";
pub const CONFIG_FILE: &str = "machine.txt";
/// What the machine writes to its serial port, and what AetherVM has to say about it
pub const LOG_FILE: &str = "log.txt";
/// If there is such an empty file in the folder of a machine, it gets what the graphics card does.
/// Where newer Linux systems show the shared folder
pub const LINUX_FOLDER: &str = "/mnt/shared";
/// Large pieces, no failed start without the folder, and a place in the list of file managers
const LINUX_FOLDER_OPTIONS: &str = "trans=virtio,version=9p2000.L,msize=512000,nofail,x-gvfs-show";
const GRAPHICS_FILE: &str = "graphics.rec";
/// The firmware: its program, and the settings it has in a new machine
const FIRMWARE_FOLDER: &str = "firmware";
/// Our own build, with Secure Boot and AetherVM's logo. See firmware/build.sh.
const FIRMWARE_CODE: &str = "aethervm-uefi.fd";
/// Ubuntu's build, which also does for machines without Secure Boot
const OLDER_FIRMWARE_CODE: &str = "OVMF_CODE_4M.fd";
const FIRMWARE_SETTINGS: &str = "OVMF_VARS_4M.fd";
/// The same with Microsoft's keys for Secure Boot
const FIRMWARE_KEYS: &str = "OVMF_VARS_4M.ms.fd";
/// The BIOS and its part for the graphics card, from SeaBIOS
const BIOS_CODE: &str = "bios-256k.bin";
const BIOS_SCREEN: &str = "vgabios-stdvga.bin";
const BIOS_VMWARE_SCREEN: &str = "vgabios-vmware.bin";
const BIOS_VIRTIO_SCREEN: &str = "vgabios-virtio.bin";
/// The drivers of the firmware and the BIOS for the older network cards, from iPXE
const NETWORK_ROMS: [(NetworkCard, &str); 3] = [
    (NetworkCard::Intel82574, "efi-e1000e.rom"),
    (NetworkCard::Intel82540, "efi-e1000.rom"),
    (NetworkCard::Pcnet, "efi-pcnet.rom"),
];
/// The settings of a machine's own firmware
pub const OWN_FIRMWARE_SETTINGS: &str = "firmware settings.fd";
/// Microsoft's TPM, beside the firmware. See crates/aethervm-tpm.
const TPM_LIBRARY: &str = "aethervm_tpm.dll";
/// The keys of a machine's own TPM
pub const OWN_TPM: &str = "tpm.bin";
/// Lists the discs that were used last, beside the machines.
const DISCS_FILE: &str = "discs.txt";
const MOST_DISCS: usize = 6;
const NOTHING_TO_START: &str = "This machine has neither a disk nor a disc to start from. Add one in \
                                its settings, under Storage.";
const NO_SYSTEM: &str = "There is no system on the disk yet. Choose the disc image (ISO) of a Linux, \
                         and install it from there.";
/// Makes systemd tell all programs to draw OpenGL with Vulkan, the desktop's own included. Mesa does
/// not do so by itself.
const OPENGL_OPTION: &str = "systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink";
const MB: usize = 1 << 20;
const GB: u64 = 1 << 30;

pub const MEMORY_SIZES: [u32; 7] = [512, 1024, 2048, 3072, 4096, 6144, 8192];
pub const DISK_SIZES: [u32; 7] = [5, 10, 20, 40, 60, 100, 200];
pub const SCREENS: [(u32, u32); 5] =
    [(1024, 768), (1280, 720), (1280, 800), (1600, 900), (1920, 1080)];

/// How a machine starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Start {
    /// Fast if that is possible
    Automatic,
    /// Straight into the kernel of a Linux
    Fast,
    /// Like a real PC
    Firmware,
    /// Like an older PC
    Bios,
}

/// What there is to see of a machine when it starts
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AtStart {
    Window,
    /// It runs without a window until the user wants to see it.
    Hidden,
    /// It has no monitor until the user plugs one in. Only the Virtio graphics card can tell that.
    Unplugged,
}

pub const AT_START: [(AtStart, &str); 3] = [
    (AtStart::Window, "window"),
    (AtStart::Hidden, "hidden"),
    (AtStart::Unplugged, "unplugged"),
];

impl Start {
    const NAMES: [(Self, &str); 4] = [
        (Self::Automatic, "automatic"),
        (Self::Fast, "fast"),
        (Self::Firmware, "firmware"),
        (Self::Bios, "bios"),
    ];
}

/// How a machine's disk is connected.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DiskType {
    /// The fastest, but Windows has no driver for it
    Virtio,
    /// Known to every system since Windows Vista
    Sata,
    /// Known to every system since the nineties. Only a machine with a BIOS has it.
    Ide,
}

/// The graphics card of a machine.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Graphics {
    /// Can draw on this computer's graphics card, and change its size at any time
    Virtio,
    /// Known to every system, as the firmware sets it up
    Basic,
    /// Like the one of VMware's machines
    VmWare,
}

/// The sound card of a machine.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SoundCard {
    Off,
    /// Only Linux has a driver for it
    Virtio,
    /// Known to every system since Windows XP
    Usb,
    /// An AC'97 card from Intel, known to Windows 2000 and XP
    Ac97,
    /// A Sound Blaster 16, for the oldest systems. It needs the BIOS.
    SoundBlaster,
}

const SOUND_CARDS: [(SoundCard, &str); 5] = [
    (SoundCard::Off, "off"),
    (SoundCard::Virtio, "virtio"),
    (SoundCard::Usb, "usb"),
    (SoundCard::Ac97, "ac97"),
    (SoundCard::SoundBlaster, "sb16"),
];
const USB_VERSIONS: [(Option<UsbVersion>, &str); 3] =
    [(None, "automatic"), (Some(UsbVersion::Usb1), "1.1"), (Some(UsbVersion::Usb3), "3.0")];
const GRAPHICS: [(Graphics, &str); 3] =
    [(Graphics::Virtio, "virtio"), (Graphics::Basic, "basic"), (Graphics::VmWare, "vmware")];
const DISK_TYPES: [(DiskType, &str); 3] =
    [(DiskType::Virtio, "virtio"), (DiskType::Sata, "sata"), (DiskType::Ide, "ide")];
const NETWORK_CARDS: [(NetworkCard, &str); 4] = [
    (NetworkCard::Virtio, "virtio"),
    (NetworkCard::Intel82574, "intel"),
    (NetworkCard::Intel82540, "intel-82540em"),
    (NetworkCard::Pcnet, "pcnet"),
];
const BOOT_DEVICES: [(BootDevice, &str); 3] =
    [(BootDevice::Disc, "disc"), (BootDevice::Disk, "disk"), (BootDevice::Network, "network")];

/// Finds the value with a name in the file.
fn named<T: Copy>(names: &[(T, &str)], name: &str) -> Option<T> {
    names.iter().find(|known| known.1 == name).map(|known| known.0)
}

fn name_of<T: PartialEq>(names: &[(T, &'static str)], value: T) -> &'static str {
    names.iter().find(|known| known.0 == value).map_or("", |known| known.1)
}

/// Reads an order like "disc, disk". Each device can be in it once.
fn parse_boot_order(text: &str) -> Option<Vec<BootDevice>> {
    let mut order = Vec::new();
    for name in text.split(',') {
        let device = named(&BOOT_DEVICES, name.trim())?;
        if order.contains(&device) {
            return None;
        }
        order.push(device);
    }
    Some(order)
}

/// How many network adapters a machine can have
pub const MOST_ADAPTERS: usize = 4;

/// What a machine's network adapter is connected to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Connection {
    /// The machine does not have this adapter.
    Off,
    /// It is there, but its cable is unplugged.
    Unplugged,
    /// Goes through Windows, hidden from the other devices on the network
    Shared,
    /// A device of its own on the network
    Bridged,
}

impl Connection {
    /// "on" is from before there were bridges.
    const NAMES: [(Self, &str); 4] = [
        (Self::Off, "off"),
        (Self::Unplugged, "unplugged"),
        (Self::Shared, "on"),
        (Self::Bridged, "bridged"),
    ];
}

/// A network adapter of a machine.
#[derive(Clone, Debug, PartialEq)]
pub struct Adapter {
    pub connection: Connection,
    pub card: NetworkCard,
    /// The computer's network card for the bridge, or the one with the internet connection
    pub bridge_to: Option<String>,
}

impl Adapter {
    pub const NONE: Self =
        Self { connection: Connection::Off, card: NetworkCard::Virtio, bridge_to: None };

    /// Whether the machine has it.
    pub fn is_there(&self) -> bool {
        self.connection != Connection::Off
    }

    /// Notes where the cable of a running machine leads.
    pub fn use_link(&mut self, link: Link) {
        self.connection = match link {
            Link::Unplugged => Connection::Unplugged,
            Link::Shared => Connection::Shared,
            Link::Bridged(bridge_to) => {
                self.bridge_to = bridge_to;
                Connection::Bridged
            }
        };
    }

    pub fn link(&self) -> Link {
        match self.connection {
            Connection::Off | Connection::Unplugged => Link::Unplugged,
            Connection::Shared => Link::Shared,
            Connection::Bridged => Link::Bridged(self.bridge_to.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub start: Start,
    /// Where to look for a system. What is not in it is not tried.
    pub boot_order: Vec<BootDevice>,
    pub cores: u32,
    pub memory_mb: u32,
    /// Whether its disk is connected. The file of one that was taken out is kept.
    pub has_disk: bool,
    /// How large the disk is made at the first start
    pub disk_gb: u32,
    pub disk_type: DiskType,
    pub graphics: Graphics,
    /// The size of the screen when it starts
    pub screen: (u32, u32),
    /// Whether the screen gets the size of the window when the user changes that
    pub follow_window: bool,
    /// What there is to see when it starts
    pub at_start: AtStart,
    /// Whether the user chooses the devices, whatever system they would fit.
    pub custom: bool,
    /// Whether a picture smaller than the window is enlarged to fill it
    pub stretch: bool,
    /// Whether its window takes shortcuts such as Alt+Tab from Windows
    pub grab_keys: bool,
    /// Whether AetherVM Tools may share copied text
    pub share_clipboard: bool,
    /// A folder of this computer that Windows gets as a network drive, through AetherVM Tools
    pub shared_folder: Option<PathBuf>,
    /// Whether the machine can only read what is in it
    pub shared_read_only: bool,
    /// Whether there can be virtual machines inside
    pub nested: bool,
    /// Whether it has a TPM 2.0 if it starts with firmware
    pub tpm: bool,
    /// Whether its firmware only starts systems with a signature that Microsoft's keys fit
    pub secure_boot: bool,
    /// The image of the CD or DVD in the drive
    pub disc: Option<PathBuf>,
    pub adapters: [Adapter; MOST_ADAPTERS],
    pub sound: SoundCard,
    /// The USB controller, unless the one that fits the way to start is fine
    pub usb: Option<UsbVersion>,
    /// A USB device of this computer that the machine gets
    pub usb_device: Option<UsbId>,
    /// Whether Linux may draw on this computer's graphics card
    pub gpu: bool,
    /// Whether OpenGL and the desktop use the graphics card too, not only Vulkan. It needs `gpu`,
    /// and Mesa 25.2 or newer in Linux: with an older one the desktop stays black.
    pub opengl: bool,
    /// Whether VMware's graphics card has the newer way to take commands and use memory. It is not
    /// finished, so only the file can switch it on. For DirectX 11, no guest can draw yet.
    pub newer_vmware: SvgaLevel,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            start: Start::Automatic,
            boot_order: vec![BootDevice::Disc, BootDevice::Disk],
            cores: 2,
            memory_mb: 2048,
            has_disk: true,
            disk_gb: 20,
            disk_type: DiskType::Virtio,
            graphics: Graphics::Virtio,
            screen: (1280, 800),
            follow_window: true,
            custom: false,
            stretch: true,
            grab_keys: true,
            share_clipboard: true,
            shared_folder: None,
            shared_read_only: false,
            nested: false,
            tpm: false,
            secure_boot: false,
            at_start: AtStart::Window,
            disc: None,
            adapters: [
                Adapter { connection: Connection::Shared, ..Adapter::NONE },
                Adapter::NONE,
                Adapter::NONE,
                Adapter::NONE,
            ],
            sound: SoundCard::Virtio,
            usb: None,
            usb_device: None,
            gpu: false,
            opengl: false,
            newer_vmware: SvgaLevel::default(),
        }
    }
}

impl Config {
    /// Reads the settings of a machine. Anything missing or wrong gets its usual value.
    pub fn load(folder: &Path) -> Self {
        Self::parse(&fs::read_to_string(folder.join(CONFIG_FILE)).unwrap_or_default())
    }

    pub fn save(&self, folder: &Path) -> io::Result<()> {
        fs::write(folder.join(CONFIG_FILE), self.to_text())
    }

    fn parse(text: &str) -> Self {
        fn set<T: FromStr>(target: &mut T, value: &str, is_valid: impl Fn(&T) -> bool) {
            if let Some(value) = value.parse().ok().filter(is_valid) {
                *target = value;
            }
        }
        let mut config = Self::default();
        let mut sound = None;
        let mut cards = [None; MOST_ADAPTERS];
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            let key = key.trim();
            // The settings of the first adapter have no number.
            let (adapter_key, number) = match key.rsplit_once('_') {
                Some((name, number)) => match number.parse() {
                    Ok(number @ 2..=MOST_ADAPTERS) => (name, number),
                    _ => (key, 1),
                },
                None => (key, 1),
            };
            let adapter = &mut config.adapters[number - 1];
            match adapter_key {
                "network" => {
                    adapter.connection =
                        named(&Connection::NAMES, value).unwrap_or(adapter.connection);
                }
                "network_card" => cards[number - 1] = named(&NETWORK_CARDS, value),
                "adapter" => adapter.bridge_to = (!value.is_empty()).then(|| value.into()),
                _ => {}
            }
            match key {
                // From before there was a boot order
                "start" if value == "network" => {
                    config.start = Start::Firmware;
                    config.boot_order.insert(0, BootDevice::Network);
                }
                "start" => config.start = named(&Start::NAMES, value).unwrap_or(config.start),
                "boot_order" => {
                    config.boot_order = parse_boot_order(value).unwrap_or(config.boot_order);
                }
                "cores" => {
                    set(&mut config.cores, value, |n| (1..=VirtualMachine::MAX_CPUS).contains(n));
                }
                "memory_mb" => {
                    let most = (VirtualMachine::MAX_RAM / MB) as u32;
                    set(&mut config.memory_mb, value, |n| (256..=most).contains(n));
                }
                "disk_gb" => set(&mut config.disk_gb, value, |n| (1..=2000).contains(n)),
                "disk" => config.has_disk = value != "off",
                "graphics" => config.graphics = named(&GRAPHICS, value).unwrap_or(config.graphics),
                "disk_type" => {
                    config.disk_type = named(&DISK_TYPES, value).unwrap_or(config.disk_type);
                }
                "screen" => {
                    let size = value.split_once('x');
                    let size = size.and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
                    let fits = |n: u32| (320..=4096).contains(&n);
                    if let Some((width, height)) = size.filter(|&(w, h)| fits(w) && fits(h)) {
                        config.screen = (width, height);
                    }
                }
                "follow_window" => config.follow_window = value != "off",
                "custom" => config.custom = value == "on",
                "at_start" => config.at_start = named(&AT_START, value).unwrap_or(config.at_start),
                "stretch" => config.stretch = value != "off",
                "grab_keys" => config.grab_keys = value != "off",
                "shared_folder" => config.shared_folder = (!value.is_empty()).then(|| value.into()),
                "shared_read_only" => config.shared_read_only = value == "on",
                "nested" => config.nested = value == "on",
                "tpm" => config.tpm = value == "on",
                "secure_boot" => config.secure_boot = value == "on",
                "share_clipboard" => config.share_clipboard = value != "off",
                "disc" => config.disc = (!value.is_empty()).then(|| value.into()),
                "sound" => sound = named(&SOUND_CARDS, value),
                "usb" => config.usb = named(&USB_VERSIONS, value).unwrap_or(config.usb),
                "usb_device" => config.usb_device = UsbId::parse(value),
                "gpu" => config.gpu = value == "on",
                "opengl" => config.opengl = value == "on",
                "newer_vmware" => {
                    config.newer_vmware = match value {
                        "on" => SvgaLevel::SharedMemory,
                        "directx" => SvgaLevel::DirectX11,
                        _ => SvgaLevel::DirectX9,
                    }
                }
                _ => {}
            }
        }
        // Before there was a choice, those with SATA were made for Windows.
        let usual = if config.disk_type == DiskType::Sata { SoundCard::Usb } else { config.sound };
        config.sound = sound.unwrap_or(usual);
        // What the system has a driver for in one adapter fits the others too.
        let usual = cards[0].unwrap_or(NetworkCard::Virtio);
        for (adapter, card) in config.adapters.iter_mut().zip(cards) {
            adapter.card = card.unwrap_or(usual);
        }
        config
    }

    /// Whether the machine has what only Linux has drivers for. Windows would show the card for the
    /// shared folder as an unknown device.
    pub fn may_be_linux(&self) -> bool {
        let has_virtio_disk = self.has_disk && self.disk_type == DiskType::Virtio;
        self.start != Start::Bios && (self.graphics == Graphics::Virtio || has_virtio_disk)
    }

    /// What AetherVM Tools or the card for Linux should share.
    pub fn share(&self) -> Option<SharedFolder> {
        let read_only = self.shared_read_only;
        self.shared_folder.clone().map(|folder| SharedFolder { folder, read_only })
    }

    /// Whether any adapter leads somewhere.
    fn has_network(&self) -> bool {
        self.adapters.iter().any(|adapter| adapter.link() != Link::Unplugged)
    }

    fn to_text(&self) -> String {
        let Self { cores, memory_mb, disk_gb, disc, .. } = self;
        let (width, height) = self.screen;
        let start = name_of(&Start::NAMES, self.start);
        let order: Vec<_> =
            self.boot_order.iter().map(|&device| name_of(&BOOT_DEVICES, device)).collect();
        let order = order.join(", ");
        let graphics = name_of(&GRAPHICS, self.graphics);
        let disk_type = name_of(&DISK_TYPES, self.disk_type);
        let disc = disc.as_ref().map(|disc| disc.display().to_string()).unwrap_or_default();
        let mut adapters = String::new();
        for (i, adapter) in self.adapters.iter().enumerate() {
            let number = if i == 0 { String::new() } else { format!("_{}", i + 1) };
            let network = name_of(&Connection::NAMES, adapter.connection);
            let card = name_of(&NETWORK_CARDS, adapter.card);
            let bridge_to = adapter.bridge_to.as_deref().unwrap_or_default();
            adapters += &format!(
                "network{number} = {network}\nnetwork_card{number} = {card}\n\
                 adapter{number} = {bridge_to}\n"
            );
        }
        let sound = name_of(&SOUND_CARDS, self.sound);
        let usb = name_of(&USB_VERSIONS, self.usb);
        let at_start = name_of(&AT_START, self.at_start);
        let switches = [
            self.has_disk,
            self.follow_window,
            self.stretch,
            self.grab_keys,
            self.share_clipboard,
            self.nested,
            self.tpm,
            self.secure_boot,
            self.gpu,
            self.opengl,
            self.custom,
        ];
        let [has_disk, follow, stretch, grab_keys, share_clipboard, nested, tpm, secure_boot, gpu, opengl, custom] =
            switches.map(|on| if on { "on" } else { "off" });
        let newer = match self.newer_vmware {
            SvgaLevel::DirectX9 => "",
            SvgaLevel::SharedMemory => "newer_vmware = on\n",
            SvgaLevel::DirectX11 => "newer_vmware = directx\n",
        };
        let shared = self.shared_folder.as_ref().map(|it| it.display().to_string()).unwrap_or_default();
        let read_only = if self.shared_read_only { "on" } else { "off" };
        let usb_device = self.usb_device.map(|id| format!("usb_device = {id}\n")).unwrap_or_default();
        format!(
            "start = {start}\nboot_order = {order}\ncores = {cores}\nmemory_mb = {memory_mb}\n\
             disk = {has_disk}\ndisk_gb = {disk_gb}\ndisk_type = {disk_type}\ngraphics = {graphics}\n\
             screen = {width}x{height}\nfollow_window = {follow}\ncustom = {custom}\nstretch = {stretch}\ngrab_keys = {grab_keys}\nshare_clipboard = {share_clipboard}\nnested = {nested}\ntpm = {tpm}\nsecure_boot = {secure_boot}\nat_start = {at_start}\ndisc = {disc}\n\
             {adapters}sound = {sound}\nusb = {usb}\ngpu = {gpu}\nopengl = {opengl}\n\
             shared_folder = {shared}\nshared_read_only = {read_only}\n{usb_device}{newer}"
        )
    }
}

/// The folder with everything that is not part of the programs.
pub fn images() -> PathBuf {
    let places: Vec<_> = [env::current_exe(), env::current_dir()].into_iter().flatten().collect();
    let images = places
        .iter()
        .flat_map(|place| place.ancestors())
        .map(|dir| dir.join("images"))
        .find(|dir| dir.is_dir());
    let beside_program = || places[0].with_file_name("images");
    images.unwrap_or_else(beside_program)
}

/// A name that no machine has yet: the wish itself, or with a number.
pub fn free_name(home: &Path, wish: &str) -> String {
    let taken = androids::list_folders(home);
    let is_free = |name: &String| taken.iter().all(|machine| machine.1 != *name);
    let numbered = (2..).map(|number| format!("{wish} {number}"));
    [wish.to_string()].into_iter().chain(numbered).find(is_free).unwrap()
}

/// How large a machine's disk is and what its file takes, in bytes, once there is one.
pub fn disk_usage(folder: &Path) -> Option<(u64, u64)> {
    let size = aethervm_core::disk::size(&folder.join(androids::DISK)).ok()?;
    Some((size, androids::size(folder)))
}

/// The disc images that were used last in any machine, the newest first. Those that are gone are
/// left out.
pub fn recent_discs(home: &Path) -> Vec<PathBuf> {
    let text = fs::read_to_string(home.join(DISCS_FILE)).unwrap_or_default();
    text.lines().map(PathBuf::from).filter(|disc| disc.is_file()).take(MOST_DISCS).collect()
}

/// Puts a disc image of the machine in this folder at the top of the recent ones.
pub fn remember_disc(folder: &Path, disc: &Path) {
    let Some(home) = folder.parent() else { return };
    let mut discs = recent_discs(home);
    discs.retain(|known| known != disc);
    discs.insert(0, disc.into());
    discs.truncate(MOST_DISCS);
    let lines: String = discs.iter().map(|disc| format!("{}\n", disc.display())).collect();
    // Only a convenience, so it may fail.
    let _ = fs::write(home.join(DISCS_FILE), lines);
}

/// Adds a machine that nobody has started yet.
pub fn create(home: &Path, name: &str, config: &Config) -> io::Result<PathBuf> {
    let folder = androids::create_folder(home)?;
    config.save(&folder)?;
    identity::create(&folder)?;
    androids::rename(&folder, name)?;
    Ok(folder)
}

/// Deletes a machine that does not run, with its disk. A disc image in its drive stays.
pub fn delete(home: &Path, folder: &Path) -> io::Result<()> {
    if !androids::list_folders(home).iter().any(|known| known.0 == folder) {
        return Err(io::Error::other("this machine is not in the list"));
    }
    androids::erase(folder)
}

/// Starts a program that runs a machine. It writes a new log.
pub fn start(folder: &Path) -> io::Result<()> {
    let log = File::create(folder.join(LOG_FILE))?;
    let errors = log.try_clone()?;
    start_with_output(&["--machine".as_ref(), folder.as_os_str()], log.into(), errors.into())
}

/// Runs a machine until it is switched off.
pub fn run(folder: &Path) -> Result<(), Box<dyn Error>> {
    // Windows' file dialog changes the current folder while it is open.
    let folder = &std::path::absolute(folder)?;
    let _lock = androids::lock_soon(folder).map_err(|_| "It is already running.")?;
    crash::start_helper(Guest::Machine, folder);
    let mut config = Config::load(folder);
    let disk = folder.join(androids::DISK);
    let was_installed = config.has_disk && linux_boot::has_system(&disk);
    let linux = match config.start {
        Start::Firmware | Start::Bios => None,
        _ => match fast_source(&config, &disk, was_installed) {
            Some(image) => linux_boot::find(image)
                .map_err(|e| format!("{} cannot be read: {e}", image.display()))?,
            None => None,
        },
    };
    let can_use_network = config.start == Start::Automatic
        && config.has_network()
        && config.boot_order.contains(&BootDevice::Network);
    let is_empty = config.disc.is_none() && !(config.has_disk && disk.exists());
    if !matches!(config.start, Start::Firmware | Start::Bios) && is_empty && !can_use_network {
        return Err(if config.has_disk { NO_SYSTEM } else { NOTHING_TO_START }.into());
    }
    if linux.is_none() && config.start == Start::Fast {
        let missing = "There is no Linux that AetherVM can start by itself. In the settings, under \
                       System, let the machine start with firmware.";
        return Err(missing.into());
    }
    // Only now, as its size is final.
    if config.has_disk && !disk.exists() {
        disk_image::create_blank(&disk, config.disk_gb as u64 * GB)?;
    }

    let memory = config.memory_mb as usize * MB;
    let mut vm = if config.nested {
        VirtualMachine::with_nesting(memory, config.cores).map_err(|e| {
            format!(
                "The virtual machine cannot have others inside. Your processor or your Windows may \
                 not allow it. Turn off nested virtualisation in the settings, under System. ({e})"
            )
        })?
    } else {
        VirtualMachine::new(memory, config.cores)?
    };
    let has_firmware = linux.is_none();
    let has_bios = config.start == Start::Bios;
    if has_bios {
        install_bios(&mut vm, config.graphics)?;
    } else if has_firmware {
        install_firmware(&mut vm, folder, config.secure_boot)?;
        if config.tpm {
            attach_tpm(&mut vm, folder)?;
        }
        if config.disk_type == DiskType::Ide {
            config.disk_type = DiskType::Sata; // The closest that newer boards have
        }
    }
    let is_virtio = config.disk_type == DiskType::Virtio;
    let own_disk = (config.has_disk && !is_virtio).then_some(disk.as_path());
    if config.has_disk && is_virtio {
        crate::attach_disk(&mut vm, &disk, false)?;
    }
    let mut drive = None;
    if has_firmware {
        let name = || config.disc.clone().unwrap_or_default();
        let new = CdDrive::new(config.disc.as_deref());
        drive = Some(new.map_err(|e| format!("{} cannot be read: {e}", name().display()))?);
    }
    if let Some(disc) = &config.disc {
        remember_disc(folder, disc);
    }
    let tray = drive.as_ref().map(CdDrive::tray);
    let attached = if has_bios && config.disk_type != DiskType::Sata {
        vm.attach_ide(drive, own_disk)
    } else {
        vm.attach_sata(drive, own_disk)
    };
    attached
        .map_err(|e| format!("cannot open disk {}: {e}", disk.display()))?;
    vm.set_boot_order(&config.boot_order);
    let identity = identity::of(folder);
    vm.set_id(identity.id);
    if let Some(disc) = config.disc.as_ref().filter(|_| !has_firmware) {
        crate::attach_disk(&mut vm, disc, true)?;
    }
    let at_start = match config.at_start {
        AtStart::Unplugged if config.graphics != Graphics::Virtio => AtStart::Window,
        at_start => at_start,
    };
    let screen = Screen::open(config.screen, config.follow_window, at_start, folder.into(), tray)?;
    let input = screen.input();
    let window = screen.handle();
    vm.on_trouble(crash::teller(Guest::Machine, folder, window));
    let has_gpu = match config.graphics {
        Graphics::Virtio => attach_screen(&mut vm, screen, config.gpu, folder)?,
        Graphics::VmWare => {
            let file = folder.join(GRAPHICS_FILE);
            if std::fs::metadata(&file).is_ok_and(|file| file.len() == 0) {
                aethervm_core::record_graphics_to(&file);
            }
            vm.attach_svga_display(Box::new(screen), config.gpu, config.newer_vmware)?;
            false
        }
        Graphics::Basic => {
            vm.attach_basic_display(Box::new(screen))?;
            false
        }
    };
    if config.sound == SoundCard::Usb {
        vm.use_usb_sound_card();
    }
    if let Some(version) = config.usb {
        vm.use_usb_version(version);
    }
    if config.usb_device.is_some() {
        vm.need_usb_port();
    }
    input.connect(vm.attach_keyboard(), vm.attach_mouse());
    input.connect_pauser(vm.pauser());
    if has_firmware {
        // Only Windows has a program for it, which never starts without firmware.
        match vm.attach_tools() {
            Ok(tools) => {
                tools.share_folder(config.share());
                input.connect_tools(window, tools);
            }
            Err(e) => eprintln!("[AetherVM] AetherVM Tools cannot work: {e}"),
        }
    }
    match vm.usb_port() {
        Some(port) => input.connect_usb(window, port, config.usb_device),
        None if config.usb_device.is_some() => {
            eprintln!("[AetherVM] No USB device: that needs the USB version 3.0")
        }
        None => {}
    }
    if config.start != Start::Bios {
        vm.attach_rng(); // Old systems have no driver for it.
    }
    let starts_from_network = has_firmware && config.boot_order.contains(&BootDevice::Network);
    let mut plugs = Vec::new();
    for (i, adapter) in config.adapters.iter().enumerate().filter(|(_, it)| it.is_there()) {
        let rom = NETWORK_ROMS.iter().find(|known| known.0 == adapter.card);
        if let Some((_, rom)) = rom.filter(|_| starts_from_network) {
            let file = images().join(FIRMWARE_FOLDER).join(rom);
            match fs::read(&file) {
                Ok(rom) => vm.set_network_rom(rom),
                Err(e) => eprintln!(
                    "[AetherVM] The Intel card cannot start from the network: {}: {e}",
                    file.display()
                ),
            }
        }
        let plug = vm.attach_movable_card(adapter.card, identity.addresses[i], adapter.link());
        let plug = plug.map_err(|e| format!("Network adapter {} does not work: {e}.", i + 1))?;
        plugs.push((i, plug));
    }
    input.connect_network(plugs);
    let for_linux = config.may_be_linux();
    if for_linux {
        let shared = vm.attach_linux_folder();
        shared.share(config.share());
        input.connect_linux_folder(shared);
    }
    // Only newer versions of systemd look at this and at the option below.
    let connects_folder = for_linux && config.shared_folder.is_some();
    let folder_options = format!("{LINUX_FOLDER_OPTIONS},x-systemd.requires={}", linux_folder::DRIVER);
    if connects_folder {
        let line = format!("{TAG} {LINUX_FOLDER} 9p {folder_options} 0 0");
        vm.add_note(format!("io.systemd.credential:fstab.extra={line}"));
    }
    let sound = match config.sound {
        SoundCard::Off | SoundCard::Usb => Ok(()), // The USB one is there already.
        SoundCard::Virtio => vm.attach_sound_card(),
        SoundCard::Ac97 => vm.attach_ac97(),
        SoundCard::SoundBlaster if has_bios => vm.attach_sound_blaster(),
        SoundCard::SoundBlaster => Err(io::Error::other("the Sound Blaster 16 needs the BIOS")),
    };
    if let Err(e) = sound {
        eprintln!("[AetherVM] No sound: {e}");
    }
    if let Some(mut linux) = linux {
        if connects_folder {
            let option = format!("systemd.mount-extra={TAG}:{LINUX_FOLDER}:9p:{folder_options}");
            linux.options = format!("{} {option}", linux.options);
            if let Some(initrd) = &mut linux.initrd {
                linux_folder::add_to_start(initrd, TAG, LINUX_FOLDER, LINUX_FOLDER_OPTIONS);
            }
        }
        load_linux(&vm, linux, config.opengl, has_gpu)?;
    }
    let exit = vm.boot()?;
    crash::wait_for_answer();
    match exit {
        Exit::PowerOff => {}
        Exit::Reboot => {
            // The user may have changed it meanwhile.
            config = Config::load(folder);
            // The disc has installed a system, so its work is done.
            let is_new = config.has_disk && !was_installed;
            if config.disc.is_some() && is_new && linux_boot::has_system(&disk) {
                config.disc = None;
                config.save(folder)?;
            }
            controls::start_again();
        }
        Exit::Failed => {
            crash::end(Guest::Machine, folder, window, vm.failure().map(String::from));
        }
    }
    // The window's thread would keep the program running.
    crash::leave()
}

/// The image that comes first in the boot order, for the start without firmware. The disk only
/// counts if there is a system on it. There is none if the network comes earlier, which needs the
/// firmware.
fn fast_source<'a>(config: &'a Config, disk: &'a Path, has_system: bool) -> Option<&'a Path> {
    for device in &config.boot_order {
        match device {
            BootDevice::Disc if config.disc.is_some() => return config.disc.as_deref(),
            BootDevice::Disk if has_system => return Some(disk),
            BootDevice::Network
                if config.start == Start::Automatic && config.has_network() =>
            {
                return None;
            }
            _ => {}
        }
    }
    None
}

/// Puts Linux in the machine's memory, so that it starts right there.
fn load_linux(
    vm: &VirtualMachine,
    linux: Linux,
    opengl: bool,
    has_gpu: bool,
) -> Result<(), Box<dyn Error>> {
    let Linux { kernel, initrd, mut options } = linux;
    if opengl && has_gpu {
        options = format!("{OPENGL_OPTION} {options}");
    } else if opengl {
        println!("[AetherVM] OpenGL stays on the CPU, as the machine does not use the GPU.");
    }
    println!("[AetherVM] Linux options: {options}");
    let start = load_linux_bzimage(&vm.memory, &kernel, initrd.as_deref(), &options)?;
    vm.init_long_mode(start.entry_rip, 0x80000, start.boot_params_rsi)?;
    Ok(())
}

/// An address for one of a machine's network adapters. It stays the same, so that a router can
/// always give the machine the same IP address, and differs from all others.
pub fn own_mac(folder: &Path, adapter: usize) -> [u8; 6] {
    let purpose = if adapter == 0 { String::new() } else { format!("adapter {}", adapter + 1) };
    let [a, b, c, d, e, ..] = own_hash(folder, &purpose);
    [0x02, a, b, c, d, e] // Locally administered
}

/// A machine's number (UUID), which stays the same like its address.
pub fn own_id(folder: &Path) -> [u8; 16] {
    let halves = ["first half", "second half"].map(|half| own_hash(folder, half));
    let mut id: [u8; 16] = halves.concat().try_into().unwrap();
    id[6] = id[6] & 0x0F | 0x40; // Looks like a random one
    id[8] = id[8] & 0x3F | 0x80;
    id
}

/// Eight bytes that depend on the machine's place, and on what they are for.
fn own_hash(folder: &Path, purpose: &str) -> [u8; 8] {
    let computer = env::var("COMPUTERNAME").unwrap_or_default();
    let identity = format!("{purpose}{computer} {}", folder.display()).to_lowercase();
    // FNV-1a, as the standard library's hashes may change with its version
    let hash = identity.bytes().fold(0xCBF2_9CE4_8422_2325u64, |hash, byte| {
        (hash ^ byte as u64).wrapping_mul(0x100_0000_01B3)
    });
    hash.to_be_bytes()
}

/// Lets the machine start with firmware, which finds the system by itself.
fn install_firmware(vm: &mut VirtualMachine, folder: &Path, secure_boot: bool) -> Result<(), String> {
    let source = images().join(FIRMWARE_FOLDER);
    let fail = |e| format!("The firmware in {} cannot be used: {e}", source.display());
    let own = source.join(FIRMWARE_CODE);
    let missing = [FIRMWARE_CODE, FIRMWARE_KEYS].map(|name| source.join(name)).into_iter().find(|it| !it.exists());
    if let (true, Some(missing)) = (secure_boot, missing) {
        return Err(format!(
            "Secure Boot needs a file that is missing: {}. Turn it off in the settings, under System, or \
             add the file as the README says.",
            missing.display()
        ));
    }
    let code = if own.exists() { own } else { source.join(OLDER_FIRMWARE_CODE) };
    let code = fs::read(code).map_err(fail)?;
    let settings = folder.join(OWN_FIRMWARE_SETTINGS);
    if !settings.exists() {
        fs::copy(source.join(FIRMWARE_SETTINGS), &settings).map_err(fail)?;
    }
    set_secure_boot(&settings, &source.join(FIRMWARE_KEYS), secure_boot).map_err(|e| {
        format!("Secure Boot cannot be set in the firmware's settings, {}: {e}", settings.display())
    })?;
    println!("[AetherVM] Starting with firmware{}", if secure_boot { " and Secure Boot" } else { "" });
    vm.install_firmware(&code, &settings).map_err(fail)
}

/// Makes the firmware's own setting fit the one in AetherVM, which counts.
fn set_secure_boot(settings: &Path, keys: &Path, on: bool) -> Result<(), String> {
    let mut flash = fs::read(settings).map_err(|e| e.to_string())?;
    let keys = if on { fs::read(keys).map_err(|e| e.to_string())? } else { Vec::new() };
    match secure_boot::switch(&mut flash, &keys, on) {
        Ok(false) => Ok(()),
        Ok(true) => {
            let new = settings.with_extension("new");
            fs::write(&new, flash).and_then(|()| fs::rename(&new, settings)).map_err(|e| e.to_string())
        }
        // Without Secure Boot, such settings worked before and still do.
        Err(_) if !on => Ok(()),
        Err(problem) => Err(problem.into()),
    }
}

/// Gives the machine its own TPM, which it keeps for as long as its folder exists.
fn attach_tpm(vm: &mut VirtualMachine, folder: &Path) -> Result<(), String> {
    let library = images().join(FIRMWARE_FOLDER).join(TPM_LIBRARY);
    if !library.exists() {
        return Err(format!(
            "The TPM is missing: {}. Turn it off in the settings, under System, or build it as the \
             README says.",
            library.display()
        ));
    }
    println!("[AetherVM] The machine has a TPM 2.0");
    vm.attach_tpm(&library, &folder.join(OWN_TPM)).map_err(|e| format!("The TPM cannot be used: {e}"))
}

/// Lets the machine start with a BIOS, like older PCs.
fn install_bios(vm: &mut VirtualMachine, graphics: Graphics) -> Result<(), String> {
    let source = images().join(FIRMWARE_FOLDER);
    let read = |name| {
        fs::read(source.join(name))
            .map_err(|e| format!("The BIOS in {} cannot be used: {e}", source.join(name).display()))
    };
    let screen = match graphics {
        Graphics::Virtio => BIOS_VIRTIO_SCREEN,
        Graphics::VmWare => BIOS_VMWARE_SCREEN,
        Graphics::Basic => BIOS_SCREEN,
    };
    let (code, screen) = (read(BIOS_CODE)?, read(screen)?);
    println!("[AetherVM] Starting with a BIOS");
    vm.install_bios(&code, screen).map_err(|e| format!("The BIOS cannot be used: {e}"))
}

/// Returns whether Linux can draw on the graphics card.
fn attach_screen(
    vm: &mut VirtualMachine,
    screen: Screen,
    gpu: bool,
    folder: &Path,
) -> windows::core::Result<bool> {
    let renderer = if gpu { gpu::find_renderer() } else { None };
    let Some(renderer) = renderer else {
        if gpu {
            println!("[AetherVM] Drawing on the CPU: no Android SDK with the emulator was found.");
        }
        vm.attach_display(Box::new(screen))?;
        return Ok(false);
    };
    if let Err(e) = gpu::add_linux_layer(folder) {
        println!("[AetherVM] Linux programs may not reach the GPU: {e}");
    }
    match vm.attach_accelerated_display(Box::new(screen), &renderer) {
        Ok(()) => {
            println!("[AetherVM] Drawing on the GPU with {}", renderer.display());
            Ok(true)
        }
        Err((screen, e)) => {
            println!("[AetherVM] Drawing on the CPU: cannot use {}: {e}", renderer.display());
            vm.attach_display(screen)?;
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_the_last_discs() {
        let home = env::temp_dir().join(format!("aethervm discs {}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let machine = home.join("1");
        let discs: Vec<_> = (0..9).map(|i| home.join(format!("{i}.iso"))).collect();
        for disc in &discs {
            fs::write(disc, "x").unwrap();
            remember_disc(&machine, disc);
        }
        remember_disc(&machine, &discs[5]);
        let expected = [5, 8, 7, 6, 4, 3].map(|i: usize| discs[i].clone());
        assert_eq!(recent_discs(&home), expected);
        fs::remove_file(&discs[8]).unwrap();
        assert!(!recent_discs(&home).contains(&discs[8]));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn settings_survive_saving() {
        let config = Config {
            start: Start::Firmware,
            boot_order: vec![BootDevice::Network, BootDevice::Disk],
            cores: 3,
            memory_mb: 4096,
            has_disk: false,
            disk_gb: 40,
            disk_type: DiskType::Sata,
            graphics: Graphics::Basic,
            screen: (1920, 1080),
            follow_window: false,
            custom: true,
            stretch: false,
            grab_keys: false,
            share_clipboard: false,
            shared_folder: Some("D:\\Shared = files".into()),
            shared_read_only: true,
            nested: true,
            tpm: true,
            secure_boot: true,
            at_start: AtStart::Hidden,
            disc: Some("C:\\My discs\\a=b.iso".into()),
            adapters: [
                Adapter {
                    connection: Connection::Bridged,
                    card: NetworkCard::Intel82540,
                    bridge_to: Some("Ethernet 2".into()),
                },
                Adapter { connection: Connection::Shared, card: NetworkCard::Pcnet, bridge_to: None },
                Adapter { connection: Connection::Unplugged, ..Adapter::NONE },
                Adapter { card: NetworkCard::Intel82574, ..Adapter::NONE },
            ],
            sound: SoundCard::Off,
            usb: Some(UsbVersion::Usb1),
            usb_device: UsbId::parse("0951:1666"),
            gpu: true,
            opengl: true,
            newer_vmware: SvgaLevel::DirectX11,
        };
        assert_eq!(Config::parse(&config.to_text()), config);
        let old = Config { start: Start::Bios, disk_type: DiskType::Ide, ..config };
        assert_eq!(Config::parse(&old.to_text()), old);
        assert_eq!(Config::parse(&Config::default().to_text()), Config::default());
        let wrong = "cores = 0\nmemory_mb = 999999\nscreen = 5x5\ndisk_gb = x\nnonsense\n\
                     boot_order = disk, disk\ndisk_type = scsi";
        assert_eq!(Config::parse(wrong), Config::default());
        let connection = |text| Config::parse(text).adapters[0].connection;
        assert_eq!(connection("network = on"), Connection::Shared);
        assert_eq!(connection("network = off"), Connection::Off);
        // From before there were several
        let old = Config::parse("network = bridged\nnetwork_card = intel\nadapter = Ethernet_2");
        assert_eq!(old.adapters[0].link(), Link::Bridged(Some("Ethernet_2".into())));
        assert!(old.adapters.iter().all(|adapter| adapter.card == NetworkCard::Intel82574));
        assert!(!old.adapters[1..].iter().any(Adapter::is_there));
        assert_eq!(Config::parse("disk_type = sata").sound, SoundCard::Usb);
        let old = Config::parse("start = network");
        let order = vec![BootDevice::Network, BootDevice::Disc, BootDevice::Disk];
        assert_eq!((old.start, old.boot_order), (Start::Firmware, order));
    }

    #[test]
    fn the_fast_start_follows_the_boot_order() {
        let (disc, disk) = (Path::new("a.iso"), Path::new("disk"));
        let mut config = Config { disc: Some(disc.into()), ..Config::default() };
        assert_eq!(fast_source(&config, disk, true), Some(disc));
        config.boot_order = vec![BootDevice::Disk, BootDevice::Disc];
        assert_eq!(fast_source(&config, disk, true), Some(disk));
        assert_eq!(fast_source(&config, disk, false), Some(disc));
        config.boot_order.insert(0, BootDevice::Network);
        assert_eq!(fast_source(&config, disk, true), None);
        config.start = Start::Fast;
        assert_eq!(fast_source(&config, disk, true), Some(disk));
    }

    #[test]
    fn every_machine_has_its_own_address() {
        let [one, two] = ["C:\\m\\1", "C:\\m\\2"].map(|folder| own_mac(folder.as_ref(), 0));
        assert_ne!(one, two);
        assert_ne!(one, own_mac("C:\\m\\1".as_ref(), 1));
        assert_eq!(one, own_mac("c:\\M\\1".as_ref(), 0));
        assert_eq!(one[0], 2);
        let [one, two] = ["C:\\m\\1", "C:\\m\\2"].map(|folder| own_id(folder.as_ref()));
        assert!(one[..8] != two[..8] && one[8..] != two[8..] && one[..8] != one[8..]);
        assert_eq!(one, own_id("c:\\M\\1".as_ref()));
    }

    #[test]
    fn machines_come_and_go() {
        let home = env::temp_dir().join(format!("aethervm machines {}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let first = create(&home, "Alpine", &Config::default()).unwrap();
        create(&home, "Debian", &Config::default()).unwrap();
        assert_eq!(free_name(&home, "Linux"), "Linux");
        assert_eq!(free_name(&home, "Debian"), "Debian 2");
        assert_eq!(Config::load(&first), Config::default());
        assert!(delete(&home, &home).is_err());
        let running = androids::lock(&first).unwrap();
        assert!(delete(&home, &first).is_err());
        drop(running);
        let config = Config { cores: 1, ..Config::default() };
        config.save(&first).unwrap();
        androids::copy_into(&home, &first, "Twin", |_| true).unwrap();
        assert_eq!(Config::load(&androids::list_folders(&home)[2].0), config);
        delete(&home, &first).unwrap();
        let names: Vec<_> = androids::list_folders(&home).into_iter().map(|m| m.1).collect();
        assert_eq!(names, ["Debian", "Twin"]);
        fs::remove_dir_all(home).unwrap();
    }
}
