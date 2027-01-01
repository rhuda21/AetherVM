//! The number (UUID) and the network addresses by which a system recognises its machine. They are in
//! a file in the machine's folder, so that they stay the same wherever the folder is.

use crate::machines;
use std::fs;
use std::io;
use std::path::Path;
use windows::core::GUID;

const FILE: &str = "identity.txt";
const ADAPTERS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Identity {
    pub id: [u8; 16],
    pub addresses: [[u8; 6]; ADAPTERS],
}

impl Identity {
    /// One that no other machine has.
    fn random() -> io::Result<Self> {
        let random = || GUID::new().map(|guid| guid.to_u128().to_be_bytes());
        let mut addresses = [[0; 6]; ADAPTERS];
        for address in &mut addresses {
            address[0] = 0x02; // Locally administered
            address[1..].copy_from_slice(&random()?[11..]);
        }
        Ok(Self { id: random()?, addresses })
    }

    /// What a machine had before there was a file. It depended on the machine's place.
    fn from_place(folder: &Path) -> Self {
        let addresses = std::array::from_fn(|adapter| machines::own_mac(folder, adapter));
        Self { id: machines::own_id(folder), addresses }
    }

    fn parse(text: &str) -> Option<Self> {
        let mut values = text.lines().filter_map(|line| Some(line.split_once('=')?.1.trim()));
        let id = from_hex(values.next()?)?;
        let mut addresses = [[0; 6]; ADAPTERS];
        for address in &mut addresses {
            *address = from_hex(values.next()?)?;
        }
        Some(Self { id, addresses })
    }

    fn save(&self, folder: &Path) -> io::Result<()> {
        let mut text = format!("id = {}\n", to_hex(&self.id));
        for (i, address) in self.addresses.iter().enumerate() {
            text += &format!("address{} = {}\n", i + 1, to_hex(address));
        }
        fs::write(folder.join(FILE), text)
    }
}

/// The identity of a machine, which it keeps from now on.
pub fn of(folder: &Path) -> Identity {
    let known = fs::read_to_string(folder.join(FILE)).ok().and_then(|text| Identity::parse(&text));
    known.unwrap_or_else(|| {
        let identity = Identity::from_place(folder);
        if let Err(e) = identity.save(folder) {
            eprintln!("[AetherVM] Cannot keep the identity of {}: {e}", folder.display());
        }
        identity
    })
}

/// Gives a machine that is new its own.
pub fn create(folder: &Path) -> io::Result<()> {
    Identity::random()?.save(folder)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0; N];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_the_same_in_another_place() {
        let home = std::env::temp_dir().join(format!("aethervm identity {}", std::process::id()));
        let (old, new) = (home.join("2"), home.join("3"));
        fs::create_dir_all(&old).unwrap();
        let before = Identity::from_place(&old);
        assert_eq!(of(&old), before);
        fs::rename(&old, &new).unwrap();
        assert_eq!(of(&new), before);
        assert_ne!(Identity::from_place(&new), before);

        // A new one in the old place is another machine.
        fs::create_dir_all(&old).unwrap();
        create(&old).unwrap();
        let other = of(&old);
        assert!(other.id != before.id && other.addresses[0] != before.addresses[0]);
        assert!(other.addresses.iter().all(|address| address[0] == 2));
        assert_ne!(other.addresses[0], other.addresses[1]);
        fs::write(old.join(FILE), "id = 12\n").unwrap();
        assert_eq!(of(&old), before);
        fs::remove_dir_all(home).unwrap();
    }
}
