//! A TPM 2.0 chip with the usual registers (TIS, also called FIFO). What it does with the commands
//! comes from `aethervm_tpm.dll`, which is Microsoft's own TPM.

use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use windows::core::{s, PCSTR, PCWSTR};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
};

pub const BASE: u32 = 0xFED4_0000;
pub const SIZE: u32 = LOCALITY_SIZE * LOCALITY_COUNT as u32;
/// Each has its own registers. Only one can use the TPM at a time.
const LOCALITY_COUNT: usize = 5;
const LOCALITY_SIZE: u32 = 0x1000;
/// The longest command and answer
const BUFFER_SIZE: usize = 4096;

// Registers
const ACCESS: u32 = 0x00;
const INTERFACE_ABILITIES: u32 = 0x14;
const STATUS: u32 = 0x18;
const DATA: u32 = 0x24;
const INTERFACE_ID: u32 = 0x30;
const MORE_DATA: u32 = 0x80;
const MORE_DATA_END: u32 = 0x100;
const VENDOR_ID: u32 = 0xF00;
const REVISION: u32 = 0xF04;

const ACCESS_VALID: u32 = 0x80;
const ACCESS_ACTIVE: u32 = 0x20;
const ACCESS_SEIZED: u32 = 0x10;
const ACCESS_SEIZE: u32 = 0x08;
const ACCESS_PENDING: u32 = 0x04;
const ACCESS_REQUEST: u32 = 0x02;
/// Nobody has started a system in the special way that this is about.
const ACCESS_NOT_ESTABLISHED: u32 = 0x01;

const STATUS_VALID: u32 = 0x80;
const STATUS_READY: u32 = 0x40;
const STATUS_GO: u32 = 0x20;
const STATUS_HAS_DATA: u32 = 0x10;
const STATUS_EXPECTS: u32 = 0x08;
const STATUS_TESTED: u32 = 0x04;
const STATUS_RETRY: u32 = 0x02;
const STATUS_IS_TPM2: u32 = 1 << 26;

/// Version 1.3 for TPM 2.0, up to 64 bytes at once, and no interrupts
const ABILITIES: u32 = 3 << 28 | 3 << 9;
/// These registers, and five localities
const INTERFACE: u32 = 1 << 13 | 1 << 8;
/// Microsoft, as it is their TPM
const VENDOR: u32 = 0x0001_1414;

/// The answer that means that the TPM has failed
const FAILURE: [u8; 10] = [0x80, 0x01, 0, 0, 0, 10, 0, 0, 1, 1];

/// Runs a command and returns the answer.
type Runner = Box<dyn FnMut(&[u8]) -> Vec<u8> + Send>;

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Idle,
    Ready,
    Receiving,
    Running,
    Done,
}

pub struct Tpm {
    active: Option<usize>,
    requested: [bool; LOCALITY_COUNT],
    seized: [bool; LOCALITY_COUNT],
    state: State,
    /// The command, or later its answer
    buffer: Vec<u8>,
    /// How much of the answer has been read
    position: usize,
    /// The number of the last command. Answers to others are not wanted any more.
    number: u64,
    commands: Option<Sender<(u64, Vec<u8>)>>,
    answers: Receiver<(u64, Vec<u8>)>,
    worker: Option<JoinHandle<()>>,
}

impl Tpm {
    /// Switches on the TPM from `library`, which keeps its keys in the file `state`. It makes a new
    /// one if there is no such file.
    pub fn open(library: &Path, state: &Path) -> io::Result<Self> {
        let mut engine = Engine::start(library, state)?;
        Ok(Self::new(Box::new(move |command| engine.run(command))))
    }

    /// Commands run on a thread of their own, as new keys can take seconds.
    fn new(mut run: Runner) -> Self {
        let (commands, waiting) = mpsc::channel::<(u64, Vec<u8>)>();
        let (sender, answers) = mpsc::channel();
        let worker = thread::spawn(move || {
            for (number, command) in waiting {
                if sender.send((number, run(&command))).is_err() {
                    return;
                }
            }
        });
        Self {
            active: None,
            requested: [false; LOCALITY_COUNT],
            seized: [false; LOCALITY_COUNT],
            state: State::Idle,
            buffer: Vec::new(),
            position: 0,
            number: 0,
            commands: Some(commands),
            answers,
            worker: Some(worker),
        }
    }

