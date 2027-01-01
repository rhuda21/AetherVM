//! Serves a folder of this computer to Linux, which has a driver for it: the protocol 9P in its
//! variant 9P2000.L. As with the web folder for Windows, the machine can reach nothing outside the
//! folder, and change nothing if that is not wanted.
//!
//! Windows knows no Linux users, so everything belongs to the first user of the machine, and
//! everybody there may use it.

use super::web_folder::{
    free_space, is_name, root_of, set_attributes, stays_inside, time_of, SharedFolder,
};
use std::collections::HashMap;
use std::fs::{self, File, FileTimes};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, ErrorKind};
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::*;

const LARGEST_MESSAGE: u32 = 1 << 20;
const SMALLEST_MESSAGE: u32 = 4096;
const MOST_FIDS: usize = 1 << 16;
/// Size, kind and tag of a message
const HEAD: usize = 7;
/// That, and the count of a `READ` or `READDIR`
const DATA_HEAD: usize = HEAD + 4;
const USER: u32 = 1000;

// The questions. An answer has the next number.
const LERROR: u8 = 7;
const STATFS: u8 = 8;
const LOPEN: u8 = 12;
const LCREATE: u8 = 14;
const SYMLINK: u8 = 16;
const MKNOD: u8 = 18;
const RENAME: u8 = 20;
const GETATTR: u8 = 24;
const SETATTR: u8 = 26;
const READDIR: u8 = 40;
const FSYNC: u8 = 50;
const LOCK: u8 = 52;
const GETLOCK: u8 = 54;
const LINK: u8 = 70;
const MKDIR: u8 = 72;
const RENAMEAT: u8 = 74;
const UNLINKAT: u8 = 76;
const VERSION: u8 = 100;
const ATTACH: u8 = 104;
const FLUSH: u8 = 108;
const WALK: u8 = 110;
const READ: u8 = 116;
const WRITE: u8 = 118;
const CLUNK: u8 = 120;
const REMOVE: u8 = 122;

/// Linux' number for an error
type Errno = u32;
const EPERM: Errno = 1;
const ENOENT: Errno = 2;
const EIO: Errno = 5;
const EBADF: Errno = 9;
const EACCES: Errno = 13;
const EBUSY: Errno = 16;
const EEXIST: Errno = 17;
const ENOTDIR: Errno = 20;
const EISDIR: Errno = 21;
const EINVAL: Errno = 22;
const ENFILE: Errno = 23;
const ENOSPC: Errno = 28;
const EROFS: Errno = 30;
const ENAMETOOLONG: Errno = 36;
const ENOTEMPTY: Errno = 39;
const EOPNOTSUPP: Errno = 95;
const ESTALE: Errno = 116;

// How a file is opened
const WRITE_ONLY: u32 = 1;
const EXCLUSIVE: u32 = 0o200;
const TRUNCATE: u32 = 0o1000;

const KIND_MASK: u32 = 0o170000;
const KIND_FILE: u32 = 0o100000;
const KIND_FOLDER: u32 = 0o040000;

fn errno(error: io::Error) -> Errno {
    const SHARING_VIOLATION: i32 = 32;
    const LOCK_VIOLATION: i32 = 33;
    const NO_SPACE: i32 = 112;
    const NAME_TOO_LONG: i32 = 206;
    match (error.raw_os_error(), error.kind()) {
        (Some(SHARING_VIOLATION | LOCK_VIOLATION), _) => EBUSY,
        (Some(NO_SPACE), _) => ENOSPC,
        (Some(NAME_TOO_LONG), _) => ENAMETOOLONG,
        (_, ErrorKind::NotFound) => ENOENT,
        (_, ErrorKind::PermissionDenied) => EACCES,
        (_, ErrorKind::AlreadyExists) => EEXIST,
        (_, ErrorKind::DirectoryNotEmpty) => ENOTEMPTY,
        (_, ErrorKind::NotADirectory) => ENOTDIR,
        (_, ErrorKind::IsADirectory) => EISDIR,
        _ => EIO,
    }
}

/// Reads the parts of a message.
struct Parts<'a>(&'a [u8]);

impl<'a> Parts<'a> {
    fn bytes(&mut self, count: usize) -> Result<&'a [u8], Errno> {
        if count > self.0.len() {
            return Err(EINVAL);
        }
        let (bytes, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(bytes)
    }

    fn u16(&mut self) -> Result<u16, Errno> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, Errno> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, Errno> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    fn text(&mut self) -> Result<&'a str, Errno> {
        let size = self.u16()? as usize;
        std::str::from_utf8(self.bytes(size)?).map_err(|_| EINVAL)
    }
}

/// The parts of an answer
#[derive(Default)]
struct Answer(Vec<u8>);

impl Answer {
    fn u8(mut self, val: u8) -> Self {
        self.0.push(val);
        self
    }

    fn u32(mut self, val: u32) -> Self {
        self.0.extend(val.to_le_bytes());
        self
    }

    fn u64(mut self, val: u64) -> Self {
        self.0.extend(val.to_le_bytes());
        self
    }

