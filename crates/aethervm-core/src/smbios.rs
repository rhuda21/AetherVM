//! What the machine tells about itself: its number, processors and memory (SMBIOS). The firmware
//! passes it on. Starting from iSCSI disks needs the number, and Windows shows the rest.

use crate::memory::GuestMemory;

const MAKER: &str = "AetherVM";
/// Stands for "not there" where a table names another one
const NO_TABLE: u16 = 0xFFFE;
const MEMORY_ARRAY: u16 = 0x1000;

#[derive(Default)]
struct Tables {
    bytes: Vec<u8>,
    count: u16,
    longest: usize,
}

impl Tables {
    /// Adds a table: its fields after the header, then the texts that they name by number.
    fn add(&mut self, kind: u8, handle: u16, fields: &[&[u8]], texts: &[&str]) {
        let fields = fields.concat();
        let start = self.bytes.len();
        self.bytes.extend([kind, fields.len() as u8 + 4]);
        self.bytes.extend(handle.to_le_bytes());
        self.bytes.extend(fields);
        for text in texts {
            self.bytes.extend(text.bytes().chain([0]));
        }
        self.bytes.extend(if texts.is_empty() { &[0, 0][..] } else { &[0] });
        self.count += 1;
        self.longest = self.longest.max(self.bytes.len() - start);
    }
}

/// The files from which the firmware takes the tables. `id` is the machine's number (UUID).
pub fn firmware_files(
    mem: &GuestMemory,
    cpu_count: u32,
    id: [u8; 16],
    notes: &[String],
) -> Vec<(&'static str, Vec<u8>)> {
    let regions: Vec<_> = mem.regions().collect();
    let tables = build(&regions, cpu_count, id, notes);
    vec![
        ("etc/smbios/smbios-anchor", anchor(&tables)),
        ("etc/smbios/smbios-tables", tables.bytes),
    ]
}

