//! An AC'97 sound card, as part of Intel's 82801AA board from 1999. Windows from 2000 to XP and Linux
//! have a driver for it.
//!
//! It has two parts, each with its own ports: the mixer chip ("codec"), and the controller, which
//! fetches samples from memory. There is no microphone, so recordings are silent.

use crate::clock;
use super::pci::{ConfigSpace, MORE_PORTS, Msi, PciDevice};
use super::sound_output::{Output, Pace, STEP, amplify, weaker_by};
use super::virtio_snd::Playback;
use crate::memory::GuestMemory;
use crate::wake::{Alarm, Waker};
use std::sync::Arc;
use std::time::Instant;

const COMMAND: usize = 0x04;
const COMMAND_PORTS: u16 = 1;
const MIXER_BAR: usize = 0x10;
const CONTROL_BAR: usize = 0x14;
const MIXER_PORTS: u32 = 256;
const CONTROL_PORTS: u32 = 64;

// Registers of the mixer chip
const RESET: usize = 0x00;
const MASTER_VOLUME: usize = 0x02;
const SAMPLES_VOLUME: usize = 0x18;
const RECORD_FROM: usize = 0x1A;
const RECORD_GAIN: usize = 0x1C;
const POWER: usize = 0x26;
const ABILITIES: usize = 0x28;
const FEATURES: usize = 0x2A;
const PLAY_RATE: usize = 0x2C;
const RECORD_RATE: usize = 0x32;
const MICROPHONE_RATE: usize = 0x34;
const MUTED: u16 = 1 << 15;
/// Other rates than the usual one
const ANY_RATE: u16 = 1 << 0;
const USUAL_RATE: u16 = 48_000;
/// The identity of a SigmaTel STAC9700, which old systems know
const IDENTITY: [u16; 2] = [0x8384, 0x7600];

// Registers of the controller. The first ones are there for each stream.
const STREAMS: usize = 3;
const STREAM_PORTS: u32 = 0x10;
const PLAY: usize = 1;
// The address of the list comes first.
const CURRENT: u32 = 0x4;
const LAST: u32 = 0x5;
const STATUS: u32 = 0x6;
const LEFT: u32 = 0x8;
const NEXT: u32 = 0xA;
const CONTROL: u32 = 0xB;
const GLOBAL_CONTROL: u32 = 0x2C;
const GLOBAL_STATUS: u32 = 0x30;
const MIXER_LOCK: u32 = 0x34;

const STATUS_HALTED: u8 = 1 << 0;
const STATUS_AT_LAST: u8 = 1 << 1;
const STATUS_LAST_DONE: u8 = 1 << 2;
const STATUS_DONE: u8 = 1 << 3;
/// Cleared by writing 1
const STATUS_EVENTS: u8 = 0x1C;
const CONTROL_RUN: u8 = 1 << 0;
const CONTROL_RESET: u8 = 1 << 1;
const CONTROL_TELL_LAST: u8 = 1 << 2;
const CONTROL_TELL_DONE: u8 = 1 << 4;
const GLOBAL_AWAKE: u32 = 1 << 1;
const GLOBAL_WAKE_UP: u32 = 1 << 2;
const GLOBAL_READY: u32 = 1 << 8;
/// Where the global status shows the interrupt of each stream
const GLOBAL_CAUSES: [u32; STREAMS] = [1 << 5, 1 << 6, 1 << 7];

/// One of the controller's streams: recording, playing, and the microphone
struct Stream {
    list: u32,
    current: u8,
    last: u8,
    next: u8,
    status: u8,
    control: u8,
    /// Where the rest of the current buffer is, and how many samples it has
    at: u32,
    left: u16,
    tells: bool,
    is_loaded: bool,
    pace: Pace,
}

impl Stream {
    fn new() -> Self {
        Self {
            list: 0,
            current: 0,
            last: 0,
            next: 0,
            status: STATUS_HALTED,
            control: 0,
            at: 0,
            left: 0,
            tells: false,
            is_loaded: false,
            pace: Pace::new(clock::now()),
        }
    }

    fn is_running(&self) -> bool {
        self.control & CONTROL_RUN != 0 && self.status & STATUS_HALTED == 0
    }

