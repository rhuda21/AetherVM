use std::ptr::NonNull;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use windows::Win32::System::Hypervisor::*;
use windows::Win32::System::Memory::*;

/// RAM beyond this continues at `HIGH_START`, to leave room for the devices in between.
const LOW_SIZE: usize = 3 << 30;
const HIGH_START: usize = 4 << 30;

/// Where old graphics cards are in the first megabyte
pub const OLD_SCREEN: std::ops::Range<u64> = 0xA_0000..0xC_0000;

/// Page-aligned memory of the host, which a guest can see too.
pub struct HostMemory {
    ptr: NonNull<u8>,
    size: usize,
}

// Like the guest's RAM, it is only accessed by copying.
unsafe impl Send for HostMemory {}

impl HostMemory {
    pub fn new(size: usize) -> windows::core::Result<Self> {
        let start = unsafe { VirtualAlloc(None, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let ptr = NonNull::new(start.cast()).ok_or_else(windows::core::Error::from_win32)?;
        Ok(Self { ptr, size })
    }

    pub fn read(&self, offset: usize, buf: &mut [u8]) {
        assert!(offset + buf.len() <= self.size);
        let source = unsafe { self.ptr.as_ptr().add(offset) };
        unsafe { std::ptr::copy_nonoverlapping(source, buf.as_mut_ptr(), buf.len()) };
    }

    pub fn write(&self, offset: usize, data: &[u8]) {
        assert!(offset + data.len() <= self.size);
        let target = unsafe { self.ptr.as_ptr().add(offset) };
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len()) };
    }

    /// A 32-bit number that both sides use at the same time, by its position among those.
    pub fn number(&self, index: usize) -> &AtomicU32 {
        assert!((index + 1) * 4 <= self.size);
        unsafe { AtomicU32::from_ptr(self.ptr.as_ptr().cast::<u32>().add(index)) }
    }
}

impl Drop for HostMemory {
    fn drop(&mut self) {
        let _ = unsafe { VirtualFree(self.ptr.as_ptr().cast(), 0, MEM_RELEASE) };
    }
}

/// Puts memory into a guest's address space.
pub struct Mapper(WHV_PARTITION_HANDLE);

unsafe impl Send for Mapper {}

impl Mapper {
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self(WHV_PARTITION_HANDLE::default())
    }

    /// The memory must stay until `unmap`.
    pub fn map(&self, gpa: u64, memory: &HostMemory) -> windows::core::Result<()> {
        let access = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite;
        let address = memory.ptr.as_ptr().cast();
        unsafe { WHvMapGpaRange(self.0, address, gpa, memory.size as u64, access) }
    }

    /// The same, but the guest can only read and run it.
    pub fn map_rom(&self, gpa: u64, memory: &HostMemory) -> windows::core::Result<()> {
        let access = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagExecute;
        let address = memory.ptr.as_ptr().cast();
        unsafe { WHvMapGpaRange(self.0, address, gpa, memory.size as u64, access) }
    }

    pub fn unmap(&self, gpa: u64, size: u64) {
        if let Err(e) = unsafe { WHvUnmapGpaRange(self.0, gpa, size) } {
            eprintln!("[AetherVM] Cannot unmap host memory at {gpa:#x}: {e}");
        }
    }
}

/// The guest's RAM. It has the same layout in the host's address space as in the guest's.
pub struct GuestMemory {
    partition: WHV_PARTITION_HANDLE,
    ptr: NonNull<u8>,
    low_size: usize,
    high_size: usize,
    /// Whether `OLD_SCREEN` belongs to a graphics card
    has_old_screen: bool,
}

