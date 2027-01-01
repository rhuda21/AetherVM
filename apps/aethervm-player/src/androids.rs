//! The Androids the user has. Each one is a folder with its disk, settings and keys. The main one
//! is always there, in `data` beside the image, and the others are in `androids`.

use crate::disk_image;
use crate::machines;
use crate::settings;
use crate::snapshots;
use aethervm_core::disk::LAYERS_FOLDER;
use std::fs::{self, File};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::GetCompressedFileSizeW;
use windows::core::PCWSTR;

pub const DISK: &str = "disk.img";
const MAIN_FOLDER: &str = "data";
const OTHERS_FOLDER: &str = "androids";
pub const NAME_FILE: &str = "name.txt";
pub const LOCK_FILE: &str = "lock";
/// What a copy takes along besides the disk
const COPIED: [&str; 4] =
    [settings::FILE_NAME, "sent files.txt", machines::CONFIG_FILE, machines::OWN_TPM];
const KEYS_FOLDER: &str = "keys";
/// The most characters a name can have
pub const LONGEST_NAME: usize = 40;

#[derive(Clone, Debug, PartialEq)]
pub struct Android {
    pub folder: PathBuf,
    pub name: String,
    pub is_main: bool,
}

pub fn main_folder(image_dir: &Path) -> PathBuf {
    image_dir.with_file_name(MAIN_FOLDER)
}

/// All Androids that belong to an image, the main one first and the newest last.
pub fn list(image_dir: &Path) -> Vec<Android> {
    let main = main_folder(image_dir);
    let name = read_name(&main).unwrap_or_else(|| "Android".into());
    let mut androids = vec![Android { folder: main, name, is_main: true }];
    let others = list_folders(&image_dir.with_file_name(OTHERS_FOLDER)).into_iter();
    androids.extend(others.map(|(folder, name)| Android { folder, name, is_main: false }));
    androids
}

/// The folders with a number in `parent` and their names, the newest last.
pub fn list_folders(parent: &Path) -> Vec<(PathBuf, String)> {
    let mut folders: Vec<_> = fs::read_dir(parent)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let folder = entry.ok()?.path();
            let number: u32 = folder.file_name()?.to_str()?.parse().ok()?;
            // Unfinished copies have no name yet.
            let name = read_name(&folder)?;
            Some((number, folder, name))
        })
        .collect();
    folders.sort_by_key(|(number, ..)| *number);
    folders.into_iter().map(|(_, folder, name)| (folder, name)).collect()
}

fn read_name(folder: &Path) -> Option<String> {
    clean_name(&fs::read_to_string(folder.join(NAME_FILE)).ok()?)
}

/// The title of an Android's window.
pub fn title(folder: &Path) -> String {
    read_name(folder).unwrap_or_else(|| "AetherVM".into())
}

/// Makes a name fit for one line. `None` if nothing is left.
fn clean_name(name: &str) -> Option<String> {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name: String = name.trim().chars().take(LONGEST_NAME).collect();
    (!name.is_empty()).then(|| name.trim_end().into())
}

/// Changes the name, unless the new one is empty.
pub fn rename(folder: &Path, name: &str) -> io::Result<()> {
    let Some(name) = clean_name(name) else { return Ok(()) };
    fs::create_dir_all(folder)?;
    fs::write(folder.join(NAME_FILE), name)
}

/// A name that none of the Androids has, made by counting up.
pub fn free_name(wish: &str, androids: &[Android]) -> String {
    let is_free = |name: &String| androids.iter().all(|android| android.name != *name);
    (2..).map(|number| format!("{wish} {number}")).find(is_free).unwrap()
}

/// Makes a folder with a new number. It is not in the list before it gets a name.
pub fn create_folder(parent: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(parent)?;
    let mut number = 2;
    loop {
        let folder = parent.join(number.to_string());
        match fs::create_dir(&folder) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => number += 1,
            result => return result.map(|()| folder),
        }
    }
}

/// Adds a new Android. Its disk is made when it starts for the first time.
pub fn create(image_dir: &Path, name: &str) -> io::Result<PathBuf> {
    let folder = create_folder(&image_dir.with_file_name(OTHERS_FOLDER))?;
    rename(&folder, name)?;
    Ok(folder)
}

