use super::virtio_pci::VirtioDevice;
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use crate::network::{checksum, offload};
use crate::wake::Waker;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const RECEIVE_QUEUE: usize = 0;

const F_CSUM: u64 = 1 << 0;
const F_GUEST_CSUM: u64 = 1 << 1;
const F_MAC: u64 = 1 << 5;
const F_GUEST_TSO4: u64 = 1 << 7;
const F_HOST_TSO4: u64 = 1 << 11;
const F_STATUS: u64 = 1 << 16;

const STATUS_LINK_UP: u8 = 1;

/// Precedes every frame in both directions.
const HEADER_SIZE: usize = 12;
const HEADER_NEEDS_CHECKSUM: u8 = 1;
const HEADER_TCPV4: u8 = 1;

/// How long the cable stays unplugged when it moves to another network. Systems ignore shorter
/// breaks, and would keep an address that is wrong there.
const UNPLUGGED_TIME: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 3000 });

/// An Ethernet header and the largest IP packet.
const MAX_FRAME: usize = 14 + 65535;

/// The far end of the network cable.
pub trait Network: Send + Sync {
    /// Takes an Ethernet frame from the guest. Its TCP and UDP checksums may be unfinished, and
    /// TCP segments can be up to 64 KB long.
    fn receive(&self, frame: Vec<u8>);
    /// The network card is gone.
    fn disconnect(&self);
    /// Whether the guest may leave checksums and the cutting up of TCP segments to `receive`.
    fn finishes_frames(&self) -> bool {
        true
    }
}

/// Tells the guest's driver how to cut up a long TCP segment. The frame must carry IPv4 and TCP
/// headers without options, and only the pseudo header's sum as its TCP checksum.
pub struct LongSegment {
    pub mss: u16,
}

/// Connects the guest's network card to a network.
pub struct Cable {
    network: Mutex<Option<Arc<dyn Network>>>,
    /// Counts the changes of the network.
    changes: AtomicU32,
    /// Whether the guest should see an unplugged cable although there is a network
    is_held: AtomicBool,
    frames: Mutex<VecDeque<([u8; HEADER_SIZE], Vec<u8>)>>,
    long_segments: AtomicBool,
    waker: Waker,
}

impl Cable {
    pub fn new(waker: Waker) -> Arc<Self> {
        Arc::new(Self {
            network: Mutex::default(),
            changes: AtomicU32::new(0),
            is_held: AtomicBool::new(false),
            frames: Mutex::default(),
            long_segments: AtomicBool::new(false),
            waker,
        })
    }

    /// The network at the far end, unless the cable is unplugged.
    pub fn network(&self) -> Option<Arc<dyn Network>> {
        if self.is_held.load(Ordering::SeqCst) {
            return None;
        }
        self.network.lock().unwrap().clone()
    }

    pub fn is_plugged(&self) -> bool {
        !self.is_held.load(Ordering::SeqCst) && self.network.lock().unwrap().is_some()
    }

    /// Connects the cable before the guest runs.
    pub fn connect(&self, network: Option<Arc<dyn Network>>) {
        *self.network.lock().unwrap() = network;
    }

    /// Moves the cable to another network, or unplugs it. The guest sees that it was unplugged
    /// for a moment, so that it asks for a new address.
    pub fn reconnect(self: &Arc<Self>, network: Option<Arc<dyn Network>>) {
        self.is_held.store(true, Ordering::SeqCst);
        let change = self.changes.fetch_add(1, Ordering::SeqCst) + 1;
        let old = std::mem::replace(&mut *self.network.lock().unwrap(), network);
        old.into_iter().for_each(|old| old.disconnect());
        self.waker.wake();
        let cable = Arc::clone(self);
        thread::spawn(move || {
            thread::sleep(UNPLUGGED_TIME);
            // Another change starts its own break.
            if cable.changes.load(Ordering::SeqCst) == change {
                cable.frames.lock().unwrap().clear();
                cable.is_held.store(false, Ordering::SeqCst);
                cable.waker.wake();
            }
        });
    }

    /// The network card is gone.
    pub fn disconnect(&self) {
        let network = self.network.lock().unwrap().take();
        network.into_iter().for_each(|network| network.disconnect());
    }

