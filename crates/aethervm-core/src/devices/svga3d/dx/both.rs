//! Runs commands for DirectX 9 beside those for DirectX 10 and 11. Windows' driver sends both, and
//! draws the desktop with the older ones.
//!
//! Each kind has a renderer, and both know surfaces by the same numbers. Usually the newer one has a
//! surface. When the older one needs it, it is lent with all that is in it, until the newer one needs
//! it again.

use super::binding::{
    CLEAR_DEPTH, CLEAR_TARGET, CLEAR_WRITE_VIEW, CLEAR_WRITE_VIEW_FLOATS, COMPUTE,
    COMPUTE_BY_BUFFER, COPY_STRUCTURE_COUNT, DRAW, DRAW_AUTO, DRAW_BY_BUFFER,
    DRAW_INDEXED_BY_BUFFER, MAKE_LEVELS, SET_SMALLEST_LEVEL, TAKE_BUFFER,
};
use super::context::Kind;
use super::super as older;
use super::*;

/// What the older renderer calls the kinds of pixels that DirectX 10 has numbers of its own for
const OLDER_KINDS: [(u32, u32); 22] = [
    (27, 20),
    (114, 2),
    (115, 2),
    (116, 1),
    (117, 1),
    (122, 25),
    (123, 24),
    (124, 41),
    (125, 36),
    (127, 28),
    (128, 35),
    (129, 40),
    (134, 8),
    (135, 32),
    (136, 15),
    (137, 17),
    (138, 19),
    (139, 3),
    (140, 5),
    (141, 2),
    (142, 1),
    (145, 6),
];

fn older_kind(kind: u32) -> Option<u32> {
    let other = OLDER_KINDS.iter().find(|kinds| kinds.0 == kind).map(|kinds| kinds.1);
    other.or_else(|| older::Format::of(kind).map(|_| kind))
}

/// Whether only the older renderer knows a command. Both know those for surfaces.
fn is_older(command: u32) -> bool {
    matches!(
        command,
        older::CONTEXT_DEFINE..=older::SURFACE_TO_SCREEN
            | older::SHARED_CONTEXT_DEFINE..=older::SHARED_SHADER_BIND
            | older::BEGIN_SHARED_QUERY..=older::WAIT_FOR_SHARED_QUERY
            | older::SET_CONSTANTS_INLINE
    )
}

/// The surfaces that a command for DirectX 9 needs, besides those of its context
fn needed_by_older(command: u32, args: &Args) -> Vec<u32> {
    const LIST: usize = 9;
    const RANGE: usize = 7;
    match command {
        older::SURFACE_TO_SCREEN | older::PRESENT => vec![args.get(0)],
        older::DRAW => {
            let lists = (args.get(1) as usize).min(older::MOST_LISTS);
            let vertices = args.groups::<LIST>(3).take(lists).map(|list| list[4]);
            let ranges = args.groups::<RANGE>(3 + lists * LIST).take(args.get(2) as usize);
            vertices.chain(ranges.map(|range| range[2])).collect()
        }
        _ => Vec::new(),
    }
}

pub struct Both {
    newer: Renderer,
    /// Started when the guest first sends something for DirectX 9
    older: Option<older::Renderer>,
    has_tried: bool,
    /// The guest's number for the pixels of each surface
    kinds: HashMap<u32, u32>,
    pub(super) lent: HashSet<u32>,
}

/// Only one thread uses it at a time.
unsafe impl Send for Both {}

impl Both {
    pub fn new() -> Result<Self> {
        Ok(Self {
            newer: Renderer::new()?,
            older: None,
            has_tried: false,
            kinds: HashMap::new(),
            lent: HashSet::new(),
        })
    }

    fn start_older(&mut self) {
        if !std::mem::replace(&mut self.has_tried, true) {
            match older::Renderer::new() {
                Ok(renderer) => self.older = Some(renderer),
                Err(e) => self.newer.complain(format!("cannot start DirectX 9: {e}")),
            }
        }
    }

