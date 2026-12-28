//! Puts the guest on the same network as the computer, as if it were plugged into the same switch.
//!
//! Windows lets programs exchange raw frames with a network card only through a driver. This uses
//! the one of Npcap, which the user has to install, and which then needs no administrator rights.
//!
//! A Wi-Fi access point takes frames from the address of the card alone. There the guest shares
//! the card's MAC address: it is put into what the guest sends, and answers are told apart by
//! their IPv4 address. IPv6 is left out on Wi-Fi.

use super::offload;
use super::packet::{be16, be32, Mac, ETHERNET_HEADER, ETHERTYPE_ARP, ETHERTYPE_IPV4, IP_HEADER};
use super::pcap::{self, Handle};
use super::sys::{self, Adapter};
use crate::devices::virtio_net::{Cable, Network};
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const ETHERTYPE_IPV6: u16 = 0x86DD;
/// A tag of four bytes with a priority and the number of a virtual network, before the real type
const ETHERTYPE_TAG: u16 = 0x8100;
const PROTOCOL_UDP: u8 = 17;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_CLIENT_PORT: u16 = 68;
/// How long the fixed part of a DHCP message is
const DHCP_SIZE: usize = 240;

/// Frames beyond this are dropped until the guest catches up.
const MAX_BACKLOG: usize = 4096;
/// How many addresses the guest can have on Wi-Fi, for example for its containers
const MAX_ADDRESSES: usize = 16;
/// How often to look whether the guest is gone
const IDLE_WAIT: Duration = Duration::from_millis(500);
/// How long to wait before the network card is tried again, for example after standby
const RETRY_WAIT: Duration = Duration::from_secs(2);

/// Tells the guest's frames from others, and changes them for Wi-Fi.
struct Translation {
    guest: Mac,
    /// The network card's own address
    card: Mac,
    is_wifi: bool,
    /// What Windows uses, which the guest cannot take over
    windows: Vec<Ipv4Addr>,
    /// The guest's addresses, as far as it has used them
    addresses: Vec<Ipv4Addr>,
}

impl Translation {
    /// Which frames the driver should pass on, in the language of tcpdump.
    fn filter(&self) -> String {
        let text = |mac: Mac| mac.map(|byte| format!("{byte:02x}")).join(":");
        let (guest, card) = (text(self.guest), text(self.card));
        if !self.is_wifi {
            return format!("not ether src {guest} and (ether dst {guest} or ether multicast)");
        }
        let (mut addresses, mut tagged) = (String::new(), String::new());
        for &address in &self.addresses {
            addresses += &format!(" or dst host {address}");
            tagged += &format!(" or ether[34:4] = {}", u32::from(address));
        }
        // The language's own words do not look behind a tag.
        format!(
            "not ether src {guest} and not ip6 and (ether dst {guest} or ether multicast or \
             (ether dst {card} and (arp or udp dst port {DHCP_CLIENT_PORT}{addresses} or \
             (ether[12:2] = {ETHERTYPE_TAG} and (ether[16:2] = {ETHERTYPE_ARP} or \
             (ether[27] = {PROTOCOL_UDP} and ether[40:2] = {DHCP_CLIENT_PORT}){tagged})))))"
        )
    }

    /// Remembers which address the guest uses. Returns whether it is a new one.
    fn learn(&mut self, frame: &[u8]) -> bool {
        let packet = &frame[ETHERNET_HEADER..];
        let address = match be16(frame, 12) {
            ETHERTYPE_ARP if packet.len() >= 28 => be32(packet, 14),
            ETHERTYPE_IPV4 if packet.len() >= IP_HEADER => be32(packet, 12),
            _ => return false,
        };
        let address = Ipv4Addr::from(address);
        let is_usable = !address.is_unspecified()
            && !address.is_multicast()
            && !address.is_broadcast()
            && !address.is_loopback()
            && !self.windows.contains(&address);
        if !is_usable || self.addresses.contains(&address) {
            return false;
        }
        if self.addresses.len() == MAX_ADDRESSES {
            self.addresses.remove(0);
        }
        self.addresses.push(address);
        true
    }

    /// Makes one of the guest's frames look as if it came from the card.
    fn disguise(&self, frame: &mut [u8]) {
        frame[6..12].copy_from_slice(&self.card);
        let ethertype = be16(frame, 12);
        let packet = &mut frame[ETHERNET_HEADER..];
        if ethertype == ETHERTYPE_ARP && packet.len() >= 28 {
            packet[8..14].copy_from_slice(&self.card);
        }
        // A DHCP server would answer to the guest's MAC address, unless asked to tell everyone.
        if let Some(message) = dhcp_message(ethertype, packet, DHCP_SERVER_PORT) {
            packet[message + 10] |= 0x80;
            packet[message - 2..message].fill(0); // No checksum
        }
    }

