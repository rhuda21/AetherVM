//! The newer way to give commands to VMware's graphics card. The guest writes many of them somewhere
//! in its memory, puts a header in front, and tells the card only where that is. Once the card is
//! done, it says so in the header.

use super::svga_memory::{SharedMemory, move_bytes, PAGE};
use crate::memory::GuestMemory;
use std::collections::VecDeque;

pub const HEADER_SIZE: u64 = 64;
/// In bytes, for the commands of one buffer
const LARGEST: u32 = 512 << 10;
const MOST_WAITING: usize = 32;

const STATUS: usize = 0;
const ERROR_OFFSET: usize = 4;

/// What becomes of a buffer
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Done = 1,
    QueueFull = 2,
    CommandError = 3,
    HeaderError = 4,
    Preempted = 5,
    Refused = 6,
}

/// Where the commands are and what else the guest says about them
pub struct Header {
    address: usize,
    id: u64,
    flags: u32,
    length: u32,
    /// An address, or the number of a piece of shared memory with a place there
    place: u64,
    /// Where the first command is
    pub first: u32,
    context: u32,
}

impl Header {
    /// `address` must be one that the guest has memory at.
    pub fn read(address: u64, mem: &GuestMemory) -> Self {
        let mut bytes = [0; HEADER_SIZE as usize];
        mem.read_bytes(address as usize, &mut bytes);
        let number = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let long = |at: usize| number(at) as u64 | (number(at + 4) as u64) << 32;
        Self {
            address: address as usize,
            id: long(8),
            flags: number(16),
            length: number(20),
            place: long(24),
            first: number(32),
            context: number(36),
        }
    }

    pub fn wants_event(&self) -> bool {
        const NO_EVENT: u32 = 1 << 0;
        self.flags & NO_EVENT == 0
    }

    /// The context for DirectX 10 and 11 that the commands are for, if there is one
    pub fn context(&self) -> Option<u32> {
        const HAS_CONTEXT: u32 = 1 << 1;
        (self.flags & HAS_CONTEXT != 0).then_some(self.context)
    }

    /// Tells the guest what became of the buffer. `at` is where a wrong command starts.
    pub fn answer(&self, status: Status, at: u32, mem: &GuestMemory) {
        if status == Status::CommandError {
            mem.write_u32(self.address + ERROR_OFFSET, at);
        }
        // The guest may look at once, so this comes last.
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        mem.write_u32(self.address + STATUS, status as u32);
    }

    /// Reads all commands, or returns `None` if there cannot be any.
    pub fn commands(&self, shared: &SharedMemory, mem: &GuestMemory) -> Option<Vec<u32>> {
        const IN_SHARED_MEMORY: u32 = 1 << 2;
        let is_fine = self.length <= LARGEST && self.length % 4 == 0;
        if !is_fine || self.first % 4 != 0 || self.first > self.length {
            return None;
        }
        let mut bytes = vec![0; self.length as usize];
        let is_read = if self.flags & IN_SHARED_MEMORY != 0 {
            let (id, start) = (self.place as u32, (self.place >> 32) as usize);
            shared.move_bytes(id, start, &mut bytes, false, mem)
        } else {
            let (first, start) = (self.place / PAGE as u64, self.place as usize % PAGE);
            move_bytes(|i| first.checked_add(i as u64), start, &mut bytes, false, mem)
        };
        let word = |word: &[u8]| u32::from_le_bytes(word.try_into().unwrap());
        is_read.then(|| bytes.chunks_exact(4).map(word).collect())
    }
}

/// The buffers that wait for their turn, by the addresses of their headers
#[derive(Default)]
pub struct Queue {
    waiting: VecDeque<u64>,
    /// After a mistake, until the guest starts the card again
    is_stopped: bool,
}

impl Queue {
    /// Returns whether there is room.
    pub fn add(&mut self, address: u64) -> bool {
        let has_room = self.waiting.len() < MOST_WAITING;
        if has_room {
            self.waiting.push_back(address);
        }
        has_room
    }

    pub fn take(&mut self) -> Option<u64> {
        if self.is_stopped { None } else { self.waiting.pop_front() }
    }

    pub fn stop(&mut self) {
        self.is_stopped = true;
    }

    /// Runs commands to the queue itself. Returns where a wrong one starts, if there is any.
    pub fn control(&mut self, commands: &[u32], first: u32, mem: &GuestMemory) -> Result<(), u32> {
        const NOTHING: u32 = 0;
        const START_OR_STOP: u32 = 1;
        const PREEMPT: u32 = 2;
        const ONLY_QUEUE: u32 = 0;
        let mut at = first as usize / 4;
        while at < commands.len() {
            at += match commands[at..] {
                [NOTHING, ..] => 1,
                [START_OR_STOP, is_on, ONLY_QUEUE, ..] => {
                    self.is_stopped = is_on == 0;
                    3
                }
                [PREEMPT, ONLY_QUEUE, keeps_nameless, ..] => {
                    self.waiting.retain(|&address| {
                        let header = Header::read(address, mem);
                        let stays = keeps_nameless != 0 && header.id == 0;
                        if !stays {
                            header.answer(Status::Preempted, 0, mem);
                        }
                        stays
                    });
                    3
                }
                _ => return Err(at as u32 * 4),
            };
        }
        Ok(())
    }
}
