//! What AetherVM's own program in a Windows machine ("AetherVM Tools") can ask for. It reads
//! VMware's query port with another magic number in EAX, and the address of a `Request` in ECX.
//! That works in every Windows without a driver. The answer is in EAX.
//!
//! The program is in `apps/aethervm-player/tools`.

pub use super::tools_files::FilesProgress;
use super::tools_files::{Next, Sending};
pub use super::tools_share::SharedFolder;
use super::tools_share::{News, Sharing};
use super::vmware_messages::Messages;
use crate::clock;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MAGIC: u32 = u32::from_le_bytes(*b"AeVM");
const VERSION: u32 = 3;
/// The first version of the program that can take files
const WITH_FILES: u32 = 2;
/// The first version of the program that can connect a shared folder and change the screen's size
const WITH_SHARING: u32 = 3;

// The commands
/// Comes with the program's version instead of an address, or 0 from the first one
const HELLO: u32 = 1;
/// Asks for the number of the text that was copied last on this computer, or 0
const TEXT_NUMBER: u32 = 2;
/// Asks for that text. The answer is its size, and there is no text if that is more than fits.
const TAKE_TEXT: u32 = 3;
/// Tells about a text that was copied in the machine
const GIVE_TEXT: u32 = 4;
/// Asks for the next folder or file. The answer is the size of its description, or 0 at the end:
/// 1 for a file, its size and time (64 bits each), and its name as UTF-16 that ends with a zero.
const NEXT_FILE: u32 = 5;
/// Asks for the next data of that file. The answer is its size, or 0 at the end.
const READ_FILE: u32 = 6;
/// Tells that the folder or file is complete, or Windows' error number in place of the size
const FILE_DONE: u32 = 7;
/// Asks for the name of the shared folder. The answer is its size as UTF-16, or 0 without one.
const SHARED_NAME: u32 = 8;
/// Starts a connection to the shared folder. The answer is its number, which the other commands
/// have in their upper 16 bits.
const CONNECT: u32 = 9;
/// Sends bytes over it. The answer is 0, or `WAIT` if nothing was taken.
const SEND: u32 = 10;
/// Asks for bytes from it. The answer is their number, or 0 at the end.
const RECEIVE: u32 = 11;
const DISCONNECT: u32 = 12;
/// Asks how large the screen should be. The answer is the width in the upper 16 bits and the height
/// in the lower ones, or 0 if it can stay as it is.
const SCREEN_SIZE: u32 = 13;

/// The answer if the program's memory cannot be reached, perhaps as it is not there yet
pub const NO_MEMORY: u32 = u32::MAX;
const REFUSED: u32 = u32::MAX - 2;
/// The data has not been read yet.
const WAIT: u32 = u32::MAX - 3;
/// The file does not come any more.
const STOPPED: u32 = u32::MAX - 4;
/// Nothing comes over the connection until something was sent.
const IDLE: u32 = u32::MAX - 5;

/// The longest text in bytes, as UTF-16
pub const LONGEST_TEXT: usize = 1 << 20;
/// The most bytes that go over a connection at once
const LARGEST_PIECE: usize = 256 << 10;
/// The program asks several times per second.
const SILENCE: Duration = Duration::from_secs(5);

/// The memory of the program that asks. Only what the program itself may use can be reached.
pub trait ProgramMemory {
    fn read(&self, address: u32, data: &mut [u8]) -> bool;
    fn write(&self, address: u32, data: &[u8]) -> bool;
}

type Receiver = Box<dyn Fn(String) + Send>;
type FilesDone = Box<dyn Fn(Result<(), String>) + Send>;

#[derive(Default)]
struct State {
    /// The text for the machine, as UTF-16, and its number
    text: Vec<u8>,
    number: u32,
    receiver: Option<Receiver>,
    heard: Option<Instant>,
    /// The version of the program
    version: u32,
    files: Option<Sending>,
    files_done: Option<FilesDone>,
    sharing: Sharing,
    screen: Option<(u16, u16)>,
    /// Leads to VMware's Tools, which can set more sizes than this program if they are there too
    vmware: Option<Messages>,
}

impl State {
    fn end_files(&mut self, result: Result<(), String>) {
        if let (Some(_), Some(done)) = (self.files.take(), &self.files_done) {
            done(result);
        }
    }

