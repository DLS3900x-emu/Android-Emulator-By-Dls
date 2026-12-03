//! Intel MultiProcessor Specification 1.4 tables. They tell Linux where the
//! IOAPIC is and how ISA and PCI interrupts are wired, without needing ACPI.

use aetheron_core::GuestMemory;

/// A PCI device interrupt (INTA#) routed to an IOAPIC pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MpPciIrq {
    /// PCI device number on bus 0.
    pub slot: u8,
    pub ioapic_pin: u8,
}

const BUS_PCI: u8 = 0;
const BUS_ISA: u8 = 1;
const LAPIC_ADDR: u32 = 0xFEE0_0000;

fn checksum(b: &[u8]) -> u8 {
    0u8.wrapping_sub(b.iter().fold(0u8, |a, &x| a.wrapping_add(x)))
}

/// CPUID leaf 1 (eax signature, edx features) on x86_64 hosts; a plausible
/// constant pair elsewhere.
fn cpu_signature() -> (u32, u32) {
    #[cfg(target_arch = "x86_64")]
    {
        let r = core::arch::x86_64::__cpuid(1);
        (r.eax, r.edx)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        (0x0008_06EA, 0x178B_FBFF)
    }
}

/// Builds the floating pointer + configuration table as if placed at `gpa`
/// (which must be in 0xF0000-0xFFFFF). Returns the bytes to write there.
pub fn build_mp_table(
    gpa: u64,
    num_cpus: u32,
    ioapic_id: u8,
    ioapic_addr: u64,
    pci_irqs: &[MpPciIrq],
) -> Result<Vec<u8>, String> {
    if num_cpus == 0 || num_cpus > 254 {
        return Err(format!("MP table: unsupported CPU count {num_cpus}"));
    }
    if let Some(p) = pci_irqs.iter().find(|p| p.slot > 31) {
        return Err(format!("MP table: PCI slot {} out of range", p.slot));
    }
    if pci_irqs.len() > 1000 {
        return Err("MP table: too many PCI interrupts".into());
    }
    let (sig, features) = cpu_signature();
    let mut e: Vec<u8> = Vec::new();
    for i in 0..num_cpus {
        let mut p = [0u8; 20];
        p[1] = i as u8; // local APIC id
        p[2] = 0x14; // local APIC version
        p[3] = 0x01 | if i == 0 { 0x02 } else { 0 }; // enabled, BSP
        p[4..8].copy_from_slice(&sig.to_le_bytes());
        p[8..12].copy_from_slice(&features.to_le_bytes());
        e.extend_from_slice(&p);
    }
    e.extend_from_slice(&[1, BUS_PCI, b'P', b'C', b'I', b' ', b' ', b' ']);
    e.extend_from_slice(&[1, BUS_ISA, b'I', b'S', b'A', b' ', b' ', b' ']);
    let mut ioapic = [2, ioapic_id, 0x20, 0x01, 0, 0, 0, 0];
    ioapic[4..8].copy_from_slice(&(ioapic_addr as u32).to_le_bytes());
    e.extend_from_slice(&ioapic);

    let io_int = |e: &mut Vec<u8>, kind: u8, flags: u16, bus: u8, bus_irq: u8, pin: u8| {
        let f = flags.to_le_bytes();
        e.extend_from_slice(&[3, kind, f[0], f[1], bus, bus_irq, ioapic_id, pin]);
    };
    // ISA: IRQ0 (PIT) -> pin 2, as on PC chipsets; other ISA IRQs identity
    // mapped. Flags 0 = conforms to bus (ISA: edge, active high).
    io_int(&mut e, 3, 0, BUS_ISA, 0, 0); // ExtINT from the 8259 on pin 0
    io_int(&mut e, 0, 0, BUS_ISA, 0, 2);
    for irq in (1..16u8).filter(|&i| i != 2) {
        io_int(&mut e, 0, 0, BUS_ISA, irq, irq);
    }
    // PCI INTA#: source bus irq = (device << 2) | pin(0=INTA); level, active low.
    for p in pci_irqs {
        io_int(&mut e, 0, 0x000F, BUS_PCI, p.slot << 2, p.ioapic_pin);
    }
    // Local interrupts: ExtINT -> LINT0, NMI -> LINT1 on all CPUs.
    e.extend_from_slice(&[4, 3, 0, 0, BUS_ISA, 0, 0xFF, 0]);
    e.extend_from_slice(&[4, 1, 0, 0, BUS_ISA, 0, 0xFF, 1]);

    let entry_count = (num_cpus as usize + 2 + 1 + 1 + 15 + pci_irqs.len() + 2) as u16;
    let base_len = (44 + e.len()) as u16;
    let mut ct = vec![0u8; 44];
    ct[..4].copy_from_slice(b"PCMP");
    ct[4..6].copy_from_slice(&base_len.to_le_bytes());
    ct[6] = 4; // spec revision 1.4
    ct[8..16].copy_from_slice(b"AETHERON");
    ct[16..28].copy_from_slice(b"WHPX-VM     ");
    ct[34..36].copy_from_slice(&entry_count.to_le_bytes());
    ct[36..40].copy_from_slice(&LAPIC_ADDR.to_le_bytes());
    ct.extend_from_slice(&e);
    ct[7] = checksum(&ct);

    let mut fp = [0u8; 16];
    fp[..4].copy_from_slice(b"_MP_");
    fp[4..8].copy_from_slice(&((gpa + 16) as u32).to_le_bytes());
    fp[8] = 1; // length in 16-byte units
    fp[9] = 4; // spec revision
    // fp[11] = 0: configuration table present; fp[12] = 0: no IMCR (virtual wire).
    fp[10] = checksum(&fp);

    let mut out = fp.to_vec();
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Writes the tables at `gpa` and returns the number of bytes used.
pub fn write_mp_table(
    mem: &dyn GuestMemory,
    gpa: u64,
    num_cpus: u32,
    ioapic_id: u8,
    ioapic_addr: u64,
    pci_irqs: &[MpPciIrq],
) -> Result<u32, String> {
    let t = build_mp_table(gpa, num_cpus, ioapic_id, ioapic_addr, pci_irqs)?;
    if !mem.write(gpa, &t) {
        return Err(format!("MP table does not fit in guest memory at 0x{gpa:x}"));
    }
    Ok(t.len() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetheron_core::{le, VecMemory};

    fn sum(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |a, &x| a.wrapping_add(x))
    }

    #[test]
    fn single_cpu_two_pci() {
        let mem = VecMemory::new(0x100000);
        let irqs = [MpPciIrq { slot: 1, ioapic_pin: 16 }, MpPciIrq { slot: 2, ioapic_pin: 17 }];
        let n = write_mp_table(&mem, 0xF0000, 1, 1, 0xFEC0_0000, &irqs).unwrap() as usize;
        let mut b = vec![0u8; n];
        assert!(mem.read(0xF0000, &mut b));
        assert_eq!(&b[..4], b"_MP_");
        assert_eq!(le::u32_at(&b, 4), 0xF0010);
        assert_eq!(sum(&b[..16]), 0);
        let ct = &b[16..];
        assert_eq!(&ct[..4], b"PCMP");
        let base_len = usize::from(le::u16_at(ct, 4));
        assert_eq!(base_len, ct.len());
        assert_eq!(sum(ct), 0);
        // 1 cpu + 2 buses + 1 ioapic + 16 ISA + 2 PCI + 2 local = 24
        assert_eq!(le::u16_at(ct, 34), 24);
        assert_eq!(le::u32_at(ct, 36), 0xFEE0_0000);
        assert_eq!(base_len, 44 + 20 + 16 + 8 + 16 * 8 + 2 * 8 + 2 * 8);

        // Walk the entries and verify the count and key contents.
        let (mut off, mut count, mut isa_irq0, mut ioapic, mut pci) = (44, 0, None, None, Vec::new());
        while off < base_len {
            count += 1;
            match ct[off] {
                0 => {
                    assert_eq!(ct[off + 1], 0);
                    assert_eq!(ct[off + 3], 3); // enabled + BSP
                    off += 20;
                }
                1 => off += 8,
                2 => {
                    ioapic = Some((ct[off + 1], le::u32_at(ct, off + 4)));
                    off += 8;
                }
                3 => {
                    let (kind, flags, bus, irq, pin) =
                        (ct[off + 1], le::u16_at(ct, off + 2), ct[off + 4], ct[off + 5], ct[off + 7]);
                    if bus == BUS_ISA && kind == 0 {
                        if irq == 0 {
                            isa_irq0 = Some(pin);
                        } else {
                            assert_eq!(pin, irq);
                        }
                    }
                    if bus == BUS_PCI {
                        assert_eq!(flags, 0x000F);
                        pci.push((irq, pin));
                    }
                    off += 8;
                }
                4 => off += 8,
                t => panic!("bad entry type {t}"),
            }
        }
        assert_eq!(off, base_len);
        assert_eq!(count, 24);
        assert_eq!(isa_irq0, Some(2));
        assert_eq!(ioapic, Some((1, 0xFEC0_0000)));
        assert_eq!(pci, vec![(4, 16), (8, 17)]);
    }

    #[test]
    fn multi_cpu_flags_and_checksums() {
        let t = build_mp_table(0xF0000, 4, 4, 0xFEC0_0000, &[]).unwrap();
        let ct = &t[16..];
        assert_eq!(sum(ct), 0);
        assert_eq!(le::u16_at(ct, 34), 4 + 2 + 1 + 16 + 2);
        for i in 0..4usize {
            let p = &ct[44 + i * 20..];
            assert_eq!((p[0], usize::from(p[1])), (0, i));
            assert_eq!(p[3], if i == 0 { 3 } else { 1 });
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert!(build_mp_table(0xF0000, 0, 1, 0xFEC0_0000, &[]).is_err());
        assert!(build_mp_table(0xF0000, 1, 1, 0xFEC0_0000, &[MpPciIrq { slot: 40, ioapic_pin: 1 }]).is_err());
        let mem = VecMemory::new(0x1000);
        assert!(write_mp_table(&mem, 0xF0000, 1, 1, 0xFEC0_0000, &[]).is_err());
    }
}
