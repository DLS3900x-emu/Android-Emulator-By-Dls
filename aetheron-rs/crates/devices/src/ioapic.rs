//! 82093AA-compatible I/O APIC (version 0x20, 24 pins) at 0xFEC00000.
//!
//! Interrupts reach the local APIC through an [`ApicSink`]. Level-triggered
//! pins implement Remote IRR and are re-delivered after EOI while the line is
//! still asserted.

use aetheron_core::{trace_once, ApicMessage, ApicSink, IrqSink, MmioDevice};
use std::sync::{Arc, Mutex, MutexGuard};

pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;
pub const PINS: usize = 24;

const MASKED: u64 = 1 << 16;
const LEVEL: u64 = 1 << 15;
const REMOTE_IRR: u64 = 1 << 14;
const DELIV_STATUS: u64 = 1 << 12;
/// Remote IRR and delivery status are read-only.
const WRITABLE_MASK: u64 = !(REMOTE_IRR | DELIV_STATUS);

struct Inner {
    id: u8,
    regsel: u8,
    redir: [u64; PINS],
    line: [bool; PINS],
}

/// Cloneable handle; all clones share one I/O APIC.
#[derive(Clone)]
pub struct Ioapic {
    inner: Arc<Mutex<Inner>>,
    apic: Arc<dyn ApicSink>,
}

impl Ioapic {
    pub fn new(id: u8, apic: Arc<dyn ApicSink>) -> Ioapic {
        Ioapic { inner: Arc::new(Mutex::new(Inner { id, regsel: 0, redir: [MASKED; PINS], line: [false; PINS] })), apic, }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn id(&self) -> u8 {
        self.lock().id
    }

    /// The local APIC signalled EOI for `vector`: clear Remote IRR and re-deliver if still asserted.
    pub fn on_eoi(&self, vector: u8) {
        let mut g = self.lock();
        for pin in 0..PINS {
            let e = g.redir[pin];
            if e & LEVEL != 0 && e & REMOTE_IRR != 0 && (e & 0xFF) as u8 == vector {
                g.redir[pin] &= !REMOTE_IRR;
                self.service_pin(&mut g, pin);
            }
        }
    }

    fn service_pin(&self, g: &mut Inner, pin: usize) {
        let e = g.redir[pin];
        if e & MASKED != 0 || !g.line[pin] {
            return;
        }
        let level = e & LEVEL != 0;
        if level && e & REMOTE_IRR != 0 {
            return; // waiting for EOI
        }
        let m = ApicMessage {
            vector: e as u8,
            delivery_mode: ((e >> 8) & 7) as u8,
            logical_dest: (e >> 11) & 1 != 0,
            level_triggered: level,
            destination: (e >> 56) as u8,
        };
        if level {
            g.redir[pin] |= REMOTE_IRR;
        }
        self.apic.deliver(m);
    }

    fn read_reg(g: &Inner, index: u8) -> u32 {
        match index {
            0x00 | 0x02 => (g.id as u32) << 24,
            0x01 => (((PINS - 1) as u32) << 16) | 0x20,
            0x10..=0x3F => {
                let v = g.redir[((index - 0x10) / 2) as usize];
                if index & 1 != 0 { (v >> 32) as u32 } else { v as u32 }
            }
            _ => 0,
        }
    }

    fn write_reg(&self, g: &mut Inner, index: u8, value: u32) {
        match index {
            0x00 => g.id = ((value >> 24) & 0x0F) as u8,
            0x10..=0x3F => {
                let pin = ((index - 0x10) / 2) as usize;
                let old = g.redir[pin];
                let nv = if index & 1 != 0 {
                    (old & 0xFFFF_FFFF) | (value as u64) << 32
                } else {
                    (old & 0xFFFF_FFFF_0000_0000) | value as u64
                };
                g.redir[pin] = (nv & WRITABLE_MASK) | (old & REMOTE_IRR);
                if g.redir[pin] & LEVEL == 0 {
                    g.redir[pin] &= !REMOTE_IRR;
                }
                // Unmasking a level pin whose line is asserted must deliver.
                if g.redir[pin] & LEVEL != 0 && g.line[pin] {
                    self.service_pin(g, pin);
                }
            }
            _ => {}
        }
    }
}

impl MmioDevice for Ioapic {
    fn mmio_read(&mut self, offset: u64, _size: u8) -> u64 {
        let g = self.lock();
        match offset {
            0x00 => g.regsel as u64,
            0x10 => Self::read_reg(&g, g.regsel) as u64,
            _ => {
                trace_once!(format!("ioapic-rd-{offset}"), "IOAPIC: read of unimplemented offset 0x{:x}", offset);
                0
            }
        }
    }

