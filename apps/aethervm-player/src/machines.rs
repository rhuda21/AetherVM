//! Virtual machines for other systems than Android. Each one is a folder in `images/machines` with
//! its disk and a file with its settings.
//!
//! They run Linux, from a disc image or from their own disk; see `linux_boot`. Other systems, and
//! Linux where that does not find it, start with firmware like on a real PC.

use crate::androids;
use crate::controls;
use crate::disk_image;
use crate::gpu;
use crate::linux_boot::{self, Linux};
use crate::machine_screen::Screen;
use crate::manager::start_with_output;
use aethervm_core::boot::load_linux_bzimage;
use aethervm_core::{Exit, VirtualMachine};
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

const MACHINES_FOLDER: &str = "machines";
pub const CONFIG_FILE: &str = "machine.txt";
/// What the machine writes to its serial port, and what AetherVM has to say about it
pub const LOG_FILE: &str = "log.txt";
/// The firmware: its program, and the settings it has in a new machine
const FIRMWARE_FOLDER: &str = "firmware";
const FIRMWARE_CODE: &str = "OVMF_CODE_4M.fd";
const FIRMWARE_SETTINGS: &str = "OVMF_VARS_4M.fd";
/// The settings of a machine's own firmware
const OWN_FIRMWARE_SETTINGS: &str = "firmware settings.fd";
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
}

impl Start {
    const NAMES: [(Self, &str); 3] =
        [(Self::Automatic, "automatic"), (Self::Fast, "fast"), (Self::Firmware, "firmware")];
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub start: Start,
    pub cores: u32,
    pub memory_mb: u32,
    /// How large the disk is made at the first start
    pub disk_gb: u32,
    /// The size of the screen when it starts
    pub screen: (u32, u32),
    /// Whether the screen gets the size of the window when the user changes that
    pub follow_window: bool,
    /// The image of the CD or DVD in the drive
    pub disc: Option<PathBuf>,
    pub network: bool,
    /// Whether Linux may draw on this computer's graphics card
    pub gpu: bool,
    /// Whether OpenGL and the desktop use the graphics card too, not only Vulkan. It needs `gpu`,
    /// and Mesa 25.2 or newer in Linux: with an older one the desktop stays black.
    pub opengl: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            start: Start::Automatic,
            cores: 2,
            memory_mb: 2048,
            disk_gb: 20,
            screen: (1280, 800),
            follow_window: true,
            disc: None,
            network: true,
            gpu: false,
            opengl: false,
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
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim() {
                "start" => {
                    let known = Start::NAMES.iter().find(|known| known.1 == value);
                    config.start = known.map_or(config.start, |known| known.0);
                }
                "cores" => {
                    set(&mut config.cores, value, |n| (1..=VirtualMachine::MAX_CPUS).contains(n));
                }
                "memory_mb" => {
                    let most = (VirtualMachine::MAX_RAM / MB) as u32;
                    set(&mut config.memory_mb, value, |n| (256..=most).contains(n));
                }
                "disk_gb" => set(&mut config.disk_gb, value, |n| (1..=2000).contains(n)),
                "screen" => {
                    let size = value.split_once('x');
                    let size = size.and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
                    let fits = |n: u32| (320..=4096).contains(&n);
                    if let Some((width, height)) = size.filter(|&(w, h)| fits(w) && fits(h)) {
                        config.screen = (width, height);
                    }
                }
                "follow_window" => config.follow_window = value != "off",
                "disc" => config.disc = (!value.is_empty()).then(|| value.into()),
                "network" => config.network = value != "off",
                "gpu" => config.gpu = value == "on",
                "opengl" => config.opengl = value == "on",
                _ => {}
            }
        }
        config
    }

    fn to_text(&self) -> String {
        let Self { cores, memory_mb, disk_gb, disc, .. } = self;
        let (width, height) = self.screen;
        let start = Start::NAMES.iter().find(|known| known.0 == self.start).unwrap().1;
        let disc = disc.as_ref().map(|disc| disc.display().to_string()).unwrap_or_default();
        let switches = [self.follow_window, self.network, self.gpu, self.opengl];
        let [follow, network, gpu, opengl] = switches.map(|on| if on { "on" } else { "off" });
        format!(
            "start = {start}\ncores = {cores}\nmemory_mb = {memory_mb}\ndisk_gb = {disk_gb}\n\
             screen = {width}x{height}\nfollow_window = {follow}\ndisc = {disc}\n\
             network = {network}\ngpu = {gpu}\nopengl = {opengl}\n"
        )
    }
}

/// The folder with all machines. It may not exist yet.
pub fn home() -> PathBuf {
    let places: Vec<_> = [env::current_exe(), env::current_dir()].into_iter().flatten().collect();
    let images = places
        .iter()
        .flat_map(|place| place.ancestors())
        .map(|dir| dir.join("images"))
        .find(|dir| dir.is_dir());
    let beside_program = || places[0].with_file_name("images");
    images.unwrap_or_else(beside_program).join(MACHINES_FOLDER)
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
    let disk = folder.join(androids::DISK).metadata().ok()?;
    Some((disk.len(), androids::size(folder)))
}

