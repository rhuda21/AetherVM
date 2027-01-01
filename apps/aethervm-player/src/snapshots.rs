//! Snapshots of Androids and other machines that are shut down.
//!
//! Taking one freezes the disk's file, which moves to the folder with the layers, and the disk goes
//! on in a new file that only has what changes from then on. So nothing is copied. Each snapshot
//! has a folder with its settings and the number of the layer it is about.

use crate::androids::{self, DISK};
use crate::dialog::{self, Dialog, Kind};
use crate::machines;
use crate::settings;
use aethervm_core::disk::{self, LAYERS_FOLDER, layer_path};
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use windows::Win32::Foundation::HWND;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::core::PCWSTR;

const FOLDER: &str = "snapshots";
/// Has the number of the layer that a snapshot is about
const LAYER_FILE: &str = "layer.txt";
/// The disk's next file, before it takes its place
const NEXT_DISK: &str = "disk.next";
/// What belongs to the disk. Key maps are not taken back.
const FILES: [&str; 5] = [
    settings::FILE_NAME,
    "sent files.txt",
    machines::CONFIG_FILE,
    machines::OWN_FIRMWARE_SETTINGS,
    machines::OWN_TPM,
];
/// Windows itself needs some space.
const SPARE_SPACE: u64 = 1 << 30;

pub struct Snapshot {
    pub folder: PathBuf,
    pub name: String,
}

impl Snapshot {
    fn layer(&self) -> io::Result<u32> {
        let number = fs::read_to_string(self.folder.join(LAYER_FILE))?;
        number.trim().parse().map_err(|_| io::Error::other("the snapshot is damaged"))
    }
}

/// The snapshots in the folder of a machine, the newest first.
pub fn list(machine: &Path) -> Vec<Snapshot> {
    let time = |folder: &Path| {
        let name = fs::metadata(folder.join(androids::NAME_FILE));
        name.and_then(|name| name.modified()).unwrap_or(SystemTime::UNIX_EPOCH)
    };
    let mut found = androids::list_folders(&machine.join(FOLDER));
    found.retain(|(folder, _)| folder.join(LAYER_FILE).exists());
    found.sort_by_key(|(folder, _)| std::cmp::Reverse(time(folder)));
    found.into_iter().map(|(folder, name)| Snapshot { folder, name }).collect()
}

/// Finishes the change to a new disk file if it was cut off. To be called by whoever has just
/// locked the machine.
pub fn repair(machine: &Path) -> io::Result<()> {
    let (disk, next) = (machine.join(DISK), machine.join(NEXT_DISK));
    match (disk.exists(), next.exists()) {
        (false, true) => fs::rename(next, disk),
        (true, true) => fs::remove_file(next), // It was not needed yet.
        _ => Ok(()),
    }
}

/// Takes one of a machine that does not run.
pub fn take(machine: &Path) -> io::Result<()> {
    let _lock = androids::lock(machine)?;
    let disk = machine.join(DISK);
    if !disk.exists() {
        return Err(io::Error::other("it has no disk yet"));
    }
    let parent = machine.join(FOLDER);
    androids::remove_unfinished_in(&parent);
    let folder = androids::create_folder(&parent)?;
    let result = androids::lock(&folder).and_then(|_lock| {
        for file in FILES.into_iter().filter(|file| machine.join(file).exists()) {
            fs::copy(machine.join(file), folder.join(file))?;
        }
        let number = layers(machine)?.into_iter().max().unwrap_or(0) + 1;
        fs::write(folder.join(LAYER_FILE), number.to_string())?;
        fs::create_dir_all(machine.join(LAYERS_FOLDER))?;
        let next = machine.join(NEXT_DISK);
        disk::create_layer(&next, number, disk::size(&disk)?)?;
        // If this is cut off between the two, `repair` does the rest.
        fs::rename(&disk, layer_path(&disk, number))?;
        fs::rename(&next, &disk)?;
        // Only now is it in the list.
        let t = unsafe { GetLocalTime() };
        let name = format!(
            "{}-{:02}-{:02}, {:02}:{:02}:{:02}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        );
        androids::rename(&folder, &name)
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&folder);
    }
    result
}

/// Makes a machine that does not run as it was.
pub fn go_back(machine: &Path, snapshot: &Snapshot) -> io::Result<()> {
    let _lock = androids::lock(machine)?;
    let disk = machine.join(DISK);
    let number = snapshot.layer()?;
    let next = machine.join(NEXT_DISK);
    disk::create_layer(&next, number, disk::size(&layer_path(&disk, number))?)?;
    fs::rename(&next, &disk)?;
    for file in FILES {
        if snapshot.folder.join(file).exists() {
            fs::copy(snapshot.folder.join(file), machine.join(file))?;
        } else if machine.join(file).exists() {
            fs::remove_file(machine.join(file))?;
        }
    }
    Ok(())
}

/// Joins the layers of a machine that does not run where nobody can go back to them any more.
/// `progress` is as for a copy. Everything stays as it is if this is cut off.
pub fn tidy(machine: &Path, mut progress: impl FnMut(f32) -> bool) -> io::Result<()> {
    let _lock = androids::lock(machine)?;
    let disk = machine.join(DISK);
    if !disk.exists() {
        return Ok(()); // Perhaps the user has put it elsewhere, so the layers may be needed.
    }
    let used: Vec<u32> = list(machine).iter().map(Snapshot::layer).collect::<Result<_, _>>()?;
    loop {
        let layers = layers(machine)?;
        let mut files: Vec<_> = layers.iter().map(|&number| layer_path(&disk, number)).collect();
        files.push(disk.clone());
        let mut above = Vec::new();
        for file in files {
            if let Some(below) = disk::below(&file)? {
                above.push((below, file));
            }
        }
        let is_above = |number: u32| above.iter().filter(move |(below, _)| *below == number);
        let unused = layers.into_iter().filter(|number| !used.contains(number));
        // Several above one is the case after going back. All of them need it.
        let Some(number) = unused.into_iter().find(|&number| is_above(number).count() < 2) else {
            return Ok(());
        };
        let next = is_above(number).next();
        match next {
            None => fs::remove_file(layer_path(&disk, number))?,
            Some((_, file)) => {
                check_space(machine, androids::file_size(file))?;
                disk::merge(file, &disk, number, &mut progress)?;
            }
        }
    }
}

/// The numbers of the frozen layers
fn layers(machine: &Path) -> io::Result<Vec<u32>> {
    let folder = machine.join(LAYERS_FOLDER);
    if !folder.exists() {
        return Ok(Vec::new());
    }
    let mut numbers = Vec::new();
    for entry in fs::read_dir(folder)? {
        let name = entry?.file_name();
        numbers.extend(name.to_str().and_then(|name| name.strip_suffix(".img")?.parse::<u32>().ok()));
    }
    Ok(numbers)
}

pub fn check_space(folder: &Path, needed: u64) -> io::Result<()> {
    let path: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(path.as_ptr()), Some(&mut free), None, None)? };
    let needed = needed + SPARE_SPACE;
    if free < needed {
        let [needed, free] = [needed, free].map(size_text);
        let text = format!("that needs {needed} of free space, but there is only {free}");
        return Err(io::Error::other(text));
    }
    Ok(())
}

