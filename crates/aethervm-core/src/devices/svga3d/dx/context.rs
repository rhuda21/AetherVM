//! What a program in the guest has set up for drawing. The guest can take it away into its memory
//! and give it back later, so it is kept in the form that it has there.

use super::super::{Home, Regions, NONE};
use super::shader::Shader;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use windows::Win32::Graphics::Direct3D11::{ID3D11GeometryShader, ID3D11InputLayout};

/// In numbers of 4 bytes
const SIZE: usize = 2048;

// Where things are in it
pub const LAYOUT: usize = 0;
/// A surface, how far apart its vertices are, and where they start
pub const VERTEX_BUFFERS: Range<usize> = 1..97;
pub const INDEX_BUFFER: usize = 97;
pub const INDEX_OFFSET: usize = 99;
pub const INDEX_FORMAT: usize = 100;
pub const TOPOLOGY: usize = 101;
pub const BLEND: usize = 102;
pub const BLEND_FACTOR: usize = 103;
pub const SAMPLE_MASK: usize = 107;
pub const DEPTH: usize = 108;
pub const STENCIL: usize = 109;
pub const RASTER: usize = 110;
pub const DEPTH_VIEW: usize = 111;
pub const TARGETS: Range<usize> = 112..120;
pub const STREAMS: Range<usize> = 128..132;
pub const STREAM_OUTPUT: usize = 132;
/// The first of the places for drawing where shaders write into surfaces, instead of targets
pub const FIRST_WRITE: usize = 143;
/// How many view ports there are, and in the second byte how many scissors
const COUNTS: usize = 144;
const PORTS: Range<usize> = 148..244;
const SCISSORS: Range<usize> = 276..340;
pub const PREDICATE: usize = 404;
const STAGES: usize = 408;
const QUERIES: Range<usize> = 1592..1656;
const TABLE_HOMES: usize = 1656;
/// What shaders can write into, for drawing and for computing
const WRITE_VIEWS: Range<usize> = 1732..1860;
pub const DRAWING_WRITES: Range<usize> = 1732..1796;
pub const COMPUTING_WRITES: Range<usize> = 1796..1860;

/// Shaders for vertices, pixels, geometry, hulls, domains and computing
pub const STAGE_COUNT: usize = 6;
pub const COMPUTING: usize = 5;
const STAGE_SIZE: usize = 193;
// Within the part of a stage, after its shader
const CONSTANTS: Range<usize> = 1..49;
const VIEWS: Range<usize> = 49..177;
const SAMPLERS: Range<usize> = 177..193;

/// The guest's tables with descriptions
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    TargetView = 0,
    DepthView = 1,
    ReadView = 2,
    Layout = 3,
    Blend = 4,
    Depth = 5,
    Raster = 6,
    Sampler = 7,
    StreamOutput = 8,
    Query = 9,
    Shader = 10,
    WriteView = 11,
}

/// How many numbers each entry of the tables has
const ENTRY_SIZES: [usize; 12] = [8, 8, 8, 256, 32, 4, 8, 16, 512, 4, 8, 16];
/// Instead of a place in a stream
pub const GO_ON: u32 = u32::MAX;
/// Where a description of what shaders write into has the number of structures there
const STRUCTURE_COUNT: usize = 8;
/// For one table
const MOST_ENTRIES: u32 = 0xFFFF - 2;

// What has changed since the host was told
pub const NEW_TARGETS: u32 = 1 << 0;
pub const NEW_PORTS: u32 = 1 << 1;
pub const NEW_SCISSORS: u32 = 1 << 2;
pub const NEW_BLEND: u32 = 1 << 3;
pub const NEW_DEPTH: u32 = 1 << 4;
pub const NEW_RASTER: u32 = 1 << 5;
pub const NEW_VERTICES: u32 = 1 << 6;
pub const NEW_INDICES: u32 = 1 << 7;
pub const NEW_TOPOLOGY: u32 = 1 << 8;
const NEW_VIEWS: u32 = 1 << 9;
const NEW_SAMPLERS: u32 = 1 << 15;
const NEW_CONSTANTS: u32 = 1 << 21;
pub const NEW_LAYOUT: u32 = 1 << 27;
pub const NEW_SHADERS: u32 = 1 << 28;
pub const NEW_STREAMS: u32 = 1 << 29;
const ALL_STAGES: u32 = (1 << STAGE_COUNT) - 1;
pub const EVERYTHING: u32 = u32::MAX;

