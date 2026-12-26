//! Reads the filesystem of CDs and DVDs (ISO 9660), with the long names that Linux adds to it.

use crate::volume::{Source, Volume, invalid, le32, not_found};
use std::io;

const SECTOR: u64 = 2048;
const DESCRIPTOR_SECTOR: u64 = 16;
/// Where the root directory's record is in the volume descriptor
const ROOT_RECORD: usize = 156;
const IS_DIRECTORY: u8 = 2;

pub struct Iso {
    source: Source,
    root: Entry,
    /// When the disc was made, which identifies it
    uuid: String,
}

#[derive(Clone)]
struct Entry {
    name: String,
    start: u64,
    size: u64,
    is_dir: bool,
}

impl Iso {
    pub fn open(source: Source) -> io::Result<Self> {
        let descriptor = source.read(DESCRIPTOR_SECTOR * SECTOR, SECTOR)?;
        if &descriptor[..6] != b"\x01CD001" {
            return Err(invalid("this is not a CD or DVD"));
        }
        let root = parse_record(&descriptor[ROOT_RECORD..ROOT_RECORD + 34]);
        let root = root.ok_or_else(|| invalid("the disc has no files"))?;
        // The time of the last change, or if there is none, that of the creation
        let is_time = |digits: &&[u8]| digits.iter().any(|&digit| digit != b'0' && digit != 0);
        let time = [&descriptor[830..846], &descriptor[813..829]].into_iter().find(is_time);
        let digits = String::from_utf8_lossy(time.unwrap_or_default());
        let digits: Vec<char> = digits.chars().collect();
        let parts = [0..4, 4..6, 6..8, 8..10, 10..12, 12..14, 14..16];
        let parts = parts.map(|part| digits.get(part).unwrap_or_default().iter().collect());
        let uuid = <[String]>::join(&parts, "-");
        Ok(Self { source, root, uuid })
    }

    fn entries(&self, dir: &Entry) -> io::Result<Vec<Entry>> {
        let data = self.source.read(dir.start, dir.size)?;
        let mut entries = Vec::new();
        // Records do not cross sectors.
        for sector in data.chunks(SECTOR as usize) {
            let mut rest = sector;
            while let Some(&length) = rest.first()
                && length != 0
                && length as usize <= rest.len()
            {
                let (record, next) = rest.split_at(length as usize);
                rest = next;
                let Some(mut entry) = parse_record(record) else { continue };
                // The directory itself and the one above it
                if entry.name.starts_with(['\0', '\u{1}']) {
                    continue;
                }
                if let Some(name) = self.long_name(record)? {
                    entry.name = name;
                }
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    /// Finds the name in the fields that the Rock Ridge extension adds to a record.
    fn long_name(&self, record: &[u8]) -> io::Result<Option<String>> {
        let name_end = 33 + record[32] as usize;
        let mut fields = record.get(name_end.next_multiple_of(2)..).unwrap_or_default().to_vec();
        let mut name = Vec::new();
        // The fields may go on elsewhere, but not without end.
        for _ in 0..8 {
            let mut next = None;
            let mut rest = &fields[..];
            while rest.len() >= 4 {
                let length = rest[2] as usize;
                if length < 4 || length > rest.len() {
                    break;
                }
                let (field, after) = rest.split_at(length);
                rest = after;
                match &field[..2] {
                    b"NM" if length > 5 => name.extend(&field[5..]),
                    b"CE" if length >= 28 => {
                        next = Some([4, 12, 20].map(|at| le32(field, at) as u64));
                    }
                    _ => {}
                }
            }
            let Some([sector, offset, length]) = next else { break };
            fields = self.source.read(sector * SECTOR + offset, length.min(SECTOR))?;
        }
        Ok((!name.is_empty()).then(|| String::from_utf8_lossy(&name).into_owned()))
    }

    fn find(&self, path: &str) -> io::Result<Entry> {
        let mut entry = self.root.clone();
        for part in path.split('/').filter(|part| !part.is_empty()) {
            if !entry.is_dir {
                return Err(not_found(path));
            }
            // Without long names, all letters are capitals.
            let entries = self.entries(&entry)?;
            let exact = entries.iter().find(|entry| entry.name == part);
            let found =
                exact.or_else(|| entries.iter().find(|e| e.name.eq_ignore_ascii_case(part)));
            entry = found.cloned().ok_or_else(|| not_found(path))?;
        }
        Ok(entry)
    }
}

fn parse_record(record: &[u8]) -> Option<Entry> {
    let name = record.get(33..33 + *record.get(32)? as usize)?;
    let name = String::from_utf8_lossy(name);
    // Files have a version, as in "README.TXT;1".
    let name = name.split(';').next().unwrap().trim_end_matches('.').to_string();
    Some(Entry {
        name,
        start: le32(record, 2) as u64 * SECTOR,
        size: le32(record, 10) as u64,
        is_dir: record[25] & IS_DIRECTORY != 0,
    })
}

impl Volume for Iso {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let entry = self.find(path)?;
        if entry.is_dir {
            return Err(not_found(path));
        }
        self.source.read(entry.start, entry.size)
    }

    fn list(&self, path: &str) -> io::Result<Vec<String>> {
        let dir = self.find(path)?;
        if !dir.is_dir {
            return Err(not_found(path));
        }
        Ok(self.entries(&dir)?.into_iter().map(|entry| entry.name).collect())
    }

    fn uuid(&self) -> Option<String> {
        Some(self.uuid.clone())
    }
}
