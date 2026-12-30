//! They run on the host's graphics card, and do nothing on computers without one.

use super::super as older;
use super::super::tests::Memory;
use super::*;
use windows::core::{s, PCSTR};

/// The shared memory of the tests
const HOME: u32 = 2;
const X8: u32 = 142;
const A8: u32 = 141;

/// Where a surface has its bytes, so that several find room
const PLACE: usize = 0x8000;

struct Bench {
    renderer: Renderer,
    memory: Memory,
}

impl Bench {
    fn new() -> Option<Self> {
        Some(Self { renderer: Renderer::new().ok()?, memory: Memory::new() })
    }

    fn run(&mut self, command: u32, args: &[u32]) {
        self.renderer.run(command, args, &self.memory);
    }

    /// Makes a surface in the shared memory of the tests.
    fn define(&mut self, id: u32, kind: u32, flags: u64, [levels, sides]: [u32; 2], size: [u32; 3]) {
        let [w, h, d] = size;
        let flags = [flags as u32, (flags >> 32) as u32];
        self.run(DEFINE_3, &[id, flags[0], flags[1], kind, levels, 0, 0, 0, 0, w, h, d, sides]);
        self.run(super::super::SHARED_SURFACE_BIND, &[id, HOME]);
    }

    fn fill(&mut self, id: u32, bytes: &[u8]) {
        assert!(self.memory.write(Home::Shared(HOME), 0, bytes));
        self.run(super::super::TAKE_SURFACE, &[id]);
        assert!(self.memory.write(Home::Shared(HOME), 0, &vec![0xEE; bytes.len()]));
    }

    fn contents(&mut self, id: u32) -> Vec<u8> {
        self.run(super::super::GIVE_SURFACE, &[id]);
        let mut bytes = vec![0; self.renderer.surfaces[&id].about.byte_count()];
        assert!(self.memory.read(Home::Shared(HOME), 0, &mut bytes));
        bytes
    }

    fn finish(mut self) {
        assert_eq!(self.renderer.take_complaints(), [""; 0]);
    }
}

fn pattern(count: usize) -> Vec<u8> {
    (0..count).map(|i| (i * 7 + i / 251) as u8).collect()
}

#[test]
fn keeps_all_shapes_of_surfaces() {
    const CUBE: u64 = 1 << 0;
    const VOLUME: u64 = 1 << 15;
    const LINE: u64 = 1 << 18;
    const TARGET: u64 = 1 << 24;
    const DEPTH: u64 = 1 << 25;
    const READS: u64 = 1 << 23;
    let Some(mut bench) = Bench::new() else { return };
    for (kind, flags, counts, size) in [
        (A8, 0, [1, 1], [17, 9, 1]),
        (A8, READS | TARGET, [5, 1], [17, 9, 1]),
        (68, READS, [3, 5], [20, 12, 1]),
        (A8, CUBE | READS, [4, 6], [16, 16, 1]),
        (A8, CUBE, [2, 12], [8, 8, 1]),
        (93, VOLUME | READS, [3, 1], [20, 10, 6]),
        (122, LINE | READS, [4, 3], [33, 1, 1]),
        (136, READS, [6, 1], [32, 20, 1]),
        (138, READS, [1, 1], [10, 7, 1]),
        (151, READS, [3, 2], [16, 8, 1]),
        (145, READS, [1, 1], [7, 5, 1]),
        (76, DEPTH, [1, 1], [33, 21, 1]),
        (134, DEPTH | READS, [2, 2], [16, 8, 1]),
        (75, DEPTH | READS, [1, 1], [8, 8, 1]),
        (37, 1 << 20, [1, 1], [999, 1, 1]),
        (37, 1 << 22, [1, 1], [256, 1, 1]),
        (37, 1 << 20 | 1 << 22 | 1 << 21, [1, 1], [500, 1, 1]),
        (37, 1 << 30, [1, 1], [777, 1, 1]),
        (37, 1 << 23 | 1 << 33 | 1 << 36, [1, 1], [64, 1, 1]),
    ] {
        bench.define(1, kind, flags, counts, size);
        assert_eq!(bench.renderer.take_complaints(), [""; 0], "{kind} {flags:#x}");
        let mut bytes = pattern(bench.renderer.surfaces[&1].about.byte_count());
        if kind == 76 || kind == 75 {
            // Depths that make sense, as others may change
            for depth in bytes.chunks_exact_mut(4) {
                let val = depth[0] as f32 / 256.0;
                depth.copy_from_slice(&val.to_le_bytes());
            }
        }
        bench.fill(1, &bytes);
        assert!(bench.contents(1) == bytes, "{kind} {flags:#x} {size:?}");
    }
    assert!(bench.renderer.memory > 0);
    bench.run(super::super::SHARED_SURFACE_DESTROY, &[1]);
    assert_eq!((bench.renderer.memory, bench.renderer.homes.len()), (0, 0));
    bench.finish();
}

#[test]
fn takes_only_the_part_that_is_told() {
    let Some(mut bench) = Bench::new() else { return };
    bench.define(1, A8, 0, [1, 1], [16, 16, 1]);
    bench.fill(1, &[1; 16 * 16 * 4]);
    bench.run(super::super::TAKE_IMAGE, &[1, 0, 0, 3, 5, 0, 2, 1, 1]);
    let bytes = bench.contents(1);
    let changed: Vec<_> = (0..256).filter(|&i| bytes[i * 4] != 1).collect();
    assert_eq!(changed, [5 * 16 + 3, 5 * 16 + 4]);
    // Constants
    bench.define(2, 37, 1 << 22, [1, 1], [64, 1, 1]);
    bench.fill(2, &[1; 64]);
    bench.run(TAKE_SUB, &[2, 0, 20, 0, 0, 4, 1, 1]);
    let bytes = bench.contents(2);
    assert_eq!((bytes[0], bytes[20..24].to_vec(), bytes[40]), (1, vec![0xEE; 4], 1));
    // With room between the lines
    const LINE: usize = 100;
    bench.define(3, A8, 0, [1, 1], [16, 4, 1]);
    bench.run(super::super::SHARED_SURFACE_BIND_LINES, &[3, HOME, LINE as u32]);
    let bytes = pattern(4 * LINE);
    bench.fill(3, &bytes);
    bench.run(GIVE_SUB, &[3, 0]);
    let mut given = vec![0; 4 * LINE];
    bench.memory.read(Home::Shared(HOME), 0, &mut given);
    assert_eq!((&given[LINE..][..64], given[70]), (&bytes[LINE..][..64], 0xEE));
    bench.finish();
}

#[test]
fn copies_between_surfaces() {
    let Some(mut bench) = Bench::new() else { return };
    let bytes = pattern(16 * 8 * 4);
    let at = |x: usize, y: usize| (y * 16 + x) * 4;
    bench.define(1, A8, 0, [1, 1], [16, 8, 1]);
    bench.fill(1, &bytes);
    // Alike, with opacity but otherwise alike, and with the same number of bytes. The last cannot
    // tell what is a color.
    for (kind, compared) in [(A8, 4), (115, 4), (X8, 3), (68, 4), (131, 4)] {
        for command in [COPY_PART, STAGING_COPY_PART] {
            bench.define(2, kind, 0, [1, 1], [16, 8, 1]);
            bench.fill(2, &[0; 16 * 8 * 4]);
            bench.run(command, &[2, 0, 1, 0, 9, 2, 0, 5, 3, 1, 1, 4, 0, 0]);
            let result = bench.contents(2);
            for (x, y) in [(0, 0), (4, 2)] {
                let (to, from) = (at(9 + x, 2 + y), at(1 + x, 4 + y));
                if command == COPY_PART || kind != 131 {
                    assert_eq!(result[to..][..compared], bytes[from..][..compared], "{kind}");
                }
            }
            assert_eq!(result[at(8, 2)], 0);
            assert_eq!(result[at(14, 2)], 0);
        }
    }
    // Onto itself, where both parts overlap
    bench.run(COPY_WITHIN, &[1, 0, 0, 2, 1, 0, 10, 5, 1, 0, 0, 0]);
    let result = bench.contents(1);
    for (x, y) in [(0, 0), (9, 4), (5, 2)] {
        assert_eq!(result[at(2 + x, 1 + y)..][..4], bytes[at(x, y)..][..4]);
    }
    // More than there is
    bench.define(3, A8, 0, [1, 1], [4, 4, 1]);
    bench.run(COPY_ALL, &[3, 1]);
    assert_eq!(bench.contents(3)[..16], result[..16]);
    bench.run(COPY_WHOLE, &[1, 7]);
    // Buffers
    bench.define(4, 37, 0, [1, 1], [100, 1, 1]);
    bench.fill(4, &bytes[..100]);
    bench.define(5, 37, 0, [1, 1], [50, 1, 1]);
    bench.fill(5, &[0; 50]);
    bench.run(COPY_BUFFER, &[5, 4, 10, 33, 7]);
    let result = bench.contents(5);
    assert_eq!((&result[10..17], result[9], result[17]), (&bytes[33..40], 0, 0));
    bench.run(FILL_WITH_ZEROS, &[5]);
    assert_eq!(bench.contents(5), [0; 50]);
    bench.finish();
}

