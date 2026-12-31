//! Records what the guest has the graphics card do, so that a mistake in a picture can be looked for
//! without the guest. The recording has all that the renderer gets, and so also what was on the
//! screen. It is only made if somebody asks for it.

use super::{dx, Engine, Home, Place, Regions, Shown};
use std::cell::RefCell;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

const LARGEST: u64 = 6 << 30;

// What an entry is about. Each starts with its kind, the milliseconds since the start, and how many
// numbers follow.
const RUN: u32 = 1;
/// Memory that the renderer read during the last command: the kind and number of the region, the
/// place, the size, and whether it was there. Then come the bytes, and room up to a whole number.
const READ: u32 = 2;
const CHOOSE: u32 = 3;
const SCREEN: u32 = 4;
const PART: u32 = 5;
/// The last command took that many microseconds, if it was slow.
const SLOW: u32 = 6;
const COMPLAINT: u32 = 7;

static WANTED: OnceLock<PathBuf> = OnceLock::new();

/// Has the next graphics card record to a file.
pub fn record_to(path: &Path) {
    _ = WANTED.set(path.to_path_buf());
}

struct Log {
    file: BufWriter<File>,
    size: u64,
    start: Instant,
}

impl Log {
    fn add(&mut self, kind: u32, numbers: &[u32], bytes: &[u8]) {
        let count = numbers.len() + bytes.len().div_ceil(4);
        self.size += 12 + count as u64 * 4;
        if self.size > LARGEST {
            return;
        }
        let time = self.start.elapsed().as_millis() as u32;
        let head = [kind, time, count as u32];
        let numbers = head.iter().chain(numbers).flat_map(|number| number.to_le_bytes());
        let mut all: Vec<u8> = numbers.collect();
        all.extend_from_slice(bytes);
        all.resize(all.len().next_multiple_of(4), 0);
        if self.file.write_all(&all).is_err() {
            self.size = LARGEST; // The disk is probably full.
        }
    }
}

/// Remembers what the renderer reads.
struct Listening<'a> {
    regions: &'a dyn Regions,
    log: &'a RefCell<Log>,
}

impl Regions for Listening<'_> {
    fn read(&self, home: Home, start: usize, bytes: &mut [u8]) -> bool {
        let is_there = self.regions.read(home, start, bytes);
        let (kind, id) = match home {
            Home::Region(id) => (0, id),
            Home::Shared(id) => (1, id),
        };
        let about = [kind, id, start as u32, bytes.len() as u32, is_there as u32];
        self.log.borrow_mut().add(READ, &about, bytes);
        is_there
    }

    fn write(&self, home: Home, start: usize, bytes: &[u8]) -> bool {
        self.regions.write(home, start, bytes)
    }
}

pub struct Recorder {
    engine: Box<dyn Engine>,
    log: RefCell<Log>,
}

/// Wraps a renderer if a recording is wanted.
pub fn listen_to(engine: Box<dyn Engine>) -> Box<dyn Engine> {
    match WANTED.get() {
        Some(path) => record(engine, path),
        None => engine,
    }
}

fn record(engine: Box<dyn Engine>, path: &Path) -> Box<dyn Engine> {
    match File::create(path) {
        Ok(file) => {
            println!("[AetherVM] Recording what the graphics card does");
            let file = BufWriter::with_capacity(1 << 20, file);
            let log = RefCell::new(Log { file, size: 0, start: Instant::now() });
            Box::new(Recorder { engine, log })
        }
        Err(e) => {
            eprintln!("[AetherVM] Cannot record what the graphics card does: {e}");
            engine
        }
    }
}

impl Engine for Recorder {
    fn run(&mut self, command: u32, args: &[u32], regions: &dyn Regions) -> Option<Shown> {
        const SLOW_MICROS: u128 = 20_000;
        self.log.get_mut().add(RUN, &[&[command], args].concat(), &[]);
        let start = Instant::now();
        let shown = self.engine.run(command, args, &Listening { regions, log: &self.log });
        let time = start.elapsed().as_micros();
        if time > SLOW_MICROS {
            self.log.get_mut().add(SLOW, &[time as u32], &[]);
        }
        shown
    }

