//! The 3D commands of VMware's graphics card. They are close to Direct3D 9, so the host's graphics
//! card runs them through that.

mod device;
pub mod dx;
pub mod record;
mod surface;

pub use device::abilities;

pub use device::newer_abilities;
use device::{rect, Device, Format};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use surface::{BufferObject, Cuboid, Role, Surface};
use windows::core::Result;
use windows::Win32::Foundation::BOOL;
use windows::Win32::Graphics::Direct3D9::*;

const TARGETS: usize = 4;
const SAMPLERS: usize = 16;
const CLIP_PLANES: usize = 6;
/// Of vertices, for one drawing
const MOST_LISTS: usize = 16;
const MOST_CONTEXTS: usize = 256;
const MOST_SURFACES: usize = 32768;
/// In bytes, for all surfaces together
const MOST_MEMORY: usize = 1 << 30;
const NONE: u32 = u32::MAX;

// Commands
const SURFACE_DEFINE: u32 = 1040;
const SURFACE_DESTROY: u32 = 1041;
const SURFACE_COPY: u32 = 1042;
const SURFACE_STRETCH: u32 = 1043;
const SURFACE_TRANSFER: u32 = 1044;
const CONTEXT_DEFINE: u32 = 1045;
const CONTEXT_DESTROY: u32 = 1046;
const SET_DEPTH_RANGE: u32 = 1048;
const SET_RENDER_STATE: u32 = 1049;
const SET_TARGET: u32 = 1050;
const SET_TEXTURE_STATE: u32 = 1051;
const SET_VIEWPORT: u32 = 1055;
const SET_CLIP_PLANE: u32 = 1056;
const CLEAR: u32 = 1057;
const PRESENT: u32 = 1058;
const SHADER_DEFINE: u32 = 1059;
const SHADER_DESTROY: u32 = 1060;
const SET_SHADER: u32 = 1061;
const SET_CONSTANTS: u32 = 1062;
const DRAW: u32 = 1063;
const SET_SCISSOR: u32 = 1064;
const BEGIN_QUERY: u32 = 1065;
const END_QUERY: u32 = 1066;
const WAIT_FOR_QUERY: u32 = 1067;
const SURFACE_TO_SCREEN: u32 = 1069;
const SURFACE_DEFINE_2: u32 = 1070;
const MAKE_LEVELS: u32 = 1071;
const NOTHING: u32 = 1119;
// Those for surfaces, contexts and shaders in shared memory
const SHARED_SURFACE_DEFINE: u32 = 1097;
const SHARED_SURFACE_DESTROY: u32 = 1098;
const SHARED_SURFACE_BIND: u32 = 1099;
const SHARED_SURFACE_CHANGE: u32 = 1100;
const TAKE_IMAGE: u32 = 1101;
const TAKE_SURFACE: u32 = 1102;
const GIVE_IMAGE: u32 = 1103;
const GIVE_SURFACE: u32 = 1104;
const FORGET_IMAGE: u32 = 1105;
const FORGET_SURFACE: u32 = 1106;
const SHARED_CONTEXT_DEFINE: u32 = 1107;
const SHARED_CONTEXT_DESTROY: u32 = 1108;
const SHARED_CONTEXT_BIND: u32 = 1109;
const GIVE_CONTEXT: u32 = 1110;
const FORGET_CONTEXT: u32 = 1111;
const SHARED_SHADER_DEFINE: u32 = 1112;
const SHARED_SHADER_DESTROY: u32 = 1113;
const SHARED_SHADER_BIND: u32 = 1114;
const BEGIN_SHARED_QUERY: u32 = 1116;
const END_SHARED_QUERY: u32 = 1117;
const WAIT_FOR_SHARED_QUERY: u32 = 1118;
const GIVE_PART: u32 = 1128;
const FORGET_PART: u32 = 1129;
const SET_CONSTANTS_INLINE: u32 = 1130;
const SHARED_SURFACE_BIND_LINES: u32 = 1132;
const SHARED_SURFACE_DEFINE_2: u32 = 1134;

/// Which memory the guest means by a number
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Home {
    Region(u32),
    Shared(u32),
}

/// The memory that the guest has the card use. Both return false if there is no such place.
pub trait Regions {
    fn read(&self, home: Home, start: usize, bytes: &mut [u8]) -> bool;
    fn write(&self, home: Home, start: usize, bytes: &[u8]) -> bool;
}

/// What runs the commands
pub trait Engine: Send {
    /// Runs a command with a number and what follows it, and gives what should be on the screen.
    fn run(&mut self, command: u32, args: &[u32], regions: &dyn Regions) -> Option<Shown>;
    /// A part of a picture for the same place on the screen.
    fn part(&mut self, from: Place, part: [u32; 4]) -> Option<Shown>;
    /// Gives what a window needs to show pictures straight from the graphics card.
    fn make_screen(&mut self) -> Option<dx::CardScreen> {
        None
    }
    /// Like `part`, for a window that has what `make_screen` gave, and a screen of this size.
    /// Returns false if `part` is needed.
    fn update_screen(&mut self, _size: (u32, u32), _from: Place, _part: [u32; 4]) -> bool {
        false
    }
    /// Has the window show the updates since the last call.
    fn present(&mut self) {}
    /// Tells the guest what the graphics card has found out, where that is known now.
    fn answer(&mut self, in_haste: bool, regions: &dyn Regions);
    /// Tells the guest all answers, and waits for them. After that it hears that the work is done.
    fn finish_answers(&mut self, _regions: &dyn Regions) {}
    fn take_complaints(&mut self) -> Vec<String>;
    /// Says which context the next commands are for. Those for DirectX 9 say it themselves.
    fn choose_context(&mut self, _id: Option<u32>) {}
}

/// Something to show: `width` pixels for each line, at a place on the screen
pub struct Shown {
    pub left: i64,
    pub top: i64,
    pub width: usize,
    pub pixels: Vec<u8>,
    /// Only these parts of it, as left, top, right and bottom
    pub parts: Vec<[usize; 4]>,
}

#[derive(Clone)]
enum Shader {
    /// And the texture coordinates it gives, a bit each
    Vertices(IDirect3DVertexShader9, u32),
    Pixels(PixelShader),
}

#[derive(Clone)]
struct PixelShader {
    plain: IDirect3DPixelShader9,
    code: Vec<u32>,
    /// The same for points, by which texture coordinate is the position within the point
    for_points: Vec<(u32, IDirect3DPixelShader9)>,
}

/// Which picture: the surface, its side, and the level
type Place = [u32; 3];
const NOWHERE: Place = [NONE, 0, 0];
const VERTICES: usize = 0;
const PIXELS: usize = 1;
const FLOATS: usize = 256;
const OTHERS: usize = 16;

/// All that one program in the guest has set
struct Context {
    /// By the guest's numbers, but with values for Direct3D
    states: [u32; STATE_COUNT],
    samplers: [[u32; SAMPLER_STATES]; SAMPLERS],
    textures: [u32; SAMPLERS],
    targets: [Place; TARGETS],
    depth: Place,
    stencil: Place,
    shaders: HashMap<(usize, u32), Shader>,
    /// The chosen shader for vertices, and that for pixels
    chosen: [u32; 2],
    floats: [Vec<[f32; 4]>; 2],
    integers: [[[i32; 4]; OTHERS]; 2],
    switches: [[BOOL; OTHERS]; 2],
    clip_planes: [[f32; 4]; CLIP_PLANES],
    viewport: D3DVIEWPORT9,
    scissor: [u32; 4],
    query: Option<IDirect3DQuery9>,
}

const STATE_COUNT: usize = 99;
const SAMPLER_STATES: usize = 14;

/// What Direct3D calls a state of the guest, if both have it.
fn state_name(state: usize) -> Option<D3DRENDERSTATETYPE> {
    const NAMES: [i32; STATE_COUNT] = [
        0, 7, 14, 15, 26, 27, 28, 29, 52, 137, 143, 156, 157, 57, 58, 59, // to 15
        36, 37, 38, 154, 155, 166, 158, 159, 160, 34, 139, 152, 35, 8, 9, 0, // to 31
        19, 20, 171, 22, 23, 25, 56, 53, 54, 55, 24, 0, 0, 0, 48, 168, // to 47
        141, 145, 146, 147, 148, 60, 142, 174, 193, 185, 189, 186, 187, 188, 151, 175, // to 63
        195, 194, 0, 16, 136, 128, 129, 130, 131, 132, 133, 134, 135, 198, 199, 200, // to 79
        201, 202, 203, 204, 205, 161, 162, 167, 170, 176, 190, 191, 192, 206, 207, 208, // to 95
        209, 0, 0,
    ];
    NAMES.get(state).filter(|&&name| name != 0).map(|&name| D3DRENDERSTATETYPE(name))
}

fn is_gamma(val: u32) -> u32 {
    (f32::from_bits(val) > 1.01) as u32
}

/// The value of a state for Direct3D. Most are the same.
fn state_value(state: usize, val: u32) -> u32 {
    const FOG_KIND: usize = 28;
    const FILL: usize = 29;
    const SOURCE_BLEND: usize = 32;
    const TARGET_BLEND: usize = 33;
    const ALPHA_REFERENCE: usize = 42;
    const OUTPUT_GAMMA: usize = 65;
    const SOURCE_BLEND_ALPHA: usize = 94;
    const TARGET_BLEND_ALPHA: usize = 95;
    match state {
        FOG_KIND | FILL => val & 0xFFFF,
        SOURCE_BLEND | TARGET_BLEND | SOURCE_BLEND_ALPHA | TARGET_BLEND_ALPHA => match val {
            12 | 18 => D3DBLEND_BLENDFACTOR.0 as u32,
            13 | 19 => D3DBLEND_INVBLENDFACTOR.0 as u32,
            _ => val,
        },
        ALPHA_REFERENCE => (f32::from_bits(val).clamp(0.0, 1.0) * 255.0).round() as u32,
        OUTPUT_GAMMA => is_gamma(val),
        _ => val,
    }
}

const BIND_TEXTURE: u32 = 1;

/// The sampler state and its value for a state of a texture.
fn sampler_state(name: u32, val: u32) -> Option<(D3DSAMPLERSTATETYPE, u32)> {
    // The guest has a sixth way, where the edge goes on. That is what the third does here.
    let address = || if val == 6 { D3DTADDRESS_CLAMP.0 as u32 } else { val };
    Some(match name {
        8 => (D3DSAMP_ADDRESSU, address()),
        9 => (D3DSAMP_ADDRESSV, address()),
        24 => (D3DSAMP_ADDRESSW, address()),
        10 => (D3DSAMP_MIPFILTER, val),
        11 => (D3DSAMP_MAGFILTER, val),
        12 => (D3DSAMP_MINFILTER, val),
        13 => (D3DSAMP_BORDERCOLOR, val),
        21 => (D3DSAMP_MAXMIPLEVEL, val),
        22 => (D3DSAMP_MIPMAPLODBIAS, val),
        23 => (D3DSAMP_MAXANISOTROPY, val.max(1)),
        25 => (D3DSAMP_SRGBTEXTURE, is_gamma(val)),
        _ => return None,
    })
}

/// What the graphics card uses now, to not tell it again
struct Bound {
    context: u32,
    textures: [u32; SAMPLERS],
    targets: [Place; TARGETS],
    depth: Place,
    streams: usize,
}

