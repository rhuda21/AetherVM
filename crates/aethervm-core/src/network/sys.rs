//! Windows networking calls that the standard library lacks.

use std::ffi::OsString;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawSocket, FromRawSocket};
use std::path::PathBuf;
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows::Win32::NetworkManagement::IpHelper::*;
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::*;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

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

/// Windows' list of network cards. Its entries all lie in the buffer.
struct AdapterList(Vec<u64>);

impl AdapterList {
    fn new() -> Option<Self> {
        let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
        let mut size = 16 * 1024u32;
        loop {
            let mut buffer = vec![0u64; size.div_ceil(8) as usize];
            let list = buffer.as_mut_ptr().cast();
            let result = unsafe {
                GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(list), &mut size)
            };
            if result == ERROR_SUCCESS.0 {
                return Some(Self(buffer));
            }
            if result != ERROR_BUFFER_OVERFLOW.0 {
                return None;
            }
        }
    }

    fn iter(&self) -> impl Iterator<Item = &IP_ADAPTER_ADDRESSES_LH> {
        let first = unsafe { self.0.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>().as_ref() };
        std::iter::successors(first, |adapter| unsafe { adapter.Next.as_ref() })
    }
}

/// A network card of the computer.
#[derive(Clone)]
pub struct Adapter {
    /// As in `{01234567-...}`
    pub id: String,
    /// As the user sees it in Windows
    pub name: String,
    pub mac: [u8; 6],
    pub is_wifi: bool,
    pub has_gateway: bool,
    pub addresses: Vec<Ipv4Addr>,
}

/// The Ethernet and Wi-Fi cards, the one Windows prefers first.
pub fn adapters() -> Vec<Adapter> {
    let Some(list) = AdapterList::new() else { return Vec::new() };
    let mut found = Vec::new();
    for adapter in list.iter() {
        let kind = adapter.IfType;
        if ![IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211].contains(&kind)
            || adapter.PhysicalAddressLength != 6
        {
            continue;
        }
        let (id, name, about) = unsafe {
            let id = adapter.AdapterName.to_string();
            (id, adapter.FriendlyName.to_string(), adapter.Description.to_string())
        };
        let (Ok(id), Ok(name), Ok(about)) = (id, name, about) else { continue };
        // These only serve Windows itself.
        if about.contains("Wi-Fi Direct") || about.contains("Bluetooth") {
            continue;
        }
        let mut addresses = Vec::new();
        let mut entry = adapter.FirstUnicastAddress;
        while let Some(address) = unsafe { entry.as_ref() } {
            entry = address.Next;
            if let Some(SocketAddr::V4(v4)) = unsafe { socket_address(&address.Address) } {
                addresses.push(*v4.ip());
            }
        }
        let is_up = adapter.OperStatus == IfOperStatusUp;
        let metric = adapter.Ipv4Metric;
        let has_gateway = is_up && !adapter.FirstGatewayAddress.is_null();
        let adapter = Adapter {
            id,
            name,
            mac: adapter.PhysicalAddress[..6].try_into().unwrap(),
            is_wifi: kind == IF_TYPE_IEEE80211,
            has_gateway,
            addresses,
        };
        found.push(((!has_gateway, !is_up, metric), adapter));
    }
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, adapter)| adapter).collect()
}

/// Windows' folder for libraries.
pub fn system_directory() -> Option<PathBuf> {
    let mut path = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(Some(&mut path)) } as usize;
    (1..path.len()).contains(&len).then(|| OsString::from_wide(&path[..len]).into())
}

/// The DNS server Windows uses, which can change when the computer changes networks.
pub fn dns_server() -> Option<SocketAddr> {
    let list = AdapterList::new()?;
    let mut best: Option<((bool, u32, bool), SocketAddr)> = None;
    for adapter in list.iter() {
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

/// Reads an address, with the port for DNS servers.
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
