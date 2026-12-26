//! Reads Linux's usual filesystem, ext4, and the older ext2 and ext3.

use crate::volume::{Source, Volume, invalid, le16, le32, not_found};
use std::io;

const MAGIC: u16 = 0xEF53;
const ROOT_INODE: u32 = 2;
const EXTENT_MAGIC: u16 = 0xF30A;
const FEATURE_META_GROUPS: u32 = 0x10;
const FEATURE_64_BIT: u32 = 0x80;
const FLAG_EXTENTS: u32 = 0x8_0000;
const FLAG_INLINE: u32 = 0x1000_0000;
const KIND_MASK: u16 = 0xF000;
const KIND_DIR: u16 = 0x4000;
const KIND_FILE: u16 = 0x8000;
const KIND_LINK: u16 = 0xA000;
/// Where an inode says which blocks belong to it
const MAP: std::ops::Range<usize> = 0x28..0x64;
const MOST_LINKS: u32 = 16;

pub struct Ext4 {
    source: Source,
    block_size: u64,
    inodes: u32,
    inodes_per_group: u32,
    inode_size: u64,
    descriptors: u64,
    descriptor_size: u64,
    uuid: String,
}

struct Inode {
    kind: u16,
    flags: u32,
    size: u64,
    map: Vec<u8>,
}

/// Blocks in a row: the first one's place in the file, how many, and the first one's place on the
/// disk, which is `None` if they were never written.
type Run = (u64, u64, Option<u64>);

impl Ext4 {
    pub fn open(source: Source) -> io::Result<Self> {
        let sb = source.read(1024, 1024)?;
        let features = le32(&sb, 0x60);
        let block_bits = le32(&sb, 0x18);
        let (inodes, inodes_per_group) = (le32(&sb, 0), le32(&sb, 0x28));
        if le16(&sb, 0x38) != MAGIC || block_bits > 6 || inodes_per_group == 0 {
            return Err(invalid("this is not an ext4 filesystem"));
        }
        if features & FEATURE_META_GROUPS != 0 {
            return Err(invalid("the ext4 filesystem has an unsupported layout"));
        }
        let block_size = 1024 << block_bits;
        let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let uuid = [0x68..0x6C, 0x6C..0x6E, 0x6E..0x70, 0x70..0x72, 0x72..0x78];
        let uuid = uuid.map(|part| hex(&sb[part])).join("-");
        let is_64_bit = features & FEATURE_64_BIT != 0;
        Ok(Self {
            source,
            block_size,
            inodes,
            inodes_per_group,
            inode_size: if le32(&sb, 0x4C) == 0 { 128 } else { le16(&sb, 0x58).max(128) as u64 },
            descriptors: (le32(&sb, 0x14) as u64 + 1) * block_size,
            descriptor_size: if is_64_bit { le16(&sb, 0xFE).max(64) as u64 } else { 32 },
            uuid,
        })
    }

    fn inode(&self, number: u32) -> io::Result<Inode> {
        if number == 0 || number > self.inodes {
            return Err(invalid("a file has a wrong number"));
        }
        let (group, index) =
            ((number - 1) / self.inodes_per_group, (number - 1) % self.inodes_per_group);
        let place = self.descriptors + group as u64 * self.descriptor_size;
        let descriptor = self.source.read(place, self.descriptor_size)?;
        let high = if self.descriptor_size >= 64 { le32(&descriptor, 0x28) } else { 0 };
        let table = (high as u64) << 32 | le32(&descriptor, 8) as u64;
        let place = self.block(table)? + index as u64 * self.inode_size;
        let data = self.source.read(place, 128)?;
        Ok(Inode {
            kind: le16(&data, 0) & KIND_MASK,
            flags: le32(&data, 0x20),
            size: (le32(&data, 0x6C) as u64) << 32 | le32(&data, 4) as u64,
            map: data[MAP].to_vec(),
        })
    }

    fn block(&self, number: u64) -> io::Result<u64> {
        number.checked_mul(self.block_size).ok_or_else(|| invalid("a file is damaged"))
    }

    fn contents(&self, inode: &Inode) -> io::Result<Vec<u8>> {
        // Short links are where the list of blocks would be.
        if inode.kind == KIND_LINK && inode.size < MAP.len() as u64 {
            return Ok(inode.map[..inode.size as usize].to_vec());
        }
        if inode.flags & FLAG_INLINE != 0 {
            return Err(invalid("a file is stored in an unsupported way"));
        }
        let mut runs = Vec::new();
        if inode.flags & FLAG_EXTENTS != 0 {
            self.add_extents(&inode.map, 0, &mut runs)?;
        } else {
            self.add_block_map(inode, &mut runs)?;
        }
        let mut data = self.source_buffer(inode.size)?;
        for (first, count, place) in runs {
            let Some(place) = place else { continue };
            let start = self.block(first)?.min(inode.size) as usize;
            let end = self.block(first + count)?.min(inode.size) as usize;
            self.source.read_into(self.block(place)?, &mut data[start..end])?;
        }
        Ok(data)
    }

    fn source_buffer(&self, size: u64) -> io::Result<Vec<u8>> {
        const LONGEST: u64 = 1 << 30;
        if size > LONGEST {
            return Err(invalid("a file is too large"));
        }
        Ok(vec![0; size as usize])
    }

