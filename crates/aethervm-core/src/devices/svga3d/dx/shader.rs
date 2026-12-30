//! Turns the guest's shaders into the host's. Both have the same instructions, but Direct3D wants
//! them in a container that also lists what goes in and out, and has a checksum. The guest's have a
//! few more instructions, which are replaced.

use super::device::Device;
use windows::core::{s, Interface, Result, PCSTR};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D11::*;

/// In bytes
pub const LARGEST: u32 = 1 << 20;

// Instructions
const AND: u32 = 1;
const IMAX: u32 = 36;
const INEG: u32 = 40;
const CUSTOM_DATA: u32 = 53;
const OF_TABLE: u32 = 3;
const MOVC: u32 = 55;
const UDIV: u32 = 78;
const XOR: u32 = 87;
const DECLARE_RESOURCE: u32 = 88;
const DECLARE_INPUT: u32 = 95;
const DECLARE_INPUT_SGV: u32 = 96;
const DECLARE_INPUT_SIV: u32 = 97;
const DECLARE_PIXEL_INPUT: u32 = 98;
const DECLARE_PIXEL_INPUT_SGV: u32 = 99;
const DECLARE_PIXEL_INPUT_SIV: u32 = 100;
const DECLARE_OUTPUT: u32 = 101;
const DECLARE_OUTPUT_SGV: u32 = 102;
const DECLARE_OUTPUT_SIV: u32 = 103;
const DECLARE_TEMPS: u32 = 104;
const OF_VMWARE: u32 = 107;
const DECLARE_FLAGS: u32 = 106;
/// Shaders for hulls have parts: declarations, one for each point, and those for whole patches.
const PART_DECLARATIONS: u32 = 113;
const PART_POINTS: u32 = 114;
const PART_PATCH: u32 = 115;
const PART_PATCH_LAST: u32 = 116;
const DECLARE_STREAM: u32 = 143;
const DECLARE_INPUT_POINTS: u32 = 147;
const DECLARE_OUTPUT_POINTS: u32 = 148;
const DECLARE_SHAPE: u32 = 149;
const DECLARE_PIECES: u32 = 151;
const DECLARE_WRITE_TYPED: u32 = 156;
const DECLARE_WRITE_RAW: u32 = 157;
const DECLARE_WRITE_STRUCTURED: u32 = 158;
const DECLARE_RESOURCE_RAW: u32 = 161;
const DECLARE_RESOURCE_STRUCTURED: u32 = 162;

// What instructions work with
const TEMP: u32 = 0;
const IMMEDIATE: u32 = 4;
const PRIMITIVE_ID: u32 = 11;
const DEPTH: u32 = 12;
const NOTHING: u32 = 13;
const COVERAGE: u32 = 15;
const POINT_OF_PATCH: u32 = 25;
const OUTPUT_POINT_OF_PATCH: u32 = 26;
const OF_PATCH: u32 = 27;
const COVERAGE_INPUT: u32 = 35;

const NO_REGISTER: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Pixel = 0,
    Vertex = 1,
    Geometry = 2,
    Hull = 3,
    Domain = 4,
    Compute = 5,
}

/// A value that goes into a shader or out of it
#[derive(Clone, Debug, PartialEq)]
struct Value {
    name: &'static str,
    index: u32,
    /// Its meaning for the graphics card, or 0
    meaning: u32,
    register: u32,
    mask: u32,
    /// Shaders for geometry can have several streams.
    stream: u32,
}

/// How a shader divides surfaces, or what it takes from the one that did
#[derive(Debug, Default)]
struct Division {
    /// Whether surfaces are lines, triangles or squares
    shape: u32,
    /// What they are divided into
    pieces: u32,
    /// How many points a surface has before and after
    counts: [u32; 2],
    /// What there is for each point, and for the whole surface
    points: Vec<Value>,
    patch: Vec<Value>,
}

impl Division {
    const LINES: u32 = 1;
    const TRIANGLES: u32 = 2;
    const SQUARES: u32 = 3;

    /// Whether the graphics card gets all that it needs to divide surfaces with `count` points.
    /// Direct3D does not check this, and the card may read anything instead and then hang.
    fn fits(&self, domain: &Division, count: u32) -> bool {
        const INTO_LINES: u32 = 2;
        const INTO_TRIANGLES: std::ops::RangeInclusive<u32> = 3..=4;
        // The meanings of the numbers that tell how finely to divide
        let needed: &[(u32, u32)] = match self.shape {
            Self::LINES => &[(15, 1), (16, 1)],
            Self::TRIANGLES => &[(13, 3), (14, 1)],
            Self::SQUARES => &[(11, 4), (12, 2)],
            _ => return false,
        };
        let has_all = needed.iter().all(|&(meaning, count)| {
            (0..count).all(|i| {
                let is_it = |value: &Value| match meaning {
                    15 | 16 => value.meaning == meaning,
                    _ => (value.meaning, value.index) == (meaning, i),
                };
                self.patch.iter().any(is_it)
            })
        });
        let can_be = match self.shape {
            Self::LINES => !INTO_TRIANGLES.contains(&self.pieces),
            _ => self.pieces != INTO_LINES,
        };
        let gives = |given: &[Value], wanted: &[Value]| {
            wanted.iter().all(|wanted| {
                let mut same = given.iter().filter(|given| given.register == wanted.register);
                same.any(|given| wanted.mask & !given.mask == 0 && given.meaning == wanted.meaning)
            })
        };
        let gives_points = domain.points.is_empty()
            || self.counts[1] == domain.counts[0] && gives(&self.points, &domain.points);
        has_all
            && can_be
            && (1..=32).contains(&count)
            && self.counts[0] <= count
            && self.shape == domain.shape
            && gives_points
            && gives(&self.patch, &domain.patch)
    }
}

#[derive(Debug)]
struct Program {
    division: Division,
    kind: Kind,
    code: Vec<u32>,
    inputs: Vec<Value>,
    outputs: Vec<Value>,
    /// What a shader for hulls tells one for domains about a whole patch
    patch: Vec<Value>,
    views: Vec<(u32, u32)>,
    writes: Vec<(u32, u32)>,
    /// What the graphics card must be able to do, as Direct3D's bits
    needs: u32,
}

pub struct Shader {
    division: Division,
    kind: Kind,
    pub object: ID3D11DeviceChild,
    /// Which kinds of textures it wants in which places, by Direct3D's numbers for instructions
    pub views: Vec<(u32, u32)>,
    /// The same for what it writes into
    pub writes: Vec<(u32, u32)>,
    /// To make another from it that also writes into streams
    code: Vec<u8>,
    outputs: Vec<Value>,
}

