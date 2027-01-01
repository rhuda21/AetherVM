//! The disc with AetherVM Tools, the program that shares copied text with Windows machines. It is
//! part of AetherVM itself, and becomes a file once somebody wants it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// See build.rs. Its source is in `tools`.
const PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tools.exe"));
const FILE_NAME: &str = "AetherVM Tools.iso";
const LABEL: &str = "AETHERVM_TOOLS";
const AUTORUN: &str = "[autorun]\r\nopen=SETUP.EXE\r\nicon=SETUP.EXE,0\r\nlabel=AetherVM Tools\r\n";
const README: &str = "AetherVM Tools for Windows 95 and newer\r\n\r\n\
    Open SETUP.EXE to install it. Text that you copy in this system can then be pasted on your\r\n\
    computer, and the other way round. To remove it, use the list of programs in the Control Panel.\r\n";

/// Puts the disc's image into this folder, unless it is there already.
pub fn prepare(folder: &Path) -> io::Result<PathBuf> {
    let place = folder.join(FILE_NAME);
    let image = image();
    // Another machine may be using the same one.
    if fs::read(&place).is_ok_and(|there| there == image) {
        return Ok(place);
    }
    fs::write(&place, image)?;
    Ok(place)
}

/// Whether this is the disc.
pub fn is_it(disc: &Path) -> bool {
    disc.file_name().is_some_and(|name| name == FILE_NAME)
}

fn image() -> Vec<u8> {
    // In the order of their names, as the format wants it
    build(&[
        ("AUTORUN.INF", AUTORUN.as_bytes()),
        ("README.TXT", README.as_bytes()),
        ("SETUP.EXE", PROGRAM),
    ])
}

const SECTOR: usize = 2048;
/// The sectors before the first file, from the one that describes the disc
const DESCRIPTOR: usize = 16;
const END_MARK: usize = 17;
const PATHS: usize = 18;
const PATHS_REVERSED: usize = 19;
const ROOT: usize = 20;
const FIRST_FILE: usize = 21;

/// Makes the image of a disc (ISO 9660) with these files in its only folder.
fn build(files: &[(&str, &[u8])]) -> Vec<u8> {
    const HERE: &[u8] = &[0];
    const ABOVE: &[u8] = &[1];
    let mut root = [record(HERE, ROOT, SECTOR, true), record(ABOVE, ROOT, SECTOR, true)].concat();
    let mut image = vec![0; FIRST_FILE * SECTOR];
    for (name, data) in files {
        let name = format!("{name};1");
        root.extend(record(name.as_bytes(), image.len() / SECTOR, data.len(), false));
        image.extend(*data);
        image.resize(image.len().next_multiple_of(SECTOR), 0);
    }
    let count = image.len() / SECTOR;

    let mut about = b"\x01CD001\x01\0".to_vec();
    about.extend(format!("{:32}{LABEL:32}", "").as_bytes());
    about.extend([0; 8]);
    about.extend(both(count as u32));
    about.extend([0; 32]);
    [1, 1, SECTOR as u16].iter().for_each(|&number| about.extend(both_short(number)));
    about.extend(both(10)); // The size of the list of paths
    about.extend([PATHS as u32, 0].map(u32::to_le_bytes).concat());
    about.extend([PATHS_REVERSED as u32, 0].map(u32::to_be_bytes).concat());
    about.extend(record(HERE, ROOT, SECTOR, true));
    // Windows takes two discs for the same one if these descriptions are equal.
    let mark = image.iter().fold(0u32, |mark, &byte| mark.wrapping_mul(31).wrapping_add(byte as u32));
    about.extend(format!("{mark:<128}").as_bytes());
    about.extend([b' '; 3 * 128 + 3 * 37]); // Who made it
    (0..4).for_each(|_| about.extend(b"0000000000000000\0")); // No times
    about.push(1);

    let mut put = |sector: usize, data: &[u8]| image[sector * SECTOR..][..data.len()].copy_from_slice(data);
    put(DESCRIPTOR, &about);
    put(END_MARK, b"\xFFCD001\x01");
    put(PATHS, &[&[1, 0], &(ROOT as u32).to_le_bytes()[..], &[1, 0, 0, 0]].concat());
    put(PATHS_REVERSED, &[&[1, 0], &(ROOT as u32).to_be_bytes()[..], &[0, 1, 0, 0]].concat());
    put(ROOT, &root);
    image
}

