use super::virtio_pci::VirtioDevice;
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use crate::wake::Waker;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

const RECEIVE_QUEUE: usize = 0;
/// Input beyond this is refused until the guest catches up.
const MAX_PENDING_INPUT: usize = 64 * 1024;

type Pending = Arc<Mutex<VecDeque<u8>>>;

/// Sends bytes to a guest console. Each write is delivered whole or refused.
pub struct ConsoleInput {
    pending: Pending,
    waker: Waker,
}

impl Write for ConsoleInput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut pending = self.pending.lock().unwrap();
        if pending.len() + bytes.len() > MAX_PENDING_INPUT {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "guest is not reading"));
        }
        pending.extend(bytes);
        drop(pending);
        self.waker.wake();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Virtio console with a single port (`/dev/hvcN` in the guest).
pub struct VirtioConsole {
    output: Box<dyn Write + Send>,
    pending: Pending,
}

impl VirtioConsole {
    pub fn new(output: Box<dyn Write + Send>, waker: Waker) -> (Self, ConsoleInput) {
        let pending = Pending::default();
        let input = ConsoleInput { pending: Arc::clone(&pending), waker };
        (Self { output, pending }, input)
    }
}

impl VirtioDevice for VirtioConsole {
    fn device_type(&self) -> u16 {
        3
    }

    fn pci_class(&self) -> u32 {
        0x07_8000 // Communication controller
    }

    fn features(&self) -> u64 {
        0
    }

    fn config(&self) -> &[u8] {
        &[] // Every field depends on a feature that is not offered
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn ready(&self, queue: usize) -> bool {
        queue != RECEIVE_QUEUE || !self.pending.lock().unwrap().is_empty()
    }

    fn process(
        &mut self,
        queue: usize,
        mem: &GuestMemory,
        _head: u16,
        chain: &[Descriptor],
    ) -> Option<u32> {
        if queue == RECEIVE_QUEUE {
            let mut pending = self.pending.lock().unwrap();
            let mut written = 0;
            for desc in chain.iter().filter(|d| d.device_writable()) {
                let count = pending.len().min(desc.len as usize);
                let bytes: Vec<u8> = pending.drain(..count).collect();
                mem.write_bytes(desc.addr as usize, &bytes);
                written += count as u32;
            }
            return Some(written);
        }
        for desc in chain.iter().filter(|d| !d.device_writable()) {
            let mut bytes = vec![0u8; desc.len as usize];
            mem.read_bytes(desc.addr as usize, &mut bytes);
            if let Err(e) = self.output.write_all(&bytes) {
                eprintln!("[AetherVM] virtio-console output failed: {e}");
            }
        }
        Some(0)
    }
}