    fn part(&mut self, from: Place, part: [u32; 4]) -> Option<Shown> {
        self.log.get_mut().add(PART, &[&from[..], &part].concat(), &[]);
        self.engine.part(from, part)
    }

    fn make_screen(&mut self) -> Option<dx::CardScreen> {
        self.engine.make_screen()
    }

    fn update_screen(&mut self, size: (u32, u32), from: Place, part: [u32; 4]) -> bool {
        let is_done = self.engine.update_screen(size, from, part);
        let numbers = [&[size.0, size.1, is_done as u32][..], &from, &part].concat();
        self.log.get_mut().add(SCREEN, &numbers, &[]);
        is_done
    }

    fn present(&mut self) {
        self.engine.present();
        // The program can end at any time.
        _ = self.log.get_mut().file.flush();
    }

    fn answer(&mut self, in_haste: bool, regions: &dyn Regions) {
        self.engine.answer(in_haste, regions);
    }

    fn finish_answers(&mut self, regions: &dyn Regions) {
        self.engine.finish_answers(regions);
    }

    fn take_complaints(&mut self) -> Vec<String> {
        let complaints = self.engine.take_complaints();
        for complaint in &complaints {
            self.log.get_mut().add(COMPLAINT, &[], complaint.as_bytes());
        }
        complaints
    }

