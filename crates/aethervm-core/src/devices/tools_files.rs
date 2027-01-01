//! Files on their way from this computer to the machine. A thread reads them ahead, and AetherVM
//! Tools in the machine fetches them piece by piece.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::thread;

const PIECE_SIZE: usize = 256 << 10;
/// How many pieces wait for the machine
const WAITING: usize = 8;

/// What the thread sends, in this order: how much there is, then for each folder or file its
/// description, and after that a file's data and the end of it.
enum Piece {
    Total { size: u64, count: u32 },
    Entry { name: String, header: Vec<u8> },
    Data(Vec<u8>),
    EndOfFile,
    End,
    Failed(String),
}

/// What `Sending` can answer.
pub enum Next<'a> {
    /// The next part, which stays until `take` is called
    Data(&'a [u8]),
    /// There is nothing yet.
    Wait,
    /// The program means an earlier file, which was stopped.
    Gone,
    /// The file or everything is complete.
    End,
    Failed(String),
}

pub struct Sending {
    pieces: Receiver<Piece>,
    data: Vec<u8>,
    at: usize,
    /// The folder or file that the machine is making
    current: Option<String>,
    /// Whether `data` describes a folder or file
    has_header: bool,
    at_end: bool,
    pub progress: FilesProgress,
}

/// How far the files are
#[derive(Clone, Default)]
pub struct FilesProgress {
    /// The folder or file that is being copied, or the last one
    pub name: String,
    /// In bytes
    pub sent: u64,
    pub total: u64,
    /// The number of complete files, without folders
    pub done: u32,
    pub count: u32,
}

impl Sending {
    pub fn start(paths: Vec<PathBuf>) -> io::Result<Self> {
        let (sender, pieces) = sync_channel(WAITING);
        thread::Builder::new().name("files for the machine".into()).spawn(move || {
            let last = match read_all(&paths, &sender) {
                Ok(()) => Piece::End,
                Err(e) => Piece::Failed(e),
            };
            let _ = sender.send(last); // Nobody listens if the user has stopped it.
        })?;
        Ok(Self {
            pieces,
            data: Vec::new(),
            at: 0,
            current: None,
            has_header: false,
            at_end: false,
            progress: FilesProgress::default(),
        })
    }

    /// The description of the next folder or file.
    pub fn next_entry(&mut self) -> Next<'_> {
        if self.current.is_some() && !self.has_header {
            return Next::Wait; // Another copy of the program is at it.
        }
        while !self.has_header {
            match self.pieces.try_recv() {
                Ok(Piece::Total { size, count }) => {
                    (self.progress.total, self.progress.count) = (size, count);
                }
                Ok(Piece::Entry { name, header }) => {
                    (self.data, self.at, self.has_header) = (header, 0, true);
                    let short = name.rsplit('\\').next().unwrap_or(&name);
                    self.progress.name = short.into();
                    self.current = Some(name);
                }
                Ok(Piece::End) => return Next::End,
                Ok(Piece::Failed(e)) => return Next::Failed(e),
                Err(TryRecvError::Empty) => return Next::Wait,
                _ => return Next::Failed("The files cannot be read.".into()),
            }
        }
        Next::Data(&self.data)
    }

    /// The next data of the file, at most this much.
    pub fn next_data(&mut self, most: usize) -> Next<'_> {
        if self.has_header || self.current.is_none() {
            return Next::Gone;
        }
        if self.at == self.data.len() && !self.at_end {
            match self.pieces.try_recv() {
                Ok(Piece::Data(data)) => (self.data, self.at) = (data, 0),
                Ok(Piece::EndOfFile) => self.at_end = true,
                Ok(Piece::Failed(e)) => return Next::Failed(e),
                Err(TryRecvError::Empty) => return Next::Wait,
                _ => return Next::Failed("The files cannot be read.".into()),
            }
        }
        if self.at_end {
            return Next::End;
        }
        let end = self.data.len().min(self.at + most);
        Next::Data(&self.data[self.at..end])
    }

    /// The machine has this much of what it got last.
    pub fn take(&mut self, size: usize) {
        if self.has_header {
            self.has_header = false;
            (self.data, self.at, self.at_end) = (Vec::new(), 0, false);
        } else {
            self.at += size;
            self.progress.sent += size as u64;
        }
    }

    /// The machine is done with a folder or file, which it tells with Windows' error number.
    pub fn finish_entry(&mut self, error: u32) -> Result<(), String> {
        match self.current.take() {
            Some(name) if error != 0 => {
                let reason = io::Error::from_raw_os_error(error as i32);
                Err(format!("\"{name}\" cannot be saved in the machine: {reason}"))
            }
            Some(_) => {
                self.progress.done += u32::from(self.at_end);
                Ok(())
            }
            None => Ok(()),
        }
    }
}

/// A folder or file, with its place in the machine
struct Found {
    path: PathBuf,
    name: PathBuf,
    is_folder: bool,
}

fn read_all(paths: &[PathBuf], sender: &SyncSender<Piece>) -> Result<(), String> {
    let mut found = Vec::new();
    let mut total = 0;
    for path in paths {
        let name = path.file_name().ok_or("A whole drive cannot be copied. Choose its files.")?;
        find(path, Path::new(name), &mut found, &mut total)?;
    }
    // Sending only fails if the user has stopped it.
    let send = |piece| sender.send(piece).map_err(|_| String::new());
    let count = found.iter().filter(|found| !found.is_folder).count() as u32;
    send(Piece::Total { size: total, count })?;
    for Found { path, name, is_folder } in found {
        let explain = |e| unreadable(&path, e);
        let file = if is_folder { None } else { Some(File::open(&path).map_err(explain)?) };
        let data = match &file {
            Some(file) => file.metadata(),
            None => fs::metadata(&path),
        };
        let data = data.map_err(explain)?;
        let size = if is_folder { 0 } else { data.len() };
        let mut header = u32::from(!is_folder).to_le_bytes().to_vec();
        header.extend(size.to_le_bytes());
        header.extend(data.last_write_time().to_le_bytes());
        header.extend(name.as_os_str().encode_wide().chain([0]).flat_map(u16::to_le_bytes));
        send(Piece::Entry { name: name.display().to_string(), header })?;
        let Some(file) = file else { continue };
        // Never more than was announced, should the file grow.
        let mut file = file.take(size);
        let mut left = size;
        while left > 0 {
            let mut piece = vec![0; left.min(PIECE_SIZE as u64) as usize];
            file.read_exact(&mut piece).map_err(explain)?;
            left -= piece.len() as u64;
            send(Piece::Data(piece))?;
        }
        send(Piece::EndOfFile)?;
    }
    Ok(())
}

fn unreadable(path: &Path, e: io::Error) -> String {
    format!("\"{}\" cannot be read: {e}", path.display())
}

/// Lists a folder before what is in it.
fn find(path: &Path, name: &Path, found: &mut Vec<Found>, total: &mut u64) -> Result<(), String> {
    let explain = |e| unreadable(path, e);
    let data = fs::metadata(path).map_err(explain)?;
    let is_folder = data.is_dir();
    found.push(Found { path: path.into(), name: name.into(), is_folder });
    if !is_folder {
        *total += data.len();
        return Ok(());
    }
    for entry in fs::read_dir(path).map_err(explain)? {
        let entry = entry.map_err(explain)?;
        let is_link = entry.file_type().map_err(explain)?.is_symlink();
        // A link to a folder may lead back to this one.
        if !(is_link && entry.path().is_dir()) {
            find(&entry.path(), &name.join(entry.file_name()), found, total)?;
        }
    }
    Ok(())
}