/// Adds a machine that nobody has started yet.
pub fn create(home: &Path, name: &str, config: &Config) -> io::Result<PathBuf> {
    let folder = androids::create_folder(home)?;
    config.save(&folder)?;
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
    let mut config = Config::load(folder);
    let disk = folder.join(androids::DISK);
    let start_from = |image: &Path| {
        linux_boot::find(image).map_err(|e| format!("{} cannot be read: {e}", image.display()))
    };
    let linux = match &config.disc {
        _ if config.start == Start::Firmware => None,
        Some(disc) => start_from(disc)?,
        None if !disk.exists() => return Err(NO_SYSTEM.into()),
        None => start_from(&disk)?,
    };
    if linux.is_none() && config.start == Start::Fast {
        let missing = "There is no Linux that AetherVM can start by itself. In the settings, under \
                       System, let the machine start with firmware.";
        return Err(missing.into());
    }
    let was_installed = linux_boot::has_system(&disk);
    // Only now, as its size is final.
    if !disk.exists() {
        disk_image::create_blank(&disk, config.disk_gb as u64 * GB)?;
    }

    let mut vm = VirtualMachine::new(config.memory_mb as usize * MB, config.cores)?;
    let has_firmware = linux.is_none();
    if has_firmware {
        install_firmware(&mut vm, folder)?;
    }
    crate::attach_disk(&mut vm, &disk, false)?;
    let mut tray = None;
    if has_firmware {
        let drive = vm.attach_disc_drive(config.disc.as_deref());
        let name = || config.disc.clone().unwrap_or_default();
        tray = Some(drive.map_err(|e| format!("{} cannot be read: {e}", name().display()))?);
    } else if let Some(disc) = &config.disc {
        crate::attach_disk(&mut vm, disc, true)?;
    }
    let screen = Screen::open(config.screen, config.follow_window, folder.into(), tray)?;
    let input = screen.input();
    let has_gpu = attach_screen(&mut vm, screen, config.gpu, folder);
    input.connect(vm.attach_keyboard(), vm.attach_mouse());
    vm.attach_rng();
    if config.network {
        vm.attach_network_card(true)?;
    }
    if let Err(e) = vm.attach_sound_card() {
        eprintln!("[AetherVM] No sound: {e}");
    }
    if let Some(linux) = linux {
        load_linux(&vm, linux, config.opengl, has_gpu)?;
    }
    match vm.boot()? {
        Exit::PowerOff => {}
        Exit::Reboot => {
            // The user may have changed it meanwhile.
            config = Config::load(folder);
            // The disc has installed a system, so its work is done.
            if config.disc.is_some() && !was_installed && linux_boot::has_system(&disk) {
                config.disc = None;
                config.save(folder)?;
            }
            controls::start_again();
        }
        Exit::Failed => {
            let log = folder.join(LOG_FILE);
            return Err(format!("It stopped unexpectedly. See {}.", log.display()).into());
        }
    }
    // The window's thread would keep the program running.
    std::process::exit(0)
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

/// Lets the machine start with firmware, which finds the system by itself.
fn install_firmware(vm: &mut VirtualMachine, folder: &Path) -> Result<(), String> {
    let source = home().with_file_name(FIRMWARE_FOLDER);
    let fail = |e| format!("The firmware in {} cannot be used: {e}", source.display());
    let code = fs::read(source.join(FIRMWARE_CODE)).map_err(fail)?;
    let settings = folder.join(OWN_FIRMWARE_SETTINGS);
    if !settings.exists() {
        fs::copy(source.join(FIRMWARE_SETTINGS), &settings).map_err(fail)?;
    }
    println!("[AetherVM] Starting with firmware");
    vm.install_firmware(&code, &settings).map_err(fail)
}

/// Returns whether Linux can draw on the graphics card.
fn attach_screen(vm: &mut VirtualMachine, screen: Screen, gpu: bool, folder: &Path) -> bool {
    let renderer = if gpu { gpu::find_renderer() } else { None };
    let Some(renderer) = renderer else {
        if gpu {
            println!("[AetherVM] Drawing on the CPU: no Android SDK with the emulator was found.");
        }
        vm.attach_display(Box::new(screen));
        return false;
    };
    if let Err(e) = gpu::add_linux_layer(folder) {
        println!("[AetherVM] Linux programs may not reach the GPU: {e}");
    }
    match vm.attach_accelerated_display(Box::new(screen), &renderer) {
        Ok(()) => {
            println!("[AetherVM] Drawing on the GPU with {}", renderer.display());
            true
        }
        Err((screen, e)) => {
            println!("[AetherVM] Drawing on the CPU: cannot use {}: {e}", renderer.display());
            vm.attach_display(screen);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_saving() {
        let config = Config {
            start: Start::Firmware,
            cores: 3,
            memory_mb: 4096,
            disk_gb: 40,
            screen: (1920, 1080),
            follow_window: false,
            disc: Some("C:\\My discs\\a=b.iso".into()),
            network: false,
            gpu: true,
            opengl: true,
        };
        assert_eq!(Config::parse(&config.to_text()), config);
        assert_eq!(Config::parse(&Config::default().to_text()), Config::default());
        let wrong = "cores = 0\nmemory_mb = 999999\nscreen = 5x5\ndisk_gb = x\nnonsense";
        assert_eq!(Config::parse(wrong), Config::default());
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
