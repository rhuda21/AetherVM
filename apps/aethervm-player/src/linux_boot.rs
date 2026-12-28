//! Finds the Linux to start on a disc or disk.
//!
//! There is no BIOS that could run the boot loader there. This reads the boot loader's menu instead,
//! and loads what its first choice says.

use crate::ext4::Ext4;
use crate::iso9660::Iso;
use crate::volume::{self, Source, Volume};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

/// Menus of Syslinux and its relatives
const SYSLINUX_FILES: [&str; 9] = [
    "/boot/syslinux/syslinux.cfg",
    "/boot/extlinux.conf",
    "/extlinux.conf",
    "/boot/extlinux/extlinux.conf",
    "/extlinux/extlinux.conf",
    "/isolinux/isolinux.cfg",
    "/boot/isolinux/isolinux.cfg",
    "/syslinux/syslinux.cfg",
    "/syslinux.cfg",
];
/// Directories with a file for each choice, as Fedora has them
const ENTRY_FOLDERS: [&str; 2] = ["/loader/entries", "/boot/loader/entries"];
const GRUB_FILES: [&str; 5] = [
    "/boot/grub/grub.cfg",
    "/grub/grub.cfg",
    "/boot/grub2/grub.cfg",
    "/grub2/grub.cfg",
    "/EFI/BOOT/grub.cfg",
];
const DEEPEST_INCLUDE: u32 = 6;
/// How deep menus in unusual places may be
const DEEPEST_FOLDER: usize = 3;

/// What a boot menu says about one of its choices.
#[derive(Clone, Debug, Default, PartialEq)]
struct Choice {
    kernel: String,
    initrds: Vec<String>,
    options: String,
}

/// A Linux that is ready to be loaded.
pub struct Linux {
    pub kernel: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub options: String,
}

/// Looks for a Linux on a disc or disk image.
pub fn find(image: &Path) -> io::Result<Option<Linux>> {
    let disk = open(image)?;
    if let Ok(iso) = Iso::open(disk.clone()) {
        return Ok(load_first(&iso));
    }
    let mut places = volume::partitions(&disk).into_iter();
    Ok(places.find_map(|start| {
        let source = Source { start, ..disk.clone() };
        load_first(&Ext4::open(source).ok()?)
    }))
}

/// Whether there is a system on a disk, which AetherVM or the firmware can start.
pub fn has_system(disk: &Path) -> bool {
    let has_boot_partition = || open(disk).is_ok_and(|disk| volume::has_boot_partition(&disk));
    find(disk).is_ok_and(|linux| linux.is_some()) || has_boot_partition()
}

fn open(image: &Path) -> io::Result<Source> {
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(image)?;
    Ok(Source { file: Arc::new(file), start: 0 })
}

/// Loads the first choice that is there and can be started.
fn load_first(volume: &dyn Volume) -> Option<Linux> {
    choices(volume).iter().find_map(|choice| load(volume, choice))
}

fn load(volume: &dyn Volume, choice: &Choice) -> Option<Linux> {
    let kernel = volume.read(&choice.kernel).ok()?;
    if kernel.get(0x202..0x206) != Some(b"HdrS") {
        return None; // A memory test, for example
    }
    let mut initrd = Vec::new();
    for path in &choice.initrds {
        initrd.extend(volume.read(path).ok()?);
        initrd.resize(initrd.len().next_multiple_of(4), 0);
    }
    let initrd = (!initrd.is_empty()).then_some(initrd);
    Some(Linux { kernel, initrd, options: options(&choice.options) })
}

/// Adapts the kernel's options to this machine, whose screen needs the driver that some turn off.
fn options(written: &str) -> String {
    let is_wanted = |word: &&str| {
        *word != "nomodeset" && !word.starts_with("vga=") && !word.starts_with("initrd=")
    };
    let words = written.split_whitespace().filter(is_wanted);
    ["console=tty0"].into_iter().chain(words).collect::<Vec<_>>().join(" ")
}

/// Everything the boot menus offer, the preferred one first.
fn choices(volume: &dyn Volume) -> Vec<Choice> {
    let mut choices = Vec::new();
    for folder in ENTRY_FOLDERS {
        let mut names = volume.list(folder).unwrap_or_default();
        names.retain(|name| name.ends_with(".conf"));
        // The newest version, and the rescue system last
        names.sort_by_key(|name| (!name.contains("rescue"), version(name)));
        for name in names.iter().rev() {
            if let Ok(text) = read_text(volume, &format!("{folder}/{name}")) {
                choices.extend(parse_entry(&text));
            }
        }
    }
    for file in SYSLINUX_FILES {
        let mut menu = Syslinux::default();
        menu.read(volume, file, 0);
        choices.extend(menu.choices());
    }
    for file in GRUB_FILES {
        choices.extend(Grub::read_menu(volume, file));
    }
    if choices.is_empty() {
        for file in find_menus(volume) {
            if file.ends_with("grub.cfg") {
                choices.extend(Grub::read_menu(volume, &file));
            } else {
                let mut menu = Syslinux::default();
                menu.read(volume, &file, 0);
                choices.extend(menu.choices());
            }
        }
    }
    choices
}

