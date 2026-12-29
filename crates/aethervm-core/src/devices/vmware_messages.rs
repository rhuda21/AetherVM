//! The channel through which VMware's drivers send messages to the host. The driver of the graphics
//! card tells there what it does, which goes to the log. It also asks for settings, of which it only
//! gets those that have it tell more.
//!
//! Each step is a read of VMware's query port, with everything in the registers.

use std::sync::Mutex;

const REMOTE_CALLS: u32 = 0x4943_5052; // "RPCI"
/// Asks for a number that only the owner of the channel knows
const WITH_COOKIE: u32 = 1 << 31;

// The steps
const OPEN: u16 = 0;
const SEND_SIZE: u16 = 1;
const SEND_PART: u16 = 2;
const RECEIVE_SIZE: u16 = 3;
const RECEIVE_PART: u16 = 4;
const RECEIVE_END: u16 = 5;
const CLOSE: u16 = 6;

// How a step went
const FAILED: u16 = 0;
const SUCCESS: u16 = 1 << 0;
const HAS_REPLY: u16 = 1 << 1;

const MOST_CHANNELS: usize = 8;
const LONGEST_MESSAGE: usize = 64 << 10;
const LONGEST_LINE: usize = 1000;
const MOST_LINES: usize = 20_000;

/// Has the parts of the graphics driver tell more. Those for the pointer and the like would tell too
/// much.
const SETTINGS: [(&str, &str); 12] = [
    ("guestinfo.svga.wddm.miniportLogging", "1"),
    ("guestinfo.svga.wddm.usermodeLogging", "1"),
    ("guestinfo.loglevel.vm3d.miniport", "5"),
    ("guestinfo.loglevel.vm3d.cmd", "5"),
    ("guestinfo.loglevel.vm3d.cmdBuffer", "5"),
    ("guestinfo.loglevel.vm3d.allocation", "5"),
    ("guestinfo.loglevel.vm3d.present", "5"),
    ("guestinfo.loglevel.vm3d.devapi", "5"),
    ("guestinfo.loglevel.vm3d.service", "5"),
    ("guestinfo.loglevel.vm3d.dx9um", "10"),
    ("guestinfo.loglevel.vm3d.dx10um", "10"),
    ("guestinfo.loglevel.vm3d.dx12um", "10"),
];

/// Those that matter, besides EAX. The upper half of ECX is the step and then how it went, the one
/// of EDX the channel. EBX has sizes and parts of messages.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Registers {
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
    pub esi: u32,
    pub edi: u32,
}

#[derive(Default)]
struct Channel {
    cookie: (u32, u32),
    /// How long the message will be
    size: usize,
    message: Vec<u8>,
    reply: Vec<u8>,
    /// How much of the reply the guest has
    taken: usize,
}

#[derive(Default)]
struct State {
    channels: [Option<Channel>; MOST_CHANNELS],
    opened: u32,
    lines: usize,
}

#[derive(Default)]
pub struct Messages(Mutex<State>);

fn with_upper(val: u32, upper: u16) -> u32 {
    val & 0xFFFF | (upper as u32) << 16
}

impl Messages {
    /// Runs one step, and returns the registers after it.
    pub fn step(&self, registers: Registers) -> Registers {
        let mut state = self.0.lock().unwrap();
        let mut after = registers;
        let status = state.step(&mut after);
        after.ecx = with_upper(after.ecx, status.unwrap_or(FAILED));
        after
    }
}

impl State {
    fn step(&mut self, registers: &mut Registers) -> Option<u16> {
        let step = (registers.ecx >> 16) as u16;
        if step == OPEN {
            return self.open(registers);
        }
        let place = (registers.edx >> 16) as usize;
        let slot = self.channels.get_mut(place)?;
        let channel = slot.as_mut()?;
        if channel.cookie != (registers.esi, registers.edi) {
            return None;
        }
        match step {
            SEND_SIZE => {
                let size = registers.ebx as usize;
                if size > LONGEST_MESSAGE {
                    return None;
                }
                (channel.size, channel.taken) = (size, 0);
                channel.message.clear();
                channel.reply.clear();
                if size == 0 {
                    self.receive(place);
                }
            }
            SEND_PART => {
                let missing = channel.size - channel.message.len();
                if missing == 0 {
                    return None;
                }
                let part = registers.ebx.to_le_bytes();
                channel.message.extend(&part[..missing.min(4)]);
                if missing <= 4 {
                    self.receive(place);
                }
            }
            RECEIVE_SIZE if channel.reply.is_empty() => {}
            RECEIVE_SIZE => {
                registers.ebx = channel.reply.len() as u32;
                registers.edx = with_upper(registers.edx, SEND_SIZE);
                channel.taken = 0;
                return Some(SUCCESS | HAS_REPLY);
            }
            RECEIVE_PART => {
                let rest = &channel.reply[channel.taken..];
                let count = rest.len().min(4);
                let mut part = [0; 4];
                part[..count].copy_from_slice(&rest[..count]);
                channel.taken += count;
                registers.ebx = u32::from_le_bytes(part);
                registers.edx = with_upper(registers.edx, SEND_PART);
            }
            RECEIVE_END => channel.reply.clear(),
            CLOSE => *slot = None,
            _ => return None,
        }
        Some(SUCCESS)
    }

