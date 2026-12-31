//! Internet access for the guest without a driver or administrator rights on the host.
//!
//! The guest sees a small private network with a router at 10.0.2.2. The router ends each of the
//! guest's connections here and continues it with an ordinary socket on the host. Only IPv4 is
//! supported, and services on the host's own loopback interface are out of reach.

pub mod bridge;
pub(crate) mod offload;
mod packet;
mod pcap;
mod sys;
mod tcp;

use crate::clock;
use crate::devices::virtio_net::{Cable, Network};
pub(crate) use packet::checksum;
use packet::{be16, be32, Ipv4Packet, Mac, Route};
use std::collections::hash_map::{Entry, RandomState};
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use sys::Poll;
use tcp::{Connection, Segment};

const ROUTER_MAC: Mac = [0x52, 0x55, 10, 0, 2, 2];
const BROADCAST_MAC: Mac = [0xFF; 6];
const ROUTER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
/// Stands for the DNS server the host uses.
const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const LEASE_SECONDS: u32 = 24 * 60 * 60;

const DNS_PORT: u16 = 53;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_CLIENT_PORT: u16 = 68;

/// Frames beyond this are dropped until the router catches up.
const MAX_PENDING_FRAMES: usize = 8192;
const MAX_CONNECTIONS: usize = 4096;
const MAX_UDP_SOCKETS: usize = 1024;
const UDP_TIMEOUT: Duration = Duration::from_secs(120);
const DNS_TIMEOUT: Duration = Duration::from_secs(20);
/// How long to rely on what Windows said about its DNS server.
const DNS_SERVER_LIFETIME: Duration = Duration::from_secs(5);
/// Datagrams to take from one socket before looking at the others.
const UDP_BATCH: usize = 32;

/// Hands the guest's frames to the router's thread.
struct Mailbox {
    frames: Mutex<VecDeque<Vec<u8>>>,
    /// Streams to connect to these ports of the guest.
    calls: Mutex<Vec<(TcpStream, u16)>>,
    disconnected: AtomicBool,
    /// Whether the router waits for its sockets, and has to be woken through `bell`.
    sleeping: AtomicBool,
    /// Connected to itself, so that no other program can send to it.
    bell: UdpSocket,
}

impl Mailbox {
    fn ring(&self) {
        if self.sleeping.swap(false, Ordering::SeqCst) {
            let _ = self.bell.send(&[0]);
        }
    }
}

impl Network for Mailbox {
    fn receive(&self, frame: Vec<u8>) {
        let mut frames = self.frames.lock().unwrap();
        if frames.len() < MAX_PENDING_FRAMES {
            frames.push_back(frame);
        }
        drop(frames);
        self.ring();
    }

    fn disconnect(&self) {
        self.disconnected.store(true, Ordering::SeqCst);
        self.ring();
    }
}

/// Reaches services that run inside the guest.
pub struct GuestNetwork(Arc<Mailbox>);

impl GuestNetwork {
    /// Connects to a TCP port of the guest. Returns at once; the stream ends if the guest refuses
    /// or does not answer. Other programs on the host cannot use the connection.
    pub fn connect(&self, port: u16) -> io::Result<TcpStream> {
        let (ours, routers) = stream_pair()?;
        routers.set_nonblocking(true)?;
        self.0.calls.lock().unwrap().push((routers, port));
        self.0.ring();
        Ok(ours)
    }

    pub(crate) fn network(&self) -> Arc<dyn Network> {
        Arc::clone(&self.0) as _
    }
}

/// Two streams that are connected to each other.
fn stream_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let one = TcpStream::connect(listener.local_addr()?)?;
    loop {
        let (other, from) = listener.accept()?;
        // Another program could have connected first.
        if from == one.local_addr()? {
            one.set_nodelay(true)?;
            other.set_nodelay(true)?;
            return Ok((one, other));
        }
    }
}

/// Starts a router at the other end of `cable`.
pub fn start_router(cable: Arc<Cable>) -> io::Result<GuestNetwork> {
    let bell = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    bell.connect(bell.local_addr()?)?;
    bell.set_nonblocking(true)?;
    let mailbox = Arc::new(Mailbox {
        frames: Mutex::default(),
        calls: Mutex::default(),
        disconnected: AtomicBool::new(false),
        sleeping: AtomicBool::new(false),
        bell,
    });
    let mut router = Router::new(cable);
    let receiver = Arc::clone(&mailbox);
    thread::Builder::new().name("network".into()).spawn(move || {
        if let Err(e) = router.run(&receiver) {
            eprintln!("[AetherVM] Network stopped: {e}");
        }
    })?;
    Ok(GuestNetwork(mailbox))
}