/// An entry of a folder.
fn record(name: &[u8], sector: usize, size: usize, is_folder: bool) -> Vec<u8> {
    const DATE: [u8; 7] = [126, 12, 31, 0, 0, 0, 0]; // The last day of 2026
    let mut record = vec![0, 0];
    record.extend(both(sector as u32));
    record.extend(both(size as u32));
    record.extend(DATE);
    record.extend([(is_folder as u8) << 1, 0, 0]);
    record.extend(both_short(1));
    record.push(name.len() as u8);
    record.extend(name);
    record.resize(record.len().next_multiple_of(2), 0);
    record[0] = record.len() as u8;
    record
}

/// Numbers are there twice, for both kinds of processors.
fn both(number: u32) -> Vec<u8> {
    [number.to_le_bytes(), number.to_be_bytes()].concat()
}

fn both_short(number: u16) -> Vec<u8> {
    [number.to_le_bytes(), number.to_be_bytes()].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_has_the_program() {
        let image = image();
        let about = &image[DESCRIPTOR * SECTOR..][..SECTOR];
        assert_eq!(&about[..6], b"\x01CD001");
        assert_eq!(u32::from_le_bytes(about[80..84].try_into().unwrap()) as usize * SECTOR, image.len());
        assert_eq!((about[156], about[881]), (34, 1)); // The root folder, and the format's version
        let mut rest = &image[ROOT * SECTOR..][..SECTOR];
        let mut found = Vec::new();
        while rest[0] != 0 {
            let (entry, next) = rest.split_at(rest[0] as usize);
            let number = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap()) as usize;
            let name = String::from_utf8_lossy(&entry[33..33 + entry[32] as usize]).into_owned();
            found.push((name, number(2), number(10)));
            rest = next;
        }
        let (name, sector, size) = found.last().unwrap();
        assert_eq!((found.len(), name.as_str()), (5, "SETUP.EXE;1"));
        assert_eq!(&image[sector * SECTOR..][..*size], PROGRAM);
    }

    /// Windows 95 only starts programs that are made for its version 4.0 or older ones.
    #[test]
    fn program_is_for_old_systems() {
        let start = u32::from_le_bytes(PROGRAM[0x3C..0x40].try_into().unwrap()) as usize;
        let half = |at: usize| u16::from_le_bytes([PROGRAM[start + at], PROGRAM[start + at + 1]]);
        assert_eq!(&PROGRAM[start..start + 4], b"PE\0\0");
        assert_eq!(half(4), 0x14C); // 32 bits
        assert_eq!((half(24 + 40), half(24 + 48), half(24 + 50)), (4, 4, 0));
        let word = |at: usize| u32::from_le_bytes(PROGRAM[at..at + 4].try_into().unwrap()) as usize;
        let sections = start + 24 + half(20) as usize;
        // Where something is in the file that is at `address` in memory
        let place = |address: usize| {
            (0..half(6) as usize)
                .map(|number| sections + number * 40)
                .find(|&at| (word(at + 12)..word(at + 12) + word(at + 16)).contains(&address))
                .map(|at| address - word(at + 12) + word(at + 20))
                .unwrap()
        };
        let text = |at: usize| {
            let text = PROGRAM[at..].split(|&byte| byte == 0).next().unwrap();
            String::from_utf8(text.to_vec()).unwrap()
        };
        let mut libraries = Vec::new();
        let mut functions = Vec::new();
        let mut library = place(word(start + 24 + 104));
        while word(library + 12) != 0 {
            libraries.push(text(place(word(library + 12))).to_lowercase());
            let mut entry = place(word(library + 16));
            while word(entry) != 0 {
                functions.push(text(place(word(entry)) + 2));
                entry += 4;
            }
            library += 20;
        }
        libraries.sort();
        assert_eq!(libraries, ["advapi32.dll", "kernel32.dll", "user32.dll"]);
        assert!(functions.iter().any(|name| name == "OpenClipboard"));
        // Each of these came later, so the program has to look for them itself.
        for name in ["GetClipboardSequenceNumber", "ProcessIdToSessionId"] {
            assert!(!functions.iter().any(|function| function == name), "{name}");
        }
    }
}
