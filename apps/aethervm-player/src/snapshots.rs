//! Snapshots of Androids and other machines that are shut down: complete copies of the disk and the
//! settings, in a folder of their own beside the disk. Going back to one leaves it as it is.

use crate::androids::{self, DISK};
use crate::dialog::{self, Dialog, Kind};
use crate::disk_image;
use crate::machines;
use crate::settings;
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
/// Where everything is gathered before it replaces what is there
const RETURNING_FOLDER: &str = "returning";
/// What belongs to the disk. Key maps are not taken back.
const FILES: [&str; 4] =
    [settings::FILE_NAME, "sent files.txt", machines::CONFIG_FILE, machines::OWN_FIRMWARE_SETTINGS];
/// Windows itself needs some space.
const SPARE_SPACE: u64 = 2 << 30;

pub struct Snapshot {
    pub folder: PathBuf,
    pub name: String,
}

/// What the user wants to have done
pub enum Order {
    Take,
    GoBack(Snapshot),
}

/// The snapshots in the folder of a machine, the newest first.
pub fn list(machine: &Path) -> Vec<Snapshot> {
    let time = |folder: &Path| {
        let name = fs::metadata(folder.join(androids::NAME_FILE));
        name.and_then(|name| name.modified()).unwrap_or(SystemTime::UNIX_EPOCH)
    };
    let mut found = androids::list_folders(&machine.join(FOLDER));
    found.sort_by_key(|(folder, _)| std::cmp::Reverse(time(folder)));
    found.into_iter().map(|(folder, name)| Snapshot { folder, name }).collect()
}

/// Takes one of a machine that does not run. `progress` is as for a copy.
pub fn take(machine: &Path, progress: impl FnMut(f32) -> bool) -> io::Result<()> {
    let parent = machine.join(FOLDER);
    androids::remove_unfinished_in(&parent);
    check_space(machine, androids::size(machine))?;
    let t = unsafe { GetLocalTime() };
    let name = format!(
        "{}-{:02}-{:02}, {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    androids::copy_with(&parent, machine, &name, &[machines::OWN_FIRMWARE_SETTINGS], progress)
}

/// Makes a machine that does not run as it was. Until everything is copied nothing changes.
pub fn go_back(
    machine: &Path,
    snapshot: &Path,
    progress: impl FnMut(f32) -> bool,
) -> io::Result<()> {
    let _lock = androids::lock(machine)?;
    let new = machine.join(RETURNING_FOLDER);
    if new.exists() {
        fs::remove_dir_all(&new)?; // From an attempt that was cut off
    }
    check_space(machine, androids::size(snapshot))?;
    fs::create_dir(&new)?;
    let result = gather(snapshot, &new, progress).and_then(|()| replace(machine, &new));
    let _ = fs::remove_dir_all(&new);
    result
}

fn gather(
    snapshot: &Path,
    new: &Path,
    progress: impl FnMut(f32) -> bool,
) -> io::Result<()> {
    for file in FILES.into_iter().filter(|file| snapshot.join(file).exists()) {
        fs::copy(snapshot.join(file), new.join(file))?;
    }
    if snapshot.join(DISK).exists() {
        disk_image::copy_disk(&snapshot.join(DISK), &new.join(DISK), progress)?;
    }
    Ok(())
}

fn replace(machine: &Path, new: &Path) -> io::Result<()> {
    // The disk is the most likely to be in use by something else. Then nothing changes at all.
    if new.join(DISK).exists() {
        fs::rename(new.join(DISK), machine.join(DISK))?;
    }
    for file in FILES {
        if new.join(file).exists() {
            fs::rename(new.join(file), machine.join(file))?;
        } else if machine.join(file).exists() {
            fs::remove_file(machine.join(file))?;
        }
    }
    Ok(())
}

fn check_space(folder: &Path, needed: u64) -> io::Result<()> {
    let path: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(path.as_ptr()), Some(&mut free), None, None)? };
    if free < needed.saturating_add(SPARE_SPACE) {
        let [needed, free] = [needed + SPARE_SPACE, free].map(|bytes| bytes as f64 / (1u64 << 30) as f64);
        let text = format!("it needs {needed:.1} GB of free space, but there is only {free:.1} GB");
        return Err(io::Error::other(text));
    }
    Ok(())
}

