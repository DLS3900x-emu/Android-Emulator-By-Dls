//! PCI bus 0 with type-1 configuration access (ports 0xCF8/0xCFC), memory BAR
//! decoding and wired-OR INTx. Each device's INTA# is wired to a GSI; the MP
//! table tells the guest the same routing.

use aetheron_core::pci::{bar0_base, bar2_base, bar2_base_valid, memory_enabled, PCI_MMIO_BASE, PCI_MMIO_LIMIT};
use aetheron_core::{trace, trace_once, IrqSink, PciDevice, PortDevice};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// PCI INTx lines are shared: the GSI stays asserted while any slot on it asserts.
struct IntxShared {
    irq: Arc<dyn IrqSink>,
    asserted: Mutex<HashMap<u32, u32>>, // gsi -> bitmask of asserting slots
}

/// The per-device INTx output handed to a device through `set_irq`.
pub struct IntxSource {
    shared: Arc<IntxShared>,
    slot: u8,
}

impl IrqSink for IntxSource {
    fn set_irq_level(&self, gsi: u32, level: bool) {
        let mut g = self.shared.asserted.lock().unwrap_or_else(|e| e.into_inner());
        let mask = g.entry(gsi).or_insert(0);
        let before = *mask;
        if level {
            *mask |= 1 << self.slot;
        } else {
            *mask &= !(1 << self.slot);
        }
        let now = *mask;
        if (now != 0) != (before != 0) {
            self.shared.irq.set_irq_level(gsi, now != 0);
        } else if level {
            // Re-assert: lets a level-triggered pin re-evaluate.
            self.shared.irq.set_irq_level(gsi, true);
        }
    }
}

type SharedDevice = Arc<Mutex<Box<dyn PciDevice>>>;

pub struct PciBus {
    intx: Arc<IntxShared>,
    address: AtomicU32,
    host_bridge: [u8; 256],
    devices: BTreeMap<u8, SharedDevice>,
    next_bar: u64,
    next_high_bar: u64,
}

fn lock_dev(d: &SharedDevice) -> MutexGuard<'_, Box<dyn PciDevice>> {
    d.lock().unwrap_or_else(|e| e.into_inner())
}

/// BAR2 (64-bit prefetchable) addresses are assigned upwards from here, above any RAM.
pub const HIGH_BAR_BASE: u64 = 0x40_0000_0000;

impl PciBus {
    pub const MMIO_BASE: u64 = PCI_MMIO_BASE;
    pub const MMIO_LIMIT: u64 = PCI_MMIO_LIMIT;

    pub fn new(irq: Arc<dyn IrqSink>) -> PciBus {
        let mut hb = [0u8; 256];
        hb[0] = 0x86;
        hb[1] = 0x80; // Intel
        hb[2] = 0x37;
        hb[3] = 0x12; // 82441FX host bridge
        hb[0x0B] = 0x06; // class: bridge / host
        PciBus {
            intx: Arc::new(IntxShared { irq, asserted: Mutex::new(HashMap::new()) }),
            address: AtomicU32::new(0),
            host_bridge: hb,
            devices: BTreeMap::new(),
            next_bar: PCI_MMIO_BASE,
            next_high_bar: HIGH_BAR_BASE,
        }
    }

    /// Adds a device at `00:<slot>.0`, wires INTA# to `gsi` and assigns BAR0.
    /// Returns false (and logs) if the slot is invalid or taken or the BAR window is full.
    pub fn add_device(&mut self, slot: u8, mut dev: Box<dyn PciDevice>, gsi: u32) -> bool {
        if slot == 0 || slot > 31 || self.devices.contains_key(&slot) {
            trace!("PCI: cannot add a device at slot {slot}");
            return false;
        }
        let size = dev.bar0_size().max(0x1000) as u64;
        let base = (self.next_bar + size - 1) & !(size - 1);
        if base + size > PCI_MMIO_LIMIT {
            trace!("PCI: no room for the BAR of slot {slot}");
            return false;
        }
        self.next_bar = base + size;
        dev.set_irq(Arc::new(IntxSource { shared: self.intx.clone(), slot }), gsi);
        let c = dev.config_mut();
        c[0x3C] = gsi as u8;
        c[0x3D] = 1; // INTA#
        c[0x10..0x14].copy_from_slice(&(base as u32).to_le_bytes());
        trace!(
            "PCI: 00:{:02x}.0 vendor {:02x}{:02x} device {:02x}{:02x} BAR0=0x{:08x} size 0x{:x} INTA->GSI {}",
            slot,
            c[1],
            c[0],
            c[3],
            c[2],
            base,
            size,
            gsi
        );
        let size2 = dev.bar2_size();
        if size2 != 0 {
            let base2 = (self.next_high_bar + size2 - 1) & !(size2 - 1);
            self.next_high_bar = base2 + size2;
            dev.config_mut()[0x18..0x20].copy_from_slice(&(base2 | 0xC).to_le_bytes());
            trace!("PCI: 00:{:02x}.0 BAR2 (64-bit, prefetchable)=0x{:x} size {} MiB", slot, base2, size2 >> 20);
        }
        self.devices.insert(slot, Arc::new(Mutex::new(dev)));
        true
    }

