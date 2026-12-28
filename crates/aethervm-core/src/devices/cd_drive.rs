//! A CD/DVD drive with a disc image in it. It understands the SCSI commands that such drives get,
//! no matter how they are connected.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const COMMAND_SIZE: usize = 16;
const SECTOR_SIZE: usize = 2048;
/// More than any system asks for at once
const MAX_TRANSFER: usize = 16 << 20;
/// A disc with data, in the drive's list of what it can handle
const PROFILE_DVD_ROM: u16 = 0x10;

/// Why a command failed: the general reason and the exact one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sense {
    pub key: u8,
    code: u8,
}

const NO_DISC: Sense = Sense { key: 2, code: 0x3A };
const READ_ERROR: Sense = Sense { key: 3, code: 0x11 };
/// Tells that there is another disc than before.
const DISC_CHANGED: Sense = Sense { key: 6, code: 0x28 };
const UNKNOWN_COMMAND: Sense = Sense { key: 5, code: 0x20 };
const OUT_OF_RANGE: Sense = Sense { key: 5, code: 0x21 };
const WRONG_FIELD: Sense = Sense { key: 5, code: 0x24 };

struct Disc {
    image: PathBuf,
    file: File,
    sectors: u32,
}

impl Disc {
    fn open(image: &Path) -> io::Result<Self> {
        let file = File::open(image)?;
        let size = file.metadata()?.len();
        let sectors = size.div_ceil(SECTOR_SIZE as u64).try_into();
        let sectors = sectors.ok().filter(|&count| count > 0);
        let sectors = sectors.ok_or(io::Error::new(ErrorKind::InvalidData, "not a disc image"))?;
        println!("[AetherVM] Disc in the drive: {} ({} MB)", image.display(), size >> 20);
        Ok(Self { image: image.into(), file, sectors })
    }
}

const NEW_DISC: u8 = 2;
const DISC_GONE: u8 = 3;

#[derive(Default)]
struct Tray {
    disc: Option<Disc>,
    /// The next command is told that there is another disc.
    is_new: bool,
    /// The same for those who ask what happened: `NEW_DISC`, `DISC_GONE` or nothing
    event: u8,
    /// Whether the system has locked the tray, as it uses the disc
    is_locked: bool,
}

/// Changes the disc of a drive while the machine runs.
#[derive(Clone, Default)]
pub struct DiscTray(Arc<Mutex<Tray>>, Arc<OnceLock<EjectHandler>>);

type EjectHandler = Box<dyn Fn() + Send + Sync>;

impl DiscTray {
    /// The image of the disc in the drive.
    pub fn disc(&self) -> Option<PathBuf> {
        self.0.lock().unwrap().disc.as_ref().map(|disc| disc.image.clone())
    }

    /// Puts a disc in, instead of the one that may be there.
    pub fn insert(&self, image: &Path) -> io::Result<()> {
        let disc = Some(Disc::open(image)?);
        *self.0.lock().unwrap() = Tray { disc, is_new: true, event: NEW_DISC, is_locked: false };
        Ok(())
    }

    /// Whether the system uses the disc, and would miss it.
    pub fn is_in_use(&self) -> bool {
        let tray = self.0.lock().unwrap();
        tray.is_locked && tray.disc.is_some()
    }

    pub fn eject(&self) {
        let mut tray = self.0.lock().unwrap();
        let event = if tray.disc.is_some() { DISC_GONE } else { tray.event };
        *tray = Tray { event, ..Tray::default() };
    }

    /// Calls this whenever the system itself has ejected a disc. Only the first one is used.
    pub fn on_eject(&self, handler: EjectHandler) {
        let _ = self.1.set(handler);
    }
}

pub struct CdDrive {
    tray: DiscTray,
    /// What went wrong last
    sense: Sense,
}

