//! Shares copied text between Windows and Android.
//!
//! That happens when the user comes to AetherVM's window and when they leave it, so that nothing
//! has to watch the clipboards all the time. Android's clipboard is reached with its `service`
//! tool, which calls a system service with raw numbers and prints the raw answer.

use crate::adb::{self, Adb};
use crate::settings::Settings;
use aethervm_core::GuestNetwork;
use std::io;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::core::{PCWSTR, w};

/// How long to wait before trying again to reach Android.
const RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// The most text to send to Android, in bytes. Its services take little more at once.
const MAX_TEXT: usize = 64 << 10;

// Functions of Android's clipboard service
const SET: u32 = 1;
const GET: u32 = 4;
const DESCRIBE: u32 = 5;
/// On whose behalf: the shell, no tag, the first user and the main device
const CALLER: &str = "s16 com.android.shell i32 -1 i32 0 i32 0";

/// Programs put this on the clipboard along with passwords and the like.
const PRIVATE: PCWSTR = w!("ExcludeClipboardContentFromMonitorProcessing");
/// The same for Android
const SENSITIVE: &str = "android.content.extra.IS_SENSITIVE";

/// Shares the clipboard on a new thread. `visits` tells when the user comes to the `window` (true)
/// or leaves it. `settings` is the file that says whether to do this at all.
pub fn start(visits: Receiver<bool>, network: Arc<GuestNetwork>, window: isize, settings: PathBuf) {
    thread::spawn(move || {
        let mut sharing = Sharing { network, window, sequence: 0, time: 0 };
        let mut retry = false;
        loop {
            let visit = if retry { visits.recv_timeout(RETRY_INTERVAL) } else { visits.recv().map_err(Into::into) };
            let mut here = match visit {
                Ok(here) => here,
                Err(RecvTimeoutError::Timeout) => true,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            // Only the latest matters.
            while let Ok(later) = visits.try_recv() {
                here = later;
            }
            let result = if !Settings::load(&settings).share_clipboard {
                Ok(())
            } else if here {
                sharing.to_android()
            } else {
                sharing.to_windows()
            };
            // Android may still be starting.
            retry = here && result.is_err();
        }
    });
}

struct Sharing {
    network: Arc<GuestNetwork>,
    window: isize,
    /// Windows' number for the contents that both sides have
    sequence: u32,
    /// Android's time for them
    time: i64,
}

impl Sharing {
    fn to_android(&mut self) -> io::Result<()> {
        let sequence = unsafe { GetClipboardSequenceNumber() };
        if sequence == self.sequence {
            return Ok(());
        }
        if let Some(text) = read_windows(self.window).map_err(io::Error::other)?
            && !text.is_empty()
            && text.len() <= MAX_TEXT
        {
            let mut adb = self.connect()?;
            let answer = call(&mut adb, SET, &to_arguments(&clip(&text)))?;
            if answer.first() != Some(&0) {
                return Err(io::Error::other("Android refused the text"));
            }
            self.time = self.describe(&mut adb)?.map_or(0, |about| about.time);
        }
        self.sequence = sequence;
        Ok(())
    }

    fn to_windows(&mut self) -> io::Result<()> {
        let sequence = unsafe { GetClipboardSequenceNumber() };
        let mut adb = self.connect()?;
        // Android tells the user about every look at the text itself, but not about this.
        let Some(about) = self.describe(&mut adb)?.filter(|about| about.time != self.time) else {
            return Ok(());
        };
        let text = read_text(&call(&mut adb, GET, "")?);
        // The user may have copied something in Windows meanwhile.
        if let Some(text) = text.filter(|text| !text.is_empty())
            && unsafe { GetClipboardSequenceNumber() } == sequence
        {
            write_windows(self.window, &text, about.sensitive).map_err(io::Error::other)?;
            self.sequence = unsafe { GetClipboardSequenceNumber() };
        }
        self.time = about.time;
        Ok(())
    }

    fn connect(&self) -> io::Result<Adb<TcpStream>> {
        self.network.connect(adb::PORT).and_then(Adb::connect)
    }

    fn describe(&self, adb: &mut Adb<TcpStream>) -> io::Result<Option<Description>> {
        let answer = call(adb, DESCRIBE, "")?;
        Ok(Parcel(&answer).answer().and_then(|mut parcel| parcel.description()))
    }
}

/// Calls a function of the clipboard service and returns the numbers of its answer.
fn call(adb: &mut Adb<TcpStream>, function: u32, arguments: &str) -> io::Result<Vec<u32>> {
    // As input, since commands may not be this long. The shell garbles long ones if it reads them
    // from the connection itself.
    let script = format!("service call clipboard {function} {arguments} {CALLER}");
    let size = script.len();
    let command = format!("script=$(head -c {size}); eval \"$script\"");
    let output = adb.run(&command, script.as_bytes(), size as u64, |_| ())?;
    let answer = read_dump(&output);
    if answer.is_empty() {
        return Err(io::Error::other("Android's clipboard is not ready"));
    }
    Ok(answer)
}

/// Reads what `service` prints: lines like `0x00000010: 00000001 0000000a '........'`, or a short
/// answer in one line.
fn read_dump(output: &str) -> Vec<u32> {
    let number = |text: &str| {
        (text.len() == 8).then(|| u32::from_str_radix(text, 16).ok()).flatten()
    };
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            if line.starts_with("0x") {
                line.split_once(": ").map(|(_, rest)| rest)
            } else {
                line.strip_prefix("Result: Parcel(")
            }
        })
        .flat_map(|line| line.split_whitespace().map_while(number))
        .collect()
}

