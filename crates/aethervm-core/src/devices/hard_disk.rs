//! A SATA or IDE hard disk in an image file. Every system has a driver for one, unlike for
//! virtio-blk.

use crate::disk::Disk;
use crate::memory::GuestMemory;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::{self, JoinHandle};

const SECTOR_SIZE: u64 = 512;

pub const ERROR_ABORTED: u8 = 0x04;
const ERROR_NOT_FOUND: u8 = 0x10;
const ERROR_DATA: u8 = 0x40;

/// Where a command's data goes or comes from: address and size of each part
pub type Parts = Vec<(u64, u32)>;

/// What a command leads to.
pub enum Answer {
    /// How many bytes were moved to or from memory
    Moved(u32),
    /// Data for the system, sent in the old way that announces it
    Data(Vec<u8>),
    /// Nothing but this in the register for the number of sectors
    Done(u8),
}

/// What the disk's thread can do. Numbers are those of sectors.
enum Work {
    Read { first: u64, size: usize },
    Write { first: u64, data: Vec<u8>, is_final: bool },
    /// Saves what Windows still has in memory.
    Flush,
}

/// What became of it: the data that was read, or the value for the error register
type Outcome = Result<Vec<u8>, u8>;

/// Whether a command is done already.
pub enum Start {
    Done(Answer),
    /// `finish` has the answer later, which the disk announces.
    Running,
}

/// A thread does the work, since the file can take its time. The machine goes on meanwhile.
pub struct HardDisk {
    sectors: u64,
    /// Always there, except while it is dropped
    work: Option<Sender<Work>>,
    outcomes: Receiver<Outcome>,
    thread: Option<JoinHandle<()>>,
    /// How many of the next outcomes nobody waits for any more
    abandoned: usize,
    /// Where the data of the running command goes, and its size
    running: Option<(Parts, u32)>,
}

impl HardDisk {
    /// `announce` is called on another thread whenever a command has ended.
    pub fn open(path: &Path, announce: impl Fn() + Send + 'static) -> io::Result<Self> {
        let mut file = Disk::open(path, false)?;
        let size = file.size();
        let sectors = size / SECTOR_SIZE;
        if sectors == 0 {
            return Err(io::Error::new(ErrorKind::InvalidData, "the disk image is empty"));
        }
        let (work, jobs) = channel();
        let (sender, outcomes) = channel();
        let thread = thread::Builder::new().name("hard disk".into()).spawn(move || {
            for job in jobs {
                if sender.send(carry_out(&mut file, job)).is_err() {
                    break;
                }
                announce();
            }
        })?;
        println!("[AetherVM] Attached disk: {} ({} MB)", path.display(), size >> 20);
        let (work, thread) = (Some(work), Some(thread));
        Ok(Self { sectors, work, outcomes, thread, abandoned: 0, running: None })
    }

    /// The largest geometry that old systems understand: cylinders, heads, and sectors of a track.
    pub fn geometry(&self) -> (u16, u16, u16) {
        ((self.sectors / (16 * 63)).clamp(1, 16383) as u16, 16, 63)
    }

    /// Reads sectors, and waits for that. Fails with the value for the error register.
    pub fn read(&mut self, first: u64, size: usize) -> Result<Vec<u8>, u8> {
        self.check(first, size as u64 / SECTOR_SIZE)?;
        self.wait_for(Work::Read { first, size })
    }

    /// Writes `data` to sectors, and waits for that. Fails with the value for the error register.
    pub fn write(&mut self, first: u64, data: Vec<u8>) -> Result<(), u8> {
        self.check(first, data.len() as u64 / SECTOR_SIZE)?;
        self.wait_for(Work::Write { first, data, is_final: false }).map(|_| ())
    }

    fn wait_for(&mut self, work: Work) -> Outcome {
        self.abandon();
        self.send(work)?;
        for _ in 0..std::mem::take(&mut self.abandoned) {
            let _ = self.outcomes.recv();
        }
        self.outcomes.recv().unwrap_or(Err(ERROR_DATA))
    }

    fn send(&self, work: Work) -> Result<(), u8> {
        let sent = self.work.as_ref().is_some_and(|sender| sender.send(work).is_ok());
        if sent { Ok(()) } else { Err(ERROR_DATA) }
    }

