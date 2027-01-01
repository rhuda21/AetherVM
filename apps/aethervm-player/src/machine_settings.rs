//! The window with a virtual machine's settings, in sections. It also makes new machines. Nothing
//! is changed before the user confirms.

use crate::dialog;
use crate::androids;
use crate::file_dialog;
use crate::fluent::{self, Align, Canvas, Font, Look, RADIUS, Rect, Theme};
use crate::gpu;
use crate::machine_screen::{WM_NEW_DISC, WM_NEW_NETWORK, WM_NEW_SHARE};
use crate::machines::{
    self, AT_START, Adapter, AtStart, Config, Connection, DISK_SIZES, DiskType, Graphics, MEMORY_SIZES, MOST_ADAPTERS,
    SCREENS, SoundCard, Start,
};
use crate::manager::{to_pixels, window_of};
use crate::name_box;
use crate::settings;
use crate::settings_window;
use aethervm_core::devices::tools::SharedFolder;
use aethervm_core::{BootDevice, NetworkCard, UsbVersion, VirtualMachine};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

const CLASS: PCWSTR = w!("AetherVM machine settings");

// In units of 1/96 inch
const WIDTH: f32 = 740.0;
const HEIGHT: f32 = 672.0;
const SECTIONS_WIDTH: f32 = 188.0;
const LEFT: f32 = SECTIONS_WIDTH + 24.0;
const RIGHT: f32 = WIDTH - 24.0;
const CARDS_TOP: f32 = 64.0;
const CARD_HEIGHT: f32 = 64.0;
const CARD_DISTANCE: f32 = 68.0;
const BOX: (f32, f32) = (200.0, 32.0);
const SWITCH: (f32, f32) = (40.0, 20.0);
const LINE_HEIGHT: f32 = 34.0;
const FOOTER: f32 = HEIGHT - 48.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Section {
    General,
    System,
    Display,
    Storage,
    Network,
    Sound,
    Sharing,
}

/// The sections with their icon and title, in the order of `Section`.
pub const SECTIONS: [(Section, char, &str); 7] = [
    (Section::General, '\u{E977}', "General"),
    (Section::System, '\u{E950}', "System"),
    (Section::Display, '\u{E7F4}', "Display"),
    (Section::Storage, '\u{EDA2}', "Storage"),
    (Section::Network, '\u{E774}', "Network"),
    (Section::Sound, '\u{E767}', "Sound"),
    (Section::Sharing, '\u{E8B7}', "Sharing"),
];

/// Something the user can operate.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Control {
    Section(Section),
    /// A box of Windows, unlike the others
    Name,
    Guest,
    Memory,
    Cores,
    Nested,
    Tpm,
    SecureBoot,
    Start,
    BootOrder,
    Usb,
    Screen,
    Graphics,
    Follow,
    AtStart,
    Gpu,
    OpenGl,
    Disc,
    /// The button beside the disc that takes it out
    Eject,
    Disk,
    DiskType,
    /// Which network adapter the next ones are about
    Adapter,
    Network,
    NetworkCard,
    BridgeTo,
    Sound,
    SharedFolder,
    ReadOnly,
    Ok,
    Cancel,
    /// A line of the open list
    Line(usize),
}

/// The cards with their section, icon, title and explanation.
const CARDS: [(Section, Control, char, &str, &str); 26] = [
    (Section::General, Control::Name, '\u{E8AC}', "Name", "Shown in the list and on its window"),
    (
        Section::General,
        Control::Guest,
        '\u{E770}',
        "Made for",
        "Sets devices, unless it is Custom",
    ),
    (
        Section::General,
        Control::AtStart,
        '\u{E7B3}',
        "When it starts",
        "It can run without a window or a screen",
    ),
    (Section::System, Control::Memory, '\u{E964}', "Memory", "Taken from Windows while it runs"),
    (Section::System, Control::Cores, '\u{E950}', "Processor cores", "Shared with Windows"),
    (
        Section::System,
        Control::Nested,
        '\u{E81E}',
        "Nested virtualisation",
        "For virtual machines inside this one. It may get slower",
    ),
    (Section::System, Control::Tpm, '\u{E8D7}', "TPM 2.0", "Windows 11 asks for one. Needs the firmware"),
    (
        Section::System,
        Control::SecureBoot,
        '\u{E72E}',
        "Secure Boot",
        "Starts only signed systems. Needs the firmware",
    ),
    (
        Section::System,
        Control::Start,
        '\u{E7E8}',
        "Start with",
        "Fast start skips the firmware",
    ),
    (
        Section::System,
        Control::BootOrder,
        '\u{E8CB}',
        "Boot order",
        "Where it looks for a system",
    ),
    (
        Section::System,
        Control::Usb,
        '\u{E88E}',
        "USB version",
        "Windows 7 and older need USB 1.1",
    ),
    (Section::Display, Control::Screen, '\u{E7F4}', "Screen", "Its size when it starts"),
    (
        Section::Display,
        Control::Graphics,
        '\u{E7F8}',
        "Graphics card",
        "Windows needs the basic one",
    ),
    (
        Section::Display,
        Control::Follow,
        '\u{E740}',
        "Resize with the window",
        "Linux changes its screen when you change the window",
    ),
    (Section::Display, Control::Gpu, '\u{F211}', "3D acceleration", "Linux may use your graphics card"),
    (
        Section::Display,
        Control::OpenGl,
        '\u{E8A9}',
        "Accelerate OpenGL and the desktop",
        "Needs Mesa 25.2 or newer in Linux, or the screen stays black",
    ),
    (Section::Storage, Control::Disc, '\u{E958}', "Disc", "An ISO file, like a CD or DVD"),
    (Section::Storage, Control::Disk, '\u{EDA2}', "Disk", "Its file grows as it fills up"),
    (Section::Storage, Control::DiskType, '\u{E950}', "Disk type", "Windows needs SATA"),
    (
        Section::Network,
        Control::Adapter,
        '\u{EDA3}',
        "Adapter",
        "A machine can have up to four",
    ),
    (Section::Network, Control::Network, '\u{E774}', "Connection", ""), // See `about_network`
    (
        Section::Network,
        Control::NetworkCard,
        '\u{E950}',
        "Network card",
        "Windows needs an Intel one",
    ),
    (Section::Network, Control::BridgeTo, '\u{E839}', "Bridge to", "The network card of this PC"),
    (Section::Sound, Control::Sound, '\u{E767}', "Sound card", "USB works with Windows from XP on"),
    (
        Section::Sharing,
        Control::SharedFolder,
        '\u{E8B7}',
        "Shared folder",
        "Used by both this PC and the machine",
    ),
    (
        Section::Sharing,
        Control::ReadOnly,
        '\u{E72E}',
        "Read only",
        "The machine cannot change or delete anything in the folder",
    ),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Nothing,
    PickDisc,
    PickFolder,
    TypeName,
    Save,
    Close,
}

/// What the window shows, and how it reacts.
struct Page {
    section: Section,
    config: Config,
    /// The network adapter that is shown, from 0
    adapter: usize,
    /// How large the disk's file is and what it takes, in bytes, once there is one
    disk: Option<(u64, u64)>,
    is_new: bool,
    /// While a machine runs, only its name, its disc, its shared folder and what its network adapters
    /// are connected to can change.
    running: bool,
    /// Disc images that were used last
    recent_discs: Vec<PathBuf>,
    /// Whether the driver for bridged networks is there
    can_bridge: bool,
    /// The network cards of the computer
    adapters: Vec<String>,
    /// Whether the program that draws on the graphics card is there
    has_renderer: bool,
    most_cores: u32,
    host_memory_gb: u32,
    /// The control whose list is open, and the line the keyboard is at
    open: Option<(Control, usize)>,
    hovered: Option<Control>,
    pressed: Option<Control>,
    focus: Control,
    show_focus: bool,
}

pub fn memory_text(mb: u32) -> String {
    if mb % 1024 == 0 { format!("{} GB", mb / 1024) } else { format!("{mb} MB") }
}

pub fn cores_text(count: u32) -> String {
    if count == 1 { "1 core".into() } else { format!("{count} cores") }
}

/// The ways to start, as the user reads them
const STARTS: [(Start, &str); 4] = [
    (Start::Automatic, "Automatic"),
    (Start::Fast, "Fast start"),
    (Start::Firmware, "Firmware"),
    (Start::Bios, "BIOS (older systems)"),
];

const BOOT_ORDERS: [&[BootDevice]; 8] = {
    use BootDevice::*;
    [
        &[Disc, Disk],
        &[Disk, Disc],
        &[Disc, Disk, Network],
        &[Disc, Network, Disk],
        &[Disk, Disc, Network],
        &[Disk, Network, Disc],
        &[Network, Disc, Disk],
        &[Network, Disk, Disc],
    ]
};