    /// Goes to the next buffer of the list.
    fn load(&mut self, mem: &GuestMemory) {
        const TELLS: u32 = 1 << 31;
        (self.current, self.next) = (self.next, (self.next + 1) % 32);
        let entry = self.list as u64 + self.current as u64 * 8;
        let mut words = [0; 8];
        if mem.contains(entry, 8) {
            mem.read_bytes(entry as usize, &mut words);
        }
        let word = |at: usize| u32::from_le_bytes(words[at..at + 4].try_into().unwrap());
        self.at = word(0) & !1;
        self.left = word(4) as u16;
        self.tells = word(4) & TELLS != 0;
        self.is_loaded = true;
    }

    fn start(&mut self, mem: &GuestMemory) {
        if !self.is_loaded {
            self.load(mem);
        }
        self.status &= !(STATUS_HALTED | STATUS_AT_LAST);
        self.pace = Pace::new(clock::now());
    }

    /// Goes on by up to `count` samples, and has `move_samples` do so with each part.
    fn advance(&mut self, mut count: u64, mem: &GuestMemory, mut move_samples: impl FnMut(u32, usize)) {
        loop {
            let part = count.min(self.left as u64) as u16;
            if part > 0 {
                move_samples(self.at, part as usize);
                self.at = self.at.wrapping_add(part as u32 * 2);
                self.left -= part;
                count -= part as u64;
            }
            if self.left > 0 {
                return;
            }
            if self.tells {
                self.status |= STATUS_DONE;
            }
            if self.current == self.last {
                self.status |= STATUS_LAST_DONE | STATUS_AT_LAST | STATUS_HALTED;
                self.is_loaded = false;
                return;
            }
            self.load(mem);
        }
    }

    fn has_cause(&self) -> bool {
        let is = |status, control| self.status & status != 0 && self.control & control != 0;
        is(STATUS_LAST_DONE, CONTROL_TELL_LAST) || is(STATUS_DONE, CONTROL_TELL_DONE)
    }

    fn read(&self, register: u32) -> u8 {
        match register {
            0..=3 => self.list.to_le_bytes()[register as usize],
            CURRENT => self.current,
            LAST => self.last,
            STATUS => self.status,
            LEFT => self.left as u8,
            0x9 => (self.left >> 8) as u8,
            NEXT => self.next,
            CONTROL => self.control,
            _ => 0,
        }
    }

