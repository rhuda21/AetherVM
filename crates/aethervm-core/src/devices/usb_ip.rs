//! Real USB devices of the computer. Another program (usbipd-win) takes a device away from Windows
//! and offers it through a local connection, with the protocol "USB/IP" that comes from Linux.
//!
//! All numbers in it have their highest byte first.

use crate::wake::Waker;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Where the program listens
pub const SERVER: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 3240);

const VERSION: u16 = 0x0111;
const LIST: u16 = 0x8005;
const IMPORT: u16 = 0x8003;
const PATH_SIZE: usize = 256;
const BUS_ID_SIZE: usize = 32;
/// A device in a list, before its interfaces
const DEVICE_SIZE: usize = PATH_SIZE + BUS_ID_SIZE + 24;
const HEADER_SIZE: usize = 48;

const SUBMIT: u32 = 1;
const UNLINK: u32 = 2;
const SUBMITTED: u32 = 3;
const UNLINKED: u32 = 4;
const IS_INPUT: u32 = 0x200;
const STALLED: i32 = -32;
/// More than any device sends at once
const LARGEST: usize = 16 << 20;

/// The number of a device's maker, and the one that its maker gave to it
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UsbId {
    pub vendor: u16,
    pub product: u16,
}

impl UsbId {
    /// Reads one like "0951:1666".
    pub fn parse(text: &str) -> Option<Self> {
        let (vendor, product) = text.split_once(':')?;
        let number = |text: &str| u16::from_str_radix(text.trim(), 16).ok();
        Some(Self { vendor: number(vendor)?, product: number(product)? })
    }
}

impl fmt::Display for UsbId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vendor, self.product)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Speed {
    Low,
    Full,
    High,
    Super,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Failure {
    /// The device refuses.
    Stalled,
    /// Anything else, for example if it is gone
    Error,
}

/// What came of a transfer: the data from the device, if it was to send some.
pub type Answer = Result<Vec<u8>, Failure>;

/// Something to do for the device
pub struct Transfer {
    pub endpoint: u8,
    pub is_input: bool,
    /// Only for endpoint 0
    pub setup: [u8; 8],
    /// How much to receive at most
    pub length: usize,
    /// What to send
    pub data: Vec<u8>,
    /// How often to ask, in the units of the device's speed. 0 if it does not matter.
    pub interval: u32,
}

#[derive(Default)]
struct Shared {
    /// The transfers without an answer, and whether they are to receive something
    waiting: HashMap<u32, bool>,
    answers: VecDeque<(u32, Answer)>,
    is_gone: bool,
}

/// A device that was taken from Windows, but is not used yet
pub struct TakenDevice {
    speed: Speed,
    number: u32,
    connection: TcpStream,
}

/// A device that this program has for itself
pub struct UsbIpDevice {
    pub speed: Speed,
    number: u32,
    next: u32,
    connection: TcpStream,
    to_send: Sender<Vec<u8>>,
    shared: Arc<Mutex<Shared>>,
}

impl TakenDevice {
    /// Takes the first free device with this number.
    pub fn new(server: SocketAddr, id: UsbId) -> io::Result<Self> {
        let bus_ids = find(&mut open(server)?, id)?;
        let nobody = format!("the USB device {id} is not shared or not plugged in");
        let mut result = Err(io::Error::new(io::ErrorKind::NotFound, nobody));
        for bus_id in bus_ids {
            result = Self::import(server, &bus_id);
            if result.is_ok() {
                break;
            }
        }
        result
    }

    fn import(server: SocketAddr, bus_id: &[u8]) -> io::Result<Self> {
        let mut connection = open(server)?;
        send_request(&mut connection, IMPORT, bus_id)?;
        if read_status(&mut connection)? != 0 {
            return Err(io::Error::other("the USB device is in use already"));
        }
        let mut device = [0; DEVICE_SIZE];
        connection.read_exact(&mut device)?;
        let number = |i: usize| word(&device, PATH_SIZE + BUS_ID_SIZE + i * 4);
        let speed = match number(2) {
            1 => Speed::Low,
            2 => Speed::Full,
            3 => Speed::High,
            5 | 6 => Speed::Super,
            _ => return Err(io::Error::other("the USB device has an unknown speed")),
        };
        connection.set_read_timeout(None)?;
        Ok(Self { speed, number: number(0) << 16 | number(1), connection })
    }

