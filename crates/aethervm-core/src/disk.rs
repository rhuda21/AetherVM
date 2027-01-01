//! Disks in image files. Usually that is one raw file. For snapshots a disk can consist of layers:
//! at the bottom a raw file, and above it files that only have the clusters that were written since
//! the file below was frozen. Only the topmost layer ever changes.
//!
//! A layer has a header, a map with one bit for each cluster it has, and then the clusters, each at
//! the place that belongs to it. The file is sparse, so those that are missing take no space. The
//! map in the file never tells of a cluster before its data is safely on the PC's drive. If the PC
//! loses power, an entry is missing at worst, and only for what the system had not saved yet.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{ERROR_MORE_DATA, HANDLE};
use windows::Win32::System::Ioctl::{
    FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_SET_SPARSE,
};
use windows::Win32::System::IO::DeviceIoControl;

/// Frozen layers are in this folder beside the disk, named by numbers.
pub const LAYERS_FOLDER: &str = "layers";
const MAGIC: &[u8; 16] = b"AetherVM layer 1";
/// NTFS leaves out empty parts of this size.
const CLUSTER: u64 = 64 << 10;
/// Where the map starts, and the first cluster
const MAP_START: u64 = 4096;
const DATA_START: u64 = 16 << 20;
/// The largest disk whose map fits before the first cluster
const LARGEST: u64 = (DATA_START - MAP_START) * 8 * CLUSTER;
/// How much of the map is written at once
const MAP_BLOCK: usize = 4096;
/// More would mean that a layer is below itself.
const MOST_LAYERS: usize = 1000;
/// How often the map is saved if the system does not ask for it
const SAVE_TIME: Duration = Duration::from_secs(2);
/// Others may read the file but not write it: two writers would corrupt the file system.
const FILE_SHARE_READ: u32 = 1;

type Range = (u64, u64);

struct Header {
    size: u64,
    /// The number of the layer below
    below: u32,
}

impl Header {
    /// `None` for a raw file.
    fn read(file: &File) -> io::Result<Option<Self>> {
        let mut bytes = [0; 32];
        if file.metadata()?.len() < DATA_START {
            return Ok(None);
        }
        read_at(file, 0, &mut bytes)?;
        if &bytes[..16] != MAGIC {
            return Ok(None);
        }
        let size = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        if size == 0 || size > LARGEST {
            return Err(invalid("a layer of the disk is damaged"));
        }
        Ok(Some(Self { size, below: u32::from_le_bytes(bytes[24..28].try_into().unwrap()) }))
    }

    fn write(&self, file: &File) -> io::Result<()> {
        let mut bytes = [0; 32];
        bytes[..16].copy_from_slice(MAGIC);
        bytes[16..24].copy_from_slice(&self.size.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.below.to_le_bytes());
        write_at(file, 0, &bytes)
    }
}

/// Which clusters a layer has
#[derive(Clone)]
struct Map(Vec<u8>);

impl Map {
    fn empty(size: u64) -> Self {
        Self(vec![0; size.div_ceil(CLUSTER).div_ceil(8) as usize])
    }

    fn read(file: &File, size: u64) -> io::Result<Self> {
        let mut map = Self::empty(size);
        read_at(file, MAP_START, &mut map.0)?;
        Ok(map)
    }

    fn has(&self, cluster: u64) -> bool {
        self.0.get(cluster as usize / 8).is_some_and(|byte| byte >> (cluster % 8) & 1 != 0)
    }

    fn add(&mut self, cluster: u64) {
        self.0[cluster as usize / 8] |= 1 << (cluster % 8);
    }

    /// The parts of the disk that the layer has, one after the other
    fn ranges(&self, size: u64) -> Vec<Range> {
        let mut ranges: Vec<Range> = Vec::new();
        for cluster in (0..size.div_ceil(CLUSTER)).filter(|&cluster| self.has(cluster)) {
            let start = cluster * CLUSTER;
            let end = (start + CLUSTER).min(size);
            match ranges.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => ranges.push((start, end)),
            }
        }
        ranges
    }
}

