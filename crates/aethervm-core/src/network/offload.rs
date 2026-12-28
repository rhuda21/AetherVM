//! Finishes frames that Windows meant to leave to its network card: long TCP segments are cut up,
//! and checksums are added.

use super::packet::{
    be16, be32, checksum, ETHERNET_HEADER, ETHERTYPE_IPV4, IP_HEADER, MTU,
    PROTOCOL_TCP, PROTOCOL_UDP, TCP_HEADER,
};

pub const MAX_FRAME: usize = ETHERNET_HEADER + MTU;

const ETHERTYPE_IPV6: u16 = 0x86DD;
const IPV6_HEADER: usize = 40;
const FIN_AND_PSH: u8 = 0x09;
const CWR: u8 = 0x80;

/// Where the headers are.
struct Layout {
    is_v6: bool,
    protocol: u8,
    /// Where the TCP or UDP header starts
    transport: usize,
    end: usize,
}

fn layout(frame: &[u8]) -> Option<Layout> {
    let packet = frame.get(ETHERNET_HEADER..)?;
    let (is_v6, protocol, header, size) = match be16(frame, 12) {
        ETHERTYPE_IPV4 if packet.len() >= IP_HEADER => {
            // Windows leaves the size of very long packets out.
            let size = if be16(packet, 2) == 0 { packet.len() } else { be16(packet, 2) as usize };
            if be16(packet, 6) & 0x3FFF != 0 {
                return None; // A fragment
            }
            (false, packet[9], (packet[0] & 15) as usize * 4, size)
        }
        ETHERTYPE_IPV6 if packet.len() >= IPV6_HEADER => {
            let size = be16(packet, 4) as usize;
            let size = if size == 0 { packet.len() } else { IPV6_HEADER + size };
            (true, packet[6], IPV6_HEADER, size)
        }
        _ => return None,
    };
    let least = match protocol {
        PROTOCOL_TCP => TCP_HEADER,
        PROTOCOL_UDP => 8,
        _ => return None,
    };
    (header >= IP_HEADER && size <= packet.len() && size >= header + least).then_some(Layout {
        is_v6,
        protocol,
        transport: ETHERNET_HEADER + header,
        end: ETHERNET_HEADER + size,
    })
}

/// Fills in the checksum of an IPv4 header, if there is one.
fn seal_ipv4(frame: &mut [u8]) {
    if frame.len() < ETHERNET_HEADER + IP_HEADER || be16(frame, 12) != ETHERTYPE_IPV4 {
        return;
    }
    let end = ETHERNET_HEADER + (frame[ETHERNET_HEADER] & 15) as usize * 4;
    if (ETHERNET_HEADER + IP_HEADER..=frame.len()).contains(&end) {
        frame[24..26].fill(0);
        let sum = checksum(&[&frame[ETHERNET_HEADER..end]]);
        frame[24..26].copy_from_slice(&sum);
    }
}

/// Fills in the sizes and checksums of a frame that ends with its packet.
fn seal(frame: &mut [u8], layout: &Layout) {
    let start = layout.transport;
    let len = frame.len() - start;
    let ip = ETHERNET_HEADER;
    let mut pseudo = Vec::with_capacity(IPV6_HEADER);
    if layout.is_v6 {
        frame[ip + 4..ip + 6].copy_from_slice(&(len as u16).to_be_bytes());
        pseudo.extend(&frame[ip + 8..ip + 40]);
    } else {
        let size = (frame.len() - ip) as u16;
        frame[ip + 2..ip + 4].copy_from_slice(&size.to_be_bytes());
        seal_ipv4(frame);
        pseudo.extend(&frame[ip + 12..ip + 20]);
    }
    pseudo.extend((len as u32).to_be_bytes());
    pseudo.extend([0, 0, 0, layout.protocol]);
    let field = start + if layout.protocol == PROTOCOL_TCP { 16 } else { 6 };
    frame[field..field + 2].fill(0);
    let sum = match checksum(&[&pseudo, &frame[start..]]) {
        [0, 0] if layout.protocol == PROTOCOL_UDP => [0xFF, 0xFF], // Zero means none.
        sum => sum,
    };
    frame[field..field + 2].copy_from_slice(&sum);
}

/// Fills in the size of an IPv4 packet, which is left out while a long segment is not cut up yet.
pub fn fill_in_size(frame: &mut [u8]) {
    if frame.len() >= ETHERNET_HEADER + IP_HEADER && be16(frame, 12) == ETHERTYPE_IPV4 {
        let size = (frame.len() - ETHERNET_HEADER).min(u16::MAX as usize) as u16;
        frame[16..18].copy_from_slice(&size.to_be_bytes());
    }
}