const DISK_TYPES: [(DiskType, &str); 3] = [
    (DiskType::Virtio, "Virtio (fastest)"),
    (DiskType::Sata, "SATA"),
    (DiskType::Ide, "IDE (older)"),
];

const GRAPHICS: [(Graphics, &str); 3] = [
    (Graphics::Virtio, "Virtio (fastest)"),
    (Graphics::Basic, "Basic"),
    (Graphics::VmWare, "VMware (new)"),
];

const USB_VERSIONS: [(Option<UsbVersion>, &str); 3] = [
    (None, "Automatic"),
    (Some(UsbVersion::Usb1), "USB 1.1 (older)"),
    (Some(UsbVersion::Usb3), "USB 3.0"),
];

const SOUND_CARDS: [(SoundCard, &str); 5] = [
    (SoundCard::Virtio, "Virtio (fastest)"),
    (SoundCard::Usb, "USB"),
    (SoundCard::Ac97, "Intel AC'97 (older)"),
    (SoundCard::SoundBlaster, "Sound Blaster 16 (oldest)"),
    (SoundCard::Off, "Off"),
];

/// The systems a machine can be set up for at once
#[derive(Clone, Copy, Debug, PartialEq)]
enum Guest {
    Linux,
    Windows,
    WindowsXp,
    /// The user chooses the devices one by one.
    Custom,
}

const GUESTS: [Guest; 4] = [Guest::Linux, Guest::Windows, Guest::WindowsXp, Guest::Custom];

impl Guest {
    fn text(self) -> String {
        match self {
            Self::Linux => "Linux",
            Self::Windows => "Windows",
            Self::WindowsXp => "Windows XP",
            Self::Custom => "Custom",
        }
        .into()
    }
}

const NETWORK_CARDS: [(NetworkCard, &str); 4] = [
    (NetworkCard::Virtio, "Virtio (fastest)"),
    (NetworkCard::Intel82574, "Intel 82574L"),
    (NetworkCard::Intel82540, "Intel 82540EM (older)"),
    (NetworkCard::Pcnet, "AMD PCnet (oldest)"),
];

pub fn boot_order_text(order: &[BootDevice]) -> String {
    let name = |device: &BootDevice| match device {
        BootDevice::Disc => "Disc",
        BootDevice::Disk => "Disk",
        BootDevice::Network => "Network",
    };
    order.iter().map(name).collect::<Vec<_>>().join(", ")
}

fn disk_type_text(kind: DiskType) -> String {
    DISK_TYPES.iter().find(|known| known.0 == kind).map_or("", |known| known.1).into()
}

fn graphics_text(card: Graphics) -> String {
    GRAPHICS.iter().find(|known| known.0 == card).map_or("", |known| known.1).into()
}

fn network_card_text(card: NetworkCard) -> String {
    NETWORK_CARDS.iter().find(|known| known.0 == card).map_or("", |known| known.1).into()
}

fn at_start_text(at_start: AtStart) -> String {
    let text = match at_start {
        AtStart::Window => "Show its window",
        AtStart::Hidden => "Run without a window",
        AtStart::Unplugged => "Unplug the screen",
    };
    text.into()
}

fn usb_text(version: Option<UsbVersion>) -> String {
    USB_VERSIONS.iter().find(|known| known.0 == version).map_or("", |known| known.1).into()
}

pub fn sound_card_text(card: SoundCard) -> String {
    SOUND_CARDS.iter().find(|known| known.0 == card).map_or("", |known| known.1).into()
}

/// The name of the shared folder, as the machine sees it
fn folder_text(folder: Option<&Path>) -> String {
    let name = |folder: &Path| SharedFolder { folder: folder.into(), read_only: false }.name();
    folder.map_or("No folder".into(), name)
}

pub fn share_text(config: &Config) -> String {
    let only = if config.shared_folder.is_some() && config.shared_read_only { ", read only" } else { "" };
    folder_text(config.shared_folder.as_deref()) + only
}

const CONNECTIONS: [(Connection, &str); 4] = [
    (Connection::Off, "Off"),
    (Connection::Unplugged, "Not connected"),
    (Connection::Shared, "Shared with Windows"),
    (Connection::Bridged, "Bridged"),
];

fn connection_text(connection: Connection) -> String {
    CONNECTIONS.iter().find(|known| known.0 == connection).map_or("", |known| known.1).into()
}

fn bridge_text(bridge_to: Option<String>) -> String {
    bridge_to.unwrap_or("Automatic".into())
}

/// Describes what a machine's network adapters are connected to.
pub fn network_text(config: &Config) -> String {
    let mut there = config.adapters.iter().filter(|adapter| adapter.is_there());
    let Some(first) = there.next() else { return connection_text(Connection::Off) };
    let mut text = match &first.bridge_to {
        Some(name) if first.connection == Connection::Bridged => format!("Bridged to {name}"),
        _ => connection_text(first.connection),
    };
    text += match first.card {
        NetworkCard::Virtio => "",
        NetworkCard::Pcnet => ", AMD card",
        _ => ", Intel card",
    };
    match there.count() {
        0 => text,
        others => format!("{text}, and {others} more"),
    }
}

fn about_network(connection: Connection, can_bridge: bool) -> &'static str {
    match connection {
        _ if !can_bridge => "Bridged needs Npcap from npcap.com",
        Connection::Off => "The machine does not have this adapter",
        Connection::Unplugged => "Like a cable that is not plugged in",
        Connection::Shared => "Other devices cannot reach it",
        Connection::Bridged => "A device of its own on your network",
    }
}

pub fn start_text(start: Start) -> String {
    STARTS.iter().find(|known| known.0 == start).map_or("", |known| known.1).into()
}

pub fn screen_text((width, height): (u32, u32)) -> String {
    format!("{width} × {height}")
}

pub fn disc_text(disc: Option<&Path>) -> String {
    let name = |disc: &Path| disc.file_name().unwrap_or(disc.as_os_str()).to_string_lossy().into();
    disc.map_or("No disc".into(), name)
}

/// Describes a disk: its size, and what its file takes once it exists.
pub const NO_DISK: &str = "No disk";

pub fn disk_text(planned_gb: u32, disk: Option<(u64, u64)>) -> String {
    let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    match disk {
        Some((size, taken)) => format!("{:.0} GB, {:.1} GB used", gb(size), gb(taken)),
        None => format!("{planned_gb} GB"),
    }
}

fn whole_gb(bytes: u64) -> u32 {
    (bytes >> 30) as u32
}

/// The usual choices, and the current one if the user has set an unusual one in the file.
fn with_current<T: PartialEq + Copy>(usual: &[T], current: T) -> Vec<T> {
    let mut choices = usual.to_vec();
    if !choices.contains(&current) {
        choices.push(current);
    }
    choices
}

impl Page {
    fn memory_sizes(&self) -> Vec<u32> {
        // Windows needs some memory too.
        let most = (self.host_memory_gb * 1024 / 2).max(MEMORY_SIZES[0]);
        let sizes: Vec<_> = MEMORY_SIZES.into_iter().filter(|&size| size <= most).collect();
        with_current(&sizes, self.config.memory_mb)
    }

    /// What the devices fit, unless the user wants to choose them.
    fn guest(&self) -> Guest {
        if self.config.custom {
            return Guest::Custom;
        }
        let Config { start, disk_type, graphics, sound, .. } = self.config;
        // The first adapter counts even if it is off.
        let adapters = self.config.adapters.iter().enumerate();
        let mut cards = adapters.filter(|(i, it)| *i == 0 || it.is_there()).map(|(_, it)| it.card);
        let has_virtio = cards.clone().any(|card| card == NetworkCard::Virtio);
        let has_old = cards.clone().any(|card| card == NetworkCard::Pcnet);
        let has_intel = cards.any(|card| card != NetworkCard::Virtio);
        if start == Start::Bios {
            let fits = disk_type == DiskType::Ide
                && graphics != Graphics::Virtio
                && !has_virtio
                && sound != SoundCard::Virtio
                && self.config.usb != Some(UsbVersion::Usb3);
            return if fits { Guest::WindowsXp } else { Guest::Custom };
        }
        match (disk_type, graphics) {
            (DiskType::Virtio, Graphics::Virtio) if !has_intel => Guest::Linux,
            (DiskType::Sata, Graphics::Basic | Graphics::VmWare)
                if !has_virtio
                    && !has_old // New Windows has no driver for it anymore.
                    && start != Start::Fast
                    && matches!(sound, SoundCard::Off | SoundCard::Usb) =>
            {
                Guest::Windows
            }
            _ => Guest::Custom,
        }
    }


