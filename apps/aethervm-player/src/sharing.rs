//! Copies files between Windows and Android's Downloads folder.

use crate::adb::Adb;
use crate::window::Notices;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::TcpStream;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where files go in Android.
const DOWNLOADS: &str = "/sdcard/Download";

type Connection = Adb<TcpStream>;

/// Copies a file, or a folder with all it contains, to Android. What arrived is added to the list
/// in `sent`, for `fetch` to leave out.
pub fn send(
    path: &Path,
    adb: &mut Connection,
    sent: &Path,
    notices: &Notices,
) -> Result<(), String> {
    let unreadable = |e: io::Error| format!("It cannot be read: {e}");
    let name = path.file_name().ok_or("A whole drive cannot be copied.")?.to_string_lossy();
    let mut files = Vec::new();
    let mut folders = Vec::new();
    find_files(path, String::new(), &mut files, &mut folders).map_err(unreadable)?;
    let mut progress = Progress::new(&name, files.iter().map(|file| file.size).sum(), notices);

    let target = free_name(adb, &name, path.is_dir())?;
    for folder in folders {
        let folder = quote(&format!("{DOWNLOADS}/{target}{folder}"));
        let output = ask(adb, &format!("mkdir -p {folder} && echo Success"))?;
        check(&output)?;
    }
    for file in files {
        let input = File::open(&file.path).map_err(unreadable)?;
        let relative = format!("{target}{}", file.inside);
        let output = adb
            .run(&receive_command(&relative, file.size, file.modified), input, file.size, |sent| {
                progress.show(sent)
            })
            .map_err(broken_off)?;
        progress.finish(file.size);
        check(&output)?;
        // Without this the file would merely be copied back.
        if let Some(line) = output.lines().nth(1) {
            let list = File::options().append(true).create(true).open(sent);
            let _ = list.and_then(|mut list| writeln!(list, "{line}"));
        }
    }
    Ok(())
}

struct SourceFile {
    path: PathBuf,
    /// Where it is in the folder that is copied: empty, or starting with a slash.
    inside: String,
    size: u64,
    modified: u64,
}

fn find_files(
    path: &Path,
    inside: String,
    files: &mut Vec<SourceFile>,
    folders: &mut Vec<String>,
) -> io::Result<()> {
    let about = fs::metadata(path)?;
    if !about.is_dir() {
        let modified = about.modified().map_or(0, seconds);
        files.push(SourceFile { path: path.into(), inside, size: about.len(), modified });
        return Ok(());
    }
    folders.push(inside.clone());
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        // Links could lead in circles.
        if !entry.file_type()?.is_symlink() {
            let inside = format!("{inside}/{}", entry.file_name().to_string_lossy());
            find_files(&entry.path(), inside, files, folders)?;
        }
    }
    Ok(())
}

/// Finds a name that does not exist in Android's Downloads yet.
fn free_name(adb: &mut Connection, name: &str, is_folder: bool) -> Result<String, String> {
    let listing = ask(adb, &format!("mkdir -p {DOWNLOADS}; ls -a {DOWNLOADS}"))?;
    let taken: HashSet<_> = listing.lines().map(|line| line.trim_end().to_lowercase()).collect();
    let free = |name: &String| !taken.contains(&name.to_lowercase());
    Ok(numbered(name, is_folder).find(free).unwrap())
}

/// A name, followed by variants of it with a number.
fn numbered(name: &str, is_folder: bool) -> impl Iterator<Item = String> {
    let dot = name.rfind('.').filter(|&dot| dot > 0 && !is_folder).unwrap_or(name.len());
    let (stem, extension) = name.split_at(dot);
    std::iter::once(name.into()).chain((1..).map(move |i| format!("{stem} ({i}){extension}")))
}

/// The command that stores its input in a file, and then reports success and describes the file.
fn receive_command(relative: &str, size: u64, modified: u64) -> String {
    let path = quote(&format!("{DOWNLOADS}/{relative}"));
    let relative = quote(relative);
    let store = if size == 0 { ":".into() } else { format!("head -c {size}") };
    format!(
        "{store} > {path} && [ \"$(stat -c %s {path})\" = {size} ] && \
         {{ touch -d @{modified} {path} 2>/dev/null; echo Success; \
         cd {DOWNLOADS}; stat -c '%s %Y %n' {relative}; }} || rm -f {path}"
    )
}

