//! Builds small, uncompressed images of EROFS, Linux's read-only filesystem.

use std::collections::BTreeMap;

const BLOCK: usize = 4096;
const SUPERBLOCK_OFFSET: usize = 1024;
const MAGIC: u32 = 0xE0F5_E1E2;
/// Files are addressed in units of this many bytes.
const INODE_UNIT: usize = 32;
/// Room for one file's attributes, including its security label.
const INODE_SLOT: usize = 128;
const DIRENT_SIZE: usize = 12;
const TYPE_FILE: u8 = 1;
const TYPE_DIR: u8 = 2;
const XATTR_SECURITY: u8 = 6;

pub enum Node {
    File { data: Vec<u8>, mode: u16, label: &'static str },
    Dir { entries: BTreeMap<String, Node>, label: &'static str },
}

/// Builds an image with `root` as its top directory. Everything belongs to the root user.
pub fn build(root: &Node) -> Vec<u8> {
    let count = count(root);
    let first_data = 1 + (count * INODE_SLOT).div_ceil(BLOCK);
    let mut image = Image { bytes: vec![0; first_data * BLOCK], inodes: 0 };
    image.add(root, None);

    let blocks = (image.bytes.len() / BLOCK) as u32;
    let sb = &mut image.bytes[SUPERBLOCK_OFFSET..][..128];
    sb[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    sb[12] = BLOCK.trailing_zeros() as u8;
    sb[16..24].copy_from_slice(&(count as u64).to_le_bytes()); // The root directory is number 0
    sb[36..40].copy_from_slice(&blocks.to_le_bytes());
    sb[40..44].copy_from_slice(&1u32.to_le_bytes()); // First block with inodes
    image.bytes
}

fn count(node: &Node) -> usize {
    match node {
        Node::File { .. } => 1,
        Node::Dir { entries, .. } => 1 + entries.values().map(count).sum::<usize>(),
    }
}

struct Image {
    bytes: Vec<u8>,
    inodes: usize,
}

impl Image {
    /// Adds a file or directory with all its contents, and returns its number.
    fn add(&mut self, node: &Node, parent: Option<u64>) -> u64 {
        let slot = self.inodes;
        self.inodes += 1;
        let number = (slot * INODE_SLOT / INODE_UNIT) as u64;
        match node {
            Node::File { data, mode, label } => {
                self.write_inode(slot, 0o100000 | mode, 1, label, data);
            }
            Node::Dir { entries, label } => {
                let mut list = vec![
                    (".", number, TYPE_DIR),
                    ("..", parent.unwrap_or(number), TYPE_DIR),
                ];
                let mut links = 2;
                for (name, child) in entries {
                    let kind = if matches!(child, Node::Dir { .. }) { TYPE_DIR } else { TYPE_FILE };
                    links += (kind == TYPE_DIR) as u16;
                    list.push((name, self.add(child, Some(number)), kind));
                }
                list.sort_unstable(); // Linux looks names up with a binary search
                self.write_inode(slot, 0o040755, links, label, &directory(&list));
            }
        }
        number
    }

    fn write_inode(&mut self, slot: usize, mode: u16, links: u16, label: &str, data: &[u8]) {
        let start = (self.bytes.len() / BLOCK) as u32;
        self.bytes.extend_from_slice(data);
        self.bytes.resize(self.bytes.len().next_multiple_of(BLOCK), 0);

        const NAME: &[u8] = b"selinux";
        let mut attribute = vec![NAME.len() as u8, XATTR_SECURITY];
        attribute.extend((label.len() as u16 + 1).to_le_bytes());
        attribute.extend(NAME);
        attribute.extend(label.as_bytes());
        attribute.push(0);
        attribute.resize(attribute.len().next_multiple_of(4), 0);

        let inode = &mut self.bytes[BLOCK + slot * INODE_SLOT..][..INODE_SLOT];
        inode[2..4].copy_from_slice(&(1 + attribute.len() as u16 / 4).to_le_bytes());
        inode[4..6].copy_from_slice(&mode.to_le_bytes());
        inode[6..8].copy_from_slice(&links.to_le_bytes());
        inode[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        inode[16..20].copy_from_slice(&start.to_le_bytes());
        inode[20..24].copy_from_slice(&(slot as u32 + 1).to_le_bytes());
        inode[44..44 + attribute.len()].copy_from_slice(&attribute);
    }
}

/// Lays out a directory. Each block starts with fixed-size entries, followed by their names.
fn directory(list: &[(&str, u64, u8)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = list;
    while !rest.is_empty() {
        out.resize(out.len().next_multiple_of(BLOCK), 0);
        let mut size = 0;
        let fitting = rest.iter().take_while(|(name, ..)| {
            size += DIRENT_SIZE + name.len();
            size <= BLOCK
        });
        let (block, later) = rest.split_at(fitting.count());
        let mut name_offset = block.len() * DIRENT_SIZE;
        for (name, number, kind) in block {
            out.extend(number.to_le_bytes());
            out.extend((name_offset as u16).to_le_bytes());
            out.extend([*kind, 0]);
            name_offset += name.len();
        }
        for (name, ..) in block {
            out.extend(name.as_bytes());
        }
        rest = later;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LABEL: &str = "u:object_r:system_linker_exec:s0";

    fn le(data: &[u8], at: usize, len: usize) -> usize {
        data[at..at + len].iter().rev().fold(0, |value, &byte| value << 8 | byte as usize)
    }

    /// Returns the mode and contents of a file, found the way Linux does it.
    fn read(image: &[u8], number: usize) -> (usize, &[u8]) {
        let inode = &image[BLOCK + number * INODE_UNIT..];
        let end = 48 + le(inode, 46, 2) + 7;
        assert_eq!(&inode[48..55], b"selinux");
        assert_eq!(&inode[55..end], [LABEL.as_bytes(), b"\0"].concat());
        assert_eq!(12 + (le(inode, 2, 2) - 1) * 4, (end - 32).next_multiple_of(4));
        (le(inode, 4, 2), &image[le(inode, 16, 4) * BLOCK..][..le(inode, 8, 4)])
    }

    fn list(image: &[u8], number: usize) -> Vec<(String, usize)> {
        let mut found = Vec::new();
        for block in read(image, number).1.chunks(BLOCK) {
            let count = le(block, 8, 2) / DIRENT_SIZE;
            for i in 0..count {
                let start = le(block, i * DIRENT_SIZE + 8, 2);
                let end = if i + 1 < count { le(block, i * DIRENT_SIZE + 20, 2) } else { block.len() };
                let name = String::from_utf8_lossy(&block[start..end]);
                found.push((name.trim_end_matches('\0').into(), le(block, i * DIRENT_SIZE, 8)));
            }
        }
        found
    }

    #[test]
    fn files_can_be_found_and_read() {
        let file = |data: Vec<u8>| Node::File { data, mode: 0o644, label: LABEL };
        // Enough files that the directory needs several blocks.
        let many = (0..300).map(|i| (format!("a rather long file name {i:03}"), file(vec![1; i])));
        let sub = Node::Dir { entries: many.collect(), label: LABEL };
        let entries = [("sub".into(), sub), ("+x".into(), file(vec![7; 5000]))].into();
        let image = build(&Node::Dir { entries, label: LABEL });

        assert_eq!(image.len(), le(&image, 1024 + 36, 4) * BLOCK);
        let top = list(&image, 0);
        let names: Vec<_> = top.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["+x", ".", "..", "sub"]);
        assert_eq!(read(&image, top[0].1), (0o100644, &[7u8; 5000][..]));
        let sub = list(&image, top[3].1);
        assert_eq!(sub.len(), 302);
        assert!(sub.is_sorted());
        assert_eq!(sub[1], ("..".into(), 0));
        assert_eq!(read(&image, sub[250].1).1.len(), 248);
    }
}