/// Looks for boot menus in all folders near the root, the nearest first.
fn find_menus(volume: &dyn Volume) -> Vec<String> {
    let names = ["syslinux.cfg", "isolinux.cfg", "extlinux.conf", "grub.cfg"];
    let mut found = Vec::new();
    let mut folders = vec![String::new()];
    for _ in 0..=DEEPEST_FOLDER {
        let mut deeper = Vec::new();
        for folder in &folders {
            // Fails for files
            for name in volume.list(&format!("{folder}/")).unwrap_or_default() {
                let path = format!("{folder}/{name}");
                if names.contains(&name.to_ascii_lowercase().as_str()) {
                    found.push(path);
                } else if !name.contains('.') {
                    deeper.push(path);
                }
            }
        }
        folders = deeper;
    }
    found
}

fn read_text(volume: &dyn Volume, path: &str) -> io::Result<String> {
    Ok(String::from_utf8_lossy(&volume.read(path)?).into_owned())
}

/// Splits a name so that 6.10 comes after 6.9.
fn version(name: &str) -> Vec<(u64, String)> {
    let parts = name.split_inclusive(|c: char| !c.is_ascii_digit());
    parts
        .map(|part| {
            let digits = part.trim_end_matches(|c: char| !c.is_ascii_digit());
            (digits.parse().unwrap_or(0), part[digits.len()..].into())
        })
        .collect()
}

/// Reads a file of the Boot Loader Specification.
fn parse_entry(text: &str) -> Option<Choice> {
    let mut choice = Choice::default();
    for line in text.lines() {
        let (key, value) = line.trim().split_once(char::is_whitespace).unwrap_or_default();
        let value = value.trim();
        match key {
            "linux" => choice.kernel = value.into(),
            "initrd" => {
                let paths = value.split_whitespace().filter(|path| !path.contains('$'));
                choice.initrds.extend(paths.map(String::from));
            }
            "options" => choice.options = without_variables(value),
            _ => {}
        }
    }
    (!choice.kernel.is_empty()).then_some(choice)
}

fn without_variables(options: &str) -> String {
    options.split_whitespace().filter(|word| !word.contains('$')).collect::<Vec<_>>().join(" ")
}

/// A menu of Syslinux, whose choices have labels.
#[derive(Default)]
struct Syslinux {
    default: Option<String>,
    labels: Vec<(String, Choice)>,
}

impl Syslinux {
    fn read(&mut self, volume: &dyn Volume, file: &str, depth: u32) {
        let Ok(text) = read_text(volume, file) else { return };
        let folder = file.rsplit_once('/').map_or("", |(folder, _)| folder);
        let absolute = |path: &str| {
            if path.starts_with('/') { path.into() } else { format!("{folder}/{path}") }
        };
        for line in text.lines() {
            let line = line.trim();
            let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let value = value.trim();
            let choice = self.labels.last_mut().map(|(_, choice)| choice);
            match (&key.to_ascii_lowercase()[..], choice) {
                ("default", _) => self.default = Some(value.into()),
                ("label", _) => self.labels.push((value.into(), Choice::default())),
                ("menu", _) => {
                    let mut words = value.split_whitespace();
                    let word = words.next().unwrap_or("").to_ascii_lowercase();
                    match (&word[..], words.next(), self.labels.last()) {
                        ("default", _, Some((label, _))) => self.default = Some(label.clone()),
                        ("include", Some(path), _) if depth < DEEPEST_INCLUDE => {
                            self.read(volume, &absolute(path), depth + 1);
                        }
                        _ => {}
                    }
                }
                ("include", _) if depth < DEEPEST_INCLUDE => {
                    self.read(volume, &absolute(value), depth + 1);
                }
                ("kernel" | "linux", Some(choice)) => choice.kernel = absolute(value),
                ("initrd", Some(choice)) => {
                    choice.initrds = value.split(',').map(absolute).collect();
                }
                ("append", Some(choice)) => {
                    let mut words = value.split_whitespace();
                    if let Some(paths) = words.find_map(|word| word.strip_prefix("initrd=")) {
                        choice.initrds = paths.split(',').map(absolute).collect();
                    }
                    choice.options = value.into();
                }
                _ => {}
            }
        }
    }

