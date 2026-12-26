//! Plays the guest's sound on the output device Windows uses by default, whether that is a sound
//! card, a monitor or a headset. It moves along when the user picks another one.

use crate::devices::virtio_snd::{Format, Playback};
use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{w, Owned, Result};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;

/// How often to look for a new default device.
const DEVICE_CHECK: Duration = Duration::from_millis(500);
/// How much to hand to Windows in advance, in units of 100 ns. More would add delay.
const BUFFER_DURATION: i64 = 20 * 10_000;
/// How long the guest may wait for a device. Linux gives up on a sound card that takes nothing
/// for 100 ms, so after this time the sound is thrown away at its normal speed.
const PATIENCE: Duration = Duration::from_millis(50);
/// How long to keep an unused device open. Starting some of them takes half a second.
const KEEP_OPEN: Duration = Duration::from_secs(10);

/// Asks for a device: the format, and the ID of the device in use, if any.
type Request = (Format, Option<Vec<u16>>);
/// The device to use from now on, or `None` if the one in use is still right.
type Answer = Result<Option<Speaker>>;

/// Starts the threads that play everything from `playback`.
pub fn start(playback: Arc<Playback>) -> io::Result<()> {
    let (requests, incoming) = mpsc::channel();
    let (answers, speakers) = mpsc::channel();
    thread::Builder::new()
        .name("sound devices".into())
        .spawn(move || open_speakers(incoming, answers))?;
    thread::Builder::new()
        .name("sound".into())
        .spawn(move || Player::new(playback, requests, speakers).run())?;
    Ok(())
}

/// Opens devices on a thread of its own, because that can take long.
fn open_speakers(requests: Receiver<Request>, answers: Sender<Answer>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        for (format, current) in requests {
            if answers.send(Speaker::open(format, current.as_deref())).is_err() {
                break;
            }
        }
    }
}

struct Player {
    playback: Arc<Playback>,
    requests: Sender<Request>,
    speakers: Receiver<Answer>,
    speaker: Option<Speaker>,
    /// Whether a request is still unanswered.
    opening: bool,
    last_request: Option<Instant>,
    /// Whether the user knows that there is no sound.
    reported: bool,
}

impl Player {
    fn new(
        playback: Arc<Playback>,
        requests: Sender<Request>,
        speakers: Receiver<Answer>,
    ) -> Self {
        Self {
            playback,
            requests,
            speakers,
            speaker: None,
            opening: false,
            last_request: None,
            reported: false,
        }
    }

    fn run(&mut self) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            // Lets the thread run on time even when all CPUs are busy.
            let _ = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut 0);
        }
        while let Some(format) = self.playback.wait() {
            self.play(format);
            if !self.playback.starts_within(KEEP_OPEN) {
                self.speaker = None;
                self.last_request = None;
            }
        }
    }

    /// Plays until the guest stops.
    fn play(&mut self, format: Format) {
        let mut last_taken = Instant::now();
        while self.playback.playing() == Some(format) {
            self.find_speaker(format);
            let filled = match &self.speaker {
                Some(speaker) => unsafe { speaker.fill(&self.playback) },
                None => Ok(0),
            };
            match filled {
                Ok(0) => self.discard(format, &mut last_taken),
                Ok(_) => last_taken = Instant::now(),
                Err(e) => {
                    self.report(&e);
                    self.speaker = None;
                }
            }
            match &self.speaker {
                Some(speaker) => unsafe {
                    let _ = WaitForSingleObject(*speaker.needs_samples, 20);
                },
                None => thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    /// Takes over a new device once it is ready, and keeps looking for a better one.
    fn find_speaker(&mut self, format: Format) {
        while let Ok(answer) = self.speakers.try_recv() {
            self.opening = false;
            match answer {
                Ok(Some(speaker)) => {
                    self.speaker = Some(speaker);
                    self.reported = false;
                }
                Ok(None) => {}
                Err(e) => self.report(&e),
            }
        }
        if self.speaker.as_ref().is_some_and(|speaker| speaker.format != format) {
            self.speaker = None;
            self.last_request = None;
        }
        let due = self.last_request.is_none_or(|last| last.elapsed() >= DEVICE_CHECK);
        if due && !self.opening {
            let current = self.speaker.as_ref().map(|speaker| speaker.device_id.clone());
            self.opening = self.requests.send((format, current)).is_ok();
            self.last_request = Some(Instant::now());
        }
    }

    /// Throws away what should have been played by now, so that the guest goes on.
    fn discard(&self, format: Format, last_taken: &mut Instant) {
        let Some(late) = last_taken.elapsed().checked_sub(PATIENCE) else { return };
        let frames = (late.as_secs_f64() * format.rate as f64) as usize;
        self.playback.take(&mut vec![0; frames * format.frame_size()]);
        *last_taken += late;
    }

    fn report(&mut self, error: &windows::core::Error) {
        if !self.reported {
            eprintln!("[AetherVM] No sound for now: {error}");
            self.reported = true;
        }
    }
}

/// An open and running output device.
struct Speaker {
    device_id: Vec<u16>,
    client: IAudioClient,
    renderer: IAudioRenderClient,
    /// Set when the device wants more samples
    needs_samples: Owned<HANDLE>,
    format: Format,
    /// In samples per channel
    buffer_size: u32,
}

// All threads that use it have joined the multithreaded COM apartment.
unsafe impl Send for Speaker {}

impl Speaker {
    /// Opens the default device, unless it is the `current` one.
    unsafe fn open(format: Format, current: Option<&[u16]>) -> Answer {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let device_id = device_id(&device)?;
        if current == Some(&device_id[..]) {
            return Ok(None);
        }
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let frame_size = format.frame_size() as u16;
        let wave = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: format.channels,
            nSamplesPerSec: format.rate,
            nAvgBytesPerSec: format.rate * frame_size as u32,
            nBlockAlign: frame_size,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // Windows converts the samples to what the device uses.
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_DURATION, 0, &wave, None)?;
        let needs_samples = Owned::new(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(*needs_samples)?;
        let renderer = client.GetService()?;
        let buffer_size = client.GetBufferSize()?;
        client.Start()?;
        Ok(Some(Self { device_id, client, renderer, needs_samples, format, buffer_size }))
    }

    /// Hands over as many samples as there is room for, and returns their number. Windows plays
    /// silence when there are none.
    unsafe fn fill(&self, playback: &Playback) -> Result<usize> {
        let space = self.buffer_size - self.client.GetCurrentPadding()?;
        if space == 0 {
            return Ok(0);
        }
        let frame_size = self.format.frame_size();
        let buffer = self.renderer.GetBuffer(space)?;
        let buffer = std::slice::from_raw_parts_mut(buffer, space as usize * frame_size);
        let filled = playback.take(buffer) / frame_size;
        self.renderer.ReleaseBuffer(filled as u32, 0)?;
        Ok(filled)
    }
}

unsafe fn device_id(device: &IMMDevice) -> Result<Vec<u16>> {
    let text = device.GetId()?;
    let id = text.as_wide().to_vec();
    CoTaskMemFree(Some(text.0 as *const _));
    Ok(id)
}