    /// `waker` wakes whoever takes the answers.
    pub fn start(self, waker: Waker) -> io::Result<UsbIpDevice> {
        let Self { speed, number, connection } = self;
        let shared = Arc::<Mutex<Shared>>::default();
        let (to_send, requests) = channel::<Vec<u8>>();
        let mut output = connection.try_clone()?;
        thread::spawn(move || {
            for request in requests {
                if output.write_all(&request).is_err() {
                    let _ = output.shutdown(Shutdown::Both); // Ends the other thread too.
                    return;
                }
            }
        });
        let mut input = connection.try_clone()?;
        let answers = Arc::clone(&shared);
        thread::spawn(move || {
            while let Ok(answer) = read_answer(&mut input, &answers) {
                if let Some(answer) = answer {
                    answers.lock().unwrap().answers.push_back(answer);
                    waker.wake();
                }
            }
            let mut shared = answers.lock().unwrap();
            shared.is_gone = true;
            let waiting = std::mem::take(&mut shared.waiting);
            shared.answers.extend(waiting.into_keys().map(|key| (key, Err(Failure::Error))));
            waker.wake();
        });
        Ok(UsbIpDevice { speed, number, next: 1, connection, to_send, shared })
    }
}

impl UsbIpDevice {
    /// Starts a transfer. Its answer will have the returned number.
    pub fn submit(&mut self, transfer: Transfer) -> u32 {
        let key = self.take_number();
        let Transfer { endpoint, is_input, setup, length, data, interval } = transfer;
        {
            let mut shared = self.shared.lock().unwrap();
            if shared.is_gone {
                shared.answers.push_back((key, Err(Failure::Error)));
                return key;
            }
            shared.waiting.insert(key, is_input);
        }
        let length = if is_input { length } else { data.len() };
        let flags = if is_input { IS_INPUT } else { 0 };
        let from = [SUBMIT, key, self.number, is_input as u32, endpoint as u32];
        let about = [flags, length as u32, 0, 0, interval];
        let mut request = to_bytes(&from);
        request.extend(to_bytes(&about));
        request.extend(setup);
        request.extend(data);
        let _ = self.to_send.send(request);
        key
    }

    /// Gives a transfer up. There will be no answer to it, unless that is on its way already.
    pub fn cancel(&mut self, transfer: u32) {
        let is_waiting = self.shared.lock().unwrap().waiting.contains_key(&transfer);
        if is_waiting {
            let key = self.take_number();
            let mut request = to_bytes(&[UNLINK, key, self.number, 0, 0, transfer]);
            request.resize(HEADER_SIZE, 0);
            let _ = self.to_send.send(request);
        }
    }

    fn take_number(&mut self) -> u32 {
        let number = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        number
    }

    pub fn take_answers(&mut self) -> VecDeque<(u32, Answer)> {
        std::mem::take(&mut self.shared.lock().unwrap().answers)
    }

    /// Whether the device was unplugged, or the other program has ended.
    pub fn is_gone(&self) -> bool {
        self.shared.lock().unwrap().is_gone
    }
}

impl Drop for UsbIpDevice {
    fn drop(&mut self) {
        let _ = self.connection.shutdown(Shutdown::Both); // Windows gets the device back.
    }
}

fn open(server: SocketAddr) -> io::Result<TcpStream> {
    const PATIENCE: Duration = Duration::from_secs(5);
    // Whether somebody listens on the own computer is known at once.
    let connection = TcpStream::connect_timeout(&server, Duration::from_millis(250))
        .map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "usbipd-win does not run"))?;
    connection.set_nodelay(true)?;
    connection.set_read_timeout(Some(PATIENCE))?;
    Ok(connection)
}

fn send_request(connection: &mut TcpStream, request: u16, more: &[u8]) -> io::Result<()> {
    let mut bytes = VERSION.to_be_bytes().to_vec();
    bytes.extend(request.to_be_bytes());
    bytes.extend([0; 4]);
    bytes.extend(more);
    connection.write_all(&bytes)
}

fn read_status(connection: &mut TcpStream) -> io::Result<u32> {
    let mut reply = [0; 8];
    connection.read_exact(&mut reply)?;
    Ok(word(&reply, 4))
}