    fn define(&mut self, command: u32, args: &[u32], regions: &dyn Regions) {
        let about = Args(args);
        let id = about.get(0);
        self.forget(id);
        let (kind_at, size_at) = if matches!(command, DEFINE_3 | DEFINE_4) { (3, 9) } else { (2, 6) };
        let kind = about.get(kind_at);
        self.kinds.insert(id, kind);
        if Format::of(kind).is_some() {
            self.newer.run(command, args, regions);
            // Until something uses DirectX 10, this will be for DirectX 9. That saves copying.
            if self.newer.contexts.is_empty() {
                self.lend(id, regions);
            }
            return;
        }
        // Only DirectX 9 has some kinds.
        if older::Format::of(kind).is_some() {
            self.start_older();
        }
        if let Some(older) = &mut self.older {
            let [levels, samples] = about.take(kind_at + 1);
            let [w, h, d] = about.take(size_at);
            let args = [id, about.get(1), kind, levels, samples, 0, w, h, d];
            older.run(older::SHARED_SURFACE_DEFINE, &args, regions);
            self.lent.insert(id);
        }
    }

    /// Whatever the older renderer has of a surface does not count any more.
    fn forget(&mut self, id: u32) {
        self.lent.remove(&id);
        if let Some(older) = &mut self.older {
            older.destroy_surface(id);
        }
    }

    /// Lets the older renderer have a surface. Returns whether it has it now.
    fn lend(&mut self, id: u32, regions: &dyn Regions) -> bool {
        if self.lent.contains(&id) {
            return true;
        }
        let (Some(older), Some(surface)) = (&mut self.older, self.newer.surfaces.get_mut(&id))
        else {
            return false;
        };
        let about = surface.about.clone();
        if !older.surfaces.contains_key(&id) {
            let kind = self.kinds.get(&id).and_then(|&kind| older_kind(kind));
            let is_cube = about.is_cube();
            let has_sides = about.sides == if is_cube { 6 } else { 1 };
            let Some(kind) = kind.filter(|_| has_sides && about.samples == 1) else { return false };
            let [w, h, d] = about.size.map(|side| side as u32);
            let args = [id, is_cube as u32, kind, about.levels as u32, 0, 0, w, h, d];
            older.run(older::SHARED_SURFACE_DEFINE, &args, regions);
        }
        let Some(copy) = older.surfaces.get_mut(&id) else { return false };
        match self.newer.homes.get(&id) {
            Some(&home) => _ = older.homes.insert(id, home),
            None => _ = older.homes.remove(&id),
        }
        self.lent.insert(id);
        if surface.is_empty() || about.is_depth() {
            return true; // There is no way to change depths, and guests start by clearing them.
        }
        for index in 0..about.count() {
            let all = Cuboid::all(about.size_of(index));
            let mut bytes = Vec::new();
            let done = surface.read(&self.newer.device, index, &all, |_| {
                |_, _, line: &[u8]| {
                    bytes.extend_from_slice(line);
                    true
                }
            });
            if let Err(e) = done {
                self.newer.complain(format!("could not lend surface {id}: {e}"));
                return true;
            }
            let mut rest = &bytes[..];
            copy.write(&older.device, index, &all, true, |_, _, to| {
                let (line, next) = rest.split_at(to.len().min(rest.len()));
                to[..line.len()].copy_from_slice(line);
                rest = next;
                true
            });
        }
        true
    }

    /// Lets the newer renderer have a surface again.
    fn take_back(&mut self, id: u32) {
        let (Some(older), Some(surface)) = (&mut self.older, self.newer.surfaces.get_mut(&id))
        else {
            return; // The newer one cannot have it.
        };
        if !self.lent.remove(&id) || surface.about.is_depth() {
            return;
        }
        let Some(copy) = older.surfaces.get_mut(&id) else { return };
        for index in 0..surface.about.count() {
            if copy.images[index].is_empty() {
                continue;
            }
            let all = Cuboid::all(surface.about.size_of(index));
            let mut bytes = Vec::new();
            let done = copy.read(&older.device, index, &all, |_, _, line| {
                bytes.extend_from_slice(line);
                true
            });
            let mut rest = &bytes[..];
            let done = done.and_then(|_| {
                surface.write(&self.newer.device, index, &all, |_| {
                    |_, _, to: &mut [u8]| {
                        let (line, next) = rest.split_at(to.len().min(rest.len()));
                        to[..line.len()].copy_from_slice(line);
                        rest = next;
                        true
                    }
                })
            });
            if let Err(e) = done {
                return self.newer.complain(format!("could not take surface {id} back: {e}"));
            }
        }
    }

