//! Reads and writes the protocol headers of Ethernet frames.

use std::net::Ipv4Addr;

pub const MTU: usize = 1500;
pub const ETHERNET_HEADER: usize = 14;
pub const IP_HEADER: usize = 20;
pub const TCP_HEADER: usize = 20;
const UDP_HEADER: usize = 8;

pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
pub const PROTOCOL_ICMP: u8 = 1;
pub const PROTOCOL_TCP: u8 = 6;
pub const PROTOCOL_UDP: u8 = 17;

const MORE_FRAGMENTS: u16 = 0x2000;
const FRAGMENT_OFFSET: u16 = 0x1FFF;

pub type Mac = [u8; 6];

pub fn be16(data: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([data[offset], data[offset + 1]])
}

pub fn be32(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
}

pub struct Ipv4Packet<'a> {
    pub protocol: u8,
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    pub payload: &'a [u8],
}

impl<'a> Ipv4Packet<'a> {
    /// Fragments are not supported and parse as `None`.
    pub fn parse(packet: &'a [u8]) -> Option<Self> {
        if packet.len() < IP_HEADER || packet[0] >> 4 != 4 {
            return None;
        }
        let header = (packet[0] & 15) as usize * 4;
        if header < IP_HEADER || be16(packet, 6) & (MORE_FRAGMENTS | FRAGMENT_OFFSET) != 0 {
            return None;
        }
        Some(Self {
            protocol: packet[9],
            source: be32(packet, 12).into(),
            destination: be32(packet, 16).into(),
            payload: packet.get(header..be16(packet, 2) as usize)?,
        })
    }
}

/// Splits a UDP datagram into source port, destination port and payload.
pub fn parse_udp(datagram: &[u8]) -> Option<(u16, u16, &[u8])> {
    if datagram.len() < UDP_HEADER {
        return None;
    }
    let payload = datagram.get(UDP_HEADER..be16(datagram, 4) as usize)?;
    Some((be16(datagram, 0), be16(datagram, 2), payload))
}

/// The one's complement sum of 16-bit words, in memory byte order. Only the last part may have an
/// odd length.
fn sum(parts: &[&[u8]]) -> u16 {
    let mut total = 0u64;
    for part in parts {
        let words = part.chunks_exact(4);
        let mut last = [0u8; 4];
        last[..words.remainder().len()].copy_from_slice(words.remainder());
        total += words.map(|w| u32::from_ne_bytes(w.try_into().unwrap()) as u64).sum::<u64>();
        total += u32::from_ne_bytes(last) as u64;
    }
    while total > 0xFFFF {
        total = (total & 0xFFFF) + (total >> 16);
    }
    total as u16
}

/// A checksum, ready to be stored in a header.
pub fn checksum(parts: &[&[u8]]) -> [u8; 2] {
    (!sum(parts)).to_ne_bytes()
}

fn pseudo_header(source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, len: usize) -> [u8; 12] {
    let mut header = [0u8; 12];
    header[0..4].copy_from_slice(&source.octets());
    header[4..8].copy_from_slice(&destination.octets());
    header[9] = protocol;
    header[10..12].copy_from_slice(&(len as u16).to_be_bytes());
    header
}

pub fn ethernet(destination: Mac, source: Mac, ethertype: u16, capacity: usize) -> Vec<u8> {
    let mut frame = Vec::with_capacity(ETHERNET_HEADER + capacity);
    frame.extend(destination);
    frame.extend(source);
    frame.extend(ethertype.to_be_bytes());
    frame
}

/// Who a packet to the guest goes from and to.
#[derive(Clone, Copy)]
pub struct Route {
    pub source_mac: Mac,
    pub destination_mac: Mac,
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
}

impl Route {
    /// Starts a frame with room for `len` bytes after the IP header.
    fn ipv4(&self, protocol: u8, len: usize, id: u16, fragment: u16) -> Vec<u8> {
        let size = IP_HEADER + len;
        let mut frame = ethernet(self.destination_mac, self.source_mac, ETHERTYPE_IPV4, size);
        let mut header = [0u8; IP_HEADER];
        header[0] = 0x45;
        header[2..4].copy_from_slice(&(size as u16).to_be_bytes());
        header[4..6].copy_from_slice(&id.to_be_bytes());
        header[6..8].copy_from_slice(&fragment.to_be_bytes());
        header[8] = 64; // Time to live
        header[9] = protocol;
        header[12..16].copy_from_slice(&self.source.octets());
        header[16..20].copy_from_slice(&self.destination.octets());
        let sum = checksum(&[&header]);
        header[10..12].copy_from_slice(&sum);
        frame.extend(header);
        frame
    }