    /// Forgets the running command. What it writes still gets to the disk.
    pub fn abandon(&mut self) {
        self.abandoned += usize::from(self.running.take().is_some());
    }

    /// The answer to the running command, once there is one.
    pub fn finish(&mut self, mem: &GuestMemory) -> Option<Result<Answer, u8>> {
        while self.abandoned > 0 {
            let _ = self.outcomes.try_recv().ok()?;
            self.abandoned -= 1;
        }
        self.running.as_ref()?;
        let outcome = match self.outcomes.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(ERROR_DATA),
        };
        let (parts, size) = self.running.take()?;
        Some(outcome.map(|data| {
            let mut rest = &data[..];
            for (address, len) in parts {
                let (part, after) = rest.split_at(rest.len().min(len as usize));
                mem.write_bytes(address as usize, part);
                rest = after;
            }
            if size == 0 { Answer::Done(0) } else { Answer::Moved(size) }
        }))
    }

    /// Begins a command from its frame. Fails with the value for the error register.
    pub fn start(
        &mut self,
        frame: &[u8; 20],
        parts: &Parts,
        mem: &GuestMemory,
    ) -> Result<Start, u8> {
        self.abandon();
        let short = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7] & 0x0F]) as u64;
        let long = u64::from_le_bytes([
            frame[4], frame[5], frame[6], frame[8], frame[9], frame[10], 0, 0,
        ]);
        // Zero stands for one more than fits.
        let few = if frame[12] == 0 { 256 } else { frame[12] as u64 };
        let many = match u16::from_le_bytes([frame[12], frame[13]]) {
            0 => 0x1_0000,
            count => count as u64,
        };
        let done = |answer| Ok(Start::Done(answer));
        match frame[2] {
            // Old and new, and with or without DMA, which makes no difference here
            0x20 | 0x21 | 0xC4 | 0xC8 => self.start_reading(short, few, parts, mem),
            0x24 | 0x25 | 0x29 => self.start_reading(long, many, parts, mem),
            0x30 | 0x31 | 0xC5 | 0xCA => self.start_writing(short, few, parts, mem, false),
            0x34 | 0x35 | 0x39 => self.start_writing(long, many, parts, mem, false),
            0x3D => self.start_writing(long, many, parts, mem, true),
            0x40 | 0x41 => self.check(short, few).and_then(|_| done(Answer::Done(0))),
            0x42 => self.check(long, many).and_then(|_| done(Answer::Done(0))),
            0xE7 | 0xEA => {
                self.send(Work::Flush)?;
                self.running = Some((Vec::new(), 0));
                Ok(Start::Running)
            }
            0xEC => done(Answer::Data(self.identity())),
            0xE5 | 0x98 => done(Answer::Done(0xFF)), // Not asleep
            // Settings, old geometry, sectors at once, sleeping
            0xEF | 0x91 | 0xC6 | 0x10 | 0xE0..=0xE3 | 0xE6 => done(Answer::Done(0)),
            _ => Err(ERROR_ABORTED),
        }
    }

    fn check(&self, first: u64, count: u64) -> Result<(), u8> {
        let fits = first.checked_add(count).is_some_and(|end| end <= self.sectors);
        if fits { Ok(()) } else { Err(ERROR_NOT_FOUND) }
    }

    fn start_reading(
        &mut self,
        first: u64,
        count: u64,
        parts: &Parts,
        mem: &GuestMemory,
    ) -> Result<Start, u8> {
        self.check(first, count)?;
        let parts = take_parts(parts, count * SECTOR_SIZE, mem)?;
        let size = (count * SECTOR_SIZE) as usize;
        self.send(Work::Read { first, size })?;
        self.running = Some((parts, size as u32));
        Ok(Start::Running)
    }

    fn start_writing(
        &mut self,
        first: u64,
        count: u64,
        parts: &Parts,
        mem: &GuestMemory,
        is_final: bool,
    ) -> Result<Start, u8> {
        self.check(first, count)?;
        let size = (count * SECTOR_SIZE) as usize;
        let mut data = vec![0; size];
        let mut rest = &mut data[..];
        for (address, len) in take_parts(parts, size as u64, mem)? {
            let (part, after) = rest.split_at_mut(len as usize);
            mem.read_bytes(address as usize, part);
            rest = after;
        }
        self.send(Work::Write { first, data, is_final })?;
        self.running = Some((Vec::new(), size as u32));
        Ok(Start::Running)
    }

    /// What the disk says about itself.
    pub fn identity(&self) -> Vec<u8> {
        let mut words = [0u16; 256];
        write_text(&mut words[10..20], "AETHERVM-DISK-1");
        write_text(&mut words[23..27], "1.0");
        write_text(&mut words[27..47], "AetherVM Hard Disk");
        words[0] = 0x0040; // Not removable
        (words[1], words[3], words[6]) = (16383, 16, 63); // The largest old geometry
        words[47] = 0x8010;
        words[49] = 0x0F00; // Sector numbers, and can write to memory itself
        words[50] = 0x4000;
        words[53] = 0x0007;
        (words[54], words[55], words[56]) = (16383, 16, 63);
        let old_size = 16383u32 * 16 * 63;
        (words[57], words[58]) = (old_size as u16, (old_size >> 16) as u16);
        words[59] = 0x0110;
        let short = self.sectors.min(0x0FFF_FFFF) as u32;
        (words[60], words[61]) = (short as u16, (short >> 16) as u16);
        words[63] = 0x0007;
        words[64] = 0x0003;
        words[65..69].fill(120);
        words[76] = 0x000E; // All SATA speeds, one command at a time
        words[80] = 0x01F0;
        // Write cache and sleeping; long sector numbers and saving the cache
        (words[82], words[83], words[84]) = (0x0028, 0x7400, 0x4000);
        (words[85], words[86], words[87]) = (0x0028, 0x3400, 0x4000);
        words[88] = 0x407F;
        for (i, word) in words[100..104].iter_mut().enumerate() {
            *word = (self.sectors >> (16 * i)) as u16;
        }
        words[217] = 1; // Does not turn, so nobody needs to defragment it
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }
}

