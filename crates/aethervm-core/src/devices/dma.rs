//! The two DMA controllers (Intel 8237) of old PCs. Cards from before PCI cannot reach memory
//! themselves: a channel of these gives them a place in it and counts along.

use crate::memory::GuestMemory;
use std::ops::RangeInclusive;

const FIRST: RangeInclusive<u16> = 0x00..=0x0F;
/// The second one moves 16 bits at once, and uses every other port.
const SECOND: RangeInclusive<u16> = 0xC0..=0xDF;
/// The upper part of the address for each channel. Port 0x80 is used for messages of the BIOS.
const PAGES: RangeInclusive<u16> = 0x81..=0x8F;
const PAGE_CHANNELS: [(u16, usize); 8] =
    [(0x87, 0), (0x83, 1), (0x81, 2), (0x82, 3), (0x8F, 4), (0x8B, 5), (0x89, 6), (0x8A, 7)];

const MODE_REPEAT: u8 = 1 << 4;
const MODE_DOWN: u8 = 1 << 5;

#[derive(Clone, Copy, Default)]
struct Channel {
    first: u16,
    first_count: u16,
    at: u16,
    /// One less than there is to do
    count: u16,
    mode: u8,
    is_masked: bool,
}

pub struct Dma {
    channels: [Channel; 8],
    pages: [u8; 16],
    /// Whether the next byte of a register is the upper one, for each controller
    is_upper: [bool; 2],
    /// Which channels have come to the end since this was last read
    done: [u8; 2],
}

impl Dma {
    pub fn new() -> Self {
        let channel = Channel { is_masked: true, ..Default::default() };
        Self { channels: [channel; 8], pages: [0; 16], is_upper: [false; 2], done: [0; 2] }
    }

    pub fn claims_port(port: u16) -> bool {
        FIRST.contains(&port) || SECOND.contains(&port) || PAGES.contains(&port)
    }

    /// The controller, and its register
    fn register(port: u16) -> (usize, u16) {
        if FIRST.contains(&port) { (0, port) } else { (1, (port - SECOND.start()) / 2) }
    }

