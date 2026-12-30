//! What the guest wants to know about drawing: how much was visible, how long it took, and so on. It
//! finds the answers in its memory.
//!
//! The host counts everything that is drawn, also for others. So a question is asked in parts, which
//! end when something else is drawn, and are added up.

use super::super::{Home, Regions};
use super::context::{Context, Kind, PREDICATE};
use super::device::Device;
use super::Renderer;
use std::time::{Duration, Instant};
use windows::core::{Interface, Result, HRESULT};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, S_FALSE};
use windows::Win32::Graphics::Direct3D11::*;

// Kinds of questions, by the guest's numbers
const VISIBLE: u32 = 0;
const TIME: u32 = 1;
const TIME_UNIT: u32 = 2;
const STATISTICS: u32 = 3;
const IS_VISIBLE: u32 = 4;
const STREAMED: u32 = 5;
const HAS_OVERFLOWN: u32 = 6;
const VISIBLE_64: u32 = 7;
const STREAMED_FIRST: u32 = 8;
const HAS_OVERFLOWN_FIRST: u32 = 12;
const HAS_OVERFLOWN_LAST: u32 = 15;

// What the guest sees before the answer
const PENDING: u32 = 0;
const SUCCEEDED: u32 = 1;
const FAILED: u32 = 2;

/// In numbers of 8 bytes, for the longest answer
const LONGEST: usize = 11;
const BILLION: u64 = 1_000_000_000;

/// The context and the number that the guest gave
pub type Key = (u32, u32);

pub struct Query {
    kind: u32,
    /// Those that the host has not answered yet
    parts: Vec<ID3D11Query>,
    /// Can be used again
    spare: Vec<ID3D11Query>,
    /// Whether the last part still counts
    is_counting: bool,
    is_active: bool,
    /// Whether the host has answered some parts already
    has_sum: bool,
    has_failed: bool,
    sum: [u64; LONGEST],
}

/// Gives the host's number for a kind of question, and how many bytes the answer has.
fn host_kind(kind: u32) -> Option<(D3D11_QUERY, u32)> {
    // Those for the streams come by turns.
    let of_stream = |first: D3D11_QUERY, stream: u32| D3D11_QUERY(first.0 + 2 * stream as i32);
    Some(match kind {
        VISIBLE | VISIBLE_64 => (D3D11_QUERY_OCCLUSION, 8),
        TIME => (D3D11_QUERY_TIMESTAMP, 8),
        STATISTICS => (D3D11_QUERY_PIPELINE_STATISTICS, 88),
        IS_VISIBLE => (D3D11_QUERY_OCCLUSION_PREDICATE, 4),
        STREAMED => (D3D11_QUERY_SO_STATISTICS, 16),
        HAS_OVERFLOWN => (D3D11_QUERY_SO_OVERFLOW_PREDICATE, 4),
        STREAMED_FIRST..HAS_OVERFLOWN_FIRST => {
            (of_stream(D3D11_QUERY_SO_STATISTICS_STREAM0, kind - STREAMED_FIRST), 16)
        }
        HAS_OVERFLOWN_FIRST..=HAS_OVERFLOWN_LAST => {
            (of_stream(D3D11_QUERY_SO_OVERFLOW_PREDICATE_STREAM0, kind - HAS_OVERFLOWN_FIRST), 4)
        }
        _ => return None,
    })
}

/// Whether the answer is just yes or no.
fn is_predicate(kind: u32) -> bool {
    [IS_VISIBLE, HAS_OVERFLOWN].contains(&kind)
        || (HAS_OVERFLOWN_FIRST..=HAS_OVERFLOWN_LAST).contains(&kind)
}

fn make(device: &Device, kind: D3D11_QUERY, is_predicate: bool) -> Result<ID3D11Query> {
    let about = D3D11_QUERY_DESC { Query: kind, MiscFlags: 0 };
    unsafe {
        if is_predicate {
            let mut made = None;
            device.device.CreatePredicate(&about, Some(&mut made))?;
            made.ok_or(E_FAIL)?.cast()
        } else {
            let mut made = None;
            device.device.CreateQuery(&about, Some(&mut made))?;
            Ok(made.ok_or(E_FAIL)?)
        }
    }
}

/// Gets the host's answer, or `None` if there is none yet.
fn read(device: &Device, query: &ID3D11Query, size: u32, hurries: bool) -> Result<Option<[u64; LONGEST]>> {
    let mut answer = [0; LONGEST];
    let flags = if hurries { 0 } else { D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32 };
    let host: &ID3D11DeviceContext = &device.context;
    // The usual way takes "not yet" for success.
    let result: HRESULT = unsafe {
        let (this, query) = (Interface::as_raw(host), Interface::as_raw(query));
        (Interface::vtable(host).GetData)(this, query, answer.as_mut_ptr().cast(), size, flags)
    };
    if result == S_FALSE {
        return Ok(None);
    }
    result.ok()?;
    Ok(Some(answer))
}