const NOTHING_BOUND: Bound = Bound {
    context: NONE,
    textures: [NONE; SAMPLERS],
    targets: [NOWHERE; TARGETS],
    depth: NOWHERE,
    streams: 0,
};

struct Waiting {
    query: IDirect3DQuery9,
    context: u32,
    home: Home,
    offset: usize,
}

/// A shader that all contexts can use
struct SharedShader {
    kind: usize,
    size: usize,
    shader: Option<Shader>,
}

type Element = [u8; 4];

pub struct Renderer {
    device: Device,
    surfaces: HashMap<u32, Surface>,
    /// The shared memory that surfaces belong to, with the bytes for each line of the largest
    /// picture, or 0 if there is no room between lines
    homes: HashMap<u32, (u32, usize)>,
    shared_shaders: HashMap<u32, SharedShader>,
    contexts: HashMap<u32, Context>,
    memory: usize,
    bound: Bound,
    layouts: HashMap<Vec<Element>, IDirect3DVertexDeclaration9>,
    waiting: Vec<Waiting>,
    first_states: ([u32; STATE_COUNT], [u32; SAMPLER_STATES]),
    /// A vertex of zeros, for drawing without any
    zeros: Option<Surface>,
    complaints: Vec<String>,
}

/// The device is told that several threads may use it, and only one does at a time.
unsafe impl Send for Renderer {}

impl Engine for Renderer {
    fn run(&mut self, command: u32, args: &[u32], regions: &dyn Regions) -> Option<Shown> {
        self.run(command, args, regions)
    }

    fn part(&mut self, from: Place, part: [u32; 4]) -> Option<Shown> {
        self.part(from, part)
    }

    fn answer(&mut self, in_haste: bool, regions: &dyn Regions) {
        self.answer(in_haste, regions);
    }

    fn take_complaints(&mut self) -> Vec<String> {
        self.take_complaints()
    }
}

/// The numbers after a command, of which some may be missing.
struct Args<'a>(&'a [u32]);

impl Args<'_> {
    fn get(&self, i: usize) -> u32 {
        self.0.get(i).copied().unwrap_or(0)
    }

    fn take<const N: usize>(&self, first: usize) -> [u32; N] {
        std::array::from_fn(|i| self.get(first + i))
    }

    fn floats(&self, first: usize) -> [f32; 4] {
        self.take(first).map(f32::from_bits)
    }

    /// Everything from `first` on in groups, without a last one that is not whole.
    fn groups<const N: usize>(&self, first: usize) -> impl Iterator<Item = [u32; N]> + '_ {
        let rest = self.0.get(first..).unwrap_or(&[]);
        rest.chunks_exact(N).map(|group| std::array::from_fn(|i| group[i]))
    }
}

/// Where a shader of version 3 declares its texture coordinates, and which. Those that a shader for
/// vertices gives, or those that one for pixels takes.
fn texture_coordinates(code: &[u32]) -> Vec<(usize, u32)> {
    const DECLARE: u32 = 0x0200_001F;
    const TEXTURE_COORDINATE: u32 = 5;
    const INPUT: u32 = 1;
    const OUTPUT: u32 = 6;
    let wanted = match code.first() {
        Some(0xFFFE_0300) => OUTPUT,
        Some(0xFFFF_0300) => INPUT,
        _ => return Vec::new(),
    };
    let is_one = |&(_, part): &(usize, &[u32])| {
        part[0] == DECLARE
            && part[1] & 0x1F == TEXTURE_COORDINATE
            && part[2] >> 28 & 7 == wanted
            && part[2] >> 11 & 3 == 0
    };
    let parts = code.windows(3).enumerate().filter(is_one);
    parts.map(|(at, part)| (at + 1, part[1] >> 16 & 0xF)).collect()
}

/// Where the instructions of a shader start, and how many words each has. Returns `None` unless the
/// shader is one of the kinds that Direct3D knows, and ends. Direct3D reads until the end.
fn instructions(shader: &[u32]) -> Option<Vec<(usize, usize)>> {
    const END: u32 = 0xFFFF;
    const OPERAND: u32 = 1 << 31;
    let &version = shader.first()?;
    let (kind, number) = (version >> 16, version & 0xFFFF);
    if !matches!(kind, 0xFFFE | 0xFFFF) || !(0x100..=0x300).contains(&number) {
        return None;
    }
    let mut parts = Vec::new();
    let mut at = 1;
    while let Some(&token) = shader.get(at) {
        let count = match token & 0xFFFF {
            END => return (token == END).then_some(parts),
            COMMENT => 1 + (token >> 16 & 0x7FFF) as usize,
            _ if token & OPERAND != 0 => 1,
            _ if number >= 0x200 => 1 + (token >> 24 & 0xF) as usize,
            DEFINE => 6,
            _ => 1,
        };
        parts.push((at, count));
        at += count;
    }
    None
}

const COMMENT: u32 = 0xFFFE;
// Instructions that give a register a number, which follows it
const DEFINE: u32 = 81;
const DEFINE_INTEGER: u32 = 48;
const DEFINE_SWITCH: u32 = 47;

/// Takes away the hints that less precision is enough somewhere. Windows' shaders for text and icons
/// have them, and Direct3D 9 refuses what it does not know.
fn remove_hints(shader: &mut [u32], instructions: &[(usize, usize)]) {
    const HINTS: u32 = 3 << 14;
    if shader[0] & 0xFFFF < 0x200 {
        return;
    }
    for &(at, count) in instructions {
        let operands = match shader[at] & 0xFFFF {
            COMMENT => 0,
            DEFINE | DEFINE_INTEGER | DEFINE_SWITCH => 1,
            _ => count - 1,
        };
        shader[at + 1..].iter_mut().take(operands).for_each(|operand| *operand &= !HINTS);
    }
}

impl Renderer {
    pub fn new() -> Result<Self> {
        let device = Device::new()?;
        let mut states = [0; STATE_COUNT];
        let mut samplers = [0; SAMPLER_STATES];
        for (i, val) in states.iter_mut().enumerate() {
            if let Some(name) = state_name(i) {
                _ = unsafe { device.device.GetRenderState(name, val) };
            }
        }
        for (i, val) in samplers.iter_mut().enumerate().skip(1) {
            _ = unsafe { device.device.GetSamplerState(0, D3DSAMPLERSTATETYPE(i as i32), val) };
        }
        Ok(Self {
            device,
            surfaces: HashMap::new(),
            homes: HashMap::new(),
            shared_shaders: HashMap::new(),
            contexts: HashMap::new(),
            memory: 0,
            bound: NOTHING_BOUND,
            layouts: HashMap::new(),
            waiting: Vec::new(),
            first_states: (states, samplers),
            zeros: None,
            complaints: Vec::new(),
        })
    }

    pub fn take_complaints(&mut self) -> Vec<String> {
        std::mem::take(&mut self.complaints)
    }

    fn complain(&mut self, text: String) {
        const MOST: usize = 16;
        if self.complaints.len() < MOST {
            self.complaints.push(text);
        }
    }

    /// Runs a command with a number and what follows it, and gives what should be on the screen.
    pub fn run(&mut self, command: u32, args: &[u32], regions: &dyn Regions) -> Option<Shown> {
        let args = Args(args);
        let done = match command {
            SURFACE_DEFINE => self.define_surface(&args, 9),
            SURFACE_DEFINE_2 => self.define_surface(&args, 11),
            SURFACE_DESTROY | SHARED_SURFACE_DESTROY => {
                self.destroy_surface(args.get(0));
                Ok(())
            }
            SURFACE_COPY => self.copy(&args),
            SURFACE_STRETCH => self.stretch(&args),
            SURFACE_TRANSFER => self.transfer(&args, regions),
            MAKE_LEVELS => self.make_levels(args.get(0)),
            SHARED_SURFACE_DEFINE | SHARED_SURFACE_DEFINE_2 => {
                self.define_shared_surface(command, &args)
            }
            SHARED_SURFACE_BIND | SHARED_SURFACE_BIND_LINES => {
                // The first of both has no third number.
                self.bind_surface(args.get(0), args.get(1), args.get(2) as usize);
                Ok(())
            }
            SHARED_SURFACE_CHANGE => self.change_home(&args, regions),
            TAKE_IMAGE => {
                self.exchange(args.take(0), Some((args.take(3), args.take(6))), true, regions)
            }
            // Whatever the guest does not want of a part stays as it is.
            GIVE_IMAGE | GIVE_PART => self.exchange(args.take(0), None, false, regions),
            TAKE_SURFACE => self.exchange_all(args.get(0), true, regions),
            GIVE_SURFACE => self.exchange_all(args.get(0), false, regions),
            // It is no mistake to keep what nobody needs.
            NOTHING | FORGET_IMAGE | FORGET_SURFACE | FORGET_PART | GIVE_CONTEXT
            | FORGET_CONTEXT => Ok(()),
            SHARED_CONTEXT_BIND => {
                const HAS_CONTENTS: usize = 2;
                if args.get(HAS_CONTENTS) != 0 && self.contexts.contains_key(&args.get(0)) {
                    self.complain("cannot take back what a context was like".into());
                }
                Ok(())
            }
            SHARED_SHADER_DEFINE | SHARED_SHADER_DESTROY | SHARED_SHADER_BIND => {
                self.change_shared_shader(command, &args, regions)
            }
            SET_CONSTANTS_INLINE => {
                const KIND: usize = 3;
                const SWITCH: u32 = 2;
                let mut all = args.0.to_vec();
                if args.get(KIND) == SWITCH {
                    // These take less room here.
                    let switches = all.split_off(KIND + 1);
                    all.extend(switches.iter().flat_map(|&switch| [switch, 0, 0, 0]));
                }
                self.set(SET_CONSTANTS, &Args(&all))
            }
            CONTEXT_DEFINE | SHARED_CONTEXT_DEFINE => {
                self.define_context(args.get(0));
                Ok(())
            }
            CONTEXT_DESTROY | SHARED_CONTEXT_DESTROY => {
                self.contexts.remove(&args.get(0));
                if self.bound.context == args.get(0) {
                    self.bound.context = NONE;
                }
                Ok(())
            }
            SURFACE_TO_SCREEN | PRESENT => {
                let shown = match command {
                    PRESENT => self.present(&args),
                    _ => self.show(&args),
                };
                match shown {
                    Ok(shown) => return shown,
                    Err(e) => Err(e),
                }
            }
            CLEAR => self.clear(&args),
            DRAW => self.draw(&args),
            BEGIN_QUERY | END_QUERY | WAIT_FOR_QUERY => {
                self.query(command, &args, Home::Region(args.get(2)), regions)
            }
            BEGIN_SHARED_QUERY | END_SHARED_QUERY | WAIT_FOR_SHARED_QUERY => {
                let same = command - BEGIN_SHARED_QUERY + BEGIN_QUERY;
                self.query(same, &args, Home::Shared(args.get(2)), regions)
            }
            _ => self.set(command, &args),
        };
        if let Err(e) = done {
            self.complain(format!("could not run 3D command {command}: {e}"));
        }
        None
    }

    // Surfaces

    /// `sizes` is where the sizes of the pictures start.
    fn define_surface(&mut self, args: &Args, sizes: usize) -> Result<()> {
        const CUBE: u32 = 1 << 0;
        let [id, flags, number] = args.take(0);
        self.destroy_surface(id);
        let levels = args.get(3) as usize;
        let sizes: Vec<_> = args.groups(sizes).collect();
        let format = Format::of(number);
        let made =
            format.and_then(|format| Surface::new(format, flags & CUBE != 0, levels, &sizes));
        let Some(surface) = made else {
            self.complain(format!("cannot make surface {id} of kind {number}, sizes {sizes:?}"));
            return Ok(());
        };
        self.keep_surface(id, surface);
        Ok(())
    }

