//! A USB sound card with one stereo output. It follows the first version of the standard, for which
//! all systems since Windows XP have a driver.

use super::usb_mouse::{Stall, UsbDevice, text};
use super::virtio_snd::{Format, Playback};
use std::sync::Arc;

const FORMAT: Format = Format { rate: 48_000, channels: 2 };
/// What the driver sends each millisecond
const PACKET: u8 = 192;

const DEVICE: [u8; 18] = [
    18, 1, 0x00, 0x02, 0, 0, 0, 64, // USB 2.0, class told by the interfaces
    0x09, 0x12, 0x02, 0x00, 0x00, 0x01, // The IDs for tests, version 1.0
    1, 2, 0, 1, // Names of maker and product, no serial number, one configuration
];
#[rustfmt::skip]
const CONFIGURATION: [u8; 100] = [
    9, 2, 100, 0, 2, 1, 0, 0x80, 50, // Two interfaces, powered by the bus with 100 mA
    9, 4, 0, 0, 0, 1, 1, 0, 0, // Interface for the way of the sound:
    9, 0x24, 1, 0x00, 0x01, 30, 0, 1, 1, // Version 1.0, 30 bytes, sound comes in by interface 1
    12, 0x24, 2, 1, 0x01, 0x01, 0, 2, 3, 0, 0, 0, // 1: from USB, left and right
    9, 0x24, 3, 2, 0x01, 0x03, 0, 1, 0, // 2: to a speaker, from 1
    9, 4, 1, 0, 0, 1, 2, 0, 0, // Interface for the samples, while it is off
    9, 4, 1, 1, 1, 1, 2, 0, 0, // The same while it is on:
    7, 0x24, 1, 1, 1, 1, 0, // Goes to 1, with a delay of 1 ms, as plain numbers
    11, 0x24, 2, 1, 2, 2, 16, 1, 0x80, 0xBB, 0x00, // Two channels of 16 bits, 48000 Hz only
    9, 5, 0x01, 0x09, PACKET, 0, 1, 0, 0, // Takes a packet each millisecond at the driver's pace
    7, 0x25, 1, 0, 0, 0, 0, // Without anything to set
];

/// The sound card as the USB controller sees it.
pub struct UsbSound {
    playback: Arc<Playback>,
    configuration: u8,
    is_on: bool,
}

impl UsbSound {
    pub fn new(playback: Arc<Playback>) -> Self {
        Self { playback, configuration: 0, is_on: false }
    }

    fn turn(&mut self, is_on: bool) {
        if self.is_on != is_on {
            self.is_on = is_on;
            self.playback.set_live(is_on.then_some(FORMAT));
        }
    }

    pub fn play(&mut self, samples: &[u8]) {
        if self.is_on {
            self.playback.push(samples);
        }
    }
}

impl UsbDevice for UsbSound {
    fn reset(&mut self) {
        self.configuration = 0;
        self.turn(false);
    }

    fn describe(&self, kind: u8, index: u8) -> Option<Vec<u8>> {
        Some(match (kind, index) {
            (1, _) => DEVICE.to_vec(),
            (2, 0) => CONFIGURATION.to_vec(),
            (3, 0) => vec![4, 3, 0x09, 0x04], // US English
            (3, 1) => text("AetherVM"),
            (3, 2) => text("AetherVM Speakers"),
            _ => return None,
        })
    }

    fn answer(&mut self, setup: [u8; 8]) -> Result<Vec<u8>, Stall> {
        let [kind, request, low, _, interface, ..] = setup;
        Ok(match (kind, request, interface) {
            (0x80, 8, _) => vec![self.configuration],
            (0x00, 9, _) => {
                self.configuration = low;
                self.turn(false);
                Vec::new()
            }
            (0x81, 10, 0) => vec![0],
            (0x81, 10, 1) => vec![self.is_on as u8],
            (0x01, 11, 0) if low == 0 => Vec::new(),
            (0x01, 11, 1) if low <= 1 => {
                self.turn(low == 1);
                Vec::new()
            }
            _ => return Err(Stall),
        })
    }
}

impl Drop for UsbSound {
    fn drop(&mut self) {
        self.playback.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wake::Waker;

    #[test]
    fn describes_itself_and_plays_only_while_on() {
        let playback = Playback::new(Waker::new(&Arc::default(), 0));
        let mut device = UsbSound::new(Arc::clone(&playback));
        let all = device.request([0x80, 6, 0, 2, 0, 0, 255, 0]).unwrap();
        // Every part begins with its size.
        let (mut at, mut sizes) = (0, Vec::new());
        while at < all.len() {
            sizes.push(all[at] as usize);
            at += all[at] as usize;
        }
        assert_eq!((at, all[2] as usize), (all.len(), all.len()));
        assert_eq!(sizes[2..5].iter().sum::<usize>(), all[18 + 5] as usize);

        device.play(&[1; 192]);
        device.request([0x01, 11, 1, 0, 1, 0, 0, 0]).unwrap();
        assert_eq!(device.request([0x81, 10, 0, 0, 1, 0, 1, 0]), Ok(vec![1]));
        assert_eq!(playback.playing(), Some(FORMAT));
        for _ in 0..34 {
            device.play(&[2; 192]);
        }
        let mut output = [0; 1920];
        assert_eq!(playback.take(&mut output), 0); // Waits for some more first
        device.play(&[2; 192]);
        assert_eq!((playback.take(&mut output), output), (1920, [2; 1920]));
        device.reset();
        assert_eq!(playback.playing(), None);
        assert_eq!(device.request([0x21, 1, 0, 1, 2, 0, 1, 0]), Err(Stall));
    }
}