#[test]
fn copies_between_buffers_and_textures() {
    let Some(mut bench) = Bench::new() else { return };
    for flags in [0, 1 << 30] {
        let bytes = pattern(1000);
        bench.define(1, 37, flags, [1, 1], [1000, 1, 1]);
        bench.fill(1, &bytes);
        bench.define(2, A8, 0, [2, 2], [8, 8, 1]);
        bench.fill(2, &[0; 2 * (256 + 64)]);
        // The second side's first picture, from lines that are 40 bytes apart
        bench.run(FROM_BUFFER, &[1, 12, 40, 0, 2, 2, 1, 3, 0, 5, 4, 1]);
        let result = bench.contents(2);
        let at = |x: usize, y: usize| 320 + (y * 8 + x) * 4;
        for (x, y) in [(0, 0), (4, 3)] {
            assert_eq!(result[at(1 + x, 3 + y)..][..4], bytes[12 + y * 40 + x * 4..][..4]);
        }
        assert_eq!((result[at(0, 3)], result[at(6, 3)], result[0]), (0, 0, 0));
        // And back, to a tight place, which leaves the rest alone
        bench.run(TO_BUFFER, &[2, 2, 1, 3, 0, 5, 4, 1, 1, 500, 24, 0, 0]);
        let after = bench.contents(1);
        assert_eq!(after[500 + 24..][..20], bytes[12 + 40..][..20]);
        assert_eq!((&after[..500], &after[520..524]), (&bytes[..500], &bytes[520..524]));
        // Too far
        bench.run(FROM_BUFFER, &[1, 990, 40, 0, 2, 0, 0, 0, 0, 5, 4, 1]);
        assert_eq!(bench.renderer.take_complaints().len(), 1);
    }
    // Blocks
    let bytes = pattern(256);
    bench.define(1, 37, 1 << 30, [1, 1], [256, 1, 1]);
    bench.fill(1, &bytes);
    bench.define(3, 136, 0, [1, 1], [16, 16, 1]);
    bench.run(FROM_BUFFER, &[1, 0, 0, 0, 3, 0, 4, 4, 0, 8, 8, 1]);
    assert_eq!(bench.contents(3)[32 + 8..][..16], bytes[..16]);
    bench.finish();
}

#[test]
fn stretches_and_converts() {
    let Some(mut bench) = Bench::new() else { return };
    // Red on the left and blue on the right
    let pixels: Vec<u8> =
        (0..64).flat_map(|i| if i % 8 < 4 { [0, 0, 255, 255] } else { [255, 0, 0, 255] }).collect();
    bench.define(1, A8, 0, [1, 1], [8, 8, 1]);
    bench.fill(1, &pixels);
    let all = |side: u32| [0, 0, 0, side, side, 1];
    for (kind, red) in [(68, [255, 0, 0, 255]), (A8, [0, 0, 255, 255])] {
        for flags in [0, 1 << 23, 1 << 24] {
            bench.define(2, kind, flags, [1, 1], [32, 32, 1]);
            bench.fill(2, &[9; 32 * 32 * 4]);
            let target = [8, 8, 0, 16, 16, 1];
            let args = [&[1, 0, 2, 0][..], &all(8), &target, &[0]].concat();
            bench.run(SHOW_STRETCHED, &args);
            let result = bench.contents(2);
            let pixel = |x: usize, y: usize| &result[(y * 32 + x) * 4..][..4];
            assert_eq!((pixel(8, 8), pixel(15, 23)), (&red[..], &red[..]), "{kind} {flags:#x}");
            let blue = [red[2], 0, red[0], 255];
            assert_eq!((pixel(16, 8), pixel(23, 23)), (&blue[..], &blue[..]));
            assert_eq!((pixel(7, 8), pixel(24, 8), pixel(8, 24)), (&[9; 4][..], &[9; 4][..], &[9; 4][..]));
        }
    }
    // Within one surface, and another format of the same size
    let args = [&[1, 0, 1, 0][..], &[0, 0, 0, 2, 2, 1], &[4, 4, 0, 4, 4, 1], &[1]].concat();
    bench.run(SHOW_STRETCHED, &args);
    let result = bench.contents(1);
    assert_eq!((&result[(6 * 8 + 6) * 4..][..3], result[7 * 4]), (&[0, 0, 255][..], 255));
    bench.define(3, 123, 0, [1, 1], [8, 8, 1]);
    bench.run(CONVERT_ALL, &[3, 1]);
    assert_eq!(bench.contents(3)[..8], [0, 0x3C, 0, 0, 0, 0, 0, 0x3C]); // 1.0 is 0x3C00.
    bench.finish();
}

#[test]
fn mixes_samples() {
    let Some(mut bench) = Bench::new() else { return };
    let define = [1, 1 << 24, 0, A8, 1, 4, 0, 0, 0, 16, 16, 1, 1];
    bench.run(DEFINE_3, &define);
    bench.define(2, A8, 0, [1, 1], [16, 16, 1]);
    bench.fill(2, &[7; 1024]);
    // Nothing can draw into it yet but Direct3D itself.
    let device = &bench.renderer.device;
    let object = bench.renderer.surfaces.get_mut(&1).unwrap().target(device).unwrap();
    let about = windows::Win32::Graphics::Direct3D11::D3D11_RENDER_TARGET_VIEW_DESC {
        Format: Format::of(A8).unwrap().view,
        ViewDimension: windows::Win32::Graphics::Direct3D11::D3D11_RTV_DIMENSION_TEXTURE2DMS,
        ..Default::default()
    };
    unsafe {
        let mut view = None;
        let host = &device.device;
        host.CreateRenderTargetView(&object.resource, Some(&about), Some(&mut view)).unwrap();
        device.context.ClearRenderTargetView(&view.unwrap(), &[1.0, 0.0, 0.0, 1.0]);
    }
    bench.run(RESOLVE, &[2, 0, 1, 0, A8]);
    assert_eq!(bench.contents(2)[1020..], [0, 0, 255, 255]);
    bench.finish();
}

#[test]
fn shows_surfaces() {
    let Some(mut bench) = Bench::new() else { return };
    let mut pixels = pattern(16 * 8 * 4);
    for (kind, swaps) in [(X8, false), (68, true)] {
        bench.define(1, kind, 1 << 16, [1, 1], [16, 8, 1]);
        bench.fill(1, &pixels);
        let shown = bench.renderer.part([1, 0, 0], [5, 2, 100, 3]).unwrap();
        assert_eq!((shown.left, shown.top, shown.width), (5, 2, 11));
        assert_eq!((shown.pixels.len(), &shown.parts), (11 * 3 * 4, &vec![[0, 0, 11, 3]]));
        let from = &pixels[(3 * 16 + 5) * 4..][..3];
        let mut pixel = [from[0], from[1], from[2]];
        if swaps {
            pixel.reverse();
        }
        assert_eq!(shown.pixels[11 * 4..][..3], pixel);
    }
    assert!(bench.renderer.part([9, 0, 0], [0, 0, 5, 5]).is_none());
    // Straight from another place of the guest, with some room between lines
    pixels.resize(PLACE - 100, 1);
    bench.memory.write(Home::Region(1), 100, &pixels);
    bench.run(super::super::SURFACE_TRANSFER, &[1, 100, 64, 1, 0, 0, 1, 2, 3, 0, 4, 2, 1, 1, 1, 0, 12, 0, 0]);
    let bytes = bench.contents(1);
    assert_eq!(bytes[(4 * 16 + 5) * 4..][..4], pixels[(2 * 16 + 4) * 4..][..4]);
    bench.finish();
}

#[test]
fn survives_nonsense() {
    let Some(mut bench) = Bench::new() else { return };
    bench.define(1, A8, 0, [2, 1], [16, 16, 1]);
    bench.define(3, 37, 1 << 30, [1, 1], [64, 1, 1]);
    bench.define(4, 134, 1 << 25, [1, 1], [16, 16, 1]);
    for command in 1040..1300 {
        for args in [
            &[][..],
            &[1],
            &[3; 40],
            &[NONE; 40],
            &[1, 0, 3, 0, 1, 1, 1, 1, 1, 1, 1, 1],
            &[1, NONE, 3, NONE, 1, 1, 0, 5, 5],
            &[4, 0, 1, 0, 0, 0, 0, 5, 5, 1, 0, 0, 0],
            &[1, 0x7FFF_FFFF, 5, 5, 0, 0, 1],
        ] {
            bench.run(command, args);
            if !bench.renderer.surfaces.contains_key(&1) {
                bench.define(1, A8, 0, [2, 1], [16, 16, 1]);
            }
        }
    }
    assert!(!bench.renderer.take_complaints().is_empty());
}

const CONTEXT: u32 = 3;
const DEFINE_CONTEXT: u32 = 1143;
const SET_CONSTANTS: u32 = 1148;
const SET_VIEWS: u32 = 1149;
const SET_SAMPLERS: u32 = 1151;
const DRAW: u32 = 1152;
const DRAW_INDEXED: u32 = 1153;
const SET_VERTEX_BUFFERS: u32 = 1158;
const SET_TOPOLOGY: u32 = 1160;
const SET_TARGETS: u32 = 1161;
const SET_BLEND: u32 = 1162;
const SET_PORTS: u32 = 1174;
const CLEAR_TARGET: u32 = 1176;
const DEFINE_READ_VIEW: u32 = 1185;
const DEFINE_TARGET_VIEW: u32 = 1187;
const DEFINE_DEPTH_VIEW: u32 = 1189;
const FLAT: u32 = 3;
const PIXEL_SHADER: u32 = 2;
const CAN_BE_TARGET: u64 = 1 << 24;
const CAN_BE_READ: u64 = 1 << 23;

fn bits<const N: usize>(floats: [f32; N]) -> [u32; N] {
    floats.map(f32::to_bits)
}

