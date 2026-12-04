//! Guest physical memory.
//!
//! Layout (same as a classic PC): low RAM from 0 up to at most 3 GiB, a
//! MMIO hole from 3 GiB to 4 GiB (PCI BARs, IOAPIC, LAPIC), and the rest of
//! the RAM from 4 GiB upwards.

pub const LOW_RAM_LIMIT: u64 = 3 << 30;
pub const HIGH_RAM_BASE: u64 = 4 << 30;

/// A guest-visible RAM region backed by host memory. Devices access it
/// through `GuestMemory` only; the hypervisor maps the raw pages.
pub trait GuestMemory: Send + Sync {
    /// Copies guest bytes at `gpa` into `buf`; false if any byte is outside RAM.
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool;
    /// Copies `buf` to guest address `gpa`; false if any byte is outside RAM.
    fn write(&self, gpa: u64, buf: &[u8]) -> bool;
    /// Host pointer to `len` bytes of guest RAM at `gpa` (for host components
    /// that read and write guest pages directly); `None` if not one RAM region.
    fn host_ptr(&self, _gpa: u64, _len: usize) -> Option<*mut u8> {
        None
    }

    fn read_u16(&self, gpa: u64) -> Option<u16> {
        let mut b = [0u8; 2];
        self.read(gpa, &mut b).then(|| u16::from_le_bytes(b))
    }
    fn read_u32(&self, gpa: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read(gpa, &mut b).then(|| u32::from_le_bytes(b))
    }
    fn read_u64(&self, gpa: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read(gpa, &mut b).then(|| u64::from_le_bytes(b))
    }
    fn write_u16(&self, gpa: u64, v: u16) -> bool {
        self.write(gpa, &v.to_le_bytes())
    }
    fn write_u32(&self, gpa: u64, v: u32) -> bool {
        self.write(gpa, &v.to_le_bytes())
    }
    fn write_u64(&self, gpa: u64, v: u64) -> bool {
        self.write(gpa, &v.to_le_bytes())
    }
}

/// Host-allocated guest RAM: a low region and an optional high region.
///
/// The pages are shared with the hypervisor (the guest's vCPUs write to them
/// at any time) and with device threads, exactly like memory shared between
/// a CPU and a DMA engine. Accesses are plain byte copies through raw
/// pointers; the allocation is page-aligned and zero-filled by the OS.
pub struct HostRam {
    low: Region,
    high: Region,
}

struct Region {
    ptr: *mut u8,
    len: usize,
}

// The region is only ever accessed through byte copies; sharing it between
// threads is the whole point.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Region {
    fn new(len: usize) -> Option<Region> {
        if len == 0 {
            return Some(Region { ptr: std::ptr::NonNull::<u8>::dangling().as_ptr(), len: 0 });
        }
        let layout = std::alloc::Layout::from_size_align(len, 4096).ok()?;
        // SAFETY: layout has a non-zero size.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return None;
        }
        Some(Region { ptr, len })
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        if self.len != 0 {
            // SAFETY: allocated in `new` with this layout.
            unsafe { std::alloc::dealloc(self.ptr, std::alloc::Layout::from_size_align(self.len, 4096).unwrap()) };
        }
    }
}

impl HostRam {
    /// Allocates `total_bytes` of RAM, zeroed, split into the low and high regions.
    pub fn new(total_bytes: u64) -> Option<HostRam> {
        let total = (total_bytes + 0x1F_FFFF) & !0x1F_FFFF; // 2 MiB granularity
        let low = total.min(LOW_RAM_LIMIT);
        let high = total - low;
        Some(HostRam { low: Region::new(low as usize)?, high: Region::new(high as usize)? })
    }

    pub fn low_size(&self) -> u64 {
        self.low.len as u64
    }
    pub fn high_size(&self) -> u64 {
        self.high.len as u64
    }
    pub fn total_size(&self) -> u64 {
        self.low_size() + self.high_size()
    }