    fn open(&mut self, registers: &mut Registers) -> Option<u16> {
        let has_cookie = registers.ebx & WITH_COOKIE != 0;
        let purpose = registers.ebx & !WITH_COOKIE;
        if purpose != REMOTE_CALLS {
            self.tell(&format!("The guest wants another channel: {purpose:#x}"));
            return None;
        }
        let place = self.channels.iter().position(Option::is_none)?;
        self.opened = self.opened.wrapping_add(1);
        let number = self.opened.wrapping_mul(0x9E37_79B9);
        let cookie = if has_cookie { (number, !number) } else { (0, 0) };
        self.channels[place] = Some(Channel { cookie, ..Default::default() });
        registers.edx = with_upper(registers.edx, place as u16);
        if has_cookie {
            (registers.esi, registers.edi) = cookie;
        }
        Some(SUCCESS)
    }

    /// Takes a whole message.
    fn receive(&mut self, place: usize) {
        let Some(channel) = &mut self.channels[place] else { return };
        let text = String::from_utf8_lossy(&channel.message).into_owned();
        let (note, reply) = match text.split_once(' ') {
            Some(("log", _)) => ("", "1 ".to_string()),
            Some(("info-get", name)) => {
                let name = name.trim_end_matches('\0');
                match SETTINGS.iter().find(|setting| setting.0 == name) {
                    Some((_, val)) => (", answered", format!("1 {val}")),
                    None => (", refused", "0 No value found".to_string()),
                }
            }
            _ => (", refused", "0 Unknown command".to_string()),
        };
        channel.reply = reply.into_bytes();
        for line in text.lines() {
            self.tell(&format!("The guest says{note}: {line}"));
        }
    }

    /// The guest decides what is in the text, so it is kept harmless and short.
    fn tell(&mut self, text: &str) {
        self.lines += 1;
        if self.lines <= MOST_LINES {
            let is_plain = |c: &char| !c.is_control();
            let text: String = text.chars().filter(is_plain).take(LONGEST_LINE).collect();
            println!("[VMware messages] {text}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(messages: &Messages, like: Registers, step: u16, ebx: u32) -> (u16, Registers) {
        let after = messages.step(Registers { ebx, ecx: with_upper(30, step), ..like });
        assert_eq!(after.ecx & 0xFFFF, 30);
        ((after.ecx >> 16) as u16, after)
    }

    /// Does what VMware's programs do.
    fn call(messages: &Messages, channel: Registers, text: &str) -> String {
        assert_eq!(step(messages, channel, SEND_SIZE, text.len() as u32).0, SUCCESS);
        for part in text.as_bytes().chunks(4) {
            let val = part.iter().rev().fold(0, |val, &byte| val << 8 | byte as u32);
            assert_eq!(step(messages, channel, SEND_PART, val).0, SUCCESS);
        }
        assert_eq!(step(messages, channel, SEND_PART, 0).0, FAILED); // Too much
        let (status, size) = step(messages, channel, RECEIVE_SIZE, 0);
        assert_eq!((status, size.edx >> 16), (SUCCESS | HAS_REPLY, SEND_SIZE as u32));
        let mut reply = Vec::new();
        while reply.len() < size.ebx as usize {
            let (status, part) = step(messages, channel, RECEIVE_PART, SUCCESS as u32);
            assert_eq!((status, part.edx >> 16), (SUCCESS, SEND_PART as u32));
            reply.extend(part.ebx.to_le_bytes());
        }
        reply.truncate(size.ebx as usize);
        assert_eq!(step(messages, channel, RECEIVE_END, SUCCESS as u32).0, SUCCESS);
        assert_eq!(step(messages, channel, RECEIVE_SIZE, 0).0, SUCCESS); // Nothing more
        String::from_utf8(reply).unwrap()
    }

    #[test]
    fn takes_messages_and_answers() {
        let messages = Messages::default();
        let start = Registers { edx: 0x5658, ..Default::default() };
        let (status, channel) = step(&messages, start, OPEN, REMOTE_CALLS | WITH_COOKIE);
        assert_eq!((status, channel.edx & 0xFFFF), (SUCCESS, 0x5658));
        assert_eq!(call(&messages, channel, "log hello\x1b[2J\nagain"), "1 ");
        assert_eq!(call(&messages, channel, "info-get guestinfo.x"), "0 No value found");
        let setting = "info-get guestinfo.loglevel.vm3d.dx10um";
        assert_eq!(call(&messages, channel, setting), "1 10");
        assert_eq!(call(&messages, channel, "abcd"), "0 Unknown command");
        assert_eq!(step(&messages, channel, CLOSE, 0).0, SUCCESS);
        assert_eq!(step(&messages, channel, SEND_SIZE, 4).0, FAILED);
    }

    #[test]
    fn survives_nonsense() {
        let messages = Messages::default();
        let start = Registers::default();
        assert_eq!(step(&messages, start, OPEN, 0x1234).0, FAILED);
        let (_, channel) = step(&messages, start, OPEN, REMOTE_CALLS | WITH_COOKIE);
        assert_eq!(step(&messages, Registers { esi: 1, ..channel }, SEND_SIZE, 4).0, FAILED);
        assert_eq!(step(&messages, channel, SEND_SIZE, u32::MAX).0, FAILED);
        assert_eq!(step(&messages, channel, RECEIVE_PART, 1).0, SUCCESS);
        assert_eq!(step(&messages, channel, 99, 1).0, FAILED);
        let far = Registers { edx: u32::MAX, ..channel };
        assert_eq!(step(&messages, far, SEND_SIZE, 4).0, FAILED);
        assert_eq!(step(&messages, channel, SEND_SIZE, 0).0, SUCCESS);
        let opened = (0..100).filter(|_| step(&messages, start, OPEN, REMOTE_CALLS).0 == SUCCESS);
        assert_eq!(opened.count(), MOST_CHANNELS - 1);
    }
}