/// How many words something takes that an instruction works with
fn operand_length(words: &[u32]) -> Option<usize> {
    let token = *words.first()?;
    let mut at = 1;
    let mut extension = token;
    while extension >> 31 != 0 {
        extension = *words.get(at)?;
        at += 1;
    }
    if token >> 12 & 0xFF == IMMEDIATE {
        at += match token & 3 {
            1 => 1,
            2 => 4,
            _ => 0,
        };
    }
    for i in 0..token >> 20 & 3 {
        let kind = token >> (22 + 3 * i) & 7;
        at += match kind {
            0 | 3 => 1,
            1 | 4 => 2,
            _ => 0,
        };
        if (2..=4).contains(&kind) {
            at += operand_length(words.get(at..)?)?;
        }
    }
    (at <= words.len()).then_some(at)
}

/// The first word of an instruction, with the number of all its words
fn instruction(number: u32, parts: &[&[u32]]) -> Vec<u32> {
    let mut words = vec![number];
    parts.iter().for_each(|part| words.extend(*part));
    words[0] |= (words.len() as u32) << 24;
    words
}

/// Divides numbers with signs, for which Direct3D has no instruction. `temp` is the first of three
/// registers that nothing else uses.
fn divide(operands: &[u32], temp: u32) -> Option<Vec<u32>> {
    const LARGE: u32 = 2 | 1 << 20 | TEMP << 12;
    let to = |i: u32| [LARGE | 0xF << 4, temp + i];
    let from = |i: u32| [LARGE | 1 << 2 | 0xE4 << 4, temp + i];
    let mut rest = operands;
    let mut next = || {
        let (operand, after) = rest.split_at(operand_length(rest)?);
        rest = after;
        Some(operand)
    };
    let (result, _remainder, a, b) = (next()?, next()?, next()?, next()?);
    let nothing = [NOTHING << 12];
    let sign = [1 | IMMEDIATE << 12, 1 << 31];
    let all = [
        instruction(XOR, &[&to(2), a, b]),
        instruction(AND, &[&to(2), &from(2), &sign]),
        instruction(INEG, &[&to(0), a]),
        instruction(IMAX, &[&to(0), a, &from(0)]),
        instruction(INEG, &[&to(1), b]),
        instruction(IMAX, &[&to(1), b, &from(1)]),
        instruction(UDIV, &[&to(0), &nothing, &from(0), &from(1)]),
        instruction(INEG, &[&to(1), &from(0)]),
        instruction(MOVC, &[result, &from(2), &from(1), &from(0)]),
    ];
    Some(all.concat())
}

/// The name for a meaning, as Direct3D calls it, with its index and the meaning in lists of values.
/// Those count the edges of a patch, while instructions name each.
fn name_of(meaning: u32) -> Option<(&'static str, u32, u32)> {
    const EDGE: &str = "SV_TessFactor";
    const INSIDE: &str = "SV_InsideTessFactor";
    match meaning {
        11..=14 => return Some((EDGE, meaning - 11, 11)),
        15..=16 => return Some((INSIDE, meaning - 15, 12)),
        17..=19 => return Some((EDGE, meaning - 17, 13)),
        20 => return Some((INSIDE, 0, 14)),
        21 => return Some((EDGE, 1, 15)),
        22 => return Some((EDGE, 0, 16)),
        _ => {}
    }
    const NAMES: [&str; 10] = [
        "SV_Position",
        "SV_ClipDistance",
        "SV_CullDistance",
        "SV_RenderTargetArrayIndex",
        "SV_ViewportArrayIndex",
        "SV_VertexID",
        "SV_PrimitiveID",
        "SV_InstanceID",
        "SV_IsFrontFace",
        "SV_SampleIndex",
    ];
    NAMES.get((meaning as usize).checked_sub(1)?).map(|name| (*name, 0, meaning))
}

/// The same names, but with an end that Direct3D can find
fn name_for_streams(name: &str) -> Option<PCSTR> {
    const NAMES: [(&str, PCSTR); 7] = [
        ("V", s!("V")),
        ("SV_Position", s!("SV_Position")),
        ("SV_ClipDistance", s!("SV_ClipDistance")),
        ("SV_CullDistance", s!("SV_CullDistance")),
        ("SV_RenderTargetArrayIndex", s!("SV_RenderTargetArrayIndex")),
        ("SV_ViewportArrayIndex", s!("SV_ViewportArrayIndex")),
        ("SV_PrimitiveID", s!("SV_PrimitiveID")),
    ];
    NAMES.iter().find(|names| names.0 == name).map(|names| names.1)
}

/// Reads what a declaration says about a value. `words` are those after the first.
fn read_value(kind: Kind, is_input: bool, has_meaning: bool, words: &[u32]) -> Option<Value> {
    let length = operand_length(words)?;
    let token = words[0];
    // Shaders for geometry also tell how many vertices there are, before the register.
    let register = if token >> 20 & 3 == 0 { NO_REGISTER } else { words[length - 1] };
    let mask = if token & 3 == 2 { token >> 4 & 0xF } else { 1 };
    let mut value = Value { name: "V", index: register, meaning: 0, register, mask, stream: 0 };
    let (operand, meaning) = (token >> 12 & 0xFF, words.get(length));
    (value.name, value.index, value.meaning) = match operand {
        PRIMITIVE_ID => ("SV_PrimitiveID", 0, 7),
        DEPTH => ("SV_Depth", 0, 0),
        COVERAGE | COVERAGE_INPUT => ("SV_Coverage", 0, 0),
        38 => ("SV_DepthGreaterEqual", 0, 0),
        39 => ("SV_DepthLessEqual", 0, 0),
        _ if has_meaning && *meaning? != 0 => name_of(*meaning?)?,
        _ if kind == Kind::Pixel && !is_input => ("SV_Target", register, 0),
        _ if kind == Kind::Vertex && is_input => (INPUT_NAME, register, 0),
        _ => (value.name, register, 0),
    };
    Some(value)
}

/// What inputs of shaders for vertices are called
const INPUT_NAME: &str = "A";

/// Puts values in order and those together that are in one place.
fn tidy(values: Vec<Value>) -> Vec<Value> {
    let mut tidy: Vec<Value> = Vec::new();
    for value in values {
        let is_same = |other: &&mut Value| {
            (other.stream, other.register, other.meaning, other.name, other.index)
                == (value.stream, value.register, value.meaning, value.name, value.index)
        };
        match tidy.iter_mut().find(is_same) {
            Some(other) => other.mask |= value.mask,
            None => tidy.push(value),
        }
    }
    tidy.sort_by_key(|value| (value.stream, value.register, value.mask));
    // Several values can have the same meaning, like distances. Edges have their own numbers.
    const EDGES: u32 = 11;
    for i in 0..tidy.len() {
        if (1..EDGES).contains(&tidy[i].meaning) {
            let (name, stream) = (tidy[i].name, tidy[i].stream);
            let is_same = |other: &&Value| (other.name, other.stream) == (name, stream);
            tidy[i].index = tidy[..i].iter().filter(is_same).count() as u32;
        }
    }
    tidy
}