    /// Whether a frame from the network is for the guest. Addresses it to the guest.
    fn accept(&self, frame: &mut Vec<u8>) -> bool {
        if frame.len() < ETHERNET_HEADER || frame[6..12] == self.guest {
            return false;
        }
        // Some routers mark urgent frames, even without virtual networks (number 0).
        let is_tagged = be16(frame, 12) == ETHERTYPE_TAG && frame.len() >= ETHERNET_HEADER + 4;
        if is_tagged && (self.is_wifi || be16(frame, 14) & 0xFFF == 0) {
            frame.drain(12..16);
        }
        if self.is_wifi && be16(frame, 12) == ETHERTYPE_IPV6 {
            return false;
        }
        if frame[..6] == self.guest || frame[0] & 1 != 0 {
            return true;
        }
        if !self.is_wifi || frame[..6] != self.card {
            return false;
        }
        let ethertype = be16(frame, 12);
        let packet = &mut frame[ETHERNET_HEADER..];
        let is_ours = |address| self.addresses.contains(&Ipv4Addr::from(address));
        let accepted = match ethertype {
            ETHERTYPE_ARP if packet.len() >= 28 && is_ours(be32(packet, 24)) => {
                packet[18..24].copy_from_slice(&self.guest);
                true
            }
            ETHERTYPE_IPV4 if packet.len() >= IP_HEADER => {
                is_ours(be32(packet, 16))
                    || dhcp_message(ethertype, packet, DHCP_CLIENT_PORT)
                        .is_some_and(|message| packet[message + 28..message + 34] == self.guest)
            }
            _ => false,
        };
        if accepted {
            frame[..6].copy_from_slice(&self.guest);
        }
        accepted
    }
}

/// Where in an IP packet the DHCP message to a port starts, if it is one.
fn dhcp_message(ethertype: u16, packet: &[u8], port: u16) -> Option<usize> {
    if ethertype != ETHERTYPE_IPV4 || packet.len() < IP_HEADER || packet[9] != PROTOCOL_UDP {
        return None;
    }
    let udp = (packet[0] & 15) as usize * 4;
    let is_whole = be16(packet, 6) & 0x3FFF == 0;
    (is_whole && packet.len() >= udp + 8 + DHCP_SIZE && be16(packet, udp + 2) == port)
        .then_some(udp + 8)
}

/// The opened network card. Two handles, because the driver passes only what comes from the
/// second one on to Windows, but lets the first one not hear itself.
struct Card {
    network: Handle,
    windows: Handle,
}

struct Bridge {
    translation: Mutex<Translation>,
    /// Missing while the network card is
    card: Mutex<Option<Arc<Card>>>,
    disconnected: AtomicBool,
}

impl Bridge {
    fn card(&self) -> Option<Arc<Card>> {
        self.card.lock().unwrap().clone()
    }

    fn open(&self, adapter: &Adapter) -> io::Result<Arc<Card>> {
        let mut card = self.card.lock().unwrap();
        // The access point sends nothing for other addresses, and some cards cannot listen for it.
        let network = Handle::open(&adapter.id, !adapter.is_wifi, true)?;
        network.set_filter(&self.translation.lock().unwrap().filter())?;
        let windows = Handle::open(&adapter.id, false, false)?;
        windows.set_filter("less 1")?; // Only sends
        let opened = Arc::new(Card { network, windows });
        *card = Some(Arc::clone(&opened));
        Ok(opened)
    }

    /// Passes frames to the guest until the card or the guest is gone.
    fn listen(&self, card: &Card, cable: &Cable) -> io::Result<()> {
        while !self.disconnected.load(Ordering::SeqCst) {
            card.network.wait(IDLE_WAIT);
            while let Some(mut frame) = card.network.receive()? {
                let from_windows = {
                    let translation = self.translation.lock().unwrap();
                    if !translation.accept(&mut frame) {
                        continue;
                    }
                    frame[6..12] == translation.card
                };
                if cable.backlog() > MAX_BACKLOG {
                    continue;
                }
                // Windows leaves the rest to the card, which these frames have not reached.
                if from_windows || frame.len() > offload::MAX_FRAME {
                    offload::finish(frame, None, |frame| cable.send(frame, None));
                } else {
                    cable.send(frame, None);
                }
            }
            cable.flush();
        }
        Ok(())
    }