    pub fn slots(&self) -> Vec<u8> {
        self.devices.keys().copied().collect()
    }

    pub fn device_count(&self) -> usize {
        self.devices.len()
    }

    /// Runs `f` on the device at `slot` (tests, diagnostics).
    pub fn with_device<R>(&self, slot: u8, f: impl FnOnce(&mut dyn PciDevice) -> R) -> Option<R> {
        let d = self.devices.get(&slot)?;
        let mut g = lock_dev(d);
        Some(f(&mut **g))
    }

    /// Decodes the pending CF8 address: (slot, register) on bus 0 function 0.
    fn decode(&self, port: u16) -> Option<(u8, u16)> {
        let a = self.address.load(Ordering::SeqCst);
        if a & 0x8000_0000 == 0 {
            return None;
        }
        let (bus, slot, func) = ((a >> 16) & 0xFF, ((a >> 11) & 0x1F) as u8, (a >> 8) & 7);
        if bus != 0 || func != 0 {
            return None;
        }
        Some((slot, ((a & 0xFC) + (port - 0xCFC) as u32) as u16))
    }

    pub fn io_read(&self, port: u16, size: u8) -> u32 {
        if port == 0xCF8 && size == 4 {
            return self.address.load(Ordering::SeqCst);
        }
        if !(0xCFC..=0xCFF).contains(&port) {
            return 0xFFFF_FFFF;
        }
        let Some((slot, reg)) = self.decode(port) else { return 0xFFFF_FFFF };
        if slot == 0 {
            let (r, s) = (reg as usize, size as usize);
            if r + s > 256 {
                return 0;
            }
            return self.host_bridge[r..r + s].iter().enumerate().fold(0u32, |a, (i, &b)| a | (b as u32) << (8 * i));
        }
        match self.devices.get(&slot) {
            Some(d) => lock_dev(d).config_read(reg, size),
            None => 0xFFFF_FFFF,
        }
    }

    pub fn io_write(&self, port: u16, size: u8, value: u32) {
        if port == 0xCF8 && size == 4 {
            self.address.store(value, Ordering::SeqCst);
            return;
        }
        if !(0xCFC..=0xCFF).contains(&port) {
            return;
        }
        let Some((slot, reg)) = self.decode(port) else { return };
        if slot == 0 {
            return;
        }
        if let Some(d) = self.devices.get(&slot) {
            lock_dev(d).config_write(reg, size, value);
        }
    }

    /// MMIO dispatched to whichever BAR0 (in [`MMIO_BASE`, `MMIO_LIMIT`)) or
    /// BAR2 (from [`HIGH_BAR_BASE`]) decodes `gpa` (memory decoding must be enabled). Returns false if no
    /// BAR claims the address.
    pub fn handle_mmio(&self, gpa: u64, write: bool, size: u8, value: &mut u64) -> bool {
        for d in self.devices.values() {
            let mut g = lock_dev(d);
            let base = bar0_base(g.config());
            let end = base + g.bar0_size() as u64;
            let enabled = memory_enabled(g.config());
            if base != 0 && enabled && gpa >= base && gpa < end {
                let off = gpa - base;
                if write {
                    g.bar_write(off, size, *value);
                } else {
                    *value = g.bar_read(off, size);
                }
                return true;
            }
            let size2 = g.bar2_size();
            let base2 = bar2_base(g.config());
            if size2 != 0 && enabled && bar2_base_valid(base2, size2) && gpa >= base2 && gpa - base2 < size2 {
                let off = gpa - base2;
                if write {
                    g.bar2_write(off, size, *value);
                } else {
                    *value = g.bar2_read(off, size);
                }
                return true;
            }
        }
        trace_once!(format!("pci-mmio-{:x}", gpa & !0xFFF), "PCI: MMIO access to 0x{:x} is not claimed by any BAR", gpa);
        false
    }
}