/// Writes numbers from the table of a shader into an instruction. Linux reads them there from fixed
/// places, unlike Microsoft's compiler, and Windows' own renderer then finds only zeros.
fn with_numbers(whole: &[u32], table: &[u32]) -> Option<Vec<u32>> {
    const TABLE: u32 = 9;
    const NUMBERS: u32 = 4 << 12;
    const MORE: u32 = 1 << 31;
    const NEGATED: u32 = 1;
    const WITHOUT_SIGN: u32 = 2;
    // From adding to making a float of it
    let is_whole = (30..=43).contains(&(whole[0] & 0x7FF)) && whole[0] & 0x7FF != 31;
    let mut at = 1;
    while whole[at - 1] & MORE != 0 {
        at += 1;
        whole.get(at - 1)?;
    }
    let mut made = whole[..at].to_vec();
    while at < whole.len() {
        let operand = &whole[at..];
        let length = operand_length(operand)?;
        let (token, operand) = (operand[0], operand.get(..length)?);
        at += length;
        // With one index, which is a plain number
        let is_fixed = token >> 12 & 0xFF == TABLE && token >> 20 & 0x1F == 1;
        if !is_fixed {
            made.extend(operand);
            continue;
        }
        let entry = operand[length - 1] as usize;
        // AMD's driver does not negate numbers in instructions, so that is done here.
        let changes = if token & MORE != 0 { operand[1] >> 6 & 3 } else { 0 };
        let number = |part: u32| {
            let place = entry.checked_mul(4).and_then(|at| at.checked_add(part as usize));
            let mut number = place.and_then(|place| table.get(place)).copied().unwrap_or(0);
            if changes & WITHOUT_SIGN != 0 {
                number = if is_whole { (number as i32).unsigned_abs() } else { number << 1 >> 1 };
            }
            match changes & NEGATED != 0 {
                true if is_whole => number.wrapping_neg(),
                true => number ^ 1 << 31,
                false => number,
            }
        };
        let is_single = token >> 2 & 3 == 2;
        made.push(NUMBERS | if is_single { 1 } else { 2 });
        let count = if is_single { 1 } else { 4 };
        made.extend((0..count).map(|i| number(token >> (4 + 2 * i) & 3)));
    }
    let length = made.len() as u32;
    if length > 0x7F {
        return None;
    }
    made[0] = made[0] & !(0x7F << 24) | length << 24;
    Some(made)
}

fn read(words: &[u32]) -> Option<Program> {
    let &[version, length, ..] = words else { return None };
    let kind = match version >> 16 {
        0 => Kind::Pixel,
        1 => Kind::Vertex,
        2 => Kind::Geometry,
        3 => Kind::Hull,
        4 => Kind::Domain,
        5 => Kind::Compute,
        _ => return None,
    };
    if ![0x40, 0x41, 0x50].contains(&(version & 0xFFFF)) {
        return None;
    }
    let (words, after) = words.split_at_checked(length as usize)?;
    let mut lists = [const { Vec::new() }; 3];
    let (mut views, mut writes, mut needs) = (Vec::new(), Vec::new(), 0);
    let (mut stream, mut is_for_patch) = (0, false);
    // Linux has shaders for hulls that give no points, but still have the part for them. Drivers of
    // the host may crash then, so that is left out, and shaders for domains do not ask for it.
    let (mut has_points, mut is_left_out) = (true, false);
    let mut code = vec![version, 0];
    let mut table = &[][..];
    let (mut division, mut shape_at) = (Division::default(), None);
    let mut part = Part::default();
    // The number of registers is only told once, and before all use.
    let mut at = 2;
    while at < words.len() {
        let first = words[at];
        let number = first & 0x7FF;
        let length = match number {
            CUSTOM_DATA => *words.get(at + 1)?,
            _ => first >> 24 & 0x7F,
        };
        let end = at.checked_add(length as usize).filter(|&end| length > 0 && end <= words.len())?;
        let (whole, rest) = (&words[at..end], &words[at + 1..end]);
        let mut value = |is_input: bool, has_meaning: bool| {
            let Some(list) = list_for(kind, is_input, is_for_patch, *rest.first()?) else {
                return Some(());
            };
            let value = read_value(kind, is_input, has_meaning, rest)?;
            lists[list].push(Value { stream: if is_input { 0 } else { stream }, ..value });
            Some(())
        };
        let place = || Some(rest[operand_length(rest)? - 1]);
        match number {
            CUSTOM_DATA if first >> 11 == OF_TABLE => table = rest.get(1..)?,
            DECLARE_INPUT | DECLARE_PIXEL_INPUT => value(true, false)?,
            DECLARE_INPUT_SGV | DECLARE_INPUT_SIV => value(true, true)?,
            DECLARE_PIXEL_INPUT_SGV | DECLARE_PIXEL_INPUT_SIV => value(true, true)?,
            DECLARE_OUTPUT => value(false, false)?,
            DECLARE_OUTPUT_SGV | DECLARE_OUTPUT_SIV => value(false, true)?,
            DECLARE_RESOURCE => {
                views.push((place()?, first >> 11 & 0x1F));
            }
            DECLARE_RESOURCE_RAW | DECLARE_RESOURCE_STRUCTURED => views.push((place()?, BUFFER)),
            DECLARE_WRITE_TYPED => writes.push((place()?, first >> 11 & 0x1F)),
            DECLARE_WRITE_RAW | DECLARE_WRITE_STRUCTURED => writes.push((place()?, BUFFER)),
            DECLARE_STREAM => stream = place()?,
            DECLARE_FLAGS if first & LARGE_FLOATS != 0 => needs |= NEEDS_LARGE_FLOATS,
            DECLARE_INPUT_POINTS => {
                division.counts[0] = first >> 11 & 0x3F;
                has_points = kind != Kind::Domain || division.counts[0] != 0;
            }
            DECLARE_OUTPUT_POINTS => {
                division.counts[1] = first >> 11 & 0x3F;
                has_points = division.counts[1] != 0;
            }
            DECLARE_SHAPE => {
                division.shape = first >> 11 & 3;
                shape_at = Some(code.len());
            }
            DECLARE_PIECES => division.pieces = first >> 11 & 7,
            PART_DECLARATIONS..=PART_PATCH_LAST => {
                is_left_out = number == PART_POINTS && !has_points;
                std::mem::take(&mut part).finish(&mut code)?;
                is_for_patch = number >= PART_PATCH;
            }
            DECLARE_TEMPS => part.temps = Some((code.len() + 1, *rest.first()?)),
            _ => {}
        }
        let is_point = kind == Kind::Domain
            && [DECLARE_INPUT, DECLARE_INPUT_SGV, DECLARE_INPUT_SIV].contains(&number)
            && rest[0] >> 12 & 0xFF == POINT_OF_PATCH;
        if is_left_out || is_point && !has_points {
            at = end;
            continue;
        }
        let is_declaration = (DECLARE_RESOURCE..OF_VMWARE).contains(&number)
            || (143..=162).contains(&number)
            || (PART_DECLARATIONS..=PART_PATCH_LAST).contains(&number)
            || [CUSTOM_DATA, 206].contains(&number);
        if !is_declaration {
            part.start.get_or_insert(code.len());
        }
        // Those with larger numbers would need them in another form.
        let is_large = (191..=202).contains(&number) || (210..=217).contains(&number);
        let changed = if is_declaration || is_large || table.is_empty() {
            None
        } else {
            with_numbers(whole, table)
        };
        let whole = changed.as_deref().unwrap_or(whole);
        let rest = &whole[1..];
        if number == OF_VMWARE {
            const DIVIDE: u32 = 0;
            if first >> 11 & 0xF != DIVIDE {
                return None;
            }
            part.divides = true;
            code.extend(divide(rest, part.temps.map_or(0, |temps| temps.1))?);
        } else {
            code.extend(whole);
        }
        at = end;
    }
    part.finish(&mut code)?;
    code[1] = code.len() as u32;
    if [Kind::Hull, Kind::Domain].contains(&kind) {
        add_told(&mut lists, after);
        if !has_points {
            lists[(kind == Kind::Hull) as usize].clear();
        }
    }
    if !writes.is_empty() && ![Kind::Pixel, Kind::Compute].contains(&kind) {
        needs |= NEEDS_WRITES_EVERYWHERE;
    }
    if writes.iter().any(|write| write.0 >= 8) {
        needs |= NEEDS_MANY_WRITES;
    }
    let [inputs, outputs, patch] = lists.map(tidy);
    // Linux tells squares for lines, but gives the two numbers that lines need. The card would read
    // the others from anywhere, and could hang.
    let has = |meaning: u32| patch.iter().any(|value| value.meaning == meaning);
    if let Some(at) = shape_at.filter(|_| (has(15) || has(16)) && !has(11) && !has(12)) {
        division.shape = Division::LINES;
        code[at] = code[at] & !(3 << 11) | Division::LINES << 11;
    }
    if [Kind::Hull, Kind::Domain].contains(&kind) {
        division.patch = patch.clone();
        division.points = if kind == Kind::Hull { &outputs } else { &inputs }.clone();
    }
    Some(Program { division, kind, code, inputs, outputs, patch, views, writes, needs })
}

