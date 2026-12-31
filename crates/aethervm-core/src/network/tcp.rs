//! One TCP connection between the guest and a socket on the host. Either side can open it.

use crate::clock;
use super::packet::{be16, be32, Route, IP_HEADER, MTU, TCP_HEADER};
use super::sys;
use crate::devices::virtio_net::{Cable, LongSegment};
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::ops::Range;
use std::time::{Duration, Instant};

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

const OPTION_END: u8 = 0;
const OPTION_NOP: u8 = 1;
const OPTION_MSS: u8 = 2;
const OPTION_WINDOW_SCALE: u8 = 3;

/// How much data to hold in each direction.
const BUFFER_SIZE: usize = 1 << 20;
/// Makes a window of `BUFFER_SIZE` fit into 16 bits.
const WINDOW_SCALE: u8 = 5;
const MSS: usize = MTU - IP_HEADER - TCP_HEADER;
/// The most data in one frame: whole segments, and an IP packet of at most 64 KB.
const LONG_SEGMENT: usize = (65535 - IP_HEADER - TCP_HEADER) / MSS * MSS;

const FIRST_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RETRIES: u32 = 10;
/// How often to ask the guest for a connection.
const MAX_CALLS: u32 = 4;
/// Connections without any traffic are forgotten after this time.
const IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

pub struct Segment<'a> {
    pub source_port: u16,
    pub destination_port: u16,
    sequence: u32,
    acknowledged: u32,
    flags: u8,
    window: u16,
    options: &'a [u8],
    payload: &'a [u8],
}

impl<'a> Segment<'a> {
    pub fn parse(segment: &'a [u8]) -> Option<Self> {
        if segment.len() < TCP_HEADER {
            return None;
        }
        let header = (segment[12] >> 4) as usize * 4;
        Some(Self {
            source_port: be16(segment, 0),
            destination_port: be16(segment, 2),
            sequence: be32(segment, 4),
            acknowledged: be32(segment, 8),
            flags: segment[13],
            window: be16(segment, 14),
            options: segment.get(TCP_HEADER..header)?,
            payload: &segment[header..],
        })
    }

    /// Whether this asks for a new connection.
    pub fn opens(&self) -> bool {
        self.flags & (SYN | ACK | RST) == SYN
    }

    /// The highest segment size and the window scale the guest announces.
    fn limits(&self) -> (Option<u16>, Option<u8>) {
        let (mut mss, mut scale) = (None, None);
        let mut rest = self.options;
        loop {
            match *rest {
                [] | [OPTION_END, ..] => break,
                [OPTION_NOP, ..] => rest = &rest[1..],
                [kind, len, ..] if len >= 2 && rest.len() >= len as usize => {
                    match (kind, &rest[2..len as usize]) {
                        (OPTION_MSS, &[high, low]) => mss = Some(u16::from_be_bytes([high, low])),
                        (OPTION_WINDOW_SCALE, &[shift]) => scale = Some(shift.min(14)),
                        _ => {}
                    }
                    rest = &rest[len as usize..];
                }
                _ => break,
            }
        }
        (mss, scale)
    }

    /// Refuses this segment.
    pub fn refuse(&self, route: &Route, cable: &Cable) {
        if self.flags & RST != 0 {
            return;
        }
        let length = self.payload.len() as u32 + (self.flags & (SYN | FIN)).count_ones();
        let next = self.sequence.wrapping_add(length);
        let sequence = if self.flags & ACK != 0 { self.acknowledged } else { 0 };
        let ports = (self.destination_port, self.source_port);
        let header = header(ports, sequence, next, RST | ACK, 0, &[]);
        cable.send(route.tcp(header, (&[], &[]), false), None);
    }
}

fn header(
    ports: (u16, u16),
    sequence: u32,
    acknowledged: u32,
    flags: u8,
    window: u16,
    options: &[u8],
) -> Vec<u8> {
    let mut header = Vec::with_capacity(TCP_HEADER + options.len());
    header.extend(ports.0.to_be_bytes());
    header.extend(ports.1.to_be_bytes());
    header.extend(sequence.to_be_bytes());
    header.extend(acknowledged.to_be_bytes());
    header.push(((TCP_HEADER + options.len()) / 4 << 4) as u8);
    header.push(flags);
    header.extend(window.to_be_bytes());
    header.extend([0; 4]); // Checksum and urgent pointer
    header.extend(options);
    header
}

#[derive(PartialEq)]
enum State {
    /// The guest was asked for a connection.
    Calling,
    /// The host's socket is still connecting.
    Connecting,
    /// The guest has yet to confirm the connection.
    Accepting,
    Open,
    Finished,
}