fn to_arguments(words: &[u32]) -> String {
    words.iter().map(|&word| format!("i32 {}", word as i32)).collect::<Vec<_>>().join(" ")
}

const NONE: u32 = -1i32 as u32;
/// Marks a set of named values
const BUNDLE: u32 = u32::from_le_bytes(*b"BNDL");

/// Some text the way Android's programs send it to the clipboard service.
fn clip(text: &str) -> Vec<u32> {
    // Android would show a preview of the text each time.
    let mut extras = vec![1];
    push_utf16(&mut extras, "com.android.systemui.SUPPRESS_CLIPBOARD_OVERLAY");
    extras.extend([9, 1]); // The truth value "yes"

    let mut words = vec![1, 1, NONE, 1]; // Something follows; no label; one type
    push_utf16(&mut words, "text/plain");
    words.extend([extras.len() as u32 * 4, BUNDLE]);
    words.extend(extras);
    words.push(0);
    words.extend([0, 0, 0, 3, 0]); // No time, style and classification
    words.extend([0, 0, 0, NONE]);
    words.extend([0, 1, 1]); // No icon; one item; plain text
    push_utf8(&mut words, text);
    words.extend([NONE, 0, 0, 0, 0, 0]); // Nothing but the text
    words
}

fn push_utf8(words: &mut Vec<u32>, text: &str) {
    words.push(text.len() as u32);
    push_bytes(words, text.bytes().chain([0]).collect());
}

fn push_utf16(words: &mut Vec<u32>, text: &str) {
    words.push(text.encode_utf16().count() as u32);
    push_bytes(words, text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect());
}

fn push_bytes(words: &mut Vec<u32>, mut bytes: Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    words.extend(bytes.as_chunks().0.iter().map(|&word| u32::from_le_bytes(word)));
}

/// What is known about Android's clipboard without looking at the text.
#[derive(Debug, PartialEq)]
struct Description {
    time: i64,
    /// Whether it is a password or the like
    sensitive: bool,
}

fn read_text(answer: &[u32]) -> Option<String> {
    let mut parcel = Parcel(answer).answer()?;
    parcel.description()?;
    // The clip follows after values that are all the same: no icon, and at least one item.
    let start = parcel.0.windows(3).take(8).position(|w| w[0] == NONE && w[1] == 0 && w[2] > 0)?;
    parcel.skip(start + 3)?;
    parcel.next()?; // Whether the text has formatting, which would follow
    parcel.utf8()
}

/// The part of an answer that has not been read yet.
struct Parcel<'a>(&'a [u32]);

impl<'a> Parcel<'a> {
    fn next(&mut self) -> Option<u32> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }

    fn skip(&mut self, count: usize) -> Option<&'a [u32]> {
        let (skipped, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(skipped)
    }

    /// Goes past the start of an answer, unless it is an error or empty.
    fn answer(mut self) -> Option<Self> {
        (self.next()? == 0 && self.next()? != 0).then_some(self)
    }

    fn utf8(&mut self) -> Option<String> {
        let length = self.next()?;
        if length == NONE {
            return None;
        }
        let words = self.skip(length as usize / 4 + 1)?;
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        Some(String::from_utf8_lossy(&bytes[..length as usize]).into_owned())
    }

    /// Goes past a set of named values and returns its raw contents.
    fn bundle(&mut self) -> Option<&'a [u32]> {
        match self.next()? {
            0 | NONE => Some(&[]),
            size => {
                self.skip(1)?;
                let contents = self.skip(size as usize / 4)?;
                self.skip(1)?;
                Some(contents)
            }
        }
    }

    fn description(&mut self) -> Option<Description> {
        self.next()?; // Whether the label has formatting
        self.utf8();
        for _ in 0..self.next()? {
            let length = self.next()?;
            self.skip(length as usize / 2 + 1)?;
        }
        let extras = self.bundle()?;
        let mut name = Vec::new();
        push_utf16(&mut name, SENSITIVE);
        let time = self.next()? as i64 | (self.next()? as i64) << 32;
        self.skip(2)?; // Style and classification
        self.bundle()?;
        Some(Description { time, sensitive: extras.windows(name.len()).any(|part| part == name) })
    }
}

