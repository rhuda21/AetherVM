//! Windows networking calls that the standard library lacks.

use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::windows::io::{AsRawSocket, FromRawSocket};
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows::Win32::NetworkManagement::IpHelper::*;
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::*;

/// Starts connecting without waiting for the result. The stream becomes writable or fails later.
/// The standard library must have opened a socket before.
pub fn start_connecting(to: SocketAddr) -> io::Result<TcpStream> {
    let family = if to.is_ipv4() { AF_INET } else { AF_INET6 };
    unsafe {
        let socket = socket(family.0 as i32, SOCK_STREAM, IPPROTO_TCP.0)?;
        let stream = TcpStream::from_raw_socket(socket.0 as u64);
        stream.set_nonblocking(true)?;
        let _ = stream.set_nodelay(true);
        let result = match to {
            SocketAddr::V4(to) => {
                let address = SOCKADDR_IN::from(to);
                let size = size_of::<SOCKADDR_IN>() as i32;
                connect(socket, &address as *const _ as *const SOCKADDR, size)
            }
            SocketAddr::V6(to) => {
                let address = SOCKADDR_IN6::from(to);
                let size = size_of::<SOCKADDR_IN6>() as i32;
                connect(socket, &address as *const _ as *const SOCKADDR, size)
            }
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(error);
            }
        }
        Ok(stream)
    }
}

/// Sockets to wait for.
#[derive(Default)]
pub struct Poll(Vec<WSAPOLLFD>);

impl Poll {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Adds a socket and returns its number.
    pub fn add(&mut self, socket: &impl AsRawSocket, read: bool, write: bool) -> usize {
        let mut events = WSAPOLL_EVENT_FLAGS(0);
        if read {
            events |= POLLRDNORM;
        }
        if write {
            events |= POLLWRNORM;
        }
        let fd = SOCKET(socket.as_raw_socket() as usize);
        self.0.push(WSAPOLLFD { fd, events, revents: WSAPOLL_EVENT_FLAGS(0) });
        self.0.len() - 1
    }

    /// Waits until a socket is ready, but no longer than `timeout` milliseconds.
    pub fn wait(&mut self, timeout: i32) -> io::Result<()> {
        match unsafe { WSAPoll(self.0.as_mut_ptr(), self.0.len() as u32, timeout) } {
            SOCKET_ERROR => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    /// Whether the socket is ready or has failed.
    pub fn is_ready(&self, index: usize) -> bool {
        self.0[index].revents.0 != 0
    }
}

/// The DNS server Windows uses, which can change when the computer changes networks.
pub fn dns_server() -> Option<SocketAddr> {
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_FRIENDLY_NAME;
    let mut size = 16 * 1024u32;
    let mut buffer: Vec<u64>;
    loop {
        buffer = vec![0; size.div_ceil(8) as usize];
        let list = buffer.as_mut_ptr().cast();
        let result = unsafe {
            GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(list), &mut size)
        };
        if result == ERROR_SUCCESS.0 {
            break;
        }
        if result != ERROR_BUFFER_OVERFLOW.0 {
            return None;
        }
    }

    let mut best: Option<((bool, u32, bool), SocketAddr)> = None;
    let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // The list's entries all lie in `buffer`.
    while let Some(adapter) = unsafe { next.as_ref() } {
        next = adapter.Next;
        if adapter.OperStatus != IfOperStatusUp {
            continue;
        }
        let mut entry = adapter.FirstDnsServerAddress;
        while let Some(server) = unsafe { entry.as_ref() } {
            entry = server.Next;
            let Some(address) = (unsafe { socket_address(&server.Address) }) else { continue };
            // The order in which Windows prefers them: routed adapters first, then by metric.
            let no_gateway = adapter.FirstGatewayAddress.is_null();
            let metric = adapter.Ipv4Metric.min(adapter.Ipv6Metric);
            let rank = (no_gateway, metric, address.is_ipv6());
            if best.as_ref().is_none_or(|(other, _)| rank < *other) {
                best = Some((rank, address));
            }
        }
    }
    best.map(|(_, address)| address)
}

/// Reads a DNS server's address, with port 53.
unsafe fn socket_address(address: &SOCKET_ADDRESS) -> Option<SocketAddr> {
    const DNS_PORT: u16 = 53;
    let generic = address.lpSockaddr.as_ref()?;
    match generic.sa_family {
        AF_INET => {
            let v4 = &*address.lpSockaddr.cast::<SOCKADDR_IN>();
            Some(SocketAddr::new(IpAddr::V4(v4.sin_addr.into()), DNS_PORT))
        }
        AF_INET6 => {
            let v6 = &*address.lpSockaddr.cast::<SOCKADDR_IN6>();
            let ip = std::net::Ipv6Addr::from(v6.sin6_addr);
            // Windows lists these placeholders where no server is configured.
            if ip.segments()[..3] == [0xFEC0, 0, 0] {
                return None;
            }
            let scope = v6.Anonymous.sin6_scope_id;
            Some(std::net::SocketAddrV6::new(ip, DNS_PORT, 0, scope).into())
        }
        _ => None,
    }
}