fn bytes_of(floats: &[f32]) -> Vec<u8> {
    floats.iter().flat_map(|float| float.to_le_bytes()).collect()
}

impl Bench {
    fn use_context(&mut self, id: u32) {
        self.run(DEFINE_CONTEXT, &[id]);
        self.renderer.choose_context(Some(id));
    }

    fn clear(&mut self, view: u32, color: [f32; 4]) {
        self.run(CLEAR_TARGET, &[&[view][..], &bits(color)].concat());
    }

    /// Gives the current context a shader and uses it.
    fn give_shader(&mut self, id: u32, program: &str, name: PCSTR, target: PCSTR) {
        self.give_words(id, &shader::tests::guest_shader(program, name, target));
    }

    fn give_words(&mut self, id: u32, words: &[u32]) {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let (context, place) = (self.renderer.current.unwrap(), PLACE as u32 + id * 0x1000);
        assert!(self.memory.write(Home::Shared(HOME), place as usize, &bytes));
        // The guest counts vertices as 1, and pixels as 2.
        let kind = [2, 1, 3, 4, 5, 6][(words[0] >> 16) as usize];
        self.run(1201, &[id, kind, bytes.len() as u32]);
        self.run(1203, &[context, id, HOME, place]);
        self.run(1150, &[id, kind]);
    }

    /// Uses shaders that take places from a buffer. The color is one from the constants times one
    /// from a texture.
    fn use_shaders(&mut self) {
        const PROGRAM: &str = "
            cbuffer Constants : register(b1) { float4 color; };
            Texture2D picture : register(t2);
            SamplerState filtering : register(s3);
            float4 vertices(float2 at : AT) : SV_Position { return float4(at, 0.5, 1); }
            float4 pixels() : SV_Target {
                return color * picture.SampleLevel(filtering, float2(1.3, 0.5), 0);
            }";
        self.give_shader(1, PROGRAM, s!("vertices"), s!("vs_5_0"));
        self.give_shader(2, PROGRAM, s!("pixels"), s!("ps_5_0"));
        const TWO_FLOATS: u32 = 125;
        self.run(1191, &[3, 0, 0, TWO_FLOATS, 0, 0, 0]);
        self.run(1157, &[3]);
    }

    /// Prepares a target of 8 by 8 pixels, a texture, constants and a triangle that covers all.
    fn prepare_drawing(&mut self) {
        const WRAPS: u32 = 0x01_0101;
        self.define(1, A8, CAN_BE_TARGET, [1, 1], [8, 8, 1]);
        self.run(DEFINE_TARGET_VIEW, &[4, 1, A8, FLAT, 0, 0, 1]);
        self.define(2, A8, CAN_BE_READ, [1, 1], [2, 1, 1]);
        self.fill(2, &[0, 0, 0, 0, 255, 255, 255, 255]);
        self.run(DEFINE_READ_VIEW, &[5, 2, A8, FLAT, 0, 0, 1, 1]);
        self.define(3, 37, 1 << 22, [1, 1], [512, 1, 1]);
        let mut constants = vec![0; 512];
        constants[..16].copy_from_slice(&bytes_of(&[0.0, 1.0, 0.0, 1.0])); // Green
        constants[48..64].copy_from_slice(&bytes_of(&[0.0, 0.0, 1.0, 1.0])); // Blue
        constants[256..272].copy_from_slice(&bytes_of(&[1.0, 0.0, 0.0, 1.0])); // Red
        self.fill(3, &constants);
        self.define(4, 37, 1 << 20 | 1 << 21, [1, 1], [100, 1, 1]);
        let mut vertices = bytes_of(&[9.0, 9.0, -1.0, 1.0, 3.0, 1.0, -1.0, -3.0]);
        vertices.extend([2u16, 0, 1, 2].iter().flat_map(|index| index.to_le_bytes()));
        vertices.resize(100, 0);
        self.fill(4, &vertices);
        let port = bits([0.0, 0.0, 8.0, 8.0, 0.0, 1.0]);
        self.run(SET_PORTS, &[&[0][..], &port].concat());
        self.run(SET_TARGETS, &[NONE, 4]);
        self.run(SET_TOPOLOGY, &[1]);
        self.run(SET_VERTEX_BUFFERS, &[0, 4, 8, 8]);
        self.run(SET_VIEWS, &[2, PIXEL_SHADER, 5]);
        // The nearest pixel, over and over, so that 1.3 is the first pixel
        let sampler = [&[6, 0, WRAPS, 0, 1][..], &[0; 4], &bits([0.0, 9.0])].concat();
        self.run(1199, &sampler);
        self.run(SET_SAMPLERS, &[3, PIXEL_SHADER, 6]);
        self.run(SET_CONSTANTS, &[1, PIXEL_SHADER, 3, 0, 16]);
    }

    fn pixel(&mut self, x: usize, y: usize) -> [u8; 4] {
        self.contents(1)[(y * 8 + x) * 4..][..4].try_into().unwrap()
    }
}

const BLACK: [f32; 4] = [0.0, 0.0, 0.0, 0.0];
const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];

#[test]
fn clears_what_views_show() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    // The smaller picture of the second side
    bench.define(1, A8, CAN_BE_TARGET, [2, 3], [4, 4, 1]);
    bench.fill(1, &[7; 3 * (64 + 16)]);
    bench.run(DEFINE_TARGET_VIEW, &[9, 1, A8, FLAT, 1, 1, 1]);
    bench.clear(9, [1.0, 0.0, 0.0, 1.0]);
    let bytes = bench.contents(1);
    assert_eq!((bytes[80 + 63], &bytes[80 + 64..][..16], bytes[160]), (7, &RED.repeat(4)[..], 7));
    // Without opacity, though the surface has some
    bench.run(DEFINE_TARGET_VIEW, &[9, 1, X8, FLAT, 0, 0, 1]);
    bench.clear(9, [0.0, 0.0, 1.0, 1.0]);
    assert_eq!(bench.contents(1)[..4], BLUE);
    // Some depths of a volume
    bench.define(2, A8, CAN_BE_TARGET, [1, 1], [2, 2, 4]);
    bench.fill(2, &[7; 64]);
    bench.run(DEFINE_TARGET_VIEW, &[10, 2, A8, 4, 0, 1, 2]);
    bench.clear(10, BLACK);
    let bytes = bench.contents(2);
    assert_eq!((bytes[15], &bytes[16..48], bytes[48]), (7, &[0; 32][..], 7));
    // Depths alone, and then the stencils
    bench.define(3, 80, 1 << 25, [1, 1], [2, 2, 1]);
    bench.fill(3, &[0xFF, 0xFF, 0xFF, 0x33].repeat(4));
    bench.run(DEFINE_DEPTH_VIEW, &[1, 3, 80, FLAT, 0, 0, 1, 0]);
    let depths = |bench: &mut Bench| bench.contents(3)[..4].to_vec();
    if bench.renderer.device.support(Format::of(80).unwrap().view) != 0 {
        bench.run(1177, &[2 | 0x44 << 16, 1, 0]);
        assert_eq!(depths(&mut bench), [0, 0, 0, 0x33]);
        bench.run(1177, &[4 | 0x44 << 16, 1, 1f32.to_bits()]);
        assert_eq!(depths(&mut bench), [0, 0, 0, 0x44]);
    }
    // Other surfaces with the same number, and none
    bench.define(1, 68, CAN_BE_TARGET, [1, 1], [4, 4, 1]);
    bench.run(DEFINE_TARGET_VIEW, &[9, 1, 68, FLAT, 0, 0, 1]);
    bench.clear(9, [1.0, 0.0, 0.0, 1.0]);
    assert_eq!(bench.contents(1)[..4], [255, 0, 0, 255]);
    bench.run(super::super::SHARED_SURFACE_DESTROY, &[1]);
    bench.clear(9, BLACK);
    bench.clear(77, BLACK);
    bench.finish();
}

#[test]
fn draws_with_what_is_set_up() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_drawing();
    bench.use_shaders();
    bench.clear(4, BLACK);
    bench.run(DRAW, &[3, 0]);
    assert_eq!((bench.pixel(0, 0), bench.pixel(7, 7)), ([0; 4], [0; 4]), "the first pixel is black");
    // The second pixel of the texture instead
    bench.run(super::super::TAKE_IMAGE, &[2, 0, 0, 0, 0, 0, 1, 1, 1]);
    bench.fill(2, &[255; 8]);
    for (offset, color) in [(0, GREEN), (256, RED), (48, BLUE), (0, GREEN)] {
        bench.clear(4, BLACK);
        bench.run(1221, &[1, offset]); // Only moves them.
        bench.run(DRAW, &[3, 0]);
        assert_eq!((bench.pixel(0, 0), bench.pixel(7, 7)), (color, color), "{offset}");
    }
    // Constants from the middle that change without a word about it
    bench.run(1221, &[1, 48]);
    bench.run(DRAW, &[3, 0]);
    bench.memory.write(Home::Shared(HOME), 48, &bytes_of(&[1.0, 0.0, 0.0, 1.0]));
    bench.run(1219, &[3, 48, 16]);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(3, 3), RED);
    // Scissors, by numbers that the vertices are taken in
    bench.run(1221, &[1, 0]);
    let raster = [3 | 1 << 8, 0, 0, 0, 1 | 1 << 8, 0, 0];
    bench.run(1197, &[&[8][..], &raster].concat());
    bench.run(1164, &[8]);
    bench.run(1175, &[0, 2, 2, 4, 4]);
    bench.run(1159, &[4, 89, 32]);
    bench.clear(4, BLACK);
    bench.run(DRAW_INDEXED, &[3, 1, 0]);
    let inside = [(1, 2), (2, 2), (3, 3), (4, 3)].map(|(x, y)| bench.pixel(x, y) == GREEN);
    assert_eq!(inside, [false, true, true, false]);
    // Every other thing that uses the card must not disturb it.
    bench.run(CONVERT_ALL, &[2, 1]);
    bench.fill(2, &[255; 8]);
    bench.clear(4, BLACK);
    bench.run(DRAW_INDEXED, &[3, 1, 0]);
    assert_eq!((bench.pixel(1, 2), bench.pixel(2, 2)), ([0; 4], GREEN));
    bench.finish();
}