/// How Direct3D's instructions count buffers among the kinds of textures
const BUFFER: u32 = 1;
/// A flag that shaders declare
const LARGE_FLOATS: u32 = 1 << 12;
// What it means for the graphics card
const NEEDS_LARGE_FLOATS: u32 = 1 << 0;
const NEEDS_WRITES_EVERYWHERE: u32 = 1 << 2;
const NEEDS_MANY_WRITES: u32 = 1 << 3;

/// A part of a program with its own registers. Most have only one.
#[derive(Default)]
struct Part {
    /// Where the number of registers is told, if anywhere, and that number
    temps: Option<(usize, u32)>,
    /// Where the declarations end
    start: Option<usize>,
    divides: bool,
}

impl Part {
    /// Makes room for the registers of divisions.
    fn finish(self, code: &mut Vec<u32>) -> Option<()> {
        match self.temps {
            _ if !self.divides => {}
            Some((place, count)) => code[place] = count.checked_add(3)?,
            None => {
                let start = self.start?;
                code.splice(start..start, instruction(DECLARE_TEMPS, &[&[3]]));
            }
        }
        Some(())
    }
}

/// Which list a declared value belongs to: inputs, outputs, or values of whole patches. Some are in
/// none.
fn list_for(kind: Kind, is_input: bool, is_for_patch: bool, token: u32) -> Option<usize> {
    const IN: usize = 0;
    const OUT: usize = 1;
    const PATCH: usize = 2;
    const REGISTER: u32 = 1;
    match token >> 12 & 0xFF {
        _ if !is_input => Some(if is_for_patch { PATCH } else { OUT }),
        OF_PATCH if kind == Kind::Domain => Some(PATCH),
        OF_PATCH | OUTPUT_POINT_OF_PATCH => None, // Hulls may read what they gave.
        PRIMITIVE_ID if [Kind::Hull, Kind::Domain].contains(&kind) => None,
        REGISTER | POINT_OF_PATCH | PRIMITIVE_ID | COVERAGE_INPUT => Some(IN),
        _ => None,
    }
}

/// Newer drivers also list the values after the program. Those that it does not declare are added,
/// as it may only pass them on. Shaders for hulls do not declare meanings.
fn add_told(lists: &mut [Vec<Value>; 3], after: &[u32]) {
    const VERSION: u32 = 0x08A9_2D12;
    const EACH: usize = 5;
    let &[VERSION, inputs, outputs, patch, ref rest @ ..] = after else { return };
    let mut entries = rest.chunks_exact(EACH);
    for (list, count) in lists.iter_mut().zip([inputs, outputs, patch]) {
        for entry in entries.by_ref().take(count as usize) {
            let (register, mask) = (entry[0], entry[2] & 0xF);
            let (name, index, meaning) = name_of(entry[1]).unwrap_or(("V", register, 0));
            let is_it =
                |value: &&mut Value| value.register == register && value.mask & mask != 0;
            let mut known = list.iter_mut().filter(is_it).peekable();
            if mask == 0 || known.peek().is_some() {
                let plain = known.filter(|value| value.meaning == 0 && value.mask & !mask == 0);
                plain.for_each(|value| {
                    (value.name, value.index, value.meaning) = (name, index, meaning);
                });
                continue;
            }
            list.push(Value { name, index, meaning, register, mask, stream: 0 });
        }
    }
}