/// A frozen layer
struct Layer {
    file: File,
    size: u64,
    /// `None` if it is raw and has everything
    map: Option<Map>,
}

impl Layer {
    fn open(file: File) -> io::Result<(Self, Option<u32>)> {
        Ok(match Header::read(&file)? {
            Some(Header { size, below }) => {
                let map = Some(Map::read(&file, size)?);
                (Self { file, size, map }, Some(below))
            }
            None => (Self { size: file.metadata()?.len(), file, map: None }, None),
        })
    }

    fn data_start(&self) -> u64 {
        if self.map.is_some() { DATA_START } else { 0 }
    }
}

struct Top {
    map: Map,
    /// Clusters the map in the file does not tell of yet
    unsaved: Vec<u64>,
}

struct Shared {
    file: File,
    /// `None` if the disk is a single raw file
    top: Option<Mutex<Top>>,
    /// The map as it is in the file. Only one can save at a time.
    saved: Mutex<Map>,
    /// The frozen layers, the highest first
    below: Vec<Layer>,
    size: u64,
}

/// An open disk. It can be used like a file of a fixed size.
pub struct Disk {
    shared: Arc<Shared>,
    position: u64,
}

/// All open disks that have a map to save.
static OPEN: Mutex<Vec<Weak<Shared>>> = Mutex::new(Vec::new());

/// Saves what is left to save. To be called before the program ends without closing its disks.
pub fn save_all() {
    let disks: Vec<_> = lock(&OPEN).iter().filter_map(Weak::upgrade).collect();
    for disk in disks {
        if let Err(e) = disk.save() {
            eprintln!("[AetherVM] Saving the disk failed: {e}");
        }
    }
}

impl Disk {
    pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        let file = options.read(true).write(!read_only).share_mode(FILE_SHARE_READ).open(path)?;
        Self::from_file(file, path, !read_only)
    }

    /// Opens a disk for reading, even while a machine uses it.
    pub fn look_into(path: &Path) -> io::Result<Self> {
        Self::from_file(File::open(path)?, path, false)
    }

    fn from_file(file: File, path: &Path, writes: bool) -> io::Result<Self> {
        let Some(header) = Header::read(&file)? else {
            let size = file.metadata()?.len();
            let saved = Mutex::new(Map(Vec::new()));
            let shared = Shared { file, top: None, saved, below: Vec::new(), size };
            return Ok(Self { shared: Arc::new(shared), position: 0 });
        };
        let map = Map::read(&file, header.size)?;
        let mut below = Vec::new();
        let mut next = Some(header.below);
        while let Some(number) = next {
            if below.len() == MOST_LAYERS {
                return Err(invalid("the layers of the disk are damaged"));
            }
            let path = layer_path(path, number);
            let missing = |e| io::Error::new(ErrorKind::Other, format!("{}: {e}", path.display()));
            let (layer, under) = Layer::open(File::open(&path).map_err(missing)?)?;
            below.push(layer);
            next = under;
        }
        let shared = Arc::new(Shared {
            file,
            saved: Mutex::new(map.clone()),
            top: Some(Mutex::new(Top { map, unsaved: Vec::new() })),
            below,
            size: header.size,
        });
        if writes {
            let disk = Arc::downgrade(&shared);
            let mut open = lock(&OPEN);
            open.retain(|disk| disk.strong_count() > 0);
            open.push(disk.clone());
            drop(open);
            thread::Builder::new().name("disk map".into()).spawn(move || save_regularly(&disk))?;
        }
        Ok(Self { shared, position: 0 })
    }

    pub fn size(&self) -> u64 {
        self.shared.size
    }

    /// Reads without regard to the position. Fails if that is beyond the end.
    pub fn read_at(&self, start: u64, data: &mut [u8]) -> io::Result<()> {
        if start.checked_add(data.len() as u64).is_none_or(|end| end > self.shared.size) {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.shared.read(start, data)
    }

    /// Returns when everything written so far is safely on the PC's drive.
    pub fn sync_data(&self) -> io::Result<()> {
        self.shared.save()
    }

    /// The parts that were ever written, as start and length. The rest is empty.
    pub fn written_ranges(&self) -> io::Result<Vec<(u64, u64)>> {
        let shared = &self.shared;
        let size = shared.size;
        let mut ranges = Vec::new();
        match &shared.top {
            Some(top) => ranges.extend(lock(top).map.ranges(size)),
            None => ranges.extend(allocated_ranges(&shared.file, size)?),
        }
        for layer in &shared.below {
            let size = layer.size.min(size);
            match &layer.map {
                Some(map) => ranges.extend(map.ranges(size)),
                None => ranges.extend(allocated_ranges(&layer.file, size)?),
            }
        }
        ranges.sort_unstable();
        let mut joined: Vec<Range> = Vec::new();
        for (start, end) in ranges {
            match joined.last_mut() {
                Some(last) if last.1 >= start => last.1 = last.1.max(end),
                _ => joined.push((start, end)),
            }
        }
        Ok(joined.into_iter().map(|(start, end)| (start, end - start)).collect())
    }
}