#[test]
fn blends_and_keeps_contexts_apart() {
    let Some(mut bench) = Bench::new() else { return };
    let blend = |factor: f32| [&[1][..], &bits([factor; 4]), &[u32::MAX]].concat();
    bench.use_context(CONTEXT);
    bench.prepare_drawing();
    bench.use_shaders();
    bench.fill(2, &[255; 8]);
    // The chosen part of the new color, and the rest of the old
    let target = [1 | 12 << 8 | 13 << 16 | 1 << 24, 12 | 13 << 8 | 1 << 16 | 0xF << 24, 0];
    bench.run(1193, &[&[1, 0][..], &target.repeat(8)].concat());
    bench.run(SET_BLEND, &blend(0.2));
    bench.use_context(CONTEXT + 1);
    // Surfaces are for all, and views are not.
    bench.prepare_drawing();
    bench.fill(2, &[255; 8]);
    bench.use_shaders();
    let is_near = |val: u8, wanted: u8| val.abs_diff(wanted) <= 1;
    for _ in 0..2 {
        bench.renderer.choose_context(Some(CONTEXT));
        bench.clear(4, BLACK);
        bench.run(DRAW, &[3, 0]);
        let [_, green, _, opacity] = bench.pixel(5, 5);
        assert!(is_near(green, 51) && is_near(opacity, 51), "{green} {opacity}");
        bench.renderer.choose_context(Some(CONTEXT + 1));
        bench.run(DRAW, &[3, 0]);
        assert_eq!(bench.pixel(5, 5), GREEN);
    }
    // Into the guest's memory and back into another. Tables and contexts take the same place here,
    // so one after the other.
    let homeless = |bench: &mut Bench, table: u32, valid: u32| {
        let size = [32, 32, 32, 1024, 128, 16, 32, 64][table as usize] * 10;
        bench.run(1207, &[CONTEXT + 2, HOME, table, if valid != 0 { size } else { 0 }]);
    };
    bench.run(DEFINE_CONTEXT, &[CONTEXT + 2]);
    for table in [0, 2, 4, 7] {
        bench.run(1265, &[CONTEXT, table, HOME]);
        homeless(&mut bench, table, 1);
    }
    bench.run(1145, &[CONTEXT, HOME, 0]);
    bench.run(1146, &[CONTEXT]);
    bench.run(1145, &[CONTEXT + 2, HOME, 1]);
    bench.run(1144, &[CONTEXT]);
    bench.renderer.choose_context(Some(CONTEXT + 2));
    bench.use_shaders();
    bench.clear(4, BLACK);
    bench.run(DRAW, &[3, 0]);
    let green = bench.pixel(5, 5)[1];
    assert!(is_near(green, 51), "{green}");
    bench.finish();
}

/// Changes additions of a shader to the guest's own instruction for division.
fn use_divisions(words: &mut Vec<u32>) {
    const ADDITION: u32 = 30;
    const DIVISION: u32 = 107;
    let mut at = 2;
    while at < words.len() {
        let (number, length) = (words[at] & 0x7FF, words[at] >> 24 & 0x7F);
        if number == ADDITION {
            words[at] = DIVISION | (length + 1) << 24;
            words.insert(at + 3, 13 << 12); // Nowhere to put the remainder
            words[1] += 1;
        }
        at += (words[at] >> 24 & 0x7F) as usize;
    }
}

#[test]
fn divides_like_the_guest() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_drawing();
    bench.use_shaders();
    let program = "
        cbuffer Constants : register(b1) { int4 a; int4 b; };
        float4 pixels() : SV_Target { int4 c = a + b; return float4(c.x, -c.y, -c.z, c.w) / 255; }";
    let mut words = shader::tests::guest_shader(program, s!("pixels"), s!("ps_4_0"));
    let before = words.len();
    use_divisions(&mut words);
    assert_eq!(words.len(), before + 1);
    bench.give_words(5, &words);
    let mut constants = vec![0; 512];
    let numbers = [100, -100, 100, -90, 7, 9, -11, -4i32];
    let bytes: Vec<_> = numbers.iter().flat_map(|number| number.to_le_bytes()).collect();
    constants[..32].copy_from_slice(&bytes);
    bench.fill(3, &constants);
    bench.run(SET_CONSTANTS, &[1, PIXEL_SHADER, 3, 0, 32]);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(4, 4), [9, 11, 14, 22]);
    bench.finish();
}

#[test]
fn draws_with_geometry_and_all_textures() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_drawing();
    bench.use_shaders();
    // Two pictures, of which the view shows the second, or both for shaders that want one
    bench.define(6, A8, CAN_BE_READ, [1, 2], [1, 1, 1]);
    bench.fill(6, &[[0, 0, 255, 255], [255, 0, 0, 255]].concat());
    bench.run(DEFINE_READ_VIEW, &[6, 6, A8, FLAT, 0, 0, 1, 2]);
    bench.run(SET_VIEWS, &[2, PIXEL_SHADER, 5, 6]);
    bench.fill(2, &[0, 255, 0, 255, 0, 255, 0, 255]);
    let program = "
        struct Point { float4 place : SV_Position; nointerpolation uint number : NUMBER; };
        LIST first : register(t2);
        OTHER second : register(t3);
        Point corner(float x, float y, uint number) {
            Point result = { float4(x, y, 0, 1), number };
            return result;
        }
        [maxvertexcount(6)]
        void geometry(triangle float4 from[3] : SV_Position, inout TriangleStream<Point> to) {
            for (uint i = 0; i < 2; i++) {
                // The left half and the right one
                to.Append(corner(i - 1.0, 5, i));
                to.Append(corner(i + 4.0, 1, i));
                to.Append(corner(i - 1.0, -9, i));
                to.RestartStrip();
            }
        }
        float4 pixels(Point from) : SV_Target {
            if (from.number == 0) return first.Load(FROM_FIRST);
            return second.Load(FROM_SECOND);
        }";
    let one = "int3(0, 0, 0)";
    let list = "int4(0, 0, SIDE, 0)";
    for (first, second, right) in [
        ("Texture2D", ("Texture2DArray", "1"), BLUE),
        ("Texture2DArray", ("Texture2D", "0"), RED),
    ] {
        let from = |kind: &str, side: &str| match kind {
            "Texture2D" => one.to_string(),
            _ => list.replace("SIDE", side),
        };
        let program = program
            .replace("LIST", first)
            .replace("OTHER", second.0)
            .replace("FROM_FIRST", &from(first, "0"))
            .replace("FROM_SECOND", &from(second.0, second.1));
        bench.give_shader(6, &program, s!("geometry"), s!("gs_4_0"));
        bench.give_shader(7, &program, s!("pixels"), s!("ps_4_0"));
        bench.clear(4, BLACK);
        bench.run(DRAW, &[3, 0]);
        assert_eq!((bench.pixel(1, 5), bench.pixel(6, 5)), (GREEN, right), "{first}");
    }
    // Without it, the triangle itself is drawn again. Copies must not be changed by it either.
    bench.run(CONVERT_ALL, &[2, 1]);
    bench.run(1150, &[NONE, 3]);
    bench.use_shaders();
    bench.clear(4, BLACK);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(6, 5), GREEN);
    bench.finish();
}

#[test]
fn keeps_going_without_shaders() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_drawing();
    bench.fill(2, &[255; 8]);
    bench.use_shaders();
    // Not a shader, one that is nowhere, and one for the wrong stage
    bench.give_words(4, &[0x40, 3, 7]);
    bench.run(DRAW, &[3, 0]);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.renderer.take_complaints().len(), 1, "says it once");
    bench.run(1201, &[4, PIXEL_SHADER, 400]);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.renderer.take_complaints().len(), 1);
    bench.run(1150, &[1, PIXEL_SHADER]);
    bench.clear(4, BLACK);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(4, 4), [0; 4]);
    // The same number for a good one
    bench.run(1202, &[4]);
    let program = "float4 pixels() : SV_Target { return float4(0, 0, 1, 1); }";
    bench.give_shader(4, program, s!("pixels"), s!("ps_4_0"));
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(4, 4), BLUE);
    bench.finish();
}

#[test]
fn makes_smaller_pictures() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    // The host can do it for the first, and the other must be drawn.
    for flags in [CAN_BE_READ | CAN_BE_TARGET, CAN_BE_READ] {
        bench.define(1, A8, flags, [3, 2], [4, 4, 1]);
        let mut pixels = vec![100; 2 * (64 + 16 + 4)];
        pixels[84..84 + 64].fill(200);
        bench.fill(1, &pixels);
        bench.run(DEFINE_READ_VIEW, &[1, 1, A8, FLAT, 0, 0, 3, 2]);
        pixels[64..84].fill(3);
        bench.memory.write(Home::Shared(HOME), 0, &pixels);
        bench.run(1181, &[1]);
        let bytes = bench.contents(1);
        assert_eq!((bytes[70], bytes[83], bytes[84 + 83]), (100, 100, 200), "{flags:#x}");
    }
    bench.finish();
}