pub struct Connection {
    stream: TcpStream,
    /// Leads to the guest.
    route: Route,
    ports: (u16, u16),
    state: State,
    last_used: Instant,

    /// Data from the guest that the host has yet to take.
    upload: VecDeque<u8>,
    /// The next sequence number the guest will use.
    expected: u32,
    guest_closed: bool,
    upload_closed: bool,
    /// The window the guest was last told.
    offered_window: usize,
    must_acknowledge: bool,
    /// Whether windows are scaled, which takes both sides.
    scaled: bool,

    /// Data for the guest, starting with what it has not acknowledged.
    download: VecDeque<u8>,
    /// Sequence number of the first byte in `download`.
    sequence: u32,
    /// How many bytes of `download` are on their way.
    sent: usize,
    host_closed: bool,
    end_sent: bool,
    end_acknowledged: bool,
    mss: usize,
    guest_scale: u8,
    guest_window: usize,
    repeated_acknowledgements: u32,
    /// When to send again what the guest has not acknowledged.
    deadline: Option<Instant>,
    retries: u32,
}

impl Connection {
    /// Starts connecting to `to` on behalf of the guest. `sequence` should be unpredictable.
    pub fn open(
        request: &Segment,
        to: SocketAddr,
        route: Route,
        sequence: u32,
    ) -> io::Result<Self> {
        let ports = (request.destination_port, request.source_port);
        let stream = sys::start_connecting(to)?;
        let mut connection = Self::new(stream, ports, route, sequence, State::Connecting);
        connection.meet(request);
        Ok(connection)
    }

    /// Takes over what the guest's first segment says.
    fn meet(&mut self, first: &Segment) {
        let (mss, scale) = first.limits();
        self.expected = first.sequence.wrapping_add(1);
        self.mss = (mss.unwrap_or(536) as usize).clamp(64, MSS);
        self.scaled = scale.is_some();
        self.guest_scale = scale.unwrap_or(0);
        self.guest_window = first.window as usize;
    }

    /// Starts connecting `stream` to the guest. `ports` are the router's and the guest's, and
    /// `sequence` should be unpredictable.
    pub fn call(stream: TcpStream, ports: (u16, u16), route: Route, sequence: u32) -> Self {
        Self { scaled: true, ..Self::new(stream, ports, route, sequence, State::Calling) }
    }

    fn new(
        stream: TcpStream,
        ports: (u16, u16),
        route: Route,
        sequence: u32,
        state: State,
    ) -> Self {
        Self {
            stream,
            route,
            ports,
            state,
            last_used: clock::now(),
            upload: VecDeque::new(),
            expected: 0,
            guest_closed: false,
            upload_closed: false,
            offered_window: 0,
            must_acknowledge: false,
            scaled: false,
            download: VecDeque::new(),
            sequence,
            sent: 0,
            host_closed: false,
            end_sent: false,
            end_acknowledged: false,
            mss: MSS,
            guest_scale: 0,
            guest_window: 0,
            repeated_acknowledgements: 0,
            deadline: None,
            retries: 0,
        }
    }

    pub fn stream(&self) -> &TcpStream {
        &self.stream
    }

    pub fn is_finished(&self) -> bool {
        self.state == State::Finished
    }

    /// Whether `request` opens a different connection than this one.
    pub fn is_replaced_by(&self, request: &Segment) -> bool {
        request.opens() && request.sequence.wrapping_add(1) != self.expected
    }