    /// Handles the commands about the shared folder.
    fn share(&mut self, command: u32, address: u32, size: usize, memory: &dyn ProgramMemory) -> u32 {
        let (command, link) = (command & 0xFFFF, (command >> 16) as u16);
        let size = size.min(LARGEST_PIECE);
        let news = match command {
            SHARED_NAME => {
                let name = self.sharing.name().unwrap_or_default();
                let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
                return match () {
                    _ if name.len() > size => REFUSED,
                    _ if !name.is_empty() && !memory.write(address, &name) => NO_MEMORY,
                    _ => name.len() as u32,
                };
            }
            CONNECT => return self.sharing.connect().map_or(REFUSED, u32::from),
            SEND => self.sharing.send(link, size, |data| memory.read(address, data)),
            RECEIVE => self.sharing.receive(link, size, |data| memory.write(address, data)),
            _ => {
                self.sharing.disconnect(link);
                return 0;
            }
        };
        match news {
            News::Bytes(_) if command == SEND => 0,
            News::Bytes(count) => count as u32,
            News::Wait => WAIT,
            News::Idle => IDLE,
            News::Unreachable => NO_MEMORY,
            News::End if command == SEND => STOPPED,
            News::End => 0,
        }
    }

    /// Gives the program a part of the files.
    fn give(&mut self, command: u32, address: u32, size: usize, memory: &dyn ProgramMemory) -> u32 {
        let is_new = command == NEXT_FILE;
        let Some(files) = &mut self.files else { return if is_new { 0 } else { STOPPED } };
        let next = if is_new { files.next_entry() } else { files.next_data(size) };
        match next {
            Next::Data(data) if data.len() > size => REFUSED,
            Next::Data(data) if !memory.write(address, data) => NO_MEMORY,
            Next::Data(data) => {
                let size = data.len();
                files.take(size);
                size as u32
            }
            Next::Wait => WAIT,
            Next::Gone => STOPPED,
            Next::End => {
                if is_new {
                    self.end_files(Ok(()));
                }
                0
            }
            Next::Failed(e) => {
                self.end_files(Err(e));
                if is_new { 0 } else { STOPPED }
            }
        }
    }
}

/// The host's end. All clones are the same.
#[derive(Clone, Default)]
pub struct Tools(Arc<Mutex<State>>);

impl Tools {
    /// Whether the program runs in the machine.
    pub fn is_running(&self) -> bool {
        self.0.lock().unwrap().heard.is_some_and(|time| clock::elapsed(time) < SILENCE)
    }

    /// Whether the program has probably ended. While files are copied it can be slow to answer.
    pub fn is_lost(&self) -> bool {
        const LONG: Duration = Duration::from_secs(30);
        self.0.lock().unwrap().heard.is_none_or(|time| clock::elapsed(time) > LONG)
    }

    /// Whether the program in the machine is new enough for `send_files`.
    pub fn takes_files(&self) -> bool {
        self.0.lock().unwrap().version >= WITH_FILES
    }

    /// Whether the program in the machine is new enough for a shared folder.
    pub fn can_share(&self) -> bool {
        self.0.lock().unwrap().version >= WITH_SHARING
    }

    pub(crate) fn connect_vmware(&self, messages: Messages) {
        self.0.lock().unwrap().vmware = Some(messages);
    }

    /// Whether the program is there and can change the size of the screen, or VMware's.
    pub fn can_resize(&self) -> bool {
        let vmware = self.0.lock().unwrap().vmware.clone();
        vmware.is_some_and(|vmware| vmware.can_resize()) || self.is_running() && self.can_share()
    }

    /// Asks for a screen of this size, or for none in particular. The program takes the nearest
    /// size that the machine's graphics driver knows, and VMware's Tools take exactly this one.
    pub fn want_screen(&self, size: Option<(u16, u16)>) {
        let mut state = self.0.lock().unwrap();
        state.screen = size;
        if let Some(vmware) = &state.vmware {
            vmware.want_screen(size);
        }
    }

    /// Lets the machine use this folder from now on, or none.
    pub fn share_folder(&self, folder: Option<SharedFolder>) {
        self.0.lock().unwrap().sharing.share(folder);
    }

    /// Puts these files and folders on the desktop of the machine.
    pub fn send_files(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        if state.files.is_some() {
            return Err("Other files are still being copied to the machine.".into());
        }
        let files = Sending::start(paths);
        state.files = Some(files.map_err(|e| format!("The files cannot be copied: {e}"))?);
        Ok(())
    }

    /// How far the files are, or nothing if none are on their way.
    pub fn files_progress(&self) -> Option<FilesProgress> {
        self.0.lock().unwrap().files.as_ref().map(|files| files.progress.clone())
    }

    /// Stops sending files. What the machine has already stays there. `on_files_done` is not called.
    pub fn stop_files(&self) {
        self.0.lock().unwrap().files = None;
    }

