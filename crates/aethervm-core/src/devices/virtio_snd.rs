use super::virtio_pci::VirtioDevice;
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use crate::wake::Waker;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

const CONTROL_QUEUE: usize = 0;
const EVENT_QUEUE: usize = 1;
const PLAYBACK_QUEUE: usize = 2;

// Control requests
const JACK_INFO: u32 = 1;
const PCM_INFO: u32 = 0x100;
const PCM_SET_PARAMETERS: u32 = 0x101;
const PCM_PREPARE: u32 = 0x102;
const PCM_RELEASE: u32 = 0x103;
const PCM_START: u32 = 0x104;
const PCM_STOP: u32 = 0x105;
const CHANNEL_MAP_INFO: u32 = 0x200;

const S_OK: u32 = 0x8000;
const S_BAD_MESSAGE: u32 = 0x8001;
const S_NOT_SUPPORTED: u32 = 0x8002;

const PCM_INFO_SIZE: usize = 32;
const FORMAT_S16: u8 = 5;
/// The numbers virtio gives to the supported sample rates.
const RATES: [(u8, u32); 2] = [(6, 44_100), (7, 48_000)];
const MAX_CHANNELS: u8 = 2;

/// The layout of 16-bit samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
}

impl Format {
    pub fn frame_size(&self) -> usize {
        self.channels as usize * 2
    }
}

/// Sound from the guest, on its way to the host's speakers.
pub struct Playback {
    state: Mutex<State>,
    changed: Condvar,
    waker: Waker,
}

struct State {
    format: Format,
    running: bool,
    closed: bool,
    buffers: VecDeque<Buffer>,
    /// Used instead of the buffers if the guest sends at its own pace
    live: Option<Live>,
    /// Chains to return to the driver: queue, head and number of bytes written
    finished: Vec<(usize, u16, u32)>,
}

struct Buffer {
    head: u16,
    samples: Vec<u8>,
    played: usize,
}

impl State {
    fn return_buffers(&mut self) {
        let buffers = self.buffers.drain(..).map(|b| (PLAYBACK_QUEUE, b.head, STATUS_SIZE));
        self.finished.extend(buffers);
    }
}

/// What a playback buffer's status field takes up.
const STATUS_SIZE: u32 = 8;