    fn keep_surface(&mut self, id: u32, surface: Surface) {
        if id as usize >= MOST_SURFACES {
            return self.complain(format!("cannot have a surface with number {id}"));
        }
        if self.memory + surface.byte_count() > MOST_MEMORY {
            return self.complain("has too many surfaces".into());
        }
        self.memory += surface.byte_count();
        self.surfaces.insert(id, surface);
    }

    // Surfaces in shared memory

    /// The guest tells only the largest size.
    fn define_shared_surface(&mut self, command: u32, args: &Args) -> Result<()> {
        const CUBE: u32 = 1 << 0;
        let [id, flags, number, levels, samples] = args.take(0);
        let largest: [u32; 3] = args.take(6);
        let count = if command == SHARED_SURFACE_DEFINE_2 { args.get(9) } else { 1 };
        self.destroy_surface(id);
        let is_cube = flags & CUBE != 0;
        let levels = levels.clamp(1, 16);
        let sides = if is_cube { 6 } else { 1 };
        let sizes: Vec<_> = (0..sides)
            .flat_map(|_| (0..levels).map(|level| largest.map(|side| (side >> level).max(1))))
            .collect();
        let format = Format::of(number);
        // Those of a cube may count as six.
        let is_known = samples <= 1 && (count <= 1 || (is_cube && count == 6));
        let made = format
            .filter(|_| is_known && largest.iter().all(|&side| side > 0))
            .and_then(|format| Surface::new(format, is_cube, levels as usize, &sizes));
        let Some(surface) = made else {
            self.complain(format!(
                "cannot make shared surface {id} of kind {number}, size {largest:?}, \
                 {levels} levels, {count} times, {samples} samples"
            ));
            return Ok(());
        };
        self.keep_surface(id, surface);
        Ok(())
    }

    fn bind_surface(&mut self, id: u32, home: u32, line: usize) {
        if home == NONE {
            self.homes.remove(&id);
        } else if self.surfaces.contains_key(&id) {
            self.homes.insert(id, (home, line));
        }
    }

    /// Gives a surface other shared memory, if it has the expected one.
    fn change_home(&mut self, args: &Args, regions: &dyn Regions) -> Result<()> {
        const GIVE_BEFORE: u32 = 1 << 0;
        const TAKE_AFTER: u32 = 1 << 1;
        let [id, expected, home, flags] = args.take(0);
        let now = self.homes.get(&id).map_or(NONE, |home| home.0);
        if now != expected {
            return Ok(());
        }
        if flags & GIVE_BEFORE != 0 && now != home {
            self.exchange_all(id, false, regions)?;
        }
        self.bind_surface(id, home, 0);
        if flags & TAKE_AFTER != 0 && now != home {
            self.exchange_all(id, true, regions)?;
        }
        Ok(())
    }

    /// Copies a part of a picture, or all of it, from the shared memory of its surface or to there.
    fn exchange(
        &mut self,
        place: Place,
        part: Option<([u32; 3], [u32; 3])>,
        is_from_guest: bool,
        regions: &dyn Regions,
    ) -> Result<()> {
        let Some(index) = self.find(place) else { return Ok(()) };
        self.exchange_picture(place[0], index, part, is_from_guest, regions)
    }

    fn exchange_all(&mut self, id: u32, is_from_guest: bool, regions: &dyn Regions) -> Result<()> {
        let count = self.surfaces.get(&id).map_or(0, |surface| surface.images.len());
        for index in 0..count {
            self.exchange_picture(id, index, None, is_from_guest, regions)?;
        }
        Ok(())
    }