fn size_text(bytes: u64) -> String {
    match bytes as f64 / (1u64 << 30) as f64 {
        gb if gb < 0.1 => format!("{:.0} MB", gb * 1024.0),
        gb => format!("{gb:.1} GB"),
    }
}

/// Shows the snapshots of a machine that does not run, and does what the user wants with them.
/// Returns whether layers may have to be joined, which can take a while.
pub fn choose(owner: HWND, machine: &Path, name: &str) -> Result<bool, String> {
    loop {
        let mut snapshots = list(machine);
        let rows = snapshots.iter().map(|snapshot| {
            let layer = snapshot.layer().map(|number| layer_path(&machine.join(DISK), number));
            let size = layer.map_or("Damaged".into(), |layer| size_text(androids::file_size(&layer)));
            (snapshot.name.clone(), size)
        });
        let rows = rows.collect();
        let text = "A snapshot keeps the disk and the settings as they are now, so that you can go \
                    back. Nothing is copied: from then on, only what changes takes more space.";
        let buttons = match snapshots.is_empty() {
            true => vec!["Take a snapshot", "Close"],
            false => vec!["Take a snapshot", "Go back", "Delete"],
        };
        let title = format!("Snapshots of {name}");
        let dialog = Dialog { kind: Kind::Info, title, text: text.into(), buttons, usual: 0, log: None };
        let Some((button, row)) = dialog::show_list(owner, dialog, rows) else { return Ok(false) };
        if button == 0 {
            take(machine).map_err(|e| format!("There is no snapshot of {name}: {e}"))?;
            continue;
        }
        if row >= snapshots.len() {
            return Ok(false); // Close
        }
        let snapshot = snapshots.swap_remove(row);
        if button == 1 {
            let title = format!("Go back to {}?", snapshot.name);
            let text = format!(
                "Everything that changed in {name} since its last snapshot is lost. To keep it, take \
                 another one first. Key maps stay as they are."
            );
            if dialog::ask(owner, &title, &text, "Go back") {
                go_back(machine, &snapshot)
                    .map_err(|e| format!("{name} cannot go back to the snapshot: {e}"))?;
                let text = format!("{name} is as it was at {}.", snapshot.name);
                dialog::show_info(owner, "You are back", &text);
                return Ok(false);
            }
        } else {
            let title = format!("Delete the snapshot of {}?", snapshot.name);
            let text = format!("You cannot go back to it any more. {name} itself stays as it is.");
            if dialog::ask(owner, &title, &text, "Delete") {
                androids::erase(&snapshot.folder)
                    .map_err(|e| format!("The snapshot cannot be deleted completely: {e}"))?;
                return Ok(true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aethervm_core::disk::Disk;
    use std::io::{Read, Seek, SeekFrom, Write};

    const SIZE: usize = 300 << 10;

    fn machine(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("aethervm {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("keys")).unwrap();
        fs::write(folder.join(DISK), vec![1; SIZE]).unwrap();
        fs::write(folder.join(androids::NAME_FILE), "Machine").unwrap();
        folder
    }

    fn write(machine: &Path, at: u64, value: u8) {
        let mut disk = Disk::open(&machine.join(DISK), false).unwrap();
        disk.seek(SeekFrom::Start(at)).unwrap();
        disk.write_all(&[value; 512]).unwrap();
    }

    /// The first bytes of the disk's first three clusters
    fn read(machine: &Path) -> [u8; 3] {
        let mut data = Vec::new();
        Disk::look_into(&machine.join(DISK)).unwrap().read_to_end(&mut data).unwrap();
        assert_eq!((data.len(), data[SIZE - 1]), (SIZE, 1));
        [0, 1, 2].map(|cluster| data[cluster << 16])
    }

    #[test]
    fn a_machine_goes_back_and_forth() {
        let machine = &machine("snapshots");
        let put = |file: &str, text: &str| fs::write(machine.join(file), text).unwrap();
        let get = |file: &str| fs::read_to_string(machine.join(file)).unwrap();
        put(machines::CONFIG_FILE, "cores = 2");
        put(machines::OWN_FIRMWARE_SETTINGS, "old order");
        put("keys/a", "old keys");
        take(machine).unwrap();
        write(machine, 0, 2);
        put(machines::OWN_FIRMWARE_SETTINGS, "new order");
        put(settings::FILE_NAME, "came later");
        put("keys/a", "new keys");
        let running = androids::lock(machine).unwrap();
        assert!(take(machine).is_err() && go_back(machine, &list(machine)[0]).is_err());
        drop(running);
        std::thread::sleep(std::time::Duration::from_millis(20)); // Their order is that of time.
        take(machine).unwrap();
        write(machine, 1 << 16, 3);
        assert_eq!(read(machine), [2, 3, 1]);

        let [second, first] = &list(machine)[..] else { panic!() };
        go_back(machine, first).unwrap();
        assert_eq!(read(machine), [1, 1, 1]);
        assert_eq!((get(machines::OWN_FIRMWARE_SETTINGS), get("keys/a")), ("old order".into(), "new keys".into()));
        assert!(!machine.join(settings::FILE_NAME).exists());
        go_back(machine, second).unwrap();
        assert_eq!((read(machine), get(settings::FILE_NAME)), ([2, 1, 1], "came later".into()));

        // A third one on another branch. Then both have the first below them.
        go_back(machine, first).unwrap();
        write(machine, 2 << 16, 4);
        take(machine).unwrap();
        androids::erase(&first.folder).unwrap();
        tidy(machine, |_| true).unwrap();
        assert_eq!((layers(machine).unwrap().len(), read(machine)), (3, [1, 1, 4]));
        // Without the second, the first is only needed by the third.
        androids::erase(&second.folder).unwrap();
        assert!(tidy(machine, |_| false).is_err());
        assert_eq!(read(machine), [1, 1, 4]);
        tidy(machine, |_| true).unwrap();
        assert_eq!((layers(machine).unwrap().len(), read(machine)), (1, [1, 1, 4]));
        write(machine, 0, 5);
        androids::erase(&list(machine)[0].folder).unwrap();
        tidy(machine, |_| true).unwrap();
        // An ordinary disk again
        assert_eq!((layers(machine).unwrap().len(), read(machine)), (0, [5, 1, 4]));
        assert_eq!(disk::below(&machine.join(DISK)).unwrap(), None);
        fs::remove_dir_all(machine).unwrap();
    }

    #[test]
    fn a_change_that_was_cut_off_is_finished() {
        let machine = &machine("cut off");
        take(machine).unwrap();
        write(machine, 0, 2);
        let (disk, next) = (machine.join(DISK), machine.join(NEXT_DISK));
        fs::write(&next, "not needed yet").unwrap();
        drop(androids::lock(machine).unwrap());
        assert!(!next.exists() && read(machine) == [2, 1, 1]);
        fs::rename(&disk, &next).unwrap();
        // Whoever has no disk at all must not lose the layers.
        fs::rename(&next, machine.join("elsewhere")).unwrap();
        tidy(machine, |_| true).unwrap();
        assert_eq!(layers(machine).unwrap(), [1]);
        fs::rename(machine.join("elsewhere"), &next).unwrap();
        drop(androids::lock(machine).unwrap());
        assert!(!next.exists() && read(machine) == [2, 1, 1]);
        fs::remove_dir_all(machine).unwrap();
    }

    #[test]
    fn a_copy_has_everything_in_one_file() {
        let home = std::env::temp_dir().join(format!("aethervm copies {}", std::process::id()));
        let machine = &machine("copied");
        take(machine).unwrap();
        write(machine, 1 << 16, 6);
        androids::copy_into(&home, machine, "Copy", |_| true).unwrap();
        let copy = &androids::list_folders(&home)[0].0;
        assert_eq!((read(copy), layers(copy).unwrap().len()), ([1, 6, 1], 0));
        assert_eq!(disk::below(&copy.join(DISK)).unwrap(), None);
        fs::remove_dir_all(machine).unwrap();
        fs::remove_dir_all(home).unwrap();
    }
}