    fn run(&self, adapter: &Adapter, mut card: Arc<Card>, cable: &Cable) {
        while let Err(e) = self.listen(&card, cable) {
            eprintln!("[AetherVM] Lost the network card {}: {e}", adapter.name);
            *self.card.lock().unwrap() = None;
            card = loop {
                thread::sleep(RETRY_WAIT);
                if self.disconnected.load(Ordering::SeqCst) {
                    return;
                }
                if let Ok(card) = self.open(adapter) {
                    eprintln!("[AetherVM] The network card {} is back", adapter.name);
                    break card;
                }
            };
        }
    }
}

impl Network for Bridge {
    fn receive(&self, mut frame: Vec<u8>) {
        if !(ETHERNET_HEADER..=offload::MAX_FRAME).contains(&frame.len()) {
            return;
        }
        let Some(card) = self.card() else { return };
        let mut translation = self.translation.lock().unwrap();
        if !translation.is_wifi {
            drop(translation);
            card.windows.send(&frame);
            return;
        }
        if be16(&frame, 12) == ETHERTYPE_IPV6 {
            return;
        }
        if translation.learn(&frame) {
            if let Err(e) = card.network.set_filter(&translation.filter()) {
                eprintln!("[AetherVM] Bridged network: {e}");
            }
        }
        if frame[0] & 1 != 0 {
            let mut disguised = frame.clone();
            translation.disguise(&mut disguised);
            card.network.send(&disguised);
        } else if frame[..6] != translation.card {
            translation.disguise(&mut frame);
            card.network.send(&frame);
            return;
        }
        // Windows knows the guest by its own address.
        frame[..6].copy_from_slice(&translation.card);
        card.windows.send(&frame);
    }

    fn disconnect(&self) {
        self.disconnected.store(true, Ordering::SeqCst);
    }

    fn finishes_frames(&self) -> bool {
        false
    }
}

/// Whether the driver for bridged networks is installed.
pub fn is_available() -> bool {
    pcap::is_installed()
}

/// The network cards that can be bridged, the one Windows prefers first.
pub fn adapters() -> Vec<String> {
    sys::adapters().into_iter().map(|adapter| adapter.name).collect()
}

