//! Unpacks "deflate" data, the usual compression in ZIP archives.

use std::io::{self, ErrorKind, Read};

/// How far back a repetition may reach.
const WINDOW: usize = 32 << 10;
/// How much to unpack at a time.
const CHUNK: usize = 64 << 10;
const MAX_CODE_LENGTH: usize = 15;
const END_OF_BLOCK: u16 = 256;

/// The shortest repetition, and the number of extra bits, for each length symbol from 257.
const LENGTHS: [(u16, u8); 29] = [
    (3, 0), (4, 0), (5, 0), (6, 0), (7, 0), (8, 0), (9, 0), (10, 0), (11, 1), (13, 1),
    (15, 1), (17, 1), (19, 2), (23, 2), (27, 2), (31, 2), (35, 3), (43, 3), (51, 3), (59, 3),
    (67, 4), (83, 4), (99, 4), (115, 4), (131, 5), (163, 5), (195, 5), (227, 5), (258, 0),
];
/// The same for each distance symbol.
const DISTANCES: [(u16, u8); 30] = [
    (1, 0), (2, 0), (3, 0), (4, 0), (5, 1), (7, 1), (9, 2), (13, 2), (17, 3), (25, 3),
    (33, 4), (49, 4), (65, 5), (97, 5), (129, 6), (193, 6), (257, 7), (385, 7), (513, 8), (769, 8),
    (1025, 9), (1537, 9), (2049, 10), (3073, 10), (4097, 11), (6145, 11), (8193, 12), (12289, 12),
    (16385, 13), (24577, 13),
];
/// The order in which the lengths of the codes for code lengths are stored.
const LENGTH_ORDER: [usize; 19] =
    [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

enum State {
    Header,
    Stored { left: usize },
    Compressed { literals: Codes, distances: Codes },
    Done,
}

pub struct Inflate<R> {
    bits: Bits<R>,
    state: State,
    last_block: bool,
    /// The most recent output. Everything before `read` was handed out already.
    out: Vec<u8>,
    read: usize,
}

impl<R: Read> Inflate<R> {
    pub fn new(input: R) -> Self {
        let bits = Bits { input, buffer: vec![0; CHUNK], start: 0, end: 0, value: 0, count: 0 };
        let out = Vec::with_capacity(WINDOW + 2 * CHUNK);
        Self { bits, state: State::Header, last_block: false, out, read: 0 }
    }

    /// Unpacks some more, unless the end was reached.
    fn unpack(&mut self) -> io::Result<()> {
        let old = self.out.len().saturating_sub(WINDOW);
        self.out.drain(..old);
        self.read = self.out.len();
        let goal = self.out.len() + CHUNK;
        while self.out.len() < goal {
            match &mut self.state {
                State::Header => {
                    self.state = if self.last_block { State::Done } else { self.read_header()? };
                }
                State::Stored { left: 0 } => self.state = State::Header,
                State::Stored { left } => {
                    self.out.push(self.bits.take(8)? as u8);
                    *left -= 1;
                }
                State::Compressed { literals, distances } => {
                    let symbol = literals.decode(&mut self.bits)?;
                    if symbol < END_OF_BLOCK {
                        self.out.push(symbol as u8);
                        continue;
                    }
                    if symbol == END_OF_BLOCK {
                        self.state = State::Header;
                        continue;
                    }
                    let length = self.bits.take_from(&LENGTHS, symbol - END_OF_BLOCK - 1)?;
                    let symbol = distances.decode(&mut self.bits)?;
                    let distance = self.bits.take_from(&DISTANCES, symbol)?;
                    let start = self.out.len().checked_sub(distance).ok_or_else(damaged)?;
                    if distance >= length {
                        self.out.extend_from_within(start..start + length);
                    } else {
                        // The repeated part overlaps with what it adds.
                        for i in start..start + length {
                            self.out.push(self.out[i]);
                        }
                    }
                }
                State::Done => break,
            }
        }
        Ok(())
    }

    fn read_header(&mut self) -> io::Result<State> {
        let bits = &mut self.bits;
        self.last_block = bits.take(1)? == 1;
        match bits.take(2)? {
            0 => {
                bits.take(bits.count % 8)?;
                let (left, check) = (bits.take(16)?, bits.take(16)?);
                if left != check ^ 0xFFFF {
                    return Err(damaged());
                }
                Ok(State::Stored { left: left as usize })
            }
            1 => {
                let mut lengths = [8; 288];
                lengths[144..256].fill(9);
                lengths[256..280].fill(7);
                Ok(State::Compressed {
                    literals: Codes::new(&lengths)?,
                    distances: Codes::new(&[5; 30])?,
                })
            }
            2 => {
                let literal_count = bits.take(5)? as usize + 257;
                let count = literal_count + bits.take(5)? as usize + 1;
                let mut lengths = [0; 19];
                for &i in &LENGTH_ORDER[..bits.take(4)? as usize + 4] {
                    lengths[i] = bits.take(3)? as u8;
                }
                let codes = Codes::new(&lengths)?;
                let mut lengths = Vec::with_capacity(count);
                while lengths.len() < count {
                    let (value, times) = match codes.decode(bits)? {
                        16 => (*lengths.last().ok_or_else(damaged)?, 3 + bits.take(2)?),
                        17 => (0, 3 + bits.take(3)?),
                        18 => (0, 11 + bits.take(7)?),
                        length => (length as u8, 1),
                    };
                    lengths.resize(lengths.len() + times as usize, value);
                }
                if lengths.len() > count {
                    return Err(damaged());
                }
                let (literals, distances) = lengths.split_at(literal_count);
                Ok(State::Compressed {
                    literals: Codes::new(literals)?,
                    distances: Codes::new(distances)?,
                })
            }
            _ => Err(damaged()),
        }
    }
}

impl<R: Read> Read for Inflate<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.read == self.out.len() {
            self.unpack()?;
        }
        let count = buffer.len().min(self.out.len() - self.read);
        buffer[..count].copy_from_slice(&self.out[self.read..][..count]);
        self.read += count;
        Ok(count)
    }
}

