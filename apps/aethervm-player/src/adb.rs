//! Talks to Android's debugging service, the way the SDK's `adb` tool does.
//!
//! Messages start with a header of six 32-bit numbers: a command, two arguments, the size of the
//! data that follows, an unused checksum and the inverted command.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// Where the service listens in the guest.
pub const PORT: u16 = 5555;

const HEADER_SIZE: usize = 24;
/// The first protocol version that needs no checksums.
const VERSION: u32 = 0x0100_0001;
const MAX_DATA: usize = 1 << 20;

const CONNECT: u32 = u32::from_le_bytes(*b"CNXN");
const OPEN: u32 = u32::from_le_bytes(*b"OPEN");
const READY: u32 = u32::from_le_bytes(*b"OKAY");
const DATA: u32 = u32::from_le_bytes(*b"WRTE");
const CLOSE: u32 = u32::from_le_bytes(*b"CLSE");

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Android can spend minutes on preparing a large app.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);

struct Message {
    command: u32,
    /// The sender's number for the stream.
    from: u32,
    data: Vec<u8>,
}

pub struct Adb<S> {
    stream: S,
    /// The most data Android takes in one message.
    max_data: usize,
    /// Our number for the current command. Late messages about earlier ones are ignored.
    command_id: u32,
}

impl Adb<TcpStream> {
    pub fn connect(stream: TcpStream) -> io::Result<Self> {
        stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        let adb = Self::greet(stream)?;
        adb.stream.set_read_timeout(Some(COMMAND_TIMEOUT))?;
        Ok(adb)
    }
}

impl<S: Read + Write> Adb<S> {
    fn greet(stream: S) -> io::Result<Self> {
        let mut adb = Self { stream, max_data: MAX_DATA, command_id: 0 };
        adb.send(CONNECT, VERSION, MAX_DATA as u32, b"host::\0")?;
        let (command, _, max_data) = adb.receive_header()?;
        if command != CONNECT {
            return Err(io::Error::other("Android asks for a debugging key"));
        }
        adb.max_data = (max_data as usize).clamp(1, MAX_DATA);
        Ok(adb)
    }

    /// Like `run_raw`, for commands that print text.
    pub fn run(
        &mut self,
        command: &str,
        input: impl Read,
        size: u64,
        progress: impl FnMut(u64),
    ) -> io::Result<String> {
        let output = self.run_raw(command, input, size, progress)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    /// Runs a command in the guest, with `size` bytes of `input`. Returns what it printed.
    /// `progress` learns how much of the input was sent.
    pub fn run_raw(
        &mut self,
        command: &str,
        mut input: impl Read,
        size: u64,
        mut progress: impl FnMut(u64),
    ) -> io::Result<Vec<u8>> {
        self.command_id += 1;
        self.send(OPEN, self.command_id, 0, format!("exec:{command}\0").as_bytes())?;
        let mut output = Vec::new();
        let mut chunk = vec![0; self.max_data];
        let mut sent = 0;
        // Each message has to be confirmed before the next one.
        while let Some(remote) = self.wait_until_ready(&mut output)? {
            let count = chunk.len().min((size - sent).try_into().unwrap_or(usize::MAX));
            if count == 0 {
                while self.wait_until_ready(&mut output)?.is_some() {}
                break;
            }
            input.read_exact(&mut chunk[..count])?;
            self.send(DATA, self.command_id, remote, &chunk[..count])?;
            sent += count as u64;
            progress(sent);
        }
        Ok(output)
    }

    /// Runs a command in the guest and passes on what it prints.
    pub fn run_to(&mut self, command: &str, output: &mut impl Write) -> io::Result<()> {
        self.command_id += 1;
        self.send(OPEN, self.command_id, 0, format!("exec:{command}\0").as_bytes())?;
        while self.wait_until_ready(output)?.is_some() {}
        Ok(())
    }

    /// Collects output until Android can take more input. Returns its number for the stream, or
    /// `None` if the command has ended.
    fn wait_until_ready(&mut self, output: &mut impl Write) -> io::Result<Option<u32>> {
        loop {
            let message = self.receive()?;
            match message.command {
                READY => return Ok(Some(message.from)),
                DATA => {
                    output.write_all(&message.data)?;
                    self.send(READY, self.command_id, message.from, &[])?;
                }
                CLOSE => {
                    if message.from != 0 {
                        self.send(CLOSE, self.command_id, message.from, &[])?;
                    }
                    return Ok(None);
                }
                _ => {}
            }
        }
    }

    fn send(&mut self, command: u32, first: u32, second: u32, data: &[u8]) -> io::Result<()> {
        let mut message = Vec::with_capacity(HEADER_SIZE + data.len());
        for number in [command, first, second, data.len() as u32, 0, !command] {
            message.extend(number.to_le_bytes());
        }
        message.extend(data);
        self.stream.write_all(&message)
    }

    /// Receives the next message about the current command.
    fn receive(&mut self) -> io::Result<Message> {
        loop {
            let (command, from, to, data) = self.receive_any()?;
            if to == self.command_id {
                return Ok(Message { command, from, data });
            }
        }
    }

    fn receive_header(&mut self) -> io::Result<(u32, u32, u32)> {
        self.receive_any().map(|(command, first, second, _)| (command, first, second))
    }

    fn receive_any(&mut self) -> io::Result<(u32, u32, u32, Vec<u8>)> {
        let mut header = [0; HEADER_SIZE];
        self.stream.read_exact(&mut header)?;
        let field = |i: usize| u32::from_le_bytes(header[i * 4..][..4].try_into().unwrap());
        let (command, size) = (field(0), field(3) as usize);
        if field(5) != !command || size > MAX_DATA {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut data = vec![0; size];
        self.stream.read_exact(&mut data)?;
        Ok((command, field(1), field(2), data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Answers with prepared messages and remembers what it was sent.
    #[derive(Default)]
    struct Script {
        answers: Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl Read for Script {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.answers.read(buffer)
        }
    }

    impl Write for Script {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.sent.extend(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn run(answers: &[(u32, u32, u32, &[u8])]) -> (io::Result<String>, u64) {
        let mut recorder = Adb { stream: Script::default(), max_data: 0, command_id: 0 };
        for &(command, first, second, data) in answers {
            recorder.send(command, first, second, data).unwrap();
        }
        let answers = Cursor::new(recorder.stream.sent);
        let mut adb = Adb::greet(Script { answers, sent: Vec::new() }).unwrap();
        let mut sent = 0;
        let output = adb.run("cat", &b"abcdef"[..], 6, |bytes| sent = bytes);
        (output, sent)
    }

    #[test]
    fn sends_input_in_pieces_and_collects_output() {
        let (output, sent) = run(&[
            (CONNECT, VERSION, 4, b"device::\0"),
            (READY, 9, 1, b""),
            (READY, 9, 1, b""),
            (READY, 9, 1, b""),
            (DATA, 9, 1, b"Suc"),
            (DATA, 9, 1, b"cess\n"),
            (CLOSE, 9, 1, b""),
        ]);
        assert_eq!((output.unwrap().as_str(), sent), ("Success\n", 6));
    }

    #[test]
    fn stops_sending_when_the_command_ends_early() {
        let (output, sent) = run(&[
            (CONNECT, VERSION, 4, b"device::\0"),
            (CLOSE, 8, 0, b""), // About another command
            (READY, 9, 1, b""),
            (DATA, 9, 1, b"Failure"),
            (CLOSE, 9, 1, b""),
        ]);
        assert_eq!((output.unwrap().as_str(), sent), ("Failure", 4));
    }
}