/// Not in the list of sockets that were waited for.
const NOT_POLLED: usize = usize::MAX;

struct UdpFlow {
    socket: UdpSocket,
    last_used: Instant,
    poll_index: usize,
}

struct TcpFlow {
    connection: Connection,
    poll_index: usize,
}

/// The guest's port, the remote address and the remote port.
type TcpKey = (u16, Ipv4Addr, u16);
/// The guest's port, and whether the flow goes to the DNS server.
type UdpKey = (u16, bool);

struct Router {
    cable: Arc<Cable>,
    guest_mac: Mac,
    tcp: HashMap<TcpKey, TcpFlow>,
    udp: HashMap<UdpKey, UdpFlow>,
    dns_server: Option<(Option<SocketAddr>, Instant)>,
    datagram_id: u16,
    random: RandomState,
    random_count: u64,
    scratch: Vec<u8>,
}

impl Router {
    fn new(cable: Arc<Cable>) -> Self {
        Self {
            cable,
            guest_mac: BROADCAST_MAC,
            tcp: HashMap::new(),
            udp: HashMap::new(),
            dns_server: None,
            datagram_id: 0,
            random: RandomState::new(),
            random_count: 0,
            scratch: vec![0; 256 * 1024],
        }
    }

    fn run(&mut self, mailbox: &Mailbox) -> io::Result<()> {
        let mut poll = Poll::default();
        while !mailbox.disconnected.load(Ordering::SeqCst) {
            self.wait(&mut poll, mailbox)?;
            let frames = std::mem::take(&mut *mailbox.frames.lock().unwrap());
            for frame in &frames {
                self.receive(frame);
            }
            for (stream, port) in std::mem::take(&mut *mailbox.calls.lock().unwrap()) {
                self.call_guest(stream, port);
            }
            self.serve_sockets(&poll);
            self.cable.flush();
        }
        Ok(())
    }

    /// Waits for frames, sockets and timeouts.
    fn wait(&mut self, poll: &mut Poll, mailbox: &Mailbox) -> io::Result<()> {
        poll.clear();
        let bell = poll.add(&mailbox.bell, true, false);
        let mut next = clock::now() + Duration::from_secs(10);
        for flow in self.tcp.values_mut() {
            let (read, write) = flow.connection.interest();
            flow.poll_index = if read || write {
                poll.add(flow.connection.stream(), read, write)
            } else {
                NOT_POLLED
            };
            next = flow.connection.deadline().map_or(next, |deadline| next.min(deadline));
        }
        for flow in self.udp.values_mut() {
            flow.poll_index = poll.add(&flow.socket, true, false);
        }

        mailbox.sleeping.store(true, Ordering::SeqCst);
        let idle = mailbox.frames.lock().unwrap().is_empty()
            && mailbox.calls.lock().unwrap().is_empty()
            && !mailbox.disconnected.load(Ordering::SeqCst);
        let timeout = if idle {
            // Rounded up, or the last millisecond would be spent asking again and again.
            next.saturating_duration_since(clock::now()).as_millis() as i32 + 1
        } else {
            0
        };
        let result = poll.wait(timeout);
        mailbox.sleeping.store(false, Ordering::SeqCst);
        if result.is_ok() && poll.is_ready(bell) {
            while mailbox.bell.recv(&mut [0; 8]).is_ok() {}
        }
        result
    }

