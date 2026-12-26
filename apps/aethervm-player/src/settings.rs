//! What the user can choose about the virtual device, kept in a text file beside its disk.

use crate::phone::Phone;
use aethervm_core::VirtualMachine;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::UI::Shell::*;
use windows::core::GUID;

pub const FILE_NAME: &str = "settings.txt";

const MAX_MEMORY_GB: u32 = (VirtualMachine::MAX_RAM >> 30) as u32;
const SCREEN_LIMITS: std::ops::RangeInclusive<u32> = 320..=4096;
const DENSITY_LIMITS: std::ops::RangeInclusive<u32> = 100..=640;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub cores: u32,
    pub memory_gb: u32,
    /// Width and height
    pub screen: (u32, u32),
    /// Pixels per inch, which decides how large everything looks. `None` follows the screen.
    pub density: Option<u32>,
    pub use_gpu: bool,
    /// What Android reports itself as, if not as what it is.
    pub phone: Option<&'static Phone>,
    /// Whether keys and gamepads touch the screen where the user has put them.
    pub map_keys: bool,
    /// Whether text copied on one side can be pasted on the other.
    pub share_clipboard: bool,
    /// Where files from Android go, if not to the usual folder.
    pub files_folder: Option<PathBuf>,
    /// The same for screenshots
    pub screenshots_folder: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            // Leaves the host enough CPU time to stay responsive.
            cores: (host_threads() / 2).clamp(1, 4),
            memory_gb: 3,
            screen: (720, 1280),
            density: None,
            use_gpu: true,
            phone: None,
            map_keys: true,
            share_clipboard: true,
            files_folder: None,
            screenshots_folder: None,
        }
    }
}

impl Settings {
    /// Reads the settings. Whatever is missing or makes no sense gets its default.
    pub fn load(path: &Path) -> Self {
        Self::parse(&fs::read_to_string(path).unwrap_or_default())
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        // Never leaves half a file behind.
        let partial = path.with_extension("partial");
        fs::write(&partial, self.to_text())?;
        fs::rename(partial, path)
    }

    /// The density to use: the chosen one, or one that makes the screen as wide as a phone's.
    pub fn density(&self) -> u32 {
        const PHONE_WIDTH: u32 = 360;
        const BASE: u32 = 160;
        let shorter = self.screen.0.min(self.screen.1);
        let fitting = (shorter * BASE / PHONE_WIDTH).clamp(*DENSITY_LIMITS.start(), 640);
        self.density.unwrap_or(fitting)
    }

    pub fn files_folder(&self) -> PathBuf {
        self.files_folder.clone().unwrap_or_else(|| own_folder(&FOLDERID_Downloads))
    }

    pub fn screenshots_folder(&self) -> PathBuf {
        self.screenshots_folder.clone().unwrap_or_else(|| own_folder(&FOLDERID_Pictures))
    }

    /// Whether Android has to start again for a change from `other` to these settings.
    pub fn needs_restart(&self, other: &Self) -> bool {
        let essential = |settings: &Self| Self {
            map_keys: true,
            share_clipboard: true,
            files_folder: None,
            screenshots_folder: None,
            ..settings.clone()
        };
        essential(self) != essential(other)
    }

    fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let value = value.trim();
            let number = value.parse::<u32>().ok();
            match key.trim() {
                "cores" => {
                    let valid = number.filter(|n| (1..=VirtualMachine::MAX_CPUS).contains(n));
                    settings.cores = valid.unwrap_or(settings.cores);
                }
                "memory_gb" => {
                    let valid = number.filter(|n| (2..=MAX_MEMORY_GB).contains(n));
                    settings.memory_gb = valid.unwrap_or(settings.memory_gb);
                }
                "screen" => {
                    let size = value.split_once('x').and_then(|(width, height)| {
                        Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
                    });
                    let valid = size.filter(|(width, height)| {
                        SCREEN_LIMITS.contains(width) && SCREEN_LIMITS.contains(height)
                    });
                    settings.screen = valid.unwrap_or(settings.screen);
                }
                "density" => settings.density = number.filter(|n| DENSITY_LIMITS.contains(n)),
                "files_folder" | "screenshots_folder" => {
                    let folder = Some(PathBuf::from(value)).filter(|path| path.is_absolute());
                    if key.trim() == "files_folder" {
                        settings.files_folder = folder;
                    } else {
                        settings.screenshots_folder = folder;
                    }
                }
                "phone" => settings.phone = Phone::find(value),
                "key_mapping" => settings.map_keys = value != "off",
                "clipboard" => settings.share_clipboard = value != "off",
                "graphics" => settings.use_gpu = value != "cpu",
                _ => {}
            }
        }
        settings
    }

    fn to_text(&self) -> String {
        let (width, height) = self.screen;
        let density = self.density.map_or("auto".into(), |density| density.to_string());
        let graphics = if self.use_gpu { "gpu" } else { "cpu" };
        let [clipboard, map_keys] =
            [self.share_clipboard, self.map_keys].map(|on| if on { "on" } else { "off" });
        let phone = self.phone.map_or("standard", |phone| phone.name);
        let mut text = format!(
            "cores = {}\nmemory_gb = {}\nscreen = {width}x{height}\ndensity = {density}\n\
             graphics = {graphics}\nphone = {phone}\nclipboard = {clipboard}\n\
             key_mapping = {map_keys}\n",
            self.cores, self.memory_gb
        );
        let folders =
            [("files_folder", &self.files_folder), ("screenshots_folder", &self.screenshots_folder)];
        for (key, folder) in folders {
            if let Some(folder) = folder {
                text.push_str(&format!("{key} = {}\n", folder.display()));
            }
        }
        text
    }
}

fn memory_status() -> MEMORYSTATUSEX {
    let mut status =
        MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let _ = unsafe { GlobalMemoryStatusEx(&mut status) };
    status
}

/// The host's memory in GB.
pub fn host_memory() -> u32 {
    // A little is always missing.
    (memory_status().ullTotalPhys as f64 / (1u64 << 30) as f64).round() as u32
}

/// How much of the host's memory is free, in GB.
pub fn free_memory() -> f64 {
    memory_status().ullAvailPhys as f64 / (1u64 << 30) as f64
}

pub fn host_threads() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
}

/// AetherVM's folder in one of the user's own folders.
fn own_folder(parent: &GUID) -> PathBuf {
    let parent = unsafe {
        SHGetKnownFolderPath(parent, KF_FLAG_DEFAULT, None).ok().and_then(|path| {
            let folder = path.to_string().ok();
            CoTaskMemFree(Some(path.0.cast()));
            folder
        })
    };
    PathBuf::from(parent.unwrap_or_else(|| "C:\\".into())).join("AetherVM")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_settings_come_back() {
        let settings = Settings {
            cores: 2,
            memory_gb: 6,
            screen: (1920, 1080),
            density: Some(240),
            use_gpu: false,
            phone: Phone::find("Pixel 9 Pro"),
            map_keys: false,
            share_clipboard: false,
            files_folder: Some("D:\\a = b".into()),
            screenshots_folder: Some("D:\\c".into()),
        };
        assert_eq!(Settings::parse(&settings.to_text()), settings);
        let settings = Settings::default();
        assert_eq!(Settings::parse(&settings.to_text()), settings);
    }

    #[test]
    fn nonsense_is_ignored() {
        let text = "cores = 0\nmemory_gb=99\nscreen = 5x9\ndensity = -1\nphone = 3310\nhello\nwhat = ever\n";
        assert_eq!(Settings::parse(text), Settings::default());
    }

    #[test]
    fn density_follows_the_screen() {
        let density = |screen| Settings { screen, ..Settings::default() }.density();
        assert_eq!(density((720, 1280)), 320);
        assert_eq!(density((1920, 1080)), 480);
    }
}