    fn choices(mut self) -> Vec<Choice> {
        let default = self.default.take().unwrap_or_default();
        // Keeps the order otherwise
        self.labels.sort_by_key(|(label, _)| *label != default);
        let choices = self.labels.into_iter().map(|(_, choice)| choice);
        choices.filter(|choice| !choice.kernel.is_empty()).collect()
    }
}

/// GRUB's menu. That is a script; this only follows its variables and the other files it uses.
#[derive(Default)]
struct Grub {
    variables: HashMap<String, String>,
    choices: Vec<Choice>,
}

impl Grub {
    fn read_menu(volume: &dyn Volume, file: &str) -> Vec<Choice> {
        let mut menu = Self::default();
        let folder = file.rsplit_once('/').map_or("", |(folder, _)| folder);
        menu.variables.insert("prefix".into(), folder.into());
        menu.read(volume, file, 0);
        menu.choices
    }

    fn read(&mut self, volume: &dyn Volume, file: &str, depth: u32) {
        let Ok(text) = read_text(volume, file) else { return };
        for line in text.lines() {
            let words = split_words(line, &self.variables);
            let Some((command, words)) = words.split_first() else { continue };
            match (&command[..], words) {
                ("set", [word, ..]) => {
                    if let Some((name, value)) = word.split_once('=') {
                        self.variables.insert(name.into(), value.into());
                    }
                }
                ("probe", words) if words.iter().any(|word| word == "--fs-uuid") => {
                    let name = words.iter().find_map(|word| word.strip_prefix("--set="));
                    if let (Some(name), Some(uuid)) = (name, volume.uuid()) {
                        self.variables.insert(name.into(), uuid);
                    }
                }
                ("source" | "." | "configfile", [file, ..]) if depth < DEEPEST_INCLUDE => {
                    self.read(volume, without_device(file), depth + 1);
                }
                ("linux" | "linuxefi" | "linux16", [kernel, options @ ..]) => {
                    let kernel = without_device(kernel).into();
                    let options = options.join(" ");
                    self.choices.push(Choice { kernel, options, ..Choice::default() });
                }
                ("initrd" | "initrdefi" | "initrd16", paths) => {
                    if let Some(choice) = self.choices.last_mut() {
                        let paths = paths.iter().map(|path| without_device(path).into());
                        choice.initrds = paths.collect();
                    }
                }
                _ => {}
            }
        }
    }
}

/// Removes GRUB's name for the disk, as in "(hd0,1)/vmlinuz".
fn without_device(path: &str) -> &str {
    match path.split_once(')') {
        Some((device, path)) if device.starts_with('(') => path,
        _ => path,
    }
}

