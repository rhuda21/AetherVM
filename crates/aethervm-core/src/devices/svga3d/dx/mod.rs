//! The renderer for DirectX 10 and 11, on Direct3D 11. So far it keeps textures and buffers, and
//! copies between them, the guest's memory and the screen, and knows what programs have set up for
//! drawing and computing.

mod binding;
mod blit;
mod both;
mod context;
mod device;
mod format;
mod query;
mod screen;
mod shader;
mod state;
mod surface;
mod view;

pub use both::Both;
pub use device::abilities;

use super::surface::Cuboid;
pub use screen::CardScreen;
use super::{Args, Engine, Home, Place, Regions, Shown, MOST_SURFACES, NONE};
use binding::PartsOfConstants;
use blit::Blitter;
use context::{Context, STAGE_COUNT};
use device::{Device, Purpose, Shape};
use format::Format;
use state::States;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use surface::{area, Order, Surface};
use windows::core::Result;
use windows::Win32::Foundation::E_NOTIMPL;

/// In bytes, for all surfaces together
const MOST_MEMORY: usize = 2 << 30;

// Commands that are only here
const MAP_FIRST: u32 = 1120;
const MAP_LAST: u32 = 1123;
/// Tells more about a shader with interchangeable parts, which are not supported
const BIND_SHADER_PARTS: u32 = 1277;
const COPY_WITHIN: u32 = 1238;
const DEFINE_3: u32 = 1239;
const DEFINE_4: u32 = 1267;
const COPY_WHOLE: u32 = 1244;
const FILL_WITH_ZEROS: u32 = 1255;
/// Windows' driver sends it for new surfaces
const FILL_WITH_ZEROS_2: u32 = 1256;
const COPY_PART: u32 = 1178;
const COPY_ALL: u32 = 1179;
const SHOW_STRETCHED: u32 = 1180;
const TAKE_SUB: u32 = 1182;
const GIVE_SUB: u32 = 1183;
const FORGET_SUB: u32 = 1184;
const COPY_BUFFER: u32 = 1209;
const FROM_BUFFER: u32 = 1210;
const FROM_BUFFER_IF: u32 = 1215;
const TO_BUFFER: u32 = 1257;
const COPY_AND_GIVE: u32 = 1211;
const RESOLVE: u32 = 1240;
const RESOLVE_IF: u32 = 1241;
const CONVERT_PART: u32 = 1242;
const CONVERT_ALL: u32 = 1243;
const STAGING_COPY_IF: u32 = 1281;
const STAGING_COPY: u32 = 1282;
const STAGING_COPY_PART: u32 = 1283;
const STAGING_COPY_BUFFER: u32 = 1291;

/// A surface and the number of its picture, counting all levels of the first side first
type Sub = (u32, usize);

pub struct Renderer {
    device: Rc<Device>,
    blitter: Option<Blitter>,
    surfaces: HashMap<u32, Surface>,
    /// The shared memory that surfaces belong to, with the bytes for each line of the largest
    /// picture, or 0 if there is no room between lines
    homes: HashMap<u32, (u32, usize)>,
    memory: usize,
    contexts: HashMap<u32, Context>,
    /// The one that commands are for
    current: Option<u32>,
    /// The one that the graphics card was told about, unless something has come in between
    applied: Option<u32>,
    states: States,
    parts: PartsOfConstants,
    /// How many surfaces the shaders of each kind can read now
    view_counts: [usize; STAGE_COUNT],
    /// The kinds of textures that they want in which places
    wanted_views: [Vec<(u32, u32)>; STAGE_COUNT],
    /// The same for what they write into, for drawing and for computing
    wanted_writes: [Vec<(u32, u32)>; 2],
    /// What a window shows, if there is one that can
    screen: Option<screen::Screen>,
    queries: HashMap<query::Key, query::Query>,
    /// Those that count now, and those with an end but no answer yet
    active: Vec<query::Key>,
    waiting: Vec<query::Key>,
    /// How often the host's clock ticks each second
    frequency: Option<u64>,
    unknown: HashSet<u32>,
    complaints: Vec<String>,
}

/// Only one thread uses it at a time, which is all that Direct3D wants.
unsafe impl Send for Renderer {}