fn bytes_of(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// The part of a container that lists values, maybe with their streams
fn list(values: &[Value], is_input: bool, has_streams: bool) -> Vec<u8> {
    const FLOAT: u32 = 3;
    const UNSIGNED: u32 = 1;
    const HEADER: usize = 8;
    let each = if has_streams { 28 } else { 24 };
    // Numbers of things, and whether it is the front
    const COUNTS: std::ops::RangeInclusive<u32> = 4..=10;
    let mut words = vec![values.len() as u32, HEADER as u32];
    let mut names = Vec::new();
    for value in values {
        let place = HEADER + values.len() * each + names.len();
        let kind = if COUNTS.contains(&value.meaning) { UNSIGNED } else { FLOAT };
        // Then which parts are read, or for outputs, which are never written
        let used = value.mask | if is_input { value.mask << 8 } else { !value.mask << 8 & 0xF00 };
        words.extend(has_streams.then_some(value.stream));
        words.extend([place as u32, value.index, value.meaning, kind, value.register, used]);
        names.extend(value.name.bytes());
        names.push(0);
    }
    names.resize(names.len().next_multiple_of(4), 0);
    [bytes_of(&words), names].concat()
}

/// Puts parts with their names into a container.
fn pack(parts: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    const HEADER: usize = 32;
    let mut all = b"DXBC".to_vec();
    all.extend([0; 16]);
    let size = HEADER + parts.iter().map(|part| part.1.len() + 12).sum::<usize>();
    all.extend(bytes_of(&[1, size as u32, parts.len() as u32]));
    let mut place = HEADER + parts.len() * 4;
    for (_, part) in parts {
        all.extend((place as u32).to_le_bytes());
        place += part.len() + 8;
    }
    for (name, part) in parts {
        all.extend(*name);
        all.extend((part.len() as u32).to_le_bytes());
        all.extend(part);
    }
    let sum = checksum(&all[20..]);
    all[4..20].copy_from_slice(&sum);
    all
}

/// The checksum of a container. It is MD5, but ends in its own way.
fn checksum(bytes: &[u8]) -> [u8; 16] {
    const BLOCK: usize = 64;
    let mut state = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476];
    let mut blocks = bytes.chunks_exact(BLOCK);
    blocks.by_ref().for_each(|block| mix(&mut state, block));
    let rest = blocks.remainder();
    let bits = (bytes.len() as u32).wrapping_mul(8);
    let (bits, end) = (bits.to_le_bytes(), (bits >> 2 | 1).to_le_bytes());
    let mut last = Vec::with_capacity(2 * BLOCK);
    let has_room = rest.len() < 56;
    if has_room {
        last.extend(bits);
    }
    last.extend(rest);
    last.push(0x80);
    if !has_room {
        last.resize(BLOCK, 0);
        last.extend(bits);
    }
    last.resize(last.len().next_multiple_of(BLOCK) - 4, 0);
    last.extend(end);
    last.chunks_exact(BLOCK).for_each(|block| mix(&mut state, block));
    let mut sum = [0; 16];
    sum.copy_from_slice(&bytes_of(&state));
    sum
}

/// What MD5 does with each 64 bytes.
fn mix(state: &mut [u32; 4], block: &[u8]) {
    const TURNS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
    let word = |i: usize| u32::from_le_bytes([0, 1, 2, 3].map(|byte| block[i * 4 + byte]));
    let [mut a, mut b, mut c, mut d] = *state;
    for i in 0..64 {
        let (mixed, from) = match i / 16 {
            0 => (b & c | !b & d, i),
            1 => (d & b | !d & c, (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), 7 * i % 16),
        };
        let number = (((i + 1) as f64).sin().abs() * 4_294_967_296.0) as u32;
        let sum = a.wrapping_add(mixed).wrapping_add(number).wrapping_add(word(from));
        (a, d, c) = (d, c, b);
        b = b.wrapping_add(sum.rotate_left(TURNS[i / 16][i % 4]));
    }
    for (old, new) in state.iter_mut().zip([a, b, c, d]) {
        *old = old.wrapping_add(new);
    }
}

fn contain(program: &Program) -> Vec<u8> {
    let is_newer = program.code[0] & 0xFF >= 0x50;
    let name = if is_newer { b"SHEX" } else { b"SHDR" };
    let code = bytes_of(&program.code);
    let has_streams = program.outputs.iter().any(|value| value.stream > 0);
    let outputs = if has_streams { b"OSG5" } else { b"OSGN" };
    let mut parts = vec![
        (b"ISGN", list(&program.inputs, true, false)),
        (outputs, list(&program.outputs, false, has_streams)),
    ];
    if [Kind::Hull, Kind::Domain].contains(&program.kind) {
        parts.push((b"PCSG", list(&program.patch, program.kind == Kind::Domain, false)));
    }
    parts.push((name, code));
    if program.needs != 0 {
        parts.push((b"SFI0", bytes_of(&[program.needs, 0])));
    }
    pack(&parts)
}

impl Shader {
    /// Whether surfaces with `count` points can be divided by this and the shader for what comes out.
    pub fn divides_for(&self, domain: &Self, count: u32) -> bool {
        self.division.fits(&domain.division, count)
    }