impl Read for Disk {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let left = self.shared.size.saturating_sub(self.position);
        let count = left.min(data.len() as u64) as usize;
        self.shared.read(self.position, &mut data[..count])?;
        self.position += count as u64;
        Ok(count)
    }
}

impl Write for Disk {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let left = self.shared.size.saturating_sub(self.position);
        let count = left.min(data.len() as u64) as usize;
        self.shared.write(self.position, &data[..count])?;
        self.position += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Disk {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let place = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.shared.size.checked_add_signed(by),
            SeekFrom::Current(by) => self.position.checked_add_signed(by),
        };
        self.position = place.ok_or(ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let has_unsaved = self.top.as_ref().is_some_and(|top| !lock(top).unsaved.is_empty());
        if has_unsaved {
            if let Err(e) = self.save() {
                eprintln!("[AetherVM] Saving the disk failed: {e}");
            }
        }
    }
}

impl Shared {
    fn read(&self, start: u64, data: &mut [u8]) -> io::Result<()> {
        match &self.top {
            Some(top) => self.read_layers(&lock(top).map, start, data),
            None => read_at(&self.file, start, data),
        }
    }

    /// Reads each part from the highest layer that has it.
    fn read_layers(&self, map: &Map, start: u64, data: &mut [u8]) -> io::Result<()> {
        const TOP: usize = usize::MAX;
        let owner = |cluster: u64| {
            if map.has(cluster) {
                return Some(TOP);
            }
            self.below.iter().position(|layer| match &layer.map {
                Some(map) => map.has(cluster),
                None => cluster * CLUSTER < layer.size,
            })
        };
        let end = start + data.len() as u64;
        let mut at = start;
        while at < end {
            let from = owner(at / CLUSTER);
            let mut stop = (at / CLUSTER + 1) * CLUSTER;
            while stop < end && owner(stop / CLUSTER) == from {
                stop += CLUSTER;
            }
            let stop = stop.min(end);
            let part = &mut data[(at - start) as usize..(stop - start) as usize];
            match from {
                Some(TOP) => read_at(&self.file, DATA_START + at, part)?,
                Some(i) => {
                    // The disk may have been enlarged since, in the middle of a cluster.
                    let layer = &self.below[i];
                    let there = layer.size.saturating_sub(at).min(part.len() as u64) as usize;
                    let (there, beyond) = part.split_at_mut(there);
                    read_at(&layer.file, layer.data_start() + at, there)?;
                    beyond.fill(0);
                }
                None => part.fill(0),
            }
            at = stop;
        }
        Ok(())
    }