    fn mmio_write(&mut self, offset: u64, _size: u8, value: u64) {
        let mut g = self.lock();
        match offset {
            0x00 => g.regsel = value as u8,
            0x10 => {
                let sel = g.regsel;
                self.write_reg(&mut g, sel, value as u32);
            }
            0x40 => {
                // EOI register (version 0x20)
                let vector = value as u8;
                for pin in 0..PINS {
                    let e = g.redir[pin];
                    if e as u8 == vector && e & LEVEL != 0 {
                        g.redir[pin] &= !REMOTE_IRR;
                        self.service_pin(&mut g, pin);
                    }
                }
            }
            _ => trace_once!(format!("ioapic-wr-{offset}"), "IOAPIC: write to unimplemented offset 0x{:x}", offset),
        }
    }
}

impl IrqSink for Ioapic {
    fn set_irq_level(&self, gsi: u32, level: bool) {
        let pin = gsi as usize;
        if pin >= PINS {
            return;
        }
        let mut g = self.lock();
        let was = g.line[pin];
        g.line[pin] = level;
        if g.redir[pin] & LEVEL != 0 {
            if level {
                self.service_pin(&mut g, pin);
            }
        } else if level && !was {
            self.service_pin(&mut g, pin); // rising edge
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rec(Mutex<Vec<ApicMessage>>);
    impl ApicSink for Rec {
        fn deliver(&self, m: ApicMessage) {
            self.0.lock().unwrap().push(m);
        }
    }

    fn setup() -> (Ioapic, Arc<Rec>) {
        let rec = Arc::new(Rec(Mutex::new(Vec::new())));
        (Ioapic::new(1, rec.clone()), rec)
    }

    fn program(io: &mut Ioapic, pin: u32, vector: u8, level: bool, masked: bool) {
        let v = vector as u32 | if level { 1 << 15 } else { 0 } | if masked { 1 << 16 } else { 0 };
        io.mmio_write(0x00, 4, 0x10 + 2 * pin as u64);
        io.mmio_write(0x10, 4, v as u64);
        io.mmio_write(0x00, 4, 0x11 + 2 * pin as u64);
        io.mmio_write(0x10, 4, 0);
    }

    #[test]
    fn identification_and_masked_reset_state() {
        let (mut io, _) = setup();
        io.mmio_write(0x00, 4, 1);
        assert_eq!(io.mmio_read(0x10, 4), (23 << 16) | 0x20);
        io.mmio_write(0x00, 4, 0x10);
        assert_eq!(io.mmio_read(0x10, 4) & (1 << 16), 1 << 16);
        io.set_irq_level(99, true); // out of range: ignored
    }

    #[test]
    fn edge_triggers_on_rising_edge_only() {
        let (mut io, rec) = setup();
        program(&mut io, 4, 0x34, false, false);
        io.set_irq_level(4, true);
        io.set_irq_level(4, true);
        assert_eq!(rec.0.lock().unwrap().len(), 1);
        io.set_irq_level(4, false);
        io.pulse_irq(4);
        let v = rec.0.lock().unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].vector, 0x34);
        assert!(!v[0].level_triggered);
    }

    #[test]
    fn level_remote_irr_and_eoi() {
        let (mut io, rec) = setup();
        program(&mut io, 17, 0x41, true, false);
        io.set_irq_level(17, true);
        io.set_irq_level(17, true); // still waiting for EOI: no second message
        assert_eq!(rec.0.lock().unwrap().len(), 1);
        assert!(rec.0.lock().unwrap()[0].level_triggered);
        // Remote IRR visible in the entry and not guest-writable.
        io.mmio_write(0x00, 4, 0x10 + 34);
        assert_ne!(io.mmio_read(0x10, 4) & (1 << 14), 0);
        io.mmio_write(0x10, 4, 0x41 | 1 << 15);
        assert_ne!(io.mmio_read(0x10, 4) & (1 << 14), 0);
        // EOI while the line is still high: re-delivered.
        io.on_eoi(0x41);
        assert_eq!(rec.0.lock().unwrap().len(), 2);
        // Line drops, EOI: nothing more.
        io.set_irq_level(17, false);
        io.on_eoi(0x41);
        assert_eq!(rec.0.lock().unwrap().len(), 2);
        // EOI through the MMIO register works the same way.
        io.set_irq_level(17, true);
        assert_eq!(rec.0.lock().unwrap().len(), 3);
        io.set_irq_level(17, false);
        io.mmio_write(0x40, 4, 0x41);
        io.set_irq_level(17, true);
        assert_eq!(rec.0.lock().unwrap().len(), 4);
    }

    #[test]
    fn unmasking_asserted_level_pin_delivers() {
        let (mut io, rec) = setup();
        program(&mut io, 9, 0x50, true, true);
        io.set_irq_level(9, true);
        assert!(rec.0.lock().unwrap().is_empty());
        program(&mut io, 9, 0x50, true, false);
        assert_eq!(rec.0.lock().unwrap().len(), 1);
    }
}