    /// Whether to wait until the host's socket can be read or written.
    pub fn interest(&self) -> (bool, bool) {
        match self.state {
            State::Connecting => (false, true),
            State::Calling | State::Finished => (false, false),
            _ => (self.wants_data(), !self.upload.is_empty()),
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    fn wants_data(&self) -> bool {
        !self.host_closed && self.download.len() < BUFFER_SIZE
    }

    fn abort(&mut self, cable: &Cable) {
        self.send(cable, RST | ACK, 0..0, 0, &[]);
        self.state = State::Finished;
    }

    /// Handles a segment from the guest. `pump` has to follow.
    pub fn receive(&mut self, segment: &Segment, cable: &Cable) {
        self.last_used = clock::now();
        if segment.flags & RST != 0 {
            self.state = State::Finished;
            return;
        }
        if segment.flags & SYN != 0 {
            match self.state {
                State::Accepting => self.accept(cable),
                State::Calling
                    if segment.flags & ACK != 0 && segment.acknowledged == self.sequence =>
                {
                    self.meet(segment);
                    self.state = State::Open;
                    self.must_acknowledge = true;
                    self.deadline = None;
                    self.retries = 0;
                }
                // Our answer got lost.
                State::Open => self.must_acknowledge = true,
                _ => {}
            }
            return;
        }
        if matches!(self.state, State::Calling | State::Connecting) || segment.flags & ACK == 0 {
            return;
        }
        self.state = State::Open;
        self.acknowledge(segment);
        self.take_payload(segment, cable);
    }

    fn acknowledge(&mut self, segment: &Segment) {
        let window = (segment.window as usize) << self.guest_scale;
        let count = segment.acknowledged.wrapping_sub(self.sequence) as usize;
        if count > self.download.len() + self.host_closed as usize {
            return; // Old, or nonsense
        }
        if count > 0 {
            self.end_acknowledged |= count > self.download.len();
            let bytes = count.min(self.download.len());
            self.download.drain(..bytes);
            self.sent = self.sent.saturating_sub(bytes);
            self.sequence = segment.acknowledged;
            self.repeated_acknowledgements = 0;
            self.deadline = None;
            self.retries = 0;
        } else if self.sent > 0 && segment.payload.is_empty() && window == self.guest_window {
            self.repeated_acknowledgements += 1;
            if self.repeated_acknowledgements == 3 {
                self.send_again();
            }
        }
        self.guest_window = window;
    }

    fn send_again(&mut self) {
        self.sent = 0;
        self.end_sent = false;
        self.deadline = None;
    }

    fn take_payload(&mut self, segment: &Segment, cable: &Cable) {
        let ends = segment.flags & FIN != 0;
        if segment.payload.is_empty() && !ends {
            // A probe asks for an answer by repeating an old sequence number.
            self.must_acknowledge |= segment.sequence != self.expected;
            return;
        }
        self.must_acknowledge = true;
        let known = self.expected.wrapping_sub(segment.sequence) as usize;
        if known > segment.payload.len() || self.guest_closed {
            return; // Repeats old data, or something before it got lost
        }
        let new = &segment.payload[known..];
        let taken = &new[..new.len().min(BUFFER_SIZE - self.upload.len())];
        let mut written = 0;
        if self.upload.is_empty() && !taken.is_empty() {
            match self.stream.write(taken) {
                Ok(count) => written = count,
                Err(e) if is_temporary(&e) => {}
                Err(_) => return self.abort(cable),
            }
        }
        self.upload.extend(&taken[written..]);
        self.expected = self.expected.wrapping_add(taken.len() as u32);
        if ends && taken.len() == new.len() {
            self.expected = self.expected.wrapping_add(1);
            self.guest_closed = true;
        }
    }

    /// Moves data in both directions as far as possible. `ready` tells whether the host's socket
    /// may have become readable or writable.
    pub fn pump(&mut self, ready: bool, now: Instant, cable: &Cable, scratch: &mut [u8]) {
        if self.state == State::Calling && self.deadline.is_none_or(|deadline| deadline <= now) {
            if self.retries == MAX_CALLS {
                self.state = State::Finished;
            } else {
                self.introduce(cable, SYN);
                self.deadline = Some(now + FIRST_TIMEOUT * (1 << self.retries));
                self.retries += 1;
            }
        }
        if self.state == State::Connecting {
            if !ready {
                return;
            }
            if !matches!(self.stream.take_error(), Ok(None)) || self.stream.peer_addr().is_err() {
                return self.abort(cable);
            }
            self.accept(cable);
        }
        if matches!(self.state, State::Calling | State::Finished) {
            return;
        }
        if ready {
            self.last_used = now;
            if self.exchange(scratch).is_err() {
                return self.abort(cable);
            }
        }
        if self.guest_closed && self.upload.is_empty() && !self.upload_closed {
            let _ = self.stream.shutdown(Shutdown::Write);
            self.upload_closed = true;
        }
        if self.deadline.is_some_and(|deadline| deadline <= now) {
            self.time_out(cable);
        }
        if now.duration_since(self.last_used) > IDLE_TIMEOUT {
            self.abort(cable);
        }
        if self.state == State::Open {
            self.send_download(now, cable);
        }
        if self.end_acknowledged && self.upload_closed {
            self.state = State::Finished;
        }
    }

    /// Reads from and writes to the host's socket.
    fn exchange(&mut self, scratch: &mut [u8]) -> io::Result<()> {
        while !self.upload.is_empty() {
            match self.stream.write(self.upload.as_slices().0) {
                Ok(count) => drop(self.upload.drain(..count)),
                Err(e) if is_temporary(&e) => break,
                Err(e) => return Err(e),
            }
        }
        if self.wants_data() {
            let space = scratch.len().min(BUFFER_SIZE - self.download.len());
            match self.stream.read(&mut scratch[..space]) {
                Ok(0) => self.host_closed = true,
                Ok(count) => self.download.extend(&scratch[..count]),
                Err(e) if is_temporary(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn time_out(&mut self, cable: &Cable) {
        self.deadline = None;
        if cable.backlog() > 0 {
            return; // Not lost: the guest has yet to look.
        }
        if self.guest_window == 0 {
            // The guest answers old sequence numbers with its current window.
            self.sequence = self.sequence.wrapping_sub(1);
            self.send(cable, ACK, 0..0, self.window(), &[]);
            self.sequence = self.sequence.wrapping_add(1);
            self.retries = (self.retries + 1).min(MAX_RETRIES);
            return;
        }
        self.retries += 1;
        if self.retries > MAX_RETRIES {
            return self.abort(cable);
        }
        self.send_again();
    }

    /// How much more data the guest may send.
    fn window(&self) -> usize {
        let space = BUFFER_SIZE - self.upload.len();
        if self.scaled {
            space.min(0xFFFF << WINDOW_SCALE) >> WINDOW_SCALE << WINDOW_SCALE
        } else {
            space.min(0xFFFF)
        }
    }

    fn send_download(&mut self, now: Instant, cable: &Cable) {
        let long = cable.takes_long_segments();
        let limit = if long { LONG_SEGMENT / MSS * self.mss } else { self.mss };
        loop {
            let left = self.download.len() - self.sent;
            let allowed = self.guest_window.saturating_sub(self.sent);
            let count = left.min(allowed).min(limit);
            // Wait for a larger window instead of sending crumbs.
            if count == 0 || (count < self.mss && count < left && self.sent > 0) {
                break;
            }
            let flags = if count == left { ACK | PSH } else { ACK };
            self.send(cable, flags, self.sent..self.sent + count, self.window(), &[]);
            self.sent += count;
        }
        if self.host_closed && self.sent == self.download.len() && !self.end_sent {
            self.send(cable, FIN | ACK, self.sent..self.sent, self.window(), &[]);
            self.end_sent = true;
        }
        let window = self.window();
        let reopened = self.offered_window < BUFFER_SIZE / 8 && window >= BUFFER_SIZE / 4;
        if self.must_acknowledge || (self.scaled && reopened) {
            self.send(cable, ACK, self.sent..self.sent, window, &[]);
        }
        let waiting = !self.download.is_empty() || (self.end_sent && !self.end_acknowledged);
        if waiting && self.deadline.is_none() {
            self.deadline = Some(now + (FIRST_TIMEOUT * (1 << self.retries)).min(MAX_TIMEOUT));
        }
    }

    /// Tells the guest that it is connected.
    fn accept(&mut self, cable: &Cable) {
        self.state = State::Accepting;
        self.introduce(cable, SYN | ACK);
    }

    /// Sends the first segment, which announces our limits.
    fn introduce(&mut self, cable: &Cable, flags: u8) {
        let mss = (MSS as u16).to_be_bytes();
        let options =
            [OPTION_MSS, 4, mss[0], mss[1], OPTION_NOP, OPTION_WINDOW_SCALE, 3, WINDOW_SCALE];
        let options = if self.scaled { &options[..] } else { &options[..4] };
        self.sequence = self.sequence.wrapping_sub(1);
        // The window in this segment is never scaled.
        let scaled = std::mem::replace(&mut self.scaled, false);
        self.send(cable, flags, 0..0, self.window(), options);
        self.scaled = scaled;
        self.sequence = self.sequence.wrapping_add(1);
    }

    /// Sends the given part of `download`.
    fn send(
        &mut self,
        cable: &Cable,
        flags: u8,
        range: Range<usize>,
        window: usize,
        options: &[u8],
    ) {
        // The end of the data has a sequence number of its own.
        let end = self.end_sent && range.is_empty() && range.start == self.download.len();
        let sequence = self.sequence.wrapping_add(range.start as u32 + end as u32);
        let field = if self.scaled { window >> WINDOW_SCALE } else { window } as u16;
        let header = header(self.ports, sequence, self.expected, flags, field, options);
        let (front, back) = self.download.as_slices();
        let middle = front.len();
        let payload = (
            &front[range.start.min(middle)..range.end.min(middle)],
            &back[range.start.max(middle) - middle..range.end.max(middle) - middle],
        );
        let long = range.len() > self.mss;
        let frame = self.route.tcp(header, payload, long);
        cable.send(frame, long.then_some(LongSegment { mss: self.mss as u16 }));
        self.offered_window = window;
        self.must_acknowledge = false;
    }
}

fn is_temporary(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

#[cfg(test)]
mod tests {
    use super::super::packet::{Ipv4Packet, ETHERNET_HEADER};
    use super::*;
    use crate::wake::Waker;
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::Arc;

    const ROUTE: Route = Route {
        source_mac: [2; 6],
        destination_mac: [4; 6],
        source: Ipv4Addr::new(1, 1, 1, 1),
        destination: Ipv4Addr::new(10, 0, 2, 15),
    };

    struct Guest {
        cable: Arc<Cable>,
        connection: Connection,
        sequence: u32,
        acknowledged: u32,
    }

    impl Guest {
        fn send(&mut self, flags: u8, payload: &[u8]) {
            let ports = (4000, 80);
            let mut bytes = header(ports, self.sequence, self.acknowledged, flags, 65535, &[]);
            bytes.extend(payload);
            self.connection.receive(&Segment::parse(&bytes).unwrap(), &self.cable);
            self.sequence += payload.len() as u32 + (flags & FIN) as u32;
        }

        /// Runs the connection until it sends something: flags, sequence number and payload.
        fn next(&mut self, now: Instant) -> (u8, u32, Vec<u8>) {
            for _ in 0..500 {
                if let Some(frame) = self.cable.take() {
                    let packet = Ipv4Packet::parse(&frame[ETHERNET_HEADER..]).unwrap();
                    let segment = Segment::parse(packet.payload).unwrap();
                    return (segment.flags, segment.sequence, segment.payload.to_vec());
                }
                let mut poll = sys::Poll::default();
                let (read, write) = self.connection.interest();
                poll.add(self.connection.stream(), read, write);
                poll.wait(10).unwrap();
                self.connection.pump(poll.is_ready(0), now, &self.cable, &mut [0; 4096]);
            }
            panic!("nothing arrived");
        }
    }

    #[test]
    fn calls_the_guest() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut host = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        stream.set_nonblocking(true).unwrap();
        let cable = Cable::new(Waker::new(&Arc::default(), 0));
        let connection = Connection::call(stream, (80, 4000), ROUTE, 5000);
        let mut guest = Guest { cable, connection, sequence: 999, acknowledged: 5000 };
        let now = Instant::now();

        // The first call gets lost.
        for time in [now, now + FIRST_TIMEOUT] {
            let (flags, sequence, _) = guest.next(time);
            assert_eq!((flags, sequence), (SYN, 4999));
        }
        guest.send(SYN | ACK, b"");
        guest.sequence += 1;
        assert_eq!(guest.next(now).0, ACK);
        host.write_all(b"hello").unwrap();
        let (_, sequence, payload) = guest.next(now);
        assert_eq!((sequence, &payload[..]), (5000, &b"hello"[..]));
    }

    #[test]
    fn carries_data_resends_it_and_closes() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let cable = Cable::new(Waker::new(&Arc::default(), 0));
        let request = header((4000, 80), 999, 0, SYN, 65535, &[]);
        let request = Segment::parse(&request).unwrap();
        let to = listener.local_addr().unwrap();
        let connection = Connection::open(&request, to, ROUTE, 5000).unwrap();
        let mut guest = Guest { cable, connection, sequence: 1000, acknowledged: 5000 };
        let now = Instant::now();

        let (flags, sequence, _) = guest.next(now);
        assert_eq!((flags, sequence), (SYN | ACK, 4999));
        let (mut server, _) = listener.accept().unwrap();

        guest.send(ACK, b"hello");
        assert_eq!(guest.next(now).0, ACK);
        let mut received = [0; 5];
        server.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"hello");

        // The first answer gets lost.
        server.write_all(b"world").unwrap();
        for time in [now, now + FIRST_TIMEOUT] {
            let (_, sequence, payload) = guest.next(time);
            assert_eq!((sequence, &payload[..]), (5000, &b"world"[..]));
        }
        guest.acknowledged += 5;
        guest.send(ACK, b"");

        drop(server);
        let (flags, sequence, _) = guest.next(now);
        assert_eq!((flags, sequence), (FIN | ACK, 5005));
        guest.acknowledged += 1;
        guest.send(FIN | ACK, b"");
        assert_eq!(guest.next(now).0, ACK);
        assert!(guest.connection.is_finished());
    }
}