    fn serve_sockets(&mut self, poll: &Poll) {
        let now = clock::now();
        let is_ready = |index| index != NOT_POLLED && poll.is_ready(index);
        self.tcp.retain(|_, flow| {
            let ready = is_ready(flow.poll_index);
            flow.connection.pump(ready, now, &self.cable, &mut self.scratch);
            !flow.connection.is_finished()
        });

        let route = self.route_from(ROUTER);
        let Self { udp, cable, scratch, datagram_id, .. } = self;
        udp.retain(|&(guest_port, to_dns), flow| {
            if is_ready(flow.poll_index) {
                flow.last_used = now;
                for _ in 0..UDP_BATCH {
                    let (size, sender) = match flow.socket.recv_from(scratch) {
                        Ok(received) => received,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => continue, // An earlier datagram could not be delivered.
                    };
                    let source = match sender.ip() {
                        _ if to_dns => DNS,
                        IpAddr::V4(ip) => ip,
                        IpAddr::V6(_) => continue,
                    };
                    let route = Route { source, ..route };
                    *datagram_id = datagram_id.wrapping_add(1);
                    let ports = (sender.port(), guest_port);
                    for frame in route.udp(ports, &scratch[..size], *datagram_id) {
                        cable.send(frame, None);
                    }
                }
            }
            let timeout = if to_dns { DNS_TIMEOUT } else { UDP_TIMEOUT };
            now.duration_since(flow.last_used) < timeout
        });
    }

    fn route_from(&self, source: Ipv4Addr) -> Route {
        Route {
            source_mac: ROUTER_MAC,
            destination_mac: self.guest_mac,
            source,
            destination: GUEST,
        }
    }

    fn receive(&mut self, frame: &[u8]) {
        if frame.len() < packet::ETHERNET_HEADER {
            return;
        }
        let (header, payload) = frame.split_at(packet::ETHERNET_HEADER);
        self.guest_mac = header[6..12].try_into().unwrap();
        match be16(header, 12) {
            packet::ETHERTYPE_ARP => self.receive_arp(payload),
            packet::ETHERTYPE_IPV4 => {
                if let Some(packet) = Ipv4Packet::parse(payload) {
                    self.receive_ipv4(&packet);
                }
            }
            _ => {}
        }
    }

    /// Answers requests for the MAC address of the router and the DNS server.
    fn receive_arp(&mut self, request: &[u8]) {
        const ETHERNET_IPV4_REQUEST: [u8; 8] = [0, 1, 8, 0, 6, 4, 0, 1];
        if request.len() < 28 || request[..8] != ETHERNET_IPV4_REQUEST {
            return;
        }
        let target = Ipv4Addr::from(be32(request, 24));
        if target != ROUTER && target != DNS {
            return;
        }
        let mut reply = packet::ethernet(self.guest_mac, ROUTER_MAC, packet::ETHERTYPE_ARP, 28);
        reply.extend(&ETHERNET_IPV4_REQUEST[..7]);
        reply.push(2); // Reply
        reply.extend(ROUTER_MAC);
        reply.extend(target.octets());
        reply.extend(&request[8..18]); // The sender's addresses
        self.cable.send(reply, None);
    }

    fn receive_ipv4(&mut self, packet: &Ipv4Packet) {
        match packet.protocol {
            packet::PROTOCOL_UDP => {
                let Some((source, destination, payload)) = packet::parse_udp(packet.payload)
                else {
                    return;
                };
                if destination == DHCP_SERVER_PORT {
                    self.receive_dhcp(payload);
                } else if packet.source == GUEST {
                    self.receive_udp(source, packet.destination, destination, payload);
                }
            }
            packet::PROTOCOL_TCP if packet.source == GUEST => {
                if let Some(segment) = Segment::parse(packet.payload) {
                    self.receive_tcp(packet.destination, &segment);
                }
            }
            packet::PROTOCOL_ICMP if packet.source == GUEST => {
                self.receive_icmp(packet.destination, packet.payload);
            }
            _ => {}
        }
    }

    /// Answers pings to the router itself.
    fn receive_icmp(&mut self, destination: Ipv4Addr, message: &[u8]) {
        const ECHO_REQUEST: u8 = 8;
        const ECHO_REPLY: u8 = 0;
        if message.len() < 8 || message[0] != ECHO_REQUEST || ![ROUTER, DNS].contains(&destination)
        {
            return;
        }
        let mut reply = message.to_vec();
        reply[0] = ECHO_REPLY;
        reply[2..4].fill(0);
        let sum = packet::checksum(&[&reply]);
        reply[2..4].copy_from_slice(&sum);
        self.cable.send(self.route_from(destination).icmp(&reply), None);
    }