impl Playback {
    pub fn new(waker: Waker) -> Arc<Self> {
        let state = State {
            format: Format { rate: 48_000, channels: 2 },
            running: false,
            closed: false,
            buffers: VecDeque::new(),
            live: None,
            finished: Vec::new(),
        };
        Arc::new(Self { state: Mutex::new(state), changed: Condvar::new(), waker })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The format, if the guest is playing.
    pub fn playing(&self) -> Option<Format> {
        let state = self.state();
        (state.running && !state.closed).then_some(state.format)
    }

    /// Starts or stops sound that the guest sends at its own pace, with `push`.
    pub(super) fn set_live(&self, format: Option<Format>) {
        let mut state = self.state();
        state.running = format.is_some();
        state.live = format.map(|_| Live::default());
        state.format = format.unwrap_or(state.format);
        drop(state);
        self.changed.notify_all();
    }

    pub(super) fn push(&self, samples: &[u8]) {
        let mut guard = self.state();
        let state = &mut *guard;
        if let Some(live) = &mut state.live {
            live.push(samples, state.format);
        }
    }

    /// The sound card is gone.
    pub(super) fn close(&self) {
        self.state().closed = true;
        self.changed.notify_all();
    }

    /// Waits until the guest plays something. Returns `None` once the sound card is gone.
    pub fn wait(&self) -> Option<Format> {
        let state = self.state();
        let state = self.changed.wait_while(state, |s| !s.running && !s.closed).unwrap();
        (!state.closed).then_some(state.format)
    }

    /// Waits until the guest plays something, but no longer than `time`.
    pub fn starts_within(&self, time: Duration) -> bool {
        let state = self.state();
        let idle = |s: &mut State| !s.running && !s.closed;
        !self.changed.wait_timeout_while(state, time, idle).unwrap().1.timed_out()
    }

    /// Fills `output` with the next samples and returns the number of bytes, which is lower if the
    /// guest falls behind.
    pub fn take(&self, output: &mut [u8]) -> usize {
        let mut guard = self.state();
        let state = &mut *guard;
        if !state.running {
            return 0;
        }
        if let Some(live) = &mut state.live {
            return live.take(output, state.format);
        }
        let mut taken = 0;
        let returned = state.finished.len();
        while let Some(buffer) = state.buffers.front_mut() {
            let left = &buffer.samples[buffer.played..];
            let count = left.len().min(output.len() - taken);
            output[taken..taken + count].copy_from_slice(&left[..count]);
            taken += count;
            buffer.played += count;
            if buffer.played < buffer.samples.len() {
                break;
            }
            state.finished.push((PLAYBACK_QUEUE, buffer.head, STATUS_SIZE));
            state.buffers.pop_front();
        }
        let returned = state.finished.len() > returned;
        drop(guard);
        if returned {
            self.waker.wake();
        }
        taken
    }
}

/// Sound that comes at the guest's pace. The clock of the speakers is never quite the same, so
/// single samples are left out or repeated now and then to stay a little ahead of them.
struct Live {
    samples: VecDeque<u8>,
    /// Whether to wait until there is enough to go on without a gap
    is_filling: bool,
    /// The least that was left in the last times
    lowest: usize,
    times: u32,
    /// Whether to leave out samples or repeat some
    change: Option<Change>,
}

#[derive(Clone, Copy, PartialEq)]
enum Change {
    LeaveOut,
    Repeat,
}

impl Default for Live {
    fn default() -> Self {
        let samples = VecDeque::new();
        Self { samples, is_filling: true, lowest: usize::MAX, times: 0, change: None }
    }
}

impl Live {
    // In milliseconds
    /// Fills the speakers' own buffer with something left
    const START: usize = 35;
    const LEAST: usize = 5;
    const ENOUGH: usize = 15;
    const MOST: usize = 200;
    /// How often sound is taken until `change` is decided again, which is about a second
    const TIMES: u32 = 100;

    fn bytes(milliseconds: usize, format: Format) -> usize {
        format.rate as usize * milliseconds / 1000 * format.frame_size()
    }

    fn push(&mut self, samples: &[u8], format: Format) {
        self.samples.extend(samples);
        if self.samples.len() > Self::bytes(Self::MOST, format) {
            // Nobody has listened for a while.
            let too_many = self.samples.len() - Self::bytes(Self::START, format);
            self.samples.drain(..too_many.next_multiple_of(format.frame_size()));
        }
    }

    fn take(&mut self, output: &mut [u8], format: Format) -> usize {
        if self.is_filling && self.samples.len() < Self::bytes(Self::START, format) {
            return 0;
        }
        self.is_filling = false;
        let frame = format.frame_size();
        if self.change == Some(Change::LeaveOut) && self.samples.len() >= frame {
            self.samples.drain(..frame);
        }
        let available = self.samples.len() / frame * frame;
        let mut count = output.len().min(available);
        for (to, from) in output.iter_mut().zip(self.samples.drain(..count)) {
            *to = from;
        }
        if self.change == Some(Change::Repeat) && count >= frame && count + frame <= output.len() {
            output.copy_within(count - frame..count, count);
            count += frame;
        } else if self.change == Some(Change::Repeat) && count >= frame {
            // Played again next time
            for &byte in output[count - frame..count].iter().rev() {
                self.samples.push_front(byte);
            }
        }
        self.is_filling = count == 0 && !output.is_empty();
        self.lowest = self.lowest.min(self.samples.len());
        self.times += 1;
        if self.times == Self::TIMES {
            self.change = match self.lowest {
                lowest if lowest < Self::bytes(Self::LEAST, format) => Some(Change::Repeat),
                lowest if lowest > Self::bytes(Self::ENOUGH, format) => Some(Change::LeaveOut),
                _ => None,
            };
            (self.times, self.lowest) = (0, usize::MAX);
        }
        count
    }
}

/// virtio-snd device: a sound card with one output and no microphone.
pub struct VirtioSnd {
    playback: Arc<Playback>,
    config: [u8; 12],
}

impl VirtioSnd {
    pub fn new(playback: Arc<Playback>) -> Self {
        let mut config = [0u8; 12];
        config[4..8].copy_from_slice(&1u32.to_le_bytes()); // Streams; no jacks or channel maps
        Self { playback, config }
    }

