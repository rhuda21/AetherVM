//! What the older sound cards have in common: they fetch samples from memory at their own pace.

use crate::clock;
use super::virtio_snd::{Format, Playback};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often a card takes the samples that are due
pub const STEP: Duration = Duration::from_millis(5);
/// How long the speakers wait for more, as the end of what was played is still on its way and many
/// programs play one block after the other.
const KEEP_ON: Duration = Duration::from_millis(300);
/// If the host was busy for longer than this, the card does not make up for it.
const LATEST: Duration = Duration::from_millis(200);

/// Plays what a card has fetched.
pub struct Output {
    playback: Arc<Playback>,
    now: Option<(u32, Instant)>,
}

impl Output {
    pub fn new(playback: Arc<Playback>) -> Self {
        Self { playback, now: None }
    }

    /// Plays 16-bit stereo samples with this rate.
    pub fn play(&mut self, rate: u32, samples: &[i16]) {
        if self.now.is_none_or(|(before, _)| before != rate) {
            self.playback.set_live(Some(Format { rate, channels: 2 }));
        }
        self.now = Some((rate, clock::now()));
        let bytes: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        self.playback.push(&bytes);
    }

    /// Stops after a while without samples. Returns when to look again.
    pub fn rest(&mut self, now: Instant) -> Option<Instant> {
        let (_, last) = self.now?;
        if now < last + KEEP_ON {
            return Some(last + KEEP_ON);
        }
        self.playback.set_live(None);
        self.now = None;
        None
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.playback.close();
    }
}

/// Counts the samples that are due since the start.
pub struct Pace {
    start: Instant,
    done: u64,
}

impl Pace {
    pub fn new(now: Instant) -> Self {
        Self { start: now, done: 0 }
    }

    /// How many more are due if there are `rate` each second
    pub fn due(&mut self, rate: u32, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.start);
        let all = (elapsed.as_nanos() * rate as u128 / 1_000_000_000) as u64;
        let due = all.saturating_sub(self.done);
        let most = LATEST.as_millis() as u64 * rate as u64 / 1000;
        if due > most {
            self.done = all - most;
        }
        due.min(most)
    }

    pub fn advance(&mut self, count: u64) {
        self.done += count;
    }

    /// When `count` more will be due
    pub fn time_of(&self, count: u64, rate: u32) -> Instant {
        let nanos = (self.done + count) as u128 * 1_000_000_000 / rate.max(1) as u128 + 1;
        self.start + Duration::from_nanos(nanos as u64)
    }
}

/// How strong a sound is that was made weaker by so many decibels
pub fn weaker_by(decibels: f32) -> f32 {
    10f32.powf(-decibels / 20.0)
}

pub fn amplify(sample: i16, gain: f32) -> i16 {
    (sample as f32 * gain) as i16 // Stays within the limits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_due_in_time() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        let after = |ms| start + Duration::from_millis(ms);
        assert_eq!(pace.due(48_000, after(10)), 480);
        pace.advance(480);
        assert_eq!(pace.due(48_000, after(10)), 0);
        let next = pace.time_of(48, 48_000);
        assert_eq!(pace.due(48_000, next), 48);
        // After a long break, only the last part is made up for.
        assert_eq!(pace.due(48_000, after(5000)), 9600);
        pace.advance(9600);
        assert_eq!(pace.due(48_000, after(5010)), 480);
    }
}
