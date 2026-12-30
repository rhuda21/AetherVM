//! The commands that set up drawing in a context, and what the graphics card is told of it.

use super::super::{Args, Home, Regions, NONE};
use super::context::*;
use super::device::{Plan, Shape};
use super::format::Format;
use super::query::Choice;
use super::shader::{self, Shader};
use super::state;
use super::surface::{area, Surface};
use super::view::ViewOrder;
use super::{Cuboid, Renderer};
use windows::core::{Interface, Result};
use windows::Win32::Foundation::{E_INVALIDARG, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const MOST_CONTEXTS: usize = 4096;
/// The host takes parts of buffers with constants in steps of this many bytes.
const CONSTANTS_STEP: u32 = 256;
const LARGEST_CONSTANTS: u32 = 64 << 10;

const DEFINE_CONTEXT: u32 = 1143;
const DESTROY_CONTEXT: u32 = 1144;
const BIND_CONTEXT: u32 = 1145;
const GIVE_CONTEXT: u32 = 1146;
const FORGET_CONTEXT: u32 = 1147;
const SET_CONSTANTS: u32 = 1148;
const SET_VIEWS: u32 = 1149;
const SET_SHADER: u32 = 1150;
const SET_SAMPLERS: u32 = 1151;
pub(super) const DRAW: u32 = 1152;
const DRAW_INDEXED: u32 = 1153;
const DRAW_INSTANCES: u32 = 1154;
const DRAW_INDEXED_INSTANCES: u32 = 1155;
pub(super) const DRAW_AUTO: u32 = 1156;
/// A shape that Direct3D 11 does not have
const FAN: u32 = 6;
const SET_LAYOUT: u32 = 1157;
const SET_VERTEX_BUFFERS: u32 = 1158;
const SET_INDEX_BUFFER: u32 = 1159;
const SET_TOPOLOGY: u32 = 1160;
const SET_TARGETS: u32 = 1161;
const SET_BLEND: u32 = 1162;
const SET_DEPTH: u32 = 1163;
const SET_RASTER: u32 = 1164;
const DEFINE_QUERY: u32 = 1165;
const DESTROY_QUERY: u32 = 1166;
const BIND_QUERY: u32 = 1167;
const SET_PLACE_OF_ANSWER: u32 = 1168;
const BEGIN_QUERY: u32 = 1169;
const END_QUERY: u32 = 1170;
const GIVE_ANSWER: u32 = 1171;
const SET_PREDICATE: u32 = 1172;
const SET_STREAMS: u32 = 1173;
const SET_PORTS: u32 = 1174;
const SET_SCISSORS: u32 = 1175;
pub(super) const CLEAR_TARGET: u32 = 1176;
pub(super) const CLEAR_DEPTH: u32 = 1177;
pub(super) const MAKE_LEVELS: u32 = 1181;
const DEFINE_READ_VIEW: u32 = 1185;
const DEFINE_TARGET_VIEW: u32 = 1187;
const DEFINE_DEPTH_VIEW: u32 = 1189;
const DEFINE_LAYOUT: u32 = 1191;
const DESTROY_LAYOUT: u32 = 1192;
const DEFINE_BLEND: u32 = 1193;
const DEFINE_DEPTH: u32 = 1195;
const DEFINE_RASTER: u32 = 1197;
const DEFINE_SAMPLER: u32 = 1199;
const DEFINE_SHADER: u32 = 1201;
const DESTROY_SHADER: u32 = 1202;
const BIND_SHADER: u32 = 1203;
const DEFINE_STREAM_OUTPUT: u32 = 1204;
const DESTROY_STREAM_OUTPUT: u32 = 1205;
const SET_STREAM_OUTPUT: u32 = 1206;
const BIND_TABLE: u32 = 1207;
const GIVE_TABLE: u32 = 1208;
const MOVE_QUERY: u32 = 1212;
const BIND_ALL_QUERIES: u32 = 1213;
const GIVE_ALL_ANSWERS: u32 = 1214;
const FENCE: u32 = 1216;
const BIND_ALL_SHADERS: u32 = 1217;
const HINT: u32 = 1218;
pub(super) const TAKE_BUFFER: u32 = 1219;
const MOVE_CONSTANTS: u32 = 1220;
const MOVE_CONSTANTS_LAST: u32 = 1225;
const BIND_ALL_SHADERS_IF: u32 = 1226;
const GROW_TABLE: u32 = 1237;
const DEFINE_WRITE_VIEW: u32 = 1245;
pub(super) const CLEAR_WRITE_VIEW: u32 = 1247;
pub(super) const CLEAR_WRITE_VIEW_FLOATS: u32 = 1248;
pub(super) const COPY_STRUCTURE_COUNT: u32 = 1249;
const SET_DRAWING_WRITES: u32 = 1250;
pub(super) const DRAW_INDEXED_BY_BUFFER: u32 = 1251;
pub(super) const DRAW_BY_BUFFER: u32 = 1252;
pub(super) const COMPUTE: u32 = 1253;
pub(super) const COMPUTE_BY_BUFFER: u32 = 1254;
const SET_STRUCTURE_COUNT: u32 = 1258;
const COPY_TABLE: u32 = 1265;
const SET_COMPUTING_WRITES: u32 = 1268;
pub(super) const SET_SMALLEST_LEVEL: u32 = 1269;
const DEFINE_DEPTH_VIEW_2: u32 = 1272;
const DEFINE_STREAM_OUTPUT_SHARED: u32 = 1273;
const BIND_STREAM_OUTPUT: u32 = 1275;
const SET_VERTEX_BUFFERS_2: u32 = 1284;
const SET_INDEX_BUFFER_2: u32 = 1285;
const MOVE_VERTEX_BUFFERS: u32 = 1286;
const MOVE_INDEX_BUFFER: u32 = 1287;
const DEFINE_RASTER_2: u32 = 1288;

/// Descriptions whose command is the same as the entry in the table. The command after each forgets
/// it again.
const PLAIN_DESCRIPTIONS: [(u32, Kind); 8] = [
    (DEFINE_READ_VIEW, Kind::ReadView),
    (DEFINE_TARGET_VIEW, Kind::TargetView),
    (DEFINE_DEPTH_VIEW, Kind::DepthView),
    (DEFINE_BLEND, Kind::Blend),
    (DEFINE_DEPTH, Kind::Depth),
    (DEFINE_RASTER, Kind::Raster),
    (DEFINE_SAMPLER, Kind::Sampler),
    (DEFINE_WRITE_VIEW, Kind::WriteView),
];

/// Buffers with a part of the guest's constants, for those that the host cannot use directly
pub type PartsOfConstants = std::collections::HashMap<(usize, usize), (ID3D11Buffer, u32)>;

fn view_order(entry: &[u32]) -> ViewOrder {
    std::array::from_fn(|i| entry[i])
}

/// The buffer that a surface is, or `None` if it is something else.
fn buffer(object: &super::surface::Object) -> Option<ID3D11Buffer> {
    object.resource.cast().ok()
}

impl Renderer {
    /// Everything that describes what another surface was is told again.
    pub(super) fn forget_bindings(&mut self) {
        self.applied = None;
    }

    /// Runs a command about contexts. Returns whether it is one.
    pub(super) fn run_in_context(
        &mut self,
        command: u32,
        args: &Args,
        regions: &dyn Regions,
    ) -> Result<bool> {
        match command {
            DEFINE_CONTEXT => {
                self.forget_queries_of(args.get(0));
                self.forget_bindings();
                if self.contexts.len() < MOST_CONTEXTS {
                    self.contexts.insert(args.get(0), Context::new());
                } else {
                    self.complain("has too many contexts".into());
                }
            }
            DESTROY_CONTEXT => {
                self.forget_queries_of(args.get(0));
                if self.contexts.remove(&args.get(0)).is_some() {
                    self.forget_bindings();
                }
            }
            BIND_CONTEXT => {
                let [id, home, is_valid] = args.take(0);
                self.change(id, |context| context.bind(home, is_valid != 0, regions));
            }
            GIVE_CONTEXT => self.change(args.get(0), |context| context.give(regions)),
            FORGET_CONTEXT | HINT => {}
            BIND_TABLE => {
                let [id, home, table, valid] = args.take(0);
                self.change(id, |context| context.bind_table(table, home, valid, regions));
            }
            GROW_TABLE => {
                let [id, home, table] = args.take(0);
                self.change(id, |context| context.move_table(table, home));
            }
            GIVE_TABLE => {
                let [id, table] = args.take(0);
                self.change(id, |context| context.give_table(table, None, regions));
            }
            COPY_TABLE => {
                let [id, table, home] = args.take(0);
                self.change(id, |context| context.give_table(table, Some(home), regions));
            }
            BIND_SHADER => {
                let [id, shader, home, offset] = args.take(0);
                self.change(id, |context| {
                    let entry = context.entry_mut(Kind::Shader, shader);
                    // Its kind and size stay.
                    entry.map(|entry| (entry[2], entry[3]) = (offset, home)).is_some()
                });
            }
            BIND_ALL_SHADERS => {
                let [id, home] = args.take(0);
                self.change(id, |context| {
                    context.move_shaders(None, home);
                    true
                });
            }
            BIND_ALL_SHADERS_IF => {
                let [id, expected, home] = args.take(0);
                self.change(id, |context| {
                    context.move_shaders(Some(expected), home);
                    true
                });
            }
            FENCE => {
                self.give_answers(true, regions);
                let [low, high, home, offset] = args.take(0);
                let fence = (low as u64 | (high as u64) << 32).to_le_bytes();
                if !regions.write(Home::Shared(home), offset as usize, &fence) {
                    self.complain("found no room for a fence".into());
                }
            }
            TAKE_BUFFER => {
                let [id, x, width] = args.take(0);
                self.exchange((id, 0), Some(([x, 0, 0], [width, 1, 1])), true, regions)?;
            }
            SET_SMALLEST_LEVEL => {
                let Some(surface) = self.surfaces.get_mut(&args.get(0)) else { return Ok(true) };
                let object = surface.object(&self.device)?;
                let level = f32::from_bits(args.get(1));
                unsafe { self.device.context.SetResourceMinLOD(&object.resource, level) };
            }
            CLEAR_TARGET => {
                let color = args.floats(1);
                let Some(view) = self.described(Kind::TargetView, args.get(0)) else {
                    return Ok(true);
                };
                if let Some(surface) = self.surfaces.get_mut(&view[0]) {
                    let view = surface.target_view(&self.device, &view)?;
                    self.if_wanted(|host| unsafe { host.ClearRenderTargetView(&view, &color) });
                }
            }
            CLEAR_DEPTH => {
                // The guest's numbers for this are twice those of the host.
                const BOTH: u32 = (D3D11_CLEAR_DEPTH.0 | D3D11_CLEAR_STENCIL.0) as u32;
                let [flags, id, depth] = args.take(0);
                let (what, stencil) = ((flags & 0xFFFF) >> 1 & BOTH, (flags >> 16) as u8);
                let Some(view) = self.described(Kind::DepthView, id) else { return Ok(true) };
                if let Some(surface) = self.surfaces.get_mut(&view[0]) {
                    let view = surface.depth_view(&self.device, &view)?;
                    let depth = f32::from_bits(depth);
                    self.if_wanted(|host| unsafe {
                        host.ClearDepthStencilView(&view, what, depth, stencil);
                    });
                }
            }
            CLEAR_WRITE_VIEW | CLEAR_WRITE_VIEW_FLOATS => {
                let Some(view) = self.described(Kind::WriteView, args.get(0)) else {
                    return Ok(true);
                };
                if let Some(surface) = self.surfaces.get_mut(&view[0]) {
                    let view = surface.write_view(&self.device, &view, None)?;
                    let (numbers, floats) = (args.take(1), args.floats(1));
                    self.if_wanted(|host| unsafe {
                        match command {
                            CLEAR_WRITE_VIEW => host.ClearUnorderedAccessViewUint(&view, &numbers),
                            _ => host.ClearUnorderedAccessViewFloat(&view, &floats),
                        }
                    });
                }
            }
            COPY_STRUCTURE_COUNT => self.copy_structure_count(args.take(0))?,
            COMPUTE | COMPUTE_BY_BUFFER => self.compute(command, args, regions)?,
            MAKE_LEVELS => {
                if let Some(view) = self.described(Kind::ReadView, args.get(0)) {
                    self.make_levels(&view)?;
                }
            }
            DRAW | DRAW_INDEXED | DRAW_INSTANCES | DRAW_INDEXED_INSTANCES | DRAW_AUTO
            | DRAW_INDEXED_BY_BUFFER | DRAW_BY_BUFFER => {
                self.draw_vertices(command, args, regions)?;
            }
            DEFINE_QUERY..=GIVE_ANSWER | MOVE_QUERY => {
                let Some(context) = self.current else { return Ok(true) };
                self.run_query(command, (context, args.get(0)), args, regions)?;
            }
            BIND_ALL_QUERIES => {
                // Answers still go to the place before.
                self.give_answers(true, regions);
                let [id, home] = args.take(0);
                self.change(id, |context| {
                    context.move_queries(home);
                    true
                });
            }
            GIVE_ALL_ANSWERS => self.give_answers(true, regions),
            _ => return Ok(self.change_drawing(command, args)),
        }
        Ok(true)
    }

    fn run_query(
        &mut self,
        command: u32,
        key: (u32, u32),
        args: &Args,
        regions: &dyn Regions,
    ) -> Result<()> {
        if [BIND_QUERY, SET_PLACE_OF_ANSWER, MOVE_QUERY, GIVE_ANSWER].contains(&command) {
            // Answers still go to the place before.
            self.give_answers(true, regions);
        }
        let Some(context) = self.contexts.get_mut(&key.0) else { return Ok(()) };
        let Some(entry) = context.entry_mut(Kind::Query, key.1) else {
            if command == DEFINE_QUERY {
                let [kind, flags] = args.take(1);
                let entry = [kind & 0xFF, flags, NONE, 0];
                self.change(key.0, |context| context.describe(Kind::Query, key.1, &[&entry]));
            }
            return Ok(());
        };
        let kind = entry[0] & 0xFF;
        match command {
            DEFINE_QUERY => {
                let [kind, flags] = args.take(1);
                entry.copy_from_slice(&[kind & 0xFF, flags, NONE, 0]);
                self.forget_query(key);
            }
            DESTROY_QUERY => {
                context.forget(Kind::Query, key.1);
                self.forget_query(key);
            }
            BIND_QUERY => entry[2] = args.get(1),
            SET_PLACE_OF_ANSWER => entry[3] = args.get(1),
            MOVE_QUERY => entry[2..].copy_from_slice(&args.take::<2>(1)),
            BEGIN_QUERY => self.begin_query(key, kind),
            END_QUERY => self.end_query(key, kind, regions)?,
            _ => {}
        }
        Ok(())
    }

    /// Changes a context, and complains if that fails.
    fn change(&mut self, id: u32, change: impl FnOnce(&mut Context) -> bool) {
        let is_done = self.contexts.get_mut(&id).is_some_and(change);
        if !is_done {
            self.complain(format!("was told something about context {id} that makes no sense"));
        }
    }

    /// Finds what the guest has described in the current context.
    pub(super) fn described(&self, kind: Kind, id: u32) -> Option<ViewOrder> {
        self.contexts.get(&self.current?)?.entry(kind, id).map(view_order)
    }

    /// The surfaces that the current context could draw or compute with
    pub(super) fn used_surfaces(&self) -> Vec<u32> {
        let context = self.current.and_then(|id| self.contexts.get(&id));
        context.map_or(Vec::new(), Context::surfaces)
    }

    /// Runs a command that only changes what the current context knows. Returns whether it is one.
    fn change_drawing(&mut self, command: u32, args: &Args) -> bool {
        let is_about = |entry: &&(u32, Kind)| [entry.0, entry.0 + 1].contains(&command);
        let described = PLAIN_DESCRIPTIONS.iter().find(is_about);
        // Without a context the command is still known.
        let mut nothing = None;
        let context = self.current.and_then(|id| self.contexts.get_mut(&id));
        let context = context.unwrap_or_else(|| nothing.insert(Context::new()));
        let id = args.get(0);
        let rest = args.0.get(1..).unwrap_or(&[]);
        let one = |id: &u32| [*id];
        let after = |first: usize| args.0.get(first..).unwrap_or(&[]).iter().map(one);
        let mut is_fine = true;
        if let Some(&(define, kind)) = described {
            if command != define {
                context.forget(kind, id);
            } else if !context.describe(kind, id, &[rest]) {
                self.complain(format!("cannot keep description {id} of command {command}"));
            }
            return true;
        }
        match command {
            DEFINE_DEPTH_VIEW_2 => is_fine = context.describe(Kind::DepthView, id, &[rest]),
            DEFINE_RASTER_2 => is_fine = context.describe(Kind::Raster, id, &[rest]),
            DEFINE_LAYOUT => {
                // The table also has the number of the layout, and how many parts it has.
                const MOST: usize = 32;
                const PART: usize = 6;
                let count = (rest.len() / PART).min(MOST);
                let parts = [&[id, count as u32], &rest[..count * PART]];
                is_fine = context.describe(Kind::Layout, id, &parts);
            }
            DESTROY_LAYOUT => context.forget(Kind::Layout, id),
            DEFINE_SHADER => {
                // It is not in shared memory yet.
                let entry = [args.get(1), args.get(2), 0, NONE];
                is_fine = context.describe(Kind::Shader, id, &[&entry]);
            }
            DESTROY_SHADER => context.forget(Kind::Shader, id),
            DEFINE_STREAM_OUTPUT => is_fine = context.describe(Kind::StreamOutput, id, &[rest]),
            DEFINE_STREAM_OUTPUT_SHARED => {
                // What goes where is in shared memory, instead of these numbers.
                const PARTS: [u32; 256] = [0; 256];
                let [count, strides, a, b, c, d, shown] = args.take(1);
                let entry = [&[count], &PARTS[..], &[a, b, c, d, shown, strides, NONE, 0, 1]];
                is_fine = context.describe(Kind::StreamOutput, id, &entry);
            }
            BIND_STREAM_OUTPUT => {
                const HOME: usize = 263;
                match context.entry_mut(Kind::StreamOutput, id) {
                    Some(entry) => entry[HOME..HOME + 2].copy_from_slice(&args.take::<2>(1)),
                    None => is_fine = false,
                }
            }
            DESTROY_STREAM_OUTPUT => context.forget(Kind::StreamOutput, id),
            SET_STREAM_OUTPUT => context.set(STREAM_OUTPUT, id, NEW_SHADERS),
            SET_STREAMS => context.set_streams(args.groups(1).map(|[id, start, _]| [id, start])),
            SET_PREDICATE => {
                context.set(PREDICATE, id, 0);
                context.set(PREDICATE + 1, args.get(1), 0);
            }
            SET_LAYOUT => context.set(LAYOUT, id, NEW_LAYOUT),
            SET_TOPOLOGY => context.set(TOPOLOGY, id, NEW_TOPOLOGY),
            SET_VERTEX_BUFFERS => context.set_vertex_buffers(id, args.groups(1)),
            SET_VERTEX_BUFFERS_2 => {
                let buffers = args.groups(1).map(|[id, stride, offset, _]| [id, stride, offset]);
                context.set_vertex_buffers(id, buffers);
            }
            MOVE_VERTEX_BUFFERS => {
                let first = (id as usize).min(VERTEX_BUFFERS.len());
                let ids: Vec<_> = VERTEX_BUFFERS.step_by(3).map(|i| context.get(i)).collect();
                let ids = ids.into_iter().skip(first);
                let buffers = ids.zip(args.groups(1));
                let buffers = buffers.map(|(id, [stride, offset, _])| [id, stride, offset]);
                context.set_vertex_buffers(id, buffers);
            }
            SET_INDEX_BUFFER | SET_INDEX_BUFFER_2 | MOVE_INDEX_BUFFER => {
                let mut next = 0;
                if command != MOVE_INDEX_BUFFER {
                    context.set(INDEX_BUFFER, id, NEW_INDICES);
                    next = 1;
                }
                context.set(INDEX_FORMAT, args.get(next), NEW_INDICES);
                context.set(INDEX_OFFSET, args.get(next + 1), NEW_INDICES);
            }
            SET_TARGETS => context.set_targets(id, after(1)),
            SET_DRAWING_WRITES => context.set_drawing_writes(id, after(1)),
            SET_COMPUTING_WRITES => context.set_computing_writes(id, after(1)),
            SET_STRUCTURE_COUNT => is_fine = context.set_structure_count(id, args.get(1)),
            SET_BLEND => {
                for (i, val) in args.take::<6>(0).into_iter().enumerate() {
                    context.set(BLEND + i, val, NEW_BLEND);
                }
            }
            SET_DEPTH => {
                context.set(DEPTH, id, NEW_DEPTH);
                context.set(STENCIL, args.get(1), NEW_DEPTH);
            }
            SET_RASTER => context.set(RASTER, id, NEW_RASTER),
            SET_PORTS => context.set_ports(args.groups(1).collect::<Vec<_>>().into_iter()),
            SET_SCISSORS => context.set_scissors(args.groups(1).collect::<Vec<_>>().into_iter()),
            SET_CONSTANTS | SET_VIEWS | SET_SHADER | SET_SAMPLERS => {
                // The kind of shader comes second.
                let Some(stage) = stage_of(args.get(1)) else {
                    self.complain(format!("does not know shaders of kind {}", args.get(1)));
                    return true;
                };
                match command {
                    SET_CONSTANTS => context.set_constants(stage, id, args.take(2)),
                    SET_VIEWS => context.set_views(stage, id, after(2)),
                    SET_SAMPLERS => context.set_samplers(stage, id, after(2)),
                    _ => context.set_shader(stage, id),
                }
            }
            MOVE_CONSTANTS..=MOVE_CONSTANTS_LAST => {
                context.move_constants((command - MOVE_CONSTANTS) as usize, id, args.get(1));
            }
            _ => return false,
        }
        if !is_fine {
            self.complain(format!("cannot run command {command} for description {id}"));
        }
        true
    }

    /// Makes the smaller pictures of what a view shows from its largest.
    fn make_levels(&mut self, view: &ViewOrder) -> Result<()> {
        let [id, _, _, first, side, count, side_count] = *view;
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(()) };
        if surface.target(&self.device)?.makes_levels {
            let view = surface.read_view(&self.device, view, None)?;
            unsafe { self.device.context.GenerateMips(&view) };
            return Ok(());
        }
        // The host only does it for surfaces that it can draw into.
        let (levels, sides) = (surface.about.levels as u32, surface.about.sides as u32);
        let last = first.saturating_add(count).min(levels);
        for side in side..side.saturating_add(side_count).min(sides) {
            for level in first.saturating_add(1)..last {
                let of = |level: u32| (id, (side * levels + level) as usize);
                let all = ([0; 3], [NONE; 3]);
                self.stretch(of(level - 1), all, of(level), all, true)?;
            }
        }
        Ok(())
    }

    /// Draws with what is set up.
    fn draw_vertices(&mut self, command: u32, args: &Args, regions: &dyn Regions) -> Result<()> {
        if !self.prepare(false, regions) {
            return Ok(());
        }
        if !self.can_divide() {
            self.complain("cannot divide surfaces, as shaders for it do not fit".into());
            return Ok(());
        }
        let context = self.current.and_then(|id| self.contexts.get(&id));
        match context.map_or(0, |context| context.get(TOPOLOGY)) {
            FAN => return self.draw_fan(command, args),
            // Windows' own renderer stops working at unknown ones.
            topology if state::topology(topology).is_none() => return Ok(()),
            _ => {}
        }
        let [a, b, c, d, e] = args.take(0);
        let numbers = match command {
            DRAW_INDEXED_BY_BUFFER | DRAW_BY_BUFFER => {
                let Some(numbers) = self.numbers(a)? else { return Ok(()) };
                Some(numbers)
            }
            _ => None,
        };
        self.if_wanted(|context| unsafe {
            match command {
                DRAW => context.Draw(a, b),
                DRAW_INDEXED => context.DrawIndexed(a, b, c as i32),
                DRAW_INSTANCES => context.DrawInstanced(a, b, c, d),
                DRAW_INDEXED_INSTANCES => context.DrawIndexedInstanced(a, b, c, d as i32, e),
                DRAW_AUTO => context.DrawAuto(),
                DRAW_BY_BUFFER => context.DrawInstancedIndirect(numbers.as_ref(), b),
                _ => context.DrawIndexedInstancedIndirect(numbers.as_ref(), b),
            }
        });
        Ok(())
    }

    /// Draws triangles that all share their first corner. Direct3D 11 no longer has these, so they
    /// are drawn as single ones.
    fn draw_fan(&mut self, command: u32, args: &Args) -> Result<()> {
        const MOST: u32 = 1 << 22;
        let [count, b, c, d, e] = args.take(0);
        // How often, the first index, what is added to each, and the first instance
        let (times, start, base, first_time) = match command {
            DRAW => (1, 0, b, 0),
            DRAW_INDEXED => (1, b, c, 0),
            DRAW_INSTANCES => (b, 0, c, d),
            DRAW_INDEXED_INSTANCES => (b, c, d, e),
            // The numbers for these are only in the graphics card.
            _ => {
                self.complain("cannot draw fans that it counts itself".into());
                return Ok(());
            }
        };
        if !(3..=MOST).contains(&count) {
            return Ok(());
        }
        let corners = if [DRAW, DRAW_INSTANCES].contains(&command) {
            (0..count).map(Some).collect()
        } else {
            self.indices(start, count)?
        };
        let mut triangles = Vec::with_capacity(count as usize * 3);
        // A mark among the indices starts another.
        for fan in corners.split(Option::is_none) {
            let corners: Vec<_> = fan.iter().flatten().copied().collect();
            let Some((&first, rest)) = corners.split_first() else { continue };
            triangles.extend(rest.windows(2).flat_map(|pair| [pair[0], pair[1], first]));
        }
        if triangles.is_empty() {
            return Ok(());
        }
        let about = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(&triangles[..]) as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
            ..Default::default()
        };
        let from = D3D11_SUBRESOURCE_DATA { pSysMem: triangles.as_ptr().cast(), ..Default::default() };
        let mut made = None;
        unsafe { self.device.device.CreateBuffer(&about, Some(&from), Some(&mut made))? };
        let count = triangles.len() as u32;
        self.if_wanted(|host| unsafe {
            host.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            host.IASetIndexBuffer(made.as_ref(), DXGI_FORMAT_R32_UINT, 0);
            host.DrawIndexedInstanced(count, times, 0, base as i32, first_time);
        });
        if let Some(context) = self.current.and_then(|id| self.contexts.get_mut(&id)) {
            context.changes |= NEW_TOPOLOGY | NEW_INDICES;
        }
        Ok(())
    }

    /// Reads what is in the current buffer for indices, with nothing for marks and what is outside.
    fn indices(&mut self, start: u32, count: u32) -> Result<Vec<Option<u32>>> {
        let context = self.current.and_then(|id| self.contexts.get(&id));
        let Some(context) = context else { return Ok(Vec::new()) };
        let format = Format::of(context.get(INDEX_FORMAT)).map(|format| format.view);
        let size = match format {
            Some(DXGI_FORMAT_R16_UINT) => 2,
            Some(DXGI_FORMAT_R32_UINT) => 4,
            _ => return Ok(Vec::new()),
        };
        let (id, offset) = (context.get(INDEX_BUFFER), context.get(INDEX_OFFSET) as usize);
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(Vec::new()) };
        if surface.about.shape != Shape::Buffer {
            return Ok(Vec::new());
        }
        let first = offset.saturating_add(start as usize * size);
        let end = surface.about.size[0].min(first.saturating_add(count as usize * size));
        if first >= end {
            return Ok(Vec::new());
        }
        let part = Cuboid { start: [first, 0, 0], end: [end, 1, 1] };
        let mut found = Vec::with_capacity(count as usize);
        surface.read(&self.device, 0, &part, |_| {
            |_, _, bytes: &[u8]| {
                found.extend(bytes.chunks_exact(size).map(|bytes| match *bytes {
                    [a, b] => Some(u16::from_le_bytes([a, b])).filter(|&i| i != u16::MAX).map(u32::from),
                    [a, b, c, d] => Some(u32::from_le_bytes([a, b, c, d])).filter(|&i| i != u32::MAX),
                    _ => None,
                }));
                true
            }
        })?;
        Ok(found)
    }

    /// Whether what is set up for dividing surfaces is complete. Drivers may crash if it is not.
    fn can_divide(&self) -> bool {
        const PATCHES: std::ops::RangeInclusive<u32> = 11..=42;
        let context = self.current.and_then(|id| self.contexts.get(&id));
        context.is_none_or(|context| {
            let [hull, domain] = [3, 4].map(|stage| {
                let made = context.shaders.get(&context.shader(stage))?.as_ref()?;
                (made.stage() == stage).then_some(made)
            });
            let topology = context.get(TOPOLOGY);
            match (hull, domain) {
                (Some(hull), Some(domain)) => {
                    let count = topology.wrapping_sub(PATCHES.start() - 1);
                    PATCHES.contains(&topology) && hull.divides_for(domain, count)
                }
                (hull, domain) => hull.is_none() && domain.is_none(),
            }
        })
    }

    /// Finds a buffer with numbers that tell how much to draw or compute.
    fn numbers(&mut self, id: u32) -> Result<Option<ID3D11Buffer>> {
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(None) };
        Ok(Some(buffer(&surface.object(&self.device)?).ok_or(E_INVALIDARG)?))
    }

    /// Runs the shader for computing.
    fn compute(&mut self, command: u32, args: &Args, regions: &dyn Regions) -> Result<()> {
        const MOST: u32 = 65535;
        let [a, b, c] = args.take(0);
        let numbers = if command == COMPUTE_BY_BUFFER { self.numbers(a)? } else { None };
        if command == COMPUTE_BY_BUFFER && numbers.is_none() || !self.prepare(true, regions) {
            return Ok(());
        }
        self.if_wanted(|host| unsafe {
            match command {
                COMPUTE if [a, b, c].iter().all(|&count| count <= MOST) => host.Dispatch(a, b, c),
                COMPUTE => {}
                _ => host.DispatchIndirect(numbers.as_ref(), b),
            }
        });
        self.stop_computing();
        Ok(())
    }

    /// Takes surfaces away from drawing, as the host does not let them be used for both.
    fn start_computing(&self) {
        let host = &self.device.context;
        unsafe {
            host.OMSetRenderTargets(None, None);
            host.SOSetTargets(4, Some([const { None }; 4].as_ptr()), Some([0; 4].as_ptr()));
        }
    }

    /// Takes surfaces away from computing. What the host took from drawing for it is told again.
    fn stop_computing(&mut self) {
        let context = self.current.and_then(|id| self.contexts.get_mut(&id));
        let Some(context) = context else { return };
        context.changes |= NEW_TARGETS | NEW_STREAMS;
        let count = context.writes(COMPUTING_WRITES).len().min(self.device.write_places);
        if count == 0 {
            return;
        }
        context.changes |= NEW_INDICES;
        (0..COMPUTING).for_each(|stage| context.changes |= new_constants(stage));
        let views = vec![None; count];
        let host = &self.device.context;
        unsafe { host.CSSetUnorderedAccessViews(0, count as u32, Some(views.as_ptr()), None) };
    }

    /// Writes into a buffer how many structures shaders have added to another.
    fn copy_structure_count(&mut self, [id, to, offset]: [u32; 3]) -> Result<()> {
        let Some(view) = self.described(Kind::WriteView, id) else { return Ok(()) };
        let Some(surface) = self.surfaces.get_mut(&view[0]) else { return Ok(()) };
        let view = surface.write_view(&self.device, &view, None)?;
        let Some(surface) = self.surfaces.get_mut(&to) else { return Ok(()) };
        let fits = offset as usize + 4 <= surface.about.size[0];
        let to = buffer(&surface.target(&self.device)?).filter(|_| fits).ok_or(E_INVALIDARG)?;
        unsafe { self.device.context.CopyStructureCount(&to, offset, &view) };
        Ok(())
    }

    /// Draws or clears, unless the current context wants that to depend on something else.
    fn if_wanted(&mut self, draw: impl FnOnce(&ID3D11DeviceContext1)) {
        let choice = self.choice();
        let host = &self.device.context;
        match &choice {
            Choice::Skip => {}
            Choice::Draw => draw(host),
            Choice::Ask(predicate, unwanted) => {
                unsafe { host.SetPredication(predicate, *unwanted) };
                draw(host);
                // Copies must not depend on it.
                unsafe { host.SetPredication(None, false) };
            }
        }
    }

    fn choice(&mut self) -> Choice {
        let Some(id) = self.current else { return Choice::Draw };
        let Some(context) = self.contexts.remove(&id) else { return Choice::Draw };
        let choice = match context.get(PREDICATE) {
            NONE => Choice::Draw,
            _ => self.choose(&context, id),
        };
        self.contexts.insert(id, context);
        choice
    }

    /// Tells the graphics card what has changed in the current context for drawing or computing.
    /// Returns whether there is one.
    fn prepare(&mut self, is_computing: bool, regions: &dyn Regions) -> bool {
        let Some(id) = self.current else { return false };
        // Out of the way, as this needs the surfaces as well
        let Some(mut context) = self.contexts.remove(&id) else { return false };
        if self.applied != Some(id) {
            context.changes = EVERYTHING;
        }
        let changes = std::mem::take(&mut context.changes);
        self.applied = Some(id);
        self.apply(&mut context, changes, is_computing, regions);
        self.contexts.insert(id, context);
        self.count_for(id);
        true
    }

    /// Gives what was made, or complains.
    fn take<T>(&mut self, what: &str, made: Result<T>) -> Option<T> {
        made.map_err(|e| self.complain(format!("cannot use {what}: {e}"))).ok()
    }

    /// Finds the surface for an entry of a table, and what the entry says.
    fn viewed(&mut self, context: &Context, kind: Kind, id: u32) -> Option<(ViewOrder, &mut Surface)> {
        let order = view_order(context.entry(kind, id)?);
        Some((order, self.surfaces.get_mut(&order[0])?))
    }

    fn apply(
        &mut self,
        context: &mut Context,
        mut changes: u32,
        is_computing: bool,
        regions: &dyn Regions,
    ) {
        if changes & NEW_SHADERS != 0 {
            changes |= self.apply_shaders(context, regions) & !NEW_SHADERS;
        }
        // The rest is told when it is needed.
        let of_computing =
            new_views(COMPUTING) | new_samplers(COMPUTING) | new_constants(COMPUTING);
        let stages = if is_computing {
            self.start_computing();
            context.changes |= changes & !of_computing & !NEW_SHADERS;
            // Drawing may have taken surfaces away.
            changes = changes & of_computing | new_views(COMPUTING) | new_constants(COMPUTING);
            COMPUTING..STAGE_COUNT
        } else {
            context.changes |= changes & of_computing;
            changes &= !of_computing;
            0..COMPUTING
        };
        let has = |change: u32| changes & change != 0;
        let host = self.device.context.clone();
        let device = std::rc::Rc::clone(&self.device);
        if has(NEW_TARGETS) {
            // The host takes away what shaders still read there, so that is told again.
            let mut colors = [const { None }; TARGETS.end - TARGETS.start];
            for (color, i) in colors.iter_mut().zip(TARGETS) {
                let found = self.viewed(context, Kind::TargetView, context.get(i));
                let made = found.map(|(order, surface)| surface.target_view(&device, &order));
                *color = made.and_then(|made| self.take("a surface to draw into", made));
            }
            let found = self.viewed(context, Kind::DepthView, context.get(DEPTH_VIEW));
            let made = found.map(|(order, surface)| surface.depth_view(&device, &order));
            let depth = made.and_then(|made| self.take("a surface for depths", made));
            let first = context.get(FIRST_WRITE).min(device.write_places as u32);
            let (writes, counts) = self.write_views(context, DRAWING_WRITES, first);
            if writes.is_empty() {
                // This also takes away those before.
                unsafe { host.OMSetRenderTargets(Some(&colors), depth.as_ref()) };
            } else {
                let colors = &colors[..colors.len().min(first as usize)];
                unsafe {
                    host.OMSetRenderTargetsAndUnorderedAccessViews(
                        Some(colors),
                        depth.as_ref(),
                        first,
                        writes.len() as u32,
                        Some(writes.as_ptr()),
                        Some(counts.as_ptr()),
                    );
                }
            }
        }
        if has(NEW_PORTS) {
            let ports: Vec<_> = context.ports().map(port).collect();
            unsafe { host.RSSetViewports(Some(&ports)) };
        }
        if has(NEW_SCISSORS) {
            let rect = |[left, top, right, bottom]: [i32; 4]| RECT { left, top, right, bottom };
            let scissors: Vec<_> = context.scissors().map(rect).collect();
            unsafe { host.RSSetScissorRects(Some(&scissors)) };
        }
        if has(NEW_BLEND) {
            let entry = context.entry(Kind::Blend, context.get(BLEND));
            let made = entry.map(|entry| self.states.blend(&device, entry));
            let state = made.and_then(|made| self.take("a way to blend", made));
            let (factor, mask) = (context.floats(BLEND_FACTOR), context.get(SAMPLE_MASK));
            unsafe { host.OMSetBlendState(state.as_ref(), Some(&factor), mask) };
        }
        if has(NEW_DEPTH) {
            let entry = context.entry(Kind::Depth, context.get(DEPTH));
            let made = entry.map(|entry| self.states.depth(&device, entry));
            let state = made.and_then(|made| self.take("a test of depths", made));
            unsafe { host.OMSetDepthStencilState(state.as_ref(), context.get(STENCIL)) };
        }
        if has(NEW_RASTER | NEW_TARGETS) {
            // Samples can only be forced where no depths are.
            const FORCED: usize = 7;
            let entry = context.entry(Kind::Raster, context.get(RASTER));
            let has_depths = context.get(DEPTH_VIEW) != NONE;
            let kept = if has_depths { FORCED } else { FORCED + 1 };
            let made = entry.map(|entry| self.states.raster(&device, &entry[..kept]));
            let state = made.and_then(|made| self.take("a way to fill", made));
            unsafe { host.RSSetState(state.as_ref()) };
        }
        if has(NEW_TOPOLOGY) {
            let topology = state::topology(context.get(TOPOLOGY));
            let topology = topology.unwrap_or(D3D_PRIMITIVE_TOPOLOGY_UNDEFINED);
            unsafe { host.IASetPrimitiveTopology(topology) };
        }
        if has(NEW_LAYOUT) {
            let layout = self.layout(context);
            unsafe { host.IASetInputLayout(layout.as_ref()) };
        }
        if has(NEW_STREAMS) {
            self.apply_streams(context);
        }
        // The host takes buffers away that it writes into.
        if has(NEW_VERTICES | NEW_STREAMS) {
            self.apply_vertex_buffers(context);
        }
        if has(NEW_INDICES) {
            let format = Format::of(context.get(INDEX_FORMAT)).map(|format| format.view);
            let known = [DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32_UINT];
            let format = format.filter(|format| known.contains(format));
            let buffer = self.buffer_of(context.get(INDEX_BUFFER), D3D11_BIND_INDEX_BUFFER);
            let buffer = buffer.filter(|_| format.is_some());
            let format = format.unwrap_or(DXGI_FORMAT_R16_UINT);
            unsafe { host.IASetIndexBuffer(buffer.as_ref(), format, context.get(INDEX_OFFSET)) };
        }
        if is_computing {
            let (writes, counts) = self.write_views(context, COMPUTING_WRITES, 0);
            let (count, counts) = (writes.len() as u32, Some(counts.as_ptr()));
            if count > 0 {
                let writes = Some(writes.as_ptr());
                unsafe { host.CSSetUnorderedAccessViews(0, count, writes, counts) };
            }
        }
        for stage in stages {
            if has(new_views(stage) | NEW_TARGETS) {
                self.apply_views(context, stage);
            }
            if has(new_samplers(stage)) {
                let mut samplers = [const { None }; 16];
                for (sampler, &id) in samplers.iter_mut().zip(context.samplers(stage)) {
                    let entry = context.entry(Kind::Sampler, id);
                    let made = entry.map(|entry| self.states.sampler(&device, entry));
                    *sampler = made.and_then(|made| self.take("a way to read textures", made));
                }
                let samplers = Some(&samplers[..]);
                unsafe {
                    match stage {
                        0 => host.VSSetSamplers(0, samplers),
                        1 => host.PSSetSamplers(0, samplers),
                        2 => host.GSSetSamplers(0, samplers),
                        3 => host.HSSetSamplers(0, samplers),
                        4 => host.DSSetSamplers(0, samplers),
                        _ => host.CSSetSamplers(0, samplers),
                    }
                }
            }
            if has(new_constants(stage)) && self.apply_constants(context, stage) {
                // Copies must be made again, as the guest may change the constants.
                context.changes |= new_constants(stage);
            }
        }
    }

    /// Gives what shaders write into from the first place on, and how many structures are there, if
    /// that has changed.
    fn write_views(
        &mut self,
        context: &mut Context,
        place: std::ops::Range<usize>,
        first: u32,
    ) -> (Vec<Option<ID3D11UnorderedAccessView>>, Vec<u32>) {
        const SAME: u32 = u32::MAX;
        let device = std::rc::Rc::clone(&self.device);
        let list = (place == COMPUTING_WRITES) as usize;
        let ids = context.writes(place).to_vec();
        let (mut views, mut counts) = (Vec::new(), Vec::new());
        for (slot, id) in (first..device.write_places as u32).zip(ids) {
            let wanted = self.wanted_writes[list].iter().find(|wanted| wanted.0 == slot);
            let wanted = wanted.map(|wanted| wanted.1);
            let found = self.viewed(context, Kind::WriteView, id);
            let made = found.map(|(order, surface)| surface.write_view(&device, &order, wanted));
            let view = made.and_then(|made| self.take("a surface to write into", made));
            let count = view.as_ref().and_then(|_| context.structure_counts.remove(&id));
            views.push(view);
            counts.push(count.unwrap_or(SAME));
        }
        (views, counts)
    }

    /// Tells the host which shaders to use. Returns what else must be told then.
    fn apply_shaders(&mut self, context: &mut Context, regions: &dyn Regions) -> u32 {
        let mut changes = 0;
        let mut writes = <[Vec<_>; 2]>::default();
        let shaders: [_; STAGE_COUNT] = std::array::from_fn(|stage| {
            let shader = self.shader(context, stage, regions);
            let wanted = shader.as_ref().map_or(&[][..], |shader| &shader.views);
            if self.wanted_views[stage] != wanted {
                self.wanted_views[stage] = wanted.to_vec();
                changes |= new_views(stage);
            }
            if let Some(shader) = &shader {
                writes[(stage == COMPUTING) as usize].extend(&shader.writes);
            }
            shader
        });
        if self.wanted_writes != writes {
            self.wanted_writes = writes;
            changes |= NEW_TARGETS;
        }
        // Without one for geometry, that before it can write into streams.
        let last = [2, 4, 0].into_iter().find_map(|stage| Some((stage, shaders[stage].as_ref()?)));
        let geometry = match last {
            Some((stage, shader)) if context.get(STREAM_OUTPUT) != NONE => {
                self.stream_shader(context, stage, shader, regions)
            }
            _ => None,
        };
        let plain = shaders[2].as_ref().and_then(|shader| shader.object.cast().ok());
        let geometry = geometry.or(plain);
        let host = &self.device.context;
        fn object<T: Interface>(shader: &Option<std::rc::Rc<Shader>>) -> Option<T> {
            shader.as_ref().and_then(|shader| shader.object.cast().ok())
        }
        let (vertices, pixels) = (object(&shaders[0]), object(&shaders[1]));
        let (hull, domain, computing) =
            (object(&shaders[3]), object(&shaders[4]), object(&shaders[COMPUTING]));
        unsafe {
            host.VSSetShader::<Option<&ID3D11VertexShader>>(vertices.as_ref(), None);
            host.PSSetShader::<Option<&ID3D11PixelShader>>(pixels.as_ref(), None);
            host.GSSetShader::<Option<&ID3D11GeometryShader>>(geometry.as_ref(), None);
            host.HSSetShader::<Option<&ID3D11HullShader>>(hull.as_ref(), None);
            host.DSSetShader::<Option<&ID3D11DomainShader>>(domain.as_ref(), None);
            host.CSSetShader::<Option<&ID3D11ComputeShader>>(computing.as_ref(), None);
        }
        changes
    }

    /// Gives the shader that is set for a stage. It is read when it is first needed.
    fn shader(
        &mut self,
        context: &mut Context,
        stage: usize,
        regions: &dyn Regions,
    ) -> Option<std::rc::Rc<Shader>> {
        let id = context.shader(stage);
        if let Some(made) = context.shaders.get(&id) {
            return made.clone().filter(|shader| shader.stage() == stage);
        }
        let entry = context.entry(Kind::Shader, id)?;
        let [_, size, start, home] = [entry[0], entry[1], entry[2], entry[3]];
        let count = size.min(shader::LARGEST) as usize / 4;
        let words = read_words(regions, home, start as usize, count);
        let made = words.ok_or(E_INVALIDARG.into()).and_then(|words| {
            Shader::new(&self.device, &words)
        });
        let made = self.take(&format!("shader {id}"), made).map(std::rc::Rc::new);
        context.shaders.insert(id, made.clone());
        made.filter(|shader| shader.stage() == stage)
    }

    /// Gives a shader for geometry that also writes into streams.
    fn stream_shader(
        &mut self,
        context: &mut Context,
        stage: usize,
        shader: &Shader,
        regions: &dyn Regions,
    ) -> Option<ID3D11GeometryShader> {
        const MOST: usize = 512;
        // Where things are in the table
        const STRIDES: usize = 257;
        const SHOWN: usize = 261;
        const HOME: usize = 263;
        const HAS_HOME: usize = 265;
        let id = context.get(STREAM_OUTPUT);
        let key = (id, context.shader(stage));
        if let Some(made) = context.stream_shaders.get(&key) {
            return made.clone();
        }
        let entry = context.entry(Kind::StreamOutput, id)?;
        let count = (entry[0] as usize).min(MOST);
        let parts = if entry[HAS_HOME] & 0xFF != 0 {
            read_words(regions, entry[HOME], entry[HOME + 1] as usize, count * 4)
        } else {
            entry[1..STRIDES].get(..count * 4).map(|parts| parts.to_vec())
        };
        let made = parts.ok_or(E_INVALIDARG.into()).and_then(|parts| {
            let parts: Vec<[u32; 4]> =
                parts.chunks_exact(4).map(|part| std::array::from_fn(|i| part[i])).collect();
            let last = parts.iter().map(|part| part[0] as usize).max().unwrap_or(0);
            let strides = entry[STRIDES..SHOWN].get(..=last).ok_or(E_INVALIDARG)?;
            shader.with_streams(&self.device, &parts, strides, entry[SHOWN])
        });
        let made = self.take(&format!("stream output {id}"), made);
        context.stream_shaders.insert(key, made.clone());
        made
    }

    fn apply_streams(&mut self, context: &mut Context) {
        let mut buffers = [const { None }; STREAMS.end - STREAMS.start];
        for (buffer, at) in buffers.iter_mut().zip(STREAMS) {
            let id = context.get(at);
            *buffer = self.buffer_of(id, D3D11_BIND_STREAM_OUTPUT);
            if let Some(surface) = self.surfaces.get_mut(&id).filter(|_| buffer.is_some()) {
                // What is known of its contents is wrong from now on.
                _ = surface.target(&self.device);
            }
        }
        let starts = std::mem::replace(&mut context.stream_starts, [GO_ON; 4]);
        let (count, starts) = (buffers.len() as u32, Some(starts.as_ptr()));
        unsafe { self.device.context.SOSetTargets(count, Some(buffers.as_ptr()), starts) };
    }

    fn layout(&mut self, context: &mut Context) -> Option<ID3D11InputLayout> {
        let id = context.get(LAYOUT);
        if let Some(made) = context.layouts.get(&id) {
            return made.clone();
        }
        let made = shader::layout(&self.device, context.entry(Kind::Layout, id)?);
        let made = self.take(&format!("layout {id} of vertices"), made);
        context.layouts.insert(id, made.clone());
        made
    }

    /// Finds a buffer that can be used in a way.
    fn buffer_of(&mut self, id: u32, bind: D3D11_BIND_FLAG) -> Option<ID3D11Buffer> {
        let made = self.surfaces.get_mut(&id)?.object(&self.device);
        let object = self.take("a buffer", made)?;
        if object.binds & bind.0 as u32 == 0 {
            self.complain(format!("cannot use surface {id} as a buffer of kind {:#x}", bind.0));
            return None;
        }
        buffer(&object)
    }

    fn apply_vertex_buffers(&mut self, context: &Context) {
        const COUNT: usize = VERTEX_BUFFERS.end / 3;
        let mut buffers = [const { None }; COUNT];
        let (mut strides, mut offsets) = ([0; COUNT], [0; COUNT]);
        for (i, at) in VERTEX_BUFFERS.step_by(3).enumerate() {
            buffers[i] = self.buffer_of(context.get(at), D3D11_BIND_VERTEX_BUFFER);
            (strides[i], offsets[i]) = (context.get(at + 1), context.get(at + 2));
        }
        let (strides, offsets) = (Some(strides.as_ptr()), Some(offsets.as_ptr()));
        let (host, buffers) = (&self.device.context, Some(buffers.as_ptr()));
        unsafe { host.IASetVertexBuffers(0, COUNT as u32, buffers, strides, offsets) };
    }

    fn apply_views(&mut self, context: &Context, stage: usize) {
        let ids = context.views(stage);
        let count = ids.iter().rposition(|&id| id != NONE).map_or(0, |last| last + 1);
        // Those that were there before must go.
        let before = std::mem::replace(&mut self.view_counts[stage], count);
        let mut views = vec![None; count.max(before)];
        let device = std::rc::Rc::clone(&self.device);
        for (slot, (view, &id)) in (0..).zip(views.iter_mut().zip(ids)) {
            let wanted = self.wanted_views[stage].iter().find(|wanted| wanted.0 == slot);
            let wanted = wanted.map(|wanted| wanted.1);
            let found = self.viewed(context, Kind::ReadView, id);
            let made = found.map(|(order, surface)| surface.read_view(&device, &order, wanted));
            *view = made.and_then(|made| self.take("a surface to read from", made));
        }
        if views.is_empty() {
            return;
        }
        let (host, views) = (&device.context, Some(&views[..]));
        unsafe {
            match stage {
                0 => host.VSSetShaderResources(0, views),
                1 => host.PSSetShaderResources(0, views),
                2 => host.GSSetShaderResources(0, views),
                3 => host.HSSetShaderResources(0, views),
                4 => host.DSSetShaderResources(0, views),
                _ => host.CSSetShaderResources(0, views),
            }
        }
    }

    /// Returns whether some of the constants had to be copied.
    fn apply_constants(&mut self, context: &Context, stage: usize) -> bool {
        const COUNT: usize = 14; // The guest has two more, but only for itself.
        let mut buffers = [const { None }; COUNT];
        let (mut firsts, mut counts) = ([0; COUNT], [CONSTANTS_STEP / 16; COUNT]);
        let mut has_copied = false;
        for (slot, [id, offset, size]) in context.constants(stage).take(COUNT).enumerate() {
            let size = size.min(LARGEST_CONSTANTS);
            let Some(surface) = self.surfaces.get_mut(&id).filter(|_| size > 0) else { continue };
            let length = surface.about.size[0] as u32;
            if surface.about.shape != Shape::Buffer || offset >= length {
                self.complain(format!("cannot take constants from surface {id} at {offset}"));
                continue;
            }
            let made = surface.object(&self.device);
            let Some(object) = self.take("a buffer with constants", made) else { continue };
            let is_direct = object.binds & D3D11_BIND_CONSTANT_BUFFER.0 as u32 != 0
                && offset % CONSTANTS_STEP == 0
                && self.device.moves_constants;
            counts[slot] = size.next_multiple_of(CONSTANTS_STEP) / 16;
            if is_direct {
                (buffers[slot], firsts[slot]) = (buffer(&object), offset / 16);
                continue;
            }
            has_copied = true;
            let end = offset.saturating_add(size).min(length);
            let made = self.part_of_constants((stage, slot), size);
            let Some(part) = self.take("a part of a buffer", made) else { continue };
            let (from, to) = (offset as usize, end as usize);
            let place = area(&Cuboid { start: [from, 0, 0], end: [to, 1, 1] });
            let host = &self.device.context;
            let from = &object.resource;
            unsafe { host.CopySubresourceRegion(&part, 0, 0, 0, 0, from, 0, Some(&place)) };
            buffers[slot] = Some(part);
        }
        let (host, count) = (&self.device.context, COUNT as u32);
        let buffers = Some(buffers.as_ptr());
        let (firsts, counts) = (Some(firsts.as_ptr()), Some(counts.as_ptr()));
        unsafe {
            match stage {
                0 => host.VSSetConstantBuffers1(0, count, buffers, firsts, counts),
                1 => host.PSSetConstantBuffers1(0, count, buffers, firsts, counts),
                2 => host.GSSetConstantBuffers1(0, count, buffers, firsts, counts),
                3 => host.HSSetConstantBuffers1(0, count, buffers, firsts, counts),
                4 => host.DSSetConstantBuffers1(0, count, buffers, firsts, counts),
                _ => host.CSSetConstantBuffers1(0, count, buffers, firsts, counts),
            }
        }
        has_copied
    }

    /// Gives the buffer for the copied constants of a slot, with at least that many bytes.
    fn part_of_constants(&mut self, slot: (usize, usize), size: u32) -> Result<ID3D11Buffer> {
        if let Some((buffer, _)) = self.parts.get(&slot).filter(|part| part.1 >= size) {
            return Ok(buffer.clone());
        }
        let size = size.next_power_of_two().max(CONSTANTS_STEP);
        let made = self.device.make(&Plan {
            shape: Shape::Buffer,
            format: DXGI_FORMAT_UNKNOWN,
            size: [size, 1, 1],
            levels: 1,
            sides: 1,
            samples: 1,
            usage: D3D11_USAGE_DEFAULT,
            binds: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            access: 0,
            misc: 0,
            stride: 0,
        })?;
        let buffer: ID3D11Buffer = made.cast()?;
        self.parts.insert(slot, (buffer.clone(), size));
        Ok(buffer)
    }
}

fn port([x, y, width, height, near, far]: [f32; 6]) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT {
        TopLeftX: x,
        TopLeftY: y,
        Width: width,
        Height: height,
        MinDepth: near,
        MaxDepth: far,
    }
}