    pub fn read(&mut self, port: u16) -> u8 {
        if PAGES.contains(&port) {
            return self.pages[port as usize % 16];
        }
        let (controller, register) = Self::register(port);
        match register {
            0..=7 => {
                let channel = &self.channels[controller * 4 + register as usize / 2];
                let val = if register % 2 == 0 { channel.at } else { channel.count };
                self.is_upper[controller] ^= true;
                val.to_le_bytes()[!self.is_upper[controller] as usize]
            }
            8 => std::mem::take(&mut self.done[controller]),
            0xF => {
                let channels = self.channels[controller * 4..][..4].iter().enumerate();
                0xF0 | channels.map(|(i, channel)| (channel.is_masked as u8) << i).sum::<u8>()
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, port: u16, val: u8) {
        if PAGES.contains(&port) {
            self.pages[port as usize % 16] = val;
            return;
        }
        let (controller, register) = Self::register(port);
        let channels = &mut self.channels[controller * 4..][..4];
        let chosen = val as usize % 4;
        match register {
            0..=7 => {
                let channel = &mut channels[register as usize / 2];
                let first =
                    if register % 2 == 0 { &mut channel.first } else { &mut channel.first_count };
                let mut bytes = first.to_le_bytes();
                bytes[self.is_upper[controller] as usize] = val;
                *first = u16::from_le_bytes(bytes);
                if register % 2 == 0 {
                    channel.at = channel.first;
                } else {
                    channel.count = channel.first_count;
                }
                self.is_upper[controller] ^= true;
            }
            0xA => channels[chosen].is_masked = val & 4 != 0,
            0xB => channels[chosen].mode = val,
            0xC => self.is_upper[controller] = false,
            0xD => {
                self.is_upper[controller] = false;
                self.done[controller] = 0;
                channels.iter_mut().for_each(|channel| channel.is_masked = true);
            }
            0xE => channels.iter_mut().for_each(|channel| channel.is_masked = false),
            0xF => {
                for (i, channel) in channels.iter_mut().enumerate() {
                    channel.is_masked = val >> i & 1 != 0;
                }
            }
            _ => {}
        }
    }

    /// Whether a channel moves 16 bits at once
    pub fn is_wide(channel: usize) -> bool {
        channel >= 4
    }

    /// Has `channel` go on by up to `bytes`, and `work` do something with each place in memory.
    /// Returns for how many it was ready.
    fn run(&mut self, channel: usize, bytes: usize, mut work: impl FnMut(u64, usize)) -> usize {
        let size = 1 + Self::is_wide(channel) as usize;
        let port = PAGE_CHANNELS.iter().find(|known| known.1 == channel).map_or(0, |known| known.0);
        let page = self.pages[port as usize % 16] as u64;
        let state = &mut self.channels[channel];
        let mut left = bytes / size;
        while left > 0 && !state.is_masked {
            let goes_down = state.mode & MODE_DOWN != 0;
            let until_end = 0x1_0000 - state.at as usize;
            let until_done = state.count as usize + 1;
            let part = if goes_down { 1 } else { left.min(until_end).min(until_done) };
            let at = match size {
                1 => page << 16 | state.at as u64,
                _ => (page & 0xFE) << 16 | (state.at as u64) << 1,
            };
            work(at, part * size);
            let step = if goes_down { u16::MAX } else { part as u16 };
            state.at = state.at.wrapping_add(step);
            state.count = state.count.wrapping_sub(part as u16);
            left -= part;
            if part == until_done {
                self.done[channel / 4] |= 1 << (channel % 4);
                if state.mode & MODE_REPEAT != 0 {
                    (state.at, state.count) = (state.first, state.first_count);
                } else {
                    state.is_masked = true;
                }
            }
        }
        (bytes / size - left) * size
    }

    /// Fetches up to `count` bytes for a card. There are fewer if the channel is not ready.
    pub fn fetch(&mut self, channel: usize, count: usize, mem: &GuestMemory) -> Vec<u8> {
        let mut data = Vec::with_capacity(count);
        self.run(channel, count, |at, size| {
            let mut part = vec![0; size];
            if mem.contains(at, size as u64) {
                mem.read_bytes(at as usize, &mut part);
            }
            data.extend(part);
        });
        data
    }

    /// Writes the same few bytes again and again. Returns how many the channel was ready for.
    pub fn fill(&mut self, channel: usize, count: usize, with: &[u8], mem: &GuestMemory) -> usize {
        self.run(channel, count, |at, size| {
            let part: Vec<u8> = with.iter().copied().cycle().take(size).collect();
            if mem.contains(at, size as u64) {
                mem.write_bytes(at as usize, &part);
            }
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Sets a channel up like a driver does.
    pub fn set_up(write: &mut dyn FnMut(u16, u8), channel: u16, address: u32, size: u32, repeat: bool) {
        let page = PAGE_CHANNELS.iter().find(|known| known.1 == channel as usize).unwrap().0;
        let (base, step) = if channel < 4 { (0, 1) } else { (0xC0, 2) };
        let (at, count) = if channel < 4 {
            (address as u16, size as u16 - 1)
        } else {
            ((address >> 1) as u16, (size / 2) as u16 - 1)
        };
        let chosen = channel as u8 % 4;
        write(base + 0xA * step, 4 | chosen);
        write(base + 0xC * step, 0);
        write(base + 0xB * step, 0x48 | (repeat as u8) << 4 | chosen);
        for (register, val) in [(0, at), (1, count)] {
            for byte in val.to_le_bytes() {
                write(base + (chosen as u16 * 2 + register) * step, byte);
            }
        }
        write(page, (address >> 16) as u8);
        write(base + 0xA * step, chosen);
    }

    #[test]
    fn a_channel_repeats_its_part_of_memory() {
        let mem = GuestMemory::for_tests(0x40000);
        mem.write_bytes(0x2_0100, &[1, 2, 3, 4, 5, 6]);
        for channel in [1, 5] {
            let mut dma = Dma::new();
            assert_eq!(dma.fetch(channel as usize, 4, &mem), []);
            set_up(&mut |port, val| dma.write(port, val), channel, 0x2_0100, 6, true);
            assert_eq!(dma.fetch(channel as usize, 10, &mem), [1, 2, 3, 4, 5, 6, 1, 2, 3, 4]);
            // What is left, as the driver reads it
            let (count, clear) = if channel == 1 { (3, 0xC) } else { (0xC6, 0xD8) };
            dma.write(clear, 0);
            let left = dma.read(count) as usize | (dma.read(count) as usize) << 8;
            assert_eq!(left, if channel == 1 { 1 } else { 0 });
            assert_eq!(dma.read(if channel == 1 { 8 } else { 0xD0 }), 1 << (channel % 4));
        }
    }

    #[test]
    fn a_channel_without_repeating_stops() {
        let mem = GuestMemory::for_tests(0x20000);
        let mut dma = Dma::new();
        set_up(&mut |port, val| dma.write(port, val), 1, 0x1_FFFE, 4, false);
        // The address stays in its 64 KB.
        assert_eq!(dma.fill(1, 9, &[0x80], &mem), 4);
        let mut bytes = [0; 2];
        mem.read_bytes(0x1_0000, &mut bytes);
        assert_eq!(bytes, [0x80; 2]);
        assert_eq!(dma.fill(1, 9, &[0x80], &mem), 0);
        assert_eq!(dma.read(0xF) & 0xF, 0xF);
    }
}