    fn write(&mut self, register: u32, val: u8, mem: &GuestMemory) {
        match register {
            0..=3 => {
                let mut list = self.list.to_le_bytes();
                list[register as usize] = val;
                self.list = u32::from_le_bytes(list) & !7;
            }
            LAST => {
                self.last = val % 32;
                // It had to stop as there was nothing more to do.
                if self.control & CONTROL_RUN != 0 && self.status & STATUS_HALTED != 0 {
                    self.start(mem);
                }
            }
            STATUS => self.status &= !(val & STATUS_EVENTS),
            CONTROL if val & CONTROL_RESET != 0 => *self = Self::new(),
            CONTROL => {
                let did_run = self.control & CONTROL_RUN != 0;
                self.control = val & 0x1D;
                match (did_run, val & CONTROL_RUN != 0) {
                    (false, true) => self.start(mem),
                    (true, false) => self.status |= STATUS_HALTED,
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

pub struct Ac97 {
    config: ConfigSpace,
    mixer: [u16; 64],
    streams: [Stream; STREAMS],
    global_control: u32,
    is_locked: bool,
    output: Output,
    alarm: Alarm,
}

impl Ac97 {
    pub fn new(playback: Arc<Playback>, waker: Waker) -> Self {
        let mut config = ConfigSpace::new(0x8086, 0x2415, 0x04_0100);
        config.set_writable(COMMAND, &[0x05, 0x01]);
        config.set(0x06, &0x0280u16.to_le_bytes());
        config.set(MIXER_BAR, &[1]);
        config.set_writable(MIXER_BAR, &[0, 0xFF, 0xFF, 0xFF]);
        config.set(CONTROL_BAR, &[1]);
        config.set_writable(CONTROL_BAR, &[!(CONTROL_PORTS as u8 - 1), 0xFF, 0xFF, 0xFF]);
        config.set(0x2C, &[0x86, 0x80, 0, 0]);
        config.set_writable(0x3C, &[0xFF]);
        config.set(0x3D, &[1]); // Interrupt line A
        let mut card = Self {
            config,
            mixer: [0; 64],
            streams: std::array::from_fn(|_| Stream::new()),
            global_control: 0,
            is_locked: false,
            output: Output::new(playback),
            alarm: Alarm::new(waker),
        };
        card.reset_mixer();
        card
    }

    fn reset_mixer(&mut self) {
        self.mixer = [0; 64];
        for (register, val) in [
            (RESET, 0x6A90),
            (MASTER_VOLUME, MUTED),
            (0x04, MUTED),
            (0x06, MUTED),
            (0x0C, 0x8008),
            (0x0E, 0x8008),
            (0x10, 0x8808),
            (0x12, 0x8808),
            (0x14, 0x8808),
            (0x16, 0x8808),
            (SAMPLES_VOLUME, 0x8808),
            (RECORD_GAIN, MUTED),
            (POWER, 0x000F),
            (ABILITIES, ANY_RATE),
            (PLAY_RATE, USUAL_RATE),
            (RECORD_RATE, USUAL_RATE),
            (MICROPHONE_RATE, USUAL_RATE),
            (0x7C, IDENTITY[0]),
            (0x7E, IDENTITY[1]),
        ] {
            self.mixer[register / 2] = val;
        }
    }

    fn write_mixer(&mut self, register: usize, val: u16) {
        let now = &mut self.mixer[register / 2];
        match register {
            RESET => self.reset_mixer(),
            // The volumes have as many bits as there are steps.
            MASTER_VOLUME | 0x04 => *now = val & 0x9F1F,
            0x06 => *now = val & 0x801F,
            0x0A => *now = val & 0x801E,
            0x0C => *now = val & 0x801F,
            0x0E => *now = val & 0x805F,
            0x10..=SAMPLES_VOLUME => *now = val & 0x9F1F,
            RECORD_FROM => *now = val & 0x0707,
            RECORD_GAIN => *now = val & 0x8F0F,
            0x20 => *now = val & 0xF380,
            POWER => *now = val & 0xFF00 | *now & 0x000F,
            FEATURES => {
                *now = val & ANY_RATE;
                if val & ANY_RATE == 0 {
                    for register in [PLAY_RATE, RECORD_RATE, MICROPHONE_RATE] {
                        self.mixer[register / 2] = USUAL_RATE;
                    }
                }
            }
            PLAY_RATE | RECORD_RATE | MICROPHONE_RATE => {
                if self.mixer[FEATURES / 2] & ANY_RATE != 0 {
                    self.mixer[register / 2] = val.clamp(8000, USUAL_RATE);
                }
            }
            _ => {}
        }
    }

    /// How strong the samples are on the left and right side
    fn gains(&self) -> [f32; 2] {
        let [master, samples] = [MASTER_VOLUME, SAMPLES_VOLUME].map(|it| self.mixer[it / 2]);
        if (master | samples) & MUTED != 0 {
            return [0.0; 2];
        }
        [8, 0].map(|shift| {
            let steps = |volume: u16| (volume >> shift & 0x1F) as f32;
            // The samples can also be made louder than they are.
            weaker_by((steps(master) + steps(samples) - 8.0) * 1.5)
        })
    }

    /// The samples of a stream in one second, on all of its channels
    fn sample_rate(&self, stream: usize) -> u32 {
        let (register, channels) =
            [(RECORD_RATE, 2), (PLAY_RATE, 2), (MICROPHONE_RATE, 1)][stream];
        self.mixer[register / 2] as u32 * channels
    }

    /// Moves all samples that are due by now.
    fn advance(&mut self, mem: &GuestMemory) {
        let now = clock::now();
        let gains = self.gains();
        let mut next: Option<Instant> = None;
        for index in 0..STREAMS {
            let rate = self.sample_rate(index);
            let stream = &mut self.streams[index];
            if !stream.is_running() {
                continue;
            }
            // Left and right belong together.
            let count = stream.pace.due(rate, now) & !1;
            stream.pace.advance(count);
            let mut samples = Vec::new();
            stream.advance(count, mem, |at, count| {
                let mut bytes = vec![0; count * 2];
                if !mem.contains(at as u64, bytes.len() as u64) {
                    return;
                }
                if index != PLAY {
                    return mem.write_bytes(at as usize, &bytes);
                }
                mem.read_bytes(at as usize, &mut bytes);
                samples.extend(bytes.chunks(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])));
            });
            if index == PLAY && !samples.is_empty() {
                let sides = gains.into_iter().cycle();
                samples.iter_mut().zip(sides).for_each(|(it, gain)| *it = amplify(*it, gain));
                self.output.play(rate / 2, &samples);
            }
            if stream.is_running() {
                let step = STEP.as_millis() as u64 * rate as u64 / 1000;
                let time = stream.pace.time_of(step.min(stream.left as u64).max(2), rate);
                next = Some(next.map_or(time, |next| next.min(time)));
            }
        }
        let rest = self.output.rest(now);
        if let Some(time) = next.or(rest) {
            self.alarm.set(time);
        }
    }

    fn global_status(&self) -> u32 {
        let causes = self.streams.iter().zip(GLOBAL_CAUSES);
        let causes = causes.filter(|(stream, _)| stream.has_cause()).map(|(_, bit)| bit);
        GLOBAL_READY | causes.sum::<u32>()
    }

    fn read_control(&mut self, port: u32) -> u8 {
        let byte = |val: u32, first: u32| val.to_le_bytes()[(port - first) as usize];
        match port {
            0..GLOBAL_CONTROL if port / STREAM_PORTS < STREAMS as u32 => {
                self.streams[(port / STREAM_PORTS) as usize].read(port % STREAM_PORTS)
            }
            GLOBAL_CONTROL..GLOBAL_STATUS => byte(self.global_control, GLOBAL_CONTROL),
            GLOBAL_STATUS..MIXER_LOCK => byte(self.global_status(), GLOBAL_STATUS),
            // Whoever reads this may use the mixer next.
            MIXER_LOCK => std::mem::replace(&mut self.is_locked, true) as u8,
            _ => 0,
        }
    }

    fn write_control(&mut self, port: u32, val: u8, mem: &GuestMemory) {
        match port {
            0..GLOBAL_CONTROL if port / STREAM_PORTS < STREAMS as u32 => {
                self.streams[(port / STREAM_PORTS) as usize].write(port % STREAM_PORTS, val, mem);
            }
            GLOBAL_CONTROL..GLOBAL_STATUS => {
                let mut bytes = self.global_control.to_le_bytes();
                bytes[(port - GLOBAL_CONTROL) as usize] = val;
                let control = u32::from_le_bytes(bytes);
                if port == GLOBAL_CONTROL && control & GLOBAL_AWAKE == 0 {
                    self.reset_mixer();
                    self.streams.iter_mut().for_each(|stream| *stream = Stream::new());
                }
                self.global_control = control & !GLOBAL_WAKE_UP; // Done at once
            }
            _ => {}
        }
    }
}

impl PciDevice for Ac97 {
    fn config(&mut self) -> &mut ConfigSpace {
        &mut self.config
    }

    fn window_size(&self) -> u32 {
        0
    }

    fn set_window(&mut self, _address: u32) {}

    fn window(&self) -> Option<u32> {
        None
    }

    fn read(&mut self, _offset: u32, _size: u8) -> u64 {
        u64::MAX
    }

    fn write(&mut self, _offset: u32, _size: u8, _val: u64, _mem: &GuestMemory) {}

    fn poll(&mut self, mem: &GuestMemory) {
        self.advance(mem);
    }

    fn take_msi(&mut self) -> Option<Msi> {
        None
    }

    fn pulls_line(&self) -> bool {
        self.streams.iter().any(Stream::has_cause)
    }

    fn ports(&self) -> Option<u16> {
        let is_on = self.config.read_u16(COMMAND) & COMMAND_PORTS != 0;
        is_on.then(|| self.config.read_u16(CONTROL_BAR) & !1)
    }

    fn set_ports(&mut self, first: u16) {
        self.config.set(CONTROL_BAR, &(first | 1).to_le_bytes());
    }

    fn port_count(&self) -> u32 {
        CONTROL_PORTS
    }

    fn more_ports(&self) -> Option<u16> {
        let is_on = self.config.read_u16(COMMAND) & COMMAND_PORTS != 0;
        is_on.then(|| self.config.read_u16(MIXER_BAR) & !1)
    }

    fn set_more_ports(&mut self, first: u16) {
        self.config.set(MIXER_BAR, &(first | 1).to_le_bytes());
    }

    fn more_port_count(&self) -> u32 {
        MIXER_PORTS
    }

    fn catch_up(&mut self, mem: &GuestMemory) {
        self.advance(mem);
    }

    fn read_port(&mut self, offset: u32, size: u8) -> u32 {
        if let Some(register) = offset.checked_sub(MORE_PORTS) {
            self.is_locked = false;
            let val = self.mixer.get(register as usize / 2).copied().unwrap_or(0);
            return (val >> (register % 2 * 8)) as u32;
        }
        let ports = (offset..offset + size as u32).rev();
        ports.fold(0, |val, port| val << 8 | self.read_control(port) as u32)
    }

    fn write_port(&mut self, offset: u32, size: u8, val: u32, mem: &GuestMemory) {
        self.advance(mem);
        if let Some(register) = offset.checked_sub(MORE_PORTS) {
            self.is_locked = false;
            if size == 2 && register % 2 == 0 && register < 0x80 {
                self.write_mixer(register as usize, val as u16);
            }
            return;
        }
        for (port, val) in (offset..).zip(val.to_le_bytes()).take(size as usize) {
            self.write_control(port, val, mem);
        }
        self.advance(mem); // Sets the alarm
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;

    const PLAY_PORTS: u32 = PLAY as u32 * STREAM_PORTS;
    const MIXER: u32 = MORE_PORTS;
    const LIST_AT: usize = 0x1000;
    const SAMPLES_AT: usize = 0x2000;

    fn bench() -> (Ac97, Arc<Playback>, GuestMemory) {
        let waker = Waker::new(&Arc::default(), 0);
        let playback = Playback::new(waker.clone());
        (Ac97::new(Arc::clone(&playback), waker), playback, GuestMemory::for_tests(0x10000))
    }

    fn fill_list(mem: &GuestMemory, count: usize, samples: u32) {
        for i in 0..count {
            mem.write_u32(LIST_AT + i * 8, SAMPLES_AT as u32);
            mem.write_u32(LIST_AT + i * 8 + 4, 1 << 31 | samples);
        }
        mem.write_bytes(SAMPLES_AT, &[0, 0x10].repeat(samples as usize));
    }

    #[test]
    fn plays_a_list_of_buffers_at_the_right_pace() {
        let (mut card, playback, mem) = bench();
        fill_list(&mem, 3, 1920); // 20 ms each
        card.write_port(MIXER + 0x02, 2, 0, &mem);
        card.write_port(MIXER + 0x18, 2, 0x0808, &mem);
        card.write_port(PLAY_PORTS, 4, LIST_AT as u32, &mem);
        card.write_port(PLAY_PORTS + LAST, 1, 2, &mem);
        let start = Instant::now();
        let run = CONTROL_RUN | CONTROL_TELL_DONE;
        card.write_port(PLAY_PORTS + CONTROL, 1, run as u32, &mem);
        assert!(!card.pulls_line());
        while card.streams[PLAY].is_running() {
            sleep(Duration::from_millis(1));
            card.catch_up(&mem);
        }
        let time = start.elapsed().as_millis();
        assert!((59..120).contains(&time), "{time} ms");
        assert!(card.pulls_line());
        assert_eq!(card.read_port(GLOBAL_STATUS, 4), GLOBAL_READY | GLOBAL_CAUSES[PLAY]);
        let events = STATUS_LAST_DONE | STATUS_DONE;
        let status = events | STATUS_AT_LAST | STATUS_HALTED;
        assert_eq!(card.read_port(PLAY_PORTS + STATUS, 2), status as u32);
        card.write_port(PLAY_PORTS + STATUS, 2, events as u32, &mem);
        assert!(!card.pulls_line());
        // With the usual volume the samples stay as they are.
        assert_eq!(playback.playing(), Some(super::super::virtio_snd::Format { rate: 48_000, channels: 2 }));
        let mut output = [0; 1920];
        assert_eq!(playback.take(&mut output), 1920);
        assert!(output.chunks(2).all(|pair| pair == [0, 0x10]));
        // Another entry makes it go on.
        card.write_port(PLAY_PORTS + LAST, 1, 3, &mem);
        assert_eq!(card.read_port(PLAY_PORTS + CURRENT, 1), 3);
    }

    #[test]
    fn a_pause_keeps_the_place() {
        let (mut card, _, mem) = bench();
        fill_list(&mem, 2, 0x8000 / 2);
        card.write_port(PLAY_PORTS, 4, LIST_AT as u32, &mem);
        card.write_port(PLAY_PORTS + LAST, 1, 1, &mem);
        card.write_port(PLAY_PORTS + CONTROL, 1, CONTROL_RUN as u32, &mem);
        sleep(Duration::from_millis(10));
        card.catch_up(&mem);
        card.write_port(PLAY_PORTS + CONTROL, 1, 0, &mem);
        let left = card.read_port(PLAY_PORTS + LEFT, 2);
        assert!(left < 0x4000 - 900);
        sleep(Duration::from_millis(5));
        card.catch_up(&mem);
        assert_eq!(card.read_port(PLAY_PORTS + LEFT, 2), left);
        card.write_port(PLAY_PORTS + CONTROL, 1, CONTROL_RUN as u32, &mem);
        assert_eq!(card.read_port(PLAY_PORTS + CURRENT, 1), 0);
        card.write_port(PLAY_PORTS + CONTROL, 1, CONTROL_RESET as u32, &mem);
        assert_eq!(card.read_port(PLAY_PORTS + CONTROL, 1), 0);
    }

    #[test]
    fn drivers_find_the_mixer() {
        let (mut card, _, mem) = bench();
        assert_eq!(card.read_port(MIXER + 0x7C, 2), 0x8384);
        // Rates can only be set once that is switched on.
        card.write_port(MIXER + 0x2C, 2, 44_100, &mem);
        assert_eq!(card.read_port(MIXER + 0x2C, 2), 48_000);
        card.write_port(MIXER + 0x2A, 2, 1, &mem);
        card.write_port(MIXER + 0x2C, 2, 44_100, &mem);
        assert_eq!(card.sample_rate(PLAY), 88_200);
        assert_eq!(card.gains(), [0.0; 2]);
        card.write_port(MIXER + 0x02, 2, 0x3F00, &mem);
        assert_eq!(card.read_port(MIXER + 0x02, 2), 0x1F00);
        assert_eq!((card.read_port(MIXER_LOCK, 1), card.read_port(MIXER_LOCK, 1)), (0, 1));
        card.read_port(MIXER, 2);
        assert_eq!(card.read_port(MIXER_LOCK, 1), 0);
        // Waking the chip up is done at once, a reset forgets everything.
        card.write_port(GLOBAL_CONTROL, 4, GLOBAL_AWAKE | GLOBAL_WAKE_UP, &mem);
        assert_eq!(card.read_port(GLOBAL_CONTROL, 4), GLOBAL_AWAKE);
        card.write_port(GLOBAL_CONTROL, 4, 0, &mem);
        assert_eq!(card.read_port(MIXER + 0x02, 2), 0x8000);
    }

    #[test]
    fn empty_buffers_do_not_hang_it() {
        let (mut card, _, mem) = bench();
        fill_list(&mem, 32, 0);
        card.write_port(PLAY_PORTS, 4, LIST_AT as u32, &mem);
        card.write_port(PLAY_PORTS + LAST, 1, 31, &mem);
        card.write_port(PLAY_PORTS + CONTROL, 1, CONTROL_RUN as u32, &mem);
        assert!(!card.streams[PLAY].is_running());
    }
}