#[test]
fn survives_nonsense_in_contexts() {
    let Some(mut bench) = Bench::new() else { return };
    let mut seed = 1u32;
    for _ in 0..30 {
        bench.use_context(CONTEXT);
        bench.prepare_drawing();
        for command in (1143..1300).filter(|&command| ![1144, 1093].contains(&command)) {
            let mut args = [0; 40];
            for arg in &mut args {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let val = seed >> 16;
                *arg = match val % 8 {
                    0 => NONE,
                    1 => val << 16 | val,
                    2 => 1f32.to_bits(),
                    _ => val >> 3 & 7,
                };
            }
            if (DRAW..=1156).contains(&command) {
                args[..2].fill(3); // More would only take time.
                args[3] = 1;
            }
            bench.run(command, &args[..(seed >> 20) as usize % 40]);
            bench.run(DRAW, &[3, 0]);
        }
    }
    assert!(!bench.renderer.take_complaints().is_empty());
}

/// Where the tests have answers
const ANSWERS: usize = PLACE + 0x100;

impl Bench {
    fn define_query(&mut self, id: u32, kind: u32) {
        self.run(1165, &[id, kind, 0]);
        self.run(1167, &[id, HOME]);
        self.run(1168, &[id, ANSWERS as u32 + id * 0x80]);
    }

    fn count(&mut self, id: u32, draw: impl FnOnce(&mut Self)) {
        self.run(1169, &[id]);
        draw(self);
        self.run(1170, &[id]);
    }

    fn state(&self, id: u32) -> u32 {
        u32::from_le_bytes(self.answer(id, 0))
    }

    fn answer<const N: usize>(&self, id: u32, at: usize) -> [u8; N] {
        let mut bytes = [0; N];
        let place = ANSWERS + id as usize * 0x80 + at;
        assert!(self.memory.read(Home::Shared(HOME), place, &mut bytes));
        bytes
    }

    fn number(&self, id: u32) -> u32 {
        u32::from_le_bytes(self.answer(id, 4))
    }

    fn large_number(&self, id: u32, index: usize) -> u64 {
        u64::from_le_bytes(self.answer(id, 4 + index * 8))
    }

    /// Prepares everything for a green picture.
    fn prepare_green(&mut self) {
        self.prepare_drawing();
        self.use_shaders();
        self.fill(2, &[255; 8]);
    }
}

#[test]
fn answers_questions() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT + 1);
    bench.prepare_green();
    bench.use_context(CONTEXT);
    bench.prepare_green();
    for (id, kind) in [(0, 0), (1, 7), (2, 4), (3, 3), (4, 2), (5, 1), (6, 1), (7, 4)] {
        bench.define_query(id, kind);
        bench.run(1169, &[id]);
    }
    bench.run(1170, &[5]);
    bench.run(DRAW, &[3, 0]);
    // Things that nobody has asked about
    bench.renderer.choose_context(Some(CONTEXT + 1));
    bench.run(DRAW, &[3, 0]);
    bench.renderer.choose_context(Some(CONTEXT));
    bench.run(CONVERT_ALL, &[2, 1]);
    bench.run(DRAW, &[3, 0]);
    (0..5).for_each(|id| bench.run(1170, &[id]));
    bench.run(1170, &[6]);
    bench.count(7, |_| {});
    assert_eq!(bench.state(0), 0, "not yet");
    bench.renderer.finish_answers(&bench.memory);
    assert!((0..8).all(|id| bench.state(id) == 1));
    assert_eq!((bench.number(0), bench.large_number(1, 0)), (128, 128));
    assert_eq!((bench.number(2), bench.number(7)), (1, 0));
    // Vertices, triangles, and pixels
    assert_eq!((bench.large_number(3, 0), bench.large_number(3, 1)), (6, 2));
    assert!(bench.large_number(3, 7) >= 128);
    assert_eq!((bench.large_number(4, 0), bench.answer(4, 12)), (1_000_000_000, [0; 4]));
    let (before, after) = (bench.large_number(5, 0), bench.large_number(6, 0));
    assert!(before > 0 && after >= before && after - before < 2_000_000_000, "{before} {after}");
    // Answers also come without waiting, to the place that was told before.
    bench.count(0, |bench| bench.run(DRAW, &[3, 0]));
    bench.run(1212, &[0, HOME, ANSWERS as u32 + 0x400]);
    assert_eq!((bench.state(0), bench.number(0)), (1, 64));
    bench.count(1, |bench| bench.run(DRAW, &[3, 0]));
    for _ in 0..1000 {
        if bench.state(1) != 0 {
            break;
        }
        unsafe { bench.renderer.device.context.Flush() };
        bench.renderer.answer(false, &bench.memory);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!((bench.state(1), bench.large_number(1, 0)), (1, 64));
    // Forgotten ones, unknown ones, and an end without a start
    bench.run(1169, &[0]);
    bench.run(1166, &[0]);
    bench.run(1170, &[0]);
    bench.define_query(0, 99);
    bench.count(0, |bench| bench.run(DRAW, &[3, 0]));
    bench.renderer.finish_answers(&bench.memory);
    assert_eq!((bench.state(0), bench.renderer.take_complaints().len()), (2, 1));
    bench.define_query(3, 0);
    bench.run(1170, &[3]);
    bench.run(1214, &[CONTEXT]);
    assert_eq!((bench.state(3), bench.number(3)), (1, 0));
    bench.run(1169, &[3]);
    bench.run(1144, &[CONTEXT]);
    assert!(bench.renderer.active.is_empty() && bench.renderer.queries.is_empty());
    bench.finish();
}

#[test]
fn draws_only_if_wanted() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    for (id, kind) in [(1, 4), (2, 4), (3, 4), (4, 0)] {
        bench.define_query(id, kind);
    }
    let nothing: &[u32] = &[0, 1];
    let all: &[u32] = &[3, 0];
    bench.count(1, |bench| bench.run(DRAW, nothing));
    bench.count(2, |bench| bench.run(DRAW, all));
    // In several parts
    for id in [3, 4] {
        bench.count(id, |bench| {
            bench.run(DRAW, all);
            bench.run(CONVERT_ALL, &[2, 1]);
            bench.fill(2, &[255; 8]);
            bench.run(DRAW, nothing);
        });
    }
    // Asked again after the guest has the answers
    for _ in 0..2 {
        for (id, unwanted, is_drawn) in [
            (1, 0, false),
            (1, 1, true),
            (2, 0, true),
            (2, 1, false),
            (3, 0, true),
            (3, 1, false),
            (4, 1, false),
            (NONE, 0, true),
        ] {
            bench.run(1172, &[NONE, 0]);
            bench.clear(4, BLACK);
            bench.run(1172, &[id, unwanted]);
            bench.run(DRAW, all);
            let color = if is_drawn { GREEN } else { [0; 4] };
            assert_eq!(bench.pixel(4, 4), color, "{id} {unwanted}");
            bench.clear(4, [0.0, 0.0, 1.0, 1.0]);
            let color = if is_drawn { BLUE } else { [0; 4] };
            assert_eq!(bench.pixel(4, 4), color, "clearing {id} {unwanted}");
        }
        bench.renderer.finish_answers(&bench.memory);
    }
    bench.finish();
}

