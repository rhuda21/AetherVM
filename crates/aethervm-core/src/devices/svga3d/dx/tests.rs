//! They run on the host's graphics card, and do nothing on computers without one.

use super::super::tests::Memory;
use super::*;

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