/// Copies what is new in Android's Downloads to `folder`. Returns how many files that were.
pub fn fetch(
    adb: &mut Connection,
    folder: &Path,
    sent: &Path,
    notices: &Notices,
) -> Result<usize, String> {
    let unwritable = |e: io::Error| format!("{} cannot be written: {e}", folder.display());
    fs::create_dir_all(folder).map_err(unwritable)?;
    let command = format!(
        "cd {DOWNLOADS} && find . -type f -exec stat -c '%s %Y %n' {{}} + 2>/dev/null"
    );
    let listing = ask(adb, &command)?;
    let sent = fs::read_to_string(sent).unwrap_or_default();
    let sent: HashSet<_> = sent.lines().filter_map(AndroidFile::parse).collect();
    let mut wanted = Vec::new();
    for file in listing.lines().filter_map(AndroidFile::parse) {
        if !file.is_unfinished() && !sent.contains(&file) {
            // Nothing to do if it was copied before.
            if let Some(target) = file.target(folder) {
                wanted.push((file, target));
            }
        }
    }

    let total = wanted.iter().map(|(file, _)| file.size).sum();
    let mut progress = Progress::new("from Android", total, notices);
    for (file, target) in &wanted {
        let name = &file.path;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(unwritable)?;
        }
        let partial = target.with_file_name(format!(
            "{}.partial",
            target.file_name().unwrap_or_default().to_string_lossy()
        ));
        let result = (|| {
            let mut output = Counter { file: File::create(&partial)?, size: 0, progress: &mut progress };
            let source = quote(&format!("{DOWNLOADS}/{name}"));
            adb.run_to(&format!("cat {source} 2>/dev/null"), &mut output)?;
            if output.size != file.size {
                return Err(io::Error::other("it changed or vanished meanwhile"));
            }
            output.file.set_modified(UNIX_EPOCH + Duration::from_secs(file.modified))?;
            drop(output);
            fs::rename(&partial, target)
        })();
        progress.finish(file.size);
        if let Err(e) = result {
            let _ = fs::remove_file(&partial);
            return Err(format!("{name} cannot be copied: {e}"));
        }
    }
    Ok(wanted.len())
}

/// A file in Android's Downloads. One that looks the same in all respects is the same.
#[derive(Debug, Eq, Hash, PartialEq)]
struct AndroidFile {
    size: u64,
    modified: u64,
    /// Relative to the Downloads folder
    path: String,
}

impl AndroidFile {
    /// Reads a line like `123 1700000000 ./folder/name`.
    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.trim_end_matches('\r').splitn(3, ' ');
        let mut number = || parts.next()?.parse().ok();
        let (size, modified) = (number()?, number()?);
        let path = parts.next()?;
        let path = path.strip_prefix("./").unwrap_or(path).into();
        Some(Self { size, modified, path })
    }

    /// Hidden files are downloads that have not finished, or were thrown away.
    fn is_unfinished(&self) -> bool {
        self.path.split('/').any(|part| part.starts_with('.')) || self.path.ends_with(".crdownload")
    }

    /// Where to put the file, without replacing another one. `None` if it is there already.
    fn target(&self, folder: &Path) -> Option<PathBuf> {
        let mut parts: Vec<_> = self.path.split('/').map(windows_name).collect();
        let name = parts.pop()?;
        let folder = parts.iter().fold(folder.to_path_buf(), |path, part| path.join(part));
        for name in numbered(&name, false) {
            let path = folder.join(name);
            match fs::metadata(&path) {
                Err(_) => return Some(path),
                Ok(about) => {
                    let modified = about.modified().map_or(0, seconds);
                    if about.is_file() && (about.len(), modified) == (self.size, self.modified) {
                        return None;
                    }
                }
            }
        }
        unreachable!("the numbers never end")
    }
}