#[test]
fn writes_into_streams_and_draws_from_them() {
    const STREAM: u64 = 1 << 26;
    const FOUR_FLOATS: u32 = 25;
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT + 1);
    bench.prepare_green();
    bench.use_context(CONTEXT);
    bench.prepare_green();
    bench.define(6, 37, STREAM | 1 << 20, [1, 1], [24 * 9, 1, 1]);
    bench.define_query(1, 5);
    bench.define_query(2, 6);
    // Nothing for 8 bytes, and then the position
    let gap = [0, NONE, 0b11, 0];
    let position = [0, 0, 0xF, 0];
    let mut order = vec![7, 2];
    order.extend(gap.iter().chain(&position));
    order.resize(2 + 64 * 4, 0);
    order.extend([24, 0, 0, 0, 0]);
    bench.run(1204, &order);
    bench.run(1206, &[7]);
    bench.run(1173, &[0, 6, 0, 24 * 9]);
    bench.count(1, |bench| bench.run(DRAW, &[3, 0]));
    // Goes on after others have drawn
    bench.renderer.choose_context(Some(CONTEXT + 1));
    bench.run(DRAW, &[3, 0]);
    bench.renderer.choose_context(Some(CONTEXT));
    bench.count(2, |bench| {
        bench.run(DRAW, &[3, 0]);
        bench.run(DRAW, &[3, 0]);
        bench.run(DRAW, &[3, 0]);
    });
    bench.renderer.finish_answers(&bench.memory);
    assert_eq!((bench.large_number(1, 0), bench.large_number(1, 1)), (1, 1));
    assert_eq!(bench.number(2), 1, "there is no room for the last");
    bench.run(1206, &[NONE]);
    bench.run(1173, &[0]);
    let bytes = bench.contents(6);
    let triangle = [[-1.0, 1.0, 0.5, 1.0], [3.0, 1.0, 0.5, 1.0], [-1.0, -3.0, 0.5, 1.0]];
    for (i, vertex) in bytes.chunks_exact(24).enumerate() {
        assert_eq!(vertex[8..], bytes_of(&triangle[i % 3]), "{i}");
    }
    // As many as there are, without saying how many
    bench.define_query(3, 3);
    bench.run(1191, &[4, 0, 8, FOUR_FLOATS, 0, 0, 0]);
    bench.run(1157, &[4]);
    bench.run(SET_VERTEX_BUFFERS, &[0, 6, 24, 0]);
    bench.clear(4, BLACK);
    bench.count(3, |bench| bench.run(1156, &[0]));
    assert_eq!(bench.pixel(4, 4), GREEN);
    bench.renderer.finish_answers(&bench.memory);
    assert_eq!(bench.large_number(3, 0), 9);
    // One with a shader for geometry, described in shared memory, from the second place on
    let program = "[maxvertexcount(1)]
        void geometry(triangle float4 from[3] : SV_Position, inout PointStream<float4_> to) {
            float4_ point_; point_.at = from[1] * 2; to.Append(point_);
        }";
    let program = format!("struct float4_ {{ float4 at : AT; }};{program}");
    bench.give_shader(6, &program, s!("geometry"), s!("gs_4_0"));
    let words: Vec<_> = position.iter().flat_map(|word| word.to_le_bytes()).collect();
    assert!(bench.memory.write(Home::Shared(HOME), PLACE + 0x80, &words));
    bench.run(1273, &[8, 1, 1, 16, 0, 0, 0, NONE]);
    bench.run(1275, &[8, HOME, PLACE as u32 + 0x80, 16]);
    bench.run(1206, &[8]);
    bench.run(SET_VERTEX_BUFFERS, &[0, 4, 8, 8]);
    bench.run(1157, &[3]);
    bench.run(1173, &[0, 6, 32, 24 * 9]);
    bench.run(DRAW, &[3, 0]);
    bench.run(1206, &[NONE]);
    bench.run(1173, &[0]);
    assert_eq!(bench.contents(6)[32..48], bytes_of(&[6.0, 2.0, 1.0, 2.0]));
    // Nonsense is refused.
    bench.run(1273, &[9, u32::MAX, 1, 16, 0, 0, 0, 0]);
    bench.run(1206, &[9]);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.renderer.take_complaints().len(), 1);
    bench.finish();
}

#[test]
fn draws_by_numbers_in_buffers() {
    const INDIRECT: u64 = 1 << 38;
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    bench.run(1159, &[4, 89, 32]);
    bench.define(6, 37, INDIRECT, [1, 1], [64, 1, 1]);
    let numbers = [9u32, 3, 1, 0, 0, 3, 1, 1, 0, 0];
    let mut bytes: Vec<_> = numbers.iter().flat_map(|number| number.to_le_bytes()).collect();
    bytes.resize(64, 0);
    bench.fill(6, &bytes);
    for (command, offset) in [(1252, 4), (1251, 20)] {
        bench.clear(4, BLACK);
        bench.run(command, &[6, offset]);
        assert_eq!(bench.pixel(4, 4), GREEN, "{command}");
    }
    bench.run(1252, &[NONE, 0]);
    bench.finish();
}

const CAN_BE_WRITTEN: u64 = 1 << 33;
const COMPUTE_SHADER: u32 = 6;
const SET_CONSTANTS_NOW: u32 = 1148;

#[test]
fn divides_surfaces() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    let program = shader::tests::PATCHES;
    bench.give_shader(1, program, s!("vertices"), s!("vs_5_0"));
    bench.give_shader(2, program, s!("pixels"), s!("ps_5_0"));
    bench.give_shader(3, program, s!("hull"), s!("hs_5_0"));
    bench.give_shader(4, program, s!("domain"), s!("ds_5_0"));
    let mut constants = vec![0; 512];
    constants[..16].copy_from_slice(&bytes_of(&[0.0, 1.0, 0.0, 1.0]));
    constants[16] = 4; // Edges
    constants[20] = 1;
    bench.fill(3, &constants);
    bench.run(SET_CONSTANTS_NOW, &[0, 4, 3, 0, 32]);
    bench.run(SET_TOPOLOGY, &[13]); // Patches of 3 points
    bench.define_query(1, 3);
    bench.clear(4, BLACK);
    bench.count(1, |bench| bench.run(DRAW, &[3, 0]));
    assert_eq!(bench.pixel(4, 4), GREEN);
    bench.run(1214, &[CONTEXT]);
    // Several triangles have come of one patch.
    let (hulls, triangles) = (bench.large_number(1, 8), bench.large_number(1, 6));
    assert!(hulls >= 1 && triangles > 8, "{hulls} {triangles}");
    // Incomplete ones draw nothing.
    bench.clear(4, BLACK);
    bench.run(SET_TOPOLOGY, &[1]);
    bench.run(DRAW, &[3, 0]);
    bench.run(SET_TOPOLOGY, &[13]);
    bench.run(1150, &[NONE, 5]);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(4, 4), [0; 4]);
    assert_eq!(bench.renderer.take_complaints().len(), 2);
    // Nobody gets points, but the hull still has a part for them.
    let program = "
        struct Point { float4 at : AT; };
        struct Edges { float e[3] : SV_TessFactor; float i : SV_InsideTessFactor; };
        Edges edges() { Edges e; e.e[0] = e.e[1] = e.e[2] = e.i = 3; return e; }
        [domain(\"tri\")] [partitioning(\"integer\")] [outputtopology(\"triangle_cw\")]
        [outputcontrolpoints(3)] [patchconstantfunc(\"edges\")]
        Point hull(InputPatch<Point, 3> from, uint i : SV_OutputControlPointID) {
            Point p; p.at = from[i].at * 2; return p;
        }
        [domain(\"tri\")] float4 domain(Edges e, float3 at : SV_DomainLocation,
                                        const OutputPatch<Point, 3> p) : SV_Position {
            return float4(at.z * 4 - 1, at.y * 4 - 1, 0.5, 1);
        }";
    let mut hull = shader::tests::guest_shader(program, s!("hull"), s!("hs_5_0"));
    let mut domain = shader::tests::guest_shader(program, s!("domain"), s!("ds_5_0"));
    shader::tests::set_points(&mut hull, 0);
    shader::tests::set_points(&mut domain, 0);
    bench.give_words(5, &hull);
    bench.give_words(6, &domain);
    let program = "float4 pixels() : SV_Target { return float4(0, 1, 0, 1); }";
    bench.give_shader(7, program, s!("pixels"), s!("ps_5_0"));
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(4, 4), GREEN);
    // And without them again
    [4, 5].into_iter().for_each(|kind| bench.run(1150, &[NONE, kind]));
    bench.use_shaders();
    bench.run(SET_CONSTANTS, &[1, PIXEL_SHADER, 3, 0, 16]);
    bench.run(SET_TOPOLOGY, &[1]);
    bench.clear(4, BLACK);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(4, 4), GREEN);
    bench.finish();
}

impl Bench {
    fn numbers_in(&mut self, id: u32) -> Vec<u32> {
        let bytes = self.contents(id);
        bytes.chunks_exact(4).map(|word| u32::from_le_bytes(word.try_into().unwrap())).collect()
    }

    /// Describes how shaders write into a surface.
    fn define_write(&mut self, id: u32, surface: u32, format: u32, kind: u32, part: [u32; 3]) {
        self.run(1245, &[&[id, surface, format, kind][..], &part, &[0, 0]].concat());
    }
}

#[test]
fn computes() {
    const RAW: u64 = 1 << 36;
    const STRUCTURED: u64 = 1 << 37;
    const R32: u32 = 77;
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    let program = "
        RWTexture2D<uint> picture : register(u0); RWByteAddressBuffer raw : register(u1);
        AppendStructuredBuffer<uint2> list : register(u2); Buffer<uint> from : register(t1);
        cbuffer Constants : register(b0) { uint4 more; };
        [numthreads(4, 4, 1)] void compute(uint3 id : SV_DispatchThreadID, uint i : SV_GroupIndex) {
            picture[id.xy] = id.x + id.y * 256 + more.x;
            raw.InterlockedAdd(4, from[i]);
            if (id.x == 1) list.Append(id.xy);
        }";
    bench.give_shader(5, program, s!("compute"), s!("cs_5_0"));
    bench.define(5, R32, CAN_BE_WRITTEN | CAN_BE_READ, [1, 1], [8, 8, 1]);
    bench.define(6, 37, CAN_BE_WRITTEN | RAW | 1 << 20, [1, 1], [64, 1, 1]);
    bench.define(7, 37, CAN_BE_WRITTEN | CAN_BE_READ, [1, 1], [64, 1, 1]);
    // Structures of 8 bytes
    let flags = CAN_BE_WRITTEN | STRUCTURED | CAN_BE_READ;
    bench.run(DEFINE_4, &[8, flags as u32, (flags >> 32) as u32, 37, 1, 0, 0, 0, 0, 128, 1, 1, 1, 8]);
    bench.run(super::super::SHARED_SURFACE_BIND, &[8, HOME]);
    for id in [6, 7] {
        bench.fill(id, &(0..16u32).flat_map(|i| i.to_le_bytes()).collect::<Vec<_>>());
    }
    let mut constants = vec![0; 512];
    constants[256] = 7;
    bench.fill(3, &constants);
    bench.define_write(1, 5, R32, FLAT, [0, 0, 1]);
    bench.define_write(2, 6, 75, 1, [0, 16, 1]);
    bench.define_write(3, 8, 37, 1, [0, 16, 2]);
    bench.run(1247, &[1, 9, 9, 9, 9]);
    assert_eq!(bench.numbers_in(5), [9; 64]);
    bench.run(DEFINE_READ_VIEW, &[9, 7, R32, 1, 0, 16, 0, 0]);
    bench.run(SET_VIEWS, &[1, COMPUTE_SHADER, 9]);
    bench.run(SET_CONSTANTS_NOW, &[0, COMPUTE_SHADER, 3, 256, 16]);
    bench.run(1268, &[0, 1, 2, 3]);
    // Drawing goes on as before, in between and with the same surfaces.
    bench.run(SET_VERTEX_BUFFERS, &[1, 6, 8, 0]);
    bench.run(DRAW, &[3, 0]);
    bench.run(1253, &[2, 1, 1]);
    bench.run(DRAW, &[3, 0]);
    let picture = bench.numbers_in(5);
    assert_eq!((picture[0], picture[3 * 8 + 5], picture[4 * 8]), (7, 5 + 3 * 256 + 7, 9));
    assert_eq!(bench.numbers_in(6)[..3], [0, 1 + 2 * 120, 2]);
    // How many structures were added, and the same from a buffer
    bench.define(9, 37, 1 << 38, [1, 1], [64, 1, 1]);
    bench.fill(9, &[1; 64]);
    bench.run(1249, &[3, 9, 8]);
    assert_eq!(bench.numbers_in(9)[1..4], [0x0101_0101, 4, 0x0101_0101]);
    let mut list: Vec<_> = bench.numbers_in(8).chunks_exact(2).take(4).map(|at| at[1]).collect();
    list.sort();
    assert_eq!(list, [0, 1, 2, 3]);
    bench.fill(9, &[1u32, 2, 1].map(u32::to_le_bytes).concat());
    bench.run(1258, &[3, 1]);
    bench.run(1254, &[9, 0]);
    assert_eq!(bench.numbers_in(5)[7 * 8 + 3], 3 + 7 * 256 + 7);
    bench.run(1249, &[3, 9, 8]);
    assert_eq!(bench.numbers_in(9)[2], 1 + 8);
    bench.finish();
}

#[test]
fn writes_while_drawing() {
    const R32: u32 = 77;
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    let program = "
        RWTexture2DArray<uint> picture : register(u1);
        float4 pixels(float4 at : SV_Position) : SV_Target {
            picture[uint3(at.xy, 0)] = at.x; return float4(0, 1, 0, 1);
        }";
    bench.give_shader(5, program, s!("pixels"), s!("ps_5_0"));
    // The second of two pictures, which a shader sees as a list
    bench.define(5, R32, CAN_BE_WRITTEN | CAN_BE_READ, [1, 2], [8, 8, 1]);
    bench.fill(5, &[0; 512]);
    bench.define_write(1, 5, R32, FLAT, [0, 1, 1]);
    bench.run(1250, &[1, 1]);
    bench.run(DRAW, &[3, 0]);
    let picture = bench.numbers_in(5);
    assert_eq!((picture[5], picture[64 + 5], picture[127]), (0, 5, 7));
    assert_eq!(bench.pixel(3, 3), GREEN);
    // And no more
    bench.run(1250, &[1]);
    bench.run(1247, &[1, 0, 0, 0, 0]);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.numbers_in(5), [0; 128]);
    bench.finish();
}

#[test]
fn writes_several_streams() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    let program = "
        struct A { float2 a : A; }; struct B { float b : B; };
        float4 vertices(uint i : SV_VertexID) : PLACE { return i; }
        [maxvertexcount(2)] void geometry(point float4 from[1] : PLACE, inout PointStream<A> a,
                                          inout PointStream<B> b) {
            A first; first.a = from[0].xy + 1; a.Append(first);
            B second; second.b = from[0].x * 10; b.Append(second);
        }";
    bench.give_shader(1, program, s!("vertices"), s!("vs_5_0"));
    bench.give_shader(3, program, s!("geometry"), s!("gs_5_0"));
    for id in [5, 6] {
        bench.define(id, 37, 1 << 26, [1, 1], [64, 1, 1]);
        bench.fill(id, &[0; 64]);
    }
    let parts = [[0u32, 0, 3, 0], [1, 0, 1, 1]].concat();
    let bytes: Vec<_> = parts.iter().flat_map(|part| part.to_le_bytes()).collect();
    bench.memory.write(Home::Shared(HOME), ANSWERS, &bytes);
    bench.run(1273, &[2, 2, 2, 8, 4, 0, 0, NONE]);
    bench.run(1275, &[2, HOME, ANSWERS as u32, 32]);
    bench.run(1206, &[2]);
    bench.run(1173, &[0, 5, 0, 64, 6, 0, 64]);
    bench.run(SET_TOPOLOGY, &[2]);
    bench.run(DRAW, &[3, 0]);
    let floats = |bench: &mut Bench, id| {
        bench.numbers_in(id).into_iter().map(f32::from_bits).collect::<Vec<_>>()
    };
    assert_eq!(floats(&mut bench, 5)[..7], [1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 0.0]);
    assert_eq!(floats(&mut bench, 6)[..4], [0.0, 10.0, 20.0, 0.0]);
    bench.finish();
}

