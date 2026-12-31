//! Creative's Sound Blaster 16 from 1992, for systems from before Windows 2000 and for DOS games. It
//! is not on the PCI bus, but at fixed ports.
//!
//! This is its part for recorded sound (the "DSP") and its mixer. The music synthesizer (OPL3) and
//! the MIDI port are missing: their ports answer nothing, so programs do not look for them. There is
//! no microphone, so recordings are silent.

use crate::clock;
use super::dma::Dma;
use super::sound_output::{Output, Pace, STEP, amplify, weaker_by};
use super::virtio_snd::Playback;
use crate::memory::GuestMemory;
use crate::wake::{Alarm, Waker};
use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::sync::Arc;

pub const FIRST_PORT: u16 = 0x220;
pub const PORT_COUNT: u8 = 16;
const PORTS: RangeInclusive<u16> = FIRST_PORT..=FIRST_PORT + PORT_COUNT as u16 - 1;
/// What the card uses unless the system chooses something else
pub const USUAL_LINE: usize = 5;
pub const USUAL_CHANNELS: [usize; 2] = [1, 5];

// Ports
const MIXER_SELECT: u16 = 0x4;
const MIXER_DATA: u16 = 0x5;
const RESET: u16 = 0x6;
const READ: u16 = 0xA;
const COMMAND: u16 = 0xC;
const READ_STATUS: u16 = 0xE;
const DONE_16: u16 = 0xF;

/// The version of the first models
const VERSION: [u8; 2] = [4, 5];
const READY: u8 = 0xAA;
const COPYRIGHT: &[u8] = b"COPYRIGHT (C) CREATIVE TECHNOLOGY LTD, 1992.\0";
const RATES: RangeInclusive<u32> = 5000..=44_100;

// Mixer registers
const MIXER_RESET: usize = 0x00;
const MASTER: usize = 0x30;
const VOICE: usize = 0x32;
const OUTPUT_GAIN: usize = 0x41;
const LINE_CHOICE: usize = 0x80;
const CHANNEL_CHOICE: usize = 0x81;
const LINE_CAUSE: usize = 0x82;
/// The interrupt lines that can be chosen, by the bit for them. Line 2 has long been 9.
const LINES: [usize; 4] = [9, 5, 7, 10];
/// The volumes of older cards, which are parts of the newer ones for left and right
const OLD_VOLUMES: [(usize, usize); 5] =
    [(0x04, VOICE), (0x22, MASTER), (0x26, 0x34), (0x28, 0x36), (0x2E, 0x38)];

/// A block of samples on its way
#[derive(Clone, Copy, Debug, PartialEq)]
struct Transfer {
    is_16: bool,
    is_stereo: bool,
    is_signed: bool,
    is_input: bool,
    /// Only passes the time of so many samples
    is_pause: bool,
    /// Compressed samples of old games, of which so many are in a byte. They cannot be heard.
    in_a_byte: u32,
    /// Whether the next block follows by itself
    repeats: bool,
    /// The samples of a block, and how many of them are left. Left and right count as two.
    block: u32,
    left: u32,
    is_paused: bool,
}

impl Transfer {
    fn new(block: u32) -> Self {
        Self {
            is_16: false,
            is_stereo: false,
            is_signed: false,
            is_input: false,
            is_pause: false,
            in_a_byte: 1,
            repeats: false,
            block,
            left: block,
            is_paused: false,
        }
    }

    fn channels(&self) -> u32 {
        1 + self.is_stereo as u32
    }
}

pub struct SoundBlaster {
    dma: Dma,
    mixer: [u8; 256],
    selected: usize,
    is_resetting: bool,
    /// A command that still waits for the rest of its parameters
    command: Vec<u8>,
    answers: VecDeque<u8>,
    last_answer: u8,
    test: u8,
    speaker_is_on: bool,
    /// The number of samples per second on each channel, or with left and right together
    rate: u32,
    rate_is_for_all: bool,
    old_block: u32,
    transfer: Option<Transfer>,
    pace: Pace,
    /// Whether an interrupt waits, after blocks with 8 and with 16 bits
    is_done: [bool; 2],
    /// An interrupt line that was used before
    left_line: Option<usize>,
    output: Output,
    alarm: Alarm,
}