impl Drop for HardDisk {
    fn drop(&mut self) {
        self.work = None; // Ends the thread after its work.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The parts that this much data needs, if they are in memory
fn take_parts(parts: &Parts, size: u64, mem: &GuestMemory) -> Result<Parts, u8> {
    let mut left = size;
    let mut taken = Vec::new();
    for &(address, len) in parts {
        let len = left.min(len as u64);
        if !mem.contains(address, len) {
            return Err(ERROR_ABORTED);
        }
        taken.push((address, len as u32));
        left -= len;
        if left == 0 {
            return Ok(taken);
        }
    }
    Err(ERROR_ABORTED) // Not enough room
}

fn carry_out(file: &mut Disk, work: Work) -> Outcome {
    let (what, first) = match &work {
        Work::Read { first, .. } => ("Reading", *first),
        Work::Write { first, .. } => ("Writing", *first),
        Work::Flush => ("Saving", 0),
    };
    let result = (|| match work {
        Work::Read { first, size } => {
            let mut data = vec![0; size];
            file.seek(SeekFrom::Start(first * SECTOR_SIZE))?;
            file.read_exact(&mut data)?;
            Ok(data)
        }
        Work::Write { first, data, is_final } => {
            file.seek(SeekFrom::Start(first * SECTOR_SIZE))?;
            file.write_all(&data)?;
            if is_final {
                file.sync_data()?;
            }
            Ok(Vec::new())
        }
        Work::Flush => file.sync_data().map(|()| Vec::new()),
    })();
    result.map_err(|e: io::Error| {
        eprintln!("[AetherVM] {what} the disk at sector {first} failed: {e}");
        ERROR_DATA
    })
}

/// Writes a text the way drives do: filled up with spaces, and with the letters of each pair
/// swapped.
pub fn write_text(words: &mut [u16], text: &str) {
    let padded = format!("{text:len$}", len = words.len() * 2);
    for (word, pair) in words.iter_mut().zip(padded.as_bytes().chunks(2)) {
        *word = u16::from_be_bytes([pair[0], pair[1]]);
    }
}