/// Turns a name from Android into one that Windows accepts, and that stays in its folder.
fn windows_name(name: &str) -> String {
    let forbidden = |c: char| c < ' ' || "<>:\"/\\|?*".contains(c);
    let name: String = name.chars().map(|c| if forbidden(c) { '_' } else { c }).collect();
    let name = name.trim_end_matches(['.', ' ']);
    // Names like NUL or COM1.txt stand for devices.
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let numbered = |device: &str| {
        let number = stem.strip_prefix(device).map(|rest| rest.chars().collect::<Vec<_>>());
        matches!(number.as_deref(), Some(['0'..='9' | '¹' | '²' | '³']))
    };
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || numbered("COM")
        || numbered("LPT");
    let name = if name.is_empty() || device { format!("_{name}") } else { name.into() };
    debug_assert!(matches!(
        Path::new(&name).components().collect::<Vec<_>>()[..],
        [Component::Normal(_)]
    ));
    name
}

/// Shows how far copying is.
struct Progress<'a> {
    what: String,
    total: u64,
    done: u64,
    shown: Option<u64>,
    notices: &'a Notices,
}

impl<'a> Progress<'a> {
    fn new(what: &str, total: u64, notices: &'a Notices) -> Self {
        Self { what: what.into(), total, done: 0, shown: None, notices }
    }

    /// `size` is how much of the current file is done.
    fn show(&mut self, size: u64) {
        let percent = (self.done + size) * 100 / self.total.max(1);
        if self.shown != Some(percent) {
            self.shown = Some(percent);
            self.notices.set_status(&format!("Copying {}: {percent}%", self.what));
        }
    }

    fn finish(&mut self, size: u64) {
        self.done += size;
    }
}

/// Writes to a file and shows how far that is.
struct Counter<'a, 'b> {
    file: File,
    size: u64,
    progress: &'a mut Progress<'b>,
}

impl Write for Counter<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.file.write(bytes)?;
        self.size += count as u64;
        self.progress.show(self.size);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

/// Makes the shell take the text as it is.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn ask(adb: &mut Connection, command: &str) -> Result<String, String> {
    adb.run(command, io::empty(), 0, |_| ()).map_err(broken_off)
}

fn broken_off(e: io::Error) -> String {
    format!("The connection to Android broke off: {e}")
}

fn check(output: &str) -> Result<(), String> {
    match output.trim() {
        text if text.starts_with("Success") => Ok(()),
        text if text.contains("No space left") => Err("Android has too little free storage.".into()),
        "" => Err("Android could not store it.".into()),
        text => Err(format!("Android said: {text}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_get_numbers() {
        let third = |name, is_folder| numbered(name, is_folder).nth(2).unwrap();
        assert_eq!(third("a.tar.gz", false), "a.tar (2).gz");
        assert_eq!(third("v1.5", true), "v1.5 (2)");
        assert_eq!(third(".hidden", false), ".hidden (2)");
    }

    #[test]
    fn android_names_are_safe_on_windows() {
        for (name, expected) in [
            ("photo 1.jpg", "photo 1.jpg"),
            ("..", "_"),
            ("C:\\x", "C__x"),
            ("a.txt:stream", "a.txt_stream"),
            ("nul", "_nul"),
            ("Com1.txt", "_Com1.txt"),
            ("common.txt", "common.txt"),
            ("dots...", "dots"),
        ] {
            assert_eq!(windows_name(name), expected);
        }
    }

    #[test]
    fn descriptions_are_read() {
        let file = AndroidFile::parse("12 1700000000 ./a b/it's.txt").unwrap();
        assert_eq!((file.size, file.modified, file.path.as_str()), (12, 1700000000, "a b/it's.txt"));
        assert!(!file.is_unfinished());
        assert!(AndroidFile::parse("1 2 ./.pending-1-x.zip").unwrap().is_unfinished());
        assert!(AndroidFile::parse("rest of a strange name").is_none());
    }

    #[test]
    fn copied_files_are_recognised() {
        let folder = std::env::temp_dir().join(format!("aethervm-test-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let file = AndroidFile { size: 3, modified: 1700000000, path: "a.txt".into() };
        assert_eq!(file.target(&folder), Some(folder.join("a.txt")));
        fs::write(folder.join("a.txt"), "abc").unwrap();
        assert_eq!(file.target(&folder), Some(folder.join("a (1).txt")));
        let copy = File::options().write(true).open(folder.join("a.txt")).unwrap();
        copy.set_modified(UNIX_EPOCH + Duration::from_secs(1700000000)).unwrap();
        assert_eq!(file.target(&folder), None);
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn quotes_protect_names() {
        assert_eq!(quote("it's $HOME"), r"'it'\''s $HOME'");
    }
}