    /// The offset within the registers of a guest address.
    pub fn offset(gpa: u64) -> Option<u32> {
        let offset = gpa.checked_sub(BASE as u64)?;
        (offset < SIZE as u64).then_some(offset as u32)
    }

    pub fn read(&mut self, offset: u32, size: u8) -> u64 {
        let (locality, register) = ((offset / LOCALITY_SIZE) as usize, offset % LOCALITY_SIZE);
        self.look_for_answer();
        if is_data(register) {
            let bytes = (0..size.min(8)).map(|i| (self.next_byte(locality) as u64) << (i * 8));
            return bytes.sum();
        }
        let val = match register & !3 {
            ACCESS => self.access(locality),
            INTERFACE_ABILITIES => ABILITIES,
            STATUS if self.active == Some(locality) => self.status(),
            INTERFACE_ID => INTERFACE,
            VENDOR_ID => VENDOR,
            REVISION => 1,
            0x08..=0x10 => 0, // There are no interrupts.
            _ => u32::MAX,
        };
        val as u64 >> ((register & 3) * 8)
    }

    pub fn write(&mut self, offset: u32, size: u8, val: u64) {
        let (locality, register) = ((offset / LOCALITY_SIZE) as usize, offset % LOCALITY_SIZE);
        self.look_for_answer();
        if register == ACCESS {
            return self.change_access(locality, val as u32);
        }
        if self.active != Some(locality) {
            return;
        }
        if is_data(register) {
            val.to_le_bytes().iter().take(size as usize).for_each(|&byte| self.take_byte(byte));
        } else if register == STATUS {
            self.control(val as u32);
        }
    }

    fn access(&self, locality: usize) -> u32 {
        let is_active = self.active == Some(locality);
        let is_wanted = |other: usize| other != locality && self.requested[other];
        let mut val = ACCESS_VALID | ACCESS_NOT_ESTABLISHED;
        for (is_set, bit) in [
            (is_active, ACCESS_ACTIVE),
            (self.seized[locality], ACCESS_SEIZED),
            ((0..LOCALITY_COUNT).any(is_wanted), ACCESS_PENDING),
            (self.requested[locality], ACCESS_REQUEST),
        ] {
            val |= if is_set { bit } else { 0 };
        }
        val
    }

    fn change_access(&mut self, locality: usize, val: u32) {
        if val & ACCESS_SEIZED != 0 {
            self.seized[locality] = false;
        }
        if val & ACCESS_ACTIVE != 0 {
            self.requested[locality] = false;
            if self.active == Some(locality) {
                let next = self.requested.iter().rposition(|&wanted| wanted);
                self.activate(next);
            }
        }
        if val & ACCESS_REQUEST != 0 && self.active != Some(locality) {
            match self.active {
                None => self.activate(Some(locality)),
                Some(_) => self.requested[locality] = true,
            }
        }
        if val & ACCESS_SEIZE != 0 && self.active.is_some_and(|active| active < locality) {
            self.seized[self.active.unwrap()] = true;
            self.activate(Some(locality));
        }
    }

    fn activate(&mut self, locality: Option<usize>) {
        self.active = locality;
        if let Some(locality) = locality {
            self.requested[locality] = false;
        }
        self.begin(State::Idle);
    }

    fn status(&self) -> u32 {
        let left = BUFFER_SIZE - self.buffer.len().min(BUFFER_SIZE);
        let (bits, burst) = match self.state {
            State::Idle => (0, 0),
            State::Ready => (STATUS_VALID | STATUS_READY, left),
            State::Receiving if self.is_complete() => (STATUS_VALID, left),
            State::Receiving => (STATUS_VALID | STATUS_EXPECTS, left),
            State::Running => (0, 0),
            State::Done if self.position == self.buffer.len() => (STATUS_VALID, 0),
            State::Done => (STATUS_VALID | STATUS_HAS_DATA, self.buffer.len() - self.position),
        };
        STATUS_IS_TPM2 | STATUS_TESTED | bits | (burst as u32) << 8
    }

