//! Where the virtual machines are kept. Usually that is one folder in `images`. The user can choose
//! others; they are in a list, whose first one gets the new machines. A machine can be moved.

use crate::androids;
use crate::identity;
use crate::machines;
use aethervm_core::disk;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::GetVolumeInformationW;
use windows::core::PCWSTR;

const LIST: &str = "machine folders.txt";
/// Made in a folder that the user has other things in
const OWN_FOLDER: &str = "AetherVM machines";

/// Whether these are the same place. Windows does not care about capital letters.
fn is_same(a: &Path, b: &Path) -> bool {
    let plain = |path: &Path| path.components().as_path().to_string_lossy().to_lowercase();
    plain(a) == plain(b)
}

fn add(list: &mut Vec<PathBuf>, folder: PathBuf) {
    if !list.iter().any(|known| is_same(known, &folder)) {
        list.push(folder);
    }
}

/// All folders with machines, and first the one for new ones.
pub fn all(images: &Path) -> Vec<PathBuf> {
    let text = fs::read_to_string(images.join(LIST)).unwrap_or_default();
    let mut list = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        add(&mut list, line.into());
    }
    add(&mut list, usual(images));
    list
}

/// The folder that is used if the user never chose one.
pub fn usual(images: &Path) -> PathBuf {
    images.join(machines::MACHINES_FOLDER)
}

fn save(images: &Path, list: &[PathBuf]) -> io::Result<()> {
    let text: String = list.iter().map(|folder| format!("{}\n", folder.display())).collect();
    let new = images.join("machine folders.new");
    fs::write(&new, text)?;
    fs::rename(new, images.join(LIST))
}

/// Lets new machines go to this folder. The others stay in the list while there are machines in them,
/// or while nobody can tell because their drive is missing.
pub fn use_for_new(images: &Path, folder: &Path) -> io::Result<()> {
    let mut list = vec![folder.to_path_buf()];
    for known in all(images) {
        let is_usual = is_same(&known, &usual(images));
        if is_usual || !known.is_dir() || !androids::list_folders(&known).is_empty() {
            add(&mut list, known);
        }
    }
    save(images, &list)
}

/// Makes sure that the machines in this folder are shown.
pub fn remember(images: &Path, folder: &Path) -> io::Result<()> {
    let mut list = all(images);
    add(&mut list, folder.to_path_buf());
    save(images, &list)
}

/// The folder for machines in one that the user has picked, which is made if necessary.
pub fn prepare(picked: &Path) -> io::Result<PathBuf> {
    let is_machine = |folder: &Path| folder.join(machines::CONFIG_FILE).exists();
    if picked.ancestors().any(is_machine) {
        return Err(io::Error::other("it belongs to a virtual machine"));
    }
    let is_empty = fs::read_dir(picked)?.next().is_none();
    let is_ours = is_empty
        || !androids::list_folders(picked).is_empty()
        || picked.file_name().is_some_and(|name| name == OWN_FOLDER || name == machines::MACHINES_FOLDER);
    let folder = if is_ours { picked.to_path_buf() } else { picked.join(OWN_FOLDER) };
    fs::create_dir_all(&folder)?;
    // Better to find out now than with the first machine.
    let test = folder.join("aethervm.test");
    fs::write(&test, "")?;
    fs::remove_file(test)?;
    Ok(folder)
}

/// Moves a machine that does not run to another folder for machines, with its snapshots. `progress`
/// is as for a copy. If this is cut off, the machine is still in its old place.
pub fn move_to(
    source: &Path,
    parent: &Path,
    mut progress: impl FnMut(f32) -> bool,
) -> io::Result<PathBuf> {
    let lock = androids::lock(source)?;
    identity::of(source);
    // Within a drive, only the name changes. Windows wants all its files closed for that.
    drop(lock);
    fs::create_dir_all(parent)?;
    let free = (2..).map(|number: u32| parent.join(number.to_string())).find(|it| !it.exists()).unwrap();
    match fs::rename(source, &free) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {}
        result => return result.map(|()| free),
    }

    let lock = androids::lock(source)?;
    let mut files = Vec::new();
    find_files(source, Path::new(""), &mut files)?;
    let needed = files.iter().map(|file| needed_space(&source.join(file), parent)).sum();
    crate::snapshots::check_space(parent, needed)?;
    let total: u64 = files.iter().map(|file| androids::file_size(&source.join(file))).sum();
    let target = androids::create_folder(parent)?;
    let result = androids::lock(&target).and_then(|_lock| {
        let mut done = 0;
        for file in &files {
            let new = target.join(file);
            fs::create_dir_all(new.parent().unwrap())?;
            disk::copy_file(&source.join(file), &new, |bytes| {
                done += bytes;
                progress((done as f32 / total.max(1) as f32).min(1.0))
            })?;
        }
        // From now on it is in the list.
        fs::copy(source.join(androids::NAME_FILE), target.join(androids::NAME_FILE)).map(|_| ())
    });
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&target);
        return Err(e);
    }
    drop(lock);
    androids::erase(source).map_err(|e| {
        let text = format!(
            "it is now in {}, but its old folder {} could not be deleted: {e}",
            target.display(),
            source.display()
        );
        io::Error::other(text)
    })?;
    Ok(target)
}

/// All files of a machine, except its name and what only locks it.
fn find_files(machine: &Path, folder: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(machine.join(folder))? {
        let entry = entry?;
        let path = folder.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            find_files(machine, &path, files)?;
        } else if path != Path::new(androids::NAME_FILE) && entry.file_name() != androids::LOCK_FILE {
            files.push(path);
        }
    }
    Ok(())
}