    /// Chooses the devices that a system has drivers for, and enough room for Windows.
    fn set_guest(&mut self, guest: Guest) {
        if guest == self.guest() {
            return;
        }
        self.config.custom = guest == Guest::Custom;
        let most_memory = self.memory_sizes().into_iter().max().unwrap_or(0);
        let config = &mut self.config;
        if guest != Guest::Custom {
            config.usb = None;
        }
        match guest {
            Guest::Linux => {
                config.start = Start::Automatic;
                config.disk_type = DiskType::Virtio;
                config.adapters.iter_mut().for_each(|it| it.card = NetworkCard::Virtio);
                config.graphics = Graphics::Virtio;
                config.sound = SoundCard::Virtio;
            }
            Guest::Windows => {
                config.start = Start::Firmware;
                config.disk_type = DiskType::Sata;
                config.adapters.iter_mut().for_each(|it| it.card = NetworkCard::Intel82574);
                config.graphics = Graphics::Basic;
                config.sound = SoundCard::Usb;
                config.memory_mb = config.memory_mb.max(most_memory.min(4096));
                if self.disk.is_none() {
                    config.disk_gb = config.disk_gb.max(60);
                }
            }
            Guest::WindowsXp => {
                self.set_start(Start::Bios);
                let config = &mut self.config;
                config.adapters.iter_mut().for_each(|it| it.card = NetworkCard::Pcnet);
                config.sound = SoundCard::Usb;
            }
            Guest::Custom => {} // Everything stays as it is.
        }
    }

    /// Chooses a way to start. The firmware knows no IDE disks, and older systems have no driver for
    /// Virtio disks and graphics cards.
    fn set_start(&mut self, start: Start) {
        let config = &mut self.config;
        if start == Start::Bios && config.start != start {
            config.disk_type = DiskType::Ide;
            if config.graphics == Graphics::Virtio {
                config.graphics = Graphics::Basic;
            }
        } else if start != Start::Bios && config.disk_type == DiskType::Ide {
            config.disk_type = DiskType::Sata;
        }
        if start != Start::Bios && config.sound == SoundCard::SoundBlaster {
            config.sound = SoundCard::Usb;
        }
        config.start = start;
    }

    fn disk_types(&self) -> Vec<DiskType> {
        let has_bios = self.config.start == Start::Bios;
        let fits = |kind: &DiskType| has_bios || *kind != DiskType::Ide;
        DISK_TYPES.map(|known| known.0).into_iter().filter(fits).collect()
    }

    /// Newer boards have no place for the oldest card.
    fn sound_cards(&self) -> Vec<SoundCard> {
        let has_bios = self.config.start == Start::Bios;
        let fits = |card: &SoundCard| has_bios || *card != SoundCard::SoundBlaster;
        SOUND_CARDS.map(|known| known.0).into_iter().filter(fits).collect()
    }

    fn core_counts(&self) -> Vec<u32> {
        with_current(&(1..=self.most_cores).collect::<Vec<_>>(), self.config.cores)
    }

    /// The network adapter that is shown
    fn adapter(&self) -> &Adapter {
        &self.config.adapters[self.adapter]
    }

    /// Bridges only if they can work. An adapter cannot be taken out while the machine runs. What
    /// is chosen already is always there.
    fn connections(&self) -> Vec<Connection> {
        let is_offered = |&connection: &Connection| match connection {
            _ if connection == self.adapter().connection => true,
            Connection::Off => !self.running,
            Connection::Bridged => self.can_bridge,
            _ => true,
        };
        CONNECTIONS.map(|known| known.0).into_iter().filter(is_offered).collect()
    }

    /// The usual orders, and the current one if it is unusual.
    fn boot_orders(&self) -> Vec<Vec<BootDevice>> {
        let mut orders = BOOT_ORDERS.map(<[_]>::to_vec).to_vec();
        if !orders.contains(&self.config.boot_order) {
            orders.push(self.config.boot_order.clone());
        }
        orders
    }

    fn bridge_choices(&self) -> Vec<Option<String>> {
        // More would not fit.
        let mut choices: Vec<_> = self.adapters.iter().take(8).cloned().map(Some).collect();
        choices.insert(0, None);
        if !choices.contains(&self.adapter().bridge_to) {
            choices.push(self.adapter().bridge_to.clone());
        }
        choices
    }

    /// No disk, or its size. The size of one that is there already can only grow.
    fn disk_choices(&self) -> Vec<Option<u32>> {
        let sizes = match self.disk {
            Some((size, _)) => {
                let now = whole_gb(size);
                let larger = DISK_SIZES.into_iter().filter(|&gb| gb > now);
                [now].into_iter().chain(larger).collect()
            }
            None => with_current(&DISK_SIZES, self.config.disk_gb),
        };
        [None].into_iter().chain(sizes.into_iter().map(Some)).collect()
    }

    /// No disc, the one in the drive, and others that were used last.
    fn discs(&self) -> Vec<Option<PathBuf>> {
        let now = &self.config.disc;
        let others = self.recent_discs.iter().cloned().map(Some).filter(|disc| disc != now);
        [None].into_iter().chain(now.is_some().then(|| now.clone())).chain(others).collect()
    }

    /// The lines of a control's list, and which one is selected.
    fn lines(&self, control: Control) -> (Vec<String>, usize) {
        fn list<T: PartialEq>(
            values: Vec<T>,
            now: T,
            text: impl Fn(T) -> String,
        ) -> (Vec<String>, usize) {
            let selected = values.iter().position(|value| *value == now).unwrap_or(0);
            (values.into_iter().map(text).collect(), selected)
        }
        let config = &self.config;
        match control {
            Control::Memory => list(self.memory_sizes(), config.memory_mb, memory_text),
            Control::Cores => list(self.core_counts(), config.cores, cores_text),
            Control::Start => {
                list(STARTS.map(|known| known.0).to_vec(), config.start, start_text)
            }
            Control::BootOrder => {
                list(self.boot_orders(), config.boot_order.clone(), |order| boot_order_text(&order))
            }
            Control::Usb => list(USB_VERSIONS.map(|known| known.0).to_vec(), config.usb, usb_text),
            Control::AtStart => list(self.start_choices(), config.at_start, at_start_text),
            Control::Guest => list(GUESTS.to_vec(), self.guest(), Guest::text),
            Control::Graphics => {
                list(GRAPHICS.map(|known| known.0).to_vec(), config.graphics, graphics_text)
            }
            Control::DiskType => {
                list(self.disk_types(), config.disk_type, disk_type_text)
            }
            Control::NetworkCard => {
                let cards = NETWORK_CARDS.map(|known| known.0).to_vec();
                list(cards, self.adapter().card, network_card_text)
            }
            Control::Sound => {
                list(self.sound_cards(), config.sound, sound_card_text)
            }
            Control::Screen => {
                list(with_current(&SCREENS, config.screen), config.screen, screen_text)
            }
            Control::Disk => {
                let now = config.has_disk.then_some(config.disk_gb);
                let used = self.disk.map(|(size, _)| whole_gb(size));
                list(self.disk_choices(), now, |size| match size {
                    None => NO_DISK.into(),
                    Some(gb) if used == Some(gb) => disk_text(gb, self.disk),
                    Some(gb) if used.is_some() => format!("Enlarge to {gb} GB"),
                    Some(gb) => disk_text(gb, None),
                })
            }
            Control::Adapter => list((0..MOST_ADAPTERS).collect(), self.adapter, |i| {
                let state = if config.adapters[i].is_there() { "" } else { " (off)" };
                format!("Adapter {}{state}", i + 1)
            }),
            Control::Network => list(self.connections(), self.adapter().connection, connection_text),
            Control::BridgeTo => {
                list(self.bridge_choices(), self.adapter().bridge_to.clone(), bridge_text)
            }
            Control::Disc => {
                let (mut lines, selected) =
                    list(self.discs(), config.disc.clone(), |disc| disc_text(disc.as_deref()));
                lines.push("Choose a file...".into());
                (lines, selected)
            }
            Control::SharedFolder => {
                let now = config.shared_folder.as_deref();
                let mut lines = vec![folder_text(None)];
                lines.extend(now.map(|now| folder_text(Some(now))));
                lines.push("Choose a folder...".into());
                (lines, now.is_some() as usize)
            }
            _ => Default::default(),
        }
    }