/// Shows the snapshots of a machine that does not run, until there is something to do that takes
/// a while.
pub fn choose(owner: HWND, machine: &Path, name: &str) -> Result<Option<Order>, String> {
    loop {
        let mut snapshots = list(machine);
        let size = |bytes: u64| format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64);
        let rows = snapshots.iter();
        let rows = rows.map(|it| (it.name.clone(), size(androids::size(&it.folder)))).collect();
        let text = format!(
            "A snapshot keeps the disk and the settings as they are now, so that you can go back. \
             The next one takes about {}.",
            size(androids::size(machine))
        );
        let buttons = match snapshots.is_empty() {
            true => vec!["Take a snapshot", "Close"],
            false => vec!["Take a snapshot", "Go back", "Delete"],
        };
        let title = format!("Snapshots of {name}");
        let dialog = Dialog { kind: Kind::Info, title, text, buttons, usual: 0, log: None };
        let Some((button, row)) = dialog::show_list(owner, dialog, rows) else { return Ok(None) };
        if button == 0 {
            return Ok(Some(Order::Take));
        }
        if row >= snapshots.len() {
            return Ok(None); // Close
        }
        let snapshot = snapshots.swap_remove(row);
        if button == 1 {
            let title = format!("Go back to {}?", snapshot.name);
            let text = format!(
                "Everything that changed in {name} since then is lost, unless you take another \
                 snapshot first. Key maps stay as they are."
            );
            if dialog::ask(owner, &title, &text, "Go back") {
                return Ok(Some(Order::GoBack(snapshot)));
            }
        } else {
            let title = format!("Delete the snapshot of {}?", snapshot.name);
            let text = format!("You cannot go back to it any more. {name} itself stays as it is.");
            if dialog::ask(owner, &title, &text, "Delete") {
                androids::erase(&snapshot.folder)
                    .map_err(|e| format!("The snapshot cannot be deleted completely: {e}"))?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_goes_back_completely_or_not_at_all() {
        let machine = std::env::temp_dir().join(format!("aethervm test snapshots {}", std::process::id()));
        let _ = fs::remove_dir_all(&machine);
        fs::create_dir_all(machine.join("keys")).unwrap();
        let write = |file: &str, text: &str| fs::write(machine.join(file), text).unwrap();
        let read = |file: &str| fs::read_to_string(machine.join(file)).unwrap();
        write(DISK, "old disk");
        write(machines::CONFIG_FILE, "cores = 2");
        write(machines::OWN_FIRMWARE_SETTINGS, "old order");
        write("keys/a", "old keys");
        write(androids::NAME_FILE, "Machine");

        assert!(take(&machine, |_| false).is_err());
        assert!(list(&machine).is_empty());
        take(&machine, |_| true).unwrap();
        let [first] = &list(&machine)[..] else { panic!() };

        write(DISK, "a new and larger disk");
        write(machines::OWN_FIRMWARE_SETTINGS, "new order");
        write(settings::FILE_NAME, "came later");
        write("keys/a", "new keys");
        // Cut off, or in use
        assert!(go_back(&machine, &first.folder, |_| false).is_err());
        let running = androids::lock(&machine).unwrap();
        assert!(go_back(&machine, &first.folder, |_| true).is_err());
        assert!(take(&machine, |_| true).is_err());
        drop(running);
        assert_eq!((read(DISK), read(machines::OWN_FIRMWARE_SETTINGS)), ("a new and larger disk".into(), "new order".into()));
        assert!(!machine.join(RETURNING_FOLDER).exists());

        // It can be used more than once.
        for _ in 0..2 {
            go_back(&machine, &first.folder, |_| true).unwrap();
            assert_eq!((read(DISK), read(machines::OWN_FIRMWARE_SETTINGS)), ("old disk".into(), "old order".into()));
            assert_eq!((read("keys/a"), read(androids::NAME_FILE)), ("new keys".into(), "Machine".into()));
            assert!(!machine.join(settings::FILE_NAME).exists());
            write(DISK, "changed again");
        }
        assert_eq!(fs::read_to_string(first.folder.join(DISK)).unwrap(), "old disk");
        androids::erase(&first.folder).unwrap();
        assert!(list(&machine).is_empty());
        assert_eq!(read(DISK), "changed again");
        fs::remove_dir_all(&machine).unwrap();
    }
}