impl CdDrive {
    /// Makes a drive. Without an image it is empty.
    pub fn new(image: Option<&Path>) -> io::Result<Self> {
        let disc = image.map(Disc::open).transpose()?;
        let tray = Arc::new(Mutex::new(Tray { disc, ..Tray::default() }));
        let tray = DiscTray(tray, Arc::default());
        Ok(Self { tray, sense: Sense::default() })
    }

    pub fn tray(&self) -> DiscTray {
        self.tray.clone()
    }

    /// Carries out a command and returns its data.
    pub fn execute(&mut self, command: &[u8; COMMAND_SIZE]) -> Result<Vec<u8>, Sense> {
        const REQUEST_SENSE: u8 = 0x03;
        if command[0] == REQUEST_SENSE {
            let Sense { key, code } = std::mem::take(&mut self.sense);
            let mut data = vec![0; 18];
            (data[0], data[2], data[7], data[12]) = (0x70, key, 10, code);
            data.truncate(command[4] as usize);
            return Ok(data);
        }
        let mut tray = self.tray.0.lock().unwrap();
        let had_disc = tray.disc.is_some();
        let result = tray.run(command);
        let is_ejected = had_disc && tray.disc.is_none();
        drop(tray);
        if let Some(handler) = self.tray.1.get().filter(|_| is_ejected) {
            handler();
        }
        self.sense = result.as_ref().err().copied().unwrap_or_default();
        result
    }
}

impl Tray {
    fn run(&mut self, command: &[u8; COMMAND_SIZE]) -> Result<Vec<u8>, Sense> {
        const ABOUT_THE_DRIVE: [u8; 3] = [0x12, 0x46, 0x4A];
        if !ABOUT_THE_DRIVE.contains(&command[0]) && std::mem::take(&mut self.is_new) {
            return Err(DISC_CHANGED);
        }
        let half = |at: usize| u16::from_be_bytes([command[at], command[at + 1]]) as usize;
        let word = |at: usize| u32::from_be_bytes(command[at..at + 4].try_into().unwrap());
        let (mut data, limit) = match command[0] {
            0x00 => {
                self.disc()?; // Is it ready?
                (Vec::new(), 0)
            }
            0x12 => (inquiry(command)?, half(3)),
            0x1B => {
                if command[4] & 0b11 == 0b10 {
                    println!("[AetherVM] The disc was ejected.");
                    self.disc = None;
                }
                (Vec::new(), 0)
            }
            0x1E => {
                self.is_locked = command[4] & 1 != 0;
                (Vec::new(), 0)
            }
            0x25 => {
                ([self.disc()?.sectors - 1, SECTOR_SIZE as u32].map(u32::to_be_bytes).concat(), 8)
            }
            0x28 => (self.read(word(2), half(7))?, usize::MAX),
            0xA8 => (self.read(word(2), word(6) as usize)?, usize::MAX),
            0x43 => (self.contents(command)?, half(7)),
            0x46 => (self.abilities(), half(7)),
            0x4A => (self.event(command), half(7)),
            0x51 => {
                self.disc()?;
                // One finished session with one track
                let mut info = vec![0; 34];
                (info[1], info[2], info[3], info[4], info[5], info[6]) = (32, 0x0E, 1, 1, 1, 1);
                (info, half(7))
            }
            0x5A => (mode_page(command)?, half(7)),
            _ => return Err(UNKNOWN_COMMAND),
        };
        data.truncate(limit);
        Ok(data)
    }

    /// Fails if there is no disc.
    fn disc(&self) -> Result<&Disc, Sense> {
        self.disc.as_ref().ok_or(NO_DISC)
    }