/// Splits a line into words like a shell. Unknown variables are empty.
fn split_words(line: &str, variables: &HashMap<String, String>) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            '\\' if quote != Some('\'') => word.get_or_insert_default().extend(chars.next()),
            '$' if quote != Some('\'') => {
                let braces = chars.next_if_eq(&'{').is_some();
                let mut name = String::new();
                while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
                    name.push(c);
                }
                if braces {
                    chars.next_if_eq(&'}');
                }
                let value = variables.get(&name).map_or("", |value| value);
                if quote.is_some() {
                    word.get_or_insert_default().push_str(value);
                } else {
                    // Without quotes, the value may be several words.
                    for (i, part) in value.split(' ').enumerate() {
                        if i > 0 {
                            words.extend(word.take());
                        }
                        if !part.is_empty() {
                            word.get_or_insert_default().push_str(part);
                        }
                    }
                }
            }
            '#' if quote.is_none() && word.is_none() => break,
            c if c.is_whitespace() && quote.is_none() => words.extend(word.take()),
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Files(Vec<(&'static str, &'static str)>);

    impl Volume for Files {
        fn read(&self, path: &str) -> io::Result<Vec<u8>> {
            let found = self.0.iter().find(|file| file.0 == path);
            found.map(|file| file.1.into()).ok_or_else(|| volume::not_found(path))
        }

        fn list(&self, path: &str) -> io::Result<Vec<String>> {
            let path = format!("{}/", path.trim_end_matches('/'));
            let inside = |file: &str| Some(file.strip_prefix(&path)?.split('/').next()?.into());
            let mut names: Vec<_> = self.0.iter().filter_map(|file| inside(file.0)).collect();
            names.dedup();
            Ok(names)
        }

        fn uuid(&self) -> Option<String> {
            Some("12-34".into())
        }
    }

    fn choice(kernel: &str, initrds: &[&str], options: &str) -> Choice {
        let initrds = initrds.iter().map(|path| path.to_string()).collect();
        Choice { kernel: kernel.into(), initrds, options: options.into() }
    }

    #[test]
    fn syslinux_menus_are_read() {
        // Like Alpine's disc
        let files = Files(vec![(
            "/boot/syslinux/syslinux.cfg",
            "TIMEOUT 10\nDEFAULT lts\n\nLABEL mem\nKERNEL /boot/memtest\nLABEL lts\nMENU LABEL Linux lts\n\
             KERNEL /boot/vmlinuz-lts\nINITRD /boot/initramfs-lts\nAPPEND modules=loop quiet\n",
        )]);
        let lts = choice("/boot/vmlinuz-lts", &["/boot/initramfs-lts"], "modules=loop quiet");
        assert_eq!(choices(&files), [lts, choice("/boot/memtest", &[], "")]);

        // Like Debian's disc
        let files = Files(vec![
            ("/isolinux/isolinux.cfg", "path \ninclude menu.cfg\ndefault vesamenu.c32"),
            ("/isolinux/menu.cfg", "menu hshift 4\ninclude txt.cfg"),
            (
                "/isolinux/txt.cfg",
                "label install\n\tmenu default\n\tkernel /install.amd/vmlinuz\n\t\
                 append vga=788 initrd=/install.amd/initrd.gz --- quiet",
            ),
        ]);
        let found = &choices(&files)[0];
        assert_eq!(found.kernel, "/install.amd/vmlinuz");
        assert_eq!(found.initrds, ["/install.amd/initrd.gz"]);
        assert_eq!(options(&found.options), "console=tty0 --- quiet");
    }

    #[test]
    fn grub_menus_are_read() {
        // Like Ubuntu's disc and an installed Debian
        let text = "set timeout=5\nset extra=\"a=1 b=2\"\n# linux /no\n\
                    menuentry 'Try Ubuntu' {\n\tset gfxpayload=keep\n\
                    \tlinux\t($root)/casper/vmlinuz $vt_handoff $extra \"c=x y\" --- quiet\n\
                    \tinitrd\t/casper/ucode /casper/initrd\n}\n\
                    menuentry \"Old\" {\n  linux16 /old root=UUID=12-34 ro\n}\n";
        let ubuntu = choice(
            "/casper/vmlinuz",
            &["/casper/ucode", "/casper/initrd"],
            "a=1 b=2 c=x y --- quiet",
        );
        let files = Files(vec![("/boot/grub/grub.cfg", text)]);
        assert_eq!(choices(&files), [ubuntu, choice("/old", &[], "root=UUID=12-34 ro")]);
    }

    #[test]
    fn grub_menus_use_other_files() {
        // Like Slax's disc
        let files = Files(vec![
            (
                "/boot/grub/grub.cfg",
                "probe --set=id --fs-uuid ($root)\nsource ($root)$prefix/more.cfg\n\
                 configfile /boot/grub/grub.cfg",
            ),
            ("/boot/grub/more.cfg", "linux /vmlinuz id=$id"),
        ]);
        assert_eq!(choices(&files)[0], choice("/vmlinuz", &[], "id=12-34"));

        // Menus may be in unusual places.
        let files = Files(vec![("/slax/boot/grub.cfg", "linux /slax/boot/vmlinuz quiet")]);
        assert_eq!(choices(&files), [choice("/slax/boot/vmlinuz", &[], "quiet")]);
    }

    #[test]
    fn the_newest_entry_comes_first() {
        // Like an installed Fedora
        let files = Files(vec![
            ("/loader/entries/f-0-rescue.conf", "linux /rescue"),
            ("/loader/entries/f-6.9.1.conf", "linux /vmlinuz-6.9\n"),
            (
                "/loader/entries/f-6.10.0.conf",
                "title Fedora\nlinux /vmlinuz-6.10\ninitrd /initramfs $tuned_initrd\n\
                 options root=UUID=1 ro $tuned_params\n",
            ),
        ]);
        let kernels: Vec<_> = choices(&files).into_iter().map(|choice| choice.kernel).collect();
        assert_eq!(kernels, ["/vmlinuz-6.10", "/vmlinuz-6.9", "/rescue"]);
        assert_eq!(choices(&files)[0], choice("/vmlinuz-6.10", &["/initramfs"], "root=UUID=1 ro"));
    }
}
