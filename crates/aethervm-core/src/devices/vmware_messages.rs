//! The channel through which VMware's drivers send messages to the host. The driver of the graphics
//! card tells there what it does, which goes to the log. It also asks for settings, of which it only
//! gets those that have it tell more.
//!
//! VMware's own Tools, if the user has installed them in the machine, open another kind of channel, on
//! which they ask for orders all the time. That is how the screen gets exactly the size of the
//! window: the graphics driver takes sizes outside its list only from them.
//!
//! Each step is a read of VMware's query port, with everything in the registers.

use crate::clock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REMOTE_CALLS: u32 = 0x4943_5052; // "RPCI"
const ORDERS: u32 = 0x4F4C_4354; // "TCLO"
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

/// VMware's Tools ask for orders several times per second.
const SILENCE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Order {
    /// Comes first, and has the program tell who it is
    Reset,
    TellAbilities,
    Resize((u16, u16)),
}

impl Order {
    fn text(self) -> String {
        match self {
            Order::Reset => "reset".into(),
            Order::TellAbilities => "Capabilities_Register".into(),
            Order::Resize((width, height)) => format!("Resolution_Set {width} {height}"),
        }
    }
}

/// What is known about a program that takes orders
#[derive(Default)]
struct Servant {
    heard: Option<Instant>,
    /// The order that it has not answered yet, and when it got that
    busy: Option<(Order, Instant)>,
    /// The last order before the sizes
    greeted: Option<Order>,
    /// The size it was asked for last
    size: Option<(u16, u16)>,
    /// Whether it refused that size
    has_failed: bool,
    /// Whether it does not know such orders at all. VMware's Tools are several programs.
    cannot_resize: bool,
}

impl Servant {
    fn next(&self, wanted: Option<(u16, u16)>) -> Option<Order> {
        match self.greeted {
            _ if self.busy.is_some() => None,
            None => Some(Order::Reset),
            Some(Order::Reset) => Some(Order::TellAbilities),
            _ if self.cannot_resize || wanted == self.size => None,
            _ => wanted.map(Order::Resize),
        }
    }

    fn answer(&mut self, text: &str) {
        let Some((order, _)) = self.busy.take() else { return };
        let is_good = text.starts_with("OK");
        match order {
            Order::Resize(_) if !is_good => {
                self.has_failed = true;
                self.cannot_resize |= text.to_ascii_lowercase().contains("unknown command");
            }
            Order::Resize(_) => {}
            greeting => self.greeted = Some(greeting),
        }
    }

    /// Whether it is there and will set the next size, as far as anybody knows.
    fn can_resize(&self) -> bool {
        let is_recent = |time: Instant| clock::elapsed(time) < SILENCE;
        self.heard.is_some_and(is_recent)
            && self.busy.is_none_or(|(_, time)| is_recent(time))
            && !self.has_failed
            && !self.cannot_resize
    }
}

#[derive(Default)]
struct Channel {
    /// For a channel with orders
    servant: Option<Servant>,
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
    /// The size of the screen that the user wants
    wanted: Option<(u16, u16)>,
}