    fn read(&self, first: u32, count: usize) -> Result<Vec<u8>, Sense> {
        let Disc { file, sectors, .. } = self.disc()?;
        let mut file: &File = file;
        let size = count.saturating_mul(SECTOR_SIZE);
        if size > MAX_TRANSFER || first as u64 + count as u64 > *sectors as u64 {
            return Err(OUT_OF_RANGE);
        }
        let mut data = Vec::with_capacity(size);
        let result = file.seek(SeekFrom::Start(first as u64 * SECTOR_SIZE as u64));
        if let Err(e) = result.and_then(|_| file.take(size as u64).read_to_end(&mut data)) {
            eprintln!("[AetherVM] Reading the disc at sector {first} failed: {e}");
            return Err(READ_ERROR);
        }
        data.resize(size, 0); // The last sector may be incomplete.
        Ok(data)
    }

    /// The table of contents: one track, and where it ends.
    fn contents(&self, command: &[u8; COMMAND_SIZE]) -> Result<Vec<u8>, Sense> {
        const END: u8 = 0xAA;
        let sectors = self.disc()?.sectors;
        let in_minutes = command[1] & 2 != 0;
        let format = if command[2] & 0xF != 0 { command[2] & 0xF } else { command[9] >> 6 };
        let address = |sector: u32| {
            if in_minutes {
                let frames = sector + 150;
                [0, (frames / 4500) as u8, (frames / 75 % 60) as u8, (frames % 75) as u8]
            } else {
                sector.to_be_bytes()
            }
        };
        let mut data = vec![0, 0, 1, 1];
        let mut add = |track, sector| {
            data.extend([0, 0x14, track, 0]); // Data track
            data.extend(address(sector));
        };
        match format {
            0 => {
                if command[6] <= 1 {
                    add(1, 0);
                }
                add(END, sectors);
            }
            1 => add(1, 0), // The last session
            _ => return Err(WRONG_FIELD),
        }
        let size = data.len() as u16 - 2;
        data[..2].copy_from_slice(&size.to_be_bytes());
        Ok(data)
    }

    fn abilities(&self) -> Vec<u8> {
        let profile = if self.disc.is_some() { PROFILE_DVD_ROM } else { 0 }.to_be_bytes();
        let mut data = vec![0, 0, 0, 0, 0, 0, profile[0], profile[1]];
        let known = PROFILE_DVD_ROM.to_be_bytes();
        // The list of profiles, with only this one
        data.extend([0, 0, 3, 4, known[0], known[1], self.disc.is_some() as u8, 0]);
        data.extend([0, 1, 7, 8, 0, 0, 0, 7, 1, 0, 0, 0]); // Core: connected by SATA
        data.extend([0, 3, 7, 4, 0x29, 0, 0, 0]); // Removable: tray that can be locked
        let size = data.len() as u32 - 4;
        data[..4].copy_from_slice(&size.to_be_bytes());
        data
    }

    fn event(&mut self, command: &[u8; COMMAND_SIZE]) -> Vec<u8> {
        const MEDIA: u8 = 4;
        const MEDIA_MASK: u8 = 1 << MEDIA;
        if command[4] & MEDIA_MASK == 0 {
            return vec![0, 2, 0x80, MEDIA_MASK]; // Nothing of that
        }
        let has_disc = if self.disc.is_some() { 2 } else { 0 };
        let event = std::mem::take(&mut self.event);
        vec![0, 6, MEDIA, MEDIA_MASK, event, has_disc, 0, 0]
    }
}

fn inquiry(command: &[u8; COMMAND_SIZE]) -> Result<Vec<u8>, Sense> {
    const VITAL_DATA: u8 = 1;
    if command[1] & VITAL_DATA != 0 {
        return if command[2] == 0 { Ok(vec![5, 0, 0, 1, 0]) } else { Err(WRONG_FIELD) };
    }
    let mut data = vec![5, 0x80, 5, 0x32, 31, 0, 0, 0]; // Drive with removable discs
    data.extend(b"AetherVMDVD Drive       1.0 ");
    Ok(data)
}

