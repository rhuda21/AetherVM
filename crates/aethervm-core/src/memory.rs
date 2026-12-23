use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;
use windows::Win32::System::Hypervisor::*;

pub struct GuestMemory {
    partition: WHV_PARTITION_HANDLE,
    ptr: NonNull<u8>,
    size: usize,
}

impl GuestMemory {
    pub fn new(partition: WHV_PARTITION_HANDLE, size: usize) -> windows::core::Result<Self> {
        let layout = Layout::from_size_align(size, 0x1000).expect("Invalid memory layout");
        let raw_ptr = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw_ptr).expect("Failed to allocate host RAM for guest");

        unsafe {
            WHvMapGpaRange(
                partition,
                ptr.as_ptr() as *const _,
                0,
                size as u64,
                WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute,
            )?;
        }

        Ok(Self {
            partition,
            ptr,
            size,
        })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn write_bytes(&self, gpa: usize, data: &[u8]) {
        assert!(
            gpa + data.len() <= self.size,
            "Guest memory write out of bounds: GPA 0x{:X} + {} > 0x{:X}",
            gpa,
            data.len(),
            self.size
        );
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.as_ptr().add(gpa), data.len());
        }
    }

    pub fn read_bytes(&self, gpa: usize, buf: &mut [u8]) {
        assert!(
            gpa + buf.len() <= self.size,
            "Guest memory read out of bounds: GPA 0x{:X} + {} > 0x{:X}",
            gpa,
            buf.len(),
            self.size
        );
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr.as_ptr().add(gpa), buf.as_mut_ptr(), buf.len());
        }
    }

    pub fn write_u32(&self, gpa: usize, val: u32) {
        self.write_bytes(gpa, &val.to_le_bytes());
    }

    pub fn write_u64(&self, gpa: usize, val: u64) {
        self.write_bytes(gpa, &val.to_le_bytes());
    }

    pub fn read_u64(&self, gpa: usize) -> Option<u64> {
        if gpa + 8 > self.size {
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
                if gpa < self.size {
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
            let _ = WHvUnmapGpaRange(self.partition, 0, self.size as u64);
            let layout = Layout::from_size_align(self.size, 0x1000).unwrap();
            dealloc(self.ptr.as_ptr(), layout);
        }
    }
}