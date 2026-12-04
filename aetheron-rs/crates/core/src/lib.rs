//! Shared building blocks for the Aetheron emulator.
//!
//! Everything here is platform independent so that the devices, the boot
//! loader and the disk code can be unit-tested on any OS. Only the `whpx`
//! and `app` crates touch Windows.

pub mod log;
pub mod memory;
pub mod pci;

pub use memory::{GuestMemory, HostRam, VecMemory};
pub use pci::PciDevice;

/// A block storage backend (the composite disk, or an in-memory one in tests).
pub trait BlockBackend: Send {
    fn size_bytes(&self) -> u64;
    /// Reads `buf.len()` bytes at byte `offset`; false if out of range or on I/O error.
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> bool;
    /// Writes at byte `offset`; false if out of range, read-only, or on I/O error.
    fn write(&mut self, offset: u64, buf: &[u8]) -> bool;
    fn flush(&mut self) -> bool;
}

/// Maps host memory straight into guest physical space (device memory the
/// guest accesses directly, e.g. GPU host-visible blobs).
pub trait GuestMapper: Send + Sync {
    /// Maps `size` bytes at `host` to guest address `gpa`. `host`, `gpa` and
    /// `size` must be 4 KiB aligned and `host` must stay valid until unmapped.
    fn map(&self, host: *mut u8, gpa: u64, size: u64, writable: bool) -> bool;
    fn unmap(&self, gpa: u64, size: u64);
}

/// A device that answers I/O-port accesses (`in`/`out` instructions).
pub trait PortDevice: Send {
    /// `size` is 1, 2 or 4 bytes.
    fn port_read(&mut self, port: u16, size: u8) -> u32;
    fn port_write(&mut self, port: u16, size: u8, value: u32);
}

/// A device that answers memory-mapped accesses within its own region;
/// `offset` is relative to the region base.
pub trait MmioDevice: Send {
    fn mmio_read(&mut self, offset: u64, size: u8) -> u64;
    fn mmio_write(&mut self, offset: u64, size: u8, value: u64);
}

/// Something interrupts can be raised on (the IOAPIC, or a PCI INTx line).
pub trait IrqSink: Send + Sync {
    /// Sets the level of global system interrupt `gsi`.
    fn set_irq_level(&self, gsi: u32, level: bool);

    /// An edge: raise, then lower.
    fn pulse_irq(&self, gsi: u32) {
        self.set_irq_level(gsi, true);
        self.set_irq_level(gsi, false);
    }
}

/// An interrupt message as delivered from the IOAPIC to the local APIC(s).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApicMessage {
    pub vector: u8,
    /// 0 fixed, 1 lowest priority, 2 SMI, 4 NMI, 5 INIT, 7 ExtINT.
    pub delivery_mode: u8,
    pub logical_dest: bool,
    pub level_triggered: bool,
    pub destination: u8,
}

/// Receives interrupt messages from the IOAPIC (the hypervisor's local APIC).
pub trait ApicSink: Send + Sync {
    fn deliver(&self, m: ApicMessage);
}

/// Little-endian helpers used by the virtio and boot code.
pub mod le {
    #[inline]
    pub fn u16_at(b: &[u8], off: usize) -> u16 {
        b.get(off..off + 2)
            .map(|s| u16::from_le_bytes([s[0], s[1]]))
            .unwrap_or(0)
    }
    #[inline]
    pub fn u32_at(b: &[u8], off: usize) -> u32 {
        b.get(off..off + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .unwrap_or(0)
    }
    #[inline]
    pub fn u64_at(b: &[u8], off: usize) -> u64 {
        b.get(off..off + 8)
            .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
            .unwrap_or(0)
    }
    #[inline]
    pub fn put_u16(b: &mut [u8], off: usize, v: u16) {
        b[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    #[inline]
    pub fn put_u32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    #[inline]
    pub fn put_u64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
}