    fn write(&self, start: u64, data: &[u8]) -> io::Result<()> {
        let Some(top) = &self.top else { return write_at(&self.file, start, data) };
        let mut top = lock(top);
        let end = start + data.len() as u64;
        let mut at = start;
        while at < end {
            let cluster = at / CLUSTER;
            // Clusters that are there or are replaced completely can be written in one go.
            let is_simple = |top: &Top, cluster: u64| {
                let first = cluster * CLUSTER;
                let is_whole = start <= first && (first + CLUSTER).min(self.size) <= end;
                is_whole || top.map.has(cluster)
            };
            let mut stop = (cluster + 1) * CLUSTER;
            if is_simple(&top, cluster) {
                while stop < end && is_simple(&top, stop / CLUSTER) {
                    stop += CLUSTER;
                }
                let stop = stop.min(end);
                let part = &data[(at - start) as usize..(stop - start) as usize];
                write_at(&self.file, DATA_START + at, part)?;
                at = stop;
            } else {
                // The rest of the cluster comes from below.
                let first = cluster * CLUSTER;
                let mut whole = vec![0; ((first + CLUSTER).min(self.size) - first) as usize];
                self.read_layers(&top.map, first, &mut whole)?;
                let stop = stop.min(end);
                let part = &data[(at - start) as usize..(stop - start) as usize];
                whole[(at - first) as usize..][..part.len()].copy_from_slice(part);
                write_at(&self.file, DATA_START + first, &whole)?;
                at = stop;
            }
            for cluster in cluster..at.div_ceil(CLUSTER) {
                if !top.map.has(cluster) {
                    top.map.add(cluster);
                    top.unsaved.push(cluster);
                }
            }
        }
        Ok(())
    }

    /// Puts everything on the PC's drive: first the data, and only then the map that tells of it.
    fn save(&self) -> io::Result<()> {
        // Also waits for another one who saves right now, perhaps what this one is asked for.
        let mut saved = lock(&self.saved);
        let clusters =
            self.top.as_ref().map(|top| std::mem::take(&mut lock(top).unsaved)).unwrap_or_default();
        let result = self.file.sync_data().and_then(|()| {
            if clusters.is_empty() {
                return Ok(());
            }
            clusters.iter().for_each(|&cluster| saved.add(cluster));
            write_map(&self.file, &saved, &clusters)?;
            self.file.sync_data()
        });
        if let (Err(_), Some(top)) = (&result, &self.top) {
            lock(top).unsaved.extend(clusters);
        }
        result
    }
}

/// Saves the map of a disk now and then, until the disk is closed.
fn save_regularly(disk: &Weak<Shared>) {
    loop {
        thread::sleep(SAVE_TIME);
        let Some(disk) = disk.upgrade() else { return };
        let has_unsaved = disk.top.as_ref().is_some_and(|top| !lock(top).unsaved.is_empty());
        if has_unsaved {
            if let Err(e) = disk.save() {
                eprintln!("[AetherVM] Saving the disk failed: {e}");
            }
        }
    }
}

/// Writes the parts of a map that these clusters are in.
fn write_map(file: &File, map: &Map, clusters: &[u64]) -> io::Result<()> {
    let mut blocks: Vec<_> = clusters.iter().map(|it| *it as usize / 8 / MAP_BLOCK).collect();
    blocks.sort_unstable();
    blocks.dedup();
    for block in blocks {
        let start = block * MAP_BLOCK;
        let part = &map.0[start..(start + MAP_BLOCK).min(map.0.len())];
        write_at(file, MAP_START + start as u64, part)?;
    }
    Ok(())
}

pub fn layer_path(disk: &Path, number: u32) -> PathBuf {
    let folder = disk.parent().unwrap_or(Path::new(""));
    folder.join(LAYERS_FOLDER).join(format!("{number}.img"))
}

/// How large the disk is for the machine, which may be using it.
pub fn size(path: &Path) -> io::Result<u64> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    Ok(Header::read(&file)?.map_or(len, |header| header.size))
}

/// The number of the layer below this file. `None` for a raw file.
pub fn below(path: &Path) -> io::Result<Option<u32>> {
    Ok(Header::read(&File::open(path)?)?.map(|header| header.below))
}