    /// The surfaces that a command for DirectX 10 or 11 needs
    fn needed_by_newer(&self, command: u32, args: &Args) -> Vec<u32> {
        let seen_by = |kind| {
            let view = self.newer.described(kind, args.get(0));
            view.map(|view| view[0]).into_iter().collect::<Vec<_>>()
        };
        let at = |places: &[usize]| places.iter().map(|&place| args.get(place)).collect();
        match command {
            DRAW..=DRAW_AUTO | COMPUTE => self.newer.used_surfaces(),
            DRAW_INDEXED_BY_BUFFER | DRAW_BY_BUFFER | COMPUTE_BY_BUFFER => {
                [self.newer.used_surfaces(), at(&[0])].concat()
            }
            CLEAR_TARGET => seen_by(Kind::TargetView),
            CLEAR_DEPTH => seen_by(Kind::DepthView),
            MAKE_LEVELS => seen_by(Kind::ReadView),
            CLEAR_WRITE_VIEW | CLEAR_WRITE_VIEW_FLOATS => seen_by(Kind::WriteView),
            COPY_STRUCTURE_COUNT => [seen_by(Kind::WriteView), at(&[1])].concat(),
            COPY_WHOLE | COPY_ALL | STAGING_COPY | STAGING_COPY_IF | COPY_BUFFER
            | STAGING_COPY_BUFFER | COPY_AND_GIVE | CONVERT_ALL => at(&[0, 1]),
            COPY_PART | STAGING_COPY_PART | SHOW_STRETCHED | RESOLVE | RESOLVE_IF => at(&[0, 2]),
            FROM_BUFFER | FROM_BUFFER_IF => at(&[0, 4]),
            TO_BUFFER | CONVERT_PART => at(&[0, 8]),
            COPY_WITHIN | TAKE_SUB | GIVE_SUB | TAKE_BUFFER | SET_SMALLEST_LEVEL => at(&[0]),
            _ => Vec::new(),
        }
    }

    /// Lets the older renderer run a command about a surface that it has.
    fn run_older(&mut self, command: u32, args: &[u32], regions: &dyn Regions) -> Option<Shown> {
        self.older.as_mut()?.run(command, args, regions)
    }
}