fn mode_page(command: &[u8; COMMAND_SIZE]) -> Result<Vec<u8>, Sense> {
    let mut data = vec![0; 8];
    match command[2] & 0x3F {
        0x01 => data.extend([1, 6, 0, 5, 0, 0, 0, 0]), // Error recovery
        0x2A | 0x3F => {
            let mut page = [0; 20];
            // Reads CDs and DVDs, has a tray that locks and ejects
            (page[0], page[1], page[2], page[6]) = (0x2A, 18, 0x3B, 0x29);
            data.extend(page);
        }
        _ => return Err(WRONG_FIELD),
    }
    data[1] = data.len() as u8 - 2;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(bytes: &[u8]) -> [u8; COMMAND_SIZE] {
        let mut command = [0; COMMAND_SIZE];
        command[..bytes.len()].copy_from_slice(bytes);
        command
    }

    #[test]
    fn reads_a_disc_and_ejects_it() {
        let image = std::env::temp_dir().join(format!("aethervm disc {}", std::process::id()));
        let mut contents = vec![1; SECTOR_SIZE];
        contents.extend([2; 100]);
        std::fs::write(&image, contents).unwrap();
        let mut drive = CdDrive::new(Some(&image)).unwrap();
        let size = drive.execute(&command(&[0x25])).unwrap();
        assert_eq!(size, [0, 0, 0, 1, 0, 0, 8, 0]);
        let last = drive.execute(&command(&[0x28, 0, 0, 0, 0, 1, 0, 0, 1])).unwrap();
        assert_eq!((last.len(), last[99], last[100]), (SECTOR_SIZE, 2, 0));
        let beyond = drive.execute(&command(&[0x28, 0, 0, 0, 0, 1, 0, 0, 2]));
        assert_eq!(beyond, Err(OUT_OF_RANGE));
        let sense = drive.execute(&command(&[3, 0, 0, 0, 18])).unwrap();
        assert_eq!((sense[2], sense[12]), (5, 0x21));
        let contents = drive.execute(&command(&[0x43, 0, 0, 0, 0, 0, 0, 0, 12])).unwrap();
        assert_eq!(contents, [0, 18, 1, 1, 0, 0x14, 1, 0, 0, 0, 0, 0]);
        let ejected = Arc::new(Mutex::new(0));
        let count = Arc::clone(&ejected);
        drive.tray().on_eject(Box::new(move || *count.lock().unwrap() += 1));
        for _ in 0..2 {
            drive.execute(&command(&[0x1B, 0, 0, 0, 2])).unwrap();
        }
        assert_eq!(*ejected.lock().unwrap(), 1);
        assert_eq!(drive.execute(&command(&[0])), Err(NO_DISC));
        // Another disc is announced once.
        let tray = drive.tray();
        assert_eq!(tray.disc(), None);
        tray.insert(&image).unwrap();
        let ask_events = command(&[0x4A, 1, 0, 0, 1 << 4, 0, 0, 0, 8]);
        assert_eq!(drive.execute(&ask_events).unwrap()[4..6], [2, 2]);
        assert_eq!(drive.execute(&ask_events).unwrap()[4..6], [0, 2]);
        assert_eq!(drive.execute(&command(&[0])), Err(DISC_CHANGED));
        assert_eq!(drive.execute(&command(&[0])), Ok(vec![]));
        drive.execute(&command(&[0x1E, 0, 0, 0, 1])).unwrap();
        assert!(tray.is_in_use());
        tray.eject();
        assert!(!tray.is_in_use());
        // The system is told, but did not do it.
        assert_eq!(drive.execute(&ask_events).unwrap()[4..6], [3, 0]);
        assert_eq!(drive.execute(&ask_events).unwrap()[4..6], [0, 0]);
        assert_eq!(*ejected.lock().unwrap(), 1);
        assert_eq!(drive.execute(&command(&[0])), Err(NO_DISC));
        drop(drive);
        std::fs::remove_file(image).unwrap();
    }

    #[test]
    fn describes_itself() {
        let name = inquiry(&command(&[0x12])).unwrap();
        assert_eq!((name.len(), name[4] as usize + 5), (36, 36));
    }
}