/// Makes an empty layer in a new file, for a disk of this size, above the layer with this number.
pub fn create_layer(path: &Path, below: u32, size: u64) -> io::Result<()> {
    if size == 0 || size > LARGEST {
        return Err(invalid("the disk is too large for snapshots"));
    }
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
    let _ = control(&file, FSCTL_SET_SPARSE, None, &mut []); // It only takes more space otherwise.
    file.set_len(DATA_START + size.next_multiple_of(CLUSTER))?;
    Header { size, below }.write(&file)?;
    file.sync_all()
}

/// Makes a disk that nobody uses larger. The new part is empty.
pub fn enlarge(path: &Path, size: u64) -> io::Result<()> {
    let file = OpenOptions::new().read(true).write(true).share_mode(0).open(path)?;
    match Header::read(&file)? {
        Some(header) if size > header.size => {
            if size > LARGEST {
                return Err(invalid("a disk with snapshots cannot be that large"));
            }
            file.set_len(DATA_START + size.next_multiple_of(CLUSTER))?;
            Header { size, ..header }.write(&file)?;
            file.sync_all()
        }
        None if size > file.metadata()?.len() => file.set_len(size),
        _ => Ok(()),
    }
}

/// Copies a file exactly, and leaves out its empty parts where the drive allows it. `progress` gets the
/// number of bytes that were just copied, and says whether to go on.
pub fn copy_file(
    source: &Path,
    target: &Path,
    mut progress: impl FnMut(u64) -> bool,
) -> io::Result<()> {
    const PART: u64 = 4 << 20;
    let source = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(source)?;
    let target = OpenOptions::new().read(true).write(true).create_new(true).open(target)?;
    let size = source.metadata()?.len();
    let _ = control(&target, FSCTL_SET_SPARSE, None, &mut []); // It only takes more space otherwise.
    target.set_len(size)?;
    // Not every drive can tell which parts are empty.
    let ranges = allocated_ranges(&source, size).unwrap_or_else(|_| vec![(0, size)]);
    let mut buffer = vec![0; PART as usize];
    for (mut at, end) in ranges {
        while at < end {
            let part = &mut buffer[..(end - at).min(PART) as usize];
            read_at(&source, at, part)?;
            write_at(&target, at, part)?;
            at += part.len() as u64;
            if !progress(part.len() as u64) {
                return Err(ErrorKind::Interrupted.into());
            }
        }
    }
    target.set_modified(source.metadata()?.modified()?)?;
    target.sync_all()
}

/// Puts what the layer `above` has into the one with the number `below`, which then takes its
/// place. No other layer may be above that one. `progress` gets the share that is done, and says
/// whether to go on. The disk stays the same all the time, even if this is cut off.
pub fn merge(
    above: &Path,
    disk: &Path,
    below: u32,
    mut progress: impl FnMut(f32) -> bool,
) -> io::Result<()> {
    let target_path = layer_path(disk, below);
    let open = |path: &Path| {
        OpenOptions::new().read(true).write(true).share_mode(FILE_SHARE_READ).open(path)
    };
    let source = open(above)?;
    let header = Header::read(&source)?.filter(|header| header.below == below);
    let size = header.ok_or_else(|| invalid("the layers do not belong together"))?.size;
    enlarge(&target_path, size)?;
    let ranges = Map::read(&source, size)?.ranges(size);
    let (mut target, under) = Layer::open(open(&target_path)?)?;
    let total: u64 = ranges.iter().map(|(start, end)| end - start).sum();
    let mut done = 0;
    let mut buffer = vec![0; 4 << 20];
    let mut clusters = Vec::new();
    for (mut at, end) in ranges {
        clusters.extend(at / CLUSTER..end.div_ceil(CLUSTER));
        while at < end {
            let part = &mut buffer[..(end - at).min(4 << 20) as usize];
            read_at(&source, DATA_START + at, part)?;
            write_at(&target.file, target.data_start() + at, part)?;
            at += part.len() as u64;
            done += part.len() as u64;
            if !progress(done as f32 / total as f32) {
                return Err(ErrorKind::Interrupted.into());
            }
        }
    }
    target.file.sync_all()?;
    if let Some(map) = &mut target.map {
        clusters.iter().for_each(|&cluster| map.add(cluster));
        write_map(&target.file, map, &clusters)?;
        target.file.sync_all()?;
    }
    debug_assert_eq!(under.is_some(), target.map.is_some());
    drop((source, target));
    fs::rename(target_path, above)
}