    fn control(&mut self, val: u32) {
        if val & STATUS_READY != 0 {
            self.begin(State::Ready);
        } else if val & STATUS_GO != 0 && self.state == State::Receiving && self.is_complete() {
            let command = std::mem::take(&mut self.buffer);
            self.begin(State::Running);
            if let Some(commands) = &self.commands {
                let _ = commands.send((self.number, command));
            }
        } else if val & STATUS_RETRY != 0 && self.state == State::Done {
            self.position = 0;
        }
    }

    /// Forgets the command and its answer.
    fn begin(&mut self, state: State) {
        self.state = state;
        self.buffer.clear();
        self.position = 0;
        self.number += 1;
    }

    /// Whether the command is as long as it says.
    fn is_complete(&self) -> bool {
        let size = self.buffer.get(2..6).map(|size| u32::from_be_bytes(size.try_into().unwrap()));
        size.is_some_and(|size| self.buffer.len() >= (size as usize).max(10))
    }

    fn take_byte(&mut self, byte: u8) {
        if self.state == State::Ready {
            self.state = State::Receiving;
        }
        if self.state == State::Receiving && !self.is_complete() && self.buffer.len() < BUFFER_SIZE {
            self.buffer.push(byte);
        }
    }

    fn next_byte(&mut self, locality: usize) -> u8 {
        if self.active != Some(locality) || self.state != State::Done {
            return 0xFF;
        }
        let byte = self.buffer.get(self.position).copied();
        self.position += byte.is_some() as usize;
        byte.unwrap_or(0xFF)
    }

    fn look_for_answer(&mut self) {
        while let Ok((number, answer)) = self.answers.try_recv() {
            if number == self.number && self.state == State::Running {
                self.buffer = if answer.is_empty() { FAILURE.to_vec() } else { answer };
                self.state = State::Done;
            }
        }
    }
}

impl Drop for Tpm {
    /// Waits for the last command, so that its keys are saved.
    fn drop(&mut self) {
        self.commands = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn is_data(register: u32) -> bool {
    (DATA..DATA + 4).contains(&register) || (MORE_DATA..MORE_DATA_END).contains(&register)
}

type Save = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> bool;
type Start = unsafe extern "C" fn(*const u8, usize, Save, *mut c_void) -> bool;
type Run = unsafe extern "C" fn(*const u8, usize, *mut u8, usize) -> usize;
type Stop = unsafe extern "C" fn();

/// The TPM in the library. There is only one per process.
struct Engine {
    run: Run,
    stop: Stop,
    /// Given to the library, and freed after it has stopped
    state: *mut PathBuf,
}

// The library takes calls from any thread, and uses the path only during them.
unsafe impl Send for Engine {}

impl Engine {
    fn start(library: &Path, state: &Path) -> io::Result<Self> {
        let known = match fs::read(state) {
            Ok(known) if known.is_empty() => return Err(damaged()),
            Ok(known) => known,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let path: Vec<u16> = library.as_os_str().encode_wide().chain([0]).collect();
        // The types are those of crates/aethervm-tpm, and the library stays loaded.
        unsafe {
            let library =
                LoadLibraryExW(PCWSTR(path.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH)?;
            let find = |name: PCSTR| {
                GetProcAddress(library, name).ok_or_else(|| io::Error::other("it is another library"))
            };
            let start: Start = std::mem::transmute(find(s!("aethervm_tpm_start"))?);
            let run: Run = std::mem::transmute(find(s!("aethervm_tpm_run"))?);
            let stop: Stop = std::mem::transmute(find(s!("aethervm_tpm_stop"))?);
            let engine = Self { run, stop, state: Box::into_raw(Box::new(state.to_owned())) };
            if start(known.as_ptr(), known.len(), save, engine.state.cast()) {
                Ok(engine)
            } else {
                Err(damaged())
            }
        }
    }

    fn run(&mut self, command: &[u8]) -> Vec<u8> {
        let mut answer = vec![0; BUFFER_SIZE];
        let size = unsafe {
            (self.run)(command.as_ptr(), command.len(), answer.as_mut_ptr(), answer.len())
        };
        answer.truncate(size);
        answer
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        unsafe {
            (self.stop)();
            drop(Box::from_raw(self.state));
        }
    }
}

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "its keys cannot be read")
}

/// Called by the library whenever its state has changed.
unsafe extern "C" fn save(context: *mut c_void, state: *const u8, size: usize) -> bool {
    let (path, state) =
        unsafe { (&*context.cast::<PathBuf>(), std::slice::from_raw_parts(state, size)) };
    // The old keys stay until the new ones are complete.
    let next = path.with_extension("new");
    let written = File::create(&next)
        .and_then(|mut file| file.write_all(state).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&next, path));
    if let Err(e) = &written {
        eprintln!("[AetherVM] The TPM's keys could not be saved: {e}");
    }
    written.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const COMMAND: [u8; 12] = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 1, 0x44, 0, 0];