    fn exchange_picture(
        &mut self,
        id: u32,
        index: usize,
        part: Option<([u32; 3], [u32; 3])>,
        is_from_guest: bool,
        regions: &dyn Regions,
    ) -> Result<()> {
        let Some(&(home, first_line)) = self.homes.get(&id) else { return Ok(()) };
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(()) };
        let size = surface.images[index].size;
        let part = match part {
            Some((start, extent)) => Cuboid::within(size, start, extent),
            None => Some(Cuboid::all(size)),
        };
        let Some(part) = part else { return Ok(()) };
        let [start, line, slice] = surface.place(index, &part, first_line);
        let home = Home::Shared(home);
        let at = |row: usize, z: usize| start + z * slice + row * line;
        let is_done = if is_from_guest {
            surface.write(&self.device, index, &part, false, |row, z, to| {
                regions.read(home, at(row, z), to)
            })
        } else if surface.format.is_depth {
            return Ok(()); // Only the graphics card knows what is in it.
        } else {
            surface.read(&self.device, index, &part, |row, z, from| {
                regions.write(home, at(row, z), from)
            })?
        };
        if !is_done {
            self.complain(format!("found no room for surface {id} in its shared memory"));
        }
        Ok(())
    }

    /// A part of a picture for the same place on the screen.
    pub fn part(&mut self, from: Place, [x, y, width, height]: [u32; 4]) -> Option<Shown> {
        let index = self.find(from)?;
        let size = self.surfaces[&from[0]].images[index].size;
        let part = Cuboid::within(size, [x, y, 0], [width, height, 1])?;
        let ([left, top, _], [right, bottom, _]) = (part.start, part.end);
        let (width, height) = (right - left, bottom - top);
        let source = [left, top, right, bottom].map(|val| val as i32);
        let pixels = self.pixels(from, source, (width, height)).unwrap_or_else(|e| {
            self.complain(format!("could not show a surface: {e}"));
            None
        })?;
        let parts = vec![[0, 0, width, height]];
        Some(Shown { left: left as i64, top: top as i64, width, pixels, parts })
    }

    fn change_shared_shader(
        &mut self,
        command: u32,
        args: &Args,
        regions: &dyn Regions,
    ) -> Result<()> {
        const LARGEST: usize = 1 << 20;
        let id = args.get(0);
        match command {
            SHARED_SHADER_DEFINE => {
                let (Some(kind), size) = (shader_kind(args.get(1)), args.get(2) as usize) else {
                    return Ok(());
                };
                self.forget_shader(id);
                if size <= LARGEST && self.shared_shaders.len() < MOST_SURFACES {
                    self.shared_shaders.insert(id, SharedShader { kind, size, shader: None });
                }
            }
            SHARED_SHADER_DESTROY => self.forget_shader(id),
            _ => {
                let [home, offset] = args.take(1);
                let Some(shared) = self.shared_shaders.get(&id) else { return Ok(()) };
                // Without memory it stays as it is, until the guest gives it some again.
                if home == NONE {
                    return Ok(());
                }
                let (kind, mut bytes) = (shared.kind, vec![0; shared.size]);
                if !regions.read(Home::Shared(home), offset as usize, &mut bytes) {
                    self.complain("was told of a shader in a wrong place".into());
                    return Ok(());
                }
                let word = |word: &[u8]| u32::from_le_bytes(word.try_into().unwrap());
                let code: Vec<_> = bytes.chunks_exact(4).map(word).collect();
                let Some(shader) = make_shader(&self.device.device, kind, &code)? else {
                    self.complain("got a shader that does not end".into());
                    return Ok(());
                };
                for (&context_id, context) in &mut self.contexts {
                    context.shaders.remove(&(kind, id));
                    if context.chosen[kind] == id {
                        context.shaders.insert((kind, id), shader.clone());
                        if self.bound.context == context_id {
                            self.bound.context = NONE;
                        }
                    }
                }
                if let Some(shared) = self.shared_shaders.get_mut(&id) {
                    shared.shader = Some(shader);
                }
            }
        }
        Ok(())
    }

    fn forget_shader(&mut self, id: u32) {
        let Some(shared) = self.shared_shaders.remove(&id) else { return };
        for context in self.contexts.values_mut() {
            context.shaders.remove(&(shared.kind, id));
        }
    }

    fn destroy_surface(&mut self, id: u32) {
        self.homes.remove(&id);
        let Some(surface) = self.surfaces.remove(&id) else { return };
        self.memory -= surface.byte_count();
        for i in 0..SAMPLERS {
            if self.bound.textures[i] == id {
                self.bound.textures[i] = NONE;
                _ = unsafe { self.device.device.SetTexture(i as u32, None) };
            }
        }
        // The next drawing chooses other targets.
        for target in self.bound.targets.iter_mut().chain([&mut self.bound.depth]) {
            if target[0] == id {
                *target = [NONE - 1, 0, 0];
            }
        }
    }

    /// Copies between the guest's memory and a surface.
    fn transfer(&mut self, args: &Args, regions: &dyn Regions) -> Result<()> {
        const TO_SURFACE: u32 = 1;
        const FIRST_BOX: usize = 7;
        const BOX: usize = 9;
        const DISCARD: u32 = 1 << 0;
        let [region, offset, pitch, id, side, level, direction] = args.take(0);
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(()) };
        let Some(index) = surface.index(side, level) else { return Ok(()) };
        // The boxes, and then three numbers about all of them
        let boxes = args.0.len().saturating_sub(FIRST_BOX) / BOX;
        let [_, end, flags] = args.take(FIRST_BOX + boxes * BOX);
        let end = if end == 0 { usize::MAX } else { end as usize };
        let Format { block, bytes, .. } = surface.format;
        let size = surface.images[index].size;
        let line = match pitch {
            0 => size[0].div_ceil(block) * bytes,
            _ => pitch as usize,
        };
        let slice = line * size[1].div_ceil(block);
        let is_fresh = flags & DISCARD != 0;
        let mut is_done = true;
        for [x, y, z, width, height, depth, from_x, from_y, from_z] in
            args.groups::<BOX>(FIRST_BOX).take(boxes)
        {
            let Some(part) = Cuboid::within(size, [x, y, z], [width, height, depth]) else {
                continue;
            };
            let start = from_z as usize * slice
                + from_y as usize / block * line
                + from_x as usize / block * bytes;
            // Where a line is in the region, and how much of it the guest has
            let place = |row: usize, z: usize, length: usize| {
                let start = start + z * slice + row * line;
                (offset as usize + start, length.min(end.saturating_sub(start)))
            };
            is_done &= if direction == TO_SURFACE {
                surface.write(&self.device, index, &part, is_fresh, |row, z, to| {
                    let (at, length) = place(row, z, to.len());
                    regions.read(Home::Region(region), at, &mut to[..length])
                })
            } else {
                surface.read(&self.device, index, &part, |row, z, from| {
                    let (at, length) = place(row, z, from.len());
                    regions.write(Home::Region(region), at, &from[..length])
                })?
            };
        }
        if !is_done {
            self.complain("was told to copy between a surface and a wrong place".into());
        }
        Ok(())
    }

    /// Finds which picture of which surface is meant.
    fn find(&self, [id, side, level]: Place) -> Option<usize> {
        self.surfaces.get(&id)?.index(side, level)
    }

    fn copy(&mut self, args: &Args) -> Result<()> {
        let (from, to): (Place, Place) = (args.take(0), args.take(3));
        let (Some(from_index), Some(to_index)) = (self.find(from), self.find(to)) else {
            return Ok(());
        };
        for [x, y, z, width, height, depth, from_x, from_y, from_z] in args.groups(6) {
            let from_size = self.surfaces[&from[0]].images[from_index].size;
            let to_size = self.surfaces[&to[0]].images[to_index].size;
            let Some(source) =
                Cuboid::within(from_size, [from_x, from_y, from_z], [width, height, depth])
            else {
                continue;
            };
            let extent = [0, 1, 2].map(|i| (source.end[i] - source.start[i]) as u32);
            let Some(target) = Cuboid::within(to_size, [x, y, z], extent) else { continue };
            // The part that is inside of both
            let extent = [0, 1, 2].map(|i| (target.end[i] - target.start[i]) as u32);
            let start = source.start.map(|val| val as u32);
            let Some(source) = Cuboid::within(from_size, start, extent) else { continue };
            let is_drawn = self.surfaces[&from[0]].images[from_index].is_newer_there()
                || self.surfaces[&to[0]].images[to_index].is_newer_there();
            if is_drawn && from != to && self.can_blit(from[0], to[0]) {
                self.blit(from, &source, to, &target, D3DTEXF_NONE)?;
            } else {
                self.copy_here((from[0], from_index), &source, (to[0], to_index), &target)?;
            }
        }
        Ok(())
    }

    /// Whether the graphics card can copy from one to the other.
    fn can_blit(&mut self, from: u32, to: u32) -> bool {
        [from, to].iter().all(|id| {
            let surface = self.surfaces.get_mut(id);
            surface.is_some_and(|surface| surface.is_target(&self.device))
        })
    }

    /// Has the graphics card copy, which can change the size. Both must exist.
    fn blit(
        &mut self,
        from: Place,
        source: &Cuboid,
        to: Place,
        target: &Cuboid,
        filter: D3DTEXTUREFILTERTYPE,
    ) -> Result<()> {
        let area = |part: &Cuboid| rect(part.start[0], part.start[1], part.end[0], part.end[1]);
        let (from_index, to_index) = (self.find(from), self.find(to));
        let (Some(from_index), Some(to_index)) = (from_index, to_index) else { return Ok(()) };
        let surfaces = &mut self.surfaces;
        let Some(surface) = surfaces.get_mut(&from[0]) else { return Ok(()) };
        let host_source = surface.source(&self.device, from_index)?;
        let Some(surface) = surfaces.get_mut(&to[0]) else { return Ok(()) };
        let host_target = surface.target(&self.device, to_index)?;
        let (source, target) = (area(source), area(target));
        unsafe {
            self.device.device.StretchRect(&host_source, &source, &host_target, &target, filter)
        }
    }

    /// Copies in the host's memory. Both parts have the same size.
    fn copy_here(
        &mut self,
        (from, from_index): (u32, usize),
        source: &Cuboid,
        (to, to_index): (u32, usize),
        target: &Cuboid,
    ) -> Result<()> {
        let mut lines = Vec::new();
        let Some(surface) = self.surfaces.get_mut(&from) else { return Ok(()) };
        if surface.format.is_depth {
            return Ok(()); // Only the graphics card knows what is in it.
        }
        surface.read(&self.device, from_index, source, |_, _, line| {
            lines.push(line.to_vec());
            true
        })?;
        let Some(surface) = self.surfaces.get_mut(&to) else { return Ok(()) };
        let mut lines = lines.iter();
        surface.write(&self.device, to_index, target, false, |_, _, to| {
            let from = lines.next().map_or(&[][..], |line| line);
            let length = from.len().min(to.len());
            to[..length].copy_from_slice(&from[..length]);
            true
        });
        Ok(())
    }

    fn stretch(&mut self, args: &Args) -> Result<()> {
        const SMOOTH: u32 = 1;
        let (from, to): (Place, Place) = (args.take(0), args.take(3));
        let (Some(from_index), Some(to_index)) = (self.find(from), self.find(to)) else {
            return Ok(());
        };
        let part = |size, first: usize| Cuboid::within(size, args.take(first), args.take(first + 3));
        let source = part(self.surfaces[&from[0]].images[from_index].size, 6);
        let target = part(self.surfaces[&to[0]].images[to_index].size, 12);
        let (Some(source), Some(target)) = (source, target) else { return Ok(()) };
        if from == to || !self.can_blit(from[0], to[0]) {
            self.complain("cannot change the size of such a surface".into());
            return Ok(());
        }
        let filter = if args.get(18) == SMOOTH { D3DTEXF_LINEAR } else { D3DTEXF_POINT };
        self.blit(from, &source, to, &target, filter)
    }

    /// Makes the smaller pictures of a surface from its first.
    fn make_levels(&mut self, id: u32) -> Result<()> {
        if !self.can_blit(id, id) {
            return Ok(());
        }
        for side in 0..6 {
            for level in 1.. {
                let (from, to) = ([id, side, level - 1], [id, side, level]);
                let (Some(larger), Some(smaller)) = (self.find(from), self.find(to)) else { break };
                let images = &self.surfaces[&id].images;
                let all = |index: usize| Cuboid { start: [0; 3], end: images[index].size };
                let (larger, smaller) = (all(larger), all(smaller));
                self.blit(from, &larger, to, &smaller, D3DTEXF_LINEAR)?;
            }
        }
        Ok(())
    }

    // The screen

    fn show(&mut self, args: &Args) -> Result<Option<Shown>> {
        const FIRST_PART: usize = 12;
        let from: Place = args.take(0);
        let source = args.take::<4>(3).map(|val| val as i32);
        let [left, top, right, bottom] = args.take::<4>(8).map(|val| val as i32);
        let (width, height) = (right.saturating_sub(left), bottom.saturating_sub(top));
        if width <= 0 || height <= 0 {
            return Ok(None);
        }
        let size = (width as usize, height as usize);
        let Some(pixels) = self.pixels(from, source, size)? else { return Ok(None) };
        let inside = |val: u32, end: usize| (val as i32).clamp(0, end as i32) as usize;
        let mut parts: Vec<_> = args
            .groups::<4>(FIRST_PART)
            .map(|[left, top, right, bottom]| {
                let (left, right) = (inside(left, size.0), inside(right, size.0));
                [left, inside(top, size.1), right, inside(bottom, size.1)]
            })
            .collect();
        if parts.is_empty() {
            parts.push([0, 0, size.0, size.1]);
        }
        Ok(Some(Shown { left: left as i64, top: top as i64, width: size.0, pixels, parts }))
    }

    /// Shows parts of a surface at chosen places, which cover the screen together.
    fn present(&mut self, args: &Args) -> Result<Option<Shown>> {
        let from = [args.get(0), 0, 0];
        let Some(index) = self.find(from) else { return Ok(None) };
        let [width, height, _] = self.surfaces[&from[0]].images[index].size;
        // Usually nothing moves.
        let parts: Vec<_> = args
            .groups::<6>(1)
            .filter(|[x, y, _, _, from_x, from_y]| (x, y) == (from_x, from_y))
            .map(|[x, y, w, h, _, _]| {
                let end = |start: u32, extent: u32, most| (start as usize + extent as usize).min(most);
                let (left, top) = ((x as usize).min(width), (y as usize).min(height));
                [left, top, end(x, w, width), end(y, h, height)]
            })
            .collect();
        let all = [0, 0, width as i32, height as i32];
        let pixels = self.pixels(from, all, (width, height))?;
        Ok(pixels.map(|pixels| Shown { left: 0, top: 0, width, pixels, parts }))
    }

    /// Reads a part of a picture for the screen, in a size of its own. `source` has its left, top,
    /// right and bottom.
    fn pixels(
        &mut self,
        from: Place,
        source: [i32; 4],
        size: (usize, usize),
    ) -> Result<Option<Vec<u8>>> {
        const BYTES: usize = 4;
        const LARGEST: usize = 8192;
        let Some(index) = self.find(from) else { return Ok(None) };
        let Some(surface) = self.surfaces.get_mut(&from[0]) else { return Ok(None) };
        let image = &surface.images[index];
        let [left, top, right, bottom] = source.map(|val| val.max(0) as usize);
        let is_inside = left < right
            && top < bottom
            && right <= image.size[0]
            && bottom <= image.size[1]
            && source.iter().all(|&val| val >= 0);
        if !is_inside || size.0 > LARGEST || size.1 > LARGEST {
            self.complain(format!("cannot show the part {source:?} of a surface"));
            return Ok(None);
        }
        let mut pixels = Vec::with_capacity(size.0 * size.1 * BYTES);
        let is_plain = [D3DFMT_X8R8G8B8, D3DFMT_A8R8G8B8].contains(&surface.format.kind);
        if is_plain && !image.is_newer_there() && (right - left, bottom - top) == size {
            let part = Cuboid { start: [left, top, 0], end: [right, bottom, 1] };
            surface.read(&self.device, index, &part, |_, _, line| {
                pixels.extend_from_slice(line);
                true
            })?;
            return Ok(Some(pixels));
        }
        if !surface.is_target(&self.device) {
            self.complain("cannot show a surface of such a kind".into());
            return Ok(None);
        }
        let host = surface.source(&self.device, index)?;
        // Few different sizes, so that they can be used again
        let round = |side: usize| side.next_multiple_of(256) as u32;
        let target = self.device.target(D3DFMT_X8R8G8B8, round(size.0), round(size.1))?;
        let (source, all) = (rect(left, top, right, bottom), rect(0, 0, size.0, size.1));
        self.device.set_scene(false);
        let is_same_size = (right - left, bottom - top) == size;
        let filter = if is_same_size { D3DTEXF_NONE } else { D3DTEXF_LINEAR };
        unsafe { self.device.device.StretchRect(&host, &source, &target, &all, filter) }?;
        self.device.read_back(&target, |bytes, line| {
            for from in bytes.chunks(line).take(size.1) {
                pixels.extend_from_slice(&from[..size.0 * BYTES]);
            }
        })?;
        Ok(Some(pixels))
    }

    // Drawing

    fn define_context(&mut self, id: u32) {
        if id as usize >= MOST_CONTEXTS {
            return self.complain(format!("cannot make context {id}"));
        }
        if self.bound.context == id {
            self.bound.context = NONE;
        }
        let (states, samplers) = self.first_states;
        let viewport = D3DVIEWPORT9 { Width: 1, Height: 1, MaxZ: 1.0, ..Default::default() };
        let context = Context {
            states,
            samplers: [samplers; SAMPLERS],
            textures: [NONE; SAMPLERS],
            targets: [NOWHERE; TARGETS],
            depth: NOWHERE,
            stencil: NOWHERE,
            shaders: HashMap::new(),
            chosen: [NONE; 2],
            floats: [vec![[0.0; 4]; FLOATS], vec![[0.0; 4]; FLOATS]],
            integers: [[[0; 4]; OTHERS]; 2],
            switches: [[BOOL(0); OTHERS]; 2],
            clip_planes: [[0.0; 4]; CLIP_PLANES],
            viewport,
            scissor: [0, 0, 1, 1],
            query: None,
        };
        self.contexts.insert(id, context);
    }

    /// Runs commands that change what is used for drawing. They count at once if the context is the
    /// one in use, and otherwise once it is.
    fn set(&mut self, command: u32, args: &Args) -> Result<()> {
        let id = args.get(0);
        let is_now = self.bound.context == id;
        let Some(context) = self.contexts.get_mut(&id) else { return Ok(()) };
        let device = &self.device.device;
        match command {
            SET_RENDER_STATE => {
                for [state, val] in args.groups(1) {
                    let state = state as usize;
                    let Some(name) = state_name(state) else { continue };
                    let val = state_value(state, val);
                    context.states[state] = val;
                    if is_now {
                        unsafe { device.SetRenderState(name, val) }?;
                    }
                }
            }
            SET_TEXTURE_STATE => {
                for [stage, name, val] in args.groups(1) {
                    let sampler = stage as usize;
                    if sampler >= SAMPLERS {
                        continue;
                    }
                    if name == BIND_TEXTURE {
                        context.textures[sampler] = val;
                    } else if let Some((name, val)) = sampler_state(name, val) {
                        context.samplers[sampler][name.0 as usize] = val;
                        if is_now {
                            unsafe { device.SetSamplerState(stage, name, val) }?;
                        }
                    }
                }
            }
            SET_TARGET => {
                const DEPTH: u32 = 0;
                const STENCIL: u32 = 1;
                let place = args.take(2);
                match args.get(1) {
                    DEPTH => context.depth = place,
                    STENCIL => context.stencil = place,
                    color => {
                        if let Some(target) = context.targets.get_mut(color as usize - 2) {
                            *target = place;
                        }
                    }
                }
            }
            SET_VIEWPORT => {
                let [x, y, width, height] = args.take(1);
                let view = &mut context.viewport;
                (view.X, view.Y, view.Width, view.Height) = (x, y, width, height);
                if is_now {
                    unsafe { device.SetViewport(&context.viewport) }?;
                }
            }
            SET_DEPTH_RANGE => {
                let [near, far, ..] = args.floats(1);
                (context.viewport.MinZ, context.viewport.MaxZ) = (near, far);
                if is_now {
                    unsafe { device.SetViewport(&context.viewport) }?;
                }
            }
            SET_SCISSOR => {
                context.scissor = args.take(1);
                if is_now {
                    unsafe { device.SetScissorRect(&context.scissor_rect()) }?;
                }
            }
            SET_CLIP_PLANE => {
                let index = args.get(1);
                let Some(plane) = context.clip_planes.get_mut(index as usize) else {
                    return Ok(());
                };
                *plane = args.floats(2);
                if is_now {
                    unsafe { device.SetClipPlane(index, plane.as_ptr()) }?;
                }
            }
            SHADER_DEFINE => {
                let (id, Some(kind)) = (args.get(1), shader_kind(args.get(2))) else {
                    return Ok(());
                };
                let code = args.0.get(3..).unwrap_or(&[]);
                let Some(shader) = make_shader(device, kind, code)? else {
                    self.complain("got a shader that does not end".into());
                    return Ok(());
                };
                context.shaders.insert((kind, id), shader);
            }
            SHADER_DESTROY => {
                if let Some(kind) = shader_kind(args.get(2)) {
                    context.shaders.remove(&(kind, args.get(1)));
                }
            }
            SET_SHADER => {
                let Some(kind) = shader_kind(args.get(1)) else { return Ok(()) };
                let id = args.get(2);
                context.chosen[kind] = id;
                let shared = self.shared_shaders.get(&id).filter(|shared| shared.kind == kind);
                if let Some(shader) = shared.and_then(|shared| shared.shader.as_ref()) {
                    context.shaders.entry((kind, id)).or_insert_with(|| shader.clone());
                }
                if is_now {
                    context.use_shader(device, kind)?;
                }
            }
            SET_CONSTANTS => {
                let first = args.get(1) as usize;
                let Some(kind) = shader_kind(args.get(2)) else { return Ok(()) };
                context.set_constants(device, is_now, kind, first, args)?;
            }
            _ => self.complain(format!("does not know 3D command {command}")),
        }
        Ok(())
    }

    /// Has the graphics card use everything that a context has set.
    fn use_context(&mut self, id: u32) -> Result<bool> {
        let Some(context) = self.contexts.get(&id) else { return Ok(false) };
        if self.bound.context != id {
            context.apply(&self.device.device)?;
            self.bound.context = id;
        }
        self.use_targets(id)
    }

    /// Has the graphics card draw into the right surfaces. Returns false if there are none.
    fn use_targets(&mut self, id: u32) -> Result<bool> {
        let Some(context) = self.contexts.get(&id) else { return Ok(false) };
        let device = &self.device;
        let mut is_resized = false;
        let exists = |surfaces: &HashMap<u32, Surface>, place: Place| {
            surfaces.get(&place[0]).and_then(|surface| surface.index(place[1], place[2]))
        };
        let depth = [context.depth, context.stencil]
            .into_iter()
            .find(|&place| exists(&self.surfaces, place).is_some())
            .unwrap_or(NOWHERE);
        let mut has_any = false;
        for (i, &wanted) in context.targets.iter().enumerate() {
            let mut wanted = wanted;
            let index = exists(&self.surfaces, wanted);
            let found = match self.surfaces.get_mut(&wanted[0]).zip(index) {
                Some((surface, index)) if !surface.format.is_depth => {
                    surface.is_target(device).then_some((surface, index))
                }
                _ => None,
            };
            if found.is_none() {
                wanted = NOWHERE;
            }
            has_any |= found.is_some();
            if self.bound.targets[i] == wanted && (found.is_some() || i > 0) {
                if let Some((surface, index)) = found {
                    surface.draw_again(device, index)?;
                }
                continue;
            }
            let host = match found {
                Some((surface, index)) => {
                    Some(surface.target(device, index)?)
                }
                _ if i > 0 => None,
                // There must always be a first one. It has the size of the depth.
                _ => {
                    let index = exists(&self.surfaces, depth);
                    let Some((surface, index)) = self.surfaces.get(&depth[0]).zip(index) else {
                        return Ok(false);
                    };
                    has_any = true;
                    let [width, height, _] = surface.images[index].size;
                    Some(device.target(D3DFMT_X8R8G8B8, width as u32, height as u32)?)
                }
            };
            unsafe { device.device.SetRenderTarget(i as u32, host.as_ref()) }?;
            self.bound.targets[i] = wanted;
            is_resized |= i == 0;
        }
        let index = exists(&self.surfaces, depth);
        if self.bound.depth != depth {
            let surface = self.surfaces.get_mut(&depth[0]).zip(index);
            let surface = surface.filter(|(surface, _)| surface.format.is_depth);
            let host = match surface {
                Some((surface, index)) => Some(surface.source(device, index)?),
                None => None,
            };
            unsafe { device.device.SetDepthStencilSurface(host.as_ref()) }?;
            self.bound.depth = depth;
        }
        if is_resized {
            // Direct3D has changed them to all of the new target.
            unsafe {
                device.device.SetViewport(&context.viewport)?;
                device.device.SetScissorRect(&context.scissor_rect())?;
            }
        }
        Ok(has_any)
    }

    fn use_textures(&mut self, id: u32) -> Result<()> {
        let Some(context) = self.contexts.get(&id) else { return Ok(()) };
        for (i, &wanted) in context.textures.iter().enumerate() {
            let surface = self.surfaces.get_mut(&wanted).filter(|s| !s.format.is_buffer());
            let wanted = if surface.is_some() { wanted } else { NONE };
            let is_same = self.bound.textures[i] == wanted;
            let Some(surface) = surface else {
                if !is_same {
                    unsafe { self.device.device.SetTexture(i as u32, None) }?;
                    self.bound.textures[i] = NONE;
                }
                continue;
            };
            let texture = surface.texture(&self.device)?;
            if !is_same {
                unsafe { self.device.device.SetTexture(i as u32, &texture) }?;
                self.bound.textures[i] = wanted;
            }
        }
        Ok(())
    }

    fn clear(&mut self, args: &Args) -> Result<()> {
        const TARGET: u32 = 1;
        const DEPTH: u32 = 2;
        const STENCIL: u32 = 4;
        let [id, mut flags, color, depth, stencil] = args.take(0);
        if !self.use_context(id)? {
            return Ok(());
        }
        flags &= TARGET | DEPTH | STENCIL;
        match self.surfaces.get(&self.bound.depth[0]) {
            None => flags &= TARGET,
            Some(surface) if !surface.format.has_stencil() => flags &= !STENCIL,
            _ => {}
        }
        if flags == 0 {
            return Ok(());
        }
        let areas: Vec<_> = args
            .groups(5)
            .map(|[x, y, width, height]| {
                let end = |start: u32, extent: u32| start.saturating_add(extent).min(1 << 16) as i32;
                let (x1, y1) = (x.min(1 << 16) as i32, y.min(1 << 16) as i32);
                D3DRECT { x1, y1, x2: end(x, width), y2: end(y, height) }
            })
            .collect();
        let list = if areas.is_empty() { std::ptr::null() } else { areas.as_ptr() };
        let depth = f32::from_bits(depth).clamp(0.0, 1.0);
        unsafe {
            self.device.device.Clear(areas.len() as u32, list, flags, color, depth, stencil & 0xFF)
        }
    }

    fn draw(&mut self, args: &Args) -> Result<()> {
        const LIST: usize = 9;
        const RANGE: usize = 7;
        let [id, lists, ranges] = args.take(0);
        let (lists, ranges) = (lists as usize, ranges as usize);
        let first_range = 3 + lists.saturating_mul(LIST);
        let end = first_range.saturating_add(ranges.saturating_mul(RANGE));
        if lists > MOST_LISTS || end > args.0.len() {
            self.complain(format!("cannot draw from {lists} lists of vertices"));
            return Ok(());
        }
        if !self.use_context(id)? {
            return Ok(());
        }
        self.use_textures(id)?;
        let device = &self.device;
        let mut layout = Vec::with_capacity(lists);
        let mut most = usize::MAX;
        for (i, list) in args.groups::<LIST>(3).take(lists).enumerate() {
            let [kind, method, usage, number, surface, offset, stride, ..] = list;
            layout.push([kind, method, usage, number].map(|val| val.min(255) as u8));
            let Some(surface) = self.surfaces.get_mut(&surface) else { return Ok(()) };
            let BufferObject::Vertices(buffer) = surface.buffer(device, Role::Vertices)? else {
                return Ok(());
            };
            let left = surface.byte_count().saturating_sub(offset as usize);
            if stride > 0 {
                most = most.min(left.div_ceil(stride as usize));
            }
            unsafe { device.device.SetStreamSource(i as u32, &buffer, offset, stride) }?;
        }
        // How often each list goes on, if the same is drawn several times
        let repeats = args.0.get(end..end + lists);
        let mut lists = lists;
        if lists == 0 {
            // The shader makes up everything, but Direct3D wants vertices.
            const FOUR_FLOATS: u8 = 3;
            if self.zeros.is_none() {
                self.zeros = Format::of(device::BUFFER)
                    .and_then(|format| Surface::new(format, false, 1, &[[16, 1, 1]]));
            }
            let Some(zeros) = &mut self.zeros else { return Ok(()) };
            if let BufferObject::Vertices(buffer) = zeros.buffer(device, Role::Vertices)? {
                unsafe { device.device.SetStreamSource(0, &buffer, 0, 0) }?;
            }
            layout.push([FOUR_FLOATS, 0, 0, 0]);
            lists = 1;
        }
        for unused in lists..self.bound.streams {
            unsafe { device.device.SetStreamSource(unused as u32, None, 0, 0) }?;
        }
        self.bound.streams = lists;
        for (i, &repeat) in repeats.unwrap_or(&[]).iter().enumerate() {
            unsafe { device.device.SetStreamSourceFreq(i as u32, repeat.max(1)) }?;
        }
        if !self.layouts.contains_key(&layout) {
            let made = make_layout(device, &layout)?;
            self.layouts.insert(layout.clone(), made);
        }
        unsafe { device.device.SetVertexDeclaration(&self.layouts[&layout]) }?;
        let first_kind = args.groups::<RANGE>(first_range).take(ranges).next().map(|range| range[0]);
        let is_points = first_kind.and_then(primitive_kind) == Some(D3DPT_POINTLIST);
        let context = self.contexts.get_mut(&id).filter(|_| is_points);
        let has_changed = match context {
            Some(context) => context.use_shader_for_points(&device.device)?,
            None => false,
        };
        device.set_scene(true);
        let mut done = Ok(());
        for range in args.groups::<RANGE>(first_range).take(ranges) {
            let [kind, count, indices, offset, _, width, bias] = range;
            let Some(kind) = primitive_kind(kind) else { continue };
            if count == 0 {
                continue;
            }
            let drawn = match self.surfaces.get_mut(&indices).filter(|_| indices != NONE) {
                None => unsafe { device.device.DrawPrimitive(kind, bias, count) },
                Some(surface) => {
                    let role = if width == 4 { Role::Indices32 } else { Role::Indices16 };
                    let width = if width == 4 { 4 } else { 2 };
                    let BufferObject::Indices(buffer) = surface.buffer(device, role)? else {
                        continue;
                    };
                    let most = most.min(1 << 24) as u32;
                    unsafe {
                        device.device.SetIndices(&buffer)?;
                        let first = offset / width;
                        device.device.DrawIndexedPrimitive(kind, bias as i32, 0, most, first, count)
                    }
                }
            };
            done = done.and(drawn);
        }
        for i in 0..repeats.map_or(0, <[u32]>::len) {
            unsafe { device.device.SetStreamSourceFreq(i as u32, 1) }?;
        }
        if let Some(context) = self.contexts.get(&id).filter(|_| has_changed) {
            context.use_shader(&device.device, PIXELS)?;
        }
        done
    }

    // Counting visible pixels

    fn query(
        &mut self,
        command: u32,
        args: &Args,
        home: Home,
        regions: &dyn Regions,
    ) -> Result<()> {
        const BEGIN: u32 = 2;
        const END: u32 = 1;
        let [id, _, _, offset] = args.take(0);
        let Some(context) = self.contexts.get_mut(&id) else { return Ok(()) };
        match command {
            BEGIN_QUERY => {
                self.device.set_scene(true);
                unsafe {
                    let query = self.device.device.CreateQuery(D3DQUERYTYPE_OCCLUSION)?;
                    query.Issue(BEGIN)?;
                    context.query = Some(query);
                }
            }
            END_QUERY => {
                let Some(query) = context.query.take() else { return Ok(()) };
                unsafe { query.Issue(END) }?;
                let offset = offset as usize;
                self.waiting.push(Waiting { query, context: id, home, offset });
            }
            _ => {
                const LONGEST: Duration = Duration::from_secs(2);
                let start = Instant::now();
                while self.waiting.iter().any(|waiting| waiting.context == id) {
                    self.answer(true, regions);
                    if start.elapsed() > LONGEST {
                        self.waiting.retain(|waiting| waiting.context != id);
                        self.complain("got no answer about visible pixels".into());
                    }
                    std::thread::yield_now();
                }
            }
        }
        Ok(())
    }

    /// Tells the guest how many pixels were visible, where that is known now.
    pub fn answer(&mut self, in_haste: bool, regions: &dyn Regions) {
        const SUCCEEDED: u32 = 1;
        const FAILED: u32 = 2;
        const NOT_YET: i32 = 1;
        const SIZE: u32 = 4;
        let flags = if in_haste { D3DGETDATA_FLUSH } else { 0 };
        self.waiting.retain(|waiting| {
            let mut pixels = 0u32;
            let to = (&raw mut pixels).cast();
            // Its success can also mean that the answer is not there.
            let state = unsafe {
                let query = windows::core::Interface::as_raw(&waiting.query);
                let table = windows::core::Interface::vtable(&waiting.query);
                (table.GetData)(query, to, SIZE, flags)
            };
            if state.0 == NOT_YET {
                return true;
            }
            let state = if state.is_ok() { SUCCEEDED } else { FAILED };
            regions.write(waiting.home, waiting.offset + 8, &pixels.to_le_bytes());
            regions.write(waiting.home, waiting.offset + 4, &state.to_le_bytes());
            false
        });
    }
}