#[test]
fn reads_numbers_from_a_table() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    let one = 1f32.to_bits();
    let mut words = vec![0x50, 0, 0x0300_0065, 0x0010_20F2, 0, 0x0200_0068, 1];
    // Two entries, and what is asked for: r0 = -table[1].zwzw, o0 = -r0, o0.x = table[0].y
    words.extend([0x1835, 10, one, 0, 0, 0, 0, 0, 0, (-1f32).to_bits()]);
    words.extend([0x0600_0036, 0x0010_00F2, 0, 0x8010_9EE6, 0x41, 1]);
    words.extend([0x0500_0036, 0x0010_20F2, 0, 0x0010_0E46, 0]);
    words.extend([0x0500_0036, 0x0010_2012, 0, 0x0010_901A, 0, 0x0100_003E]);
    words[1] = words.len() as u32;
    bench.give_words(5, &words);
    bench.clear(4, BLACK);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(4, 4), GREEN);
    bench.finish();
}

#[test]
fn draws_several_samples_without_a_picture() {
    let Some(mut bench) = Bench::new() else { return };
    if bench.renderer.device.write_places <= 8 {
        return;
    }
    bench.use_context(CONTEXT);
    bench.prepare_green();
    let program = "
        RWByteAddressBuffer raw : register(u0);
        void pixels(uint covered : SV_Coverage) { raw.InterlockedAdd(0, countbits(covered)); }";
    bench.give_shader(5, program, s!("pixels"), s!("ps_5_0"));
    bench.define(6, 37, CAN_BE_WRITTEN | 1 << 36, [1, 1], [64, 1, 1]);
    bench.fill(6, &[0; 64]);
    bench.define_write(2, 6, 75, 1, [0, 16, 1]);
    bench.run(SET_TARGETS, &[NONE]);
    bench.run(1250, &[0, 2]);
    // Filled, seen from both sides, cut at the depths
    for (count, expected) in [(0, 64), (4, 64 * 5), (8, 64 * 13)] {
        bench.run(1288, &[3, 0x0103, 0, 0, 0, 1, 1f32.to_bits(), 0, count]);
        bench.run(1164, &[3]);
        bench.run(DRAW, &[3, 0]);
        assert_eq!(bench.numbers_in(6)[0], expected, "{count}");
    }
    bench.finish();
}

#[test]
fn draws_fans() {
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    // Corners of the left half, then those of the right one
    let program = "
        float4 vertices(uint i : SV_VertexID) : SV_Position {
            uint corner = i % 4;
            float2 at = float2(corner == 1 || corner == 2, corner > 1 ? 1 : -1);
            return float4(at.x - (i < 4), at.y, 0.5, 1);
        }";
    bench.give_shader(5, program, s!("vertices"), s!("vs_5_0"));
    bench.run(1288, &[3, 0x0103, 0, 0, 0, 1, 1f32.to_bits(), 0, 0]);
    bench.run(1164, &[3]);
    bench.define(5, 37, 1 << 21, [1, 1], [64, 1, 1]);
    let indices = [9, 0, 1, 2, 3, u16::MAX, 4, 5, 6, 7];
    bench.fill(5, &indices.map(u16::to_le_bytes).concat().iter().copied().chain([0; 44]).collect::<Vec<_>>());
    let picture = |bench: &mut Bench| {
        let places = [(0, 0), (3, 7), (0, 7), (3, 0), (4, 0), (7, 7), (4, 7), (7, 0)];
        let is_green = places.map(|(x, y)| bench.pixel(x, y) == GREEN);
        bench.clear(4, BLACK);
        is_green
    };
    let left = std::array::from_fn(|i| i < 4);
    bench.run(SET_TOPOLOGY, &[6]);
    bench.clear(4, BLACK);
    bench.run(DRAW, &[4, 0]);
    assert_eq!(picture(&mut bench), left);
    bench.run(1159, &[5, 89, 0]);
    bench.run(DRAW_INDEXED, &[4, 1, 0]);
    assert_eq!(picture(&mut bench), left);
    bench.run(DRAW_INDEXED, &[9, 1, 0]);
    assert_eq!(picture(&mut bench), [true; 8]);
    // Other shapes are as before, and unknown ones do nothing.
    bench.run(SET_TOPOLOGY, &[1]);
    bench.run(DRAW_INDEXED, &[3, 1, 0]);
    assert!(picture(&mut bench)[1]);
    bench.run(SET_TOPOLOGY, &[50]);
    bench.run(DRAW, &[4, 0]);
    assert_eq!(picture(&mut bench), [false; 8]);
    bench.finish();
}