pub fn new_views(stage: usize) -> u32 {
    NEW_VIEWS << stage
}

pub fn new_samplers(stage: usize) -> u32 {
    NEW_SAMPLERS << stage
}

pub fn new_constants(stage: usize) -> u32 {
    NEW_CONSTANTS << stage
}

#[derive(Default)]
struct Table {
    home: Option<u32>,
    entries: HashMap<u32, Box<[u32]>>,
    /// All entries that the guest may find in its memory are below this.
    end: u32,
}

pub struct Context {
    words: Box<[u32]>,
    home: Option<u32>,
    tables: [Table; ENTRY_SIZES.len()],
    /// What the host has made of shaders and layouts of vertices, or `None` if it could not
    pub shaders: HashMap<u32, Option<Rc<Shader>>>,
    pub layouts: HashMap<u32, Option<ID3D11InputLayout>>,
    /// For a stream output with a shader
    pub stream_shaders: HashMap<(u32, u32), Option<ID3D11GeometryShader>>,
    /// Where the host starts to write into each stream. Afterwards it goes on where it was.
    pub stream_starts: [u32; STREAMS.end - STREAMS.start],
    /// How many structures there are in what shaders write into, if the host was not told yet
    pub structure_counts: HashMap<u32, u32>,
    pub changes: u32,
}