/// The parts of a raw file that take space on the PC's drive, as start and end.
fn allocated_ranges(file: &File, size: u64) -> io::Result<Vec<Range>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < size {
        let rest = FILE_ALLOCATED_RANGE_BUFFER {
            FileOffset: start as i64,
            Length: (size - start) as i64,
        };
        let mut found = [FILE_ALLOCATED_RANGE_BUFFER::default(); 512];
        let (count, has_more) =
            control(file, FSCTL_QUERY_ALLOCATED_RANGES, Some(&rest), &mut found)?;
        for range in &found[..count] {
            let (from, length) = (range.FileOffset as u64, range.Length as u64);
            ranges.push((from, (from + length).min(size)));
            start = from + length;
        }
        if !has_more || count == 0 {
            break;
        }
    }
    Ok(ranges)
}

/// Asks the file system something. Returns the number of answers, and whether there are more.
fn control(
    file: &File,
    code: u32,
    question: Option<&FILE_ALLOCATED_RANGE_BUFFER>,
    answers: &mut [FILE_ALLOCATED_RANGE_BUFFER],
) -> io::Result<(usize, bool)> {
    let mut returned = 0;
    let result = unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            code,
            question.map(|it| it as *const _ as *const _),
            question.map_or(0, |it| size_of_val(it) as u32),
            (!answers.is_empty()).then_some(answers.as_mut_ptr().cast()),
            size_of_val(answers) as u32,
            Some(&mut returned),
            None,
        )
    };
    let has_more = match result {
        Ok(()) => false,
        Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => true,
        Err(e) => return Err(e.into()),
    };
    Ok((returned as usize / size_of::<FILE_ALLOCATED_RANGE_BUFFER>(), has_more))
}

fn read_at(file: &File, mut at: u64, mut data: &mut [u8]) -> io::Result<()> {
    while !data.is_empty() {
        let count = file.seek_read(data, at)?;
        if count == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        data = &mut data[count..];
        at += count as u64;
    }
    Ok(())
}

fn write_at(file: &File, mut at: u64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let count = file.seek_write(data, at)?;
        if count == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        data = &data[count..];
        at += count as u64;
    }
    Ok(())
}

fn invalid(text: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, text)
}

