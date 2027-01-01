use crate::wake::Waker;
use crate::watch::Lines;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Console::{
    GetConsoleMode, GetStdHandle, ReadConsoleInputW, SetConsoleMode, CONSOLE_MODE,
    ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, INPUT_RECORD, KEY_EVENT,
    STD_INPUT_HANDLE,
};

struct ConsoleModeGuard {
    handle: HANDLE,
    orig_mode: CONSOLE_MODE,
}

// Console handles may be used from any thread.
unsafe impl Send for ConsoleModeGuard {}

impl ConsoleModeGuard {
    fn new() -> Option<Self> {
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE).ok()?;
            let mut orig_mode = CONSOLE_MODE(0);
            GetConsoleMode(handle, &mut orig_mode).ok()?;
            let raw_mode = CONSOLE_MODE(
                orig_mode.0
                    & !(ENABLE_LINE_INPUT.0 | ENABLE_ECHO_INPUT.0 | ENABLE_PROCESSED_INPUT.0),
            );
            let _ = SetConsoleMode(handle, raw_mode);
            Some(Self { handle, orig_mode })
        }
    }
}

impl Drop for ConsoleModeGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = SetConsoleMode(self.handle, self.orig_mode);
        }
    }
}

/// Puts characters together from single bytes. The console refuses others, and would keep refusing
/// everything after them.
#[derive(Default)]
struct Characters(Vec<u8>);

impl Characters {
    /// Returns what is to be shown now, if anything.
    fn push(&mut self, byte: u8) -> Option<String> {
        self.0.push(byte);
        match std::str::from_utf8(&self.0) {
            // The rest of the character will follow.
            Err(e) if e.error_len().is_none() => None,
            _ => Some(String::from_utf8_lossy(&std::mem::take(&mut self.0)).into_owned()),
        }
    }
}

pub struct SerialConsole {
    ier: u8,
    iir: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    thre_ip: bool,
    rx_queue: Arc<Mutex<VecDeque<u8>>>,
    lines: Lines,
    characters: Characters,
    /// The last whole line that the guest wrote, until somebody takes it
    pub last_line: Option<String>,
    _console_guard: Option<ConsoleModeGuard>,
}

impl SerialConsole {
    /// `waker` is called when there is keyboard input.
    pub fn new(waker: Waker) -> Self {
        let console_guard = ConsoleModeGuard::new();
        let rx_queue = Arc::new(Mutex::new(VecDeque::new()));
        let rx_clone = Arc::clone(&rx_queue);

        thread::spawn(move || unsafe {
            let Ok(stdin_handle) = GetStdHandle(STD_INPUT_HANDLE) else {
                return;
            };
            let mut records = [INPUT_RECORD::default(); 16];
            let mut num_read = 0u32;

            loop {
                if ReadConsoleInputW(stdin_handle, &mut records, &mut num_read).is_err() {
                    thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }

                let mut pushed = false;
                for rec in &records[..num_read as usize] {
                    if rec.EventType as u32 == KEY_EVENT {
                        let key = rec.Event.KeyEvent;
                        if key.bKeyDown.as_bool() {
                            let ch = key.uChar.UnicodeChar;
                            let mut q = rx_clone.lock().unwrap();
                            if ch != 0 {
                                let b = if ch == 0x0D {
                                    b'\r'
                                } else if ch == 0x08 {
                                    0x7F
                                } else if ch <= 0x7F {
                                    ch as u8
                                } else {
                                    0
                                };
                                if b != 0 {
                                    q.push_back(b);
                                    pushed = true;
                                }
                            } else {
                                let seq: Option<&[u8]> = match key.wVirtualKeyCode {
                                    0x26 => Some(b"\x1b[A"), // Up
                                    0x28 => Some(b"\x1b[B"), // Down
                                    0x27 => Some(b"\x1b[C"), // Right
                                    0x25 => Some(b"\x1b[D"), // Left
                                    _ => None,
                                };
                                if let Some(bytes) = seq {
                                    q.extend(bytes.iter().copied());
                                    pushed = true;
                                }
                            }
                        }
                    }
                }

                if pushed {
                    waker.wake();
                }
            }
        });

        Self {
            ier: 0,
            iir: 0x01,
            lcr: 0,
            mcr: 0,
            scr: 0,
            dll: 0x0C,
            dlm: 0x00,
            thre_ip: false,
            lines: Lines::default(),
            characters: Characters::default(),
            last_line: None,
            rx_queue,
            _console_guard: console_guard,
        }
    }

    pub fn has_pending_irq(&self) -> bool {
        let has_rx = !self.rx_queue.lock().unwrap().is_empty();
        ((self.ier & 0x01) != 0 && has_rx) || ((self.ier & 0x02) != 0 && self.thre_ip)
    }

    pub fn handle_io(&mut self, port: u16, is_write: bool, val: u8) -> u8 {
        let offset = port - 0x3F8;
        let dlab = (self.lcr & 0x80) != 0;

        if is_write {
            match offset {
                0 => {
                    if dlab {
                        self.dll = val;
                    } else {
                        if let Some(text) = self.characters.push(val) {
                            let mut stdout = io::stdout().lock();
                            let _ = stdout.write_all(text.as_bytes());
                            let _ = stdout.flush();
                        }
                        self.last_line = self.lines.push(val).or(self.last_line.take());
                        self.thre_ip = true;
                    }
                }
                1 => {
                    if dlab {
                        self.dlm = val;
                    } else {
                        let was_thre = (self.ier & 0x02) != 0;
                        self.ier = val & 0x0F;
                        if !was_thre && (self.ier & 0x02) != 0 {
                            self.thre_ip = true;
                        }
                    }
                }
                2 => {}
                3 => self.lcr = val,
                4 => self.mcr = val,
                7 => self.scr = val,
                _ => {}
            }
            0
        } else {
            match offset {
                0 => {
                    if dlab {
                        self.dll
                    } else {
                        self.rx_queue.lock().unwrap().pop_front().unwrap_or(0)
                    }
                }
                1 => {
                    if dlab {
                        self.dlm
                    } else {
                        self.ier
                    }
                }
                2 => {
                    let has_rx = !self.rx_queue.lock().unwrap().is_empty();
                    if (self.ier & 0x01) != 0 && has_rx {
                        self.iir = 0xC4;
                    } else if (self.ier & 0x02) != 0 && self.thre_ip {
                        self.thre_ip = false;
                        self.iir = 0xC2;
                    } else {
                        self.iir = 0xC1;
                    }
                    self.iir
                }
                3 => self.lcr,
                4 => self.mcr,
                5 => {
                    let mut lsr = 0x60;
                    if !self.rx_queue.lock().unwrap().is_empty() {
                        lsr |= 0x01;
                    }
                    lsr
                }
                6 => 0xB0,
                7 => self.scr,
                _ => 0xFF,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_characters_are_shown() {
        let mut characters = Characters::default();
        let text: Vec<_> = b"a\xC3\xBC\xE2\x80\xA6".iter().map(|&byte| characters.push(byte)).collect();
        let shown = |text: &str| Some(text.to_string());
        assert_eq!(text, [shown("a"), None, shown("ü"), None, None, shown("…")]);
        // Cut off, and no character at all
        let text: String = b"\xE2\x80b\xFFc".iter().filter_map(|&byte| characters.push(byte)).collect();
        assert_eq!(text, "\u{FFFD}b\u{FFFD}c");
    }
}