    fn choose_context(&mut self, id: Option<u32>) {
        self.log.get_mut().add(CHOOSE, &[id.unwrap_or(u32::MAX)], &[]);
        self.engine.choose_context(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufReader, Read};

    const PAGE: usize = 4096;

    /// The guest's memory as far as the recording knows it
    #[derive(Default)]
    struct Known(RefCell<HashMap<(u32, u32, usize), Box<[u8; PAGE]>>>);

    impl Known {
        fn move_bytes(&self, (kind, id): (u32, u32), start: usize, bytes: &mut [u8], write: bool) {
            let mut pages = self.0.borrow_mut();
            let mut done = 0;
            while done < bytes.len() {
                let (page, at) = ((start + done) / PAGE, (start + done) % PAGE);
                let count = (PAGE - at).min(bytes.len() - done);
                let part = &mut bytes[done..done + count];
                let page = pages.entry((kind, id, page)).or_insert_with(|| Box::new([0; PAGE]));
                if write {
                    page[at..at + count].copy_from_slice(part);
                } else {
                    part.copy_from_slice(&page[at..at + count]);
                }
                done += count;
            }
        }
    }

    fn name(home: Home) -> (u32, u32) {
        match home {
            Home::Region(id) => (0, id),
            Home::Shared(id) => (1, id),
        }
    }

    impl Regions for Known {
        fn read(&self, home: Home, start: usize, bytes: &mut [u8]) -> bool {
            self.move_bytes(name(home), start, bytes, false);
            true
        }

        fn write(&self, home: Home, start: usize, bytes: &[u8]) -> bool {
            self.move_bytes(name(home), start, &mut bytes.to_vec(), true);
            true
        }
    }

    type Entry = (u32, u32, Vec<u32>);

    fn next_entry(file: &mut impl Read) -> Option<Entry> {
        let mut number = || {
            let mut bytes = [0; 4];
            file.read_exact(&mut bytes).ok().map(|()| u32::from_le_bytes(bytes))
        };
        let (kind, time, count) = (number()?, number()?, number()?);
        Some((kind, time, (0..count).map(|_| number()).collect::<Option<_>>()?))
    }

    /// Runs a recording again. `see` gets each entry before it runs, and the renderer.
    fn replay(path: &Path, engine: &mut dyn Engine, mut see: impl FnMut(&Entry, &mut dyn Engine)) {
        let mut file = BufReader::with_capacity(1 << 20, File::open(path).unwrap());
        let known = Known::default();
        let mut next = next_entry(&mut file);
        while let Some(entry) = next {
            next = next_entry(&mut file);
            // What a command read must be there before it runs.
            while let Some((READ, _, numbers)) = &next {
                let bytes: Vec<u8> = numbers[5..].iter().flat_map(|n| n.to_le_bytes()).collect();
                let (home, size) = ((numbers[0], numbers[1]), numbers[3] as usize);
                known.move_bytes(home, numbers[2] as usize, &mut bytes[..size].to_vec(), true);
                next = next_entry(&mut file);
            }
            see(&entry, engine);
            let numbers = &entry.2;
            match entry.0 {
                RUN => _ = engine.run(numbers[0], &numbers[1..], &known),
                CHOOSE => engine.choose_context(Some(numbers[0]).filter(|&id| id != u32::MAX)),
                _ => {}
            }
        }
    }

    #[test]
    fn replays_what_it_records() {
        use super::super::tests::Memory;
        const HOME: u32 = 2;
        let Ok(engine) = dx::Both::new() else { return };
        let path = std::env::temp_dir().join(format!("aethervm-{}.rec", std::process::id()));
        let mut recorder = record(Box::new(engine), &path);
        let memory = Memory::new();
        let define = [1, 0x181_0040, 0, 2, 1, 0, 0, 0, 0, 16, 8, 1, 1, 0];
        recorder.run(1267, &define, &memory);
        recorder.run(super::super::SHARED_SURFACE_BIND, &[1, HOME], &memory);
        assert!(memory.write(Home::Shared(HOME), 0, &[7; 16 * 8 * 4]));
        recorder.run(super::super::TAKE_SURFACE, &[1], &memory);
        let part = [0, 0, 16, 8];
        let first = recorder.part([1, 0, 0], part).unwrap().pixels.to_vec();
        recorder.present();
        let mut again = dx::Both::new().unwrap();
        let mut count = 0;
        replay(&path, &mut again, |entry, _| count += (entry.0 != SLOW) as i32); // On a busy computer
        _ = std::fs::remove_file(&path);
        assert_eq!((count, &first[..]), (4, &[7; 16 * 8 * 4][..]));
        assert_eq!(again.part([1, 0, 0], part).unwrap().pixels.to_vec(), first);
    }

    /// Shows what a recording draws: `AETHERVM_RECORDING` is the file, and `AETHERVM_PICTURES` the
    /// folder for one picture of the screen in each half second. `AETHERVM_SURFACES` can have more
    /// to show, like "500:73 510:20" for surface 73 before the 500th command, and 20 before the 510th.
    #[test]
    #[ignore = "needs a recording"]
    fn shows_a_recording() {
        let path = |name| PathBuf::from(std::env::var_os(name).unwrap());
        let (file, folder) = (path("AETHERVM_RECORDING"), path("AETHERVM_PICTURES"));
        let wanted = std::env::var("AETHERVM_SURFACES").unwrap_or_default();
        let wanted: Vec<(u32, u32)> = wanted
            .split_whitespace()
            .filter_map(|one| one.split_once(':'))
            .map(|(at, id)| (at.parse().unwrap(), id.parse().unwrap()))
            .collect();
        let (mut count, mut next) = (0, 0);
        let mut both = dx::Both::new().unwrap();
        let start = Instant::now();
        replay(&file, &mut both, |(kind, time, numbers), engine| {
            count += (*kind == RUN) as u32;
            for &(_, id) in wanted.iter().filter(|one| one.0 == count && *kind == RUN) {
                if let Some(shown) = engine.part([id, 0, 0], [0, 0, 1 << 14, 1 << 14]) {
                    let height = shown.pixels.len() / 4 / shown.width.max(1) as usize;
                    let name = format!("at-{count}-{id}-{}x{height}.raw", shown.width);
                    std::fs::write(folder.join(name), &shown.pixels[..]).unwrap();
                }
            }
            for complaint in engine.take_complaints() {
                println!("{time} ms, command {count}: {complaint}");
            }
            if *kind != SCREEN || *time < next {
                return;
            }
            let (width, height) = (numbers[0], numbers[1]);
            let from = [numbers[3], numbers[4], numbers[5]];
            if let Some(shown) = engine.part(from, [0, 0, width, height]) {
                next = time + 500;
                let name = format!("{time:06}-{count}-{}x{}.raw", shown.width, height);
                std::fs::write(folder.join(name), &shown.pixels[..]).unwrap();
            }
        });
        println!("{count} commands in {:?}", start.elapsed());
    }
}
