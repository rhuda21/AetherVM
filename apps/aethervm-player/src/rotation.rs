//! Follows how Android turns its screen.

use std::io::{self, Write};

/// How far Android has turned its picture clockwise on the screen, which itself never changes.
/// The window turns it back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rotation {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

impl Rotation {
    /// Android's own numbers.
    pub fn from_number(number: u32) -> Option<Self> {
        [Self::None, Self::Quarter, Self::Half, Self::ThreeQuarters].get(number as usize).copied()
    }

    pub fn number(self) -> u32 {
        self as u32
    }

    /// Converts between the size of Android's screen and that of the upright picture.
    pub fn turn_size<T>(self, (width, height): (T, T)) -> (T, T) {
        match self {
            Self::None | Self::Half => (width, height),
            Self::Quarter | Self::ThreeQuarters => (height, width),
        }
    }

    /// Converts a position on the upright picture to one on the screen, which has this `size`.
    pub fn to_screen(self, (x, y): (u32, u32), (width, height): (u32, u32)) -> (u32, u32) {
        match self {
            Self::None => (x, y),
            Self::Quarter => (width - 1 - y, x),
            Self::Half => (width - 1 - x, height - 1 - y),
            Self::ThreeQuarters => (y, height - 1 - x),
        }
    }
}

/// Passes Android's log on and calls `turned` for each rotation it mentions.
pub struct RotationLog<W, F> {
    log: W,
    turned: F,
    line: Vec<u8>,
}

/// Longer lines are of no interest.
const MAX_LINE: usize = 256;

impl<W: Write, F: FnMut(Rotation)> RotationLog<W, F> {
    pub fn new(log: W, turned: F) -> Self {
        Self { log, turned, line: Vec::new() }
    }

    fn read_line(&mut self) {
        const MARK: &str = " WindowManager: Display id=0 rotation changed to ";
        let line = String::from_utf8_lossy(&self.line);
        let rotation = line
            .split_once(MARK)
            .and_then(|(_, rest)| rest.chars().next()?.to_digit(10))
            .and_then(Rotation::from_number);
        if let Some(rotation) = rotation {
            (self.turned)(rotation);
        }
    }
}

impl<W: Write, F: FnMut(Rotation)> Write for RotationLog<W, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            let space = MAX_LINE.saturating_sub(self.line.len());
            self.line.extend(&part[..part.len().min(space)]);
            if part.ends_with(b"\n") {
                self.read_line();
                self.line.clear();
            }
        }
        self.log.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.log.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_rotations_in_the_log() {
        let mut found = Vec::new();
        let mut log = RotationLog::new(Vec::new(), |rotation| found.push(rotation));
        let text = "12-26 13:25:02.064   888  2921 I WindowManager: Display id=0 rotation changed \
            to 1 from 0, lastOrientation=6\nI WindowManager: Display id=2 rotation changed to 3 \
            from 0\nI WindowManager: Display id=0 rotation changed to 0 from 1\n";
        for part in text.as_bytes().chunks(50) {
            log.write_all(part).unwrap();
        }
        assert_eq!(log.log, text.as_bytes());
        assert_eq!(found, [Rotation::Quarter, Rotation::None]);
    }

    #[test]
    fn corners_map_to_the_screen() {
        let size = (720, 1280);
        // Text runs down the screen after a quarter turn, with its top to the right.
        assert_eq!(Rotation::Quarter.to_screen((0, 0), size), (719, 0));
        assert_eq!(Rotation::Quarter.to_screen((1279, 0), size), (719, 1279));
        assert_eq!(Rotation::Half.to_screen((0, 0), size), (719, 1279));
        assert_eq!(Rotation::ThreeQuarters.to_screen((0, 0), size), (0, 1279));
        assert_eq!(Rotation::ThreeQuarters.to_screen((1279, 719), size), (719, 0));
    }
}