impl SoundBlaster {
    pub fn new(playback: Arc<Playback>, waker: Waker) -> Self {
        let mut card = Self {
            dma: Dma::new(),
            mixer: [0; 256],
            selected: 0,
            is_resetting: false,
            command: Vec::new(),
            answers: VecDeque::new(),
            last_answer: 0xFF,
            test: 0,
            speaker_is_on: false,
            rate: 11_025,
            rate_is_for_all: false,
            old_block: 1,
            transfer: None,
            pace: Pace::new(clock::now()),
            is_done: [false; 2],
            left_line: None,
            output: Output::new(playback),
            alarm: Alarm::new(waker),
        };
        card.mixer[LINE_CHOICE] = 1 << 1;
        card.mixer[CHANNEL_CHOICE] = USUAL_CHANNELS.iter().map(|channel| 1 << channel).sum();
        card.reset_mixer();
        card
    }

    pub fn claims_port(port: u16) -> bool {
        PORTS.contains(&port) || Dma::claims_port(port)
    }

    /// The interrupt lines to change, and whether they are high
    pub fn lines(&mut self) -> impl Iterator<Item = (usize, bool)> + use<> {
        let left = self.left_line.take().map(|line| (line, false));
        let line = (self.line(), self.is_done.contains(&true));
        left.into_iter().chain([line])
    }

    fn line(&self) -> usize {
        let choice = self.mixer[LINE_CHOICE] as usize;
        LINES.iter().enumerate().find(|(i, _)| choice >> i & 1 != 0).map_or(USUAL_LINE, |it| *it.1)
    }

    /// The DMA channel for blocks with 8 or 16 bits
    fn channel(&self, is_16: bool) -> Option<usize> {
        let choice = self.mixer[CHANNEL_CHOICE];
        let find = |channels: &[usize]| channels.iter().copied().find(|it| choice >> it & 1 != 0);
        let narrow = find(&[0, 1, 3]);
        if is_16 { find(&[5, 6, 7]).or(narrow) } else { narrow }
    }

    fn reset_mixer(&mut self) {
        const USUAL: u8 = 24 << 3;
        let choices = [LINE_CHOICE, CHANNEL_CHOICE].map(|register| self.mixer[register]);
        self.mixer = [0; 256];
        self.mixer[MASTER..0x36].fill(USUAL);
        self.mixer[0x3C] = 0x1F;
        self.mixer[0x3D] = 0x15;
        self.mixer[0x3E] = 0x0B;
        self.mixer[0x44..0x48].fill(0x80);
        [self.mixer[LINE_CHOICE], self.mixer[CHANNEL_CHOICE]] = choices;
    }

    fn read_mixer(&self) -> u8 {
        if self.selected == LINE_CAUSE {
            const VERSION: u8 = 2 << 4;
            return VERSION | self.is_done[0] as u8 | (self.is_done[1] as u8) << 1;
        }
        match OLD_VOLUMES.iter().find(|known| known.0 == self.selected) {
            Some(&(_, new)) => self.mixer[new] & 0xF0 | self.mixer[new + 1] >> 4,
            None => self.mixer[self.selected],
        }
    }

    fn write_mixer(&mut self, val: u8) {
        if let Some(&(_, new)) = OLD_VOLUMES.iter().find(|known| known.0 == self.selected) {
            const HALF: u8 = 1 << 3;
            self.mixer[new] = val & 0xF0 | HALF;
            self.mixer[new + 1] = val << 4 | HALF;
            return;
        }
        match self.selected {
            MIXER_RESET => self.reset_mixer(),
            LINE_CAUSE => {}
            LINE_CHOICE => {
                let before = self.line();
                self.mixer[LINE_CHOICE] = val & 0x0F;
                if self.line() != before {
                    self.left_line = Some(before);
                }
            }
            CHANNEL_CHOICE => self.mixer[CHANNEL_CHOICE] = val & 0xEB,
            selected => self.mixer[selected] = val,
        }
    }

    /// How strong the samples are on the left and right side
    fn gains(&self) -> [f32; 2] {
        [0, 1].map(|side| {
            let steps = |register: usize| 31 - (self.mixer[register + side] >> 3);
            let (master, voice) = (steps(MASTER), steps(VOICE));
            if master == 31 || voice == 31 {
                return 0.0;
            }
            let louder = (self.mixer[OUTPUT_GAIN + side] >> 6) as f32 * 6.0;
            weaker_by((master + voice) as f32 * 2.0 - louder)
        })
    }