/// All clones are the same.
#[derive(Clone, Default)]
pub struct Messages(Arc<Mutex<State>>);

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

    /// Asks VMware's Tools for a screen of exactly this size, or for none in particular.
    pub fn want_screen(&self, size: Option<(u16, u16)>) {
        let mut state = self.0.lock().unwrap();
        state.wanted = size;
        for servant in state.channels.iter_mut().flatten().filter_map(|it| it.servant.as_mut()) {
            if servant.size != size {
                // Another size may work, and so may the same one later.
                (servant.size, servant.has_failed) = (None, false);
            }
        }
    }

    /// Whether VMware's Tools are there and do that.
    pub fn can_resize(&self) -> bool {
        let state = self.0.lock().unwrap();
        let mut servants = state.channels.iter().flatten().filter_map(|it| it.servant.as_ref());
        servants.any(Servant::can_resize)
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
        if let Some(servant) = &mut channel.servant {
            servant.heard = Some(clock::now());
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
            RECEIVE_SIZE => {
                let order = channel.servant.as_ref().and_then(|it| it.next(self.wanted));
                if let (Some(order), Some(servant)) = (order, &mut channel.servant) {
                    channel.reply = order.text().into_bytes();
                    servant.busy = Some((order, clock::now()));
                    if let Order::Resize(size) = order {
                        servant.size = Some(size);
                    }
                }
                if channel.reply.is_empty() {
                    return Some(SUCCESS);
                }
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
        if purpose != REMOTE_CALLS && purpose != ORDERS {
            self.tell(&format!("The guest wants another channel: {purpose:#x}"));
            return None;
        }
        // Programs that were ended did not close theirs.
        let is_gone = |channel: &Channel| {
            let heard = channel.servant.as_ref().and_then(|servant| servant.heard);
            heard.is_some_and(|time| clock::elapsed(time) > 12 * SILENCE)
        };
        let is_free = |slot: &Option<Channel>| slot.as_ref().is_none_or(is_gone);
        let place = self.channels.iter().position(is_free)?;
        self.opened = self.opened.wrapping_add(1);
        let number = self.opened.wrapping_mul(0x9E37_79B9);
        let cookie = if has_cookie { (number, !number) } else { (0, 0) };
        let servant = Servant { heard: Some(clock::now()), ..Default::default() };
        let servant = (purpose == ORDERS).then_some(servant);
        self.channels[place] = Some(Channel { servant, cookie, ..Default::default() });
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
        if let Some(servant) = &mut channel.servant {
            // It also sends nothing at all, just to say that it is there.
            if let (false, Some((order, _))) = (text.is_empty(), servant.busy) {
                servant.answer(&text);
                self.tell(&format!("VMware Tools were told \"{}\": {text}", order.text()));
            }
            return;
        }
        let (note, reply) = match text.split_once(' ') {
            Some(("log", _)) => ("", "1 ".to_string()),
            Some(("info-get", name)) => {
                let name = name.trim_end_matches('\0');
                match SETTINGS.iter().find(|setting| setting.0 == name) {
                    Some((_, val)) => (", answered", format!("1 {val}")),
                    None => (", refused", "0 No value found".to_string()),
                }
            }
            Some((name, _)) if name.starts_with("tools.capability.") => ("", "1 ".to_string()),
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

    /// Does one round of what VMware's Tools do: sends the last answer and asks for an order.
    fn serve(messages: &Messages, channel: Registers, answer: &str) -> Option<String> {
        step(messages, channel, SEND_SIZE, answer.len() as u32);
        for part in answer.as_bytes().chunks(4) {
            let val = part.iter().rev().fold(0, |val, &byte| val << 8 | byte as u32);
            assert_eq!(step(messages, channel, SEND_PART, val).0, SUCCESS);
        }
        let (status, size) = step(messages, channel, RECEIVE_SIZE, 0);
        if status & HAS_REPLY == 0 {
            return None;
        }
        let mut order = Vec::new();
        while order.len() < size.ebx as usize {
            order.extend(step(messages, channel, RECEIVE_PART, 1).1.ebx.to_le_bytes());
        }
        order.truncate(size.ebx as usize);
        step(messages, channel, RECEIVE_END, 1);
        Some(String::from_utf8(order).unwrap())
    }

    #[test]
    fn gives_orders_about_the_screen() {
        let messages = Messages::default();
        let start = Registers { edx: 0x5658, ..Default::default() };
        let open = || step(&messages, start, OPEN, ORDERS | WITH_COOKIE).1;
        let (service, user) = (open(), open());
        for channel in [service, user] {
            assert_eq!(serve(&messages, channel, "").unwrap(), "reset");
            assert_eq!(serve(&messages, channel, "OK ATR toolbox").unwrap(), "Capabilities_Register");
            assert_eq!(serve(&messages, channel, "OK "), None);
            assert_eq!(serve(&messages, channel, ""), None);
        }
        messages.want_screen(Some((1680, 960)));
        for channel in [service, user] {
            assert_eq!(serve(&messages, channel, "").unwrap(), "Resolution_Set 1680 960");
        }
        // One of the programs does not know that, which does not matter.
        assert_eq!(serve(&messages, service, "ERROR Unknown Command"), None);
        assert_eq!(serve(&messages, user, "OK "), None);
        assert!(messages.can_resize());
        messages.want_screen(None);
        assert_eq!(serve(&messages, user, ""), None);
        messages.want_screen(Some((4000, 4000)));
        assert_eq!(serve(&messages, service, ""), None);
        assert_eq!(serve(&messages, user, "").unwrap(), "Resolution_Set 4000 4000");
        assert_eq!(serve(&messages, user, "ERROR "), None);
        // AetherVM's own program has to do it then, until there is another size.
        assert!(!messages.can_resize());
        messages.want_screen(Some((1000, 700)));
        assert!(messages.can_resize());
        step(&messages, user, CLOSE, 0);
        assert!(!messages.can_resize());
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
