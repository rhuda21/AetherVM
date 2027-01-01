//! Switches Secure Boot on and off in the settings of a machine's firmware.
//!
//! These are a flash chip with a list of variables. Secure Boot is on if there is a platform key (PK)
//! and `SecureBootEnable` is 1. The keys come from Ubuntu's settings with Microsoft's keys, and stay
//! when it is turned off, as on other PCs.

/// What starts a list of variables with signatures, and each variable
const LIST_ID: [u8; 16] = [
    0x78, 0x2C, 0xF3, 0xAA, 0x7B, 0x94, 0x9A, 0x43, 0xA1, 0x80, 0x2E, 0x14, 0x4E, 0xC3, 0x77, 0x92,
];
const LIST_HEADER: usize = 28;
const VARIABLE_ID: u16 = 0x55AA;
const VARIABLE_HEADER: usize = 60;
/// Written completely, and the same while its replacement is being written
const IN_USE: [u8; 2] = [0x3F, 0x3E];

const PLATFORM_KEY: &str = "PK";
const SWITCH: &str = "SecureBootEnable";
/// All that Secure Boot needs. The platform key is last, as it ends the setup.
const PARTS: [&str; 5] = ["db", "dbx", "KEK", SWITCH, PLATFORM_KEY];

struct Variable {
    start: usize,
    value: usize,
    end: usize,
    name: String,
    in_use: bool,
}

struct Variables {
    all: Vec<Variable>,
    /// Where the next one can be, and where the list must end
    free: usize,
    end: usize,
}

impl Variables {
    fn find(&self, name: &str) -> Option<&Variable> {
        self.all.iter().find(|it| it.in_use && it.name == name)
    }
}

fn number(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().unwrap()) as usize)
}

fn read(flash: &[u8]) -> Option<Variables> {
    let list = u16::from_le_bytes(flash.get(48..50)?.try_into().unwrap()) as usize;
    if flash.get(list..list + 16)? != LIST_ID {
        return None;
    }
    let end = list + number(flash, list + 16)?;
    if end > flash.len() {
        return None;
    }
    let mut all = Vec::new();
    let mut start = list + LIST_HEADER;
    while start + VARIABLE_HEADER <= end && flash[start..start + 2] == VARIABLE_ID.to_le_bytes() {
        let name = start + VARIABLE_HEADER;
        let value = name.checked_add(number(flash, start + 36)?)?;
        let value_end = value.checked_add(number(flash, start + 40)?)?;
        if value_end > end {
            return None;
        }
        let letters = flash[name..value].chunks_exact(2).map(|it| u16::from_le_bytes([it[0], it[1]]));
        all.push(Variable {
            start,
            value,
            end: value_end,
            name: String::from_utf16_lossy(&letters.take_while(|it| *it != 0).collect::<Vec<_>>()),
            in_use: IN_USE.contains(&flash[start + 2]),
        });
        start = value_end.next_multiple_of(4);
    }
    Some(Variables { all, free: start, end })
}

/// Changes the settings of a firmware, and returns whether that was necessary. `keys` are settings
/// with the keys to use if there are none yet.
pub fn switch(flash: &mut [u8], keys: &[u8], on: bool) -> Result<bool, &'static str> {
    const UNKNOWN: &str = "they are damaged or of another kind";
    let before = read(flash).ok_or(UNKNOWN)?;
    let mut changed = false;
    if let Some(switch) = before.find(SWITCH) {
        let value = flash.get_mut(switch.value).ok_or(UNKNOWN)?;
        changed = *value != on as u8;
        *value = on as u8;
    }
    if !on {
        return Ok(changed);
    }
    let source = read(keys).ok_or("the file with Microsoft's keys is damaged")?;
    let mut free = before.free;
    for name in PARTS.into_iter().filter(|name| before.find(name).is_none()) {
        let part = source.find(name).ok_or("the file with Microsoft's keys is incomplete")?;
        let bytes = &keys[part.start..part.end];
        if free + bytes.len() > before.end {
            return Err("there is no room left for the keys");
        }
        flash[free..free + bytes.len()].copy_from_slice(bytes);
        free = (free + bytes.len()).next_multiple_of(4);
        changed = true;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flash(size: usize, variables: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut flash = vec![0; 72];
        flash[48] = 72;
        flash.extend(LIST_ID);
        flash.extend((size as u32).to_le_bytes());
        flash.extend([0x5A, 0xFE, 0, 0, 0, 0, 0, 0]);
        for (name, state, value) in variables {
            let name: Vec<u8> = name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
            let start = flash.len();
            flash.extend(VARIABLE_ID.to_le_bytes());
            flash.push(*state);
            flash.resize(start + 36, 0);
            flash.extend((name.len() as u32).to_le_bytes());
            flash.extend((value.len() as u32).to_le_bytes());
            flash.resize(start + VARIABLE_HEADER, 0);
            flash.extend(name);
            flash.extend(*value);
            flash.resize(flash.len().next_multiple_of(4), 0xFF);
        }
        flash.resize(72 + size, 0xFF);
        flash
    }

    fn keys() -> Vec<u8> {
        let all: [(&str, u8, &[u8]); 7] = [
            ("BootOrder", 0x3F, &[9, 9]),
            ("PK", 0x3C, b"old"),
            ("db", 0x3F, b"microsoft"),
            ("dbx", 0x3F, b"bad"),
            ("KEK", 0x3F, b"kek"),
            ("PK", 0x3F, b"ubuntu"),
            ("SecureBootEnable", 0x3F, &[1]),
        ];
        flash(1024, &all)
    }

    fn value<'a>(flash: &'a [u8], name: &str) -> Option<&'a [u8]> {
        read(flash).unwrap().find(name).map(|it| &flash[it.value..it.end])
    }

    #[test]
    fn turns_on_and_off() {
        let mut settings = flash(1024, &[("BootOrder", 0x3F, &[1, 0]), ("Odd", 0x3F, &[5])]);
        let new = settings.clone();
        assert_eq!(switch(&mut settings, &keys(), false), Ok(false));
        assert_eq!(settings, new);

        assert_eq!(switch(&mut settings, &keys(), true), Ok(true));
        assert_eq!(value(&settings, "PK"), Some(&b"ubuntu"[..]));
        assert_eq!(value(&settings, "db"), Some(&b"microsoft"[..]));
        assert_eq!(value(&settings, "BootOrder"), Some(&[1, 0][..]));
        assert_eq!(value(&settings, SWITCH), Some(&[1][..]));
        assert_eq!((settings.len(), switch(&mut settings, &keys(), true)), (new.len(), Ok(false)));

        assert_eq!(switch(&mut settings, &[], false), Ok(true));
        assert_eq!(value(&settings, SWITCH), Some(&[0][..]));
        assert!(value(&settings, "PK").is_some());
        assert_eq!(switch(&mut settings, &keys(), true), Ok(true));
        assert_eq!(read(&settings).unwrap().all.len(), 2 + PARTS.len());
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        let mut small = flash(200, &[("BootOrder", 0x3F, &[1, 0])]);
        assert!(switch(&mut small, &keys(), true).is_err());
        assert!(switch(&mut [0; 40], &keys(), true).is_err());
        assert!(switch(&mut vec![0; 4096], &keys(), true).is_err());
        let mut settings = flash(1024, &[]);
        assert!(switch(&mut settings, &flash(1024, &[]), true).is_err());
        // A length beyond the end
        let mut damaged = flash(1024, &[("A", 0x3F, &[1])]);
        damaged[72 + LIST_HEADER + 40..][..4].fill(0xFF);
        assert!(switch(&mut damaged, &keys(), false).is_err());
    }
}