fn bytes_of(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

pub fn read_words(regions: &dyn Regions, home: u32, start: usize, count: usize) -> Option<Vec<u32>> {
    let mut bytes = vec![0; count * 4];
    let word = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let is_there = regions.read(Home::Shared(home), start, &mut bytes);
    is_there.then(|| bytes.chunks_exact(4).map(word).collect())
}

fn some(home: u32) -> Option<u32> {
    (home != NONE).then_some(home)
}

/// Where a kind of shader has its part, if there is such a kind. The guest starts to count at 1.
pub fn stage_of(number: u32) -> Option<usize> {
    (1..=STAGE_COUNT as u32).contains(&number).then(|| number as usize - 1)
}

impl Context {
    pub fn new() -> Self {
        let mut words = vec![0; SIZE].into_boxed_slice();
        let mut forget = |place: Range<usize>| words[place].fill(NONE);
        forget(LAYOUT..LAYOUT + 1);
        VERTEX_BUFFERS.step_by(3).for_each(|i| forget(i..i + 1));
        for i in [INDEX_BUFFER, BLEND, DEPTH, RASTER, DEPTH_VIEW, STREAM_OUTPUT, PREDICATE] {
            forget(i..i + 1);
        }
        for place in [TARGETS, STREAMS, QUERIES, WRITE_VIEWS] {
            forget(place);
        }
        forget(TABLE_HOMES..TABLE_HOMES + ENTRY_SIZES.len());
        for stage in 0..STAGE_COUNT {
            let start = STAGES + stage * STAGE_SIZE;
            forget(start..start + 1);
            CONSTANTS.step_by(3).for_each(|i| forget(start + i..start + i + 1));
            forget(start + VIEWS.start..start + SAMPLERS.end);
        }
        words[BLEND_FACTOR..SAMPLE_MASK].fill(1f32.to_bits());
        words[SAMPLE_MASK] = u32::MAX;
        Self {
            words,
            home: None,
            tables: Default::default(),
            shaders: HashMap::new(),
            layouts: HashMap::new(),
            stream_shaders: HashMap::new(),
            stream_starts: [GO_ON; STREAMS.end - STREAMS.start],
            structure_counts: HashMap::new(),
            changes: EVERYTHING,
        }
    }

    pub fn get(&self, at: usize) -> u32 {
        self.words[at]
    }

    pub fn floats(&self, at: usize) -> [f32; 4] {
        std::array::from_fn(|i| f32::from_bits(self.words[at + i]))
    }

    pub fn set(&mut self, at: usize, val: u32, changes: u32) {
        self.words[at] = val;
        self.changes |= changes;
    }

    /// Fills a place from the given item on, as far as there is room. Items have `N` numbers.
    fn fill<const N: usize>(
        &mut self,
        place: Range<usize>,
        first: u32,
        items: impl Iterator<Item = [u32; N]>,
    ) {
        let start = (first as usize).saturating_mul(N).min(place.len());
        let slots = self.words[place][start..].chunks_exact_mut(N);
        slots.zip(items).for_each(|(slot, item)| slot.copy_from_slice(&item));
    }

    pub fn set_vertex_buffers(&mut self, first: u32, items: impl Iterator<Item = [u32; 3]>) {
        self.fill(VERTEX_BUFFERS, first, items);
        self.changes |= NEW_VERTICES;
    }

    pub fn set_targets(&mut self, depth: u32, colors: impl Iterator<Item = [u32; 1]>) {
        self.words[TARGETS].fill(NONE);
        self.fill(TARGETS, 0, colors);
        self.words[DEPTH_VIEW] = depth;
        self.changes |= NEW_TARGETS;
    }

    pub fn set_ports(&mut self, items: impl ExactSizeIterator<Item = [u32; 6]>) {
        let count = items.len().min(PORTS.len() / 6) as u32;
        self.words[COUNTS] = self.words[COUNTS] & !0xFF | count;
        self.fill(PORTS, 0, items);
        self.changes |= NEW_PORTS;
    }

    pub fn set_scissors(&mut self, items: impl ExactSizeIterator<Item = [u32; 4]>) {
        let count = items.len().min(SCISSORS.len() / 4) as u32;
        self.words[COUNTS] = self.words[COUNTS] & !0xFF00 | count << 8;
        self.fill(SCISSORS, 0, items);
        self.changes |= NEW_SCISSORS;
    }

    /// Each is a surface and where to start in it.
    pub fn set_streams(&mut self, items: impl Iterator<Item = [u32; 2]>) {
        self.words[STREAMS].fill(NONE);
        self.stream_starts.fill(GO_ON);
        let slots = self.words[STREAMS].iter_mut().zip(&mut self.stream_starts);
        slots.zip(items).for_each(|((id, start), item)| (*id, *start) = item.into());
        self.changes |= NEW_STREAMS;
    }

    /// Those before the first are targets.
    pub fn set_drawing_writes(&mut self, first: u32, ids: impl Iterator<Item = [u32; 1]>) {
        self.words[FIRST_WRITE] = first;
        self.words[DRAWING_WRITES].fill(NONE);
        self.fill(DRAWING_WRITES, 0, ids);
        self.changes |= NEW_TARGETS;
    }

    pub fn set_computing_writes(&mut self, first: u32, ids: impl Iterator<Item = [u32; 1]>) {
        self.fill(COMPUTING_WRITES, first, ids);
    }

    /// The descriptions up to the last that is used
    pub fn writes(&self, place: Range<usize>) -> &[u32] {
        let ids = &self.words[place];
        &ids[..ids.iter().rposition(|&id| id != NONE).map_or(0, |last| last + 1)]
    }

    pub fn set_structure_count(&mut self, id: u32, count: u32) -> bool {
        let Some(entry) = self.entry_mut(Kind::WriteView, id) else { return false };
        entry[STRUCTURE_COUNT] = count;
        self.structure_counts.insert(id, count);
        true
    }

    /// Lets all queries have their answers in other shared memory.
    pub fn move_queries(&mut self, home: u32) {
        const HOME: usize = 2;
        let entries = self.tables[Kind::Query as usize].entries.values_mut();
        entries.for_each(|entry| entry[HOME] = home);
    }

    pub fn ports(&self) -> impl Iterator<Item = [f32; 6]> + '_ {
        let count = (self.words[COUNTS] & 0xFF) as usize;
        let port = |port: &[u32]| std::array::from_fn(|i| f32::from_bits(port[i]));
        self.words[PORTS].chunks_exact(6).take(count).map(port)
    }

    /// Each as left, top, right and bottom
    pub fn scissors(&self) -> impl Iterator<Item = [i32; 4]> + '_ {
        let count = (self.words[COUNTS] >> 8 & 0xFF) as usize;
        let scissor = |scissor: &[u32]| std::array::from_fn(|i| scissor[i] as i32);
        self.words[SCISSORS].chunks_exact(4).take(count).map(scissor)
    }

    fn part(stage: usize, part: Range<usize>) -> Range<usize> {
        let start = STAGES + stage * STAGE_SIZE;
        start + part.start..start + part.end
    }

    pub fn set_shader(&mut self, stage: usize, id: u32) {
        self.words[STAGES + stage * STAGE_SIZE] = id;
        self.changes |= NEW_SHADERS;
    }

    pub fn shader(&self, stage: usize) -> u32 {
        self.words[STAGES + stage * STAGE_SIZE]
    }

    /// Forgets what the host has made of a description that is different now.
    fn drop_made(&mut self, table: usize, id: u32) {
        if table == Kind::Shader as usize {
            self.shaders.remove(&id);
            self.stream_shaders.clear();
        } else if table == Kind::StreamOutput as usize {
            self.stream_shaders.clear();
        } else if table == Kind::Layout as usize {
            self.layouts.remove(&id);
        } else if table == Kind::WriteView as usize {
            self.structure_counts.insert(id, 0);
        }
        self.changes |= changes_by(table);
    }

    /// A surface, where to start in it, and how many bytes
    pub fn set_constants(&mut self, stage: usize, slot: u32, item: [u32; 3]) {
        self.fill(Self::part(stage, CONSTANTS), slot, [item].into_iter());
        self.changes |= new_constants(stage);
    }

    pub fn move_constants(&mut self, stage: usize, slot: u32, offset: u32) {
        let item = self.constants(stage).nth(slot as usize);
        if let Some(item) = item {
            self.set_constants(stage, slot, [item[0], offset, item[2]]);
        }
    }

    pub fn set_views(&mut self, stage: usize, first: u32, ids: impl Iterator<Item = [u32; 1]>) {
        self.fill(Self::part(stage, VIEWS), first, ids);
        self.changes |= new_views(stage);
    }

    pub fn set_samplers(&mut self, stage: usize, first: u32, ids: impl Iterator<Item = [u32; 1]>) {
        self.fill(Self::part(stage, SAMPLERS), first, ids);
        self.changes |= new_samplers(stage);
    }

    pub fn constants(&self, stage: usize) -> impl Iterator<Item = [u32; 3]> + '_ {
        let items = self.words[Self::part(stage, CONSTANTS)].chunks_exact(3);
        items.map(|item| [item[0], item[1], item[2]])
    }

    pub fn views(&self, stage: usize) -> &[u32] {
        &self.words[Self::part(stage, VIEWS)]
    }

    pub fn samplers(&self, stage: usize) -> &[u32] {
        &self.words[Self::part(stage, SAMPLERS)]
    }

    /// Gives an entry of a table, if the guest has described it.
    /// All surfaces that are chosen for something, some of them several times
    pub fn surfaces(&self) -> Vec<u32> {
        let stage = |number: usize, part: &Range<usize>| {
            let start = STAGES + number * STAGE_SIZE;
            self.words[start + part.start..start + part.end].iter().copied()
        };
        let seen = |kind: Kind, id: u32| self.entry(kind, id).map(|entry| entry[0]);
        let mut surfaces: Vec<_> = self.words[VERTEX_BUFFERS].iter().copied().step_by(3).collect();
        surfaces.push(self.words[INDEX_BUFFER]);
        surfaces.extend(&self.words[STREAMS]);
        surfaces.extend(seen(Kind::DepthView, self.words[DEPTH_VIEW]));
        surfaces.extend(self.words[TARGETS].iter().filter_map(|&id| seen(Kind::TargetView, id)));
        surfaces.extend(self.words[WRITE_VIEWS].iter().filter_map(|&id| seen(Kind::WriteView, id)));
        for number in 0..STAGE_COUNT {
            surfaces.extend(stage(number, &CONSTANTS).step_by(3));
            surfaces.extend(stage(number, &VIEWS).filter_map(|id| seen(Kind::ReadView, id)));
        }
        surfaces
    }

    pub fn entry(&self, kind: Kind, id: u32) -> Option<&[u32]> {
        self.tables[kind as usize].entries.get(&id).map(|entry| &entry[..])
    }

    pub fn entry_mut(&mut self, kind: Kind, id: u32) -> Option<&mut [u32]> {
        self.drop_made(kind as usize, id);
        self.tables[kind as usize].entries.get_mut(&id).map(|entry| &mut entry[..])
    }

    /// Returns whether there can be such an entry.
    pub fn describe(&mut self, kind: Kind, id: u32, parts: &[&[u32]]) -> bool {
        if id >= MOST_ENTRIES {
            return false;
        }
        let mut entry = parts.concat();
        entry.resize(ENTRY_SIZES[kind as usize], 0);
        let table = &mut self.tables[kind as usize];
        table.entries.insert(id, entry.into());
        table.end = table.end.max(id + 1);
        self.drop_made(kind as usize, id);
        true
    }

    pub fn forget(&mut self, kind: Kind, id: u32) {
        self.tables[kind as usize].entries.remove(&id);
        self.drop_made(kind as usize, id);
    }

    /// Gives all shaders new shared memory, or only those that have the expected one.
    pub fn move_shaders(&mut self, expected: Option<u32>, home: u32) {
        const HOME: usize = 3;
        for entry in self.tables[Kind::Shader as usize].entries.values_mut() {
            if expected.is_none_or(|expected| entry[HOME] == expected) {
                entry[HOME] = home;
            }
        }
        // The shaders are the same there, but maybe some could not be found before.
        self.shaders.retain(|_, made| made.is_some());
        self.stream_shaders.retain(|_, made| made.is_some());
        self.changes |= NEW_SHADERS;
    }

    /// Gives it shared memory, and takes what is there if the guest says that it is of use. Returns
    /// whether that worked.
    pub fn bind(&mut self, home: u32, is_valid: bool, regions: &dyn Regions) -> bool {
        self.home = some(home);
        let Some(home) = self.home.filter(|_| is_valid) else { return true };
        let Some(words) = read_words(regions, home, 0, SIZE) else { return false };
        self.words = words.into();
        self.changes = EVERYTHING;
        true
    }

    /// Writes it into its shared memory.
    pub fn give(&self, regions: &dyn Regions) -> bool {
        let to = |home| regions.write(Home::Shared(home), 0, &bytes_of(&self.words));
        self.home.is_none_or(to)
    }

    /// Gives a table shared memory, with that many bytes that are of use.
    pub fn bind_table(&mut self, table: u32, home: u32, valid: u32, regions: &dyn Regions) -> bool {
        let index = table as usize;
        let Some(&size) = ENTRY_SIZES.get(index) else { return false };
        self.words[TABLE_HOMES + index] = home;
        let table = &mut self.tables[index];
        table.home = some(home);
        // Without a place nothing can be used. The guest will tell what there is in the next one.
        let Some(home) = table.home else { return true };
        self.changes |= changes_by(index);
        // Windows moves tables to larger memory without asking what is in them. So what the card knows
        // counts more than what is there.
        let known = std::mem::take(&mut table.entries);
        let known_end = std::mem::take(&mut table.end);
        if index == Kind::Shader as usize {
            self.shaders.clear();
            self.stream_shaders.clear();
        } else if index == Kind::StreamOutput as usize {
            self.stream_shaders.clear();
        } else if index == Kind::Layout as usize {
            self.layouts.clear();
        }
        let count = (valid as usize / 4 / size).min(MOST_ENTRIES as usize);
        if count == 0 {
            return true;
        }
        let Some(words) = read_words(regions, home, 0, count * size) else { return false };
        let entries = (0..).zip(words.chunks_exact(size));
        let is_used = |entry: &(u32, &[u32])| entry.1.iter().any(|&word| word != 0);
        table.entries = entries.filter(is_used).map(|(id, entry)| (id, entry.into())).collect();
        table.entries.extend(known);
        table.end = known_end.max(count as u32);
        true
    }

    /// Gives a table larger shared memory. What the card knows stays.
    pub fn move_table(&mut self, table: u32, home: u32) -> bool {
        let Some(place) = self.tables.get_mut(table as usize) else { return false };
        place.home = some(home);
        self.words[TABLE_HOMES + table as usize] = home;
        true
    }

    /// Writes a table into its shared memory, or into another.
    pub fn give_table(&self, table: u32, to: Option<u32>, regions: &dyn Regions) -> bool {
        let Some(place) = self.tables.get(table as usize) else { return false };
        let Some(home) = to.or(place.home) else { return true };
        let size = ENTRY_SIZES[table as usize];
        let mut words = vec![0; place.end as usize * size];
        for (&id, entry) in &place.entries {
            words[id as usize * size..][..size].copy_from_slice(entry);
        }
        words.is_empty() || regions.write(Home::Shared(home), 0, &bytes_of(&words))
    }
}