    fn text(mut self, text: &str) -> Self {
        self.0.extend((text.len() as u16).to_le_bytes());
        self.0.extend(text.as_bytes());
        self
    }

    /// What tells files apart
    fn qid(self, info: &Info) -> Self {
        let changed = info.modified as u32 ^ (info.modified >> 32) as u32;
        self.u8(if info.is_folder() { 0x80 } else { 0 }).u32(changed).u64(info.id)
    }

    fn time(self, time: u64) -> Self {
        let time = time_of(time).duration_since(UNIX_EPOCH).unwrap_or_default();
        self.u64(time.as_secs()).u64(time.subsec_nanos() as u64)
    }
}

/// What Windows knows about a file or folder. The times are its own.
struct Info {
    id: u64,
    attributes: u32,
    size: u64,
    links: u32,
    created: u64,
    accessed: u64,
    modified: u64,
}

impl Info {
    fn of(file: &File) -> io::Result<Self> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)? };
        let long = |high: u32, low: u32| (high as u64) << 32 | low as u64;
        let time = |time: windows::Win32::Foundation::FILETIME| long(time.dwHighDateTime, time.dwLowDateTime);
        Ok(Self {
            // Links can lead to another drive.
            id: long(info.nFileIndexHigh, info.nFileIndexLow) ^ (info.dwVolumeSerialNumber as u64) << 32,
            attributes: info.dwFileAttributes,
            size: long(info.nFileSizeHigh, info.nFileSizeLow),
            links: info.nNumberOfLinks,
            created: time(info.ftCreationTime),
            accessed: time(info.ftLastAccessTime),
            modified: time(info.ftLastWriteTime),
        })
    }

    fn at(place: &Path) -> io::Result<Self> {
        let opened = open_for(place, FILE_ACCESS_RIGHTS(0)).and_then(|file| Self::of(&file));
        opened.or_else(|e| {
            if e.kind() == ErrorKind::NotFound {
                return Err(e);
            }
            // Some files cannot be opened while a program uses them.
            let data = fs::metadata(place)?;
            let mut hasher = DefaultHasher::new();
            place.hash(&mut hasher);
            Ok(Self {
                id: hasher.finish(),
                attributes: data.file_attributes(),
                size: data.file_size(),
                links: 1,
                created: data.creation_time(),
                accessed: data.last_access_time(),
                modified: data.last_write_time(),
            })
        })
    }

    fn is_folder(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
    }

    /// Windows has no mark for programs, so every file can be one.
    fn mode(&self, read_only: bool) -> u32 {
        let is_folder = self.is_folder();
        // For folders that attribute means something else.
        let is_fixed = read_only || !is_folder && self.attributes & FILE_ATTRIBUTE_READONLY.0 != 0;
        (if is_folder { KIND_FOLDER } else { KIND_FILE }) | if is_fixed { 0o555 } else { 0o777 }
    }
}