/// A thread that crashed leaves nothing half done here.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: usize = 5 * CLUSTER as usize + 512;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("aethervm {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join(LAYERS_FOLDER)).unwrap();
        folder
    }

    fn read_all(path: &Path) -> Vec<u8> {
        let mut data = Vec::new();
        Disk::look_into(path).unwrap().read_to_end(&mut data).unwrap();
        data
    }

    fn freeze(disk: &Path, number: u32) {
        fs::rename(disk, layer_path(disk, number)).unwrap();
        create_layer(disk, number, size(&layer_path(disk, number)).unwrap()).unwrap();
    }

    /// Changes the disk and `expected` in many places, small and large.
    fn scribble(disk: &mut Disk, expected: &mut [u8], seed: &mut u64) {
        let mut random = |below: usize| {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (*seed >> 33) as usize % below
        };
        for _ in 0..12 {
            let start = random(expected.len() / 512) * 512;
            let most = if random(3) == 0 { 3 * CLUSTER as usize } else { 4096 };
            let length = ((random(most) / 512 + 1) * 512).min(expected.len() - start);
            let value = random(255) as u8 + 1;
            expected[start..start + length].fill(value);
            disk.seek(SeekFrom::Start(start as u64)).unwrap();
            disk.write_all(&vec![value; length]).unwrap();
        }
    }

    #[test]
    fn layers_keep_every_state() {
        let folder = folder("layers");
        let path = folder.join("disk.img");
        let mut expected = vec![0; SIZE];
        fs::write(&path, &expected).unwrap();
        let mut states = Vec::new();
        let mut seed = 7;
        for number in 1..=4 {
            let mut disk = Disk::open(&path, false).unwrap();
            assert_eq!(disk.size(), expected.len() as u64);
            scribble(&mut disk, &mut expected, &mut seed);
            let mut now = Vec::new();
            disk.rewind().unwrap();
            disk.read_to_end(&mut now).unwrap();
            assert!(now == expected);
            // Nobody else may write it meanwhile.
            assert!(Disk::open(&path, false).is_err() && Disk::look_into(&path).is_ok());
            drop(disk);
            assert!(read_all(&path) == expected);
            states.push(expected.clone());
            freeze(&path, number);
            assert!(read_all(&path) == expected);
            if number == 2 {
                expected.resize(SIZE + 3 * CLUSTER as usize, 0);
                enlarge(&path, expected.len() as u64).unwrap();
            }
        }
        for (i, state) in states.iter().enumerate() {
            create_layer(&folder.join("old.img"), i as u32 + 1, state.len() as u64).unwrap();
            assert!(read_all(&folder.join("old.img")) == *state);
        }
        // What was never written is not told of, and nothing is left out.
        let ranges = Disk::look_into(&path).unwrap().written_ranges().unwrap();
        let mut copy = vec![0; expected.len()];
        for (start, length) in ranges {
            let range = start as usize..(start + length) as usize;
            copy[range.clone()].copy_from_slice(&expected[range]);
        }
        assert!(copy == expected);

        // Merging from the top, the middle and into the raw file at the bottom
        assert!(merge(&layer_path(&path, 3), &path, 2, |_| false).is_err());
        assert!(read_all(&path) == expected);
        merge(&layer_path(&path, 3), &path, 2, |_| true).unwrap();
        assert!(read_all(&path) == expected && !layer_path(&path, 2).exists());
        assert!(merge(&path, &path, 3, |_| true).is_err()); // Not directly below
        merge(&layer_path(&path, 3), &path, 1, |_| true).unwrap();
        assert!(read_all(&path) == expected);
        assert_eq!(below(&layer_path(&path, 3)).unwrap(), None);
        merge(&layer_path(&path, 4), &path, 3, |_| true).unwrap();
        merge(&path, &path, 4, |_| true).unwrap();
        assert!(fs::read(&path).unwrap() == expected);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_map_only_tells_of_what_is_saved() {
        let folder = folder("map");
        let path = folder.join("disk.img");
        fs::write(&path, vec![1; SIZE]).unwrap();
        freeze(&path, 1);
        let mut disk = Disk::open(&path, false).unwrap();
        disk.write_all(&[2; 512]).unwrap();
        disk.sync_data().unwrap();
        disk.write_all(&[3; 512]).unwrap(); // Same cluster
        disk.seek(SeekFrom::Start(2 * CLUSTER)).unwrap();
        disk.write_all(&[4; 512]).unwrap();
        // As after a power cut
        let after = read_all(&path);
        assert_eq!((after[0], after[600], after[2 * CLUSTER as usize]), (2, 3, 1));
        save_all();
        let after = read_all(&path);
        assert_eq!((after[2 * CLUSTER as usize], after[2 * CLUSTER as usize + 512]), (4, 1));
        assert_eq!(size(&path).unwrap(), SIZE as u64);
        disk.seek(SeekFrom::End(0)).unwrap();
        assert!(disk.write_all(&[1]).is_err());
        drop(disk);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn damaged_layers_are_noticed() {
        let folder = folder("damaged");
        let path = folder.join("disk.img");
        fs::write(&path, vec![1; SIZE]).unwrap();
        freeze(&path, 1);
        // A layer that is below itself
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        Header { size: SIZE as u64, below: 2 }.write(&file).unwrap();
        drop(file);
        fs::copy(&path, layer_path(&path, 2)).unwrap();
        assert!(Disk::look_into(&path).is_err());
        fs::remove_file(layer_path(&path, 2)).unwrap();
        let error = Disk::look_into(&path).err().unwrap().to_string();
        assert!(error.contains("2.img"));
        fs::remove_dir_all(folder).unwrap();
    }
}