    /// A TPM that answers with the command backwards
    fn tpm() -> Tpm {
        Tpm::new(Box::new(|command| command.iter().rev().copied().collect()))
    }

    fn status(tpm: &mut Tpm) -> u32 {
        tpm.read(STATUS, 4) as u32
    }

    fn send(tpm: &mut Tpm) {
        tpm.write(STATUS, 1, STATUS_READY as u64);
        assert_eq!(status(tpm) & 0xFF, STATUS_VALID | STATUS_READY | STATUS_TESTED);
        for (i, &byte) in COMMAND.iter().enumerate() {
            tpm.write(DATA, 1, byte as u64);
            assert_eq!(status(tpm) & STATUS_EXPECTS != 0, i + 1 < COMMAND.len());
        }
        tpm.write(STATUS, 1, STATUS_GO as u64);
    }

    fn wait(tpm: &mut Tpm) {
        for _ in 0..20_000 {
            if status(tpm) & STATUS_HAS_DATA != 0 {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("no answer");
    }

    #[test]
    fn runs_commands() {
        let mut tpm = tpm();
        assert_eq!(status(&mut tpm), u32::MAX); // Nobody has asked for it yet.
        tpm.write(ACCESS, 1, ACCESS_REQUEST as u64);
        assert_eq!(tpm.read(ACCESS, 1) & 0xFF, 0xA1);
        send(&mut tpm);
        wait(&mut tpm);
        // The count is read as two bytes that do not begin at a register.
        assert_eq!(tpm.read(STATUS + 1, 2) & 0xFFFF, 12);
        assert_eq!(tpm.read(DATA, 4), u32::from_le_bytes([0, 0, 0x44, 1]) as u64);
        let rest: Vec<u8> = (4..12).map(|_| tpm.read(DATA, 1) as u8).collect();
        assert_eq!(rest, [0, 0, 12, 0, 0, 0, 1, 0x80]);
        assert_eq!(status(&mut tpm) & 0xFF, STATUS_VALID | STATUS_TESTED);
        tpm.write(STATUS, 1, STATUS_RETRY as u64);
        assert_eq!(tpm.read(STATUS + 1, 2) & 0xFFFF, 12);
    }

    #[test]
    fn forgets_answers_that_nobody_wants() {
        let mut tpm = tpm();
        tpm.write(ACCESS, 1, ACCESS_REQUEST as u64);
        send(&mut tpm);
        tpm.write(STATUS, 1, STATUS_READY as u64);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(status(&mut tpm) & 0xFF, STATUS_VALID | STATUS_READY | STATUS_TESTED);
        send(&mut tpm);
        wait(&mut tpm);
    }

    #[test]
    fn has_one_user_at_a_time() {
        let mut tpm = tpm();
        let second = LOCALITY_SIZE;
        tpm.write(ACCESS, 1, ACCESS_REQUEST as u64);
        tpm.write(second + ACCESS, 1, ACCESS_REQUEST as u64);
        assert_eq!(tpm.read(ACCESS, 1) & 0xFF, 0xA5); // Somebody waits.
        assert_eq!(tpm.read(second + ACCESS, 1) & 0xFF, 0x83);
        assert_eq!(tpm.read(second + STATUS, 4) as u32, u32::MAX);
        tpm.write(ACCESS, 1, ACCESS_ACTIVE as u64);
        assert_eq!(tpm.read(second + ACCESS, 1) & 0xFF, 0xA1);
        // A higher one can also take it by force.
        tpm.write(2 * LOCALITY_SIZE + ACCESS, 1, ACCESS_SEIZE as u64);
        assert_eq!(tpm.read(second + ACCESS, 1) & 0xFF, 0x91);
    }

    /// Writes a command in hexadecimal digits, and returns the answer.
    fn ask(tpm: &mut Tpm, command: &str) -> Vec<u8> {
        let digits: Vec<char> = command.chars().filter(|c| *c != ' ').collect();
        let byte = |pair: &[char]| u8::from_str_radix(&String::from_iter(pair), 16).unwrap();
        tpm.write(STATUS, 1, STATUS_READY as u64);
        digits.chunks(2).for_each(|pair| tpm.write(DATA, 1, byte(pair) as u64));
        tpm.write(STATUS, 1, STATUS_GO as u64);
        wait(tpm);
        let size = (status(tpm) >> 8) & 0xFFFF;
        (0..size).map(|_| tpm.read(DATA, 1) as u8).collect()
    }

    /// Needs `aethervm_tpm.dll` in images/firmware.
    #[test]
    #[ignore]
    fn keeps_its_keys_without_power() {
        const OK: [u8; 4] = [0; 4];
        const START: &str = "8001 0000000c 00000144 0000";
        const STOP: &str = "8001 0000000c 00000145 0000";
        const RANDOM: &str = "8001 0000000c 0000017b 0010";
        // An elliptic curve key from the owner's seed, for which the TPM always makes the same one
        const KEY: &str = "8002 0000003f 00000131 40000001 00000009 40000009 0000 00 0000 \
                           0004 0000 0000 0016 0023 000b 00040472 0000 0010 0010 0003 0010 0000 0000 \
                           0000 00000000";
        const PERMANENT: &str = "8001 0000000e 00000173 81000001";

        let library = Path::new("../../images/firmware/aethervm_tpm.dll");
        let folder = std::env::temp_dir().join(format!("aethervm-tpm-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let state = folder.join("tpm.bin");
        let start = || {
            let mut tpm = Tpm::open(&library.canonicalize().unwrap(), &state).unwrap();
            tpm.write(ACCESS, 1, ACCESS_REQUEST as u64);
            assert_eq!(ask(&mut tpm, START)[6..10], OK);
            tpm
        };
        let mut tpm = start();
        let (one, other) = (ask(&mut tpm, RANDOM), ask(&mut tpm, RANDOM));
        assert_eq!((&one[6..10], one.len()), (&OK[..], 28));
        assert_ne!(one, other);
        let key = ask(&mut tpm, KEY);
        assert_eq!(key[6..10], OK, "{key:02x?}");
        // Keeps it as 81000001.
        let handle: String = key[10..14].iter().map(|byte| format!("{byte:02x}")).collect();
        let keep = format!(
            "8002 00000023 00000120 40000001 {handle} 00000009 40000009 0000 00 0000 81000001"
        );
        assert_eq!(ask(&mut tpm, &keep)[6..10], OK);
        let public = ask(&mut tpm, PERMANENT);
        assert_eq!(public[6..10], OK);
        ask(&mut tpm, STOP);
        drop(tpm);

        let mut tpm = start();
        assert_eq!(ask(&mut tpm, PERMANENT), public);
        drop(tpm);
        fs::write(&state, b"").unwrap();
        assert!(Tpm::open(&library.canonicalize().unwrap(), &state).is_err());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn claims_its_addresses() {
        assert_eq!(Tpm::offset(0xFED4_0018), Some(STATUS));
        assert_eq!(Tpm::offset(0xFED4_5000), None);
        assert_eq!(Tpm::offset(0xFED3_FFFF), None);
    }
}
