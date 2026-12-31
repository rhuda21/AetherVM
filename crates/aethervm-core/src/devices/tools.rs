//! What AetherVM's own program in a Windows machine ("AetherVM Tools") can ask for. It reads
//! VMware's query port with another magic number in EAX, and the address of a `Request` in ECX.
//! That works in every Windows without a driver. The answer is in EAX.
//!
//! The program is in `apps/aethervm-player/tools`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MAGIC: u32 = u32::from_le_bytes(*b"AeVM");
const VERSION: u32 = 1;

// The commands
const HELLO: u32 = 1;
/// Asks for the number of the text that was copied last on this computer, or 0
const TEXT_NUMBER: u32 = 2;
/// Asks for that text. The answer is its size, and there is no text if that is more than fits.
const TAKE_TEXT: u32 = 3;
/// Tells about a text that was copied in the machine
const GIVE_TEXT: u32 = 4;

/// The answer if the program's memory cannot be reached, perhaps as it is not there yet
pub const NO_MEMORY: u32 = u32::MAX;
const REFUSED: u32 = u32::MAX - 2;

/// The longest text in bytes, as UTF-16
pub const LONGEST_TEXT: usize = 1 << 20;
/// The program asks several times per second.
const SILENCE: Duration = Duration::from_secs(5);

/// The memory of the program that asks. Only what the program itself may use can be reached.
pub trait ProgramMemory {
    fn read(&self, address: u32, data: &mut [u8]) -> bool;
    fn write(&self, address: u32, data: &[u8]) -> bool;
}

type Receiver = Box<dyn Fn(String) + Send>;

#[derive(Default)]
struct State {
    /// The text for the machine, as UTF-16, and its number
    text: Vec<u8>,
    number: u32,
    receiver: Option<Receiver>,
    heard: Option<Instant>,
}

/// The host's end. All clones are the same.
#[derive(Clone, Default)]
pub struct Tools(Arc<Mutex<State>>);

impl Tools {
    /// Whether the program runs in the machine.
    pub fn is_running(&self) -> bool {
        self.0.lock().unwrap().heard.is_some_and(|time| time.elapsed() < SILENCE)
    }

    /// Offers a text to the machine. Returns false if it is too long.
    pub fn offer_text(&self, text: &str) -> bool {
        let text: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        if text.len() > LONGEST_TEXT {
            return false;
        }
        let mut state = self.0.lock().unwrap();
        state.text = text;
        state.number = state.number.wrapping_add(1).max(1);
        true
    }

    /// Calls this with every text that is copied in the machine, on a thread of the machine.
    pub fn on_text(&self, receiver: Receiver) {
        self.0.lock().unwrap().receiver = Some(receiver);
    }

    /// Carries out the request at this address.
    pub fn answer(&self, request: u32, memory: &dyn ProgramMemory) -> u32 {
        let mut fields = [0; 12];
        if !memory.read(request, &mut fields) {
            return NO_MEMORY;
        }
        let field = |i: usize| u32::from_le_bytes(fields[i * 4..][..4].try_into().unwrap());
        let (command, address, size) = (field(0), field(1), field(2) as usize);
        let mut state = self.0.lock().unwrap();
        state.heard = Some(Instant::now());
        match command {
            HELLO => VERSION,
            TEXT_NUMBER => state.number,
            TAKE_TEXT => {
                if state.text.len() <= size && !memory.write(address, &state.text) {
                    return NO_MEMORY;
                }
                state.text.len() as u32
            }
            GIVE_TEXT if size <= LONGEST_TEXT => {
                let mut text = vec![0; size];
                if !memory.read(address, &mut text) {
                    return NO_MEMORY;
                }
                let units = text.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
                let units: Vec<u16> = units.take_while(|&unit| unit != 0).collect();
                if let Some(receiver) = &state.receiver {
                    receiver(String::from_utf16_lossy(&units));
                }
                0
            }
            _ => REFUSED,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Memory(RefCell<Vec<u8>>);

    impl ProgramMemory for Memory {
        fn read(&self, address: u32, data: &mut [u8]) -> bool {
            let memory = self.0.borrow();
            let found = memory.get(address as usize..address as usize + data.len());
            found.map(|found| data.copy_from_slice(found)).is_some()
        }

        fn write(&self, address: u32, data: &[u8]) -> bool {
            let mut memory = self.0.borrow_mut();
            let place = memory.get_mut(address as usize..address as usize + data.len());
            place.map(|place| place.copy_from_slice(data)).is_some()
        }
    }

    fn ask(tools: &Tools, memory: &Memory, request: [u32; 3]) -> u32 {
        memory.write(0, &request.map(u32::to_le_bytes).concat());
        tools.answer(0, memory)
    }

    #[test]
    fn texts_go_both_ways() {
        let (tools, memory) = (Tools::default(), Memory(RefCell::new(vec![0; 64])));
        assert!(!tools.is_running());
        assert_eq!(ask(&tools, &memory, [HELLO, 0, 0]), VERSION);
        assert!(tools.is_running());

        assert_eq!(ask(&tools, &memory, [TEXT_NUMBER, 0, 0]), 0);
        assert!(tools.offer_text("Hé"));
        assert_eq!(ask(&tools, &memory, [TEXT_NUMBER, 0, 0]), 1);
        assert_eq!(ask(&tools, &memory, [TAKE_TEXT, 32, 3]), 4);
        assert_eq!(memory.0.borrow()[32..36], [0; 4]); // Does not fit
        assert_eq!(ask(&tools, &memory, [TAKE_TEXT, 32, 32]), 4);
        assert_eq!(memory.0.borrow()[32..36], *b"H\0\xE9\0");

        let received = Arc::new(Mutex::new(Vec::new()));
        let for_tools = Arc::clone(&received);
        tools.on_text(Box::new(move |text| for_tools.lock().unwrap().push(text)));
        assert_eq!(ask(&tools, &memory, [GIVE_TEXT, 32, 4]), 0);
        assert_eq!(*received.lock().unwrap(), ["Hé"]);
    }

    #[test]
    fn bad_requests_are_refused() {
        let (tools, memory) = (Tools::default(), Memory(RefCell::new(vec![0; 64])));
        assert_eq!(tools.answer(60, &memory), NO_MEMORY);
        assert_eq!(ask(&tools, &memory, [GIVE_TEXT, 60, 8]), NO_MEMORY);
        assert_eq!(ask(&tools, &memory, [GIVE_TEXT, 0, u32::MAX]), REFUSED);
        assert_eq!(ask(&tools, &memory, [99, 0, 0]), REFUSED);
        tools.offer_text("text");
        assert_eq!(ask(&tools, &memory, [TAKE_TEXT, 60, 100]), NO_MEMORY);
        assert!(!tools.offer_text(&"x".repeat(LONGEST_TEXT)));
    }
}