    fn control(&mut self, request: &[u8]) -> Vec<u8> {
        let word = |index: usize| {
            let bytes = request.get(index * 4..index * 4 + 4)?;
            Some(u32::from_le_bytes(bytes.try_into().unwrap()))
        };
        let status = match (word(0), word(1)) {
            (Some(PCM_INFO), Some(first)) => match (first, word(2), word(3)) {
                (0, Some(1), Some(size)) if size as usize >= PCM_INFO_SIZE => {
                    let mut reply = S_OK.to_le_bytes().to_vec();
                    reply.extend(pcm_info());
                    reply.resize(4 + (size as usize).min(256), 0);
                    return reply;
                }
                _ => S_BAD_MESSAGE,
            },
            (Some(JACK_INFO | CHANNEL_MAP_INFO), _) => S_BAD_MESSAGE, // There are none.
            (Some(PCM_SET_PARAMETERS..=PCM_STOP), Some(stream)) if stream != 0 => S_BAD_MESSAGE,
            (Some(PCM_SET_PARAMETERS), _) => self.set_parameters(request),
            (Some(PCM_PREPARE), _) => S_OK,
            (Some(code @ (PCM_START | PCM_STOP)), _) => {
                self.playback.state().running = code == PCM_START;
                self.playback.changed.notify_all();
                S_OK
            }
            (Some(_), _) => S_NOT_SUPPORTED,
            _ => S_BAD_MESSAGE,
        };
        status.to_le_bytes().to_vec()
    }

    fn set_parameters(&mut self, request: &[u8]) -> u32 {
        // Code, stream, buffer size, period size, features, and then single bytes
        let Some(&[channels, format, rate]) = request.get(20..23) else {
            return S_BAD_MESSAGE;
        };
        let rate = RATES.iter().find(|(number, _)| *number == rate);
        match rate {
            Some(&(_, rate)) if format == FORMAT_S16 && (1..=MAX_CHANNELS).contains(&channels) => {
                self.playback.state().format = Format { rate, channels: channels.into() };
                S_OK
            }
            _ => S_NOT_SUPPORTED,
        }
    }

    fn play(&mut self, head: u16, message: Vec<u8>) {
        let samples = message.get(4..).unwrap_or_default().to_vec(); // After the stream number
        self.playback.state().buffers.push_back(Buffer { head, samples, played: 0 });
        self.playback.changed.notify_all();
    }
}

fn pcm_info() -> [u8; PCM_INFO_SIZE] {
    let mut info = [0u8; PCM_INFO_SIZE];
    let rates: u64 = RATES.iter().map(|(number, _)| 1 << number).sum();
    info[8..16].copy_from_slice(&(1u64 << FORMAT_S16).to_le_bytes());
    info[16..24].copy_from_slice(&rates.to_le_bytes());
    info[24..27].copy_from_slice(&[0, 1, MAX_CHANNELS]); // Output, least and most channels
    info
}

fn read_chain(mem: &GuestMemory, chain: &[Descriptor]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for desc in chain.iter().filter(|d| !d.device_writable()) {
        let start = bytes.len();
        bytes.resize(start + desc.len as usize, 0);
        mem.read_bytes(desc.addr as usize, &mut bytes[start..]);
    }
    bytes
}

fn write_chain(mem: &GuestMemory, chain: &[Descriptor], mut bytes: &[u8]) -> u32 {
    let mut written = 0;
    for desc in chain.iter().filter(|d| d.device_writable()) {
        let (part, rest) = bytes.split_at(bytes.len().min(desc.len as usize));
        mem.write_bytes(desc.addr as usize, part);
        written += part.len() as u32;
        bytes = rest;
    }
    written
}

impl Drop for VirtioSnd {
    fn drop(&mut self) {
        self.playback.close();
    }
}

impl VirtioDevice for VirtioSnd {
    fn device_type(&self) -> u16 {
        25
    }

    fn pci_class(&self) -> u32 {
        0x04_0100 // Audio device
    }

    fn features(&self) -> u64 {
        0
    }

