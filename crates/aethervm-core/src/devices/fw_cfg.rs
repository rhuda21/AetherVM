//! The channel through which the firmware asks how the machine is built. It is QEMU's `fw_cfg`,
//! which OVMF understands.

use crate::memory::GuestMemory;

const SELECT_PORT: u16 = 0x510;
const DATA_PORT: u16 = 0x511;
const DMA_HIGH_PORT: u16 = 0x514;
const DMA_LOW_PORT: u16 = 0x518;

const SIGNATURE: u16 = 0x00;
const REVISION: u16 = 0x01;
const CPU_COUNT: u16 = 0x05;
const BOOT_MENU: u16 = 0x0E;
const FILE_LIST: u16 = 0x19;
const FIRST_FILE: u16 = 0x20;
const NAME_SIZE: usize = 56;

const DMA_ERROR: u32 = 1;
const DMA_READ: u32 = 2;
const DMA_SKIP: u32 = 4;
const DMA_SELECT: u32 = 8;
const DMA_WRITE: u32 = 16;

#[derive(Default)]
pub struct FwCfg {
    items: Vec<(u16, Vec<u8>)>,
    selected: u16,
    offset: usize,
    dma_high: u32,
}

impl FwCfg {
    pub fn new(cpu_count: u16, files: Vec<(&str, Vec<u8>)>) -> Self {
        let mut list = (files.len() as u32).to_be_bytes().to_vec();
        let mut items = vec![
            (SIGNATURE, b"QEMU".to_vec()),
            (REVISION, 3u32.to_le_bytes().to_vec()), // With memory access
            (CPU_COUNT, cpu_count.to_le_bytes().to_vec()),
            (BOOT_MENU, 1u16.to_le_bytes().to_vec()), // Wait for its key
        ];
        for (key, (name, contents)) in (FIRST_FILE..).zip(files) {
            list.extend((contents.len() as u32).to_be_bytes());
            list.extend(key.to_be_bytes());
            list.extend([0; 2]);
            list.extend(padded_name(name));
            items.push((key, contents));
        }
        items.push((FILE_LIST, list));
        Self { items, ..Self::default() }
    }

    pub fn claims_port(port: u16) -> bool {
        (SELECT_PORT..DMA_LOW_PORT + 4).contains(&port)
    }

    pub fn io_read(&mut self, port: u16) -> u32 {
        match port {
            DATA_PORT => self.take(1)[0] as u32,
            DMA_HIGH_PORT => u32::from_be_bytes(*b"QEMU").swap_bytes(),
            DMA_LOW_PORT => u32::from_be_bytes(*b" CFG").swap_bytes(),
            _ => 0,
        }
    }

    pub fn io_write(&mut self, port: u16, val: u32, memory: &GuestMemory) {
        match port {
            SELECT_PORT => self.select(val as u16),
            DMA_HIGH_PORT => self.dma_high = u32::from_be(val),
            DMA_LOW_PORT => {
                let request = (self.dma_high as u64) << 32 | u32::from_be(val) as u64;
                self.dma_high = 0;
                self.run(request, memory);
            }
            _ => {}
        }
    }

    fn select(&mut self, key: u16) {
        self.selected = key;
        self.offset = 0;
    }

    /// The next bytes of the selected item. After its end come zeros.
    fn take(&mut self, count: usize) -> Vec<u8> {
        let item = self.items.iter().find(|item| item.0 == self.selected);
        let rest = item.and_then(|item| item.1.get(self.offset..)).unwrap_or_default();
        let mut bytes = rest[..rest.len().min(count)].to_vec();
        bytes.resize(count, 0);
        self.offset = self.offset.saturating_add(count);
        bytes
    }

    /// Carries out the request at `address`: what to do, how many bytes, and where they go.
    fn run(&mut self, address: u64, memory: &GuestMemory) {
        if !memory.contains(address, 16) {
            return;
        }
        let at = address as usize;
        let mut request = [0; 16];
        memory.read_bytes(at, &mut request);
        let control = u32::from_be_bytes(request[0..4].try_into().unwrap());
        let count = u32::from_be_bytes(request[4..8].try_into().unwrap()) as usize;
        let target = u64::from_be_bytes(request[8..16].try_into().unwrap());
        if control & DMA_SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        let mut result = 0;
        if control & DMA_READ != 0 {
            if memory.contains(target, count as u64) {
                memory.write_bytes(target as usize, &self.take(count));
            } else {
                result = DMA_ERROR;
            }
        } else if control & DMA_WRITE != 0 {
            result = DMA_ERROR; // Nothing can be changed
        } else if control & DMA_SKIP != 0 {
            self.offset = self.offset.saturating_add(count);
        }
        memory.write_bytes(at, &result.to_be_bytes());
    }
}

fn padded_name(name: &str) -> [u8; NAME_SIZE] {
    let mut bytes = [0; NAME_SIZE];
    bytes[..name.len()].copy_from_slice(name.as_bytes());
    bytes
}

/// Instructions for the firmware about placing tables in memory
#[derive(Default)]
pub struct TableLoader(Vec<u8>);

impl TableLoader {
    const COMMAND_SIZE: usize = 128;

    fn add(mut self, command: u32, fields: &[&[u8]]) -> Self {
        let end = self.0.len() + Self::COMMAND_SIZE;
        self.0.extend(command.to_le_bytes());
        fields.iter().for_each(|field| self.0.extend(*field));
        self.0.resize(end, 0);
        self
    }

    /// Loads a file. Only a `low` one is where old systems look for the first table.
    pub fn load(self, file: &str, alignment: u32, low: bool) -> Self {
        self.add(1, &[&padded_name(file), &alignment.to_le_bytes(), &[1 + low as u8]])
    }

    /// Turns the 4-byte offset at `offset` of `file` into the address of that place in `target`.
    pub fn point(self, file: &str, offset: u32, target: &str) -> Self {
        self.add(2, &[&padded_name(file), &padded_name(target), &offset.to_le_bytes(), &[4]])
    }

    /// Sets the byte at `offset` so that `length` bytes from `start` add up to 0.
    pub fn sum(self, file: &str, offset: u32, start: u32, length: u32) -> Self {
        let numbers = [offset, start, length].map(u32::to_le_bytes);
        self.add(3, &[&padded_name(file), &numbers.concat()])
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_found_and_read() {
        let mut config = FwCfg::new(3, vec![("a", vec![1, 2]), ("etc/b", vec![7, 8, 9])]);
        config.select(FILE_LIST);
        assert_eq!(config.take(4), 2u32.to_be_bytes());
        config.offset = 4 + 64; // The second file
        let entry = config.take(64);
        assert_eq!(entry[..8], [0, 0, 0, 3, 0, 0x21, 0, 0]);
        assert_eq!(entry[8..14], *b"etc/b\0");
        config.select(0x21);
        assert_eq!([config.io_read(DATA_PORT), config.io_read(DATA_PORT)], [7, 8]);
        assert_eq!(config.take(3), [9, 0, 0]);
        config.select(CPU_COUNT);
        assert_eq!(config.take(2), [3, 0]);
        config.select(0x99);
        assert_eq!(config.take(1), [0]);
    }

    #[test]
    fn loader_commands_have_a_fixed_size() {
        let commands = TableLoader::default().load("x", 64, true).point("x", 16, "y").into_bytes();
        assert_eq!(commands.len(), 256);
        assert_eq!((commands[0], commands[60], commands[64]), (1, 64, 2));
        assert_eq!((commands[128], commands[128 + 116], commands[128 + 120]), (2, 16, 4));
    }
}