/// Waits for the host's answer.
pub(super) fn wait(device: &Device, query: &ID3D11Query, size: u32) -> Result<[u64; LONGEST]> {
    const PATIENCE: Duration = Duration::from_secs(2);
    let start = Instant::now();
    loop {
        if let Some(answer) = read(device, query, size, true)? {
            return Ok(answer);
        }
        if start.elapsed() > PATIENCE {
            return Err(E_FAIL.into());
        }
        std::thread::yield_now();
    }
}

impl Query {
    fn new(kind: u32) -> Self {
        Self {
            kind,
            parts: Vec::new(),
            spare: Vec::new(),
            is_counting: false,
            is_active: false,
            has_sum: false,
            has_failed: false,
            sum: [0; LONGEST],
        }
    }

    fn reset(&mut self, device: &Device) {
        self.pause(device);
        self.spare.append(&mut self.parts);
        (self.has_sum, self.has_failed, self.sum) = (false, false, [0; LONGEST]);
    }

    /// Adds a part that the host is to answer.
    fn add(&mut self, device: &Device) -> Result<ID3D11Query> {
        const MOST: usize = 64;
        if self.parts.len() >= MOST {
            self.collect(device, true);
        }
        let part = match self.spare.pop() {
            Some(part) => part,
            None => {
                let (kind, _) = host_kind(self.kind).ok_or(E_INVALIDARG)?;
                make(device, kind, is_predicate(self.kind))?
            }
        };
        self.parts.push(part.clone());
        Ok(part)
    }

    fn resume(&mut self, device: &Device) {
        if !self.is_active || self.is_counting {
            return;
        }
        match self.add(device) {
            Ok(part) => {
                unsafe { device.context.Begin(&part) };
                self.is_counting = true;
            }
            Err(_) => self.has_failed = true,
        }
    }

    fn pause(&mut self, device: &Device) {
        if std::mem::take(&mut self.is_counting) {
            if let Some(part) = self.parts.last() {
                unsafe { device.context.End(part) };
            }
        }
    }

    /// Adds up what the host has answered. Returns whether that is all.
    fn collect(&mut self, device: &Device, waits: bool) -> bool {
        let Some((_, size)) = host_kind(self.kind) else { return true };
        // One that still counts comes last.
        while self.parts.len() > self.is_counting as usize {
            let answer = match waits {
                true => wait(device, &self.parts[0], size).map(Some),
                false => read(device, &self.parts[0], size, false),
            };
            match answer {
                Ok(Some(answer)) => {
                    self.has_sum = true;
                    let sums = self.sum.iter_mut().zip(answer);
                    sums.for_each(|(sum, part)| *sum = sum.wrapping_add(part));
                }
                Ok(None) => return false,
                Err(_) => self.has_failed = true,
            }
            self.spare.push(self.parts.remove(0));
        }
        true
    }

    /// The answer as the guest wants it. `frequency` is how often the host's clock ticks each second.
    fn answer(&self, frequency: u64) -> Vec<u8> {
        let small = |val: u64| (val.min(u32::MAX as u64) as u32).to_le_bytes().to_vec();
        let large = |count: usize| self.sum[..count].iter().flat_map(|val| val.to_le_bytes()).collect();
        match self.kind {
            VISIBLE => small(self.sum[0]),
            TIME => {
                let time = self.sum[0] as u128 * BILLION as u128 / frequency.max(1) as u128;
                (time as u64).to_le_bytes().to_vec()
            }
            // Times are always in billionths of a second, and never jump.
            TIME_UNIT => [BILLION.to_le_bytes().to_vec(), small(0)].concat(),
            STATISTICS => large(LONGEST),
            VISIBLE_64 => large(1),
            kind if is_predicate(kind) => small((self.sum[0] != 0) as u64),
            _ => large(2),
        }
    }
}

/// What to do with a draw that depends on an answer
pub enum Choice {
    Draw,
    Skip,
    /// Let the graphics card decide, which may not know yet.
    Ask(ID3D11Predicate, bool),
}

impl Renderer {
    /// Finds out how often the host's clock ticks each second.
    fn find_frequency(&self) -> Result<u64> {
        const SIZE: u32 = 16;
        let query = make(&self.device, D3D11_QUERY_TIMESTAMP_DISJOINT, false)?;
        unsafe {
            self.device.context.Begin(&query);
            self.device.context.End(&query);
        }
        Ok(wait(&self.device, &query, SIZE)?[0])
    }