/// Makes a shader from the guest's code. Returns `None` if that does not end.
fn make_shader(device: &IDirect3DDevice9Ex, kind: usize, code: &[u32]) -> Result<Option<Shader>> {
    let Some(instructions) = instructions(code) else { return Ok(None) };
    // Should Direct3D miss the end, there are more.
    let mut code: Vec<_> = code.iter().copied().chain([0xFFFF; 16]).collect();
    remove_hints(&mut code, &instructions);
    Ok(Some(unsafe {
        match kind {
            VERTICES => {
                let given = texture_coordinates(&code);
                let given = given.iter().fold(0, |all, (_, index)| all | 1 << index);
                Shader::Vertices(device.CreateVertexShader(code.as_ptr())?, given)
            }
            _ => Shader::Pixels(PixelShader {
                plain: device.CreatePixelShader(code.as_ptr())?,
                code,
                for_points: Vec::new(),
            }),
        }
    }))
}

fn shader_kind(number: u32) -> Option<usize> {
    match number {
        1 => Some(VERTICES),
        2 => Some(PIXELS),
        _ => None,
    }
}

fn primitive_kind(number: u32) -> Option<D3DPRIMITIVETYPE> {
    Some(match number {
        1 => D3DPT_TRIANGLELIST,
        2 => D3DPT_POINTLIST,
        3 => D3DPT_LINELIST,
        4 => D3DPT_LINESTRIP,
        5 => D3DPT_TRIANGLESTRIP,
        6 => D3DPT_TRIANGLEFAN,
        _ => return None,
    })
}