    /// Uses a line of a control's list.
    fn select(&mut self, control: Control, line: usize) -> Outcome {
        let count = self.lines(control).0.len();
        match control {
            Control::Memory => self.config.memory_mb = self.memory_sizes()[line],
            Control::Cores => self.config.cores = self.core_counts()[line],
            Control::Start => self.set_start(STARTS[line].0),
            Control::BootOrder => self.config.boot_order = self.boot_orders().swap_remove(line),
            Control::Usb => self.config.usb = USB_VERSIONS[line].0,
            Control::AtStart => self.config.at_start = self.start_choices()[line],
            Control::Guest => self.set_guest(GUESTS[line]),
            Control::Graphics => self.config.graphics = GRAPHICS[line].0,
            Control::DiskType => self.config.disk_type = self.disk_types()[line],
            Control::NetworkCard => {
                self.config.adapters[self.adapter].card = NETWORK_CARDS[line].0;
            }
            Control::Sound => self.config.sound = self.sound_cards()[line],
            Control::Screen => {
                self.config.screen = with_current(&SCREENS, self.config.screen)[line];
            }
            Control::Disk => {
                let size = self.disk_choices()[line];
                self.config.has_disk = size.is_some();
                let own_size = self.disk.map(|(size, _)| whole_gb(size));
                self.config.disk_gb = size.or(own_size).unwrap_or(self.config.disk_gb);
            }
            Control::Adapter => self.adapter = line,
            Control::Network => {
                self.config.adapters[self.adapter].connection = self.connections()[line];
            }
            Control::BridgeTo => {
                let choice = self.bridge_choices().swap_remove(line);
                self.config.adapters[self.adapter].bridge_to = choice;
            }
            Control::Disc if line == count - 1 => return Outcome::PickDisc,
            Control::Disc => self.config.disc = self.discs().swap_remove(line),
            Control::SharedFolder if line == count - 1 => return Outcome::PickFolder,
            Control::SharedFolder if line == 0 => self.config.shared_folder = None,
            _ => {}
        }
        Outcome::Nothing
    }

    /// The state of a switch.
    fn is_on(&self, control: Control) -> Option<bool> {
        match control {
            Control::Follow => Some(self.can_follow() && self.config.follow_window),
            Control::Nested => Some(self.config.nested),
            Control::Tpm => Some(self.has_new_firmware() && self.config.tpm),
            Control::SecureBoot => Some(self.has_new_firmware() && self.config.secure_boot),
            Control::ReadOnly => Some(self.config.shared_read_only),
            Control::Gpu => Some(self.knows_3d() && self.config.gpu),
            Control::OpenGl => Some(self.can_use_opengl() && self.config.opengl),
            _ => None,
        }
    }

    /// Whether it may start with UEFI, which a TPM and Secure Boot need.
    fn has_new_firmware(&self) -> bool {
        matches!(self.config.start, Start::Firmware | Start::Automatic)
    }

    /// Only one graphics card can do no 3D at all.
    fn knows_3d(&self) -> bool {
        self.config.graphics != Graphics::Basic
    }

    fn start_choices(&self) -> Vec<AtStart> {
        let possible = |choice: &AtStart| {
            *choice != AtStart::Unplugged
                || self.has_virtio_graphics()
                || self.config.at_start == AtStart::Unplugged
        };
        AT_START.map(|known| known.0).into_iter().filter(possible).collect()
    }

    /// Whether everything for 3D is there. Only one graphics card needs a program for it.
    fn can_do_3d(&self) -> bool {
        self.knows_3d() && (self.has_renderer || !self.has_virtio_graphics())
    }

    /// Without the Virtio card that is the work of AetherVM Tools, which the fast start leaves out.
    fn can_follow(&self) -> bool {
        self.has_virtio_graphics() || self.config.start != Start::Fast
    }

    /// The other graphics cards can do less.
    fn has_virtio_graphics(&self) -> bool {
        self.config.graphics == Graphics::Virtio
    }

    /// Only the fast start can tell Linux to do that.
    fn can_use_opengl(&self) -> bool {
        self.has_virtio_graphics() && self.config.gpu && self.can_start_fast()
    }

    fn can_start_fast(&self) -> bool {
        matches!(self.config.start, Start::Automatic | Start::Fast)
    }

    fn is_enabled(&self, control: Control) -> bool {
        match control {
            Control::Section(_) | Control::Name | Control::Ok | Control::Cancel => true,
            Control::Line(_) => self.open.is_some(),
            Control::Eject => self.config.disc.is_some(),
            Control::Disc | Control::Adapter | Control::SharedFolder => true,
            Control::ReadOnly => self.config.shared_folder.is_some(),
            Control::BridgeTo => self.adapter().connection == Connection::Bridged,
            // Only what is there can be connected.
            Control::Network => !self.running || self.adapter().is_there(),
            _ if self.running => false,
            Control::DiskType => self.config.has_disk,
            Control::Tpm | Control::SecureBoot => self.has_new_firmware(),
            Control::Follow => self.can_follow(),
            // Can always be turned off.
            Control::Gpu => self.can_do_3d() || (self.knows_3d() && self.config.gpu),
            Control::OpenGl => self.can_use_opengl(),
            Control::NetworkCard => self.adapter().is_there(),
            _ => true,
        }
    }

    fn cards(&self) -> impl Iterator<Item = (Rect, Control, char, &'static str, &'static str)> {
        let cards = CARDS.into_iter().filter(|card| card.0 == self.section);
        cards.enumerate().map(|(i, (_, control, icon, title, explanation))| {
            let y = CARDS_TOP + i as f32 * CARD_DISTANCE;
            (Rect::new(LEFT, y, RIGHT - LEFT, CARD_HEIGHT), control, icon, title, explanation)
        })
    }

    fn area(&self, control: Control) -> Rect {
        match control {
            Control::Section(section) => {
                let y = 12.0 + section as usize as f32 * 40.0;
                Rect::new(8.0, y, SECTIONS_WIDTH - 16.0, 36.0)
            }
            Control::Ok => Rect::new(RIGHT - 216.0, FOOTER, 104.0, 32.0),
            Control::Cancel => Rect::new(RIGHT - 104.0, FOOTER, 104.0, 32.0),
            Control::Eject => {
                let disc = self.area(Control::Disc);
                Rect { x: disc.x - disc.height - 8.0, width: disc.height, ..disc }
            }
            Control::Line(line) => {
                let list = self.list_area().unwrap_or_default();
                let y = list.y + 4.0 + line as f32 * LINE_HEIGHT;
                Rect::new(list.x + 4.0, y + 1.0, list.width - 8.0, LINE_HEIGHT - 2.0)
            }
            _ => {
                let card = self.cards().find(|card| card.1 == control).map(|card| card.0);
                let card = card.unwrap_or_default();
                let (width, height) = if self.is_on(control).is_some() { SWITCH } else { BOX };
                let y = card.y + (card.height - height) / 2.0;
                Rect::new(card.right() - 16.0 - width, y, width, height)
            }
        }
    }

    /// Where the open list is: below its control, or above if there is no room.
    fn list_area(&self) -> Option<Rect> {
        let (control, _) = self.open?;
        let place = self.area(control);
        let height = self.lines(control).0.len() as f32 * LINE_HEIGHT + 8.0;
        let y = (place.bottom() + 4.0).min(HEIGHT - 8.0 - height).max(8.0);
        Some(Rect::new(place.x, y, place.width, height))
    }

    /// Everything that can be operated while no list is open.
    fn controls(&self) -> Vec<Control> {
        let sections = SECTIONS.into_iter().map(|section| Control::Section(section.0));
        let cards = self.cards().flat_map(|card| {
            // From left to right
            let button = (card.1 == Control::Disc).then_some(Control::Eject);
            button.into_iter().chain([card.1])
        });
        let all = sections.chain(cards).chain([Control::Ok, Control::Cancel]);
        all.filter(|&control| self.is_enabled(control)).collect()
    }

    fn control_at(&self, point: (f32, f32)) -> Option<Control> {
        let controls = match self.open {
            Some((control, _)) => (0..self.lines(control).0.len()).map(Control::Line).collect(),
            None => self.controls(),
        };
        controls.into_iter().find(|&control| self.area(control).contains(point))
    }

    fn press(&mut self, point: (f32, f32)) {
        self.show_focus = false;
        self.pressed = self.control_at(point);
        match self.pressed {
            Some(control) if self.open.is_none() => self.focus = control,
            None if !self.list_area().is_some_and(|list| list.contains(point)) => self.open = None,
            _ => {}
        }
    }

    fn release(&mut self, point: (f32, f32)) -> Outcome {
        let pressed = self.pressed.take();
        self.hovered = self.control_at(point);
        match pressed {
            Some(control) if self.hovered == pressed => self.activate(control),
            _ => Outcome::Nothing,
        }
    }

    fn activate(&mut self, control: Control) -> Outcome {
        if !self.is_enabled(control) {
            return Outcome::Nothing;
        }
        match control {
            Control::Section(section) => self.section = section,
            Control::Name => return Outcome::TypeName,
            Control::Gpu => {
                self.config.gpu ^= true;
                // Must be chosen anew, as it may leave the screen black.
                self.config.opengl = false;
            }
            Control::Nested => self.config.nested ^= true,
            Control::Tpm => self.config.tpm ^= true,
            Control::SecureBoot => self.config.secure_boot ^= true,
            Control::ReadOnly => self.config.shared_read_only ^= true,
            Control::OpenGl => self.config.opengl ^= true,
            Control::Eject => self.config.disc = None,
            Control::Follow => self.config.follow_window ^= true,
            Control::Ok => return Outcome::Save,
            Control::Cancel => return Outcome::Close,
            Control::Line(line) => {
                if let Some((control, _)) = self.open.take() {
                    return self.select(control, line);
                }
            }
            _ => self.open = Some((control, self.lines(control).1)),
        }
        Outcome::Nothing
    }