    /// Reads a node of the tree that newer files use.
    fn add_extents(&self, node: &[u8], depth: u32, runs: &mut Vec<Run>) -> io::Result<()> {
        if le16(node, 0) != EXTENT_MAGIC || depth > 5 {
            return Err(invalid("a file is damaged"));
        }
        let is_leaf = le16(node, 6) == 0;
        for entry in node[12..].chunks_exact(12).take(le16(node, 2) as usize) {
            if is_leaf {
                let place = (le16(entry, 6) as u64) << 32 | le32(entry, 8) as u64;
                let length = le16(entry, 4) as u64;
                // Longer ones are reserved, but not written.
                let (length, place) =
                    if length > 0x8000 { (length - 0x8000, None) } else { (length, Some(place)) };
                runs.push((le32(entry, 0) as u64, length, place));
            } else {
                let place = (le16(entry, 8) as u64) << 32 | le32(entry, 4) as u64;
                let node = self.source.read(self.block(place)?, self.block_size)?;
                self.add_extents(&node, depth + 1, runs)?;
            }
        }
        Ok(())
    }

    /// Reads the lists of blocks that older files use.
    fn add_block_map(&self, inode: &Inode, runs: &mut Vec<Run>) -> io::Result<()> {
        let blocks = inode.size.div_ceil(self.block_size);
        let mut next = 0;
        for i in 0..15 {
            if next >= blocks {
                break;
            }
            let levels = (i as u32).saturating_sub(11);
            self.add_blocks(le32(&inode.map, i * 4), levels, blocks, &mut next, runs)?;
        }
        Ok(())
    }

    fn add_blocks(
        &self,
        block: u32,
        levels: u32,
        blocks: u64,
        next: &mut u64,
        runs: &mut Vec<Run>,
    ) -> io::Result<()> {
        let per_list = self.block_size / 4;
        if block == 0 || levels == 0 {
            if block != 0 {
                match runs.last_mut() {
                    Some((first, count, Some(place)))
                        if *first + *count == *next && *place + *count == block as u64 =>
                    {
                        *count += 1;
                    }
                    _ => runs.push((*next, 1, Some(block as u64))),
                }
            }
            *next += per_list.pow(levels);
            return Ok(());
        }
        let list = self.source.read(self.block(block as u64)?, self.block_size)?;
        for entry in list.chunks_exact(4) {
            if *next >= blocks {
                break;
            }
            self.add_blocks(le32(entry, 0), levels - 1, blocks, next, runs)?;
        }
        Ok(())
    }

    fn entries(&self, dir: &Inode) -> io::Result<Vec<(String, u32)>> {
        let data = self.contents(dir)?;
        let mut entries = Vec::new();
        // Entries do not cross blocks.
        for block in data.chunks(self.block_size as usize) {
            let mut rest = block;
            while rest.len() >= 8 {
                let length = le16(rest, 4) as usize;
                let name = rest.get(8..8 + rest[6] as usize);
                let (true, Some(name)) = (length >= 8 && length <= rest.len(), name) else { break };
                if le32(rest, 0) != 0 && !name.is_empty() {
                    entries.push((String::from_utf8_lossy(name).into_owned(), le32(rest, 0)));
                }
                rest = &rest[length..];
            }
        }
        Ok(entries)
    }

    /// Finds a file, and follows links to it.
    fn find(&self, path: &str) -> io::Result<Inode> {
        let mut links = 0;
        // Directories on the way, and the parts that are still to come in reverse order
        let mut numbers = vec![ROOT_INODE];
        let mut parts: Vec<String> = path.split('/').rev().map(String::from).collect();
        while let Some(part) = parts.pop() {
            match &part[..] {
                "" | "." => continue,
                ".." => {
                    if numbers.len() > 1 {
                        numbers.pop();
                    }
                    continue;
                }
                _ => {}
            }
            let dir = self.inode(*numbers.last().unwrap())?;
            if dir.kind != KIND_DIR {
                return Err(not_found(path));
            }
            let entry = self.entries(&dir)?.into_iter().find(|entry| entry.0 == part);
            let number = entry.ok_or_else(|| not_found(path))?.1;
            let inode = self.inode(number)?;
            if inode.kind != KIND_LINK {
                numbers.push(number);
                continue;
            }
            links += 1;
            if links > MOST_LINKS {
                return Err(not_found(path));
            }
            let target = String::from_utf8_lossy(&self.contents(&inode)?).into_owned();
            if target.starts_with('/') {
                numbers.truncate(1);
            }
            parts.extend(target.split('/').rev().map(String::from));
        }
        self.inode(*numbers.last().unwrap())
    }
}

impl Volume for Ext4 {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let inode = self.find(path)?;
        if inode.kind != KIND_FILE {
            return Err(not_found(path));
        }
        self.contents(&inode)
    }

    fn list(&self, path: &str) -> io::Result<Vec<String>> {
        let inode = self.find(path)?;
        if inode.kind != KIND_DIR {
            return Err(not_found(path));
        }
        let names = self.entries(&inode)?.into_iter().map(|entry| entry.0);
        Ok(names.filter(|name| name != "." && name != "..").collect())
    }

    fn uuid(&self) -> Option<String> {
        Some(self.uuid.clone())
    }
}