    /// Host pointer of the low region, for mapping into the hypervisor.
    pub fn low_ptr(&self) -> *mut u8 {
        self.low.ptr
    }
    /// Host pointer of the high region (dangling if there is none).
    pub fn high_ptr(&self) -> *mut u8 {
        self.high.ptr
    }

    /// Resolves `gpa` to a host pointer with `len` bytes available.
    fn locate(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let len64 = len as u64;
        if gpa.checked_add(len64)? <= self.low_size() {
            return Some(self.low.ptr.wrapping_add(gpa as usize));
        }
        if gpa >= HIGH_RAM_BASE && (gpa - HIGH_RAM_BASE).checked_add(len64)? <= self.high_size() {
            return Some(self.high.ptr.wrapping_add((gpa - HIGH_RAM_BASE) as usize));
        }
        None
    }

    pub fn fill(&self, gpa: u64, value: u8, len: usize) -> bool {
        match self.locate(gpa, len) {
            // SAFETY: `locate` guarantees `len` bytes inside an allocation.
            Some(p) => unsafe {
                std::ptr::write_bytes(p, value, len);
                true
            },
            None => false,
        }
    }
}

impl GuestMemory for HostRam {
    fn host_ptr(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        self.locate(gpa, len)
    }

    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        match self.locate(gpa, buf.len()) {
            // SAFETY: `locate` guarantees buf.len() bytes inside an allocation; `buf` is host-owned.
            Some(p) => unsafe {
                std::ptr::copy_nonoverlapping(p, buf.as_mut_ptr(), buf.len());
                true
            },
            None => false,
        }
    }

    fn write(&self, gpa: u64, buf: &[u8]) -> bool {
        match self.locate(gpa, buf.len()) {
            // SAFETY: as above.
            Some(p) => unsafe {
                std::ptr::copy_nonoverlapping(buf.as_ptr(), p, buf.len());
                true
            },
            None => false,
        }
    }
}

/// A `Vec`-backed guest memory for tests (single region at 0).
pub struct VecMemory(pub std::sync::Mutex<Vec<u8>>);

impl VecMemory {
    pub fn new(size: usize) -> VecMemory {
        VecMemory(std::sync::Mutex::new(vec![0; size]))
    }
}

impl GuestMemory for VecMemory {
    fn host_ptr(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let mut m = self.0.lock().unwrap();
        let end = (gpa as usize).checked_add(len)?;
        if end > m.len() {
            return None;
        }
        Some(m.as_mut_ptr().wrapping_add(gpa as usize))
    }
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        let m = self.0.lock().unwrap();
        let end = gpa as usize + buf.len();
        if gpa as usize > m.len() || end > m.len() {
            return false;
        }
        buf.copy_from_slice(&m[gpa as usize..end]);
        true
    }
    fn write(&self, gpa: u64, buf: &[u8]) -> bool {
        let mut m = self.0.lock().unwrap();
        let end = gpa as usize + buf.len();
        if gpa as usize > m.len() || end > m.len() {
            return false;
        }
        m[gpa as usize..end].copy_from_slice(buf);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_into_low_and_high() {
        let ram = HostRam::new(4 << 30).unwrap();
        assert_eq!(ram.low_size(), 3 << 30);
        assert_eq!(ram.high_size(), 1 << 30);
        assert!(ram.write(0x1000, &[1, 2, 3, 4]));
        assert_eq!(ram.read_u32(0x1000), Some(0x04030201));
        assert!(ram.write(HIGH_RAM_BASE + 16, &[9]));
        let mut b = [0u8; 1];
        assert!(ram.read(HIGH_RAM_BASE + 16, &mut b));
        assert_eq!(b[0], 9);
        // The hole between 3 and 4 GiB is not RAM.
        assert!(!ram.read(LOW_RAM_LIMIT, &mut b));
        assert!(!ram.write((3 << 30) - 2, &[1, 2, 3]));
        assert!(!ram.read(u64::MAX - 1, &mut b));
    }

    #[test]
    fn small_ram_has_no_high_region() {
        let ram = HostRam::new(512 << 20).unwrap();
        assert_eq!(ram.high_size(), 0);
        assert_eq!(ram.low_size(), 512 << 20);
    }
}