    pub fn icmp(&self, message: &[u8]) -> Vec<u8> {
        let mut frame = self.ipv4(PROTOCOL_ICMP, message.len(), 0, 0);
        frame.extend(message);
        frame
    }

    /// Builds the frames for a UDP datagram: several fragments if it is long. `id` tells the
    /// fragments of different datagrams apart.
    pub fn udp(&self, ports: (u16, u16), payload: &[u8], id: u16) -> Vec<Vec<u8>> {
        let len = UDP_HEADER + payload.len();
        let mut datagram = Vec::with_capacity(len);
        datagram.extend(ports.0.to_be_bytes());
        datagram.extend(ports.1.to_be_bytes());
        datagram.extend((len as u16).to_be_bytes());
        datagram.extend([0, 0]);
        datagram.extend(payload);
        let pseudo = pseudo_header(self.source, self.destination, PROTOCOL_UDP, len);
        let sum = match checksum(&[&pseudo, &datagram]) {
            [0, 0] => [0xFF, 0xFF], // Zero would mean that there is no checksum.
            sum => sum,
        };
        datagram[6..8].copy_from_slice(&sum);

        const FRAGMENT: usize = MTU - IP_HEADER;
        let count = len.div_ceil(FRAGMENT);
        let fragments = datagram.chunks(FRAGMENT).enumerate().map(|(i, part)| {
            let more = if i + 1 < count { MORE_FRAGMENTS } else { 0 };
            let fragment = more | (i * FRAGMENT / 8) as u16;
            let mut frame = self.ipv4(PROTOCOL_UDP, part.len(), id, fragment);
            frame.extend(part);
            frame
        });
        fragments.collect()
    }

    /// Builds the frame for a TCP segment. `header` lacks the checksum; the payload comes in two
    /// parts. The checksum of a `long` segment is left for the guest to finish.
    pub fn tcp(&self, mut header: Vec<u8>, payload: (&[u8], &[u8]), long: bool) -> Vec<u8> {
        let len = header.len() + payload.0.len() + payload.1.len();
        let pseudo = pseudo_header(self.source, self.destination, PROTOCOL_TCP, len);
        let mut frame = self.ipv4(PROTOCOL_TCP, len, 0, 0);
        let start = frame.len();
        if long {
            header[16..18].copy_from_slice(&sum(&[&pseudo]).to_ne_bytes());
        }
        frame.extend(header);
        frame.extend(payload.0);
        frame.extend(payload.1);
        if !long {
            let sum = checksum(&[&pseudo, &frame[start..]]);
            frame[start + 16..start + 18].copy_from_slice(&sum);
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_checksums_and_fragments_add_up() {
        let route = Route {
            source_mac: [2; 6],
            destination_mac: [4; 6],
            source: Ipv4Addr::new(10, 0, 2, 3),
            destination: Ipv4Addr::new(10, 0, 2, 15),
        };
        let short = route.udp((53, 4000), b"hello", 1);
        let packet = Ipv4Packet::parse(&short[0][ETHERNET_HEADER..]).unwrap();
        assert_eq!(checksum(&[&short[0][ETHERNET_HEADER..][..IP_HEADER]]), [0, 0]);
        let pseudo = pseudo_header(route.source, route.destination, PROTOCOL_UDP, 13);
        assert_eq!(checksum(&[&pseudo, packet.payload]), [0, 0]);
        assert_eq!(parse_udp(packet.payload), Some((53, 4000, &b"hello"[..])));

        let long = route.udp((53, 4000), &[7; 4000], 2);
        assert_eq!(long.len(), 3);
        assert!(long.iter().all(|f| f.len() <= ETHERNET_HEADER + MTU));
        let bytes: usize = long.iter().map(|f| f.len() - ETHERNET_HEADER - IP_HEADER).sum();
        assert_eq!(bytes, UDP_HEADER + 4000);
        assert_eq!(be16(&long[2], ETHERNET_HEADER + 6), 2 * 1480 / 8);
    }
}