    /// Calls this when all files have arrived or something went wrong, on a thread of the machine.
    pub fn on_files_done(&self, done: FilesDone) {
        self.0.lock().unwrap().files_done = Some(done);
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
        let is_known = state.heard.is_some_and(|time| clock::elapsed(time) < SILENCE);
        state.heard = Some(clock::now());
        match command {
            HELLO => {
                // The installer asks too, with 0 if a newer version runs already.
                if address > 0 || !is_known {
                    state.version = address;
                    state.sharing.disconnect_all();
                }
                state.end_files(Err("AetherVM Tools was started again in the machine.".into()));
                VERSION
            }
            TEXT_NUMBER => state.number,
            SCREEN_SIZE if state.vmware.as_ref().is_some_and(Messages::can_resize) => 0,
            SCREEN_SIZE => state.screen.map_or(0, |(width, height)| (width as u32) << 16 | height as u32),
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
            NEXT_FILE | READ_FILE => state.give(command, address, size, memory),
            FILE_DONE => {
                let result = state.files.as_mut().map(|files| files.finish_entry(size as u32));
                if let Some(Err(e)) = result {
                    state.end_files(Err(e));
                }
                0
            }
            _ if (SHARED_NAME..=DISCONNECT).contains(&(command & 0xFFFF)) => {
                state.share(command, address, size, memory)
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

    #[test]
    fn a_shared_folder_is_reached_through_connections() {
        let folder = std::env::temp_dir().join(format!("aethervm-share-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i / 5) as u8).collect();
        std::fs::write(folder.join("large"), &data).unwrap();
        let (tools, memory) = (Tools::default(), Memory(RefCell::new(vec![0; 70_000])));
        ask(&tools, &memory, [HELLO, 2, 0]);
        assert!(!tools.can_share());
        ask(&tools, &memory, [HELLO, VERSION, 0]);
        ask(&tools, &memory, [HELLO, 0, 0]); // The installer
        assert!(tools.can_share() && tools.can_resize());
        tools.want_screen(Some((1280, 720)));
        assert_eq!(ask(&tools, &memory, [SCREEN_SIZE, 0, 0]), 1280 << 16 | 720);
        tools.want_screen(None);
        assert_eq!(ask(&tools, &memory, [SCREEN_SIZE, 0, 0]), 0);
        assert_eq!(ask(&tools, &memory, [SHARED_NAME, 16, 1000]), 0);
        tools.share_folder(Some(SharedFolder { folder: folder.clone(), read_only: true }));
        let name = folder.file_name().unwrap().to_str().unwrap();
        assert_eq!(ask(&tools, &memory, [SHARED_NAME, 16, 1000]) as usize, name.len() * 2);

        let fetch = |link: u32| {
            let request = format!("GET /{name}/large HTTP/1.1\r\nHost: localhost:80\r\n\r\n");
            memory.write(16, request.as_bytes());
            assert_eq!(ask(&tools, &memory, [SEND | link << 16, 16, request.len() as u32]), 0);
            let mut answer = Vec::new();
            loop {
                match ask(&tools, &memory, [RECEIVE | link << 16, 16, 65536]) {
                    WAIT => std::thread::yield_now(),
                    IDLE | 0 => return answer,
                    count => answer.extend(&memory.0.borrow()[16..16 + count as usize]),
                }
            }
        };
        let (one, two) = (ask(&tools, &memory, [CONNECT, 0, 0]), ask(&tools, &memory, [CONNECT, 0, 0]));
        assert!(one != two);
        for link in [one, two, one] {
            let answer = fetch(link);
            assert!(answer.starts_with(b"HTTP/1.1 200") && answer.ends_with(&data));
        }
        // It ends at once, and the numbers of ended connections mean nothing.
        tools.share_folder(None);
        assert!(fetch(two).starts_with(b"HTTP/1.1 404"));
        ask(&tools, &memory, [DISCONNECT | one << 16, 0, 0]);
        assert_eq!(ask(&tools, &memory, [SEND | one << 16, 16, 1]), STOPPED);
        assert_eq!(ask(&tools, &memory, [RECEIVE | one << 16, 16, 1]), 0);
        ask(&tools, &memory, [HELLO, VERSION, 0]);
        assert_eq!(ask(&tools, &memory, [RECEIVE | two << 16, 16, 1]), 0);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn vmwares_tools_come_first_while_they_are_there() {
        use crate::devices::vmware_messages::Registers;
        let (tools, memory) = (Tools::default(), Memory(RefCell::new(vec![0; 64])));
        let vmware = Messages::default();
        tools.connect_vmware(vmware.clone());
        ask(&tools, &memory, [HELLO, VERSION, 0]);
        tools.want_screen(Some((1680, 960)));
        assert_eq!(ask(&tools, &memory, [SCREEN_SIZE, 0, 0]), 1680 << 16 | 960);
        let open = Registers { ebx: 0x4F4C_4354, ecx: 30, edx: 0x5658, ..Default::default() };
        let channel = vmware.step(open);
        assert_eq!(ask(&tools, &memory, [SCREEN_SIZE, 0, 0]), 0);
        vmware.step(Registers { ecx: 6 << 16 | 30, ..channel }); // Closes it
        assert_eq!(ask(&tools, &memory, [SCREEN_SIZE, 0, 0]), 1680 << 16 | 960);
    }

    /// Does what the program does, and returns all folders and files that arrive.
    fn receive(tools: &Tools, memory: &Memory) -> Vec<(String, Option<Vec<u8>>)> {
        let mut found = Vec::new();
        loop {
            let size = match ask(tools, memory, [NEXT_FILE, 16, 1000]) {
                0 => return found,
                WAIT => continue,
                size => size as usize,
            };
            let entry = memory.0.borrow()[16..16 + size].to_vec();
            let name: Vec<u16> =
                entry[20..].chunks(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]])).collect();
            let name = String::from_utf16(name.strip_suffix(&[0]).unwrap()).unwrap();
            let mut data = Vec::new();
            while entry[0] == 1 {
                match ask(tools, memory, [READ_FILE, 16, 1000]) {
                    0 => break,
                    WAIT => {}
                    STOPPED => return found,
                    size => data.extend(&memory.0.borrow()[16..16 + size as usize]),
                }
            }
            assert_eq!(u64::from_le_bytes(entry[4..12].try_into().unwrap()), data.len() as u64);
            found.push((name, (entry[0] == 1).then_some(data)));
            ask(tools, memory, [FILE_DONE, 0, 0]);
        }
    }

    #[test]
    fn files_and_folders_arrive() {
        let folder = std::env::temp_dir().join(format!("aethervm-files-{}", std::process::id()));
        let inner = folder.join("Bücher");
        std::fs::create_dir_all(inner.join("empty")).unwrap();
        let large: Vec<u8> = (0..600_000u32).map(|i| (i / 7) as u8).collect();
        std::fs::write(inner.join("large.bin"), &large).unwrap();
        std::fs::write(folder.join("nothing.txt"), "").unwrap();

        let (tools, memory) = (Tools::default(), Memory(RefCell::new(vec![0; 1016])));
        let results = Arc::new(Mutex::new(Vec::new()));
        let for_tools = Arc::clone(&results);
        tools.on_files_done(Box::new(move |result| for_tools.lock().unwrap().push(result)));
        ask(&tools, &memory, [HELLO, 0, 0]);
        assert!(!tools.takes_files()); // The first version
        ask(&tools, &memory, [HELLO, VERSION, 0]);
        assert!(tools.takes_files() && receive(&tools, &memory).is_empty());

        let paths = vec![inner.clone(), folder.join("nothing.txt")];
        tools.send_files(paths.clone()).unwrap();
        assert!(tools.send_files(paths.clone()).is_err());
        let mut found = receive(&tools, &memory);
        assert_eq!(found[0], ("Bücher".into(), None));
        found.sort();
        let expected = [
            ("Bücher".to_string(), None),
            ("Bücher\\empty".into(), None),
            ("Bücher\\large.bin".into(), Some(large)),
            ("nothing.txt".into(), Some(Vec::new())),
        ];
        assert!(found == expected);
        assert!(tools.files_progress().is_none());
        assert_eq!(results.lock().unwrap().pop(), Some(Ok(())));

        // The user stops it, and sends something else while the program still has the old file.
        tools.send_files(vec![inner.join("large.bin")]).unwrap();
        while ask(&tools, &memory, [NEXT_FILE, 16, 1000]) == WAIT {}
        let progress = tools.files_progress().unwrap();
        assert_eq!((progress.name.as_str(), progress.total, progress.count), ("large.bin", 600_000, 1));
        tools.stop_files();
        assert_eq!(ask(&tools, &memory, [READ_FILE, 16, 1000]), STOPPED);
        tools.send_files(paths).unwrap();
        assert_eq!(ask(&tools, &memory, [READ_FILE, 16, 1000]), STOPPED);
        ask(&tools, &memory, [FILE_DONE, 0, 995]);
        assert_eq!(receive(&tools, &memory).len(), 4);
        assert_eq!(results.lock().unwrap().pop(), Some(Ok(())));

        // The machine has no space, and then the file does not exist.
        tools.send_files(vec![inner.join("large.bin")]).unwrap();
        while ask(&tools, &memory, [NEXT_FILE, 16, 1000]) == WAIT {}
        ask(&tools, &memory, [FILE_DONE, 0, 112]);
        assert!(results.lock().unwrap().pop().unwrap().unwrap_err().contains("large.bin"));
        tools.send_files(vec![folder.join("missing")]).unwrap();
        assert!(receive(&tools, &memory).is_empty());
        assert!(results.lock().unwrap().pop().unwrap().is_err());
        std::fs::remove_dir_all(folder).unwrap();
    }
}
