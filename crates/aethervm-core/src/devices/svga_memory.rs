//! Guest memory that VMware's graphics card uses in its newer way. The guest gives each piece a
//! number, and tells its pages in tables like those of a CPU. The surfaces, shaders and answers of 3D
//! then live there, so that the guest decides what stays in memory.

use crate::memory::GuestMemory;
use std::collections::HashMap;

pub const PAGE: usize = 4096;
/// In bytes, for one piece
pub const LARGEST: u32 = 512 << 20;
/// In pages, for the lists of all pieces together
const MOST_PAGES: usize = 1 << 20;
const MOST_PIECES: usize = 1 << 16;

/// Copies between `bytes` and guest memory that is scattered over pages. `page` gives the number of
/// each. Returns false if some of it is not there.
pub fn move_bytes(
    page: impl Fn(usize) -> Option<u64>,
    start: usize,
    bytes: &mut [u8],
    is_write: bool,
    mem: &GuestMemory,
) -> bool {
    let mut at = start;
    let mut rest = bytes;
    while !rest.is_empty() {
        let count = rest.len().min(PAGE - at % PAGE);
        let (part, next) = rest.split_at_mut(count);
        let address = page(at / PAGE).and_then(|page| page.checked_mul(PAGE as u64));
        let Some(address) = address.map(|address| address + (at % PAGE) as u64) else {
            return false;
        };
        if !mem.contains(address, count as u64) {
            return false;
        }
        if is_write {
            mem.write_bytes(address as usize, part);
        } else {
            mem.read_bytes(address as usize, part);
        }
        (at, rest) = (at + count, next);
    }
    true
}

enum Pages {
    /// All follow the first.
    Row(u64),
    List(Vec<u64>),
}

impl Pages {
    fn listed(&self) -> usize {
        match self {
            Self::Row(_) => 0,
            Self::List(list) => list.len(),
        }
    }
}

struct Piece {
    layout: u32,
    base: u64,
    size: u32,
    pages: Pages,
}

#[derive(Default)]
pub struct SharedMemory {
    pieces: HashMap<u32, Piece>,
}

/// Reads the page numbers in some pages, each of 4 or 8 bytes, until there are `count`.
fn read_table(tables: &[u64], width: usize, count: usize, mem: &GuestMemory) -> Option<Vec<u64>> {
    let mut bytes = vec![0; count * width];
    let is_there = move_bytes(|i| tables.get(i).copied(), 0, &mut bytes, false, mem);
    let number = |bytes: &[u8]| bytes.iter().rev().fold(0, |val, &byte| val << 8 | byte as u64);
    is_there.then(|| bytes.chunks_exact(width).map(number).collect())
}

/// Finds the pages of a piece. `base` is the number of its only page or of its table, by `layout`.
fn find_pages(layout: u32, base: u64, size: u32, mem: &GuestMemory) -> Option<Pages> {
    const ROW: u32 = 3;
    const EMPTY: u32 = 7;
    let count = (size as usize).div_ceil(PAGE);
    let (depth, width) = match layout {
        ROW => return Some(Pages::Row(base)),
        EMPTY => return Some(Pages::List(Vec::new())),
        0..=2 => (layout, 4),
        4..=6 => (layout - 4, 8),
        _ => return None,
    };
    let per_page = PAGE / width;
    let first = [base];
    let list = match depth {
        0 if count <= 1 => first.to_vec(),
        1 if count <= per_page => read_table(&first, width, count, mem)?,
        2 if count <= per_page * per_page => {
            let tables = read_table(&first, width, count.div_ceil(per_page), mem)?;
            read_table(&tables, width, count, mem)?
        }
        _ => return None,
    };
    Some(Pages::List(list))
}

impl SharedMemory {
    /// Returns whether that makes sense.
    pub fn define(&mut self, id: u32, layout: u32, base: u64, size: u32, mem: &GuestMemory) -> bool {
        self.pieces.remove(&id);
        if size > LARGEST || self.pieces.len() >= MOST_PIECES {
            return false;
        }
        let Some(pages) = find_pages(layout, base, size, mem) else { return false };
        let used: usize = self.pieces.values().map(|piece| piece.pages.listed()).sum();
        if used + pages.listed() > MOST_PAGES {
            return false;
        }
        self.pieces.insert(id, Piece { layout, base, size, pages });
        true
    }