    /// Whether the guest accepts a `LongSegment`.
    pub fn takes_long_segments(&self) -> bool {
        self.long_segments.load(Ordering::Relaxed)
    }

    /// Queues an Ethernet frame. `flush` has to follow.
    pub fn send(&self, frame: Vec<u8>, long: Option<LongSegment>) {
        if self.is_held.load(Ordering::SeqCst) {
            return;
        }
        let mut header = [0u8; HEADER_SIZE];
        if let Some(LongSegment { mss }) = long {
            header[0] = HEADER_NEEDS_CHECKSUM;
            header[1] = HEADER_TCPV4;
            header[2..4].copy_from_slice(&54u16.to_le_bytes()); // All headers
            header[4..6].copy_from_slice(&mss.to_le_bytes());
            header[6..8].copy_from_slice(&34u16.to_le_bytes()); // Where the TCP header starts
            header[8..10].copy_from_slice(&16u16.to_le_bytes()); // Its checksum field
        }
        header[10] = 1; // Number of buffers
        self.frames.lock().unwrap().push_back((header, frame));
    }

    /// Lets the guest know about queued frames.
    pub fn flush(&self) {
        if self.backlog() > 0 {
            self.waker.wake();
        }
    }

    /// How many frames the guest has yet to take.
    pub fn backlog(&self) -> usize {
        self.frames.lock().unwrap().len()
    }

    /// Takes the next frame for a card that does not know the long segments.
    pub fn take(&self) -> Option<Vec<u8>> {
        self.frames.lock().unwrap().pop_front().map(|(_, frame)| frame)
    }
}

/// virtio-net device: an Ethernet card.
pub struct VirtioNet {
    cable: Arc<Cable>,
    /// Must stay the same, whatever the cable is connected to later
    features: u64,
    /// MAC address and link status
    config: [u8; 8],
}

impl VirtioNet {
    pub fn new(mac: [u8; 6], cable: Arc<Cable>) -> Self {
        let mut config = [0u8; 8];
        config[..6].copy_from_slice(&mac);
        config[6] = if cable.is_plugged() { STATUS_LINK_UP } else { 0 };
        let mut features = F_MAC | F_STATUS;
        if cable.network().is_none_or(|network| network.finishes_frames()) {
            features |= F_CSUM | F_GUEST_CSUM | F_GUEST_TSO4 | F_HOST_TSO4;
        }
        Self { cable, features, config }
    }

    fn transmit(&self, mem: &GuestMemory, chain: &[Descriptor]) {
        let size: usize = chain.iter().map(|d| d.len as usize).sum();
        let Some(network) = self.cable.network() else { return };
        if !(HEADER_SIZE..=HEADER_SIZE + MAX_FRAME).contains(&size) {
            return;
        }
        let mut frame = vec![0u8; size];
        let mut rest = &mut frame[..];
        for desc in chain {
            let (part, next) = rest.split_at_mut(desc.len as usize);
            mem.read_bytes(desc.addr as usize, part);
            rest = next;
        }
        let header: [u8; HEADER_SIZE] = frame[..HEADER_SIZE].try_into().unwrap();
        frame.drain(..HEADER_SIZE);
        if network.finishes_frames() {
            network.receive(frame);
        } else {
            finish(&header, frame, |frame| network.receive(frame));
        }
    }

    fn deliver(&self, mem: &GuestMemory, chain: &[Descriptor]) -> u32 {
        let Some((header, frame)) = self.cable.frames.lock().unwrap().pop_front() else {
            return 0;
        };
        let space: usize =
            chain.iter().filter(|d| d.device_writable()).map(|d| d.len as usize).sum();
        if space < header.len() + frame.len() {
            return 0; // The guest drops the empty buffer.
        }
        let mut parts = [&header[..], &frame[..]];
        let mut written = 0;
        for desc in chain.iter().filter(|d| d.device_writable()) {
            let (mut at, mut left) = (desc.addr as usize, desc.len as usize);
            for part in &mut parts {
                let count = part.len().min(left);
                mem.write_bytes(at, &part[..count]);
                *part = &part[count..];
                at += count;
                left -= count;
                written += count;
            }
        }
        written as u32
    }
}