    /// Handles a key. `back` tells whether Shift is held.
    fn press_key(&mut self, key: VIRTUAL_KEY, back: bool) -> Outcome {
        let step: isize = match key {
            VK_TAB if back => -1,
            VK_TAB | VK_DOWN | VK_RIGHT => 1,
            VK_UP | VK_LEFT => -1,
            VK_RETURN | VK_SPACE => {
                return self.activate(self.open.map_or(self.focus, |(_, line)| Control::Line(line)));
            }
            VK_ESCAPE if self.open.is_some() => {
                self.open = None;
                return Outcome::Nothing;
            }
            VK_ESCAPE => return Outcome::Close,
            _ => return Outcome::Nothing,
        };
        if let Some((control, line)) = self.open {
            let count = self.lines(control).0.len() as isize;
            self.open = Some((control, (line as isize + step).rem_euclid(count) as usize));
        } else if self.show_focus {
            let controls = self.controls();
            let at = controls.iter().position(|&control| control == self.focus);
            let next = at.map_or(0, |at| at as isize + step).rem_euclid(controls.len() as isize);
            self.focus = controls[next as usize];
        }
        // The first key only shows where the keyboard is.
        self.show_focus = true;
        Outcome::Nothing
    }

    fn look(&self, control: Control) -> Look {
        match Some(control) {
            _ if !self.is_enabled(control) => Look::Disabled,
            it if it == self.pressed => Look::Pressed,
            it if it == self.hovered && self.pressed.is_none() => Look::Hovered,
            _ => Look::Normal,
        }
    }

    fn note(&self) -> &'static str {
        match () {
            _ if self.running => "Gray settings need a shutdown",
            _ if self.is_new && self.config.disc.is_none() => {
                "Choose the disc image of a system under Storage"
            }
            _ => "",
        }
    }

    fn draw(&self, canvas: &Canvas, theme: &Theme) {
        // Its other corners are outside the window.
        let layer = Rect::new(SECTIONS_WIDTH, 0.0, WIDTH, HEIGHT + 10.0);
        canvas.fill(layer, 8.0, theme.layer);
        canvas.outline(layer, 8.0, 1.0, theme.card_edge);
        for (section, icon, title) in SECTIONS {
            let control = Control::Section(section);
            let chosen = section == self.section;
            canvas.tab(self.area(control), icon, title, chosen, self.look(control), theme);
        }
        let title = Rect::new(LEFT, 12.0, RIGHT - LEFT, 40.0);
        let text = SECTIONS[self.section as usize].2;
        canvas.text(text, title, Font::Title, Align::Left, theme.text);
        for (card, control, icon, title, mut explanation) in self.cards() {
            match control {
                Control::Start if self.config.start != Start::Fast => {
                    explanation = "32-bit systems need the BIOS";
                }
                Control::Graphics if self.config.start == Start::Bios => {
                    explanation = "Windows XP has no driver for Virtio";
                }
                Control::DiskType if self.config.start == Start::Bios => {
                    explanation = "Windows XP needs IDE";
                }
                Control::NetworkCard if self.config.start == Start::Bios => {
                    explanation = "Windows XP needs the AMD one";
                }
                Control::Follow if !self.has_virtio_graphics() => {
                    explanation = "Needs AetherVM Tools in Windows";
                }
                Control::OpenGl if !self.has_virtio_graphics() => {
                    explanation = "Needs the Virtio graphics card";
                }
                Control::Gpu if !self.knows_3d() => {
                    explanation = "Needs the Virtio or VMware graphics card";
                }
                Control::Gpu if !self.can_do_3d() => {
                    explanation = "Needs the emulator of the Android SDK";
                }
                Control::Disk if !self.config.has_disk && self.disk.is_some() => {
                    explanation = "Taken out, but nothing on it is lost";
                }
                Control::Disk if !self.config.has_disk => {
                    explanation = "It runs from a disc or the network";
                }
                Control::Disk if self.disk.is_some() => {
                    explanation = "Can get larger, but not smaller again";
                }
                Control::Network if !self.is_enabled(control) => {
                    explanation = "Shut the machine down to add this adapter";
                }
                Control::Network => {
                    explanation = about_network(self.adapter().connection, self.can_bridge);
                }
                Control::SharedFolder if self.config.may_be_linux() => {
                    explanation = match self.config.start {
                        Start::Fast => "In Linux at /mnt/shared",
                        _ => "Linux: /mnt/shared, Windows: Tools",
                    };
                }
                Control::SharedFolder if self.config.start == Start::Fast => {
                    explanation = "Needs the Virtio graphics card";
                }
                Control::SharedFolder if self.config.shared_folder.is_some() => {
                    explanation = "Needs AetherVM Tools in Windows";
                }
                Control::OpenGl if !self.can_start_fast() => {
                    explanation = "Only works with the fast start";
                }
                _ => {}
            }
            canvas.fill(card, RADIUS, theme.card);
            canvas.outline(card, RADIUS, 1.0, theme.card_edge);
            let icon_area = Rect::new(card.x + 16.0, card.y, 20.0, card.height);
            canvas.icon(icon, icon_area, Font::LargeIcon, theme.text);
            let area = self.area(control);
            let mut end = area.x;
            if control == Control::Disc {
                let (area, look) = (self.area(Control::Eject), self.look(Control::Eject));
                canvas.button(area, "", false, look, theme);
                let is_off = look == Look::Disabled;
                let colour = if is_off { theme.text_disabled } else { theme.text };
                canvas.icon('\u{F847}', area, Font::Icon, colour);
                end = area.x;
            }
            let text = Rect::new(card.x + 56.0, card.y + 12.0, end - card.x - 64.0, 20.0);
            canvas.text(title, text, Font::Body, Align::Left, theme.text);
            // The words beside a switch are higher than the explanation.
            let text = Rect { y: card.y + 34.0, height: 16.0, ..text };
            canvas.text(explanation, text, Font::Caption, Align::Left, theme.text_secondary);
            let look = self.look(control);
            match (control, self.is_on(control)) {
                (Control::Name, _) => {}
                (_, Some(on)) => canvas.switch(area, on, look, theme),
                _ => {
                    let (lines, selected) = self.lines(control);
                    canvas.drop_down(area, &lines[selected], look, theme);
                }
            }
        }
        let note = Rect::new(LEFT, FOOTER, 290.0, 32.0);
        canvas.text(self.note(), note, Font::Caption, Align::Left, theme.text_secondary);
        let ok = if self.is_new { "Create" } else { "OK" };
        canvas.button(self.area(Control::Ok), ok, true, self.look(Control::Ok), theme);
        let look = self.look(Control::Cancel);
        canvas.button(self.area(Control::Cancel), "Cancel", false, look, theme);
        if self.show_focus && self.open.is_none() {
            canvas.outline(self.area(self.focus).grow(2.0), RADIUS + 2.0, 2.0, theme.text);
        }
        if let (Some(list), Some((control, at))) = (self.list_area(), self.open) {
            canvas.flyout(list, theme);
            let (lines, selected) = self.lines(control);
            for (i, text) in lines.iter().enumerate() {
                let line = Control::Line(i);
                let focused = self.show_focus && i == at;
                let area = self.area(line);
                canvas.list_line(area, text, i == selected, focused, self.look(line), theme);
            }
        }
    }
}

/// Which machine to show.
pub enum Subject {
    New { home: PathBuf },
    Existing { folder: PathBuf, disk: Option<(u64, u64)>, running: bool },
}

struct State {
    window: HWND,
    owner: HWND,
    subject: Subject,
    page: Page,
    /// The settings and the name as they were
    before: (Config, String),
    name: String,
    /// The box with the name, while its section is shown
    name_box: Option<HWND>,
    done: fn(&Path),
    canvas: Option<Canvas>,
}