impl PortDevice for PciBus {
    fn port_read(&mut self, port: u16, size: u8) -> u32 {
        self.io_read(port, size)
    }
    fn port_write(&mut self, port: u16, size: u8, value: u32) {
        self.io_write(port, size, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_console::VirtioConsole;
    use crate::virtio_pci::testutil::{mem, RecordingIrq};

    fn cfg_read(bus: &mut PciBus, slot: u32, reg: u32, size: u8) -> u32 {
        bus.port_write(0xCF8, 4, 0x8000_0000 | slot << 11 | (reg & 0xFC));
        bus.port_read(0xCFC + (reg & 3) as u16, size)
    }

    fn cfg_write(bus: &mut PciBus, slot: u32, reg: u32, size: u8, v: u32) {
        bus.port_write(0xCF8, 4, 0x8000_0000 | slot << 11 | (reg & 0xFC));
        bus.port_write(0xCFC + (reg & 3) as u16, size, v);
    }

    #[test]
    fn host_bridge_and_empty_slots() {
        let irq = RecordingIrq::new();
        let mut bus = PciBus::new(irq);
        assert_eq!(cfg_read(&mut bus, 0, 0, 4), 0x1237_8086);
        assert_eq!(cfg_read(&mut bus, 5, 0, 4), 0xFFFF_FFFF);
        assert_eq!(bus.port_read(0xCF8, 4) & 0x8000_0000, 0x8000_0000);
        bus.port_write(0xCF8, 4, 0x0000_0000); // enable bit clear
        assert_eq!(bus.port_read(0xCFC, 4), 0xFFFF_FFFF);
        bus.port_write(0xCF8, 4, 0x8001_0000); // bus 1
        assert_eq!(bus.port_read(0xCFC, 4), 0xFFFF_FFFF);
    }

    #[test]
    fn twenty_six_devices_fit_and_report_vendor() {
        let irq = RecordingIrq::new();
        let mut bus = PciBus::new(irq);
        let m = mem(1 << 16);
        for s in 1..=26u8 {
            assert!(bus.add_device(s, Box::new(VirtioConsole::new_console(m.clone(), None)), 16 + (s as u32 - 1) % 8));
        }
        assert_eq!(bus.device_count(), 26);
        assert_eq!(cfg_read(&mut bus, 26, 0, 4) & 0xFFFF, 0x1AF4);
        assert_eq!(cfg_read(&mut bus, 1, 0x3C, 1), 16);
        // BAR0s are distinct, aligned, inside the window.
        let bars: Vec<u32> = (1..=26).map(|s| cfg_read(&mut bus, s, 0x10, 4)).collect();
        assert_eq!(bars[0] as u64, PCI_MMIO_BASE);
        for w in bars.windows(2) {
            assert_eq!(w[1] - w[0], 0x4000);
        }
        assert!(!bus.add_device(26, Box::new(VirtioConsole::new_console(m.clone(), None)), 16), "slot taken");
        assert!(!bus.add_device(0, Box::new(VirtioConsole::new_console(m, None)), 16), "slot 0 is the host bridge");
    }

    #[test]
    fn mmio_is_decoded_only_when_memory_enabled() {
        let irq = RecordingIrq::new();
        let mut bus = PciBus::new(irq);
        bus.add_device(2, Box::new(VirtioConsole::new_console(mem(1 << 16), None)), 17);
        let bar = cfg_read(&mut bus, 2, 0x10, 4) as u64;
        let mut v = 0;
        assert!(!bus.handle_mmio(bar + 0x12, false, 2, &mut v), "decoding disabled");
        cfg_write(&mut bus, 2, 0x04, 2, 0x06);
        assert!(bus.handle_mmio(bar + 0x12, false, 2, &mut v));
        assert_eq!(v, 2, "console has two queues");
        assert!(!bus.handle_mmio(bar + 0x4000, false, 4, &mut v), "past the BAR");
        // BAR probe reports the size, then the address sticks.
        cfg_write(&mut bus, 2, 0x10, 4, 0xFFFF_FFFF);
        assert_eq!(cfg_read(&mut bus, 2, 0x10, 4), 0xFFFF_C000);
        cfg_write(&mut bus, 2, 0x10, 4, bar as u32);
        assert_eq!(cfg_read(&mut bus, 2, 0x10, 4) as u64, bar);
        // The capability list is read-only.
        let cap0 = cfg_read(&mut bus, 2, 0x40, 4);
        cfg_write(&mut bus, 2, 0x40, 4, 0);
        assert_eq!(cfg_read(&mut bus, 2, 0x40, 4), cap0);
    }

    #[test]
    fn shared_intx_is_wired_or() {
        let irq = RecordingIrq::new();
        let mut bus = PciBus::new(irq.clone());
        bus.add_device(3, Box::new(VirtioConsole::new_console(mem(1 << 16), None)), 18);
        bus.add_device(4, Box::new(VirtioConsole::new_console(mem(1 << 16), None)), 18);
        let raise = |bus: &PciBus, slot: u8, level: bool| {
            // Each device's own sink is the per-slot source; reach it through a fresh one.
            let src = IntxSource { shared: bus.intx.clone(), slot };
            src.set_irq_level(18, level);
        };
        raise(&bus, 3, true);
        assert_eq!(irq.last_level(18), Some(true));
        irq.clear();
        raise(&bus, 4, true); // second asserter: no change to the line
        assert!(irq.0.lock().unwrap().iter().all(|e| e.1));
        irq.clear();
        raise(&bus, 3, false);
        assert!(irq.0.lock().unwrap().is_empty(), "still held by slot 4");
        raise(&bus, 4, false);
        assert_eq!(irq.last_level(18), Some(false));
    }
}