    fn reset(&mut self) {
        self.stop();
        self.command.clear();
        self.answers.clear();
        self.speaker_is_on = false;
        self.is_done = [false; 2];
        self.old_block = 1;
    }

    fn stop(&mut self) {
        self.transfer = None;
    }

    fn start(&mut self, transfer: Transfer) {
        self.transfer = Some(transfer);
        self.pace = Pace::new(clock::now());
    }

    fn pause(&mut self, is_16: bool, is_paused: bool) {
        if let Some(transfer) = self.transfer.as_mut().filter(|it| it.is_16 == is_16) {
            transfer.is_paused = is_paused;
            self.pace = Pace::new(clock::now());
        }
    }

    /// Whether the blocks with this size should end after the current one
    fn end_repeating(&mut self, is_16: bool) {
        if let Some(transfer) = self.transfer.as_mut().filter(|it| it.is_16 == is_16) {
            transfer.repeats = false;
        }
    }

    /// Takes a byte of a command, and carries it out once it is complete.
    fn write_command(&mut self, val: u8) {
        self.command.push(val);
        let command = self.command[0];
        let parameters = match command {
            0x10 | 0x38 | 0x40 | 0x04 | 0x0F | 0xE0 | 0xE2 | 0xE4 | 0xF9 => 1,
            0x05 | 0x0E | 0x14..=0x17 | 0x24 | 0x41 | 0x42 | 0x48 | 0x74..=0x77 | 0x80 => 2,
            0xB0..=0xCF => 3,
            _ => 0,
        };
        if self.command.len() <= parameters {
            return;
        }
        let bytes = std::mem::take(&mut self.command);
        // Their number is always given as one less.
        let count = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]) as u32 + 1;
        let old = Transfer::new(self.old_block);
        match command {
            0x14 | 0x15 => self.start(Transfer::new(count(1))),
            0x91 => self.start(old),
            0x1C | 0x90 => self.start(Transfer { repeats: true, ..old }),
            0x24 => self.start(Transfer { is_input: true, ..Transfer::new(count(1)) }),
            0x99 => self.start(Transfer { is_input: true, ..old }),
            0x2C | 0x98 => self.start(Transfer { is_input: true, repeats: true, ..old }),
            0x16 | 0x17 => self.start(compressed(4, count(1))),
            0x74 | 0x75 => self.start(compressed(2, count(1))),
            0x76 | 0x77 => self.start(compressed(3, count(1))),
            0x1F => self.start(Transfer { repeats: true, ..compressed(4, self.old_block) }),
            0x7D => self.start(Transfer { repeats: true, ..compressed(2, self.old_block) }),
            0x7F => self.start(Transfer { repeats: true, ..compressed(3, self.old_block) }),
            0x80 => self.start(Transfer { is_pause: true, ..Transfer::new(count(1)) }),
            0x20 => self.answers.push_back(0x80), // Silence
            0x40 => {
                self.rate = 1_000_000 / (256 - bytes[1] as u32);
                self.rate_is_for_all = true;
            }
            0x41 | 0x42 => {
                self.rate = u16::from_be_bytes([bytes[1], bytes[2]]) as u32;
                self.rate_is_for_all = false;
            }
            0x48 => self.old_block = count(1),
            0xB0..=0xCF => {
                let mode = bytes[1];
                self.start(Transfer {
                    is_16: command < 0xC0,
                    is_input: command & 8 != 0,
                    repeats: command & 4 != 0,
                    is_stereo: mode & 0x20 != 0,
                    is_signed: mode & 0x10 != 0,
                    ..Transfer::new(count(2))
                });
            }
            0xD0 => self.pause(false, true),
            0xD4 => self.pause(false, false),
            0xD5 => self.pause(true, true),
            0xD6 => self.pause(true, false),
            0xD1 => self.speaker_is_on = true,
            0xD3 => self.speaker_is_on = false,
            0xD8 => self.answers.push_back(if self.speaker_is_on { 0xFF } else { 0 }),
            0xD9 => self.end_repeating(true),
            0xDA => self.end_repeating(false),
            0xE0 => self.answers.push_back(!bytes[1]),
            0xE1 => self.answers.extend(VERSION),
            0xE3 => self.answers.extend(COPYRIGHT),
            0xE4 => self.test = bytes[1],
            0xE8 => self.answers.push_back(self.test),
            0xF2 => self.is_done[0] = true,
            0xF3 => self.is_done[1] = true,
            0x0F | 0xF8 | 0xF9 => self.answers.push_back(0),
            _ => {}
        }
    }

    /// Moves the samples that are due by now, but not beyond the end of a block. So the system can
    /// see each end.
    fn advance(&mut self, mem: &GuestMemory) {
        let now = clock::now();
        let mut next = self.output.rest(now);
        if let Some(transfer) = self.transfer.filter(|transfer| !transfer.is_paused) {
            let channels = transfer.channels();
            let own = if self.rate_is_for_all { self.rate / channels } else { self.rate };
            let own = own.clamp(*RATES.start(), *RATES.end());
            let rate = (own * channels / transfer.in_a_byte).max(1);
            let due = self.pace.due(rate, now).min(transfer.left as u64) as u32;
            // Left and right belong together, unless one is left alone at the end.
            let due = if due == transfer.left { due } else { due / channels * channels };
            let moved = self.move_samples(transfer, due, own, mem);
            if moved < due {
                // The system has not prepared the DMA channel yet.
                self.pace = Pace::new(now);
            } else {
                self.pace.advance(moved as u64);
            }
            let left = transfer.left - moved;
            let transfer = Transfer { left, ..transfer };
            self.transfer = Some(transfer);
            if left == 0 {
                self.is_done[transfer.is_16 as usize] = true;
                let again = Transfer { left: transfer.block, ..transfer };
                self.transfer = transfer.repeats.then_some(again);
            }
            if let Some(transfer) = self.transfer {
                let step = (rate as u64 * STEP.as_millis() as u64 / 1000).max(channels as u64);
                next = Some(self.pace.time_of(step.min(transfer.left as u64), rate));
            }
        }
        if let Some(time) = next {
            self.alarm.set(time);
        }
    }

    /// Returns how many samples could be moved.
    fn move_samples(&mut self, transfer: Transfer, count: u32, rate: u32, mem: &GuestMemory) -> u32 {
        if transfer.is_pause || count == 0 {
            return count;
        }
        let Some(channel) = self.channel(transfer.is_16) else { return 0 };
        let size = 1 + transfer.is_16 as usize;
        let bytes = count as usize * size;
        if transfer.is_input {
            let silence: &[u8] = match (transfer.is_16, transfer.is_signed) {
                (_, true) => &[0],
                (false, false) => &[0x80],
                (true, false) => &[0, 0x80],
            };
            return (self.dma.fill(channel, bytes, silence, mem) / size) as u32;
        }
        let data = self.dma.fetch(channel, bytes, mem);
        if transfer.in_a_byte == 1 && !data.is_empty() {
            let flip = if transfer.is_signed { 0 } else { i16::MIN };
            let sample = |bytes: &[u8]| match *bytes {
                [low, high] => i16::from_le_bytes([low, high]) ^ flip,
                _ => (bytes[0] as i16) << 8 ^ flip,
            };
            let gains = self.gains();
            let mut samples = Vec::with_capacity(data.len() * 2);
            for frame in data.chunks(size * transfer.channels() as usize) {
                let left = sample(&frame[..size.min(frame.len())]);
                let right = frame.get(size..size * 2).map_or(left, sample);
                samples.extend([amplify(left, gains[0]), amplify(right, gains[1])]);
            }
            self.output.play(rate, &samples);
        }
        (data.len() / size) as u32
    }

    /// Carries on when the alarm rings.
    pub fn poll(&mut self, mem: &GuestMemory) {
        self.advance(mem);
    }

    pub fn read(&mut self, port: u16, mem: &GuestMemory) -> u8 {
        self.advance(mem);
        if !PORTS.contains(&port) {
            return self.dma.read(port);
        }
        const NOT_BUSY: u8 = 0x7F;
        match port - FIRST_PORT {
            MIXER_SELECT => self.selected as u8,
            MIXER_DATA => self.read_mixer(),
            READ => {
                self.last_answer = self.answers.pop_front().unwrap_or(self.last_answer);
                self.last_answer
            }
            COMMAND => NOT_BUSY,
            READ_STATUS => {
                self.is_done[0] = false;
                NOT_BUSY | (!self.answers.is_empty() as u8) << 7
            }
            DONE_16 => {
                self.is_done[1] = false;
                0xFF
            }
            _ => 0xFF,
        }
    }

    pub fn write(&mut self, port: u16, val: u8, mem: &GuestMemory) {
        self.advance(mem);
        if !PORTS.contains(&port) {
            self.dma.write(port, val);
            return;
        }
        match port - FIRST_PORT {
            MIXER_SELECT => self.selected = val as usize,
            MIXER_DATA => self.write_mixer(val),
            RESET => {
                let is_resetting = val & 1 != 0;
                if self.is_resetting && !is_resetting {
                    self.reset();
                    self.answers.push_back(READY);
                }
                self.is_resetting = is_resetting;
            }
            COMMAND => self.write_command(val),
            _ => {}
        }
        self.advance(mem); // Sets the alarm
    }
}

