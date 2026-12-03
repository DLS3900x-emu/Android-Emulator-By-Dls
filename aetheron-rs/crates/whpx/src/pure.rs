//! Platform-independent pieces of the WHPX backend.

/// WHV_INTERRUPT_TYPE values.
pub const INT_FIXED: u8 = 0;
pub const INT_LOWEST_PRIORITY: u8 = 1;
pub const INT_NMI: u8 = 4;
pub const INT_INIT: u8 = 5;
pub const INT_SIPI: u8 = 6;

/// Maps an IOAPIC delivery mode to a WHV interrupt type; `None` if unsupported.
pub fn interrupt_type(delivery_mode: u8) -> Option<u8> {
    match delivery_mode {
        0 => Some(INT_FIXED),
        1 => Some(INT_LOWEST_PRIORITY),
        4 => Some(INT_NMI),
        5 => Some(INT_INIT),
        _ => None,
    }
}

/// A decoded INIT/SIPI inter-processor interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipi {
    /// `INT_INIT` or `INT_SIPI`.
    pub kind: u8,
    pub logical_dest: bool,
    pub level_triggered: bool,
    pub vector: u8,
    /// 0 none, 1 self, 2 all, 3 all but self.
    pub shorthand: u8,
    pub dest: u32,
}

/// Decodes an ICR value; only INIT (5) and SIPI (6) are of interest.
pub fn parse_icr(icr: u64) -> Option<Ipi> {
    let kind = match (icr >> 8) & 7 {
        5 => INT_INIT,
        6 => INT_SIPI,
        _ => return None,
    };
    Some(Ipi {
        kind,
        logical_dest: (icr >> 11) & 1 != 0,
        level_triggered: (icr >> 15) & 1 != 0,
        vector: (icr & 0xFF) as u8,
        shorthand: ((icr >> 18) & 3) as u8,
        dest: ((icr >> 56) & 0xFF) as u32,
    })
}

/// APIC ids equal vCPU indexes. Returns the vCPUs an IPI sent from `from` targets.
pub fn ipi_targets(ipi: &Ipi, from: u32, cpu_count: u32) -> Vec<u32> {
    match ipi.shorthand {
        0 => vec![ipi.dest],
        s => (0..cpu_count)
            .filter(|&i| !((s == 1 && i != from) || (s == 3 && i == from)))
            .collect(),
    }
}

/// CPUID result registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuidRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
}

/// Applies the guest-visible CPUID adjustments to the hypervisor's default result.
pub fn fixup_cpuid(leaf: u32, d: CpuidRegs, vcpu: u32, cpu_count: u32) -> CpuidRegs {
    let CpuidRegs { mut rax, mut rbx, mut rcx, mut rdx } = d;
    match leaf {
        1 => {
            rcx &= !((1 << 3) | (1 << 21) | (1 << 24) | (1 << 31));
            rbx = (rbx & 0xFFFF) | (u64::from(cpu_count) << 16) | (u64::from(vcpu) << 24);
            rdx |= 1 << 9;
            if cpu_count > 1 {
                rdx |= 1 << 28;
            }
        }
        0xB | 0x1F => rdx = u64::from(vcpu),
        0x4000_0000..=0x4000_0010 => {
            rax = 0;
            rbx = 0;
            rcx = 0;
            rdx = 0;
        }
        _ => {}
    }
    CpuidRegs { rax, rbx, rcx, rdx }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icr_init_and_sipi() {
        let sipi = (1u64 << 56) | (3 << 18) | (6 << 8) | 0x08;
        let i = parse_icr(sipi).unwrap();
        assert_eq!((i.kind, i.vector, i.shorthand, i.dest), (INT_SIPI, 8, 3, 1));
        let init = (5u64 << 8) | (1 << 15) | (1 << 11) | (2u64 << 56);
        let i = parse_icr(init).unwrap();
        assert!(i.level_triggered && i.logical_dest);
        assert_eq!((i.kind, i.dest), (INT_INIT, 2));
        assert!(parse_icr(0xFD).is_none());
    }

    #[test]
    fn targets() {
        let mk = |s| Ipi { kind: INT_INIT, logical_dest: false, level_triggered: false, vector: 0, shorthand: s, dest: 3 };
        assert_eq!(ipi_targets(&mk(0), 0, 4), vec![3]);
        assert_eq!(ipi_targets(&mk(1), 2, 4), vec![2]);
        assert_eq!(ipi_targets(&mk(2), 2, 4), vec![0, 1, 2, 3]);
        assert_eq!(ipi_targets(&mk(3), 2, 4), vec![0, 1, 3]);
    }

    #[test]
    fn delivery_modes() {
        assert_eq!(interrupt_type(4), Some(INT_NMI));
        assert_eq!(interrupt_type(7), None);
    }

    #[test]
    fn cpuid() {
        let d = CpuidRegs { rax: 1, rbx: 0x1234_5678, rcx: u64::MAX, rdx: 0 };
        let r = fixup_cpuid(1, d, 2, 4);
        assert_eq!(r.rcx & ((1 << 3) | (1 << 21) | (1 << 24) | (1 << 31)), 0);
        assert_eq!(r.rbx, 0x0204_5678);
        assert_eq!(r.rdx, (1 << 9) | (1 << 28));
        assert_eq!(fixup_cpuid(1, d, 0, 1).rdx, 1 << 9);
        assert_eq!(fixup_cpuid(0xB, d, 3, 4).rdx, 3);
        let h = fixup_cpuid(0x4000_0003, d, 0, 1);
        assert_eq!((h.rax, h.rbx, h.rcx, h.rdx), (0, 0, 0, 0));
        assert_eq!(fixup_cpuid(7, d, 0, 1), d);
    }
}
