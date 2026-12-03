//! PCI device model shared by the bus (devices crate) and every PCI device
//! (virtio crate). A device owns its 256-byte configuration space and one
//! memory BAR (BAR0); the bus assigns the BAR address and the interrupt line.

use crate::IrqSink;
use std::sync::Arc;

/// Base of the PCI memory window (the 3-4 GiB hole) and its limit (IOAPIC).
pub const PCI_MMIO_BASE: u64 = 0xC000_0000;
pub const PCI_MMIO_LIMIT: u64 = 0xFEC0_0000;

/// One PCI function at `00:<slot>.0`.
pub trait PciDevice: Send {
    /// Configuration space bytes 0..256 (vendor/device id, class, BAR0, interrupt pin ...).
    fn config(&self) -> &[u8; 256];
    fn config_mut(&mut self) -> &mut [u8; 256];

    /// Size of BAR0 in bytes (a power of two, at least 4 KiB).
    fn bar0_size(&self) -> u32;

    /// Memory access inside BAR0; `offset` is relative to the BAR.
    fn bar_read(&mut self, offset: u64, size: u8) -> u64;
    fn bar_write(&mut self, offset: u64, size: u8, value: u64);

    /// Called once by the bus: the sink to raise INTA# on, and the GSI it is wired to.
    fn set_irq(&mut self, sink: Arc<dyn IrqSink>, gsi: u32);

    /// Config-space write with default handling of the BAR and command registers;
    /// devices that need more override this and call `default_config_write`.
    fn config_write(&mut self, offset: u16, size: u8, value: u32) {
        let bar0 = self.bar0_size();
        default_config_write(self.config_mut(), bar0, offset, size, value);
    }

    fn config_read(&self, offset: u16, size: u8) -> u32 {
        let c = self.config();
        let mut v = 0u32;
        for i in 0..size as usize {
            let o = offset as usize + i;
            if o < 256 {
                v |= (c[o] as u32) << (8 * i);
            }
        }
        v
    }
}

/// Standard behaviour for config writes: BAR0 reports its size when probed
/// with all-ones, the command register keeps only the bits that exist, and
/// read-only fields (ids, class, status) are left alone.
pub fn default_config_write(c: &mut [u8; 256], bar0_size: u32, offset: u16, size: u8, value: u32) {
    for i in 0..size as usize {
        let o = offset as usize + i;
        if o >= 256 {
            break;
        }
        let b = (value >> (8 * i)) as u8;
        match o {
            0x00..=0x03 | 0x08..=0x0B | 0x0E | 0x2C..=0x2F | 0x34 | 0x3D => {} // read-only
            0x04 => c[o] = b & 0x07,                                          // I/O, memory, bus master
            0x05 => c[o] = 0,
            0x06 | 0x07 => {} // status
            0x10..=0x13 => {
                // BAR0: low 4 bits are type bits; the size mask keeps the address aligned.
                let shift = 8 * (o - 0x10);
                let mask = (!(bar0_size.wrapping_sub(1)) >> shift) as u8;
                let keep = if o == 0x10 { c[o] & 0x0F } else { 0 };
                c[o] = (b & mask & if o == 0x10 { 0xF0 } else { 0xFF }) | keep;
            }
            0x14..=0x27 => {} // other BARs: absent
            _ => c[o] = b,
        }
    }
}

/// Fills the identity part of a config space.
pub fn init_config(c: &mut [u8; 256], vendor: u16, device: u16, class: u32, subsystem_vendor: u16, subsystem: u16) {
    c[0..2].copy_from_slice(&vendor.to_le_bytes());
    c[2..4].copy_from_slice(&device.to_le_bytes());
    c[0x06] = 0x10; // status: capabilities list
    c[0x08] = 0x01; // revision
    c[0x09] = (class & 0xFF) as u8;
    c[0x0A] = ((class >> 8) & 0xFF) as u8;
    c[0x0B] = ((class >> 16) & 0xFF) as u8;
    c[0x0E] = 0x00; // header type 0
    c[0x10] = 0x00; // BAR0: 32-bit memory, non-prefetchable
    c[0x2C..0x2E].copy_from_slice(&subsystem_vendor.to_le_bytes());
    c[0x2E..0x30].copy_from_slice(&subsystem.to_le_bytes());
    c[0x3D] = 1; // INTA#
}

/// Current BAR0 base address as programmed by the guest.
pub fn bar0_base(c: &[u8; 256]) -> u64 {
    (u32::from_le_bytes([c[0x10], c[0x11], c[0x12], c[0x13]]) & 0xFFFF_FFF0) as u64
}

/// True when memory decoding is enabled in the command register.
pub fn memory_enabled(c: &[u8; 256]) -> bool {
    c[0x04] & 0x02 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_probe_reports_size() {
        let mut c = [0u8; 256];
        init_config(&mut c, 0x1AF4, 0x1042, 0x018000, 0x1AF4, 0x0002);
        default_config_write(&mut c, 0x4000, 0x10, 4, 0xFFFF_FFFF);
        assert_eq!(u32::from_le_bytes([c[0x10], c[0x11], c[0x12], c[0x13]]), 0xFFFF_C000);
        default_config_write(&mut c, 0x4000, 0x10, 4, 0xC000_0000);
        assert_eq!(bar0_base(&c), 0xC000_0000);
        default_config_write(&mut c, 0x4000, 0x04, 2, 0x0107);
        assert!(memory_enabled(&c));
        assert_eq!(c[0x05], 0);
        default_config_write(&mut c, 0x4000, 0x00, 4, 0); // ids are read-only
        assert_eq!(c[0], 0xF4);
    }
}