/// Opens a file or folder only for this kind of access, such as to its attributes.
fn open_for(place: &Path, access: FILE_ACCESS_RIGHTS) -> io::Result<File> {
    File::options().access_mode(access.0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(place)
}

/// Windows refuses to delete or replace files with this attribute, unlike Linux.
fn allow_changes(place: &Path) {
    if let Ok(data) = fs::symlink_metadata(place) {
        if data.is_file() && data.permissions().readonly() {
            let _ = set_attributes(place, data.file_attributes() & !FILE_ATTRIBUTE_READONLY.0);
        }
    }
}

enum Opened {
    File(File),
    /// The names in the folder
    Folder(Vec<String>),
}

/// Something that the machine has a number for
struct Fid {
    /// Where it is in the shared folder
    place: PathBuf,
    /// For which folder that was made sure to be inside
    root: u64,
    opened: Option<Opened>,
}

/// What is shared at the moment. All clones are the same.
#[derive(Clone, Default)]
pub struct Shared(Arc<Mutex<Option<SharedFolder>>>);

impl Shared {
    /// Shares another folder, or none. That counts at once.
    pub fn share(&self, folder: Option<SharedFolder>) {
        *self.0.lock().unwrap() = folder;
    }
}

/// The real path of the folder, as it was asked for
struct Root {
    folder: PathBuf,
    path: PathBuf,
}

pub struct Server {
    shared: Shared,
    root: Option<Root>,
    /// Counts the folders
    root_number: u64,
    read_only: bool,
    fids: HashMap<u32, Fid>,
    /// The largest message that the machine takes
    message_size: u32,
}

impl Server {
    pub fn new(shared: Shared) -> Self {
        Self {
            shared,
            root: None,
            root_number: 0,
            read_only: true,
            fids: HashMap::new(),
            message_size: SMALLEST_MESSAGE,
        }
    }

    /// Answers a question of the machine, in at most `most` bytes.
    pub fn answer(&mut self, message: &[u8], most: usize) -> Vec<u8> {
        let mut parts = Parts(message);
        let head = (|| Ok::<_, Errno>((parts.u32()?, parts.bytes(1)?[0], parts.u16()?)))();
        let Ok((_, kind, tag)) = head else { return Vec::new() };
        let most = most.min(self.message_size as usize);
        let (kind, answer) = match self.act(kind, &mut parts, most) {
            Ok(answer) if answer.0.len() + HEAD <= most => (kind + 1, answer.0),
            Ok(_) => (LERROR, EIO.to_le_bytes().to_vec()),
            Err(errno) => (LERROR, errno.to_le_bytes().to_vec()),
        };
        let mut all = ((answer.len() + HEAD) as u32).to_le_bytes().to_vec();
        all.push(kind);
        all.extend(tag.to_le_bytes());
        all.extend(answer);
        all
    }

    /// Looks what is shared now.
    fn refresh(&mut self) -> Result<(), Errno> {
        let Some(shared) = self.shared.0.lock().unwrap().clone() else {
            self.root = None;
            return Err(ENOENT);
        };
        self.read_only = shared.read_only;
        if self.root.as_ref().is_some_and(|root| root.folder == shared.folder) {
            return Ok(());
        }
        self.root = None;
        let path = root_of(&shared).map_err(|_| ENOENT)?;
        self.root = Some(Root { folder: shared.folder, path });
        self.root_number += 1;
        Ok(())
    }

    fn fid(&mut self, number: u32) -> Result<&mut Fid, Errno> {
        self.fids.get_mut(&number).ok_or(EBADF)
    }

    /// Where something is on this computer.
    fn path(&mut self, number: u32) -> Result<PathBuf, Errno> {
        let root = &self.root.as_ref().ok_or(ENOENT)?.path;
        let root_number = self.root_number;
        let fid = self.fids.get_mut(&number).ok_or(EBADF)?;
        let path = join(root, &fid.place);
        if fid.root != root_number {
            // Another folder was chosen, in which the same path may lead elsewhere.
            fid.opened = None;
            if !stays_inside(root, &path) {
                return Err(ESTALE);
            }
            fid.root = root_number;
        }
        Ok(path)
    }

    /// Where something with this name is or will be in a folder: here, and in the shared one.
    fn child(&mut self, folder: u32, name: &str) -> Result<(PathBuf, PathBuf), Errno> {
        let path = self.path(folder)?;
        if !is_name(name) {
            return Err(EINVAL);
        }
        Ok((path.join(name), self.fid(folder)?.place.join(name)))
    }

    fn may_change(&self) -> Result<(), Errno> {
        if self.read_only { Err(EROFS) } else { Ok(()) }
    }

    /// The opened file, unless another folder was chosen meanwhile.
    fn file(&mut self, number: u32) -> Result<&mut File, Errno> {
        self.path(number)?;
        match &mut self.fid(number)?.opened {
            Some(Opened::File(file)) => Ok(file),
            Some(Opened::Folder(_)) => Err(EISDIR),
            None => Err(EBADF),
        }
    }

    fn info(&mut self, number: u32) -> Result<Info, Errno> {
        let path = self.path(number)?;
        // It may have been deleted since.
        match &self.fid(number)?.opened {
            Some(Opened::File(file)) => Info::of(file),
            _ => Info::at(&path),
        }
        .map_err(errno)
    }

    fn add(&mut self, number: u32, place: PathBuf) -> Result<(), Errno> {
        if self.fids.len() >= MOST_FIDS {
            return Err(ENFILE);
        }
        self.fids.insert(number, Fid { place, root: self.root_number, opened: None });
        Ok(())
    }

    fn act(&mut self, kind: u8, parts: &mut Parts, most: usize) -> Result<Answer, Errno> {
        let answer = Answer::default();
        match kind {
            VERSION => {
                let (size, version) = (parts.u32()?, parts.text()?);
                if size < SMALLEST_MESSAGE {
                    return Err(EINVAL);
                }
                self.fids.clear();
                self.message_size = size.min(LARGEST_MESSAGE);
                let known = "9P2000.L";
                let version = if version == known { known } else { "unknown" };
                return Ok(answer.u32(self.message_size).text(version));
            }
            // The messages are answered one after the other, so there is nothing left to stop.
            FLUSH => return Ok(answer),
            CLUNK => {
                let number = parts.u32()?;
                return self.fids.remove(&number).map(|_| answer).ok_or(EBADF);
            }
            _ => {}
        }
        self.refresh()?;
        let number = parts.u32()?;
        match kind {
            ATTACH => {
                let root = self.root.as_ref().ok_or(ENOENT)?;
                let info = Info::at(&root.path).map_err(errno)?;
                self.add(number, PathBuf::new())?;
                Ok(answer.qid(&info))
            }
            WALK => self.walk(number, parts),
            STATFS => {
                const KIND: u32 = 0x0102_1997;
                const BLOCK: u64 = 4096;
                const PLENTY: u64 = 1 << 32;
                let path = self.path(number)?;
                let folder = if path.is_dir() { &path } else { path.parent().ok_or(EIO)? };
                let (free, used) = free_space(folder).ok_or(EIO)?;
                let answer = answer.u32(KIND).u32(BLOCK as u32).u64((free + used) / BLOCK);
                let answer = answer.u64(free / BLOCK).u64(free / BLOCK).u64(PLENTY).u64(PLENTY);
                Ok(answer.u64(0).u32(255))
            }
            LOPEN => self.open(number, parts.u32()?),
            LCREATE => {
                let (name, flags) = (parts.text()?, parts.u32()?);
                self.create(number, name, flags)
            }
            MKNOD => {
                let (name, mode) = (parts.text()?, parts.u32()?);
                self.may_change()?;
                if mode & KIND_MASK != KIND_FILE {
                    return Err(EPERM);
                }
                let (path, _) = self.child(number, name)?;
                let file = File::create_new(path).map_err(errno)?;
                Ok(answer.qid(&Info::of(&file).map_err(errno)?))
            }
            MKDIR => {
                let name = parts.text()?;
                self.may_change()?;
                let (path, _) = self.child(number, name)?;
                fs::create_dir(&path).map_err(errno)?;
                Ok(answer.qid(&Info::at(&path).map_err(errno)?))
            }
            // Windows allows them to few users only, and they could lead out of the folder.
            SYMLINK | LINK => Err(EPERM),
            RENAME => {
                let (folder, name) = (parts.u32()?, parts.text()?);
                let (from, old) = (self.path(number)?, self.fid(number)?.place.clone());
                let (to, new) = self.child(folder, name)?;
                self.relocate([&from, &to], &old, &new)
            }
            RENAMEAT => {
                let (from, old) = self.child(number, parts.text()?)?;
                let folder = parts.u32()?;
                let (to, new) = self.child(folder, parts.text()?)?;
                self.relocate([&from, &to], &old, &new)
            }
            UNLINKAT => {
                const FOLDER: u32 = 0x200;
                let (name, flags) = (parts.text()?, parts.u32()?);
                self.may_change()?;
                let (path, _) = self.child(number, name)?;
                delete(&path, flags & FOLDER != 0)?;
                Ok(answer)
            }
            REMOVE => {
                let path = self.path(number);
                let is_root = self.fids.remove(&number).is_none_or(|fid| fid.place == Path::new(""));
                self.may_change()?;
                if is_root {
                    return Err(EBUSY);
                }
                let path = path?;
                let is_folder = path.is_dir();
                delete(&path, is_folder)?;
                Ok(answer)
            }
            GETATTR => {
                const ALL: u64 = 0x7FF;
                const PIECE: u64 = 128 << 10;
                let info = self.info(number)?;
                let links = if info.is_folder() { 2 } else { info.links };
                let size = if info.is_folder() { 0 } else { info.size };
                let answer = answer.u64(ALL).qid(&info).u32(info.mode(self.read_only)).u32(USER).u32(USER);
                let answer = answer.u64(links as u64).u64(0).u64(size).u64(PIECE).u64(size.div_ceil(512));
                let answer = answer.time(info.accessed).time(info.modified).time(info.modified);
                Ok(answer.time(info.created).u64(0).u64(0))
            }
            SETATTR => self.change(number, parts),
            READ => {
                let (offset, count) = (parts.u64()?, parts.u32()? as usize);
                let mut data = vec![0; DATA_HEAD - HEAD + count.min(most.saturating_sub(DATA_HEAD))];
                let file = self.file(number)?;
                let mut size = 0;
                while size + 4 < data.len() {
                    let read = file.seek_read(&mut data[4 + size..], offset + size as u64).map_err(errno)?;
                    if read == 0 {
                        break;
                    }
                    size += read;
                }
                data.truncate(4 + size);
                data[..4].copy_from_slice(&(size as u32).to_le_bytes());
                Ok(Answer(data))
            }
            WRITE => {
                let (offset, count) = (parts.u64()?, parts.u32()? as usize);
                let mut data = parts.bytes(count)?;
                self.may_change()?;
                let file = self.file(number)?;
                let mut at = offset;
                while !data.is_empty() {
                    let written = file.seek_write(data, at).map_err(errno)?;
                    if written == 0 {
                        return Err(EIO);
                    }
                    data = &data[written..];
                    at += written as u64;
                }
                Ok(answer.u32(count as u32))
            }
            READDIR => {
                let (offset, count) = (parts.u64()?, parts.u32()? as usize);
                self.list(number, offset as usize, count.min(most.saturating_sub(DATA_HEAD)))
            }
            FSYNC => {
                // That is refused if the file was opened for reading, but then there is nothing to do.
                if let Ok(file) = self.file(number) {
                    match file.sync_all() {
                        Err(e) if e.kind() != ErrorKind::PermissionDenied => return Err(errno(e)),
                        _ => {}
                    }
                }
                Ok(answer)
            }
            // Linux keeps track of the locks among its own programs.
            LOCK => Ok(answer.u8(0)),
            GETLOCK => {
                const UNLOCKED: u8 = 2;
                parts.bytes(1)?;
                let (start, length, process) = (parts.u64()?, parts.u64()?, parts.u32()?);
                Ok(answer.u8(UNLOCKED).u64(start).u64(length).u32(process).text(parts.text()?))
            }
            _ => Err(EOPNOTSUPP),
        }
    }

    /// Goes from one place to another, and gives that a number.
    fn walk(&mut self, number: u32, parts: &mut Parts) -> Result<Answer, Errno> {
        let (new, count) = (parts.u32()?, parts.u16()?);
        let root = self.root.as_ref().ok_or(ENOENT)?.path.clone();
        let mut path = self.path(number)?;
        let mut place = self.fid(number)?.place.clone();
        let mut found = Answer::default();
        for i in 0..count {
            let name = parts.text()?;
            let next = (|| {
                let is_root = place == Path::new("");
                match name {
                    ".." if is_root => {}
                    ".." => {
                        path.pop();
                        place.pop();
                    }
                    "." => {}
                    _ if !is_name(name) => return Err(ENOENT),
                    _ => {
                        path.push(name);
                        place.push(name);
                        let data = fs::symlink_metadata(&path).map_err(errno)?;
                        if data.is_symlink() && !stays_inside(&root, &path) {
                            return Err(ENOENT);
                        }
                    }
                }
                Info::at(&path).map_err(errno)
            })();
            match next {
                Ok(info) => found = found.qid(&info),
                Err(errno) if i == 0 => return Err(errno),
                // Tells how far it got.
                Err(_) => return Ok(Answer([&i.to_le_bytes()[..], &found.0].concat())),
            }
        }
        if new != number && self.fids.contains_key(&new) {
            return Err(EBADF);
        }
        self.add(new, place)?;
        Ok(Answer([&count.to_le_bytes()[..], &found.0].concat()))
    }

    fn open(&mut self, number: u32, flags: u32) -> Result<Answer, Errno> {
        let path = self.path(number)?;
        let writes = flags & 3 != 0;
        if writes || flags & TRUNCATE != 0 {
            self.may_change()?;
        }
        let info = Info::at(&path).map_err(errno)?;
        let (opened, info) = if info.is_folder() {
            if writes {
                return Err(EISDIR);
            }
            (Opened::Folder(Vec::new()), info)
        } else {
            let truncates = flags & TRUNCATE != 0;
            let mut options = File::options();
            options.read(flags & 3 != WRITE_ONLY || !truncates).write(writes || truncates);
            let file = options.truncate(truncates).open(&path).map_err(errno)?;
            let info = Info::of(&file).map_err(errno)?;
            (Opened::File(file), info)
        };
        self.fid(number)?.opened = Some(opened);
        Ok(Answer::default().qid(&info).u32(0))
    }

    /// Creates and opens a file, for which the folder's number stands afterwards.
    fn create(&mut self, number: u32, name: &str, flags: u32) -> Result<Answer, Errno> {
        self.may_change()?;
        let (path, place) = self.child(number, name)?;
        if path.is_dir() {
            return Err(EISDIR);
        }
        let root = &self.root.as_ref().ok_or(ENOENT)?.path;
        if !stays_inside(root, &path) {
            return Err(EACCES); // A link that leads out
        }
        let mut options = File::options();
        options.read(true).write(true).truncate(flags & TRUNCATE != 0);
        options.create(true).create_new(flags & EXCLUSIVE != 0);
        let file = options.open(&path).map_err(errno)?;
        let info = Info::of(&file).map_err(errno)?;
        let fid = self.fid(number)?;
        (fid.place, fid.opened) = (place, Some(Opened::File(file)));
        Ok(Answer::default().qid(&info).u32(0))
    }

    /// Moves or renames, as Linux does it: a file replaces another, and a folder an empty one.
    fn relocate(&mut self, [from, to]: [&Path; 2], old: &Path, new: &Path) -> Result<Answer, Errno> {
        self.may_change()?;
        if old == Path::new("") {
            return Err(EBUSY);
        }
        let source = fs::symlink_metadata(from).map_err(errno)?;
        if new != old && new.starts_with(old) {
            return Err(EINVAL);
        }
        let is_same = || fs::canonicalize(from).is_ok_and(|from| fs::canonicalize(to).is_ok_and(|to| from == to));
        match fs::symlink_metadata(to) {
            // Changing only capital letters is fine.
            Ok(_) if is_same() => {}
            Ok(target) if target.is_dir() && !source.is_dir() => return Err(EISDIR),
            Ok(target) if !target.is_dir() && source.is_dir() => return Err(ENOTDIR),
            Ok(target) if target.is_dir() => fs::remove_dir(to).map_err(errno)?,
            Ok(_) => allow_changes(to),
            Err(_) => {}
        }
        fs::rename(from, to).map_err(errno)?;
        for fid in self.fids.values_mut() {
            if let Ok(rest) = fid.place.strip_prefix(old) {
                fid.place = join(new, rest);
            }
        }
        Ok(Answer::default())
    }

    fn change(&mut self, number: u32, parts: &mut Parts) -> Result<Answer, Errno> {
        const MODE: u32 = 1 << 0;
        const SIZE: u32 = 1 << 3;
        const ACCESSED: u32 = 1 << 4;
        const MODIFIED: u32 = 1 << 5;
        /// Whether the times come with it, and are not now
        const ACCESSED_THEN: u32 = 1 << 7;
        const MODIFIED_THEN: u32 = 1 << 8;
        let (what, mode, _user, _group) = (parts.u32()?, parts.u32()?, parts.u32()?, parts.u32()?);
        let size = parts.u64()?;
        let mut time = || Ok::<_, Errno>(Duration::new(parts.u64()?, (parts.u64()? % 1_000_000_000) as u32));
        let (accessed, modified) = (time()?, time()?);
        self.may_change()?;
        let path = self.path(number)?;
        if what & SIZE != 0 {
            let own = match &self.fid(number)?.opened {
                Some(Opened::File(file)) => file.set_len(size).is_ok(),
                _ => false,
            };
            if !own {
                let file = File::options().write(true).open(&path).map_err(errno)?;
                file.set_len(size).map_err(errno)?;
            }
        }
        if what & (ACCESSED | MODIFIED) != 0 {
            let pick = |is_then, then: Duration| {
                if what & is_then != 0 { UNIX_EPOCH.checked_add(then).ok_or(EINVAL) } else { Ok(SystemTime::now()) }
            };
            let mut times = FileTimes::new();
            if what & ACCESSED != 0 {
                times = times.set_accessed(pick(ACCESSED_THEN, accessed)?);
            }
            if what & MODIFIED != 0 {
                times = times.set_modified(pick(MODIFIED_THEN, modified)?);
            }
            let file = open_for(&path, FILE_WRITE_ATTRIBUTES).map_err(errno)?;
            file.set_times(times).map_err(errno)?;
        }
        if what & MODE != 0 {
            let info = self.info(number)?;
            let fixed = if mode & 0o222 == 0 { FILE_ATTRIBUTE_READONLY.0 } else { 0 };
            let attributes = info.attributes & !FILE_ATTRIBUTE_READONLY.0 | fixed;
            if !info.is_folder() && attributes != info.attributes {
                set_attributes(&path, attributes).map_err(errno)?;
            }
        }
        Ok(Answer::default())
    }

    /// Lists a folder from this entry on, as far as it fits.
    fn list(&mut self, number: u32, offset: usize, most: usize) -> Result<Answer, Errno> {
        let path = self.path(number)?;
        let root = self.root.as_ref().ok_or(ENOENT)?.path.clone();
        let Some(Opened::Folder(names)) = &mut self.fid(number)?.opened else { return Err(ENOTDIR) };
        if offset == 0 {
            let entries = fs::read_dir(&path).map_err(errno)?.flatten();
            let real = entries.filter_map(|entry| entry.file_name().into_string().ok());
            let real = real.filter(|name| is_name(name));
            *names = [".", ".."].into_iter().map(String::from).chain(real).collect();
        }
        let mut list = Answer::default().u32(0);
        for (i, name) in names.iter().enumerate().skip(offset) {
            const KIND_FOLDER: u8 = 4;
            const KIND_FILE: u8 = 8;
            if list.0.len() - 4 + 24 + name.len() > most {
                break;
            }
            let place = match name.as_str() {
                "." => path.clone(),
                ".." if path == root => path.clone(),
                ".." => path.parent().unwrap_or(&path).into(),
                name => path.join(name),
            };
            let is_link = || fs::symlink_metadata(&place).is_ok_and(|data| data.is_symlink());
            if is_link() && !stays_inside(&root, &place) {
                continue;
            }
            // It may be gone by now.
            let Ok(info) = Info::at(&place) else { continue };
            let kind = if info.is_folder() { KIND_FOLDER } else { KIND_FILE };
            list = list.qid(&info).u64(i as u64 + 1).u8(kind).text(name);
        }
        let size = list.0.len() as u32 - 4;
        list.0[..4].copy_from_slice(&size.to_le_bytes());
        Ok(list)
    }
}

/// Windows would not accept the separator at the end that an empty path leaves.
fn join(folder: &Path, rest: &Path) -> PathBuf {
    if rest == Path::new("") { folder.into() } else { folder.join(rest) }
}

fn delete(path: &Path, is_folder: bool) -> Result<(), Errno> {
    let data = fs::symlink_metadata(path).map_err(errno)?;
    match (data.file_attributes() & FILE_ATTRIBUTE_DIRECTORY.0 != 0, is_folder) {
        (true, false) => Err(EISDIR),
        (false, true) => Err(ENOTDIR),
        (true, true) => fs::remove_dir(path).map_err(errno),
        (false, false) => {
            allow_changes(path);
            fs::remove_file(path).map_err(errno)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ_AND_WRITE: u32 = 2;

    struct Bench {
        base: PathBuf,
        shared: Shared,
        server: Server,
    }

    impl Bench {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir().join(format!("aethervm-9p-{name}-{}", std::process::id()));
            fs::create_dir_all(base.join("share/inner")).unwrap();
            fs::create_dir_all(base.join("other")).unwrap();
            fs::write(base.join("share/a.txt"), "0123456789").unwrap();
            fs::write(base.join("secret.txt"), "secret").unwrap();
            let shared = Shared::default();
            shared.share(Some(SharedFolder { folder: base.join("share"), read_only: false }));
            let mut bench = Self { base, server: Server::new(shared.clone()), shared };
            let version = bench.ask(VERSION, Answer::default().u32(65536).text("9P2000.L")).unwrap();
            assert_eq!(version, Answer::default().u32(65536).text("9P2000.L").0);
            bench.ask(ATTACH, Answer::default().u32(0).u32(!0).text("").text("").u32(0)).unwrap();
            bench
        }

        /// Returns what the answer has after its head, or Linux' error number.
        fn ask(&mut self, kind: u8, parts: Answer) -> Result<Vec<u8>, Errno> {
            let mut message = Answer::default().u32((parts.0.len() + HEAD) as u32).u8(kind).0;
            message.extend([7, 0]);
            message.extend(parts.0);
            let answer = self.server.answer(&message, 65536);
            assert_eq!(u32::from_le_bytes(answer[..4].try_into().unwrap()) as usize, answer.len());
            assert_eq!(answer[5..7], [7, 0]);
            let rest = answer[HEAD..].to_vec();
            if answer[4] == LERROR {
                return Err(u32::from_le_bytes(rest.try_into().unwrap()));
            }
            assert_eq!(answer[4], kind + 1);
            Ok(rest)
        }

        /// Gives a place in the folder the number `new`.
        fn walk(&mut self, new: u32, path: &str) -> Result<(), Errno> {
            let _ = self.ask(CLUNK, Answer::default().u32(new));
            let names: Vec<_> = path.split('/').filter(|name| !name.is_empty()).collect();
            let mut parts = Answer::default().u32(0).u32(new);
            parts.0.extend((names.len() as u16).to_le_bytes());
            let parts = names.iter().fold(parts, |parts, name| parts.text(name));
            let found = self.ask(WALK, parts)?;
            if found[0] as usize == names.len() { Ok(()) } else { Err(ENOENT) }
        }

        fn read(&mut self, fid: u32, offset: u64) -> Result<String, Errno> {
            let data = self.ask(READ, Answer::default().u32(fid).u64(offset).u32(1000))?;
            Ok(String::from_utf8(data[4..].to_vec()).unwrap())
        }

        fn write(&mut self, fid: u32, offset: u64, text: &str) -> Result<Vec<u8>, Errno> {
            let mut parts = Answer::default().u32(fid).u64(offset).u32(text.len() as u32);
            parts.0.extend(text.as_bytes());
            self.ask(WRITE, parts)
        }

        fn open(&mut self, fid: u32, flags: u32) -> Result<Vec<u8>, Errno> {
            self.ask(LOPEN, Answer::default().u32(fid).u32(flags))
        }

        fn names(&mut self, path: &str) -> Vec<String> {
            self.walk(99, path).unwrap();
            self.open(99, 0).unwrap();
            let (mut names, mut offset) = (Vec::new(), 0);
            loop {
                // Only a few fit at once.
                let list = self.ask(READDIR, Answer::default().u32(99).u64(offset).u32(80)).unwrap();
                let mut parts = Parts(&list[4..]);
                if parts.0.is_empty() {
                    names.sort();
                    return names;
                }
                while !parts.0.is_empty() {
                    parts.bytes(13).unwrap();
                    offset = parts.u64().unwrap();
                    parts.bytes(1).unwrap();
                    names.push(parts.text().unwrap().into());
                }
            }
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            self.server.fids.clear();
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn files_are_read_and_changed() {
        let mut bench = Bench::new("change");
        let share = bench.base.join("share");
        assert_eq!(bench.names(""), [".", "..", "a.txt", "inner"]);
        bench.walk(1, "a.txt").unwrap();
        assert_eq!(bench.read(1, 0), Err(EBADF));
        bench.open(1, READ_AND_WRITE).unwrap();
        assert_eq!(bench.read(1, 7).unwrap(), "789");
        bench.write(1, 9, "abc").unwrap();
        assert_eq!(fs::read_to_string(share.join("a.txt")).unwrap(), "012345678abc");

        // A new file is open at once, and the same number stands for it.
        bench.walk(2, "inner").unwrap();
        let create = |flags| Answer::default().u32(2).text("new.txt").u32(READ_AND_WRITE | flags).u32(0).u32(0);
        bench.ask(LCREATE, create(EXCLUSIVE)).unwrap();
        bench.write(2, 0, "new").unwrap();
        bench.walk(3, "inner").unwrap();
        let again = Answer::default().u32(3).text("new.txt").u32(EXCLUSIVE).u32(0).u32(0);
        assert_eq!(bench.ask(LCREATE, again), Err(EEXIST));

        // Replaces a file that is read-only, while its own number goes with it.
        bench.walk(4, "a.txt").unwrap();
        let attributes = |mode| Answer::default().u32(4).u32(1).u32(mode).u32(0).u32(0).u64(0).u64(0).u64(0).u64(0).u64(0);
        bench.ask(SETATTR, attributes(0o444)).unwrap();
        assert!(fs::metadata(share.join("a.txt")).unwrap().permissions().readonly());
        bench.ask(CLUNK, Answer::default().u32(1)).unwrap();
        let rename = Answer::default().u32(3).text("new.txt").u32(0).text("a.txt");
        bench.ask(RENAMEAT, rename).unwrap();
        assert_eq!(fs::read_to_string(share.join("a.txt")).unwrap(), "new");
        assert_eq!(bench.read(2, 0).unwrap(), "new");

        bench.ask(MKDIR, Answer::default().u32(3).text("deep").u32(0).u32(0)).unwrap();
        let remove = |name, flags| Answer::default().u32(0).text(name).u32(flags);
        assert_eq!(bench.ask(UNLINKAT, remove("inner", 0x200)), Err(ENOTEMPTY));
        assert_eq!(bench.ask(UNLINKAT, remove("inner", 0)), Err(EISDIR));
        // A deleted file can still be used by who has it open.
        bench.ask(UNLINKAT, remove("a.txt", 0)).unwrap();
        assert!(!share.join("a.txt").exists());
        assert_eq!(bench.read(2, 1).unwrap(), "ew");
        bench.ask(GETATTR, Answer::default().u32(2).u64(0)).unwrap();
    }

    #[test]
    fn sizes_and_times_can_be_set() {
        let mut bench = Bench::new("times");
        bench.walk(1, "a.txt").unwrap();
        let parts = Answer::default().u32(1).u32(0x1B8).u32(0).u32(0).u32(0);
        bench.ask(SETATTR, parts.u64(4).u64(1000).u64(0).u64(1_600_000_000).u64(500)).unwrap();
        let data = fs::metadata(bench.base.join("share/a.txt")).unwrap();
        assert_eq!(data.len(), 4);
        let modified = data.modified().unwrap().duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(modified, Duration::new(1_600_000_000, 500));
        let info = bench.ask(GETATTR, Answer::default().u32(1).u64(0)).unwrap();
        assert_eq!(info.len(), 160 - HEAD);
        let number = |at: usize| u64::from_le_bytes(info[at..at + 8].try_into().unwrap());
        assert_eq!((number(49), number(73), number(89), number(97)), (4, 1000, 1_600_000_000, 500));
        assert!(bench.ask(STATFS, Answer::default().u32(1)).unwrap().len() == 60);
    }

    #[test]
    fn nothing_outside_can_be_reached() {
        let mut bench = Bench::new("outside");
        for path in ["../secret.txt", "..\\secret.txt", "inner/../../secret.txt", "C:", "a.txt:x", "NUL", "a.txt."] {
            assert!(bench.walk(1, path).is_err(), "{path}");
        }
        let junction = bench.base.join("share/way out");
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/j"])
            .args([&junction, &bench.base.join("other")])
            .output();
        assert!(made.unwrap().status.success());
        fs::write(bench.base.join("other/b.txt"), "b").unwrap();
        assert_eq!(bench.walk(1, "way out"), Err(ENOENT));
        assert_eq!(bench.walk(1, "way out/b.txt"), Err(ENOENT));
        assert_eq!(bench.names(""), [".", "..", "a.txt", "inner"]);

        // Only reading, also for what is open already
        bench.walk(1, "a.txt").unwrap();
        bench.open(1, READ_AND_WRITE).unwrap();
        let folder = bench.base.join("share");
        bench.shared.share(Some(SharedFolder { folder, read_only: true }));
        assert_eq!(bench.write(1, 0, "x"), Err(EROFS));
        assert_eq!(bench.read(1, 0).unwrap(), "0123456789");
        bench.walk(2, "a.txt").unwrap();
        assert_eq!(bench.open(2, WRITE_ONLY), Err(EROFS));
        assert_eq!(bench.ask(UNLINKAT, Answer::default().u32(0).text("a.txt").u32(0)), Err(EROFS));
        assert_eq!(bench.ask(MKDIR, Answer::default().u32(0).text("new").u32(0).u32(0)), Err(EROFS));

        // Another folder shows up in the same place, and what was open there is closed.
        let folder = bench.base.join("other");
        bench.shared.share(Some(SharedFolder { folder, read_only: false }));
        assert_eq!(bench.names(""), [".", "..", "b.txt"]);
        assert!(bench.read(1, 0).is_err());
        bench.shared.share(None);
        assert_eq!(bench.walk(1, "b.txt"), Err(ENOENT));
    }

    #[test]
    fn survives_nonsense() {
        let mut bench = Bench::new("nonsense");
        for kind in 0..=255 {
            for size in 0..40 {
                let mut message = vec![0xFF; size];
                message.iter_mut().skip(4).take(1).for_each(|byte| *byte = kind);
                bench.server.answer(&message, 100);
                message.iter_mut().skip(7).for_each(|byte| *byte = 0);
                bench.server.answer(&message, 3);
            }
        }
    }
}