    /// Gives the guest its address.
    fn receive_dhcp(&mut self, request: &[u8]) {
        const FIXED_SIZE: usize = 240;
        const MAGIC: [u8; 4] = [99, 130, 83, 99];
        const DISCOVER: u8 = 1;
        const OFFER: u8 = 2;
        const REQUEST: u8 = 3;
        const ACCEPT: u8 = 5;
        const REFUSE: u8 = 6;
        if request.len() < FIXED_SIZE || request[0] != 1 || request[236..240] != MAGIC {
            return;
        }
        let option = |code| dhcp_option(&request[FIXED_SIZE..], code);
        let kind = match option(53) {
            Some([DISCOVER]) => OFFER,
            Some([REQUEST]) => {
                let current = &request[12..16];
                let wanted = option(50).unwrap_or(current);
                if wanted == GUEST.octets() { ACCEPT } else { REFUSE }
            }
            _ => return,
        };

        let mut reply = vec![0u8; FIXED_SIZE];
        reply[0] = 2; // Reply
        reply[1..3].copy_from_slice(&[1, 6]); // Ethernet
        reply[4..8].copy_from_slice(&request[4..8]); // Transaction
        reply[10..12].copy_from_slice(&request[10..12]); // Flags
        reply[28..44].copy_from_slice(&request[28..44]); // The guest's MAC address
        reply[236..240].copy_from_slice(&MAGIC);
        let mut add = |code: u8, value: &[u8]| {
            reply.extend([code, value.len() as u8]);
            reply.extend(value);
        };
        add(53, &[kind]);
        add(54, &ROUTER.octets());
        if kind != REFUSE {
            add(51, &LEASE_SECONDS.to_be_bytes());
            add(1, &NETMASK.octets());
            add(3, &ROUTER.octets());
            add(6, &DNS.octets());
        }
        reply.push(255);
        if kind != REFUSE {
            reply[16..20].copy_from_slice(&GUEST.octets());
        }

        let route = Route { destination: Ipv4Addr::BROADCAST, ..self.route_from(ROUTER) };
        for frame in route.udp((DHCP_SERVER_PORT, DHCP_CLIENT_PORT), &reply, 0) {
            self.cable.send(frame, None);
        }
    }

    /// Finds out where on the host's network the guest's traffic should go.
    fn resolve(&mut self, ip: Ipv4Addr, port: u16) -> Option<SocketAddr> {
        if ip == DNS {
            let now = clock::now();
            let server = match self.dns_server {
                Some((server, found)) if now - found < DNS_SERVER_LIFETIME => server,
                _ => {
                    let server = sys::dns_server();
                    self.dns_server = Some((server, now));
                    server
                }
            };
            // Ports other than 53 are for encrypted DNS.
            return server.map(|mut address| {
                address.set_port(port);
                address
            });
        }
        let own_network = u32::from(ip) & u32::from(NETMASK) == u32::from(ROUTER) & u32::from(NETMASK);
        let outside = !own_network
            && ip.octets()[0] != 0
            && !ip.is_loopback()
            && !ip.is_link_local()
            && !ip.is_multicast()
            && !ip.is_broadcast();
        outside.then(|| SocketAddr::new(ip.into(), port))
    }

    fn receive_udp(&mut self, guest_port: u16, ip: Ipv4Addr, port: u16, payload: &[u8]) {
        let to_dns = ip == DNS;
        if to_dns && port != DNS_PORT {
            return;
        }
        let Some(destination) = self.resolve(ip, port) else { return };
        if self.udp.len() >= MAX_UDP_SOCKETS && !self.udp.contains_key(&(guest_port, to_dns)) {
            let oldest = self.udp.iter().min_by_key(|(_, flow)| flow.last_used).map(|(k, _)| *k);
            oldest.and_then(|key| self.udp.remove(&key));
        }
        let now = clock::now();
        let flow = match self.udp.entry((guest_port, to_dns)) {
            Entry::Occupied(flow) => flow.into_mut(),
            Entry::Vacant(entry) => match open_udp(&destination) {
                Ok(socket) => {
                    entry.insert(UdpFlow { socket, last_used: now, poll_index: NOT_POLLED })
                }
                Err(e) => return eprintln!("[AetherVM] Cannot open a UDP socket: {e}"),
            },
        };
        flow.last_used = now;
        // Datagrams may get lost, so errors need no handling.
        let _ = flow.socket.send_to(payload, destination);
    }

