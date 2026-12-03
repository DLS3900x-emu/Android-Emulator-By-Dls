//! Dual 8259A PIC (0x20/0x21, 0xA0/0xA1) and ELCR (0x4D0/0x4D1).
//!
//! All interrupts go through the IOAPIC, so Linux initialises and then masks
//! the 8259s. This model keeps the register state a real 8259 exposes but
//! never delivers; a guest that unmasks a line is logged.

use aetheron_core::{trace_once, PortDevice};

#[derive(Clone, Copy)]
struct Chip {
    imr: u8,
    irr: u8,
    isr: u8,
    icw_step: u8,
    icw4: bool,
    read_isr: bool,
    vector_base: u8,
}

impl Default for Chip {
    fn default() -> Chip {
        Chip { imr: 0xFF, irr: 0, isr: 0, icw_step: 0, icw4: false, read_isr: false, vector_base: 0 }
    }
}

#[derive(Default)]
pub struct Pic8259 {
    chip: [Chip; 2],
    elcr: [u8; 2],
}

impl Pic8259 {
    pub fn new() -> Pic8259 {
        Pic8259::default()
    }

    /// ICW2 vector base programmed by the guest for chip 0 (master) or 1.
    pub fn vector_base(&self, chip: usize) -> u8 {
        self.chip[chip & 1].vector_base
    }
}

impl PortDevice for Pic8259 {
    fn port_read(&mut self, port: u16, _size: u8) -> u32 {
        if port == 0x4D0 || port == 0x4D1 {
            return self.elcr[(port - 0x4D0) as usize] as u32;
        }
        let c = &self.chip[if port & 0x80 != 0 { 1 } else { 0 }];
        if port & 1 != 0 {
            c.imr as u32
        } else if c.read_isr {
            c.isr as u32
        } else {
            c.irr as u32
        }
    }

    fn port_write(&mut self, port: u16, _size: u8, value: u32) {
        let v = value as u8;
        if port == 0x4D0 || port == 0x4D1 {
            self.elcr[(port - 0x4D0) as usize] = v;
            return;
        }
        let idx = if port & 0x80 != 0 { 1 } else { 0 };
        let c = &mut self.chip[idx];
        if port & 1 == 0 {
            if v & 0x10 != 0 {
                // ICW1
                c.icw_step = 1;
                c.icw4 = v & 1 != 0;
                c.imr = 0;
                c.isr = 0;
                c.irr = 0;
            } else if v & 0x18 == 0x08 && v & 0x02 != 0 {
                c.read_isr = v & 0x01 != 0; // OCW3
            }
            // OCW2 (EOI): no in-service bits are ever set by this model.
            return;
        }
        match c.icw_step {
            1 => {
                c.vector_base = v & 0xF8;
                c.icw_step = 2;
            }
            2 => c.icw_step = if c.icw4 { 3 } else { 0 },
            3 => c.icw_step = 0,
            _ => {
                let mut unmasked = !v;
                if idx == 0 {
                    unmasked &= !0x04; // cascade line is not a device
                }
                c.imr = v;
                if unmasked != 0 {
                    trace_once!(
                        format!("pic-unmask-{idx}-{unmasked}"),
                        "PIC{}: guest unmasked lines 0x{:02x}. Legacy 8259 delivery is not implemented on this platform (IOAPIC only).",
                        idx,
                        unmasked
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_sequence_and_masks() {
        let mut p = Pic8259::new();
        assert_eq!(p.port_read(0x21, 1), 0xFF);
        p.port_write(0x20, 1, 0x11);
        p.port_write(0x21, 1, 0x20); // vector base
        p.port_write(0x21, 1, 0x04);
        p.port_write(0x21, 1, 0x01);
        assert_eq!(p.vector_base(0), 0x20);
        assert_eq!(p.port_read(0x21, 1), 0); // ICW1 clears the mask
        p.port_write(0x21, 1, 0xFF);
        assert_eq!(p.port_read(0x21, 1), 0xFF);
        p.port_write(0xA0, 1, 0x11);
        p.port_write(0xA1, 1, 0x28);
        assert_eq!(p.vector_base(1), 0x28);
        p.port_write(0x20, 1, 0x0B); // OCW3: read ISR
        assert_eq!(p.port_read(0x20, 1), 0);
        p.port_write(0x4D1, 1, 0x0C);
        assert_eq!(p.port_read(0x4D1, 1), 0x0C);
    }
}