    fn config(&self) -> &[u8] {
        &self.config
    }

    fn queue_count(&self) -> usize {
        4 // Control, events, playback and recording
    }

    fn ready(&self, queue: usize) -> bool {
        queue != EVENT_QUEUE // There are no events to report.
    }

    fn process(
        &mut self,
        queue: usize,
        mem: &GuestMemory,
        head: u16,
        chain: &[Descriptor],
    ) -> Option<u32> {
        match queue {
            CONTROL_QUEUE => {
                let request = read_chain(mem, chain);
                if request.starts_with(&PCM_RELEASE.to_le_bytes()) {
                    // The driver has to get its buffers back before the answer.
                    let written = write_chain(mem, chain, &S_OK.to_le_bytes());
                    let mut state = self.playback.state();
                    state.running = false;
                    state.return_buffers();
                    state.finished.push((CONTROL_QUEUE, head, written));
                    drop(state);
                    self.playback.changed.notify_all();
                    self.playback.waker.wake();
                    return None;
                }
                Some(write_chain(mem, chain, &self.control(&request)))
            }
            PLAYBACK_QUEUE => {
                // The driver reads the status only once it gets the buffer back.
                let mut status = [0u8; STATUS_SIZE as usize];
                status[..4].copy_from_slice(&S_OK.to_le_bytes());
                write_chain(mem, chain, &status);
                self.play(head, read_chain(mem, chain));
                None
            }
            _ => Some(write_chain(mem, chain, &S_BAD_MESSAGE.to_le_bytes())),
        }
    }

    fn take_finished(&mut self, _mem: &GuestMemory) -> Vec<(usize, u16, u32)> {
        std::mem::take(&mut self.playback.state().finished)
    }

    fn reset(&mut self, _mem: &GuestMemory) {
        let mut state = self.playback.state();
        state.running = false;
        state.buffers.clear();
        state.finished.clear();
        drop(state);
        self.playback.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_buffers_in_order_and_returns_them() {
        let playback = Playback::new(Waker::new(&Arc::default(), 0));
        let mut device = VirtioSnd::new(Arc::clone(&playback));
        let request = |code: u32, rest: &[u8]| {
            [&code.to_le_bytes()[..], &0u32.to_le_bytes(), rest].concat()
        };
        let parameters = [&[0u8; 12][..], &[1, FORMAT_S16, 6, 0]].concat();
        let reply = device.control(&request(PCM_SET_PARAMETERS, &parameters));
        assert_eq!(reply, S_OK.to_le_bytes());
        device.play(7, vec![0, 0, 0, 0, 1, 2, 3, 4]);
        device.play(8, vec![0, 0, 0, 0, 5, 6, 7, 8]);

        let mut output = [0u8; 6];
        assert_eq!((playback.playing(), playback.take(&mut output)), (None, 0));
        device.control(&request(PCM_START, &[]));
        assert_eq!(playback.playing(), Some(Format { rate: 44_100, channels: 1 }));
        assert_eq!((playback.take(&mut output), output), (6, [1, 2, 3, 4, 5, 6]));
        assert_eq!(device.take_finished(&GuestMemory::for_tests(4096)), [(PLAYBACK_QUEUE, 7, 8)]);
        assert_eq!((playback.take(&mut output), &output[..2]), (2, &[7, 8][..]));
        assert_eq!(device.take_finished(&GuestMemory::for_tests(4096)), [(PLAYBACK_QUEUE, 8, 8)]);
    }

    #[test]
    fn live_sound_keeps_up_with_other_clocks() {
        let format = Format { rate: 48_000, channels: 2 };
        // The guest sends a little too much or too little for 10 ms each time.
        for sent in [479, 480, 481] {
            let mut live = Live::default();
            live.push(&[0; 35 * 192], format);
            live.take(&mut [0; 22 * 192], format);
            let (mut gaps, mut most) = (0, 0);
            for _ in 0..60_000 {
                live.push(&vec![1; sent * 4], format);
                gaps += (live.take(&mut [0; 1920], format) < 1920) as u32;
                most = most.max(live.samples.len());
            }
            assert_eq!(gaps, 0, "{sent}");
            assert!(most < 30 * 192, "{sent}: {most}");
        }
    }
}