/// Tells Direct3D what the vertices consist of. Each part has a list of its own.
fn make_layout(device: &Device, layout: &[Element]) -> Result<IDirect3DVertexDeclaration9> {
    const LAST: u16 = 0xFF;
    const UNUSED: u8 = 17;
    let mut elements: Vec<_> = layout
        .iter()
        .enumerate()
        .map(|(i, &[kind, method, usage, number])| D3DVERTEXELEMENT9 {
            Stream: i as u16,
            Offset: 0,
            Type: kind,
            Method: method,
            Usage: usage,
            UsageIndex: number,
        })
        .collect();
    elements.push(D3DVERTEXELEMENT9 { Stream: LAST, Type: UNUSED, ..Default::default() });
    unsafe { device.device.CreateVertexDeclaration(elements.as_ptr()) }
}

impl Context {
    fn scissor_rect(&self) -> windows::Win32::Foundation::RECT {
        let [x, y, width, height] = self.scissor.map(|val| val.min(1 << 16) as usize);
        rect(x, y, x + width, y + height)
    }

    fn use_shader(&self, device: &IDirect3DDevice9Ex, kind: usize) -> Result<()> {
        let shader = self.shaders.get(&(kind, self.chosen[kind]));
        unsafe {
            match (kind, shader) {
                (_, Some(Shader::Vertices(shader, _))) => device.SetVertexShader(shader),
                (_, Some(Shader::Pixels(shader))) => device.SetPixelShader(&shader.plain),
                (VERTICES, None) => device.SetVertexShader(None),
                (_, None) => device.SetPixelShader(None),
            }
        }
    }

    /// Uses the chosen shader for pixels in a form for points. The guest expects the position
    /// within the point in every texture coordinate, but some cards only give it in the first.
    /// So whatever the other shader does not give comes from there. Says if there is such a form.
    fn use_shader_for_points(&mut self, device: &IDirect3DDevice9Ex) -> Result<bool> {
        const HAS_POSITIONS: usize = 11;
        const INDEX: u32 = 0xF << 16;
        let given = match self.shaders.get(&(VERTICES, self.chosen[VERTICES])) {
            Some(&Shader::Vertices(_, given)) => given,
            _ => return Ok(false),
        };
        let Some(Shader::Pixels(shader)) = self.shaders.get_mut(&(PIXELS, self.chosen[PIXELS]))
        else {
            return Ok(false);
        };
        let taken = texture_coordinates(&shader.code);
        let missing = taken.iter().find(|&&(_, index)| given & 1 << index == 0);
        let Some(&(at, index)) = missing else { return Ok(false) };
        let is_first_used = taken.iter().any(|&(_, index)| index == 0);
        if self.states[HAS_POSITIONS] == 0 || is_first_used {
            return Ok(false);
        }
        let known = shader.for_points.iter().position(|&(of, _)| of == index);
        let known = match known {
            Some(known) => known,
            None => {
                let mut code = shader.code.clone();
                code[at] &= !INDEX;
                let made = unsafe { device.CreatePixelShader(code.as_ptr()) }?;
                shader.for_points.push((index, made));
                shader.for_points.len() - 1
            }
        };
        unsafe { device.SetPixelShader(&shader.for_points[known].1) }?;
        Ok(true)
    }

    /// Remembers numbers for shaders from register `first` on, and uses them if the context is in
    /// use.
    fn set_constants(
        &mut self,
        device: &IDirect3DDevice9Ex,
        is_now: bool,
        kind: usize,
        first: usize,
        args: &Args,
    ) -> Result<()> {
        const FLOAT: u32 = 0;
        const INTEGER: u32 = 1;
        const FIRST_VALUE: usize = 4;
        let most = match args.get(3) {
            FLOAT => FLOATS,
            _ => OTHERS,
        };
        let values: Vec<[u32; 4]> = args.groups(FIRST_VALUE).take(most).collect();
        let end = (first.saturating_add(values.len())).min(most);
        if first >= end {
            return Ok(());
        }
        let (at, count) = (first as u32, (end - first) as u32);
        match args.get(3) {
            FLOAT => {
                let registers = &mut self.floats[kind][first..end];
                for (register, value) in registers.iter_mut().zip(values) {
                    *register = value.map(f32::from_bits);
                }
                if is_now {
                    set_floats(device, kind, at, &self.floats[kind][first..end])?;
                }
            }
            INTEGER => {
                let registers = &mut self.integers[kind][first..end];
                for (register, value) in registers.iter_mut().zip(values) {
                    *register = value.map(|val| val as i32);
                }
                let from = registers.as_ptr().cast();
                if is_now {
                    match kind {
                        VERTICES => unsafe { device.SetVertexShaderConstantI(at, from, count) },
                        _ => unsafe { device.SetPixelShaderConstantI(at, from, count) },
                    }?;
                }
            }
            _ => {
                let registers = &mut self.switches[kind][first..end];
                for (register, value) in registers.iter_mut().zip(values) {
                    *register = BOOL((value[0] != 0) as i32);
                }
                let from = registers.as_ptr();
                if is_now {
                    match kind {
                        VERTICES => unsafe { device.SetVertexShaderConstantB(at, from, count) },
                        _ => unsafe { device.SetPixelShaderConstantB(at, from, count) },
                    }?;
                }
            }
        }
        Ok(())
    }