fn build(regions: &[(u64, u64)], cpu_count: u32, id: [u8; 16], notes: &[String]) -> Tables {
    const SYSTEM: u8 = 1;
    const CASE: u8 = 3;
    const PROCESSOR: u8 = 4;
    const NOTES: u8 = 11;
    const ARRAY: u8 = 16;
    const MODULE: u8 = 17;
    const MAPPING: u8 = 19;
    const START_STATE: u8 = 32;
    const END: u8 = 127;
    const NOT_KNOWN: [u8; 2] = [0xFF; 2];

    let mut tables = Tables::default();
    let serial: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    // The first three parts of the number are stored with their lowest byte first.
    let mut number = id;
    number[..4].reverse();
    number[4..6].reverse();
    number[6..8].reverse();
    let version = env!("CARGO_PKG_VERSION");
    let texts = [MAKER, "AetherVM Virtual Machine", version, &serial, "Virtual Machine"];
    // Turned on with its power button
    tables.add(SYSTEM, 0x100, &[&[1, 2, 3, 4], &number, &[6, 0, 5]], &texts);
    // All in order, and nothing in it that would be described
    let state = [3, 3, 3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    tables.add(CASE, 0x300, &[&[1, 1, 2, 0, 0], &state], &[MAKER, version]);

    let (maker, name, signature) = processor();
    let cores = cpu_count.min(255) as u8;
    let fields: [&[u8]; 8] = [
        &[1, 3, 1, 2],           // A central processor of another family
        &signature,              //
        &[3, 0, 0, 0],           // Name, voltage and clock
        &2000u16.to_le_bytes(),  // Speeds in MHz, which nobody relies on
        &2000u16.to_le_bytes(),  //
        &[0x41, 1],              // In its socket and working
        &[0xFF; 6],              // No caches described
        &[0, 0, 0, cores, cores, cores, 4, 0, 1, 0], // 64-bit
    ];
    tables.add(PROCESSOR, 0x400, &fields, &["CPU 0", &maker, &name]);

    if !notes.is_empty() {
        let texts: Vec<_> = notes.iter().map(String::as_str).collect();
        tables.add(NOTES, 0xB00, &[&[texts.len() as u8]], &texts);
    }

    let size: u64 = regions.iter().map(|(_, size)| size).sum();
    let (kilobytes, megabytes) = (size >> 10, size >> 20);
    const IN_LONG_FIELD: u32 = 0x8000_0000;
    let short = |val: u64| if val < IN_LONG_FIELD as u64 { val as u32 } else { IN_LONG_FIELD };
    let long = if kilobytes < IN_LONG_FIELD as u64 { 0 } else { size };
    let fields: [&[u8]; 5] = [
        &[1, 3, 3], // On the board, for the system, without error correction
        &short(kilobytes).to_le_bytes(),
        &NO_TABLE.to_le_bytes(),
        &1u16.to_le_bytes(),
        &long.to_le_bytes(),
    ];
    tables.add(ARRAY, MEMORY_ARRAY, &fields, &[]);
    let short = if megabytes < 0x7FFF { megabytes as u16 } else { 0x7FFF };
    let long = if megabytes < 0x7FFF { 0 } else { megabytes as u32 };
    let fields: [&[u8]; 9] = [
        &MEMORY_ARRAY.to_le_bytes(),
        &NO_TABLE.to_le_bytes(),
        &NOT_KNOWN,
        &NOT_KNOWN,
        &short.to_le_bytes(),
        &[9, 0, 1, 0, 7, 2, 0, 0, 0], // DIMM of common RAM
        &[2, 0, 0, 0, 0],
        &long.to_le_bytes(),
        &[0; 8],
    ];
    tables.add(MODULE, 0x1100, &fields, &["DIMM 0", MAKER]);
    for (i, &(start, size)) in regions.iter().enumerate() {
        let (first, last) = (start, start + size - 1);
        let is_low = last >> 10 < u32::MAX as u64;
        let short = |at: u64| if is_low { (at >> 10) as u32 } else { u32::MAX }.to_le_bytes();
        let long = |at: u64| if is_low { 0 } else { at }.to_le_bytes();
        let (array, width) = (MEMORY_ARRAY.to_le_bytes(), [1]);
        let fields: [&[u8]; 6] =
            [&short(first), &short(last), &array, &width, &long(first), &long(last)];
        tables.add(MAPPING, 0x1300 + i as u16, &fields, &[]);
    }
    tables.add(START_STATE, 0x2000, &[&[0; 7]], &[]);
    tables.add(END, 0x7F00, &[], &[]);
    tables
}

/// The maker and name of the computer's processor, and what identifies its kind.
fn processor() -> (String, String, [u8; 8]) {
    use std::arch::x86_64::__cpuid;
    let text = |words: &[u32]| {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim_matches(|c: char| c == '\0' || c == ' ');
        // An empty text would end the table.
        if text.is_empty() { "CPU".to_string() } else { text.replace('\0', "") }
    };
    let first = __cpuid(0);
    let kind = __cpuid(1);
    let name: Vec<u32> = (0x8000_0002..=0x8000_0004)
        .map(__cpuid)
        .flat_map(|part| [part.eax, part.ebx, part.ecx, part.edx])
        .collect();
    let mut signature = [0; 8];
    signature[..4].copy_from_slice(&kind.eax.to_le_bytes());
    signature[4..].copy_from_slice(&kind.edx.to_le_bytes());
    (text(&[first.ebx, first.edx, first.ecx]), text(&name), signature)
}

/// Tells about all tables. The firmware puts them somewhere itself.
fn anchor(tables: &Tables) -> Vec<u8> {
    const SECOND_PART: usize = 16;
    const VERSION: [u8; 2] = [2, 8];
    let mut anchor = b"_SM_\0\x1F".to_vec();
    anchor.extend(VERSION);
    anchor.extend((tables.longest as u16).to_le_bytes());
    anchor.extend([0; 6]);
    anchor.extend(b"_DMI_\0");
    anchor.extend((tables.bytes.len() as u16).to_le_bytes());
    anchor.extend([0; 4]);
    anchor.extend(tables.count.to_le_bytes());
    anchor.push(VERSION[0] << 4 | VERSION[1]);
    let sum = |bytes: &[u8]| bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte));
    anchor[SECOND_PART + 5] = sum(&anchor[SECOND_PART..]);
    anchor[4] = sum(&anchor);
    anchor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_follow_the_standard() {
        let id = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let regions = [(0, 3 << 30), (4 << 30, 45 << 30)];
        let tables = build(&regions, 4, id, &["a note".into()]);
        // Goes through them like a system does.
        let (mut found, mut rest) = (Vec::new(), &tables.bytes[..]);
        while !rest.is_empty() {
            let (kind, len) = (rest[0], rest[1] as usize);
            let end = rest[len..].windows(2).position(|pair| pair == [0, 0]).unwrap();
            found.push((kind, len));
            if kind == 1 {
                assert_eq!(rest[8..24], [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15]);
            }
            if kind == 17 {
                assert_eq!(rest[12..14], 0x7FFFu16.to_le_bytes());
                assert_eq!(rest[28..32], (48u32 << 10).to_le_bytes());
            }
            rest = &rest[len + end + 2..];
        }
        let lengths = [(1, 27), (3, 22), (4, 42), (11, 5), (16, 23), (17, 40), (19, 31), (19, 31)];
        assert_eq!(found, [&lengths[..], &[(32, 11), (127, 4)]].concat());
        assert_eq!(tables.count as usize, found.len());

        let anchor = anchor(&tables);
        let sum = |bytes: &[u8]| bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte));
        assert_eq!((anchor.len(), sum(&anchor), sum(&anchor[16..])), (31, 0, 0));
        assert_eq!(anchor[22..24], (tables.bytes.len() as u16).to_le_bytes());
    }
}