    pub fn new(device: &Device, words: &[u32]) -> Result<Self> {
        let program = read(words).ok_or(E_INVALIDARG)?;
        let code = contain(&program);
        let host = &device.device;
        let object = unsafe {
            match program.kind {
                Kind::Pixel => {
                    let mut made = None;
                    host.CreatePixelShader(&code, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()?
                }
                Kind::Vertex => {
                    let mut made = None;
                    host.CreateVertexShader(&code, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()?
                }
                Kind::Geometry => {
                    let mut made = None;
                    host.CreateGeometryShader(&code, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()?
                }
                Kind::Hull => {
                    let mut made = None;
                    host.CreateHullShader(&code, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()?
                }
                Kind::Domain => {
                    let mut made = None;
                    host.CreateDomainShader(&code, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()?
                }
                Kind::Compute => {
                    let mut made = None;
                    host.CreateComputeShader(&code, None, Some(&mut made))?;
                    made.ok_or(E_FAIL)?.cast()?
                }
            }
        };
        let Program { division, kind, views, writes, outputs, .. } = program;
        Ok(Self { division, kind, object, views, writes, code, outputs })
    }

    /// Makes a shader that also writes into streams what this one gives. `parts` are the guest's
    /// words for each value: the stream's buffer, the register, a mask, and the stream.
    pub fn with_streams(
        &self,
        device: &Device,
        parts: &[[u32; 4]],
        strides: &[u32],
        shown: u32,
    ) -> Result<ID3D11GeometryShader> {
        let part = |&[slot, register, mask, stream]: &[u32; 4]| {
            let mask = mask & 0xF;
            let mut entry = D3D11_SO_DECLARATION_ENTRY {
                Stream: stream,
                ComponentCount: mask.count_ones() as u8,
                OutputSlot: slot as u8,
                ..Default::default()
            };
            // Without a name it is a gap.
            if register != NO_REGISTER {
                let is_it = |value: &&Value| {
                    (value.stream, value.register) == (stream, register) && value.mask & mask != 0
                };
                let value = self.outputs.iter().find(is_it)?;
                entry.SemanticName = name_for_streams(value.name)?;
                entry.SemanticIndex = value.index;
                entry.StartComponent = mask.trailing_zeros() as u8;
            }
            Some(entry)
        };
        let entries: Option<Vec<_>> = parts.iter().map(part).collect();
        let entries = entries.ok_or(E_INVALIDARG)?;
        let mut made = None;
        unsafe {
            device.device.CreateGeometryShaderWithStreamOutput(
                &self.code,
                Some(&entries),
                Some(strides),
                shown,
                None,
                Some(&mut made),
            )?;
        }
        Ok(made.ok_or(E_FAIL)?)
    }

    /// Which kind of shader it is, counted like the guest does from 0.
    pub fn stage(&self) -> usize {
        match self.kind {
            Kind::Vertex => 0,
            Kind::Pixel => 1,
            Kind::Geometry => 2,
            Kind::Hull => 3,
            Kind::Domain => 4,
            Kind::Compute => 5,
        }
    }
}

/// Makes a layout of vertices. `entry` is that of the guest's table. It names registers, which is
/// all that the graphics card needs, but Direct3D wants to see a shader. So there is one that takes
/// just these.
pub fn layout(device: &Device, entry: &[u32]) -> Result<ID3D11InputLayout> {
    const PART: usize = 6;
    let count = entry[1] as usize;
    let parts = entry[2..].chunks_exact(PART).take(count);
    let (mut elements, mut inputs) = (Vec::new(), Vec::new());
    for part in parts {
        let [slot, offset, number, class, step, register] = *part else { continue };
        let format = super::format::Format::of(number).ok_or(E_INVALIDARG)?;
        let is_for_each = class != 0;
        elements.push(D3D11_INPUT_ELEMENT_DESC {
            SemanticName: s!("A"),
            SemanticIndex: register,
            Format: format.view,
            InputSlot: slot,
            AlignedByteOffset: offset,
            InputSlotClass: D3D11_INPUT_CLASSIFICATION(is_for_each as i32),
            InstanceDataStepRate: if is_for_each { step } else { 0 },
        });
        let (name, index) = (INPUT_NAME, register);
        inputs.push(Value { name, index, meaning: 0, register, mask: 0xF, stream: 0 });
    }
    let code = pack(&[(b"ISGN", list(&tidy(inputs), true, false))]);
    let mut made = None;
    unsafe { device.device.CreateInputLayout(&elements, &code, Some(&mut made)) }?;
    Ok(made.ok_or(E_FAIL)?)
}

#[cfg(test)]
pub mod tests {
    use super::super::blit::compile;
    use super::*;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DDisassemble;

    fn words_of(bytes: &[u8]) -> Vec<u32> {
        let word = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().unwrap());
        bytes.chunks_exact(4).map(word).collect()
    }

    /// The instructions of a program, like the guest has them
    pub fn guest_shader(program: &str, name: PCSTR, target: PCSTR) -> Vec<u32> {
        let container = compile(program, name, target).unwrap();
        let words = words_of(&container);
        let places = words[8..][..words[7] as usize].iter().map(|&place| place as usize / 4);
        let names = [b"SHDR", b"SHEX"].map(|name| u32::from_le_bytes(*name));
        let place = places.into_iter().find(|&place| names.contains(&words[place])).unwrap();
        words[place + 2..][..words[place + 1] as usize / 4].to_vec()
    }

    pub fn disassemble(code: &[u8]) -> String {
        unsafe {
            let text = D3DDisassemble(code.as_ptr().cast(), code.len(), 0, None).unwrap();
            let (start, size) = (text.GetBufferPointer().cast::<u8>(), text.GetBufferSize());
            String::from_utf8_lossy(std::slice::from_raw_parts(start, size)).into_owned()
        }
    }

    const PROGRAM: &str = "
        struct Point {
            float4 place : SV_Position; float4 color : COLOR; float2 at : AT; float2 to : TO;
            float clip : SV_ClipDistance;
        };
        Texture2DArray first : register(t1); TextureCube second : register(t4);
        SamplerState filtering;
        Point vertices(float4 a : A0, float3 b : B, uint number : SV_VertexID) {
            Point result;
            result.place = a; result.color = b.xyzx * number; result.at = b.xy; result.to = b.zz;
            result.clip = b.x;
            return result;
        }
        struct Result { float4 color : SV_Target0; float4 other : SV_Target2; float z : SV_Depth; };
        Result pixels(Point from, bool is_front : SV_IsFrontFace) {
            Result result;
            result.color = first.Sample(filtering, from.at.xyx) + from.to.xyxy + is_front;
            result.other = second.Sample(filtering, from.color.xyz);
            result.z = from.place.x;
            return result;
        }
        [maxvertexcount(3)] void geometry(triangle Point from[3], uint id : SV_PrimitiveID,
                                          inout TriangleStream<Point> to) {
            for (int i = 0; i < 3; i++) { Point p = from[i]; p.color += id; to.Append(p); }
        }";

    #[test]
    fn sums_like_the_compiler() {
        for (name, target) in [(s!("vertices"), s!("vs_4_0")), (s!("pixels"), s!("ps_5_0"))] {
            let container = compile(PROGRAM, name, target).unwrap();
            assert_eq!(checksum(&container[20..]), container[4..20]);
        }
        // All ways to end
        for length in 0..130 {
            assert_eq!(checksum(&vec![7; length]).len(), 16);
        }
    }

    #[test]
    fn makes_containers() {
        let device = Device::new().ok();
        for (name, target, places) in [
            (s!("vertices"), s!("vs_4_0"), 3),
            (s!("pixels"), s!("ps_4_0"), 4),
            (s!("geometry"), s!("gs_4_0"), 4),
            (s!("vertices"), s!("vs_5_0"), 3),
        ] {
            let words = guest_shader(PROGRAM, name, target);
            let program = read(&words).unwrap();
            assert_eq!(program.code, words);
            let text = disassemble(&contain(&program));
            assert!(text.contains("SV_Position") || text.contains("SV_VertexID"), "{text}");
            assert!(program.inputs.len() >= places, "{:?}", program.inputs);
            if program.kind == Kind::Pixel {
                assert_eq!(program.views, [(1, 8), (4, 6)]);
                let outputs: Vec<_> =
                    program.outputs.iter().map(|value| (value.name, value.register)).collect();
                let depth = ("SV_Depth", NO_REGISTER);
                assert_eq!(outputs, [("SV_Target", 0), ("SV_Target", 2), depth]);
            }
            if let Some(device) = &device {
                Shader::new(device, &words).unwrap();
            }
            // Broken ones are refused or do no harm.
            for i in 0..words.len() {
                assert!(read(&words[..i]).is_none());
                let mut broken = words.clone();
                broken[i] ^= 0x5500_0000;
                _ = read(&broken);
            }
        }
    }

    /// The parts of a container with their names
    fn unpack(container: &[u8]) -> Vec<(String, Vec<u8>)> {
        let words = words_of(&container[..container.len() / 4 * 4]);
        let places = words[8..][..words[7] as usize].iter().map(|&place| place as usize);
        let part = |place: usize| {
            let name = String::from_utf8(container[place..place + 4].to_vec()).unwrap();
            (name, container[place + 8..][..words[place / 4 + 1] as usize].to_vec())
        };
        places.map(part).collect()
    }

    /// What a list says about each value: the name if Direct3D knows it, its index, the meaning, the
    /// register, and which parts there are
    fn values(container: &[u8], list: &str) -> Vec<(String, [u32; 4])> {
        let parts = unpack(container);
        let Some((_, bytes)) = parts.iter().find(|part| part.0 == list) else { return Vec::new() };
        let words = words_of(bytes);
        let has_streams = list == "OSG5";
        let each = if has_streams { 7 } else { 6 };
        let entries = words[2..].chunks_exact(each).take(words[0] as usize);
        let mut values: Vec<_> = entries
            .map(|entry| {
                let entry = &entry[has_streams as usize..];
                let name = bytes[entry[0] as usize..].split(|&byte| byte == 0).next().unwrap();
                let name = String::from_utf8(name.to_vec()).unwrap();
                let is_known = name.to_lowercase().starts_with("sv_");
                let (name, index) = if is_known { (name, entry[1]) } else { ("V".into(), 0) };
                (name.to_lowercase(), [index, entry[2], entry[4], entry[5] & 0xF])
            })
            .collect();
        values.sort();
        values
    }

    pub const PATCHES: &str = "
        struct Point { float4 at : AT; };
        struct Edges {
            float edges[3] : SV_TessFactor; float inside : SV_InsideTessFactor; float4 color : COLOR;
        };
        cbuffer Constants : register(b0) { float4 color; int4 numbers; };
        Point vertices(uint number : SV_VertexID) {
            Point result;
            result.at = float4(number == 2 ? 3 : -1, number == 1 ? 3 : -1, 0.5, 1);
            return result;
        }
        Edges edges(InputPatch<Point, 3> from, uint id : SV_PrimitiveID) {
            Edges result;
            result.edges[0] = result.edges[1] = result.edges[2] = result.inside = numbers.x;
            result.color = color + from[0].at.z - 0.5 + id;
            return result;
        }
        [domain(\"tri\")] [partitioning(\"integer\")] [outputtopology(\"triangle_cw\")]
        [outputcontrolpoints(3)] [patchconstantfunc(\"edges\")]
        Point hull(InputPatch<Point, 3> from, uint i : SV_OutputControlPointID) {
            Point result; result.at = from[i].at * numbers.y; return result;
        }
        struct Pixel { float4 place : SV_Position; float4 color : COLOR; };
        [domain(\"tri\")] Pixel domain(Edges edges, float3 at : SV_DomainLocation,
                                       const OutputPatch<Point, 3> from) {
            Pixel result;
            result.place = from[0].at * at.x + from[1].at * at.y + from[2].at * at.z;
            result.color = edges.color;
            return result;
        }
        float4 pixels(Pixel from) : SV_Target { return from.color; }";

    const MORE: &str = "
        struct Quad { float e[4] : SV_TessFactor; float i[2] : SV_InsideTessFactor; };
        struct Line { float e[2] : SV_TessFactor; }; struct Other { float c : C; };
        struct Point { float4 at : SV_Position; float clip : SV_ClipDistance; float2 b : B; };
        Quad quad_edges(InputPatch<Point, 4> from) {
            Quad q; q.e[0] = 1; q.e[1] = 2; q.e[2] = 3; q.e[3] = from[1].b.x; q.i[0] = q.i[1] = 4;
            return q;
        }
        Line line_edges() { Line l; l.e[0] = 2; l.e[1] = 5; return l; }
        [domain(\"quad\")] [partitioning(\"fractional_odd\")] [outputtopology(\"triangle_ccw\")]
        [outputcontrolpoints(4)] [patchconstantfunc(\"quad_edges\")]
        Point quad(InputPatch<Point, 4> from, uint i : SV_OutputControlPointID) {
            Point p = from[i]; p.b += i; return p;
        }
        [domain(\"isoline\")] [partitioning(\"integer\")] [outputtopology(\"line\")]
        [outputcontrolpoints(2)] [patchconstantfunc(\"line_edges\")]
        Point lines(InputPatch<Point, 2> from, uint i : SV_OutputControlPointID) {
            Point p = from[i]; p.b *= 2; return p;
        }
        [domain(\"quad\")] Point surface(Quad q, float2 at : SV_DomainLocation, uint id : SV_PrimitiveID,
                                         const OutputPatch<Point, 4> from) {
            Point p = from[0]; p.at.xy = at * q.e[2] + q.i[1] + id; return p;
        }
        [domain(\"isoline\")] Point line_points(Line l, float2 at : SV_DomainLocation,
                                                const OutputPatch<Point, 2> from) {
            Point p = from[1]; p.at.xy = at * l.e[0]; return p;
        }
        RWTexture2D<float4> picture : register(u1); RWByteAddressBuffer raw : register(u2);
        AppendStructuredBuffer<float3> list : register(u4); StructuredBuffer<int4> from : register(t3);
        ByteAddressBuffer bytes : register(t5);
        [numthreads(4, 2, 1)] void compute(uint3 id : SV_DispatchThreadID, uint3 group : SV_GroupID,
                                           uint i : SV_GroupIndex) {
            picture[id.xy] = from[i]; raw.Store(i * 4, bytes.Load(group.x)); list.Append(id);
        }
        RWBuffer<uint> far : register(u9);
        [numthreads(1, 1, 1)] void floats() {
            double d = asdouble(bytes.Load(0), bytes.Load(4)); far[0] = (uint)(float)(d * d);
        }
        float4 pixels(uint covered : SV_Coverage, Point p, uint s : SV_SampleIndex) : SV_Target {
            raw.Store(0, covered); return p.at + s;
        }
        [instance(2)] [maxvertexcount(4)]
        void geometry(point Point from[1], uint i : SV_GSInstanceID,
                      inout PointStream<Point> a, inout PointStream<Other> b) {
            a.Append(from[0]); Other other; other.c = i; b.Append(other);
        }";

    #[test]
    fn lists_values_like_the_compiler() {
        let device = Device::new().ok();
        for (program, name, target) in [
            (PATCHES, s!("hull"), s!("hs_5_0")),
            (PATCHES, s!("domain"), s!("ds_5_0")),
            (MORE, s!("quad"), s!("hs_5_0")),
            (MORE, s!("lines"), s!("hs_5_0")),
            (MORE, s!("surface"), s!("ds_5_0")),
            (MORE, s!("line_points"), s!("ds_5_0")),
            (MORE, s!("compute"), s!("cs_5_0")),
            (MORE, s!("floats"), s!("cs_5_0")),
            (MORE, s!("pixels"), s!("ps_5_0")),
            (MORE, s!("geometry"), s!("gs_5_0")),
        ] {
            let what = unsafe { name.to_string() }.unwrap();
            let container = compile(program, name, target).expect(&what);
            let words = guest_shader(program, name, target);
            let read = read(&words).unwrap();
            assert_eq!(read.code, words);
            let ours = contain(&read);
            for list in ["ISGN", "OSGN", "OSG5", "PCSG"] {
                let (ours, theirs) = (values(&ours, list), values(&container, list));
                // Those that are never read are not declared.
                let is_there = |value: &&(String, [u32; 4])| {
                    // Hulls do not tell the meaning.
                    let plain = ("v".to_string(), [0, 0, value.1[2], value.1[3]]);
                    ours.contains(value) || read.kind == Kind::Hull && ours.contains(&plain)
                };
                let rest: Vec<_> = theirs.iter().filter(|value| !is_there(value)).collect();
                let is_input = list == "ISGN" || list == "PCSG" && read.kind == Kind::Domain;
                let is_fine = rest.is_empty() || is_input;
                assert!(is_fine, "{what} {list}: {ours:?} without {rest:?}");
                let known = |value: &&(String, [u32; 4])| value.1[1] != 0;
                let is_there = |value: &(String, [u32; 4])| {
                    let is_it = |other: &&(String, [u32; 4])| {
                        (&other.0, &other.1[..3]) == (&value.0, &value.1[..3])
                    };
                    theirs.iter().any(|other| is_it(&other))
                };
                assert!(ours.iter().filter(known).all(is_there), "{what} {list}: {ours:?} {theirs:?}");
            }
            let needs = |container: &[u8]| {
                unpack(container).into_iter().find(|part| part.0 == "SFI0").map(|part| part.1)
            };
            if what != "floats" {
                assert_eq!(needs(&ours), needs(&container), "{what}");
            }
            if let Some(device) = &device {
                Shader::new(device, &words).unwrap_or_else(|e| panic!("{what}: {e}"));
            }
            for i in 0..words.len() {
                let mut broken = words.clone();
                broken[i] ^= 0x5500_0000;
                _ = self::read(&broken);
            }
        }
        let compute = read(&guest_shader(MORE, s!("compute"), s!("cs_5_0"))).unwrap();
        assert_eq!((compute.writes, compute.views), (vec![(1, 3), (2, 1), (4, 1)], vec![(3, 1), (5, 1)]));
    }

    #[test]
    fn takes_values_that_are_only_told() {
        let mut words = guest_shader(PATCHES, s!("domain"), s!("ds_5_0"));
        assert_eq!(read(&words).unwrap().patch.len(), 1);
        words.extend([0x08A9_2D12, 1, 1, 2]);
        words.extend([0, 1, 15, 0, 0, 0, 1, 15, 0, 0]);
        words.extend([5, 18, 1, 0, 0, 1, 0, 15, 0, 0]);
        let program = read(&words).unwrap();
        assert_eq!((program.inputs.len(), program.outputs.len()), (1, 2));
        assert_eq!((program.inputs[0].name, program.inputs[0].meaning), ("SV_Position", 1));
        let edge = program.patch.iter().find(|value| value.register == 5).unwrap();
        assert_eq!((edge.name, edge.index, edge.meaning), ("SV_TessFactor", 1, 13));
        words.truncate(words.len() - 7);
        assert!(read(&words).is_some());
    }

    #[test]
    fn leaves_out_points_that_nobody_gets() {
        let mut words = guest_shader(PATCHES, s!("hull"), s!("hs_5_0"));
        let count = |words: &[u32]| {
            let text = disassemble(&contain(&read(words).unwrap()));
            (text.contains("hs_control_point_phase"), text.contains("hs_fork_phase"))
        };
        assert_eq!(count(&words), (true, true));
        set_points(&mut words, 0);
        assert_eq!(count(&words), (false, true));
        assert!(read(&words).unwrap().outputs.is_empty());
        let mut words = guest_shader(PATCHES, s!("domain"), s!("ds_5_0"));
        assert_eq!(read(&words).unwrap().inputs.len(), 1);
        set_points(&mut words, 0);
        assert!(read(&words).unwrap().inputs.is_empty());
    }

    /// Changes how many points for each patch a shader gives or takes.
    pub fn set_points(words: &mut [u32], count: u32) {
        let number = if words[0] >> 16 == 3 { DECLARE_OUTPUT_POINTS } else { DECLARE_INPUT_POINTS };
        let mut at = 2;
        while words[at] & 0x7FF != number {
            at += (words[at] >> 24 & 0x7F) as usize;
        }
        words[at] = words[at] & !(0x3F << 11) | count << 11;
    }

    #[test]
    fn finds_divisions_that_do_not_fit() {
        let read = |program, name, target| read(&guest_shader(program, name, target)).unwrap();
        let of = |program, name, target| read(program, name, target).division;
        let hull = of(PATCHES, s!("hull"), s!("hs_5_0"));
        let domain = of(PATCHES, s!("domain"), s!("ds_5_0"));
        let (quad, quads) = (of(MORE, s!("quad"), s!("hs_5_0")), of(MORE, s!("surface"), s!("ds_5_0")));
        let lines = of(MORE, s!("lines"), s!("hs_5_0"));
        let points = of(MORE, s!("line_points"), s!("ds_5_0"));
        assert!(hull.fits(&domain, 3) && quad.fits(&quads, 4) && lines.fits(&points, 2));
        assert!(!hull.fits(&domain, 2) && !hull.fits(&quads, 4) && !quad.fits(&points, 4));
        let mut some = of(PATCHES, s!("hull"), s!("hs_5_0"));
        some.patch.retain(|value| (value.meaning, value.index) != (13, 2));
        assert!(!some.fits(&domain, 3));
        let mut none = of(PATCHES, s!("hull"), s!("hs_5_0"));
        none.points.clear();
        assert!(!none.fits(&domain, 3));
    }

    #[test]
    fn corrects_lines_that_are_told_as_squares() {
        for (name, target) in [(s!("lines"), s!("hs_5_0")), (s!("line_points"), s!("ds_5_0"))] {
            let right = guest_shader(MORE, name, target);
            let mut words = right.clone();
            let mut at = 2;
            while words[at] & 0x7FF != DECLARE_SHAPE {
                at += (words[at] >> 24 & 0x7F) as usize;
            }
            words[at] |= Division::SQUARES << 11;
            assert_ne!(words, right);
            let program = read(&words).unwrap();
            assert!(program.code == right && program.division.shape == Division::LINES);
        }
    }

    #[test]
    fn makes_layouts() {
        let Ok(device) = Device::new() else { return };
        let mut entry = vec![0; 256];
        entry[..14].copy_from_slice(&[7, 2, 0, 0, 77, 0, 0, 3, 1, 4, 141, 1, 2, 0]);
        layout(&device, &entry).unwrap();
        entry[13] = 3;
        assert!(layout(&device, &entry).is_err(), "two for one register");
        entry[1] = u32::MAX;
        _ = layout(&device, &entry);
    }
}
