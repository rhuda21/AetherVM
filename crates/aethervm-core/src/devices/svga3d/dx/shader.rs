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

// What instructions work with
const TEMP: u32 = 0;
const IMMEDIATE: u32 = 4;
const PRIMITIVE_ID: u32 = 11;
const DEPTH: u32 = 12;
const NOTHING: u32 = 13;
const COVERAGE: u32 = 15;

const NO_REGISTER: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Pixel = 0,
    Vertex = 1,
    Geometry = 2,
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
}

#[derive(Debug)]
struct Program {
    kind: Kind,
    code: Vec<u32>,
    inputs: Vec<Value>,
    outputs: Vec<Value>,
    views: Vec<(u32, u32)>,
}

pub struct Shader {
    kind: Kind,
    pub object: ID3D11DeviceChild,
    /// Which kinds of textures it wants in which places, by Direct3D's numbers for instructions
    pub views: Vec<(u32, u32)>,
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

/// The name for a meaning, as Direct3D calls it
fn name_of(meaning: u32) -> Option<&'static str> {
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
    NAMES.get((meaning as usize).checked_sub(1)?).copied()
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
    let mut value = Value { name: "V", index: register, meaning: 0, register, mask };
    let (operand, meaning) = (token >> 12 & 0xFF, words.get(length));
    (value.name, value.index, value.meaning) = match operand {
        PRIMITIVE_ID => ("SV_PrimitiveID", 0, 7),
        DEPTH => ("SV_Depth", 0, 0),
        COVERAGE => ("SV_Coverage", 0, 0),
        38 => ("SV_DepthGreaterEqual", 0, 0),
        39 => ("SV_DepthLessEqual", 0, 0),
        _ if has_meaning && *meaning? != 0 => (name_of(*meaning?)?, 0, *meaning?),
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
            (other.register, other.meaning, other.name) == (value.register, value.meaning, value.name)
        };
        match tidy.iter_mut().find(is_same) {
            Some(other) => other.mask |= value.mask,
            None => tidy.push(value),
        }
    }
    tidy.sort_by_key(|value| (value.register, value.mask));
    // Several values can have the same meaning, like distances.
    for i in 0..tidy.len() {
        if tidy[i].meaning != 0 {
            let name = tidy[i].name;
            tidy[i].index = tidy[..i].iter().filter(|other| other.name == name).count() as u32;
        }
    }
    tidy
}

fn read(words: &[u32]) -> Option<Program> {
    let &[version, length, ..] = words else { return None };
    let kind = match version >> 16 {
        0 => Kind::Pixel,
        1 => Kind::Vertex,
        2 => Kind::Geometry,
        _ => return None,
    };
    if ![0x40, 0x41, 0x50].contains(&(version & 0xFFFF)) {
        return None;
    }
    let words = words.get(..length as usize)?;
    let (mut inputs, mut outputs, mut views) = (Vec::new(), Vec::new(), Vec::new());
    let mut code = vec![version, 0];
    // Where the number of registers is told, if anywhere, and where the declarations end
    let (mut temps, mut start, mut divides) = (None, None, false);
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
            let value = read_value(kind, is_input, has_meaning, rest)?;
            if is_input { &mut inputs } else { &mut outputs }.push(value);
            Some(())
        };
        match number {
            DECLARE_INPUT | DECLARE_PIXEL_INPUT => value(true, false)?,
            DECLARE_INPUT_SGV | DECLARE_INPUT_SIV => value(true, true)?,
            DECLARE_PIXEL_INPUT_SGV | DECLARE_PIXEL_INPUT_SIV => value(true, true)?,
            DECLARE_OUTPUT => value(false, false)?,
            DECLARE_OUTPUT_SGV | DECLARE_OUTPUT_SIV => value(false, true)?,
            DECLARE_RESOURCE => {
                let place = operand_length(rest)? - 1;
                views.push((rest[place], first >> 11 & 0x1F));
            }
            DECLARE_TEMPS => temps = Some((code.len() + 1, *rest.first()?)),
            _ => {}
        }
        let is_declaration = (DECLARE_RESOURCE..OF_VMWARE).contains(&number)
            || (143..=162).contains(&number)
            || [CUSTOM_DATA, 206].contains(&number);
        if !is_declaration {
            start.get_or_insert(code.len());
        }
        if number == OF_VMWARE {
            const DIVIDE: u32 = 0;
            if first >> 11 & 0xF != DIVIDE {
                return None;
            }
            divides = true;
            code.extend(divide(rest, temps.map_or(0, |temps| temps.1))?);
        } else {
            code.extend(whole);
        }
        at = end;
    }
    if divides {
        match temps {
            Some((place, count)) => code[place] = count.checked_add(3)?,
            None => {
                let start = start?;
                code.splice(start..start, instruction(DECLARE_TEMPS, &[&[3]]));
            }
        }
    }
    code[1] = code.len() as u32;
    let (inputs, outputs) = (tidy(inputs), tidy(outputs));
    Some(Program { kind, code, inputs, outputs, views })
}

fn bytes_of(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// The part of a container that lists values
fn list(values: &[Value], is_input: bool) -> Vec<u8> {
    const FLOAT: u32 = 3;
    const UNSIGNED: u32 = 1;
    const HEADER: usize = 8;
    const EACH: usize = 24;
    // Numbers of things, and whether it is the front
    const COUNTS: std::ops::RangeInclusive<u32> = 4..=10;
    let mut words = vec![values.len() as u32, HEADER as u32];
    let mut names = Vec::new();
    for value in values {
        let place = HEADER + values.len() * EACH + names.len();
        let kind = if COUNTS.contains(&value.meaning) { UNSIGNED } else { FLOAT };
        // Then which parts are read, or for outputs, which are never written
        let used = value.mask | if is_input { value.mask << 8 } else { !value.mask << 8 & 0xF00 };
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
    pack(&[(b"ISGN", list(&program.inputs, true)), (b"OSGN", list(&program.outputs, false)), (name, code)])
}

impl Shader {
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
            }
        };
        let Program { kind, views, outputs, .. } = program;
        Ok(Self { kind, object, views, code, outputs })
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
                let is_it = |value: &&Value| value.register == register && value.mask & mask != 0;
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
        inputs.push(Value { name: INPUT_NAME, index: register, meaning: 0, register, mask: 0xF });
    }
    let code = pack(&[(b"ISGN", list(&tidy(inputs), true))]);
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