    pub(super) fn begin_query(&mut self, key: Key, kind: u32) {
        let device = &self.device;
        // An answer that nobody has waited for is of no use now.
        self.waiting.retain(|waiting| *waiting != key);
        let query = self.queries.entry(key).or_insert_with(|| Query::new(kind));
        if query.kind != kind {
            *query = Query::new(kind);
        }
        query.reset(device);
        query.is_active = ![TIME, TIME_UNIT].contains(&kind);
        self.active.retain(|active| *active != key);
        if query.is_active {
            self.active.push(key);
        }
    }

    pub(super) fn end_query(&mut self, key: Key, kind: u32, regions: &dyn Regions) -> Result<()> {
        // Some do not need a start.
        if self.queries.get(&key).is_none_or(|query| !query.is_active || query.kind != kind) {
            self.begin_query(key, kind);
        }
        if kind == TIME && self.frequency.is_none() {
            self.frequency = Some(self.find_frequency()?);
        }
        let Some(query) = self.queries.get_mut(&key) else { return Ok(()) };
        query.pause(&self.device);
        query.is_active = false;
        self.active.retain(|active| *active != key);
        if kind == TIME {
            let part = query.add(&self.device)?;
            unsafe { self.device.context.End(&part) };
        }
        self.waiting.push(key);
        if let Some((home, start)) = self.place_of_answer(key) {
            regions.write(home, start, &PENDING.to_le_bytes());
        }
        Ok(())
    }

    pub(super) fn forget_query(&mut self, key: Key) {
        if let Some(mut query) = self.queries.remove(&key) {
            query.pause(&self.device);
        }
        self.active.retain(|active| *active != key);
        self.waiting.retain(|waiting| *waiting != key);
    }

    pub(super) fn forget_queries_of(&mut self, context: u32) {
        let keys: Vec<_> = self.queries.keys().filter(|key| key.0 == context).copied().collect();
        keys.into_iter().for_each(|key| self.forget_query(key));
    }

    fn place_of_answer(&self, (context, id): Key) -> Option<(Home, usize)> {
        let entry = self.contexts.get(&context)?.entry(Kind::Query, id)?;
        Some((Home::Shared(entry[2]), entry[3] as usize))
    }

    /// Stops counting, as something is drawn that nobody has asked about.
    pub(super) fn pause_queries(&mut self) {
        for key in &self.active {
            if let Some(query) = self.queries.get_mut(key) {
                query.pause(&self.device);
            }
        }
    }

    /// Counts what is drawn for a context, and only that.
    pub(super) fn count_for(&mut self, context: u32) {
        for key in &self.active {
            let Some(query) = self.queries.get_mut(key) else { continue };
            if key.0 == context {
                query.resume(&self.device);
            } else {
                query.pause(&self.device);
            }
        }
    }

    /// Writes answers into the guest's memory. If told to wait, there are none left then.
    pub(super) fn give_answers(&mut self, waits: bool, regions: &dyn Regions) {
        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.retain(|key| {
            let Some(query) = self.queries.get_mut(key) else { return false };
            if !query.collect(&self.device, waits) {
                return true;
            }
            let answer = query.answer(self.frequency.unwrap_or(BILLION));
            let state = if query.has_failed { FAILED } else { SUCCEEDED };
            if query.has_failed {
                let kind = query.kind;
                self.complain(format!("got no answer to a question of kind {kind}"));
            }
            if let Some((home, start)) = self.place_of_answer(*key) {
                // The guest may look at any time, so the state comes last.
                regions.write(home, start.saturating_add(4), &answer);
                regions.write(home, start, &state.to_le_bytes());
            }
            false
        });
        self.waiting = waiting;
    }

    /// Decides whether to draw, if the guest wants that to depend on an answer.
    pub(super) fn choose(&mut self, context: &Context, id: u32) -> Choice {
        let (query, unwanted) = (context.get(PREDICATE), context.get(PREDICATE + 1) != 0);
        let Some(query) = self.queries.get_mut(&(id, query)) else { return Choice::Draw };
        if query.is_active || [TIME, TIME_UNIT, STATISTICS].contains(&query.kind) {
            return Choice::Draw;
        }
        if let ([part], false) = (&query.parts[..], query.has_sum) {
            if let Ok(predicate) = part.cast() {
                return Choice::Ask(predicate, unwanted);
            }
        }
        query.collect(&self.device, true);
        let is_unwanted = (query.sum[0] != 0) == unwanted;
        if is_unwanted && !query.has_failed { Choice::Skip } else { Choice::Draw }
    }
}