    /// Has the graphics card use everything but surfaces.
    fn apply(&self, device: &IDirect3DDevice9Ex) -> Result<()> {
        unsafe {
            for (state, &val) in self.states.iter().enumerate() {
                if let Some(name) = state_name(state) {
                    device.SetRenderState(name, val)?;
                }
            }
            for (i, states) in self.samplers.iter().enumerate() {
                // The last two are for things that the guest cannot choose.
                for (state, &val) in states.iter().enumerate().take(12).skip(1) {
                    device.SetSamplerState(i as u32, D3DSAMPLERSTATETYPE(state as i32), val)?;
                }
            }
            for (i, plane) in self.clip_planes.iter().enumerate() {
                device.SetClipPlane(i as u32, plane.as_ptr())?;
            }
            let count = OTHERS as u32;
            let [integers, more_integers] = &self.integers;
            device.SetVertexShaderConstantI(0, integers.as_ptr().cast(), count)?;
            device.SetPixelShaderConstantI(0, more_integers.as_ptr().cast(), count)?;
            device.SetVertexShaderConstantB(0, self.switches[VERTICES].as_ptr(), count)?;
            device.SetPixelShaderConstantB(0, self.switches[PIXELS].as_ptr(), count)?;
            device.SetViewport(&self.viewport)?;
            device.SetScissorRect(&self.scissor_rect())?;
        }
        for kind in [VERTICES, PIXELS] {
            self.use_shader(device, kind)?;
            set_floats(device, kind, 0, &self.floats[kind])?;
        }
        Ok(())
    }
}