/// The devices that can be taken
pub fn shared_devices(server: SocketAddr) -> io::Result<Vec<UsbId>> {
    Ok(list(&mut open(server)?)?.into_iter().map(|(id, _)| id).collect())
}

/// Where the devices with this number are
fn find(connection: &mut TcpStream, id: UsbId) -> io::Result<Vec<Vec<u8>>> {
    let devices = list(connection)?.into_iter();
    Ok(devices.filter(|device| device.0 == id).map(|device| device.1).collect())
}

/// All devices, and where they are
fn list(connection: &mut TcpStream) -> io::Result<Vec<(UsbId, Vec<u8>)>> {
    send_request(connection, LIST, &[])?;
    let status = read_status(connection)?;
    let mut count = [0; 4];
    connection.read_exact(&mut count)?;
    let mut found = Vec::new();
    for _ in 0..if status == 0 { u32::from_be_bytes(count) } else { 0 } {
        let mut device = [0; DEVICE_SIZE];
        connection.read_exact(&mut device)?;
        let numbers = PATH_SIZE + BUS_ID_SIZE + 12;
        let number = |at: usize| u16::from_be_bytes([device[at], device[at + 1]]);
        let id = UsbId { vendor: number(numbers), product: number(numbers + 2) };
        found.push((id, device[PATH_SIZE..PATH_SIZE + BUS_ID_SIZE].to_vec()));
        let mut interfaces = vec![0; device[DEVICE_SIZE - 1] as usize * 4];
        connection.read_exact(&mut interfaces)?;
    }
    Ok(found)
}