thread_local! {
    // Used by the window's thread only.
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Shows the settings of a machine, or of one to make. `owner` cannot be used until the user is
/// done. `done` gets the machine's folder if anything was saved.
pub fn open(owner: HWND, subject: Subject, section: Section, done: fn(&Path)) -> Result<()> {
    if let Some(window) = STATE.with_borrow(|state| state.as_ref().map(|state| state.window)) {
        let _ = unsafe { SetForegroundWindow(window) };
        return Ok(());
    }
    let (config, name, title, disk, running) = match &subject {
        Subject::New { home } => {
            let name = machines::free_name(home, "Linux");
            (Config::default(), name, "New virtual machine".to_string(), None, false)
        }
        Subject::Existing { folder, disk, running } => {
            let name = androids::title(folder);
            let title = format!("{name} settings");
            let mut config = Config::load(folder);
            if let Some((size, _)) = disk {
                // The setting was for making it.
                config.disk_gb = whole_gb(*size);
            }
            (config, name, title, *disk, *running)
        }
    };
    let home = match &subject {
        Subject::New { home } => home.as_path(),
        Subject::Existing { folder, .. } => folder.parent().unwrap_or(folder),
    };
    let page = Page {
        section,
        recent_discs: machines::recent_discs(home),
        config: config.clone(),
        adapter: 0,
        disk,
        is_new: matches!(subject, Subject::New { .. }),
        running,
        can_bridge: aethervm_core::can_bridge(),
        adapters: aethervm_core::network_adapters(),
        has_renderer: gpu::find_renderer().is_some(),
        most_cores: settings::host_threads().clamp(1, VirtualMachine::MAX_CPUS),
        host_memory_gb: settings::host_memory(),
        open: None,
        hovered: None,
        pressed: None,
        focus: Control::Section(section),
        show_focus: false,
    };
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(settings_proc),
            hInstance: instance.into(),
            hIcon: LoadIconW(instance, PCWSTR(1 as *const _))?, // See build.rs
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let dpi = GetDpiForWindow(owner);
        let [right, bottom] = [WIDTH, HEIGHT].map(|length| to_pixels(length, dpi));
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let mut outer = RECT { left: 0, top: 0, right, bottom };
        AdjustWindowRectExForDpi(&mut outer, style, false, WINDOW_EX_STYLE(0), dpi)?;
        let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
        let (x, y) = settings_window::centre(owner, width, height);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            &HSTRING::from(title),
            style,
            x,
            y,
            width,
            height,
            owner,
            None,
            instance,
            None,
        )?;
        fluent::colour_title_bar(window);
        let before = (config, name.clone());
        let state =
            State { window, owner, subject, page, before, name, name_box: None, done, canvas: None };
        STATE.set(Some(state));
        let _ = EnableWindow(owner, false);
        let _ = ShowWindow(window, SW_SHOW);
        update_name_box();
    }
    Ok(())
}

/// Shows the box for the name in its section only.
fn update_name_box() {
    let found = STATE.with_borrow_mut(|state| {
        let state = state.as_mut()?;
        let is_shown = state.page.section == Section::General;
        if is_shown == state.name_box.is_some() {
            return None;
        }
        Some((state.window, state.name_box.take(), state.page.area(Control::Name), state.name.clone()))
    });
    // Windows sends messages meanwhile, so the state must not be borrowed.
    let Some((window, old, area, name)) = found else { return };
    if let Some(old) = old {
        let name = name_box::take(old);
        STATE.with_borrow_mut(|state| state.iter_mut().for_each(|s| s.name = name.clone()));
        let _ = unsafe { SetFocus(window) };
        return;
    }
    let area = Rect { x: area.x + 6.0, y: area.y + 6.5, ..area };
    let new = name_box::show(window, area, &name);
    STATE.with_borrow_mut(|state| state.iter_mut().for_each(|state| state.name_box = new));
    new.into_iter().for_each(name_box::focus);
}

/// Handles keys that are typed into the name but mean the window. Returns whether it was one.
pub fn take_key(message: &MSG) -> bool {
    let found = STATE.with_borrow(|state| {
        state.as_ref().and_then(|state| Some((state.window, state.name_box?)))
    });
    let Some((window, name_box)) = found else { return false };
    if message.message != WM_KEYDOWN || message.hwnd != name_box {
        return false;
    }
    match VIRTUAL_KEY(message.wParam.0 as u16) {
        VK_RETURN => carry_out(Outcome::Save),
        VK_ESCAPE => carry_out(Outcome::Close),
        VK_TAB => {
            let _ = unsafe { SetFocus(window) };
            let back = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
            with_page(|page| {
                (page.focus, page.show_focus) = (Control::Name, true);
                page.press_key(VK_TAB, back)
            });
        }
        _ => return false,
    }
    true
}

/// Lets `change` work on the page, and draws it again.
fn with_page(change: impl FnOnce(&mut Page) -> Outcome) -> Outcome {
    STATE.with_borrow_mut(|state| {
        let Some(state) = state else { return Outcome::Nothing };
        let _ = unsafe { InvalidateRect(state.window, None, false) };
        change(&mut state.page)
    })
}

/// Must not be called while the state is borrowed, as this sends messages to the window.
fn carry_out(outcome: Outcome) {
    update_name_box();
    let Some(window) = STATE.with_borrow(|state| Some(state.as_ref()?.window)) else { return };
    match outcome {
        Outcome::Nothing => {}
        Outcome::Close => close(window),
        Outcome::PickDisc => {
            // The page still gets messages while the dialog is open.
            if let Some(disc) = file_dialog::pick_disc(window) {
                with_page(|page| {
                    page.config.disc = Some(disc);
                    Outcome::Nothing
                });
            }
        }
        Outcome::PickFolder => {
            let now = STATE.with_borrow(|state| state.as_ref()?.page.config.shared_folder.clone());
            if let Some(folder) = file_dialog::pick_folder(window, &now.unwrap_or_default()) {
                with_page(|page| {
                    page.config.shared_folder = Some(folder);
                    Outcome::Nothing
                });
            }
        }
        Outcome::TypeName => {
            let name_box = STATE.with_borrow(|state| state.as_ref()?.name_box);
            name_box.into_iter().for_each(name_box::focus);
        }
        Outcome::Save => match save() {
            Ok(folder) => {
                let done = STATE.with_borrow(|state| state.as_ref().map(|state| state.done));
                close(window);
                done.into_iter().for_each(|done| done(&folder));
            }
            Err(text) => dialog::show_error(window, &text),
        },
    }
}

/// Whether a machine can get other settings while it runs: another disc, another shared folder, and
/// other connections for the network adapters that it has.
fn can_change_now(old: &Config, new: &Config) -> bool {
    let mut rest = Config {
        disc: old.disc.clone(),
        shared_folder: old.shared_folder.clone(),
        shared_read_only: old.shared_read_only,
        ..new.clone()
    };
    for (new, old) in rest.adapters.iter_mut().zip(&old.adapters) {
        if new.is_there() && old.is_there() {
            *new = Adapter { card: new.card, ..old.clone() };
        }
    }
    rest == *old
}

/// Writes the settings. Returns the machine's folder.
fn save() -> std::result::Result<PathBuf, String> {
    STATE.with_borrow(|state| {
        let state = state.as_ref().ok_or("The window is closed.")?;
        let name = state.name_box.map_or(state.name.clone(), name_box::text);
        let (old_config, old_name) = &state.before;
        // An empty name changes nothing.
        let name = if name.trim().is_empty() { old_name } else { &name };
        let config = &state.page.config;
        match &state.subject {
            Subject::New { home } => machines::create(home, name, config)
                .map_err(|e| format!("The virtual machine cannot be made: {e}")),
            Subject::Existing { folder, .. } => {
                if config != old_config {
                    // It may have been started elsewhere meanwhile.
                    let is_running = androids::is_locked(folder);
                    if is_running && !can_change_now(old_config, config) {
                        return Err(format!("Shut {old_name} down before you change it."));
                    }
                    let has_new_disc = config.disc != old_config.disc;
                    let has_new_network = config.adapters != old_config.adapters;
                    let has_new_share = config.share() != old_config.share();
                    let config = match is_running {
                        // Its own window may have changed something else meanwhile.
                        true => {
                            let mut now = Config::load(folder);
                            if has_new_disc {
                                now.disc = config.disc.clone();
                            }
                            if has_new_network {
                                now.adapters = config.adapters.clone();
                            }
                            if has_new_share {
                                now.shared_folder = config.shared_folder.clone();
                                now.shared_read_only = config.shared_read_only;
                            }
                            now
                        }
                        false => config.clone(),
                    };
                    if config.disk_gb > old_config.disk_gb && state.page.disk.is_some() {
                        let size = (config.disk_gb as u64) << 30;
                        let enlarged = aethervm_core::disk::enlarge(&folder.join(androids::DISK), size);
                        enlarged.map_err(|e| format!("The disk cannot be enlarged: {e}"))?;
                    }
                    let saved = config.save(folder);
                    saved.map_err(|e| format!("The settings cannot be saved: {e}"))?;
                    if let Some(screen) = window_of(folder).filter(|_| is_running) {
                        let news = [
                            (has_new_disc, WM_NEW_DISC),
                            (has_new_network, WM_NEW_NETWORK),
                            (has_new_share, WM_NEW_SHARE),
                        ];
                        for (_, message) in news.into_iter().filter(|news| news.0) {
                            let _ = unsafe { PostMessageW(screen, message, WPARAM(0), LPARAM(0)) };
                        }
                    }
                }
                if name != old_name {
                    let renamed = androids::rename(folder, name);
                    renamed.map_err(|e| format!("The name cannot be changed: {e}"))?;
                    if let Some(screen) = window_of(folder) {
                        let title = HSTRING::from(androids::title(folder));
                        let _ = unsafe { SetWindowTextW(screen, &title) };
                    }
                }
                Ok(folder.clone())
            }
        }
    })
}