impl Engine for Renderer {
    fn run(&mut self, command: u32, args: &[u32], regions: &dyn Regions) -> Option<Shown> {
        if let Err(e) = self.run_command(command, &Args(args), regions) {
            self.complain(format!("could not run 3D command {command}: {e}"));
        }
        None
    }

    fn part(&mut self, from: Place, [x, y, width, height]: [u32; 4]) -> Option<Shown> {
        let index = self.find(from)?;
        let size = self.surfaces[&from[0]].about.size_of(index);
        let part = Cuboid::within(size, [x, y, 0], [width, height, 1])?;
        let pixels = self.pixels((from[0], index), &part);
        let pixels = pixels.map_err(|e| self.complain(format!("could not show a surface: {e}")));
        let [width, height, _] = part.size();
        let ([left, top, _], parts) = (part.start, vec![[0, 0, width, height]]);
        let (left, top) = (left as i64, top as i64);
        Some(Shown { left, top, width, pixels: pixels.ok()?, parts })
    }

    fn make_screen(&mut self) -> Option<CardScreen> {
        self.offer_screen().ok()
    }

    fn update_screen(
        &mut self,
        size: (u32, u32),
        from: Place,
        [x, y, width, height]: [u32; 4],
    ) -> bool {
        let Some(index) = self.find(from) else { return self.screen.is_some() };
        let from = (from[0], index);
        let Some(part) = self.part_of(from, ([x, y, 0], [width, height, 1])) else {
            return self.screen.is_some();
        };
        self.change_screen(size, from, &part).unwrap_or_else(|e| {
            self.complain(format!("could not put a surface on the screen: {e}"));
            false
        })
    }

    fn present(&mut self) {
        self.show_screen();
    }

    fn answer(&mut self, _: bool, regions: &dyn Regions) {
        if !self.waiting.is_empty() {
            self.give_answers(false, regions);
        }
    }

    fn finish_answers(&mut self, regions: &dyn Regions) {
        if !self.waiting.is_empty() {
            self.give_answers(true, regions);
        }
    }

    fn choose_context(&mut self, id: Option<u32>) {
        self.current = id;
    }

    fn take_complaints(&mut self) -> Vec<String> {
        std::mem::take(&mut self.complaints)
    }
}

impl Renderer {
    pub fn new() -> Result<Self> {
        Ok(Self {
            device: Rc::new(Device::new()?),
            blitter: None,
            surfaces: HashMap::new(),
            homes: HashMap::new(),
            memory: 0,
            contexts: HashMap::new(),
            current: None,
            applied: None,
            states: States::default(),
            parts: PartsOfConstants::new(),
            view_counts: [0; STAGE_COUNT],
            wanted_views: Default::default(),
            wanted_writes: Default::default(),
            screen: None,
            queries: HashMap::new(),
            active: Vec::new(),
            waiting: Vec::new(),
            frequency: None,
            unknown: HashSet::new(),
            complaints: Vec::new(),
        })
    }

    fn complain(&mut self, text: String) {
        const MOST: usize = 16;
        if self.complaints.len() < MOST {
            self.complaints.push(text);
        }
    }