impl Engine for Both {
    fn run(&mut self, command: u32, args: &[u32], regions: &dyn Regions) -> Option<Shown> {
        let about = Args(args);
        let id = about.get(0);
        let is_lent = self.lent.contains(&id);
        match command {
            older::SHARED_SURFACE_DEFINE | older::SHARED_SURFACE_DEFINE_2 | DEFINE_3 | DEFINE_4 => {
                self.define(command, args, regions);
                return None;
            }
            older::SURFACE_DESTROY | older::SHARED_SURFACE_DESTROY => {
                self.forget(id);
                self.kinds.remove(&id);
            }
            older::SHARED_SURFACE_BIND | older::SHARED_SURFACE_BIND_LINES if is_lent => {
                self.run_older(command, args, regions);
            }
            older::SHARED_SURFACE_CHANGE if is_lent => {
                self.run_older(command, args, regions);
                let home = self.older.as_ref().and_then(|older| older.homes.get(&id));
                match home.filter(|_| self.newer.surfaces.contains_key(&id)) {
                    Some(&home) => _ = self.newer.homes.insert(id, home),
                    None => _ = self.newer.homes.remove(&id),
                }
                return None;
            }
            FILL_WITH_ZEROS | FILL_WITH_ZEROS_2 if is_lent => {
                if let Some(older) = &mut self.older {
                    if let Some(surface) = older.surfaces.get_mut(&id) {
                        for index in 0..surface.images.len() {
                            let all = Cuboid::all(surface.images[index].size);
                            surface.write(&older.device, index, &all, true, |_, _, to| {
                                to.fill(0);
                                true
                            });
                        }
                    }
                }
                return None;
            }
            older::TAKE_IMAGE..=older::FORGET_SURFACE
            | older::GIVE_PART
            | older::FORGET_PART
            | older::MAKE_LEVELS
                if is_lent =>
            {
                return self.run_older(command, args, regions);
            }
            older::SURFACE_TRANSFER if self.lent.contains(&about.get(3)) => {
                return self.run_older(command, args, regions);
            }
            older::SURFACE_COPY | older::SURFACE_STRETCH => {
                let both = [id, about.get(3)];
                if both.iter().any(|id| self.lent.contains(id)) {
                    if both.iter().all(|&id| self.lend(id, regions)) {
                        return self.run_older(command, args, regions);
                    }
                    both.iter().for_each(|&id| self.take_back(id));
                }
            }
            // Windows puts its finished desktop on the screen this way.
            SHOW_STRETCHED if is_lent && about.take(1) == [0, about.get(2), 0] => {
                let to = about.get(2);
                if id != to && self.lend(to, regions) {
                    let older = self.older.as_mut()?;
                    if older.can_blit(id, to) {
                        let (parts, smooth) = (&args[4..args.len().min(16)], about.get(16) & 1);
                        let args = [&[id, 0, 0, to, 0, 0], parts, &[smooth]].concat();
                        return older.run(older::SURFACE_STRETCH, &args, regions);
                    }
                }
                self.take_back(id);
                self.take_back(to);
            }
            _ if is_older(command) => {
                self.start_older();
                let mut needed = needed_by_older(command, &about);
                if matches!(command, older::CLEAR | older::DRAW) {
                    let context = self.older.as_ref().and_then(|older| older.contexts.get(&id));
                    if let Some(context) = context {
                        needed.extend(context.targets.map(|place| place[0]));
                        needed.extend([context.depth[0], context.stencil[0]]);
                        if command == older::DRAW {
                            needed.extend(context.textures);
                        }
                    }
                }
                for id in needed {
                    if id != NONE {
                        self.lend(id, regions);
                    }
                }
                return self.run_older(command, args, regions);
            }
            _ if !self.lent.is_empty() => {
                for id in self.needed_by_newer(command, &about) {
                    if self.lent.contains(&id) {
                        self.take_back(id);
                    }
                }
            }
            _ => {}
        }
        self.newer.run(command, args, regions)
    }

    fn part(&mut self, from: Place, part: [u32; 4]) -> Option<Shown> {
        match &mut self.older {
            Some(older) if self.lent.contains(&from[0]) => older.part(from, part),
            _ => self.newer.part(from, part),
        }
    }

    fn make_screen(&mut self) -> Option<CardScreen> {
        self.newer.make_screen()
    }

    fn update_screen(&mut self, size: (u32, u32), from: Place, part: [u32; 4]) -> bool {
        !self.lent.contains(&from[0]) && self.newer.update_screen(size, from, part)
    }

    fn present(&mut self) {
        self.newer.present();
    }

    fn answer(&mut self, in_haste: bool, regions: &dyn Regions) {
        self.newer.answer(in_haste, regions);
        if let Some(older) = &mut self.older {
            older.answer(in_haste, regions);
        }
    }

    fn finish_answers(&mut self, regions: &dyn Regions) {
        self.newer.finish_answers(regions);
    }

    fn choose_context(&mut self, id: Option<u32>) {
        self.newer.choose_context(id);
    }

    fn take_complaints(&mut self) -> Vec<String> {
        let mut complaints = self.newer.take_complaints();
        if let Some(older) = &mut self.older {
            complaints.extend(older.take_complaints());
        }
        complaints
    }
}
