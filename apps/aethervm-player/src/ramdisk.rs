//! Reads files from Android's compressed ramdisks, and builds more to put on top.

/// Marks an LZ4 "legacy" stream. Linux skips it between two streams, so they can be joined.
const LZ4_MAGIC: [u8; 4] = 0x184C_2102u32.to_le_bytes();
const LZ4_BLOCK: usize = 8 << 20;

/// Finds a file in an LZ4-compressed ramdisk.
pub fn read_file(ramdisk: &[u8], path: &str) -> Option<Vec<u8>> {
    let archive = decompress(ramdisk)?;
    let mut rest = &archive[..];
    while rest.starts_with(b"070701") {
        let field = |i: usize| {
            let digits = std::str::from_utf8(rest.get(6 + i * 8..14 + i * 8)?).ok()?;
            usize::from_str_radix(digits, 16).ok()
        };
        let (size, name_size) = (field(6)?, field(11)?);
        let start = (110 + name_size).next_multiple_of(4);
        let name = rest.get(110..(110 + name_size).checked_sub(1)?)?;
        let data = rest.get(start..start + size)?;
        if name == path.as_bytes() {
            return Some(data.to_vec());
        }
        rest = rest.get((start + size).next_multiple_of(4)..)?;
    }
    None
}

/// Builds an uncompressed ramdisk. It can follow any other on a multiple of 4 bytes, and replaces
/// its files.
pub fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = Vec::new();
    for &(name, data) in files.iter().chain(&[("TRAILER!!!", &[][..])]) {
        let mut fields = [0; 13];
        fields[1] = 0o100644;
        fields[4] = 1; // Links
        fields[6] = data.len();
        fields[11] = name.len() + 1;
        archive.extend(b"070701");
        for field in fields {
            archive.extend(format!("{field:08X}").as_bytes());
        }
        archive.extend(name.as_bytes());
        archive.push(0);
        archive.resize(archive.len().next_multiple_of(4), 0);
        archive.extend(data);
        archive.resize(archive.len().next_multiple_of(4), 0);
    }
    archive
}

/// Builds a ramdisk that can follow an LZ4-compressed one and replaces its files.
pub fn build(files: &[(&str, &[u8])]) -> Vec<u8> {
    let archive = archive(files);
    // A block without any repetitions: its length, then the bytes as they are.
    assert!((15..LZ4_BLOCK).contains(&archive.len()));
    let mut block = vec![0xF0];
    let more = archive.len() - 15;
    block.resize(1 + more / 255, 255);
    block.push((more % 255) as u8);
    block.extend(archive);
    [&LZ4_MAGIC[..], &(block.len() as u32).to_le_bytes(), &block].concat()
}

fn decompress(stream: &[u8]) -> Option<Vec<u8>> {
    let mut rest = stream.strip_prefix(&LZ4_MAGIC)?;
    let mut out = Vec::new();
    while let Some((size, after)) = rest.split_first_chunk() {
        rest = after;
        if *size == LZ4_MAGIC {
            continue;
        }
        let (block, after) = rest.split_at_checked(u32::from_le_bytes(*size) as usize)?;
        decompress_block(block, &mut out)?;
        rest = after;
    }
    Some(out)
}

fn decompress_block(mut block: &[u8], out: &mut Vec<u8>) -> Option<()> {
    fn length(block: &mut &[u8], short: u8) -> Option<usize> {
        let mut length = short as usize;
        let mut last = if short == 15 { 255 } else { 0 };
        while last == 255 {
            last = *block.split_off_first()?;
            length += last as usize;
        }
        Some(length)
    }
    while let Some(&token) = block.split_off_first() {
        let literals = length(&mut block, token >> 4)?;
        out.extend(block.split_off(..literals)?);
        if block.is_empty() {
            break;
        }
        let distance = u16::from_le_bytes([*block.split_off_first()?, *block.split_off_first()?]);
        let mut left = length(&mut block, token & 15)? + 4;
        let start = out.len().checked_sub(distance as usize).filter(|&at| at < out.len())?;
        // The copied part may overlap with what it adds.
        while left > 0 {
            let part = left.min(out.len() - start);
            out.extend_from_within(start..start + part);
            left -= part;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_files_can_be_read() {
        let long = [42; 1000];
        let first = build(&[("etc/a", b"one"), ("etc/b", &long)]);
        assert_eq!(read_file(&first, "etc/a").unwrap(), b"one");
        assert_eq!(read_file(&first, "etc/b").unwrap(), long);
        assert_eq!(read_file(&first, "etc/c"), None);
        let joined = [first, build(&[("d", b"")])].concat();
        assert!(decompress(&joined).unwrap().ends_with(b"TRAILER!!!\0\0\0\0"));
        assert_eq!(read_file(b"garbage", "a"), None);
    }

    #[test]
    fn repetitions_are_expanded() {
        let mut out = Vec::new();
        // "abc", then 7 bytes from 3 back, then "!".
        decompress_block(&[0x33, b'a', b'b', b'c', 3, 0, 0x10, b'!'], &mut out).unwrap();
        assert_eq!(out, b"abcabcabca!");
        assert_eq!(decompress_block(&[0x03, 9, 9], &mut Vec::new()), None);
    }
}