    fn run_command(&mut self, command: u32, args: &Args, regions: &dyn Regions) -> Result<()> {
        // The last byte of a number tells whether the guest wants the result in its memory.
        let gives = |i: usize| args.get(i) & 0xFF != 0;
        match command {
            super::SHARED_SURFACE_DEFINE
            | super::SHARED_SURFACE_DEFINE_2
            | DEFINE_3
            | DEFINE_4 => self.define(command, args),
            super::SURFACE_DESTROY | super::SHARED_SURFACE_DESTROY => self.destroy(args.get(0)),
            super::SHARED_SURFACE_BIND | super::SHARED_SURFACE_BIND_LINES => {
                // The first of both has no third number.
                self.bind(args.get(0), args.get(1), args.get(2) as usize);
            }
            super::SHARED_SURFACE_CHANGE => self.change_home(args, regions)?,
            super::TAKE_IMAGE => {
                if let Some(index) = self.find(args.take(0)) {
                    let part = Some((args.take(3), args.take(6)));
                    self.exchange((args.get(0), index), part, true, regions)?;
                }
            }
            super::GIVE_IMAGE | super::GIVE_PART => {
                if let Some(index) = self.find(args.take(0)) {
                    self.exchange((args.get(0), index), None, false, regions)?;
                }
            }
            super::TAKE_SURFACE => self.exchange_all(args.get(0), true, regions)?,
            super::GIVE_SURFACE => self.exchange_all(args.get(0), false, regions)?,
            TAKE_SUB => {
                let part = Some((args.take(2), args.take(5)));
                self.exchange((args.get(0), args.get(1) as usize), part, true, regions)?;
            }
            GIVE_SUB => {
                self.exchange((args.get(0), args.get(1) as usize), None, false, regions)?;
            }
            // It is no mistake to keep what nobody needs.
            super::NOTHING
            // They let the guest's processor reach shared memory in a way that this card does not have.
            | MAP_FIRST..=MAP_LAST
            | BIND_SHADER_PARTS
            | super::FORGET_IMAGE
            | super::FORGET_SURFACE
            | super::FORGET_PART
            | FORGET_SUB => {}
            super::SURFACE_TRANSFER => self.transfer(args, regions)?,
            super::SURFACE_COPY => {
                let (from, to) = (self.find(args.take(0)), self.find(args.take(3)));
                let (Some(from), Some(to)) = (from, to) else { return Ok(()) };
                for copy in args.groups(6) {
                    self.copy_box((args.get(0), from), (args.get(3), to), copy)?;
                }
            }
            COPY_WITHIN => {
                if let Some(index) = self.find(args.take(0)) {
                    let place = (args.get(0), index);
                    self.copy_box(place, place, args.take(3))?;
                }
            }
            COPY_PART | STAGING_COPY_PART => {
                let [to, to_index, from, from_index] = args.take(0);
                let to = (to, to_index as usize);
                self.copy_box((from, from_index as usize), to, args.take(4))?;
                if command == STAGING_COPY_PART && gives(13) {
                    self.exchange(to, None, false, regions)?;
                }
            }
            COPY_WHOLE => self.copy_all(args.get(0), args.get(1))?,
            COPY_ALL => self.copy_all(args.get(1), args.get(0))?,
            STAGING_COPY | STAGING_COPY_IF => {
                self.copy_all(args.get(1), args.get(0))?;
                if gives(2) {
                    self.exchange_all(args.get(0), false, regions)?;
                }
            }
            COPY_BUFFER | STAGING_COPY_BUFFER => {
                let [to, from, to_x, from_x, width] = args.take(0);
                let copy = [to_x, 0, 0, width, 1, 1, from_x, 0, 0];
                self.copy_box((from, 0), (to, 0), copy)?;
                if command == STAGING_COPY_BUFFER && gives(5) {
                    self.exchange((to, 0), None, false, regions)?;
                }
            }
            COPY_AND_GIVE => {
                let [from, to] = args.take(0);
                self.copy_box((from, 0), (to, 0), args.take(2))?;
                self.exchange((to, 0), None, false, regions)?;
            }
            FROM_BUFFER | FROM_BUFFER_IF => {
                let [buffer, offset, line, slice, id, index] = args.take(0);
                let part = (args.take(6), args.take(9));
                self.exchange_buffer(buffer, [offset, line, slice], (id, index), part, true)?;
            }
            TO_BUFFER => {
                const GIVE: u32 = 1 << 0;
                let [id, index] = args.take(0);
                let part = (args.take(2), args.take(5));
                let [buffer, offset, line, slice, flags] = args.take(8);
                self.exchange_buffer(buffer, [offset, line, slice], (id, index), part, false)?;
                if flags & GIVE != 0 {
                    self.exchange((buffer, 0), None, false, regions)?;
                }
            }
            RESOLVE | RESOLVE_IF => self.resolve(args)?,
            super::SURFACE_STRETCH => {
                const SMOOTH: u32 = 1;
                let (from, to) = (self.find(args.take(0)), self.find(args.take(3)));
                let (Some(from), Some(to)) = (from, to) else { return Ok(()) };
                let (from, to) = ((args.get(0), from), (args.get(3), to));
                let part = |first: usize| (args.take(first), args.take(first + 3));
                self.stretch(from, part(6), to, part(12), args.get(18) == SMOOTH)?;
            }
            SHOW_STRETCHED => {
                const SMOOTH: u32 = 1 << 0;
                let [from, from_index, to, to_index] = args.take(0);
                let (from, to) = ((from, from_index as usize), (to, to_index as usize));
                let part = |first: usize| (args.take(first), args.take(first + 3));
                self.stretch(from, part(4), to, part(10), args.get(16) & SMOOTH != 0)?;
            }
            CONVERT_PART => {
                let part = |first: usize| (args.take(first), args.take(first + 3));
                let (to, from) = ((args.get(0), args.get(1)), (args.get(8), args.get(9)));
                let (from, to) = ((from.0, from.1 as usize), (to.0, to.1 as usize));
                self.stretch(from, part(10), to, part(2), false)?;
            }
            CONVERT_ALL => {
                let [to, from] = args.take(0);
                let all = ([0; 3], [NONE; 3]);
                for index in 0..self.count(from).min(self.count(to)) {
                    self.stretch((from, index), all, (to, index), all, false)?;
                }
            }
            FILL_WITH_ZEROS | FILL_WITH_ZEROS_2 => {
                let id = args.get(0);
                let device = &self.device;
                let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(()) };
                for index in 0..surface.about.count() {
                    let all = Cuboid::all(surface.about.size_of(index));
                    surface.write(device, index, &all, |_| |_, _, _: &mut [u8]| true)?;
                }
            }
            _ => {
                let is_known = self.run_in_context(command, args, regions)?;
                if !is_known && self.unknown.insert(command) {
                    self.complain(format!("does not know 3D command {command} yet"));
                }
            }
        }
        Ok(())
    }

    fn count(&self, id: u32) -> usize {
        self.surfaces.get(&id).map_or(0, |surface| surface.about.count())
    }

    /// Finds which picture of which surface is meant.
    fn find(&self, [id, side, level]: Place) -> Option<usize> {
        self.surfaces.get(&id)?.index(side, level)
    }

    /// The part of a picture that is meant, if there is any.
    fn part_of(&self, (id, index): Sub, (start, extent): ([u32; 3], [u32; 3])) -> Option<Cuboid> {
        let about = &self.surfaces.get(&id)?.about;
        if index >= about.count() {
            return None;
        }
        Cuboid::within(about.size_of(index), start, extent)
    }

    fn define(&mut self, command: u32, args: &Args) {
        let id = args.get(0);
        let has_long_flags = matches!(command, DEFINE_3 | DEFINE_4);
        // The longer flags push the rest along.
        let (flags, next) = match has_long_flags {
            true => (args.get(1) as u64 | (args.get(2) as u64) << 32, 3),
            false => (args.get(1) as u64, 2),
        };
        let [number, levels, samples] = args.take(next);
        // Then come how samples are placed, how good they are, and how to make smaller pictures.
        let size_at = if has_long_flags { 9 } else { 6 };
        let size = args.take(size_at);
        let sides = if command == super::SHARED_SURFACE_DEFINE { 1 } else { args.get(size_at + 3) };
        let stride = if command == DEFINE_4 { args.get(size_at + 4) } else { 0 };
        self.destroy(id);
        let made = Format::of(number).and_then(|format| {
            Surface::new(&Order { format, flags, levels, sides, samples, size, stride })
        });
        let Some(surface) = made else {
            return self.complain(format!(
                "cannot make surface {id} of kind {number}, size {size:?}, {levels} levels, \
                 {sides} times, {samples} samples, flags {flags:#x}"
            ));
        };
        if id as usize >= MOST_SURFACES {
            return self.complain(format!("cannot have a surface with number {id}"));
        }
        let bytes = surface.about.byte_count();
        if bytes > MOST_MEMORY || self.memory + bytes > MOST_MEMORY {
            return self.complain("has too many surfaces".into());
        }
        self.memory += bytes;
        self.surfaces.insert(id, surface);
        self.forget_bindings();
    }

    fn destroy(&mut self, id: u32) {
        self.homes.remove(&id);
        if let Some(surface) = self.surfaces.remove(&id) {
            self.memory -= surface.about.byte_count();
            self.forget_bindings();
        }
    }

    fn bind(&mut self, id: u32, home: u32, line: usize) {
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
        self.bind(id, home, 0);
        if flags & TAKE_AFTER != 0 && now != home {
            self.exchange_all(id, true, regions)?;
        }
        Ok(())
    }

    fn exchange_all(&mut self, id: u32, is_from_guest: bool, regions: &dyn Regions) -> Result<()> {
        for index in 0..self.count(id) {
            self.exchange((id, index), None, is_from_guest, regions)?;
        }
        Ok(())
    }

    /// Copies a part of a picture, or all of it, from the shared memory of its surface or to there.
    fn exchange(
        &mut self,
        (id, index): Sub,
        part: Option<([u32; 3], [u32; 3])>,
        is_from_guest: bool,
        regions: &dyn Regions,
    ) -> Result<()> {
        let Some(&(home, first_line)) = self.homes.get(&id) else { return Ok(()) };
        let Some(part) = self.part_of((id, index), part.unwrap_or(([0; 3], [NONE; 3]))) else {
            return Ok(());
        };
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(()) };
        let (home, about) = (Home::Shared(home), surface.about.clone());
        let place = move |part: &Cuboid| {
            let [start, line, slice] = about.place(index, part, first_line);
            move |row: usize, z: usize| start + z * slice + row * line
        };
        let device = &self.device;
        let is_done = if is_from_guest {
            surface.write(device, index, &part, |part| {
                let at = place(part);
                move |row, z, to: &mut [u8]| regions.read(home, at(row, z), to)
            })?
        } else {
            surface.read(device, index, &part, |part| {
                let at = place(part);
                move |row, z, from: &[u8]| regions.write(home, at(row, z), from)
            })?
        };
        if !is_done {
            self.complain(format!("found no room for surface {id} in its shared memory"));
        }
        Ok(())
    }

    /// Copies between any memory of the guest and a surface.
    fn transfer(&mut self, args: &Args, regions: &dyn Regions) -> Result<()> {
        const TO_SURFACE: u32 = 1;
        const FIRST_BOX: usize = 7;
        const BOX: usize = 9;
        let [region, offset, pitch, id, side, level, direction] = args.take(0);
        let Some(index) = self.find([id, side, level]) else { return Ok(()) };
        // The boxes, and then three numbers about all of them
        let boxes = args.0.len().saturating_sub(FIRST_BOX) / BOX;
        let end = match args.get(FIRST_BOX + boxes * BOX + 1) {
            0 => usize::MAX,
            end => end as usize,
        };
        let mut is_done = true;
        for [x, y, z, width, height, depth, from_x, from_y, from_z] in
            args.groups::<BOX>(FIRST_BOX).take(boxes)
        {
            let part = self.part_of((id, index), ([x, y, z], [width, height, depth]));
            let (Some(part), Some(surface)) = (part, self.surfaces.get_mut(&id)) else { continue };
            if surface.about.is_whole() {
                continue; // Its pictures cannot be changed in parts.
            }
            let Format { block, bytes, .. } = surface.about.format;
            let block_lines = surface.about.format.block_lines();
            let size = surface.about.size_of(index);
            let line = match pitch {
                0 => size[0].div_ceil(block) * bytes,
                _ => pitch as usize,
            };
            let slice = line * size[1].div_ceil(block_lines);
            let start = from_z as usize * slice
                + from_y as usize / block_lines * line
                + from_x as usize / block * bytes;
            // Where a line is in the region, and how much of it the guest has.
            let place = move |row: usize, z: usize, length: usize| {
                let start = start + z * slice + row * line;
                (offset as usize + start, length.min(end.saturating_sub(start)))
            };
            let (device, home) = (&self.device, Home::Region(region));
            is_done &= if direction == TO_SURFACE {
                surface.write(device, index, &part, |_| {
                    move |row, z, to: &mut [u8]| {
                        let (at, length) = place(row, z, to.len());
                        regions.read(home, at, &mut to[..length])
                    }
                })?
            } else {
                surface.read(device, index, &part, |_| {
                    move |row, z, from: &[u8]| {
                        let (at, length) = place(row, z, from.len());
                        regions.write(home, at, &from[..length])
                    }
                })?
            };
        }
        if !is_done {
            self.complain("was told to copy between a surface and a wrong place".into());
        }
        Ok(())
    }

    fn copy_all(&mut self, from: u32, to: u32) -> Result<()> {
        if from == to {
            return Ok(());
        }
        for index in 0..self.count(from).min(self.count(to)) {
            self.copy_box((from, index), (to, index), [0, 0, 0, NONE, NONE, NONE, 0, 0, 0])?;
        }
        Ok(())
    }

    /// Copies a part to a place, given as the place, the size, and where the part is.
    fn copy_box(&mut self, from: Sub, to: Sub, [x, y, z, w, h, d, fx, fy, fz]: [u32; 9]) -> Result<()> {
        let Some(source) = self.part_of(from, ([fx, fy, fz], [w, h, d])) else { return Ok(()) };
        let extent = |part: &Cuboid| part.size().map(|side| side as u32);
        let Some(target) = self.part_of(to, ([x, y, z], extent(&source))) else { return Ok(()) };
        // The part that is inside of both
        let Some(source) = self.part_of(from, ([fx, fy, fz], extent(&target))) else {
            return Ok(());
        };
        self.copy(from, &source, to, &target)
    }

    /// Both parts have the same size.
    fn copy(&mut self, from: Sub, source: &Cuboid, to: Sub, target: &Cuboid) -> Result<()> {
        let device = &self.device;
        let Some(surface) = self.surfaces.get_mut(&from.0) else { return Ok(()) };
        let (from_object, from_about) = (surface.object(device)?, surface.about.clone());
        let Some(surface) = self.surfaces.get_mut(&to.0) else { return Ok(()) };
        let to_about = surface.about.clone();
        let is_alike = from_about.format.store == to_about.format.store
            && from_about.shape == to_about.shape
            && from_about.samples == to_about.samples;
        let has_all = |about: &surface::About, index, part: &Cuboid| {
            *part == Cuboid::all(about.size_of(index))
        };
        let is_whole = from_about.is_whole() || to_about.is_whole();
        if is_whole {
            let covers = has_all(&from_about, from.1, source) && has_all(&to_about, to.1, target);
            if !is_alike || !covers || from == to {
                self.complain("cannot copy such a part of a depth or of many samples".into());
                return Ok(());
            }
        }
        if is_alike {
            let to_object = surface.target(device)?;
            let (source, [x, y, z]) =
                (from_about.widen(from.1, source), to_about.widen(to.1, target).start);
            let [x, y, z] = [x, y, z].map(|val| val as u32);
            let (goal, sub) = (&to_object.resource, to.1 as u32);
            let (origin, from_sub) = (&from_object.resource, from.1 as u32);
            let place = area(&source);
            let context = &device.context;
            if from == to {
                // Both may overlap.
                let (format, size) = (from_about.format.store, source.size());
                let (spare, _) =
                    device.spare(from_about.shape, format, size, Purpose::Exchange, false)?;
                let all = area(&Cuboid::all(size));
                unsafe {
                    let place = Some(&raw const place);
                    context.CopySubresourceRegion(&spare, 0, 0, 0, 0, origin, from_sub, place);
                    context.CopySubresourceRegion(goal, sub, x, y, z, &spare, 0, Some(&all));
                }
                return Ok(());
            }
            let place = (!is_whole).then_some(&raw const place);
            unsafe { context.CopySubresourceRegion(goal, sub, x, y, z, origin, from_sub, place) };
            return Ok(());
        }
        if from_about.format.is_for_screen() && to_about.format.is_for_screen() {
            // They only differ in whether they have opacity.
            return self.draw(from, *source, to, *target, false);
        }
        self.copy_here(from, source, to, target)
    }

    /// Copies bytes as they are, through the host's memory.
    fn copy_here(&mut self, from: Sub, source: &Cuboid, to: Sub, target: &Cuboid) -> Result<()> {
        let layout = |id: u32| {
            let format = self.surfaces[&id].about.format;
            (format.block, format.bytes)
        };
        if layout(from.0) != layout(to.0) {
            self.complain("cannot copy between surfaces of such kinds".into());
            return Ok(());
        }
        let mut lines = Vec::new();
        let Some(surface) = self.surfaces.get_mut(&from.0) else { return Ok(()) };
        surface.read(&self.device, from.1, source, |_| {
            |_, _, line: &[u8]| {
                lines.push(line.to_vec());
                true
            }
        })?;
        let Some(surface) = self.surfaces.get_mut(&to.0) else { return Ok(()) };
        surface.object(&self.device)?;
        let mut lines = lines.iter();
        surface.write(&self.device, to.1, target, |_| {
            |_, _, to: &mut [u8]| {
                let from = lines.next().map_or(&[][..], |line| line);
                let length = from.len().min(to.len());
                to[..length].copy_from_slice(&from[..length]);
                true
            }
        })?;
        Ok(())
    }

    /// Copies between a buffer, where lines and depths are as far apart as told, and a part of a
    /// texture.
    fn exchange_buffer(
        &mut self,
        buffer: u32,
        [offset, line, slice]: [u32; 3],
        (id, index): (u32, u32),
        part: ([u32; 3], [u32; 3]),
        is_from_buffer: bool,
    ) -> Result<()> {
        let index = index as usize;
        let Some(part) = self.part_of((id, index), part) else { return Ok(()) };
        let about = &self.surfaces[&id].about;
        if about.is_whole() || buffer == id {
            self.complain("cannot fill such a surface from a buffer".into());
            return Ok(());
        }
        let [_, _, depth] = part.size();
        let [length, lines, _] = {
            let Format { block, bytes, .. } = about.format;
            let block_lines = about.format.block_lines();
            let [width, height, depth] = about.widen(index, &part).size();
            [width / block * bytes, height / block_lines, depth]
        };
        let line = if line == 0 { length } else { line as usize };
        let slice = if slice == 0 { line * lines } else { slice as usize };
        let (offset, count) = (offset as usize, (depth - 1) * slice + (lines - 1) * line + length);
        let is_there = self.surfaces.get(&buffer).is_some_and(|surface| {
            surface.about.shape == Shape::Buffer && offset + count <= surface.about.size[0]
        });
        if !is_there {
            self.complain("was told to copy between a texture and a wrong part of a buffer".into());
            return Ok(());
        }
        let place = Cuboid { start: [offset, 0, 0], end: [offset + count, 1, 1] };
        let mut all = vec![0; count];
        let is_tight = line == length && slice == line * lines;
        if is_from_buffer || !is_tight {
            // What lies between the lines must stay as it is.
            let Some(surface) = self.surfaces.get_mut(&buffer) else { return Ok(()) };
            surface.read(&self.device, 0, &place, |_| {
                |_, _, from: &[u8]| {
                    all.copy_from_slice(from);
                    true
                }
            })?;
        }
        let Some(surface) = self.surfaces.get_mut(&id) else { return Ok(()) };
        if is_from_buffer {
            surface.write(&self.device, index, &part, |_| {
                |row, z, to: &mut [u8]| {
                    to.copy_from_slice(&all[z * slice + row * line..][..to.len()]);
                    true
                }
            })?;
            return Ok(());
        }
        surface.read(&self.device, index, &part, |_| {
            |row, z, from: &[u8]| {
                all[z * slice + row * line..][..from.len()].copy_from_slice(from);
                true
            }
        })?;
        let Some(surface) = self.surfaces.get_mut(&buffer) else { return Ok(()) };
        surface.write(&self.device, 0, &place, |_| {
            |_, _, to: &mut [u8]| {
                to.copy_from_slice(&all);
                true
            }
        })?;
        Ok(())
    }

    /// Mixes the samples of each pixel.
    fn resolve(&mut self, args: &Args) -> Result<()> {
        let [to, to_index, from, from_index, number] = args.take(0);
        let (to, from) = ((to, to_index as usize), (from, from_index as usize));
        let all = ([0; 3], [NONE; 3]);
        let parts = (self.part_of(from, all), self.part_of(to, all));
        let (Some(source), Some(target)) = parts else { return Ok(()) };
        let device = &self.device;
        let (from_object, from_about) = {
            let Some(surface) = self.surfaces.get_mut(&from.0) else { return Ok(()) };
            (surface.object(device)?, surface.about.clone())
        };
        let Some(surface) = self.surfaces.get_mut(&to.0) else { return Ok(()) };
        if from_about.samples == 1 && surface.about.samples == 1 {
            return self.copy(from, &source, to, &target);
        }
        let format = Format::of(number).filter(|format| !format.is_buffer());
        let format = format.unwrap_or(from_about.format).plain();
        let is_fine = from_about.format.store == surface.about.format.store
            && surface.about.samples == 1
            && source.size() == target.size();
        let Some(format) = format.filter(|_| is_fine) else {
            self.complain("cannot mix the samples of such a surface".into());
            return Ok(());
        };
        let to_object = surface.target(device)?;
        let (goal, origin) = (&to_object.resource, &from_object.resource);
        let (to, from) = (to.1 as u32, from.1 as u32);
        unsafe { device.context.ResolveSubresource(goal, to, origin, from, format) };
        Ok(())
    }

    fn stretch(
        &mut self,
        from: Sub,
        source: ([u32; 3], [u32; 3]),
        to: Sub,
        target: ([u32; 3], [u32; 3]),
        is_smooth: bool,
    ) -> Result<()> {
        let parts = (self.part_of(from, source), self.part_of(to, target));
        let (Some(source), Some(target)) = parts else { return Ok(()) };
        let format = |id: u32| self.surfaces[&id].about.format;
        // Then drawing would change nothing.
        if source.size() == target.size() && format(from.0) == format(to.0) {
            return self.copy(from, &source, to, &target);
        }
        self.draw(from, source, to, target, is_smooth)
    }

    /// Has the graphics card draw one picture into another.
    fn draw(
        &mut self,
        from: Sub,
        source: Cuboid,
        to: Sub,
        target: Cuboid,
        is_smooth: bool,
    ) -> Result<()> {
        self.forget_bindings();
        self.pause_queries();
        let device = &self.device;
        if self.blitter.is_none() {
            self.blitter = Some(Blitter::new(device)?);
        }
        let Some(surface) = self.surfaces.get_mut(&from.0) else { return Ok(()) };
        let (from_object, from_about) = (surface.object(device)?, surface.about.clone());
        let Some(surface) = self.surfaces.get_mut(&to.0) else { return Ok(()) };
        let to_object = surface.target(device)?;
        let Some(blitter) = &self.blitter else { return Ok(()) };
        let from =
            blit::Place { object: &from_object, about: &from_about, index: from.1, part: source };
        let to =
            blit::Place { object: &to_object, about: &surface.about, index: to.1, part: target };
        blitter.draw(device, &from, &to, is_smooth)
    }

    /// Reads a part of a picture for the screen.
    fn pixels(&mut self, (id, index): Sub, part: &Cuboid) -> Result<Vec<u8>> {
        const SCREEN: u32 = 142;
        let about = &self.surfaces[&id].about;
        let mut place = (id, index, *part);
        let is_plain = about.format.is_for_screen() && about.samples == 1;
        if !is_plain {
            // Turned into something plain first, in a surface that no guest can name
            let size = part.size().map(|side| side as u32);
            let format = Format::of(SCREEN).ok_or(E_NOTIMPL)?;
            let order =
                Order { format, flags: 0, levels: 1, sides: 1, samples: 1, size, stride: 0 };
            let plain = Surface::new(&order).ok_or(E_NOTIMPL)?;
            self.surfaces.insert(NONE, plain);
            let all = Cuboid::all(part.size());
            let done = self.draw((id, index), *part, (NONE, 0), all, false);
            if let Err(e) = done {
                self.surfaces.remove(&NONE);
                return Err(e);
            }
            place = (NONE, 0, all);
        }
        let [width, height, _] = part.size();
        let mut pixels = Vec::with_capacity(width * height * 4);
        let (id, index, part) = place;
        if let Some(surface) = self.surfaces.get_mut(&id) {
            surface.read(&self.device, index, &part, |_| {
                |_, _, line: &[u8]| {
                    pixels.extend_from_slice(line);
                    true
                }
            })?;
        }
        self.surfaces.remove(&NONE);
        Ok(pixels)
    }
}

#[cfg(test)]
mod tests;