/// Connects `cable` to the network of a card, or of the one Windows uses for the internet.
pub fn start(
    cable: Arc<Cable>,
    guest: Mac,
    adapter: Option<&str>,
) -> io::Result<Arc<dyn Network>> {
    if !is_available() {
        let text = "a bridged network needs Npcap, which is free from npcap.com";
        return Err(io::Error::other(text));
    }
    let adapter = match adapter {
        Some(name) => sys::adapters().into_iter().find(|adapter| adapter.name == name),
        None => sys::adapters().into_iter().find(|adapter| adapter.has_gateway),
    };
    let adapter = adapter.ok_or_else(|| {
        io::Error::other("the network card for the bridge is missing or not connected")
    })?;
    let translation = Translation {
        guest,
        card: adapter.mac,
        is_wifi: adapter.is_wifi,
        windows: adapter.addresses.clone(),
        addresses: Vec::new(),
    };
    let bridge = Arc::new(Bridge {
        translation: Mutex::new(translation),
        card: Mutex::new(None),
        disconnected: AtomicBool::new(false),
    });
    let card = bridge.open(&adapter)?;
    let address = guest.map(|byte| format!("{byte:02X}")).join("-");
    eprintln!("[AetherVM] Bridged to {} as {address}", adapter.name);
    let listener = Arc::clone(&bridge);
    thread::Builder::new()
        .name("bridge".into())
        .spawn(move || listener.run(&adapter, card, &cable))?;
    Ok(bridge)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::packet::Route;

    const GUEST: Mac = [2, 1, 1, 1, 1, 1];
    const CARD: Mac = [0x10, 2, 2, 2, 2, 2];
    const OTHER: Mac = [0x20, 3, 3, 3, 3, 3];
    const GUEST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 50);
    const WINDOWS_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 2);
    const OTHER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

    fn wifi() -> Translation {
        Translation {
            guest: GUEST,
            card: CARD,
            is_wifi: true,
            windows: vec![WINDOWS_IP],
            addresses: Vec::new(),
        }
    }

    fn udp(from: (Mac, Ipv4Addr), to: (Mac, Ipv4Addr), ports: (u16, u16), data: &[u8]) -> Vec<u8> {
        let route =
            Route { source_mac: from.0, destination_mac: to.0, source: from.1, destination: to.1 };
        route.udp(ports, data, 1).remove(0)
    }

    fn arp(from: (Mac, Ipv4Addr), to: (Mac, Ipv4Addr)) -> Vec<u8> {
        let mut frame = [&to.0[..], &from.0, &[8, 6, 0, 1, 8, 0, 6, 4, 0, 2]].concat();
        frame.extend([&from.0[..], &from.1.octets(), &to.0, &to.1.octets()].concat());
        frame
    }

    #[test]
    fn wifi_hides_the_guest_behind_the_card() {
        let mut wifi = wifi();
        let mut sent = arp((GUEST, GUEST_IP), (OTHER, OTHER_IP));
        assert!(wifi.learn(&sent));
        assert!(!wifi.learn(&sent));
        wifi.disguise(&mut sent);
        assert_eq!(sent, arp((CARD, GUEST_IP), (OTHER, OTHER_IP)));

        let mut answer = arp((OTHER, OTHER_IP), (CARD, GUEST_IP));
        assert!(wifi.accept(&mut answer));
        assert_eq!(answer, arp((OTHER, OTHER_IP), (GUEST, GUEST_IP)));
        let mut data = udp((OTHER, OTHER_IP), (CARD, GUEST_IP), (5, 6), b"hi");
        assert!(wifi.accept(&mut data));
        assert_eq!(data[..6], GUEST);
        assert!(wifi.filter().contains("or dst host 192.168.1.50"));
    }

    #[test]
    fn the_guest_gets_nothing_that_is_for_windows() {
        let mut wifi = wifi();
        assert!(!wifi.learn(&arp((GUEST, WINDOWS_IP), (OTHER, OTHER_IP))));
        assert!(!wifi.learn(&arp((GUEST, Ipv4Addr::UNSPECIFIED), (OTHER, OTHER_IP))));
        assert!(!wifi.accept(&mut udp((OTHER, OTHER_IP), (CARD, WINDOWS_IP), (5, 6), b"hi")));
        assert!(!wifi.accept(&mut arp((OTHER, OTHER_IP), (CARD, WINDOWS_IP))));
        // Nor its own frames
        assert!(!wifi.accept(&mut arp((GUEST, GUEST_IP), ([0xFF; 6], OTHER_IP))));
        assert!(wifi.accept(&mut arp((OTHER, OTHER_IP), ([0xFF; 6], WINDOWS_IP))));
        assert!(!wifi.accept(&mut vec![0; 13]));
    }

    #[test]
    fn priority_tags_are_removed() {
        let mut wifi = wifi();
        wifi.learn(&arp((GUEST, GUEST_IP), (OTHER, OTHER_IP)));
        let mut answer = arp((OTHER, OTHER_IP), (CARD, GUEST_IP));
        answer.splice(12..12, [0x81, 0, 0xE0, 0]);
        assert!(wifi.accept(&mut answer.clone()));
        let wired = Translation { is_wifi: false, ..wifi };
        answer[..6].copy_from_slice(&GUEST);
        assert!(wired.accept(&mut answer));
        assert_eq!(be16(&answer, 12), ETHERTYPE_ARP);
        // Real virtual networks are the guest's business.
        answer.splice(12..12, [0x81, 0, 0xE0, 5]);
        assert!(wired.accept(&mut answer));
        assert_eq!(be16(&answer, 12), ETHERTYPE_TAG);
    }

    #[test]
    fn dhcp_answers_find_the_guest() {
        let wifi = wifi();
        let mut message = vec![0u8; DHCP_SIZE + 10];
        message[28..34].copy_from_slice(&GUEST);
        let nobody = Ipv4Addr::UNSPECIFIED;
        let everyone = ([0xFF; 6], Ipv4Addr::BROADCAST);
        let mut request = udp((GUEST, nobody), everyone, (68, 67), &message);
        wifi.disguise(&mut request);
        let start = ETHERNET_HEADER + IP_HEADER + 8;
        assert_eq!(request[start + 10], 0x80);
        assert_eq!(request[start - 2..start], [0, 0]);
        assert_eq!(request[start + 28..start + 34], GUEST);

        let mut offer = udp((OTHER, OTHER_IP), (CARD, GUEST_IP), (67, 68), &message);
        assert!(wifi.accept(&mut offer));
        message[28..34].copy_from_slice(&CARD);
        let mut for_windows = udp((OTHER, OTHER_IP), (CARD, GUEST_IP), (67, 68), &message);
        assert!(!wifi.accept(&mut for_windows));
    }

    #[test]
    fn a_cable_needs_no_disguise() {
        let wired = Translation { is_wifi: false, ..wifi() };
        assert!(wired.accept(&mut arp((OTHER, OTHER_IP), (GUEST, GUEST_IP))));
        assert!(!wired.accept(&mut arp((OTHER, OTHER_IP), (CARD, GUEST_IP))));
    }
}