fn set_floats(device: &IDirect3DDevice9Ex, kind: usize, at: u32, values: &[[f32; 4]]) -> Result<()> {
    /// Shaders for pixels have fewer.
    const MOST_FOR_PIXELS: usize = 224;
    let most = if kind == VERTICES { FLOATS } else { MOST_FOR_PIXELS };
    let count = values.len().min(most.saturating_sub(at as usize)) as u32;
    let from = values.as_ptr().cast();
    match kind {
        _ if count == 0 => Ok(()),
        VERTICES => unsafe { device.SetVertexShaderConstantF(at, from, count) },
        _ => unsafe { device.SetPixelShaderConstantF(at, from, count) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// One region with some bytes, which are also shared memory
    pub(super) struct Memory(RefCell<Vec<u8>>);

    const HOMES: [Home; 2] = [Home::Region(1), Home::Shared(2)];

    impl Regions for Memory {
        fn read(&self, home: Home, start: usize, bytes: &mut [u8]) -> bool {
            let all = self.0.borrow();
            let from = all.get(start..start + bytes.len()).filter(|_| HOMES.contains(&home));
            from.is_some_and(|from| {
                bytes.copy_from_slice(from);
                true
            })
        }

        fn write(&self, home: Home, start: usize, bytes: &[u8]) -> bool {
            let mut all = self.0.borrow_mut();
            let to = all.get_mut(start..start + bytes.len()).filter(|_| HOMES.contains(&home));
            to.is_some_and(|to| {
                to.copy_from_slice(bytes);
                true
            })
        }
    }

    impl Memory {
        pub(super) fn new() -> Self {
            Self(RefCell::new(vec![0; 0x10000]))
        }

        fn word(&self, at: usize) -> u32 {
            u32::from_le_bytes(self.0.borrow()[at..at + 4].try_into().unwrap())
        }

        fn set_floats(&self, at: usize, floats: &[f32]) {
            for (i, float) in floats.iter().enumerate() {
                self.0.borrow_mut()[at + i * 4..][..4].copy_from_slice(&float.to_le_bytes());
            }
        }
    }

    const VERTEX_SHADER: [u32; 11] = [
        0xFFFE_0300, 0x0200_001F, 0x8000_0000, 0x900F_0000, 0x0200_001F, 0x8000_0000, 0xE00F_0000,
        0x0200_0001, 0xE00F_0000, 0x90E4_0000, 0xFFFF,
    ];
    /// Paints everything in the color of its first constant
    const PIXEL_SHADER: [u32; 5] = [0xFFFF_0300, 0x0200_0001, 0x800F_0800, 0xA0E4_0000, 0xFFFF];

    #[test]
    fn notices_shaders_that_do_not_end() {
        let is_whole = |shader: &[u32]| instructions(shader).is_some();
        assert!(is_whole(&VERTEX_SHADER) && is_whole(&PIXEL_SHADER));
        assert!(!is_whole(&VERTEX_SHADER[..10]) && !is_whole(&[]) && !is_whole(&[0xFFFF]));
        // A comment that goes on beyond the end, and an end that belongs to a comment
        assert!(!is_whole(&[0xFFFF_0300, 0x7FFF_FFFE, 0xFFFF]));
        assert!(!is_whole(&[0xFFFF_0300, 0x0001_FFFE, 0xFFFF]));
        assert!(is_whole(&[0xFFFF_0300, 0x0001_FFFE, 0xFFFF, 0xFFFF]));
        assert!(!is_whole(&[0xFFFF_0400, 0xFFFF]));
        // An old one, where a number looks like the end
        assert!(is_whole(&[0xFFFF_0101, 81, 0xA00F_0000, 0xFFFF, 0, 0, 0, 0xFFFF]));
    }

    #[test]
    fn takes_shaders_with_hints() {
        // Takes a color, with less precision, and gives it. Hints may only go from operands.
        const HINTS: u32 = 1 << 14;
        let shader = [
            0xFFFF_0200, 0x0001_FFFE, HINTS, 0x0500_0051, 0xA00F_0000, 0x4000, 0x4000, 0x4000,
            0x3F80_4000, 0x0200_0001, 0x800F_0000 | HINTS, 0xA0E4_0000, 0x0200_0001,
            0x800F_0800 | HINTS, 0x80E4_0000 | HINTS, 0xFFFF,
        ];
        let mut plain = shader;
        remove_hints(&mut plain, &instructions(&shader).unwrap());
        let mut expected = shader;
        for at in [10, 13, 14] {
            expected[at] &= !HINTS;
        }
        assert_eq!(plain, expected);
        let mut renderer = Renderer::new().unwrap();
        let memory = Memory::new();
        renderer.run(CONTEXT_DEFINE, &[1], &memory);
        renderer.run(SHADER_DEFINE, &[&[1, 3, 2], &shader[..]].concat(), &memory);
        renderer.run(NOTHING, &[], &memory);
        assert_eq!(renderer.take_complaints(), Vec::<String>::new());
        assert!(renderer.contexts[&1].shaders.contains_key(&(PIXELS, 3)));
    }

    #[test]
    fn translates_states() {
        assert_eq!(state_name(1), Some(D3DRS_ZENABLE));
        assert_eq!(state_name(35), Some(D3DRS_CULLMODE));
        assert_eq!(state_name(47), Some(D3DRS_COLORWRITEENABLE));
        assert_eq!(state_name(56), Some(D3DRS_BLENDFACTOR));
        assert_eq!(state_name(63), Some(D3DRS_SLOPESCALEDEPTHBIAS));
        assert_eq!(state_name(85), Some(D3DRS_MULTISAMPLEANTIALIAS));
        assert_eq!(state_name(96), Some(D3DRS_BLENDOPALPHA));
        assert_eq!((state_name(0), state_name(98), state_name(5000)), (None, None, None));
        assert_eq!(state_value(42, 0.5f32.to_bits()), 128);
        assert_eq!(state_value(42, f32::NAN.to_bits()), 0);
        assert_eq!(state_value(32, 12), 14);
        assert_eq!(sampler_state(8, 6), Some((D3DSAMP_ADDRESSU, 3)));
    }

    const PICTURE: u32 = 5;
    const VERTEX_LIST: u32 = 6;
    const COPY: u32 = 7;
    const DEPTH: u32 = 8;
    const SIZE: usize = 64;

    /// A renderer with a picture, a depth, and a context that draws there. There is none on computers
    /// without a graphics card.
    fn prepared(memory: &Memory) -> Option<Renderer> {
        let mut renderer = Renderer::new().ok()?;
        let size = SIZE as u32;
        for (id, format) in [(PICTURE, 2), (COPY, 1), (DEPTH, 9)] {
            let define = [id, 0, format, 1, 0, 0, 0, 0, 0, size, size, 1];
            renderer.run(SURFACE_DEFINE, &define, memory);
        }
        let define = [VERTEX_LIST, 0, 37, 1, 0, 0, 0, 0, 0, 4096, 1, 1];
        renderer.run(SURFACE_DEFINE, &define, memory);
        renderer.run(CONTEXT_DEFINE, &[3], memory);
        renderer.run(SET_TARGET, &[3, 2, PICTURE, 0, 0], memory);
        renderer.run(SET_TARGET, &[3, 0, DEPTH, 0, 0], memory);
        renderer.run(SET_VIEWPORT, &[3, 0, 0, size, size], memory);
        renderer.run(SET_DEPTH_RANGE, &[3, 0, 1f32.to_bits()], memory);
        renderer.run(SET_RENDER_STATE, &[3, 35, 1], memory); // Both sides can be seen
        for (id, kind, code) in [(1, 1, &VERTEX_SHADER[..]), (2, 2, &PIXEL_SHADER)] {
            let mut define = vec![3, id, kind];
            define.extend(code);
            renderer.run(SHADER_DEFINE, &define, memory);
            renderer.run(SET_SHADER, &[3, kind, id], memory);
        }
        Some(renderer)
    }

    fn transfer(renderer: &mut Renderer, id: u32, direction: u32, part: [u32; 9], memory: &Memory) {
        let line = if id == VERTEX_LIST { 0 } else { SIZE as u32 * 4 };
        let mut args = vec![1, 0, line, id, 0, 0, direction];
        args.extend(part);
        args.extend([12, 0x10000, 0]);
        renderer.run(SURFACE_TRANSFER, &args, memory);
    }

    const ALL: [u32; 9] = [0, 0, 0, SIZE as u32, SIZE as u32, 1, 0, 0, 0];

    fn clear(renderer: &mut Renderer, color: u32, memory: &Memory) {
        renderer.run(CLEAR, &[3, 7, color, 1f32.to_bits(), 0], memory);
    }

    /// Draws the triangle of the first three vertices in green.
    fn draw(renderer: &mut Renderer, memory: &Memory) {
        let green = [0.0f32, 1.0, 0.0, 1.0].map(f32::to_bits);
        let mut constant = vec![3, 0, 2, 0];
        constant.extend(green);
        renderer.run(SET_CONSTANTS, &constant, memory);
        let list = [2, 0, 0, 0, VERTEX_LIST, 0, 12, 0, 0];
        let range = [1, 1, NONE, 0, 0, 0, 0];
        let args: Vec<_> = [3, 1, 1].into_iter().chain(list).chain(range).collect();
        renderer.run(DRAW, &args, memory);
    }

    #[test]
    fn draws_a_triangle_and_counts_its_pixels() {
        let memory = Memory::new();
        let Some(mut renderer) = prepared(&memory) else { return };
        // The lower left half
        memory.set_floats(0, &[-1.0, -1.0, 0.5, -1.0, 1.0, 0.5, 1.0, -1.0, 0.5]);
        let bytes = [0, 0, 0, 36, 1, 1, 0, 0, 0];
        transfer(&mut renderer, VERTEX_LIST, 1, bytes, &memory);
        clear(&mut renderer, 0xFF11_2233, &memory);
        renderer.run(BEGIN_QUERY, &[3, 0], &memory);
        draw(&mut renderer, &memory);
        const ANSWER: usize = 0x8000;
        renderer.run(END_QUERY, &[3, 0, 1, ANSWER as u32], &memory);
        renderer.run(WAIT_FOR_QUERY, &[3, 0, 1, ANSWER as u32], &memory);
        assert_eq!(memory.word(ANSWER + 4), 1);
        let count = memory.word(ANSWER + 8) as usize;
        assert!((SIZE * SIZE * 4 / 10..SIZE * SIZE * 6 / 10).contains(&count), "{count}");
        transfer(&mut renderer, PICTURE, 2, ALL, &memory);
        let pixel = |x: usize, y: usize| memory.word((y * SIZE + x) * 4);
        assert_eq!((pixel(3, SIZE - 4), pixel(SIZE - 4, 3)), (0xFF00_FF00, 0xFF11_2233));
        assert_eq!(renderer.complaints, [""; 0]);
    }

    #[test]
    fn draws_from_shared_memory() {
        let memory = Memory::new();
        let Ok(mut renderer) = Renderer::new() else { return };
        let size = SIZE as u32;
        for (id, kind, size) in [(PICTURE, 2, [size, size, 1]), (VERTEX_LIST, 37, [4096, 1, 1])] {
            let [width, height, depth] = size;
            let define = [id, 0, kind, 1, 0, 0, width, height, depth, 1, 0];
            renderer.run(SHARED_SURFACE_DEFINE_2, &define, &memory);
            renderer.run(SHARED_SURFACE_BIND, &[id, 2], &memory);
        }
        memory.set_floats(0, &[-1.0, -1.0, 0.5, -1.0, 1.0, 0.5, 1.0, -1.0, 0.5]);
        renderer.run(TAKE_IMAGE, &[VERTEX_LIST, 0, 0, 0, 0, 0, 36, 1, 1], &memory);
        renderer.run(SHARED_CONTEXT_DEFINE, &[3], &memory);
        renderer.run(SET_TARGET, &[3, 2, PICTURE, 0, 0], &memory);
        renderer.run(SET_VIEWPORT, &[3, 0, 0, size, size], &memory);
        renderer.run(SET_DEPTH_RANGE, &[3, 0, 1f32.to_bits()], &memory);
        renderer.run(SET_RENDER_STATE, &[3, 35, 1], &memory);
        const SHADERS: usize = 0x4000;
        for (id, kind, code) in [(1, 1, &VERTEX_SHADER[..]), (2, 2, &PIXEL_SHADER)] {
            let bytes: Vec<_> = code.iter().flat_map(|word| word.to_le_bytes()).collect();
            memory.write(Home::Shared(2), SHADERS, &bytes);
            renderer.run(SHARED_SHADER_DEFINE, &[id, kind, bytes.len() as u32], &memory);
            // Chosen before there is anything to choose
            renderer.run(SET_SHADER, &[3, kind, id], &memory);
            renderer.run(SHARED_SHADER_BIND, &[id, 2, SHADERS as u32], &memory);
        }
        renderer.run(CLEAR, &[3, 1, 0xFF11_2233, 0, 0], &memory);
        renderer.run(BEGIN_SHARED_QUERY, &[3, 0], &memory);
        draw(&mut renderer, &memory);
        const ANSWER: usize = 0x8000;
        renderer.run(END_SHARED_QUERY, &[3, 0, 2, ANSWER as u32], &memory);
        renderer.run(WAIT_FOR_SHARED_QUERY, &[3, 0, 2, ANSWER as u32], &memory);
        assert_eq!(memory.word(ANSWER + 4), 1);
        assert!(memory.word(ANSWER + 8) > 1000);
        // With room between the lines
        const LINE: usize = SIZE * 4 + 16;
        renderer.run(SHARED_SURFACE_BIND_LINES, &[PICTURE, 2, LINE as u32], &memory);
        renderer.run(GIVE_IMAGE, &[PICTURE, 0, 0], &memory);
        let pixel = |x: usize, y: usize| memory.word(y * LINE + x * 4);
        assert_eq!((pixel(3, SIZE - 4), pixel(SIZE - 4, 3)), (0xFF00_FF00, 0xFF11_2233));
        // The guest changes a pixel, and only that is taken.
        memory.write(Home::Shared(2), 20 * LINE + 40, &[1, 2, 3, 4, 9]);
        renderer.run(TAKE_IMAGE, &[PICTURE, 0, 0, 10, 20, 0, 1, 1, 1], &memory);
        let shown = renderer.part([PICTURE, 0, 0], [10, 20, 500, 500]).unwrap();
        assert_eq!((shown.left, shown.top, shown.width), (10, 20, SIZE - 10));
        assert_eq!((&shown.pixels[..3], shown.pixels[4] == 9), (&[1, 2, 3][..], false));
        // Memory that is too small
        assert_eq!(renderer.complaints, [""; 0]);
        renderer.run(SHARED_SURFACE_CHANGE, &[PICTURE, 2, 7, 3], &memory);
        assert_eq!(renderer.take_complaints().len(), 1);
        renderer.run(SHARED_SURFACE_CHANGE, &[PICTURE, 2, NONE, 0], &memory); // Has another
        assert_eq!(renderer.homes[&PICTURE], (7, 0));
    }

    #[test]
    fn draws_a_point_without_vertices() {
        let memory = Memory::new();
        let Some(mut renderer) = prepared(&memory) else { return };
        // The position is a constant. Linux also always gives the first texture coordinate.
        let code = [0xFFFE_0300, 0x0200_001F, 0x8000_0000, 0xE00F_0000];
        let rest = [
            [0x0200_001F, 0x8000_0005, 0xE00F_0001],
            [0x0200_0001, 0xE00F_0000, 0xA0E4_0000],
            [0x0200_0001, 0xE00F_0001, 0xA0E4_0001],
        ];
        let rest = rest.into_iter().flatten().chain([0xFFFF]);
        let define: Vec<_> = [3, 9, 1].into_iter().chain(code).chain(rest).collect();
        renderer.run(SHADER_DEFINE, &define, &memory);
        renderer.run(SET_SHADER, &[3, 1, 9], &memory);
        renderer.run(SET_CONSTANTS, &[3, 0, 1, 0, 0, 0, 0, 1f32.to_bits()], &memory);
        renderer.run(SET_CONSTANTS, &[3, 0, 2, 0, 0, 1f32.to_bits(), 0, 1f32.to_bits()], &memory);
        renderer.run(SET_RENDER_STATE, &[3, 19, 8f32.to_bits()], &memory);
        clear(&mut renderer, 0xFF00_0000, &memory);
        renderer.run(DRAW, &[3, 0, 1, 2, 1, NONE, 0, 0, 0, 0], &memory);
        transfer(&mut renderer, PICTURE, 2, ALL, &memory);
        let pixel = |x: usize, y: usize| memory.word((y * SIZE + x) * 4);
        assert_eq!((pixel(SIZE / 2, SIZE / 2), pixel(8, 8)), (0xFF00_FF00, 0xFF00_0000));

        // A shader that shows the position within the point, in the texture coordinate Linux takes
        let code = [0xFFFF_0300, 0x0200_001F, 0x8001_0005, 0x900F_0000];
        let rest = [0x0200_0001, 0x800F_0800, 0x90E4_0000, 0xFFFF];
        let define: Vec<_> = [3, 10, 2].into_iter().chain(code).chain(rest).collect();
        renderer.run(SHADER_DEFINE, &define, &memory);
        renderer.run(SET_SHADER, &[3, 2, 10], &memory);
        renderer.run(SET_RENDER_STATE, &[3, 11, 1], &memory);
        renderer.run(DRAW, &[3, 0, 1, 2, 1, NONE, 0, 0, 0, 0], &memory);
        transfer(&mut renderer, PICTURE, 2, ALL, &memory);
        let color = |x, y| (pixel(x, y) >> 16 & 0xFF, pixel(x, y) >> 8 & 0xFF);
        let ((left, top), (right, bottom)) = (
            color(SIZE / 2 - 3, SIZE / 2 - 3),
            color(SIZE / 2 + 2, SIZE / 2 + 2),
        );
        assert!(left < 80 && top < 80 && right > 170 && bottom > 170);
        assert_eq!(renderer.complaints, [""; 0]);
    }

    #[test]
    fn mixes_drawing_with_copies() {
        let memory = Memory::new();
        let Some(mut renderer) = prepared(&memory) else { return };
        clear(&mut renderer, 0xFF00_00FF, &memory);
        // The guest changes one pixel of what was drawn, and has it copied elsewhere.
        memory.0.borrow_mut()[..4].copy_from_slice(&[1, 2, 3, 255]);
        transfer(&mut renderer, PICTURE, 1, [10, 20, 0, 1, 1, 1, 0, 0, 0], &memory);
        let half = SIZE as u32 / 2;
        let copy = [PICTURE, 0, 0, COPY, 0, 0, 30, 0, 0, half, half, 1, 0, 0, 0];
        renderer.run(SURFACE_COPY, &copy, &memory);
        let size = SIZE as u32;
        let show = [COPY, 0, 0, 0, 0, size, size, 0, 100, 200, 100 + size, 200 + size, 5, 6, 90, 8];
        let shown = renderer.run(SURFACE_TO_SCREEN, &show, &memory).unwrap();
        assert_eq!((shown.left, shown.top, shown.width), (100, 200, SIZE));
        assert_eq!(shown.parts, [[5, 6, SIZE, 8]]);
        let pixel = |x: usize, y: usize| &shown.pixels[(y * SIZE + x) * 4..][..3];
        assert_eq!((pixel(40, 20), pixel(41, 20)), (&[1, 2, 3][..], &[255, 0, 0][..]));
        assert_eq!(renderer.complaints, [""; 0]);
    }

    #[test]
    fn survives_nonsense() {
        let memory = Memory::new();
        let Some(mut renderer) = prepared(&memory) else { return };
        for command in 1040..1140 {
            for args in [&[][..], &[3], &[NONE; 40], &[3; 40], &[1, 0x7FFF_FFFF, 5, 5, 0, 0, 1]] {
                renderer.run(command, args, &memory);
            }
        }
        for part in [[0, 0, 0, NONE, NONE, NONE, NONE, NONE, NONE], [NONE; 9], [63, 63, 0, 5, 5, 5, 0, 0, 0]] {
            for direction in [1, 2] {
                transfer(&mut renderer, PICTURE, direction, part, &memory);
                transfer(&mut renderer, VERTEX_LIST, direction, part, &memory);
            }
        }
        // Drawing from surfaces that are gone
        renderer.run(SURFACE_DESTROY, &[PICTURE], &memory);
        draw(&mut renderer, &memory);
        renderer.run(SURFACE_DESTROY, &[DEPTH], &memory);
        renderer.run(SURFACE_DESTROY, &[VERTEX_LIST], &memory);
        draw(&mut renderer, &memory);
        clear(&mut renderer, 0, &memory);
        assert!(!renderer.take_complaints().is_empty());
    }

    #[test]
    fn tells_what_the_card_can_do() {
        let Ok(record) = abilities() else { return };
        assert_eq!(record[0] as usize, record.len() - 1);
        assert!(record.len() <= 256);
        assert_eq!(&record[1..4], [0x100, 0, 1]);
        let of = |entry: usize| record[2 + entry * 2 + 1];
        assert_ne!(of(33) & 1 << 3, 0); // Usual pixels can be drawn.
        assert_ne!(of(44) & 1 << 6, 0); // There is depth.
    }
}