/// A set of codes, as a table of all values the next `width` bits can have. Each entry holds the
/// symbol and, in the lowest four bits, the length of its code. Unused codes have length 0.
struct Codes {
    table: Vec<u16>,
    width: u32,
}

impl Codes {
    /// Assigns codes to all symbols with a length above zero.
    fn new(lengths: &[u8]) -> io::Result<Self> {
        let width = lengths.iter().copied().max().unwrap_or(0) as usize;
        let mut table = vec![0; 1 << width];
        let mut code = 0;
        for length in 1..=width.min(MAX_CODE_LENGTH) {
            code <<= 1;
            for symbol in (0..lengths.len()).filter(|&i| lengths[i] as usize == length) {
                if code >> length != 0 {
                    return Err(damaged());
                }
                // Codes arrive with their highest bit first.
                let reversed = (code as u16).reverse_bits() as usize >> (16 - length);
                for entry in table[reversed..].iter_mut().step_by(1 << length) {
                    *entry = (symbol << 4 | length) as u16;
                }
                code += 1;
            }
        }
        Ok(Self { table, width: width as u32 })
    }

    fn decode<R: Read>(&self, bits: &mut Bits<R>) -> io::Result<u16> {
        let entry = self.table[bits.peek(self.width)? as usize];
        if entry == 0 {
            return Err(damaged());
        }
        bits.skip(entry as u32 & 15)?;
        Ok(entry >> 4)
    }
}

/// Reads single bits, the lowest of each byte first.
struct Bits<R> {
    input: R,
    buffer: Vec<u8>,
    start: usize,
    end: usize,
    value: u64,
    count: u32,
}

impl<R: Read> Bits<R> {
    /// Returns the next bits without taking them. Beyond the end of the input they are zero.
    fn peek(&mut self, count: u32) -> io::Result<u32> {
        while self.count < count {
            if self.start == self.end {
                self.start = 0;
                self.end = self.input.read(&mut self.buffer)?;
                if self.end == 0 {
                    break;
                }
            }
            self.value |= (self.buffer[self.start] as u64) << self.count;
            self.start += 1;
            self.count += 8;
        }
        Ok(self.value as u32 & ((1 << count) - 1))
    }

