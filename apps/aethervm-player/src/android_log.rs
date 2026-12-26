//! Learns from Android's log what happens on its screen.

use crate::rotation::Rotation;
use std::io::{self, Write};

#[derive(Debug, PartialEq)]
pub enum Event {
    Turned(Rotation),
    /// The app with this name is in front now.
    App(String),
}

/// Passes the log on and calls `report` for each event it mentions.
pub struct LogWatcher<W, F> {
    log: W,
    report: F,
    line: Vec<u8>,
}

/// Longer lines are of no interest.
const MAX_LINE: usize = 256;

impl<W: Write, F: FnMut(Event)> LogWatcher<W, F> {
    pub fn new(log: W, report: F) -> Self {
        Self { log, report, line: Vec::new() }
    }

    fn read_line(&mut self) {
        let line = String::from_utf8_lossy(&self.line);
        if let Some(event) = find_rotation(&line).or_else(|| find_app(&line)) {
            (self.report)(event);
        }
    }
}

fn find_rotation(line: &str) -> Option<Event> {
    let (_, rest) = line.split_once(" WindowManager: Display id=0 rotation changed to ")?;
    Rotation::from_number(rest.chars().next()?.to_digit(10)?).map(Event::Turned)
}

/// Finds a user, an app and its activity, as in `[0,com.example/.Main,reason]`.
fn find_app(line: &str) -> Option<Event> {
    let (_, rest) = line.split_once(" I wm_set_resumed_activity: [")?;
    let (app, _) = rest.split_once(',')?.1.split_once('/')?;
    Some(Event::App(app.into()))
}

impl<W: Write, F: FnMut(Event)> Write for LogWatcher<W, F> {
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
    fn finds_events_in_the_log() {
        let mut found = Vec::new();
        let mut log = LogWatcher::new(Vec::new(), |event| found.push(event));
        let text = "12-26 13:25:02.064   888  2921 I WindowManager: Display id=0 rotation changed \
            to 1 from 0, lastOrientation=6\nI WindowManager: Display id=2 rotation changed to 3 \
            from 0\n12-26 16:39:35.960   877   953 I wm_set_resumed_activity: \
            [0,com.example.game/.Main,resumeTopActivity]\nI WindowManager: Display id=0 rotation \
            changed to 0 from 1\n";
        for part in text.as_bytes().chunks(50) {
            log.write_all(part).unwrap();
        }
        assert_eq!(log.log, text.as_bytes());
        let app = Event::App("com.example.game".into());
        assert_eq!(found, [Event::Turned(Rotation::Quarter), app, Event::Turned(Rotation::None)]);
    }
}
