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

    /// Size of the optional 64-bit prefetchable BAR2 (a power of two); 0 = absent.
    fn bar2_size(&self) -> u64 {
        0
    }
    /// Memory access inside BAR2; `offset` is relative to the BAR.
    fn bar2_read(&mut self, _offset: u64, _size: u8) -> u64 {
        0
    }
    fn bar2_write(&mut self, _offset: u64, _size: u8, _value: u64) {}
    /// The guest moved BAR2 or toggled memory decoding.
    fn on_bar2_changed(&mut self) {}

    /// Called once by the bus: the sink to raise INTA# on, and the GSI it is wired to.
    fn set_irq(&mut self, sink: Arc<dyn IrqSink>, gsi: u32);

    /// Config-space write with default handling of the BAR and command registers;
    /// devices that need more override this and call `default_config_write`.
    fn config_write(&mut self, offset: u16, size: u8, value: u32) {
        let bar0 = self.bar0_size();
        let bar2 = self.bar2_size();
        let before = bar2_view(self.config());
        default_config_write(self.config_mut(), bar0, offset, size, value);
        if bar2 != 0 {
            bar2_config_write(self.config_mut(), bar2, offset, size, value);
            if bar2_view(self.config()) != before {
                self.on_bar2_changed();
            }
        }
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

/// Config bytes 0x18..0x20 hold BAR2 (64-bit, prefetchable). Like BAR0, an
/// all-ones probe leaves the size mask in the register for the guest to read.
pub fn bar2_config_write(c: &mut [u8; 256], bar2_size: u64, offset: u16, size: u8, value: u32) {
    let mask = !bar2_size.wrapping_sub(1);
    for i in 0..size as usize {
        let o = offset as usize + i;
        if !(0x18..0x20).contains(&o) {
            continue;
        }
        let k = o - 0x18;
        let b = (value >> (8 * i)) as u8;
        let m = (mask >> (8 * k)) as u8;
        c[o] = if k == 0 { (b & m & 0xF0) | 0x0C } else { b & m };
    }
}

/// Current BAR2 base as programmed by the guest (type bits masked off).
pub fn bar2_base(c: &[u8; 256]) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&c[0x18..0x20]);
    u64::from_le_bytes(b) & !0xF
}

/// (BAR2 base, memory decoding enabled): what a BAR2 owner must track.
pub fn bar2_view(c: &[u8; 256]) -> (u64, bool) {
    (bar2_base(c), memory_enabled(c))
}

/// True when `base` is a usable BAR2 address: above 4 GiB and not a
/// leftover sizing probe (which would wrap or exceed 48 bits).
pub fn bar2_base_valid(base: u64, size: u64) -> bool {
    base >= (1 << 32) && base.checked_add(size).map_or(false, |e| e < (1 << 48))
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

    #[test]
    fn bar2_probe_and_program() {
        let size = 4u64 << 30;
        let mut c = [0u8; 256];
        init_config(&mut c, 0x1AF4, 0x1050, 0x038000, 0x1AF4, 0x0010);
        bar2_config_write(&mut c, size, 0x18, 4, 0xFFFF_FFFF);
        bar2_config_write(&mut c, size, 0x1C, 4, 0xFFFF_FFFF);
        assert_eq!(u32::from_le_bytes([c[0x18], c[0x19], c[0x1A], c[0x1B]]), 0xC);
        assert_eq!(u32::from_le_bytes([c[0x1C], c[0x1D], c[0x1E], c[0x1F]]), 0xFFFF_FFFF);
        assert!(!bar2_base_valid(bar2_base(&c), size));
        bar2_config_write(&mut c, size, 0x18, 4, 0);
        bar2_config_write(&mut c, size, 0x1C, 4, 0x40);
        assert_eq!(bar2_base(&c), 0x40_0000_0000);
        assert_eq!(c[0x18] & 0xF, 0xC);
        assert!(bar2_base_valid(0x40_0000_0000, size));
    }
}