/// Windows' clipboard, which only one program can open at a time.
struct OpenedClipboard;

impl OpenedClipboard {
    fn open(window: isize) -> windows::core::Result<Self> {
        const ATTEMPTS: u32 = 50;
        let mut result = Ok(());
        for _ in 0..ATTEMPTS {
            result = unsafe { OpenClipboard(HWND(window as *mut _)) };
            if result.is_ok() {
                return Ok(Self);
            }
            thread::sleep(Duration::from_millis(20));
        }
        result.map(|()| Self)
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

/// The text on Windows' clipboard, if there is any and it is not private.
pub fn read_windows(window: isize) -> windows::core::Result<Option<String>> {
    let _clipboard = OpenedClipboard::open(window)?;
    unsafe {
        let format = CF_UNICODETEXT.0 as u32;
        if IsClipboardFormatAvailable(RegisterClipboardFormatW(PRIVATE)).is_ok()
            || IsClipboardFormatAvailable(format).is_err()
        {
            return Ok(None);
        }
        let memory = HGLOBAL(GetClipboardData(format)?.0);
        let start = GlobalLock(memory).cast::<u16>();
        if start.is_null() {
            return Err(windows::core::Error::from_win32());
        }
        let units = std::slice::from_raw_parts(start, GlobalSize(memory) / 2);
        let end = units.iter().position(|&unit| unit == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..end]).replace("\r\n", "\n");
        let _ = GlobalUnlock(memory);
        Ok(Some(text))
    }
}

pub fn write_windows(window: isize, text: &str, private: bool) -> windows::core::Result<()> {
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let _clipboard = OpenedClipboard::open(window)?;
    unsafe {
        EmptyClipboard()?;
        put(CF_UNICODETEXT.0 as u32, &units)?;
        if private {
            put(RegisterClipboardFormatW(PRIVATE), &[0])?;
        }
    }
    Ok(())
}

/// Adds data to the opened clipboard.
unsafe fn put(format: u32, data: &[u16]) -> windows::core::Result<()> {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, size_of_val(data))?;
        let start = GlobalLock(memory).cast::<u16>();
        if !start.is_null() {
            start.copy_from_nonoverlapping(data.as_ptr(), data.len());
            let _ = GlobalUnlock(memory);
        }
        // Windows owns the memory from then on.
        if let Err(e) = SetClipboardData(format, HANDLE(memory.0)) {
            let _ = GlobalFree(memory);
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Printed by Android 17 for a link, which it recognised as such.
    const LINK: &str = "Result: Parcel(\t
0x00000000: 00000000 00000001 00000001 ffffffff '................'
0x00000010: 00000001 0000000a 00650074 00740078 '........t.e.x.t.'
0x00000020: 0070002f 0061006c 006e0069 00000000 '/.p.l.a.i.n.....'
0x00000030: ffffffff b32e13b1 000001a2 00000000 '................'
0x00000040: 00000003 00000018 4c444e42 00000001 '........BNDL....'
0x00000050: 00000003 00720075 0000006c 00000007 '....u.r.l.......'
0x00000060: 3f800000 00000000 00000000 00000000 '...?............'
0x00000070: 00000000 ffffffff 00000000 00000001 '................'
0x00000080: 00000001 00000019 70747468 2f2f3a73 '........https://'
0x00000090: 6d617865 2e656c70 2f6d6f63 3d623f61 'example.com/a?b='
0x000000a0: 00000063 ffffffff 00000000 00000000 'c...............'
0x000000b0: 00000000                            '....            ')";

    #[test]
    fn androids_answers_are_read() {
        let answer = read_dump(LINK);
        assert_eq!(answer.len(), 45);
        assert_eq!(read_text(&answer).unwrap(), "https://example.com/a?b=c");
        let about = Parcel(&answer).answer().unwrap().description();
        assert_eq!(about, Some(Description { time: 0x1A2_B32E_13B1, sensitive: false }));
        assert_eq!(read_dump("Result: Parcel(00000000    '....')"), [0]);
        assert!(read_dump("service: Service clipboard does not exist").is_empty());
        // Nothing was copied, errors and cut-off answers
        for answer in [&[0, 0][..], &[NONE - 1, 5], &answer[..20], &answer[..36], &[]] {
            assert_eq!(read_text(answer), None);
        }
    }

    #[test]
    fn sent_text_can_be_read() {
        for text in ["a", "four", "it's 日本 😀\nline two"] {
            let answer = [&[0], &clip(text)[..]].concat();
            assert_eq!(read_text(&answer).as_deref(), Some(text));
        }
        assert_eq!(to_arguments(&[1, NONE]), "i32 1 i32 -1");
    }
}