    fn skip(&mut self, count: u32) -> io::Result<()> {
        self.count = self.count.checked_sub(count).ok_or(ErrorKind::UnexpectedEof)?;
        self.value >>= count;
        Ok(())
    }

    fn take(&mut self, count: u32) -> io::Result<u32> {
        let value = self.peek(count)?;
        self.skip(count)?;
        Ok(value)
    }

    /// Adds the extra bits of a symbol to its base value.
    fn take_from(&mut self, values: &[(u16, u8)], symbol: u16) -> io::Result<usize> {
        let &(base, extra) = values.get(symbol as usize).ok_or_else(damaged)?;
        Ok(base as usize + self.take(extra as u32)? as usize)
    }
}

fn damaged() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "the compressed data is damaged")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inflate(data: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        Inflate::new(data).read_to_end(&mut out)?;
        Ok(out)
    }

    // Made with Python's zlib.
    #[test]
    fn unpacks_every_kind_of_block() {
        assert_eq!(inflate(b"\x01\x03\x00\xfc\xffabc").unwrap(), b"abc");
        // Fixed codes, with an overlapping repetition
        assert_eq!(inflate(b"\x4b\x4c\x4a\x4e\x84\x21\x00").unwrap(), b"abcabcabcabc");
        assert_eq!(inflate(DYNAMIC).unwrap(), (0..2000u32).map(digit).collect::<Vec<_>>());
    }

    #[test]
    fn damaged_data_is_an_error() {
        assert!(inflate(b"\x01\x03\x00\xfc\xffab").is_err());
        assert!(inflate(b"\x01\x03\x00\x00\x00abc").is_err());
        assert!(inflate(b"\x07").is_err());
        assert!(inflate(&DYNAMIC[..DYNAMIC.len() / 2]).is_err());
        assert!(inflate(b"\x4b\x04\x23\x00").is_err()); // Reaches back before the start
    }

    fn digit(i: u32) -> u8 {
        b'a' + (i * i % 7 + i / 100) as u8
    }

    const DYNAMIC: &[u8] = &[
        0xb5, 0xc5, 0xc9, 0x01, 0xc4, 0x30, 0x08, 0x04, 0xb0, 0x5a, 0x37, 0xbe, 0xc1, 0x80, 0xf1,
        0x95, 0x94, 0xbf, 0x55, 0x8c, 0x3e, 0xfa, 0x3d, 0x29, 0x84, 0xf4, 0xfc, 0x90, 0xe5, 0x18,
        0x73, 0x78, 0x02, 0xb4, 0x54, 0x62, 0x88, 0x25, 0x41, 0x4b, 0x31, 0xd5, 0x9c, 0x2b, 0xb4,
        0xdc, 0x4a, 0x69, 0x39, 0x41, 0xab, 0x95, 0x4a, 0x2e, 0x04, 0x8d, 0x6b, 0xa9, 0xdc, 0x1a,
        0xb4, 0xda, 0x3a, 0x51, 0x6f, 0xd0, 0x84, 0x59, 0xa8, 0x11, 0xb4, 0xae, 0x4c, 0xac, 0x1d,
        0x5a, 0xe7, 0x6e, 0x22, 0x06, 0x4d, 0x86, 0xea, 0x90, 0x0e, 0xcd, 0xcc, 0x55, 0xd4, 0xa1,
        0x4d, 0x53, 0x9b, 0x63, 0x40, 0xb3, 0xb1, 0xdc, 0xd7, 0x80, 0xb6, 0xe7, 0xdc, 0x3e, 0x1c,
        0xda, 0x3a, 0xd3, 0xe7, 0x59, 0xd0, 0xd6, 0x5c, 0x77, 0xef, 0x0b, 0x6d, 0xbf, 0xe7, 0xbc,
        0x7b, 0x41, 0xbb, 0xf7, 0x3b, 0xfb, 0x7c, 0xd0, 0xfe,
    ];
}