fn compressed(in_a_byte: u32, block: u32) -> Transfer {
    Transfer { in_a_byte, ..Transfer::new(block) }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;
    use super::super::dma::tests::set_up;
    use super::super::virtio_snd::Format;
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;

    const AT: u32 = 0x1_0000;

    struct Bench {
        card: SoundBlaster,
        playback: Arc<Playback>,
        mem: GuestMemory,
    }

    impl Bench {
        fn new() -> Self {
            let waker = Waker::new(&Arc::default(), 0);
            let playback = Playback::new(waker.clone());
            let card = SoundBlaster::new(Arc::clone(&playback), waker);
            let mut bench = Self { card, playback, mem: GuestMemory::for_tests(0x20000) };
            bench.write(RESET, 1);
            bench.write(RESET, 0);
            assert_eq!(bench.answer(), READY);
            // As loud as the samples are
            for register in MASTER..VOICE + 2 {
                bench.write(MIXER_SELECT, register as u8);
                bench.write(MIXER_DATA, 0xF8);
            }
            bench
        }

        fn write(&mut self, port: u16, val: u8) {
            self.card.write(FIRST_PORT + port, val, &self.mem);
        }

        fn read(&mut self, port: u16) -> u8 {
            self.card.read(FIRST_PORT + port, &self.mem)
        }

        fn command(&mut self, bytes: &[u8]) {
            bytes.iter().for_each(|&byte| self.write(COMMAND, byte));
        }

        fn answer(&mut self) -> u8 {
            assert!(self.read(READ_STATUS) & 0x80 != 0);
            self.read(READ)
        }

        fn set_up(&mut self, channel: u16, size: u32, repeat: bool) {
            let Self { card, mem, .. } = self;
            set_up(&mut |port, val| card.write(port, val, mem), channel, AT, size, repeat);
        }

        fn is_high(&mut self) -> bool {
            self.card.lines().last().unwrap().1
        }

        fn wait(&mut self) -> Duration {
            let start = Instant::now();
            while !self.is_high() {
                sleep(Duration::from_millis(1));
                self.card.poll(&self.mem);
                assert!(start.elapsed().as_secs() < 5);
            }
            start.elapsed()
        }

        fn heard(&self) -> Vec<i16> {
            let mut output = vec![0; 0x10000];
            let count = self.playback.take(&mut output);
            output[..count].chunks(2).map(|it| i16::from_le_bytes([it[0], it[1]])).collect()
        }
    }

    #[test]
    fn tells_what_it_is() {
        let mut bench = Bench::new();
        bench.command(&[0xE1]);
        assert_eq!([bench.answer(), bench.answer()], VERSION);
        assert_eq!(bench.read(READ_STATUS), 0x7F);
        bench.command(&[0xE0, 0x5A]);
        assert_eq!(bench.answer(), 0xA5);
        bench.write(MIXER_SELECT, CHANNEL_CHOICE as u8);
        assert_eq!(bench.read(MIXER_DATA), 0x22);
        assert_eq!(bench.read(0x8), 0xFF); // No synthesizer
        // An interrupt to try, on another line
        assert_eq!(bench.card.lines().collect::<Vec<_>>(), [(5, false)]);
        bench.write(MIXER_SELECT, LINE_CHOICE as u8);
        bench.write(MIXER_DATA, 1 << 2);
        bench.command(&[0xF2]);
        assert_eq!(bench.card.lines().collect::<Vec<_>>(), [(5, false), (7, true)]);
        bench.read(READ_STATUS);
        assert_eq!(bench.card.lines().collect::<Vec<_>>(), [(7, false)]);
        // Old volumes are parts of the new ones.
        bench.write(MIXER_SELECT, 0x22);
        bench.write(MIXER_DATA, 0xA5);
        assert_eq!(bench.read(MIXER_DATA), 0xA5);
        assert_eq!(bench.card.mixer[MASTER..MASTER + 2], [0xA8, 0x58]);
    }

    #[test]
    fn repeats_blocks_with_16_bits() {
        let mut bench = Bench::new();
        let samples = [0x34, 0x12, 0x00, 0xF0];
        bench.mem.write_bytes(AT as usize, &samples.repeat(1764));
        bench.set_up(5, 7056, true);
        bench.command(&[0x41, 0xAC, 0x44]); // 44100 Hz
        // Stereo and signed. Two blocks of 20 ms in the buffer
        bench.command(&[0xB6, 0x30, (1764 - 1) as u8, ((1764 - 1) >> 8) as u8]);
        let time = bench.wait().as_millis();
        assert!((18..60).contains(&time), "{time} ms");
        bench.write(MIXER_SELECT, LINE_CAUSE as u8);
        assert_eq!(bench.read(MIXER_DATA) & 0xF, 2);
        bench.read(DONE_16);
        bench.wait();
        assert_eq!(bench.playback.playing(), Some(Format { rate: 44_100, channels: 2 }));
        let heard = bench.heard();
        assert!(heard.len() >= 3528);
        assert!(heard.chunks(2).all(|frame| frame == [0x1234, -0x1000]));
        // It ends after the current block.
        bench.command(&[0xD9]);
        bench.read(DONE_16);
        bench.wait();
        assert_eq!(bench.card.transfer, None);
        // A while later the speakers are free.
        sleep(Duration::from_millis(310));
        bench.card.poll(&bench.mem);
        assert_eq!(bench.playback.playing(), None);
    }

    #[test]
    fn plays_old_blocks_with_8_bits() {
        let mut bench = Bench::new();
        bench.mem.write_bytes(AT as usize, &[0xC0; 1000]);
        bench.command(&[0x40, 156]); // 10000 Hz
        // It waits for the DMA channel.
        bench.command(&[0x14, (1000 - 1) as u8, ((1000 - 1) >> 8) as u8]);
        sleep(Duration::from_millis(3));
        bench.card.poll(&bench.mem);
        assert_eq!(bench.card.transfer.unwrap().left, 1000);
        bench.set_up(1, 1000, false);
        let time = bench.wait().as_millis();
        assert!((98..160).contains(&time), "{time} ms");
        let heard = bench.heard();
        assert_eq!(heard, vec![0x4000; 2000]);
        assert_eq!(bench.card.transfer, None);
        bench.read(READ_STATUS);
        assert!(!bench.is_high());
    }

    #[test]
    fn a_pause_and_a_recording_work_too() {
        let mut bench = Bench::new();
        bench.set_up(1, 0x1000, false);
        bench.command(&[0x41, 0x2B, 0x11, 0xC8, 0x00, 0xFF, 0x0F]); // 11025 Hz, input
        sleep(Duration::from_millis(5));
        bench.command(&[0xD0]);
        let left = bench.card.transfer.unwrap().left;
        assert!(left < 0x1000);
        sleep(Duration::from_millis(5));
        bench.card.poll(&bench.mem);
        assert_eq!(bench.card.transfer.unwrap().left, left);
        let mut bytes = [0; 2];
        bench.mem.read_bytes(AT as usize, &mut bytes);
        assert_eq!(bytes, [0x80; 2]);
        // Silence without any samples
        bench.command(&[0x80, 99, 0]);
        bench.wait();
    }
}