/// Reads the next answer, or `None` if it is to a transfer that was given up.
fn read_answer(
    connection: &mut TcpStream,
    shared: &Mutex<Shared>,
) -> io::Result<Option<(u32, Answer)>> {
    let mut header = [0; HEADER_SIZE];
    connection.read_exact(&mut header)?;
    let [kind, key] = [0, 4].map(|at| word(&header, at));
    let status = word(&header, 20) as i32;
    if kind == UNLINKED {
        return Ok(None);
    }
    let is_input = shared.lock().unwrap().waiting.remove(&key);
    let (SUBMITTED, Some(is_input)) = (kind, is_input) else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let mut data = Vec::new();
    if is_input {
        let length = word(&header, 24) as usize;
        if length > LARGEST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        data.resize(length, 0);
        connection.read_exact(&mut data)?;
    }
    let answer = match status {
        0 => Ok(data),
        STALLED => Err(Failure::Stalled),
        _ => Err(Failure::Error),
    };
    Ok(Some((key, answer)))
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::wake::WakeQueue;
    use std::net::TcpListener;

    pub const ID: UsbId = UsbId { vendor: 0x1234, product: 0xABCD };

    /// The header of a request, and what is sent with it
    pub type Request = ([u32; 10], [u8; 8], Vec<u8>);

    pub fn read_request(connection: &mut TcpStream) -> io::Result<Request> {
        let mut header = [0; HEADER_SIZE];
        connection.read_exact(&mut header)?;
        let words: [u32; 10] = std::array::from_fn(|i| word(&header, i * 4));
        let is_output = words[0] == SUBMIT && words[3] == 0;
        let mut data = vec![0; if is_output { words[6] as usize } else { 0 }];
        connection.read_exact(&mut data)?;
        Ok((words, header[40..].try_into().unwrap(), data))
    }

    pub fn reply(connection: &mut TcpStream, key: u32, status: i32, data: &[u8]) {
        let mut bytes = to_bytes(&[SUBMITTED, key, 0, 0, 0, status as u32, data.len() as u32]);
        bytes.resize(HEADER_SIZE, 0);
        bytes.extend(data);
        connection.write_all(&bytes).unwrap();
    }

    /// Offers one device, and hands over the connection of whoever takes it.
    pub fn serve(speed: u32, use_device: impl FnOnce(TcpStream) + Send + 'static) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let mut device = vec![0; DEVICE_SIZE];
            device[PATH_SIZE..PATH_SIZE + 3].copy_from_slice(b"1-2");
            let mut numbers = to_bytes(&[1, 2, speed]);
            numbers.extend([0x12, 0x34, 0xAB, 0xCD, 1, 0, 0, 0, 0, 1, 1, 1]);
            device[PATH_SIZE + BUS_ID_SIZE..].copy_from_slice(&numbers);
            let mut request = [0; 8];
            let (mut connection, _) = listener.accept().unwrap();
            connection.read_exact(&mut request).unwrap();
            assert_eq!(request, [1, 0x11, 0x80, 5, 0, 0, 0, 0]);
            let mut other = device.clone();
            other[PATH_SIZE + BUS_ID_SIZE + 12] = 0x99;
            let interface = [8, 6, 80, 0];
            let list = [&[1, 0x11, 0, 5, 0, 0, 0, 0, 0, 0, 0, 2], &other[..], &interface];
            let list = [&list.concat()[..], &device, &interface].concat();
            connection.write_all(&list).unwrap();
            // Whoever wants none of these stops here.
            let Ok((mut connection, _)) = listener.accept() else { return };
            let mut request = [0; 8 + BUS_ID_SIZE];
            connection.read_exact(&mut request).unwrap();
            assert_eq!(request[..11], *b"\x01\x11\x80\x03\0\0\0\x001-2");
            connection.write_all(&[1, 0x11, 0, 3, 0, 0, 0, 0]).unwrap();
            connection.write_all(&device).unwrap();
            use_device(connection);
        });
        address
    }

    #[test]
    fn transfers_go_to_the_device_and_back() {
        let server = serve(3, |mut connection| {
            let (words, setup, _) = read_request(&mut connection).unwrap();
            assert_eq!(words, [SUBMIT, 1, 0x1_0002, 1, 0, IS_INPUT, 18, 0, 0, 0]);
            assert_eq!(setup[1], 6);
            let (words, _, data) = read_request(&mut connection).unwrap();
            assert_eq!((words[3], words[4], words[6]), (0, 2, 3));
            assert_eq!(data, [1, 2, 3]);
            // Answers may come in another order.
            reply(&mut connection, 2, STALLED, &[]);
            reply(&mut connection, 1, 0, &[18, 1]);
            let (words, ..) = read_request(&mut connection).unwrap();
            assert_eq!(words[..2], [SUBMIT, 3]);
            let (words, ..) = read_request(&mut connection).unwrap();
            assert_eq!((words[0], words[5]), (UNLINK, 3));
            let mut unlinked = to_bytes(&[UNLINKED, words[1], 0, 0, 0, -104i32 as u32]);
            unlinked.resize(HEADER_SIZE, 0);
            connection.write_all(&unlinked).unwrap();
        });
        let queue = Arc::new(WakeQueue::default());
        let device = TakenDevice::new(server, ID).unwrap();
        let mut device = device.start(Waker::new(&queue, 0)).unwrap();
        assert_eq!(device.speed, Speed::High);
        let transfer = |endpoint, is_input, data: &[u8]| Transfer {
            endpoint,
            is_input,
            setup: [0x80, 6, 0, 1, 0, 0, 18, 0],
            length: 18,
            data: data.to_vec(),
            interval: 0,
        };
        assert_eq!(device.submit(transfer(0, true, &[])), 1);
        assert_eq!(device.submit(transfer(2, false, &[1, 2, 3])), 2);
        let mut answers = Vec::new();
        while answers.len() < 2 {
            queue.wait();
            answers.extend(device.take_answers());
        }
        assert_eq!(answers, [(2, Err(Failure::Stalled)), (1, Ok(vec![18, 1]))]);
        let given_up = device.submit(transfer(1, true, &[]));
        device.cancel(given_up);
        while !device.is_gone() {
            queue.wait();
        }
        // The other side has ended.
        device.take_answers();
        let late = device.submit(transfer(1, true, &[]));
        assert_eq!(device.take_answers(), [(late, Err(Failure::Error))]);
    }

    #[test]
    fn says_what_is_missing() {
        let other = UsbId::parse("0951:1666").unwrap();
        assert_eq!(other.to_string(), "0951:1666");
        assert_eq!((UsbId::parse("951"), UsbId::parse("x:1")), (None, None));
        let error = TakenDevice::new(serve(3, |_| {}), other).err().unwrap();
        assert_eq!(error.to_string(), "the USB device 0951:1666 is not shared or not plugged in");
    }
}