/// Keeps others from using an Android as long as the file is open.
pub fn lock(folder: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.write(true).create(true).truncate(false).share_mode(0);
    let file = options.open(folder.join(LOCK_FILE))?;
    snapshots::repair(folder)?;
    Ok(file)
}

/// Does the same as `lock`, but gives the program that has it a moment to end.
pub fn lock_soon(folder: &Path) -> io::Result<File> {
    const ATTEMPTS: u32 = 30;
    for _ in 0..ATTEMPTS {
        if let Ok(file) = lock(folder) {
            return Ok(file);
        }
        thread::sleep(Duration::from_millis(100));
    }
    lock(folder)
}

/// Whether an Android runs, or is in use otherwise.
pub fn is_locked(folder: &Path) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let file = File::open(folder.join(LOCK_FILE));
    file.is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

/// Copies an Android that does not run, without its snapshots, under a new name. `progress` gets the share that is done,
/// and says whether to go on. An unfinished copy is removed.
pub fn copy(
    image_dir: &Path,
    source: &Path,
    name: &str,
    progress: impl FnMut(f32) -> bool,
) -> io::Result<()> {
    copy_into(&image_dir.with_file_name(OTHERS_FOLDER), source, name, progress).map(|_| ())
}

/// Does the same for a virtual machine, whose copy gets a folder in `parent`, which is returned.
pub fn copy_into(
    parent: &Path,
    source: &Path,
    name: &str,
    progress: impl FnMut(f32) -> bool,
) -> io::Result<PathBuf> {
    let _source_lock = lock(source)?;
    let folder = create_folder(parent)?;
    let result = lock(&folder).and_then(|_lock| {
        copy_files(source, &folder, progress)?;
        rename(&folder, name)
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(&folder);
    }
    result.map(|()| folder)
}

fn copy_files(
    source: &Path,
    target: &Path,
    progress: impl FnMut(f32) -> bool,
) -> io::Result<()> {
    for file in COPIED {
        if source.join(file).exists() {
            fs::copy(source.join(file), target.join(file))?;
        }
    }
    if let Ok(keys) = fs::read_dir(source.join(KEYS_FOLDER)) {
        fs::create_dir_all(target.join(KEYS_FOLDER))?;
        for file in keys {
            let file = file?;
            fs::copy(file.path(), target.join(KEYS_FOLDER).join(file.file_name()))?;
        }
    }
    if source.join(DISK).exists() {
        disk_image::copy_disk(&source.join(DISK), &target.join(DISK), progress)?;
    }
    Ok(())
}

/// Deletes an Android that does not run, with everything in it. Never the main one.
pub fn delete(image_dir: &Path, folder: &Path) -> io::Result<()> {
    let can_go = |android: &Android| android.folder == folder && !android.is_main;
    if !list(image_dir).iter().any(can_go) {
        return Err(io::Error::other("this Android cannot be deleted"));
    }
    erase(folder)
}

/// Deletes the folder of something that does not run.
pub fn erase(folder: &Path) -> io::Result<()> {
    drop(lock(folder)?);
    // It leaves the list at once, even if something is in the way later.
    fs::remove_file(folder.join(NAME_FILE))?;
    fs::remove_dir_all(folder)
}

/// Removes copies that were not finished because the program ended.
pub fn remove_unfinished(image_dir: &Path) {
    remove_unfinished_in(&image_dir.with_file_name(OTHERS_FOLDER));
}

pub fn remove_unfinished_in(parent: &Path) {
    for entry in fs::read_dir(parent).into_iter().flatten() {
        let Ok(folder) = entry.map(|entry| entry.path()) else { continue };
        let number = folder.file_name().and_then(|name| name.to_str()?.parse::<u32>().ok());
        let has = |file| folder.join(file).exists();
        // Copies that go on elsewhere are locked.
        if number.is_some() && has(LOCK_FILE) && !has(NAME_FILE) && lock(&folder).is_ok() {
            let _ = fs::remove_dir_all(&folder);
        }
    }
}

/// How much space the disk of an Android really takes with all snapshots, in bytes.
pub fn size(folder: &Path) -> u64 {
    let layers = fs::read_dir(folder.join(LAYERS_FOLDER)).into_iter().flatten().flatten();
    file_size(&folder.join(DISK)) + layers.map(|layer| file_size(&layer.path())).sum::<u64>()
}

/// How much space a file really takes. Disks look larger than they are.
pub fn file_size(path: &Path) -> u64 {
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut high = 0;
    let low = unsafe { GetCompressedFileSizeW(PCWSTR(path.as_ptr()), Some(&mut high)) };
    if low == u32::MAX { 0 } else { (high as u64) << 32 | low as u64 }
}

/// A number for the folder, by which its window can be found. Looks like a handle, but is none.
pub fn mark(folder: &Path) -> HANDLE {
    let folder = fs::canonicalize(folder).unwrap_or_else(|_| folder.into());
    let hash = folder.as_os_str().encode_wide().fold(0xCBF2_9CE4_8422_2325u64, |hash, unit| {
        (hash ^ unit as u64).wrapping_mul(0x100_0000_01B3)
    });
    HANDLE((hash | 1) as usize as *mut _)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aethervm test {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("data/keys")).unwrap();
        dir.join("image")
    }

    fn names(image_dir: &Path) -> Vec<String> {
        list(image_dir).into_iter().map(|android| android.name).collect()
    }

    #[test]
    fn androids_come_and_go() {
        let image = image_dir("list");
        assert_eq!(names(&image), ["Android"]);
        let work = create(&image, " Work\n").unwrap();
        create(&image, "Games").unwrap();
        assert_eq!(names(&image), ["Android", "Work", "Games"]);
        assert_eq!(free_name("Android", &list(&image)), "Android 2");
        rename(&work, "\t").unwrap();
        rename(&main_folder(&image), "Main").unwrap();
        assert_eq!(names(&image), ["Main", "Work", "Games"]);
        assert_ne!(mark(&work).0, mark(&main_folder(&image)).0);

        assert!(delete(&image, &main_folder(&image)).is_err());
        assert!(delete(&image, image.parent().unwrap()).is_err());
        let running = lock(&work).unwrap();
        assert!(is_locked(&work) && delete(&image, &work).is_err());
        drop(running);
        assert!(!is_locked(&work));
        delete(&image, &work).unwrap();
        assert!(!work.exists());
        assert_eq!(names(&image), ["Main", "Games"]);
        fs::remove_dir_all(image.parent().unwrap()).unwrap();
    }

    #[test]
    fn copies_are_complete_or_gone() {
        const SIZE: u64 = 64 << 20;
        let image = image_dir("copy");
        let main = main_folder(&image);
        fs::write(main.join("keys/app.keys.txt"), "tap").unwrap();
        fs::write(main.join(settings::FILE_NAME), "cores = 2").unwrap();
        let mut disk = disk_image::create_blank(&main.join(DISK), SIZE).unwrap();
        let mut write = |at: u64, data: &[u8]| {
            use std::io::{Seek, SeekFrom, Write};
            disk.seek(SeekFrom::Start(at)).unwrap();
            disk.write_all(data).unwrap();
        };
        write(5, b"start");
        write(40 << 20, &[7; 3 << 20]);
        write(SIZE - 3, b"end");
        drop(disk);

        assert!(copy(&image, &main, "Half", |_| false).is_err());
        assert_eq!(fs::read_dir(image.with_file_name(OTHERS_FOLDER)).unwrap().count(), 0);

        let mut last = 0.0;
        copy(&image, &main, "Twin", |done| {
            assert!(done >= last);
            last = done;
            true
        })
        .unwrap();
        assert_eq!(last, 1.0);
        let twin = &list(&image)[1];
        assert_eq!(twin.name, "Twin");
        for file in [DISK, "keys/app.keys.txt", settings::FILE_NAME] {
            assert!(fs::read(main.join(file)).unwrap() == fs::read(twin.folder.join(file)).unwrap());
        }
        // The empty parts still take no space.
        assert!(size(&twin.folder) < SIZE / 4);

        let running = lock(&main).unwrap();
        assert!(copy(&image, &main, "Busy", |_| true).is_err());
        drop(running);

        let left_over = create_folder(&image.with_file_name(OTHERS_FOLDER)).unwrap();
        drop(lock(&left_over).unwrap());
        remove_unfinished(&image);
        assert!(!left_over.exists() && twin.folder.exists());
        fs::remove_dir_all(image.parent().unwrap()).unwrap();
    }
}