    /// The guest has changed the table of a piece.
    pub fn update(&mut self, id: u32, mem: &GuestMemory) -> bool {
        let Some(&Piece { layout, base, size, .. }) = self.pieces.get(&id) else { return false };
        self.define(id, layout, base, size, mem)
    }

    pub fn remove(&mut self, id: u32) {
        self.pieces.remove(&id);
    }

    pub fn clear(&mut self) {
        self.pieces.clear();
    }

    /// Reads from a piece, or writes to it. Returns false if it does not have that part.
    pub fn move_bytes(
        &self,
        id: u32,
        start: usize,
        bytes: &mut [u8],
        is_write: bool,
        mem: &GuestMemory,
    ) -> bool {
        let Some(piece) = self.pieces.get(&id) else { return false };
        if start.checked_add(bytes.len()).is_none_or(|end| end > piece.size as usize) {
            return false;
        }
        let page = |i: usize| match &piece.pages {
            Pages::Row(first) => first.checked_add(i as u64),
            Pages::List(list) => list.get(i).copied(),
        };
        move_bytes(page, start, bytes, is_write, mem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_pages_through_tables() {
        let mem = GuestMemory::for_tests(0x20000);
        let mut shared = SharedMemory::default();
        let size = 2 * PAGE as u32;
        // Page 9 and then page 3, in one table and through two
        mem.write_u32(0x1000, 9);
        mem.write_u32(0x1004, 3);
        mem.write_u64(0x2000, 9);
        mem.write_u64(0x2008, 3);
        mem.write_u64(0x4000, 2);
        mem.write_bytes(0x9FFF, &[7]);
        mem.write_bytes(0x3000, &[8]);
        for (id, (layout, base)) in [(1, 1), (5, 2), (6, 4)].into_iter().enumerate() {
            assert!(shared.define(id as u32, layout, base, size, &mem));
            let mut bytes = [0; 2];
            assert!(shared.move_bytes(id as u32, PAGE - 1, &mut bytes, false, &mem));
            assert_eq!(bytes, [7, 8]);
        }
        // Pages in a row, up to the end
        assert!(shared.define(4, 3, 8, size, &mem));
        assert!(shared.move_bytes(4, 2 * PAGE - 1, &mut [6], true, &mem));
        assert!(!shared.move_bytes(4, 2 * PAGE - 1, &mut [6; 2], true, &mem));
        assert!(shared.move_bytes(0, PAGE - 1, &mut [0], false, &mem));
        // The guest moves a page.
        mem.write_u32(0x1004, 8);
        assert!(shared.update(0, &mem));
        let mut byte = [0];
        assert!(shared.move_bytes(0, 2 * PAGE - 1, &mut byte, false, &mem));
        assert_eq!(byte, mem.read_u32(0x8FFF - 3).to_le_bytes()[3..]);
    }

    #[test]
    fn refuses_nonsense() {
        let mem = GuestMemory::for_tests(0x20000);
        let mut shared = SharedMemory::default();
        assert!(!shared.define(1, 0, 1, 5000, &mem)); // Too large for one page
        assert!(!shared.define(1, 1, 1, LARGEST, &mem));
        assert!(!shared.define(1, 9, 1, 1, &mem));
        assert!(!shared.define(1, 3, 1, u32::MAX, &mem));
        assert!(!shared.define(1, 5, u64::MAX, 5000, &mem));
        assert!(shared.define(1, 3, u64::MAX, 5000, &mem));
        assert!(!shared.move_bytes(1, 4096, &mut [0], false, &mem));
        assert!(!shared.move_bytes(1, usize::MAX, &mut [0], false, &mem));
        assert!(!shared.move_bytes(2, 0, &mut [], false, &mem));
        assert!(!shared.update(2, &mem));
        shared.clear();
        assert!(!shared.move_bytes(1, 0, &mut [], false, &mem));
    }
}