#[test]
fn reads_raw_buffers() {
    const UNTYPED: u32 = 75;
    let Some(mut bench) = Bench::new() else { return };
    bench.use_context(CONTEXT);
    bench.prepare_green();
    let program = "
        ByteAddressBuffer from : register(t0);
        float4 pixels() : SV_Target { return asfloat(from.Load4(4)); }";
    bench.give_shader(5, program, s!("pixels"), s!("ps_5_0"));
    bench.define(5, 37, CAN_BE_READ | 1 << 36, [1, 1], [64, 1, 1]);
    let bytes: Vec<u8> = [2.0, 0.0, 1.0, 0.0, 1.0, 5.0].iter().flat_map(|part: &f32| part.to_le_bytes()).collect();
    bench.fill(5, &[bytes, vec![0; 40]].concat());
    bench.run(DEFINE_READ_VIEW, &[9, 5, UNTYPED, 6, 0, 16, 1, 0]);
    bench.run(SET_VIEWS, &[0, PIXEL_SHADER, 9]);
    bench.run(DRAW, &[3, 0]);
    assert_eq!(bench.pixel(4, 4), GREEN);
    bench.finish();
}

#[test]
fn shows_the_screen_itself() {
    let Some(mut bench) = Bench::new() else { return };
    let Some(screen) = bench.renderer.make_screen() else { return };
    let screen = std::sync::Arc::new(std::sync::Mutex::new(screen));
    let pixels = pattern(16 * 8 * 4);
    for (kind, swaps, size) in [(X8, false, (16, 8)), (A8, false, (16, 8)), (68, true, (12, 6))] {
        bench.define(1, kind, 1 << 16, [1, 1], [16, 8, 1]);
        bench.fill(1, &pixels);
        // More pictures than Windows and the graphics card may be behind
        for _ in 0..8 {
            assert!(bench.renderer.update_screen(size, [1, 0, 0], [5, 2, 100, 3]));
            bench.renderer.present();
        }
        let copying = std::sync::Arc::clone(&screen);
        let copy = std::thread::spawn(move || copying.lock().unwrap().copy());
        while !copy.is_finished() {
            bench.renderer.present();
            std::thread::yield_now();
        }
        let (copied_size, copied) = copy.join().unwrap().unwrap();
        assert_eq!(copied_size, size);
        let width = size.0 as usize;
        let at = (3 * width + 6) * 4;
        let mut pixel = [0, 1, 2].map(|i| pixels[(3 * 16 + 6) * 4 + i]);
        if swaps {
            pixel.reverse();
        }
        assert_eq!(copied[at..at + 3], pixel);
        if size.0 == 12 {
            assert_eq!(copied[..3], [0; 3]); // A new size starts empty.
        }
    }
    // Nothing to show, but no reason to go back to copying either
    assert!(bench.renderer.update_screen((16, 8), [9, 0, 0], [0, 0, 5, 5]));
    bench.finish();
}

#[test]
fn works_beside_directx_9() {

    const RED: u32 = 0xFFFF_0000;
    let Ok(mut both) = Both::new() else { return };
    let memory = Memory::new();
    let run = |both: &mut Both, command: u32, args: &[u32]| {
        both.run(command, args, &memory);
    };
    let define = |id: u32| [id, 0x181_0040, 0, 2, 1, 0, 0, 0, 0, 16, 8, 1, 1, 0];
    // This one is there before anything of DirectX 9.
    run(&mut both, DEFINE_4, &define(1));
    run(&mut both, older::SHARED_SURFACE_BIND, &[1, HOME]);
    assert!(memory.write(Home::Shared(HOME), 0, &[7; 16 * 8 * 4]));
    run(&mut both, older::TAKE_SURFACE, &[1]);
    run(&mut both, older::SHARED_CONTEXT_DEFINE, &[5]);
    run(&mut both, older::SET_TARGET, &[5, 2, 1, 0, 0]);
    run(&mut both, older::SET_VIEWPORT, &[5, 0, 0, 16, 8]);
    run(&mut both, older::CLEAR, &[5, 1, RED, 0, 0, 0, 0, 8, 8]);
    run(&mut both, DEFINE_4, &define(2));
    run(&mut both, FILL_WITH_ZEROS_2, &[2]);
    assert!(both.lent.contains(&1) && both.lent.contains(&2));
    // What was there and what was drawn
    let pixels = |shown: Shown| {
        let at = |x: usize| u32::from_le_bytes(shown.pixels[x * 4..][..4].try_into().unwrap());
        (at(0), at(12))
    };
    assert_eq!(pixels(both.part([1, 0, 0], [0, 0, 16, 8]).unwrap()), (RED, 0x0707_0707));
    assert_eq!(pixels(both.part([2, 0, 0], [0, 0, 16, 8]).unwrap()), (0, 0));
    let show = [1, 0, 2, 0, 0, 0, 0, 16, 8, 1, 0, 0, 0, 16, 8, 1, 0];
    run(&mut both, SHOW_STRETCHED, &show);
    assert!(both.lent.contains(&2));
    assert_eq!(pixels(both.part([2, 0, 0], [0, 0, 16, 8]).unwrap()).0 & 0xFF_FFFF, RED & 0xFF_FFFF);
    // DirectX 10 needs the same again.
    run(&mut both, COPY_WHOLE, &[2, 1]);
    assert!(both.lent.is_empty());
    assert_eq!(pixels(both.part([2, 0, 0], [0, 0, 16, 8]).unwrap()), (RED, 0x0707_0707));
    // And once more the other way around, into the guest's memory
    run(&mut both, older::CLEAR, &[5, 1, 0xFF00_00FF, 0, 0, 8, 0, 8, 8]);
    run(&mut both, older::GIVE_SURFACE, &[1]);
    let mut line = [0; 64];
    assert!(memory.read(Home::Shared(HOME), 0, &mut line));
    assert_eq!((&line[..4], &line[48..52]), (&RED.to_le_bytes()[..], &[0xFF, 0, 0, 0xFF][..]));
    run(&mut both, older::SHARED_SURFACE_DESTROY, &[1]);
    run(&mut both, 1120, &[2, 0, 0]);
    assert_eq!(both.take_complaints(), [""; 0]);
}

#[test]
fn keeps_pairs_of_pixels() {
    let Ok(mut renderer) = Renderer::new() else { return };
    let memory = Memory::new();
    let bytes: Vec<u8> = (0..6 * 3 * 2).map(|i| i as u8 * 7).collect();
    for (id, kind) in [(1, 99), (2, 100), (3, 43)] {
        let define = [id, 0x1008, 0, kind, 1, 0, 0, 0, 0, 6, 3, 1, 1, 0];
        renderer.run(DEFINE_4, &define, &memory);
        renderer.run(older::SHARED_SURFACE_BIND, &[id, HOME], &memory);
        assert!(memory.write(Home::Shared(HOME), 0, &bytes));
        renderer.run(older::TAKE_SURFACE, &[id], &memory);
        renderer.surfaces.get_mut(&id).unwrap().object(&renderer.device).unwrap();
        assert!(memory.write(Home::Shared(HOME), 0, &[0; 36]));
        renderer.run(older::GIVE_SURFACE, &[id], &memory);
        let mut back = [0; 36];
        assert!(memory.read(Home::Shared(HOME), 0, &mut back));
        assert_eq!((renderer.take_complaints(), &back[..]), (vec![], &bytes[..]), "{kind}");
    }
}

/// VMware's own card has all of these, and Windows' driver only starts DirectX 11 if it finds what
/// it needs.
#[test]
fn offers_what_windows_needs() {
    let Ok(abilities) = abilities() else { return };
    let ability = |number| abilities.iter().find(|entry| entry[0] == number).map(|entry| entry[1]);
    assert_eq!([64, 98, 142].map(ability), [Some(8), Some(15), Some(0x41)]);
    for (number, needed) in [(198, 0xE3), (199, 0xE3), (107, 0x26B), (108, 0x26B), (149, 0x1E3)] {
        assert_eq!(ability(number).unwrap() & needed, needed, "{number}");
    }
}

/// Direct3D 11 has nothing like these kinds of pixels, but Direct3D 9 does.
#[test]
fn has_kinds_that_only_directx_9_knows() {
    let Ok(abilities) = abilities() else { return };
    let memory = Memory::new();
    for kind in [12, 22, 26, 30, 31] {
        let ability = abilities.iter().find(|entry| entry[0] == kind + 99).unwrap()[1];
        if ability & 1 == 0 {
            continue; // This host's card has it not.
        }
        let mut both = Both::new().unwrap();
        let bytes: Vec<u8> = (1..=if kind == 12 { 32 } else { 128 }).collect();
        both.run(DEFINE_4, &[1, 0, 0, kind, 1, 0, 0, 0, 0, 8, 4, 1, 1, 0], &memory);
        both.run(older::SHARED_SURFACE_BIND, &[1, HOME], &memory);
        assert!(memory.write(Home::Shared(HOME), 0, &bytes));
        both.run(older::TAKE_SURFACE, &[1], &memory);
        assert!(memory.write(Home::Shared(HOME), 0, &vec![0; bytes.len()]));
        both.run(older::GIVE_SURFACE, &[1], &memory);
        let mut back = vec![0; bytes.len()];
        assert!(memory.read(Home::Shared(HOME), 0, &mut back));
        assert_eq!((both.take_complaints(), back), (vec![], bytes), "{kind}");
    }
}
