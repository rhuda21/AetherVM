//! Answers Android's sensor service, reporting a phone that is held upright and still.
//!
//! Messages in both directions are a 32-bit command (the top bit marks a response), a 32-bit
//! payload size and a text payload.

use std::io::{self, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

const CMD_UPDATE: u32 = 2;
const RESPONSE: u32 = 1 << 31;
const HEADER_SIZE: usize = 8;
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// Bit per sensor: acceleration 0, gyroscope 1, magnetic 2, temperature 4, proximity 5, light 6,
/// pressure 7, humidity 8.
const SENSOR_MASK: u32 = 0b1_1111_0111;
/// Sensors that report all the time; the others only report changes.
const READINGS: [&str; 5] = [
    "acceleration:0:9.80665:0\n",
    "gyroscope:0:0:0\n",
    "magnetic:0:5.9:-48.4\n",
    "light:1000\n",
    "pressure:1013.25\n",
];

/// Receives what the guest writes to the control console.
pub struct Requests(Sender<Vec<u8>>);

impl Write for Requests {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.send(bytes.to_vec()).map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn requests() -> (Requests, Receiver<Vec<u8>>) {
    let (sender, receiver) = channel();
    (Requests(sender), receiver)
}

/// Serves requests on a new thread until the VM goes away.
pub fn serve(
    requests: Receiver<Vec<u8>>,
    mut control: impl Write + Send + 'static,
    mut data: impl Write + Send + 'static,
) {
    thread::spawn(move || {
        let mut received = Vec::new();
        let mut active = false;
        loop {
            match requests.recv_timeout(REPORT_INTERVAL) {
                Ok(bytes) => received.extend(bytes),
                Err(RecvTimeoutError::Timeout) if active => {
                    for reading in READINGS {
                        // Refused when the guest is not reading; the next report replaces it.
                        let _ = data.write_all(&message(reading));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            while let Some(payload) = take_message(&mut received) {
                if payload.starts_with(b"list-sensors") {
                    let _ = control.write_all(&message(&format!("{SENSOR_MASK}\n")));
                    active = true;
                }
            }
        }
    });
}

fn message(payload: &str) -> Vec<u8> {
    let mut bytes = (CMD_UPDATE | RESPONSE).to_le_bytes().to_vec();
    bytes.extend((payload.len() as u32).to_le_bytes());
    bytes.extend(payload.as_bytes());
    bytes
}

/// Removes the first complete message from `received` and returns its payload.
fn take_message(received: &mut Vec<u8>) -> Option<Vec<u8>> {
    let size = received.get(4..HEADER_SIZE)?;
    let end = HEADER_SIZE + u32::from_le_bytes(size.try_into().unwrap()) as usize;
    if received.len() < end {
        return None;
    }
    Some(received.drain(..end).skip(HEADER_SIZE).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_complete_messages() {
        let mut received = message("list-sensors");
        received.extend(&message("time:1")[..9]);
        assert_eq!(take_message(&mut received).unwrap(), b"list-sensors");
        assert_eq!(take_message(&mut received), None);
        assert_eq!(received.len(), 9);
    }
}