fn close(window: HWND) {
    let found = STATE.with_borrow_mut(|state| {
        state.as_mut().map(|state| (state.owner, state.name_box.take()))
    });
    let Some((owner, name_box)) = found else { return };
    name_box.map(name_box::take);
    unsafe {
        // First, or Windows would bring another program to the front.
        let _ = EnableWindow(owner, true);
        let _ = DestroyWindow(window);
    }
}

extern "system" fn settings_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let point = || {
        let scale = 96.0 / unsafe { GetDpiForWindow(window) } as f32;
        (l.0 as i16 as f32 * scale, (l.0 >> 16) as i16 as f32 * scale)
    };
    unsafe {
        match message {
            WM_PAINT => STATE.with_borrow_mut(|state| {
                let Some(state) = state else { return };
                let theme = Theme::current();
                fluent::paint(window, &mut state.canvas, Some(theme.background), |canvas| {
                    state.page.draw(canvas, &theme)
                });
            }),
            WM_ERASEBKGND => return LRESULT(1), // WM_PAINT covers everything
            WM_SETTINGCHANGE => {
                // Perhaps the theme
                fluent::colour_title_bar(window);
                let _ = InvalidateRect(window, None, false);
            }
            WM_CTLCOLOREDIT => return name_box::colour(w),
            WM_MOUSEMOVE => {
                with_page(|page| {
                    page.hovered = page.control_at(point());
                    Outcome::Nothing
                });
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
            }
            WM_MOUSELEAVE | WM_CAPTURECHANGED => {
                with_page(|page| {
                    page.hovered = None;
                    if message == WM_CAPTURECHANGED {
                        page.pressed = None;
                    }
                    Outcome::Nothing
                });
            }
            WM_LBUTTONDOWN => {
                let _ = SetFocus(window);
                SetCapture(window);
                with_page(|page| {
                    page.press(point());
                    Outcome::Nothing
                });
            }
            WM_LBUTTONUP => {
                let outcome = with_page(|page| page.release(point()));
                let _ = ReleaseCapture();
                carry_out(outcome);
            }
            WM_KEYDOWN => {
                let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
                carry_out(with_page(|page| page.press_key(VIRTUAL_KEY(w.0 as u16), back)));
            }
            WM_CLOSE => close(window),
            WM_DESTROY => drop(STATE.take()),
            _ => return DefWindowProcW(window, message, w, l),
        }
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aethervm_core::SvgaLevel;

    fn page() -> Page {
        Page {
            section: Section::General,
            config: Config::default(),
            adapter: 0,
            disk: None,
            is_new: false,
            running: false,
            recent_discs: vec!["C:\\a\\old.iso".into(), "C:\\a\\linux.iso".into()],
            can_bridge: true,
            adapters: (1..20).map(|number| format!("Ethernet {number}")).collect(),
            has_renderer: true,
            most_cores: 8,
            host_memory_gb: 16,
            open: None,
            hovered: None,
            pressed: None,
            focus: Control::Section(Section::General),
            show_focus: false,
        }
    }

    fn click(page: &mut Page, control: Control) -> Outcome {
        let area = page.area(control);
        let point = (area.x + area.width / 2.0, area.y + area.height / 2.0);
        page.press(point);
        page.release(point)
    }

    /// Goes to a control's section and clicks it.
    fn visit(page: &mut Page, control: Control) -> Outcome {
        let section = CARDS.iter().find(|card| card.1 == control).unwrap().0;
        click(page, Control::Section(section));
        click(page, control)
    }

    fn pick(page: &mut Page, control: Control, text: &str) -> Outcome {
        visit(page, control);
        let line = page.lines(control).0.iter().position(|line| line == text);
        click(page, Control::Line(line.unwrap()))
    }

    #[test]
    fn every_setting_can_be_changed() {
        let mut page = page();
        pick(&mut page, Control::Memory, "4 GB");
        pick(&mut page, Control::Cores, "1 core");
        visit(&mut page, Control::Tpm);
        visit(&mut page, Control::SecureBoot);
        pick(&mut page, Control::Start, "Fast start");
        pick(&mut page, Control::BootOrder, "Network, Disc, Disk");
        pick(&mut page, Control::Usb, "USB 1.1 (older)");
        pick(&mut page, Control::Disk, "40 GB");
        pick(&mut page, Control::DiskType, "SATA");
        pick(&mut page, Control::NetworkCard, "Intel 82574L");
        pick(&mut page, Control::Screen, "1920 × 1080");
        pick(&mut page, Control::Network, "Bridged");
        pick(&mut page, Control::BridgeTo, "Ethernet 2");
        pick(&mut page, Control::Adapter, "Adapter 3 (off)");
        pick(&mut page, Control::Network, "Not connected");
        pick(&mut page, Control::Sound, "Off");
        for control in [Control::Nested, Control::Follow, Control::Gpu, Control::OpenGl] {
            visit(&mut page, control);
        }
        pick(&mut page, Control::Graphics, "Basic");
        assert_eq!(pick(&mut page, Control::Disc, "Choose a file..."), Outcome::PickDisc);
        page.config.disc = Some("C:\\a\\linux.iso".into());
        visit(&mut page, Control::ReadOnly); // Nothing to read yet
        assert_eq!(pick(&mut page, Control::SharedFolder, "Choose a folder..."), Outcome::PickFolder);
        page.config.shared_folder = Some("C:\\Users\\Me\\Documents".into());
        visit(&mut page, Control::ReadOnly);
        pick(&mut page, Control::SharedFolder, "Documents");
        assert_eq!(share_text(&page.config), "Documents, read only");
        // Choosing the same disc again changes nothing.
        pick(&mut page, Control::Disc, "linux.iso");
        let config = Config {
            start: Start::Fast,
            boot_order: vec![BootDevice::Network, BootDevice::Disc, BootDevice::Disk],
            cores: 1,
            memory_mb: 4096,
            has_disk: true,
            disk_gb: 40,
            disk_type: DiskType::Sata,
            graphics: Graphics::Basic,
            screen: (1920, 1080),
            custom: false,
            follow_window: false,
            stretch: true,
            grab_keys: true,
            share_clipboard: true,
            shared_folder: Some("C:\\Users\\Me\\Documents".into()),
            shared_read_only: true,
            nested: true,
            tpm: true,
            secure_boot: true,
            at_start: AtStart::Window,
            disc: Some("C:\\a\\linux.iso".into()),
            adapters: [
                Adapter {
                    connection: Connection::Bridged,
                    card: NetworkCard::Intel82574,
                    bridge_to: Some("Ethernet 2".into()),
                },
                Adapter::NONE,
                Adapter { connection: Connection::Unplugged, ..Adapter::NONE },
                Adapter::NONE,
            ],
            sound: SoundCard::Off,
            usb: Some(UsbVersion::Usb1),
            usb_device: None,
            gpu: true,
            opengl: true,
            newer_vmware: SvgaLevel::default(),
        };
        assert_eq!(page.config, config);
        pick(&mut page, Control::Disc, "No disc");
        assert_eq!(page.config.disc, None);
        pick(&mut page, Control::Disc, "old.iso");
        assert_eq!(page.config.disc, Some("C:\\a\\old.iso".into()));
        let lines = ["No disc", "old.iso", "linux.iso", "Choose a file..."].map(String::from);
        assert_eq!(page.lines(Control::Disc), (lines.to_vec(), 1));
        assert_eq!(click(&mut page, Control::Ok), Outcome::Save);
        assert_eq!(click(&mut page, Control::Cancel), Outcome::Close);
    }

    #[test]
    fn one_choice_fits_everything_to_windows() {
        let mut page = page();
        assert_eq!(page.lines(Control::Guest), (["Linux", "Windows", "Windows XP", "Custom"].map(String::from).to_vec(), 0));
        pick(&mut page, Control::Guest, "Windows");
        let config = &page.config;
        assert_eq!((config.start, config.disk_type), (Start::Firmware, DiskType::Sata));
        assert_eq!((config.graphics, config.sound), (Graphics::Basic, SoundCard::Usb));
        assert_eq!((config.memory_mb, config.disk_gb), (4096, 60));
        assert_eq!(page.guest(), Guest::Windows);
        assert!(page.is_enabled(Control::Follow));
        for control in [Control::Gpu, Control::OpenGl] {
            assert!(!page.is_enabled(control), "{control:?}");
        }
        // The other Intel card is fine too, but the fast start is only for Linux.
        pick(&mut page, Control::NetworkCard, "Intel 82540EM (older)");
        assert_eq!(page.guest(), Guest::Windows);
        pick(&mut page, Control::Graphics, "VMware (new)");
        assert_eq!(page.guest(), Guest::Windows);
        pick(&mut page, Control::Start, "Fast start");
        assert_eq!(page.guest(), Guest::Custom);
        pick(&mut page, Control::Guest, "Linux");
        assert_eq!((page.guest(), page.config.start), (Guest::Linux, Start::Automatic));

        pick(&mut page, Control::Guest, "Windows XP");
        let config = &page.config;
        assert_eq!((config.start, config.disk_type), (Start::Bios, DiskType::Ide));
        assert_eq!((config.graphics, config.sound), (Graphics::Basic, SoundCard::Usb));
        assert_eq!(page.guest(), Guest::WindowsXp);
        assert!(!page.is_enabled(Control::OpenGl) && !page.is_enabled(Control::Tpm));
        assert!(!page.is_enabled(Control::SecureBoot));
        assert_eq!(page.config.graphics, Graphics::Basic);
        assert_eq!(page.lines(Control::DiskType).0, ["Virtio (fastest)", "SATA", "IDE (older)"]);
        pick(&mut page, Control::DiskType, "Virtio (fastest)");
        assert_eq!(page.guest(), Guest::Custom); // XP has no driver for it.
        pick(&mut page, Control::DiskType, "IDE (older)");
        assert_eq!(page.config.adapters[0].card, NetworkCard::Pcnet);
        pick(&mut page, Control::Usb, "USB 3.0");
        assert_eq!(page.guest(), Guest::Custom); // XP has no driver for it.
        pick(&mut page, Control::Usb, "USB 1.1 (older)");
        pick(&mut page, Control::Sound, "Sound Blaster 16 (oldest)");
        assert_eq!(page.guest(), Guest::WindowsXp);
        // The firmware knows no IDE disks and no Sound Blaster.
        pick(&mut page, Control::Start, "Firmware");
        assert_eq!(page.config.disk_type, DiskType::Sata);
        assert_eq!(page.config.sound, SoundCard::Usb);
        assert!(!page.lines(Control::Sound).0.iter().any(|line| line.contains("Blaster")));
        assert_eq!(page.guest(), Guest::Custom);
        pick(&mut page, Control::NetworkCard, "Intel 82574L");
        assert_eq!(page.guest(), Guest::Windows);
    }

    #[test]
    fn a_custom_machine_keeps_its_devices() {
        let mut page = page();
        pick(&mut page, Control::Guest, "Custom");
        assert_eq!(page.config, Config { custom: true, ..Config::default() });
        // It stays custom, even with the devices for Linux.
        assert_eq!(page.guest(), Guest::Custom);
        pick(&mut page, Control::Guest, "Linux");
        assert_eq!(page.config, Config::default());
    }

    #[test]
    fn opengl_needs_3d_and_3d_needs_the_renderer() {
        let mut page = page();
        visit(&mut page, Control::OpenGl);
        assert!(!page.config.opengl);
        visit(&mut page, Control::Gpu);
        visit(&mut page, Control::OpenGl);
        assert!(page.config.opengl);
        // Turning 3D off and on again does not bring it back.
        visit(&mut page, Control::Gpu);
        visit(&mut page, Control::Gpu);
        assert!(page.config.gpu && !page.config.opengl);
        // The firmware cannot pass it on.
        visit(&mut page, Control::OpenGl);
        pick(&mut page, Control::Start, "Firmware");
        assert_eq!(page.is_on(Control::OpenGl), Some(false));
        assert!(!page.is_enabled(Control::OpenGl));
        // Without the renderer it can only be turned off.
        page.has_renderer = false;
        visit(&mut page, Control::Gpu);
        visit(&mut page, Control::Gpu);
        assert!(!page.config.gpu);
    }

    #[test]
    fn bridges_need_their_driver() {
        let mut page = page();
        visit(&mut page, Control::BridgeTo); // Only for bridges
        assert_eq!(page.open, None);
        page.can_bridge = false;
        assert_eq!(page.lines(Control::Network).0, ["Off", "Not connected", "Shared with Windows"]);
        // One that is chosen already stays visible.
        page.config.adapters[0].connection = Connection::Bridged;
        page.config.adapters[0].bridge_to = Some("Gone".into());
        assert_eq!(page.lines(Control::Network).1, 3);
        let (lines, selected) = page.lines(Control::BridgeTo);
        assert_eq!(lines[selected], "Gone");
    }

    #[test]
    fn a_disk_can_be_taken_out_put_back_and_enlarged() {
        let mut page = page();
        pick(&mut page, Control::Disk, "No disk");
        assert!(!page.config.has_disk && !page.is_enabled(Control::DiskType));
        page.disk = Some((40 << 30, 3 << 30));
        page.config.disk_gb = 40;
        let (lines, selected) = page.lines(Control::Disk);
        assert_eq!((lines[1].as_str(), selected), ("40 GB, 3.0 GB used", 0));
        assert!(lines.contains(&"Enlarge to 60 GB".into()) && lines.len() == 5);
        pick(&mut page, Control::Disk, "Enlarge to 60 GB");
        assert_eq!((page.config.has_disk, page.config.disk_gb), (true, 60));
        // Taking it out does not enlarge it.
        pick(&mut page, Control::Disk, "No disk");
        assert_eq!((page.config.has_disk, page.config.disk_gb), (false, 40));
        pick(&mut page, Control::Disk, "40 GB, 3.0 GB used");
        assert!(page.config.has_disk);
    }

    #[test]
    fn a_running_machine_stays_as_it_is() {
        let mut page = page();
        page.running = true;
        let changes = [Control::Disc, Control::Adapter, Control::Network, Control::SharedFolder];
        for (_, control, ..) in CARDS.into_iter().filter(|card| !changes.contains(&card.1)) {
            visit(&mut page, control);
            assert_eq!((page.open, &page.config), (None, &Config::default()));
        }
        assert_eq!(click(&mut page, Control::Ok), Outcome::Save);
        // The disc can be changed, or taken out with its button.
        pick(&mut page, Control::Disc, "linux.iso");
        assert!(page.config.disc.is_some());
        click(&mut page, Control::Eject);
        assert_eq!(page.config, Config::default());
        assert!(!page.is_enabled(Control::Eject));
        let old = page.config.clone();
        page.config.shared_folder = Some("D:\\".into());
        visit(&mut page, Control::ReadOnly);
        assert!(page.config.shared_read_only && can_change_now(&old, &page.config));
        pick(&mut page, Control::SharedFolder, "No folder");
        assert_eq!(page.config.share(), None);
    }

    #[test]
    fn a_running_machine_can_change_its_network() {
        let mut page = page();
        page.running = true;
        let old = page.config.clone();
        // It can be unplugged, but not taken out.
        let lines = ["Not connected", "Shared with Windows", "Bridged"].map(String::from);
        assert_eq!(page.lines(Control::Network), (lines.to_vec(), 1));
        pick(&mut page, Control::Network, "Bridged");
        pick(&mut page, Control::BridgeTo, "Ethernet 2");
        assert!(page.config != old && can_change_now(&old, &page.config));
        pick(&mut page, Control::Adapter, "Adapter 2 (off)");
        assert!(!page.is_enabled(Control::Network) && !page.is_enabled(Control::NetworkCard));
        for change in [
            |adapters: &mut [Adapter]| adapters[1].connection = Connection::Shared,
            |adapters: &mut [Adapter]| adapters[0].connection = Connection::Off,
            |adapters: &mut [Adapter]| adapters[0].card = NetworkCard::Intel82574,
        ] {
            let mut new = old.clone();
            change(&mut new.adapters);
            assert!(!can_change_now(&old, &new));
        }
    }

    #[test]
    fn everything_fits() {
        let mut page = page();
        page.host_memory_gb = 64;
        for (_, control, ..) in CARDS {
            visit(&mut page, control);
            let area = page.area(control);
            assert!(area.y > 0.0 && area.bottom() < FOOTER, "{control:?}: {area:?}");
            if let Some(list) = page.list_area() {
                assert!(list.y >= 8.0 && list.bottom() <= HEIGHT, "{control:?}: {list:?}");
            }
            page.open = None;
        }
    }

    #[test]
    fn the_keyboard_reaches_everything() {
        let mut page = page();
        page.press_key(VK_TAB, false); // Only shows the focus.
        page.press_key(VK_DOWN, false);
        page.press_key(VK_RETURN, false);
        assert_eq!(page.section, Section::System);
        for _ in 0..6 {
            page.press_key(VK_TAB, false);
        }
        assert_eq!(page.focus, Control::Memory);
        for key in [VK_RETURN, VK_DOWN, VK_RETURN] {
            page.press_key(key, false);
        }
        assert_eq!(page.config.memory_mb, 3072);
        for _ in 0..8 {
            page.press_key(VK_TAB, false);
        }
        assert_eq!(page.press_key(VK_RETURN, false), Outcome::Save);
        page.press_key(VK_TAB, true);
        page.press_key(VK_RETURN, false);
        assert_eq!(page.press_key(VK_ESCAPE, false), Outcome::Nothing); // Closes the list only.
        assert_eq!(page.press_key(VK_ESCAPE, false), Outcome::Close);
    }
}