/// What must be told to the host again after a change in a table.
fn changes_by(table: usize) -> u32 {
    match table {
        0 | 1 | 11 => NEW_TARGETS,
        2 => NEW_VIEWS * ALL_STAGES,
        3 => NEW_LAYOUT,
        4 => NEW_BLEND,
        5 => NEW_DEPTH,
        6 => NEW_RASTER,
        7 => NEW_SAMPLERS * ALL_STAGES,
        8 | 10 => NEW_SHADERS,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::Memory;
    use super::*;

    const HOME: u32 = 2;

    #[test]
    fn keeps_entries_when_tables_move() {
        let memory = Memory::new();
        let table = Kind::ReadView as u32;
        let mut context = Context::new();
        assert!(context.bind_table(table, HOME, 0, &memory));
        context.describe(Kind::ReadView, 3, &[&[7, 8]]);
        // Nobody wrote it into this memory.
        assert!(context.bind_table(table, HOME, 4096, &memory));
        assert_eq!(context.entry(Kind::ReadView, 3).unwrap()[..2], [7, 8]);
        assert!(context.bind_table(table, HOME, 0, &memory));
        assert!(context.entry(Kind::ReadView, 3).is_none());
    }

    #[test]
    fn comes_back_from_the_guest() {
        let memory = Memory::new();
        let mut context = Context::new();
        assert_eq!((STAGES + STAGE_COUNT * STAGE_SIZE, WRITE_VIEWS.end + 188), (1566, SIZE));
        context.set_vertex_buffers(31, [[1, 2, 3], [4, 5, 6]].into_iter());
        context.set_vertex_buffers(u32::MAX, [[1, 2, 3]].into_iter());
        assert_eq!((context.get(96), context.get(INDEX_BUFFER)), (3, NONE));
        context.set_ports([[1f32.to_bits(); 6]; 20].into_iter());
        context.set_scissors([[1, 2, 3, 4]].into_iter());
        context.set_views(1, 127, [[7], [8]].into_iter());
        context.set_constants(5, 15, [1, 2, 3]);
        context.set_constants(5, 16, [9, 9, 9]);
        context.move_constants(5, 15, 256);
        context.set_samplers(5, 15, [[6]].into_iter());
        assert!(context.bind(HOME, false, &memory) && context.give(&memory));
        let mut other = Context::new();
        assert!(other.bind(HOME, true, &memory));
        assert_eq!((other.ports().count(), other.scissors().next()), (16, Some([1, 2, 3, 4])));
        assert_eq!((other.views(1)[127], other.samplers(1)[0], other.samplers(5)[15]), (7, NONE, 6));
        assert_eq!(other.constants(5).last(), Some([1, 256, 3]));
        assert!(!other.bind(HOME + 1, true, &memory));
    }

    #[test]
    fn keeps_tables() {
        let memory = Memory::new();
        let mut context = Context::new();
        let sampler = Kind::Sampler as u32;
        assert!(context.bind_table(sampler, HOME, 0, &memory));
        assert!(context.describe(Kind::Sampler, 3, &[&[1, 2, 3]]));
        assert!(context.describe(Kind::Sampler, 5, &[&[4], &[5]]));
        assert!(!context.describe(Kind::Sampler, MOST_ENTRIES, &[]));
        assert!(context.give_table(sampler, None, &memory));
        context.forget(Kind::Sampler, 5);
        assert!(context.move_table(sampler, HOME));
        assert_eq!(context.entry(Kind::Sampler, 3).unwrap()[..4], [1, 2, 3, 0]);
        // What was forgotten is still in the guest's memory.
        assert!(context.bind_table(sampler, HOME, 6 * 64, &memory));
        assert_eq!(context.entry(Kind::Sampler, 5).unwrap()[..3], [4, 5, 0]);
        assert_eq!(context.entry(Kind::Sampler, 4), None);
        context.forget(Kind::Sampler, 5);
        assert!(context.give_table(sampler, None, &memory));
        assert!(context.bind_table(sampler, HOME, 6 * 64, &memory));
        assert_eq!(context.entry(Kind::Sampler, 5), None);
        assert!(!context.bind_table(sampler, HOME, u32::MAX, &memory));
        assert!(!context.bind_table(12, HOME, 0, &memory));
        assert!(!context.give_table(12, None, &memory));
    }
}
