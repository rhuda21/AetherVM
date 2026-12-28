use super::virtio_pci::VirtioDevice;
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use crate::wake::Waker;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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

/// Sends frames to the guest's network card.
pub struct Cable {
    frames: Mutex<VecDeque<([u8; HEADER_SIZE], Vec<u8>)>>,
    long_segments: AtomicBool,
    waker: Waker,
}

impl Cable {
    pub fn new(waker: Waker) -> Arc<Self> {
        Arc::new(Self {
            frames: Mutex::default(),
            long_segments: AtomicBool::new(false),
            waker,
        })
    }

    /// Whether the guest accepts a `LongSegment`.
    pub fn takes_long_segments(&self) -> bool {
        self.long_segments.load(Ordering::Relaxed)
    }

    /// Queues an Ethernet frame. `flush` has to follow.
    pub fn send(&self, frame: Vec<u8>, long: Option<LongSegment>) {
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
    network: Option<Arc<dyn Network>>,
    /// MAC address and link status
    config: [u8; 8],
}

impl VirtioNet {
    /// Without a `network`, the card's cable is unplugged.
    pub fn new(mac: [u8; 6], cable: Arc<Cable>, network: Option<Arc<dyn Network>>) -> Self {
        let mut config = [0u8; 8];
        config[..6].copy_from_slice(&mac);
        config[6] = if network.is_some() { STATUS_LINK_UP } else { 0 };
        Self { cable, network, config }
    }

    fn transmit(&self, mem: &GuestMemory, chain: &[Descriptor]) {
        let size: usize = chain.iter().map(|d| d.len as usize).sum();
        let Some(network) = &self.network else { return };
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
        // Checksums are not verified here, and long segments need no cutting up.
        frame.drain(..HEADER_SIZE);
        network.receive(frame);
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

impl Drop for VirtioNet {
    fn drop(&mut self) {
        if let Some(network) = &self.network {
            network.disconnect();
        }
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
        let always = F_MAC | F_STATUS;
        if self.network.as_ref().is_some_and(|network| !network.finishes_frames()) {
            return always;
        }
        always | F_CSUM | F_GUEST_CSUM | F_GUEST_TSO4 | F_HOST_TSO4
    }

    fn accept_features(&mut self, features: u64) {
        let long = F_GUEST_CSUM | F_GUEST_TSO4;
        self.cable.long_segments.store(features & long == long, Ordering::Relaxed);
    }

    fn config(&self) -> &[u8] {
        &self.config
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
