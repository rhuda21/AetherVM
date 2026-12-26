use super::virtio_pci::VirtioDevice;
use super::virtqueue::Descriptor;
use crate::memory::GuestMemory;
use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};

/// Largest amount returned per buffer; drivers simply ask again for more.
const MAX_CHUNK: usize = 4096;

/// Entropy source backed by the Windows random number generator.
pub struct VirtioRng;

impl VirtioDevice for VirtioRng {
    fn device_type(&self) -> u16 {
        4
    }

    fn pci_class(&self) -> u32 {
        0xFF_0000 // No matching class
    }

    fn features(&self) -> u64 {
        0
    }

    fn config(&self) -> &[u8] {
        &[]
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn process(
        &mut self,
        _queue: usize,
        mem: &GuestMemory,
        _head: u16,
        chain: &[Descriptor],
    ) -> Option<u32> {
        let Some(desc) = chain.iter().find(|d| d.device_writable()) else {
            return Some(0);
        };
        let mut bytes = vec![0u8; (desc.len as usize).min(MAX_CHUNK)];
        if unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.is_err() {
            return Some(0);
        }
        mem.write_bytes(desc.addr as usize, &bytes);
        Some(bytes.len() as u32)
    }
}
