//! Virtual machines for other systems than Android. Each one is a folder in `images/machines` with
//! its disk and a file with its settings.
//!
//! They run Linux, from a disc image or from their own disk; see `linux_boot`.

use crate::androids;
use crate::controls;
use crate::disk_image;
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
const NO_SYSTEM: &str = "There is no system on the disk yet. Choose the disc image (ISO) of a Linux, \
                         and install it from there.";
const MB: usize = 1 << 20;
const GB: u64 = 1 << 30;

pub const MEMORY_SIZES: [u32; 7] = [512, 1024, 2048, 3072, 4096, 6144, 8192];
pub const DISK_SIZES: [u32; 7] = [5, 10, 20, 40, 60, 100, 200];
pub const SCREENS: [(u32, u32); 5] =
    [(1024, 768), (1280, 720), (1280, 800), (1600, 900), (1920, 1080)];

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub cores: u32,
    pub memory_mb: u32,
    /// How large the disk is made at the first start
    pub disk_gb: u32,
    pub screen: (u32, u32),
    /// The image of the CD or DVD in the drive
    pub disc: Option<PathBuf>,
    pub network: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cores: 2,
            memory_mb: 2048,
            disk_gb: 20,
            screen: (1280, 800),
            disc: None,
            network: true,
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
                "disc" => config.disc = (!value.is_empty()).then(|| value.into()),
                "network" => config.network = value != "off",
                _ => {}
            }
        }
        config
    }

    fn to_text(&self) -> String {
        let Self { cores, memory_mb, disk_gb, screen: (width, height), disc, network } = self;
        let disc = disc.as_ref().map(|disc| disc.display().to_string()).unwrap_or_default();
        let network = if *network { "on" } else { "off" };
        format!(
            "cores = {cores}\nmemory_mb = {memory_mb}\ndisk_gb = {disk_gb}\n\
             screen = {width}x{height}\ndisc = {disc}\nnetwork = {network}\n"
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

/// Adds a machine that nobody has started yet.
pub fn create(home: &Path, name: &str) -> io::Result<PathBuf> {
    let folder = androids::create_folder(home)?;
    Config::default().save(&folder)?;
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
    let _lock = androids::lock_soon(folder).map_err(|_| "It is already running.")?;
    let mut config = Config::load(folder);
    let disk = folder.join(androids::DISK);
    let start_from = |image: &Path| {
        linux_boot::find(image).map_err(|e| format!("{} cannot be read: {e}", image.display()))
    };
    let linux = match &config.disc {
        Some(disc) => start_from(disc)?.ok_or(
            "There is no Linux on the disc that AetherVM can start. Windows and other systems \
             do not work yet.",
        )?,
        None if !disk.exists() => return Err(NO_SYSTEM.into()),
        None => start_from(&disk)?.ok_or(NO_SYSTEM)?,
    };
    let has_system = |disk: &Path| linux_boot::find(disk).is_ok_and(|linux| linux.is_some());
    let was_installed = has_system(&disk);
    // Only now, as its size is final.
    if !disk.exists() {
        disk_image::create_blank(&disk, config.disk_gb as u64 * GB)?;
    }

    let mut vm = VirtualMachine::new(config.memory_mb as usize * MB, config.cores)?;
    crate::attach_disk(&mut vm, &disk, false)?;
    if let Some(disc) = &config.disc {
        crate::attach_disk(&mut vm, disc, true)?;
    }
    let screen = Screen::open(config.screen, folder.into())?;
    let input = screen.input();
    vm.attach_display(Box::new(screen));
    input.connect(vm.attach_keyboard(), vm.attach_mouse());
    vm.attach_rng();
    if config.network {
        vm.attach_network_card(true)?;
    }
    if let Err(e) = vm.attach_sound_card() {
        eprintln!("[AetherVM] No sound: {e}");
    }
    let Linux { kernel, initrd, options } = linux;
    println!("[AetherVM] Linux options: {options}");
    let start = load_linux_bzimage(&vm.memory, &kernel, initrd.as_deref(), &options)?;
    drop((kernel, initrd));
    vm.init_long_mode(start.entry_rip, 0x80000, start.boot_params_rsi)?;
    match vm.boot()? {
        Exit::PowerOff => {}
        Exit::Reboot => {
            // The disc has installed a system, so its work is done.
            if config.disc.is_some() && !was_installed && has_system(&disk) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_saving() {
        let config = Config {
            cores: 3,
            memory_mb: 4096,
            disk_gb: 40,
            screen: (1920, 1080),
            disc: Some("C:\\My discs\\a=b.iso".into()),
            network: false,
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
        let first = create(&home, "Alpine").unwrap();
        create(&home, "Debian").unwrap();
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