/// Hands complete frames of the usual size to `send`. TCP segments get at most `most_data` bytes
/// of data, or as many as fit.
pub fn finish(mut frame: Vec<u8>, most_data: Option<usize>, mut send: impl FnMut(Vec<u8>)) {
    let Some(layout) = layout(&frame) else {
        if frame.len() <= MAX_FRAME {
            seal_ipv4(&mut frame);
            send(frame);
        }
        return;
    };
    frame.truncate(layout.end); // Short frames are filled up.
    if frame.len() <= MAX_FRAME && (most_data.is_none() || layout.protocol != PROTOCOL_TCP) {
        seal(&mut frame, &layout);
        return send(frame);
    }
    let start = layout.transport;
    if layout.protocol != PROTOCOL_TCP {
        return; // Nothing tells where to cut.
    }
    let headers = start + (frame[start + 12] >> 4) as usize * 4;
    if headers < start + TCP_HEADER || headers > frame.len() || headers >= MAX_FRAME {
        return;
    }
    if headers == frame.len() {
        seal(&mut frame, &layout); // Nothing to cut up
        return send(frame);
    }
    let (headers, payload) = frame.split_at(headers);
    let sequence = be32(headers, start + 4);
    let id = be16(headers, ETHERNET_HEADER + 4);
    let fits = MAX_FRAME - headers.len();
    let size = most_data.filter(|&most| most > 0).map_or(fits, |most| most.min(fits));
    let count = payload.len().div_ceil(size);
    for (i, part) in payload.chunks(size).enumerate() {
        let mut segment = Vec::with_capacity(headers.len() + part.len());
        segment.extend(headers);
        segment.extend(part);
        let sequence = sequence.wrapping_add((i * size) as u32);
        segment[start + 4..start + 8].copy_from_slice(&sequence.to_be_bytes());
        if !layout.is_v6 {
            let id = id.wrapping_add(i as u16);
            segment[ETHERNET_HEADER + 4..ETHERNET_HEADER + 6].copy_from_slice(&id.to_be_bytes());
        }
        if i + 1 < count {
            segment[start + 13] &= !FIN_AND_PSH;
        }
        if i > 0 {
            segment[start + 13] &= !CWR;
        }
        seal(&mut segment, &layout);
        send(segment);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::packet::{Ipv4Packet, Route};

    fn finished(frame: Vec<u8>) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        finish(frame, None, |frame| frames.push(frame));
        frames
    }

    fn route() -> Route {
        Route {
            source_mac: [2; 6],
            destination_mac: [4; 6],
            source: [10, 0, 0, 1].into(),
            destination: [10, 0, 0, 2].into(),
        }
    }

    #[test]
    fn missing_checksums_are_added() {
        let good = route().udp((1, 2), b"hello", 7).remove(0);
        let mut unfinished = good.clone();
        unfinished[40..42].fill(9);
        unfinished[24..26].fill(9);
        unfinished.extend([0; 13]); // Filled up to the shortest frame
        assert_eq!(finished(unfinished), [good]);
        let fragments = route().udp((1, 2), &[5; 3000], 7);
        for good in [route().icmp(b"12345678"), fragments[1].clone()] {
            let mut unfinished = good.clone();
            unfinished[24..26].fill(0);
            assert_eq!(finished(unfinished), [good]);
        }
        // Left alone, as there is nothing to finish.
        assert_eq!(finished(vec![0; 60]), [vec![0; 60]]);
    }

    #[test]
    fn long_segments_are_cut_up() {
        let mut header = vec![0u8; TCP_HEADER];
        header[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        header[12] = 5 << 4;
        header[13] = 0x19; // ACK, PSH and FIN
        let payload: Vec<u8> = (0..4000).map(|i| i as u8).collect();
        let mut long = route().tcp(header, (&payload, &[]), true);
        long[16..18].fill(0); // As Windows does with very long ones
        let frames = finished(long);
        assert_eq!(frames.iter().map(Vec::len).collect::<Vec<_>>(), [1514, 1514, 54 + 1080]);
        let mut joined: Vec<u8> = Vec::new();
        for (i, frame) in frames.iter().enumerate() {
            let packet = Ipv4Packet::parse(&frame[ETHERNET_HEADER..]).unwrap();
            let sequence = u32::MAX.wrapping_add(joined.len() as u32);
            assert_eq!(be32(packet.payload, 4), sequence);
            assert_eq!(packet.payload[13], if i == 2 { 0x19 } else { 0x10 });
            // The router's own way to build the same segment
            let mut header = packet.payload[..TCP_HEADER].to_vec();
            header[16..18].fill(0);
            let data = &packet.payload[TCP_HEADER..];
            assert_eq!(route().tcp(header, (data, &[]), false)[34..], frame[34..]);
            assert_eq!(checksum(&[&frame[14..34]]), [0, 0]);
            joined.extend(data);
        }
        assert_eq!(joined, payload);
    }

    #[test]
    fn ipv6_has_checksums_too() {
        let mut frame = vec![0u8; ETHERNET_HEADER + IPV6_HEADER + 8 + 3];
        frame[12..14].copy_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
        frame[14] = 6 << 4;
        frame[19] = 11;
        frame[20] = PROTOCOL_UDP;
        frame[22..54].fill(0x11);
        frame[62..].copy_from_slice(b"abc");
        let frame = finished(frame).remove(0);
        let mut pseudo = vec![0x11u8; 32];
        pseudo.extend([0, 0, 0, 11, 0, 0, 0, PROTOCOL_UDP]);
        assert_eq!(checksum(&[&pseudo, &frame[54..]]), [0, 0]);
    }

    #[test]
    fn nonsense_is_survived() {
        for len in 0..80 {
            for ethertype in [ETHERTYPE_IPV4, ETHERTYPE_IPV6] {
                for fill in [0u8, 0x45, 0x06, 0xFF] {
                    let mut frame = vec![fill; len.max(ETHERNET_HEADER)];
                    frame[12..14].copy_from_slice(&ethertype.to_be_bytes());
                    finished(frame);
                }
            }
        }
        let mut long = vec![6u8; 3000];
        long[12..14].copy_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
        long[18..20].fill(0);
        finished(long);
    }
}