/// Disks have empty parts, which only take no space where Windows can leave them out.
fn needed_space(file: &Path, target: &Path) -> u64 {
    if can_leave_out(target) {
        androids::file_size(file)
    } else {
        fs::metadata(file).map_or(0, |data| data.len())
    }
}

fn can_leave_out(folder: &Path) -> bool {
    const FILE_SUPPORTS_SPARSE_FILES: u32 = 0x40;
    let Some(drive) = folder.ancestors().last() else { return false };
    let drive: Vec<u16> = drive.as_os_str().encode_wide().chain([0]).collect();
    let mut abilities = 0;
    let found = unsafe {
        GetVolumeInformationW(PCWSTR(drive.as_ptr()), None, None, None, Some(&mut abilities), None)
    };
    found.is_ok() && abilities & FILE_SUPPORTS_SPARSE_FILES != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machines::Config;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("aethervm {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn places_are_remembered() {
        let images = folder("places");
        let usual = usual(&images);
        assert_eq!(all(&images), [usual.clone()]);
        let [one, two] = ["One", "Two"].map(|name| images.join(name));
        fs::create_dir_all(&one).unwrap();
        fs::create_dir_all(&two).unwrap();
        use_for_new(&images, &one).unwrap();
        assert_eq!(all(&images), [one.clone(), usual.clone()]);
        // Without machines in it, nobody needs the first one any more.
        use_for_new(&images, &two).unwrap();
        assert_eq!(all(&images), [two.clone(), usual.clone()]);
        machines::create(&two, "Alpine", &Config::default()).unwrap();
        use_for_new(&images, &usual).unwrap();
        assert_eq!(all(&images), [usual.clone(), two.clone()]);
        remember(&images, &images.join("TWO")).unwrap();
        remember(&images, &images.join("gone")).unwrap();
        use_for_new(&images, &usual).unwrap();
        assert_eq!(all(&images), [usual, two, images.join("gone")]);
        fs::remove_dir_all(images).unwrap();
    }

    #[test]
    fn other_files_are_left_alone() {
        let picked = folder("picked");
        assert_eq!(prepare(&picked).unwrap(), picked);
        fs::write(picked.join("letter.txt"), "").unwrap();
        let own = prepare(&picked).unwrap();
        assert_eq!(own, picked.join(OWN_FOLDER));
        assert_eq!(prepare(&own).unwrap(), own);
        let machine = machines::create(&own, "Alpine", &Config::default()).unwrap();
        assert_eq!(prepare(&own).unwrap(), own);
        assert!(prepare(&machine).is_err());
        fs::remove_dir_all(picked).unwrap();
    }

    #[test]
    fn machines_move() {
        let home = folder("moving");
        let (old, new) = (home.join("old"), home.join("new"));
        let machine = machines::create(&old, "Alpine", &Config::default()).unwrap();
        let other = machines::create(&new, "Debian", &Config::default()).unwrap();
        let before = identity::of(&machine);
        let running = androids::lock(&machine).unwrap();
        assert!(move_to(&machine, &new, |_| true).is_err());
        drop(running);
        let moved = move_to(&machine, &new, |_| true).unwrap();
        assert!(!machine.exists() && other.exists() && moved != other);
        assert_eq!(identity::of(&moved), before);
        let names: Vec<_> = androids::list_folders(&new).into_iter().map(|it| it.1).collect();
        assert_eq!(names, ["Debian", "Alpine"]);
        fs::remove_dir_all(home).unwrap();
    }

    /// Needs a second drive: `AETHERVM_OTHER_DRIVE` names a folder there.
    #[test]
    #[ignore]
    fn machines_move_to_another_drive() {
        let home = folder("other drive");
        let other = PathBuf::from(std::env::var("AETHERVM_OTHER_DRIVE").unwrap());
        let machine = machines::create(&home, "Alpine", &Config::default()).unwrap();
        let before = identity::of(&machine);
        let disk = machine.join(androids::DISK);
        drop(crate::disk_image::create_blank(&disk, 8 << 30).unwrap());
        let write = |at: u64, text: &[u8]| {
            use std::io::{Seek, SeekFrom, Write};
            let mut disk = disk::Disk::open(&disk, false).unwrap();
            disk.seek(SeekFrom::Start(at)).unwrap();
            disk.write_all(text).unwrap();
            disk.sync_data().unwrap();
        };
        write(5 << 30, b"first");
        crate::snapshots::take(&machine).unwrap();
        write(6 << 30, b"second");
        // What is zero in a layer must not show what is below it.
        write(5 << 30, &[0; 5]);

        // Cut off in the middle
        assert!(move_to(&machine, &other, |_| false).is_err());
        assert!(androids::list_folders(&other).is_empty() && machine.exists());
        let mut last = 0.0;
        let moved = move_to(&machine, &other, |done| {
            assert!(done >= last);
            last = done;
            true
        });
        let moved = moved.unwrap();
        assert!(!machine.exists() && last > 0.9);
        assert_eq!(identity::of(&moved), before);
        assert!(androids::size(&moved) < 100 << 20);
        let read = |machine: &Path, at: u64| {
            let disk = disk::Disk::open(&machine.join(androids::DISK), true).unwrap();
            let mut text = [0; 6];
            disk.read_at(at, &mut text).unwrap();
            text
        };
        assert_eq!((read(&moved, 5 << 30), &read(&moved, 6 << 30)), ([0; 6], b"second"));
        let snapshots = crate::snapshots::list(&moved);
        assert_eq!(snapshots.len(), 1);
        crate::snapshots::go_back(&moved, &snapshots[0]).unwrap();
        assert_eq!(&read(&moved, 5 << 30), b"first\0");
        fs::remove_dir_all(moved).unwrap();
        fs::remove_dir_all(home).unwrap();
    }
}