/// Does what the driver has left to the card according to a frame's header.
fn finish(header: &[u8; HEADER_SIZE], mut frame: Vec<u8>, mut send: impl FnMut(Vec<u8>)) {
    let number = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
    const KIND: u8 = 0x7F; // Without the bit for congestion
    if header[1] & KIND == HEADER_TCPV4 {
        return offload::finish(frame, Some(number(4) as usize), send);
    }
    if header[0] & HEADER_NEEDS_CHECKSUM != 0 {
        let (start, field) = (number(6) as usize, number(6) as usize + number(8) as usize);
        if field + 2 > frame.len() {
            return;
        }
        // The field has the sum of what is not in the frame.
        let sum = match checksum(&[&frame[start..]]) {
            [0, 0] => [0xFF, 0xFF], // Zero means none for UDP, and the same for TCP.
            sum => sum,
        };
        frame[field..field + 2].copy_from_slice(&sum);
    }
    send(frame);
}

impl Drop for VirtioNet {
    fn drop(&mut self) {
        self.cable.disconnect();
    }
}

impl VirtioDevice for VirtioNet {
    fn device_type(&self) -> u16 {
        1
    }

    fn pci_class(&self) -> u32 {
        0x02_0000 // Ethernet controller
    }

    fn features(&self) -> u64 {
        self.features
    }

    fn accept_features(&mut self, features: u64) {
        let long = F_GUEST_CSUM | F_GUEST_TSO4;
        self.cable.long_segments.store(features & long == long, Ordering::Relaxed);
    }

    fn config(&self) -> &[u8] {
        &self.config
    }

    fn take_config_change(&mut self) -> bool {
        let status = if self.cable.is_plugged() { STATUS_LINK_UP } else { 0 };
        std::mem::replace(&mut self.config[6], status) != status
    }

    fn queue_count(&self) -> usize {
        2 // Receive and transmit
    }

    fn ready(&self, queue: usize) -> bool {
        queue != RECEIVE_QUEUE || self.cable.backlog() > 0
    }

    fn process(
        &mut self,
        queue: usize,
        mem: &GuestMemory,
        _head: u16,
        chain: &[Descriptor],
    ) -> Option<u32> {
        if queue == RECEIVE_QUEUE {
            return Some(self.deliver(mem, chain));
        }
        self.transmit(mem, chain);
        Some(0)
    }

    fn reset(&mut self, _mem: &GuestMemory) {
        self.cable.frames.lock().unwrap().clear();
        self.cable.long_segments.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bridge;

    impl Network for Bridge {
        fn receive(&self, _frame: Vec<u8>) {}
        fn disconnect(&self) {}
        fn finishes_frames(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_card_sees_that_its_cable_moves() {
        let cable = Cable::new(Waker::new(&Arc::default(), 0));
        let mut card = VirtioNet::new([2; 6], Arc::clone(&cable));
        assert_eq!((card.config[6], card.take_config_change()), (0, false));
        let features = card.features();
        cable.connect(Some(Arc::new(Bridge)));
        assert!(card.take_config_change() && card.config[6] == STATUS_LINK_UP);
        cable.reconnect(Some(Arc::new(Bridge)));
        cable.send(vec![0; 60], None); // From the old network
        assert!(card.take_config_change() && cable.network().is_none());
        assert_eq!((card.config[6], cable.backlog()), (0, 0));
        thread::sleep(UNPLUGGED_TIME + Duration::from_millis(500));
        assert!(card.take_config_change() && cable.network().is_some());
        assert_eq!(card.features(), features);
    }

    #[test]
    fn checksums_are_finished_for_a_network_that_does_not() {
        let mut header = [0u8; HEADER_SIZE];
        header[0] = HEADER_NEEDS_CHECKSUM;
        header[6] = 34;
        header[8] = 6;
        let mut frame = vec![3u8; 60];
        frame[40..42].copy_from_slice(&[0x12, 0x34]);
        let mut sent = Vec::new();
        finish(&header, frame.clone(), |frame| sent.push(frame));
        assert_eq!(sent.len(), 1);
        // The data, its checksum and what the field had add up to nothing.
        assert_eq!(checksum(&[&sent[0][34..], &[0x12, 0x34]]), [0, 0]);
        header[8] = 60; // Outside the frame
        finish(&header, frame, |_| panic!());
    }
}