// The guest changes this memory behind Rust's back anyway, so access is only ever by copying
// through raw pointers, never by reference.
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    pub fn new(partition: WHV_PARTITION_HANDLE, size: usize) -> windows::core::Result<Self> {
        let low_size = size.min(LOW_SIZE);
        let high_size = size - low_size;
        let span = if high_size > 0 { HIGH_START + high_size } else { low_size };
        let start = unsafe { VirtualAlloc(None, span, MEM_RESERVE, PAGE_READWRITE) };
        let ptr = NonNull::new(start.cast()).ok_or_else(windows::core::Error::from_win32)?;
        let memory = Self { partition, ptr, low_size, high_size, has_old_screen: false };
        let access =
            WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute;
        for (gpa, size) in memory.regions() {
            unsafe {
                let part = start.add(gpa as usize);
                if VirtualAlloc(Some(part), size as usize, MEM_COMMIT, PAGE_READWRITE).is_null() {
                    return Err(windows::core::Error::from_win32());
                }
                WHvMapGpaRange(partition, part, gpa, size, access)?;
            }
        }
        Ok(memory)
    }

    /// Memory that no VM can see.
    #[cfg(test)]
    pub fn for_tests(size: usize) -> Self {
        let start = unsafe { VirtualAlloc(None, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let ptr = NonNull::new(start.cast()).unwrap();
        Self { partition: WHV_PARTITION_HANDLE::default(), ptr, low_size: size, high_size: 0, has_old_screen: false }
    }

    pub fn mapper(&self) -> Mapper {
        Mapper(self.partition)
    }

    /// The start and size of each part of RAM.
    pub fn regions(&self) -> impl Iterator<Item = (u64, u64)> + use<> {
        [(0, self.low_size as u64), (HIGH_START as u64, self.high_size as u64)]
            .into_iter()
            .filter(|&(_, size)| size > 0)
    }

    /// Takes the RAM away from where an old graphics card is.
    pub fn make_room_for_old_screen(&mut self) -> windows::core::Result<()> {
        let size = OLD_SCREEN.end - OLD_SCREEN.start;
        unsafe { WHvUnmapGpaRange(self.partition, OLD_SCREEN.start, size)? };
        self.has_old_screen = true;
        Ok(())
    }

    /// Returns true if `[gpa, gpa + len)` lies entirely within guest RAM.
    pub fn contains(&self, gpa: u64, len: u64) -> bool {
        gpa.checked_add(len).is_some_and(|end| {
            if self.has_old_screen && gpa < OLD_SCREEN.end && end > OLD_SCREEN.start {
                return false;
            }
            self.regions().any(|(start, size)| start <= gpa && end <= start + size)
        })
    }

    /// The host address of `[gpa, gpa + len)`, if that lies entirely within guest RAM.
    pub fn host_address(&self, gpa: u64, len: u64) -> Option<*mut u8> {
        self.contains(gpa, len).then(|| unsafe { self.ptr.as_ptr().add(gpa as usize) })
    }

    /// Makes page-aligned host memory appear at `gpa`, outside guest RAM.
    ///
    /// # Safety
    /// The memory must stay valid until `unmap_host_memory`.
    pub unsafe fn map_host_memory(
        &self,
        gpa: u64,
        address: *mut std::ffi::c_void,
        size: u64,
    ) -> windows::core::Result<()> {
        let access = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite;
        WHvMapGpaRange(self.partition, address, gpa, size, access)
    }

    /// Like `map_host_memory`, but the guest can only read and run it. Its writes go to `Machine`.
    ///
    /// # Safety
    /// The memory must stay valid until `unmap_host_memory`.
    pub unsafe fn map_rom(
        &self,
        gpa: u64,
        address: *mut std::ffi::c_void,
        size: u64,
    ) -> windows::core::Result<()> {
        let access = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagExecute;
        WHvMapGpaRange(self.partition, address, gpa, size, access)
    }

    pub fn unmap_host_memory(&self, gpa: u64, size: u64) {
        if let Err(e) = unsafe { WHvUnmapGpaRange(self.partition, gpa, size) } {
            eprintln!("[AetherVM] Cannot unmap host memory at {gpa:#x}: {e}");
        }
    }

    pub fn write_bytes(&self, gpa: usize, data: &[u8]) {
        assert!(
            self.contains(gpa as u64, data.len() as u64),
            "Guest memory write out of bounds: GPA 0x{:X} + {}",
            gpa,
            data.len()
        );
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.as_ptr().add(gpa), data.len());
        }
    }

    pub fn read_bytes(&self, gpa: usize, buf: &mut [u8]) {
        assert!(
            self.contains(gpa as u64, buf.len() as u64),
            "Guest memory read out of bounds: GPA 0x{:X} + {}",
            gpa,
            buf.len()
        );
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr.as_ptr().add(gpa), buf.as_mut_ptr(), buf.len());
        }
    }

    pub fn write_u16(&self, gpa: usize, val: u16) {
        self.write_bytes(gpa, &val.to_le_bytes());
    }

    pub fn write_u32(&self, gpa: usize, val: u32) {
        self.write_bytes(gpa, &val.to_le_bytes());
    }

    pub fn write_u64(&self, gpa: usize, val: u64) {
        self.write_bytes(gpa, &val.to_le_bytes());
    }

    pub fn read_u16(&self, gpa: usize) -> u16 {
        let mut buf = [0u8; 2];
        self.read_bytes(gpa, &mut buf);
        u16::from_le_bytes(buf)
    }

    /// Reads a 2-byte aligned value; later reads see at least what the writer wrote before it.
    pub fn load_u16(&self, gpa: usize) -> u16 {
        u16::from_le(self.atomic_u16(gpa).load(Ordering::Acquire))
    }

    /// Writes a 2-byte aligned value after everything written before it.
    pub fn store_u16(&self, gpa: usize, val: u16) {
        self.atomic_u16(gpa).store(val.to_le(), Ordering::Release);
    }

    fn atomic_u16(&self, gpa: usize) -> &AtomicU16 {
        assert!(gpa % 2 == 0 && self.contains(gpa as u64, 2), "Bad atomic access: 0x{gpa:X}");
        unsafe { AtomicU16::from_ptr(self.ptr.as_ptr().add(gpa).cast()) }
    }

    pub fn read_u32(&self, gpa: usize) -> u32 {
        let mut buf = [0u8; 4];
        self.read_bytes(gpa, &mut buf);
        u32::from_le_bytes(buf)
    }

    pub fn read_u64(&self, gpa: usize) -> Option<u64> {
        if !self.contains(gpa as u64, 8) {
            return None;
        }
        let mut buf = [0u8; 8];
        self.read_bytes(gpa, &mut buf);
        Some(u64::from_le_bytes(buf))
    }

    /// Translates a 64-bit guest virtual address (GVA) via 4-level paging (CR3) to GPA.
    pub fn gva_to_gpa(&self, cr3: u64, gva: u64) -> Option<usize> {
        let addr_mask = 0x000F_FFFF_FFFF_F000u64;
        let pml4_idx = ((gva >> 39) & 0x1FF) as usize;
        let pdpt_idx = ((gva >> 30) & 0x1FF) as usize;
        let pd_idx = ((gva >> 21) & 0x1FF) as usize;
        let pt_idx = ((gva >> 12) & 0x1FF) as usize;
        let page_off = (gva & 0xFFF) as usize;

        let pml4e = self.read_u64(((cr3 & addr_mask) as usize) + pml4_idx * 8)?;
        if (pml4e & 1) == 0 {
            return None;
        }

        let pdpte = self.read_u64(((pml4e & addr_mask) as usize) + pdpt_idx * 8)?;
        if (pdpte & 1) == 0 {
            return None;
        }
        if (pdpte & (1 << 7)) != 0 {
            let base = (pdpte & 0x000F_FFFF_C000_0000) as usize;
            return Some(base + ((gva & 0x3FFF_FFFF) as usize));
        }

        let pde = self.read_u64(((pdpte & addr_mask) as usize) + pd_idx * 8)?;
        if (pde & 1) == 0 {
            return None;
        }
        if (pde & (1 << 7)) != 0 {
            let base = (pde & 0x000F_FFFF_FFE0_0000) as usize;
            return Some(base + ((gva & 0x1F_FFFF) as usize));
        }

        let pte = self.read_u64(((pde & addr_mask) as usize) + pt_idx * 8)?;
        if (pte & 1) == 0 {
            return None;
        }
        Some(((pte & addr_mask) as usize) + page_off)
    }

    /// Reads up to `buf.len()` bytes starting at guest virtual address `gva`.
    pub fn read_virtual(&self, cr3: u64, gva: u64, buf: &mut [u8]) -> usize {
        let mut read_count = 0;
        for (i, byte) in buf.iter_mut().enumerate() {
            if let Some(gpa) = self.gva_to_gpa(cr3, gva + i as u64) {
                if self.contains(gpa as u64, 1) {
                    let mut single = [0u8; 1];
                    self.read_bytes(gpa, &mut single);
                    *byte = single[0];
                    read_count += 1;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        read_count
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        unsafe {
            if self.has_old_screen {
                let end = self.low_size as u64 - OLD_SCREEN.end;
                let _ = WHvUnmapGpaRange(self.partition, 0, OLD_SCREEN.start);
                let _ = WHvUnmapGpaRange(self.partition, OLD_SCREEN.end, end);
            }
            for (gpa, size) in self.regions() {
                let _ = WHvUnmapGpaRange(self.partition, gpa, size);
            }
            let _ = VirtualFree(self.ptr.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}