    fn receive_tcp(&mut self, ip: Ipv4Addr, segment: &Segment) {
        let key = (segment.source_port, ip, segment.destination_port);
        if let Some(flow) = self.tcp.get_mut(&key) {
            if !flow.connection.is_replaced_by(segment) {
                return flow.connection.receive(segment, &self.cable);
            }
            self.tcp.remove(&key);
        }
        let route = self.route_from(ip);
        let destination = self
            .resolve(ip, segment.destination_port)
            .filter(|_| segment.opens() && self.tcp.len() < MAX_CONNECTIONS);
        let sequence = self.random_number();
        let connection = destination
            .and_then(|to| Connection::open(segment, to, route, sequence).ok());
        match connection {
            Some(connection) => {
                self.tcp.insert(key, TcpFlow { connection, poll_index: NOT_POLLED });
            }
            None => segment.refuse(&route, &self.cable),
        }
    }

    /// Connects `stream` to a port of the guest, as if the router itself did.
    fn call_guest(&mut self, stream: TcpStream, port: u16) {
        const FIRST_DYNAMIC_PORT: u16 = 49152;
        let key = loop {
            let own_port = self.random_number() as u16 | FIRST_DYNAMIC_PORT;
            let key = (port, ROUTER, own_port);
            if !self.tcp.contains_key(&key) {
                break key;
            }
        };
        let route = self.route_from(ROUTER);
        let connection = Connection::call(stream, (key.2, port), route, self.random_number());
        self.tcp.insert(key, TcpFlow { connection, poll_index: NOT_POLLED });
    }

    fn random_number(&mut self) -> u32 {
        self.random_count += 1;
        let mut hasher = self.random.build_hasher();
        hasher.write_u64(self.random_count);
        hasher.finish() as u32
    }
}

fn open_udp(destination: &SocketAddr) -> io::Result<UdpSocket> {
    let any: IpAddr = match destination {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind((any, 0))?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn dhcp_option(mut options: &[u8], wanted: u8) -> Option<&[u8]> {
    loop {
        match *options {
            [0, ..] => options = &options[1..],
            [255, ..] => return None,
            [code, len, ref rest @ ..] => {
                let value = rest.get(..len as usize)?;
                if code == wanted {
                    return Some(value);
                }
                options = &rest[len as usize..];
            }
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wake::Waker;

    fn router() -> Router {
        Router::new(Cable::new(Waker::new(&Arc::default(), 0)))
    }

    const FROM_GUEST: Route = Route {
        source_mac: [2, 0, 0, 0, 0, 1],
        destination_mac: ROUTER_MAC,
        source: GUEST,
        destination: ROUTER,
    };

    #[test]
    fn dhcp_offers_the_guest_address() {
        let mut router = router();
        let mut request = vec![0u8; 240];
        request[0] = 1;
        request[4..8].copy_from_slice(b"abcd");
        request[236..240].copy_from_slice(&[99, 130, 83, 99]);
        request.extend([0, 53, 1, 1, 255]);
        let route = Route { source: Ipv4Addr::UNSPECIFIED, ..FROM_GUEST };
        router.receive(&route.udp((68, 67), &request, 1)[0]);

        let frame = router.cable.take().unwrap();
        assert_eq!(frame[..6], FROM_GUEST.source_mac);
        let reply = Ipv4Packet::parse(&frame[packet::ETHERNET_HEADER..]).unwrap();
        let (from, to, reply) = packet::parse_udp(reply.payload).unwrap();
        assert_eq!((from, to, &reply[4..8]), (67, 68, &b"abcd"[..]));
        assert_eq!(reply[16..20], GUEST.octets());
        assert_eq!(dhcp_option(&reply[240..], 53), Some(&[2][..]));
        assert_eq!(dhcp_option(&reply[240..], 6), Some(&DNS.octets()[..]));
    }

    #[test]
    fn the_hosts_loopback_is_out_of_reach() {
        let mut router = router();
        for ip in [[127, 0, 0, 1], [0, 0, 0, 0], [10, 0, 2, 2], [224, 0, 0, 251], [255; 4]] {
            assert_eq!(router.resolve(ip.into(), 80), None);
        }
        assert!(router.resolve([192, 168, 1, 1].into(), 80).is_some());
    }
}
