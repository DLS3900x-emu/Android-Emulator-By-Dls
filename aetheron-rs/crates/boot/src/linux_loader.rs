//! Linux x86 boot protocol (32-bit entry): places the bzImage payload, boot
//! parameters, command line, initrd, E820 map and a flat GDT in guest memory.

use aetheron_core::{le, trace, GuestMemory};

/// Fixed guest-physical addresses used by the loader.
pub struct LinuxBootLayout;

impl LinuxBootLayout {
    pub const GDT_GPA: u64 = 0x1000;
    pub const BOOT_PARAMS_GPA: u64 = 0x10000;
    pub const CMDLINE_GPA: u64 = 0x20000;
    pub const MP_TABLE_GPA: u64 = 0xF0000;
    pub const KERNEL_GPA: u64 = 0x100000;
    /// Start of RAM above the PCI hole.
    pub const HIGH_RAM_BASE: u64 = 0x1_0000_0000;
}

/// Sizes of the guest RAM regions (low from 0, high from 4 GiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLayout {
    pub low_size: u64,
    pub high_size: u64,
}

/// Where everything ended up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinuxBootResult {
    /// `code32_start`: 32-bit protected-mode entry point.
    pub entry_gpa: u64,
    pub boot_params_gpa: u64,
    pub gdt_gpa: u64,
    pub initrd_gpa: u64,
    pub initrd_size: u64,
}

// Offsets inside struct boot_params / setup_header (arch/x86/include/uapi/asm/bootparam.h)
const E820_ENTRIES: usize = 0x1E8;
const SETUP_HEADER: usize = 0x1F1;
const SETUP_SECTS: usize = 0x1F1;
const BOOT_FLAG: usize = 0x1FE;
const HEADER_MAGIC: usize = 0x202;
const VERSION: usize = 0x206;
const TYPE_OF_LOADER: usize = 0x210;
const LOADFLAGS: usize = 0x211;
const CODE32_START: usize = 0x214;
const RAMDISK_IMAGE: usize = 0x218;
const RAMDISK_SIZE: usize = 0x21C;
const HEAP_END_PTR: usize = 0x224;
const CMD_LINE_PTR: usize = 0x228;
const INITRD_ADDR_MAX: usize = 0x22C;
const CMDLINE_SIZE: usize = 0x238;
const E820_TABLE: usize = 0x2D0;
const BOOT_PARAMS_SIZE: usize = 0x1000;
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;
const KERNEL_RESERVED_END: u64 = 0x1000_0000; // keep 256 MiB for the decompressed kernel

fn put(mem: &dyn GuestMemory, gpa: u64, data: &[u8], what: &str) -> Result<(), String> {
    if mem.write(gpa, data) {
        Ok(())
    } else {
        Err(format!("{what} does not fit in guest memory at 0x{gpa:x}"))
    }
}

/// Loads a bzImage (boot protocol >= 2.12) and `initrd` into guest memory.
///
/// The initrd goes as high as possible below `initrd_addr_max` and low RAM,
/// aligned down to 1 MiB.
pub fn load_linux(
    mem: &dyn GuestMemory,
    layout: &MemoryLayout,
    bzimage: &[u8],
    initrd: &[u8],
    cmdline: &str,
) -> Result<LinuxBootResult, String> {
    let k = bzimage;
    if k.len() < 0x1000 || le::u32_at(k, HEADER_MAGIC) != 0x5372_6448 || le::u16_at(k, BOOT_FLAG) != 0xAA55 {
        return Err("kernel is not an x86 bzImage".into());
    }
    let version = le::u16_at(k, VERSION);
    if version < 0x020C {
        return Err("boot protocol too old".into());
    }
    let setup_sects = if k[SETUP_SECTS] != 0 { u64::from(k[SETUP_SECTS]) } else { 4 };
    let setup_bytes = (setup_sects + 1) * 512;
    if setup_bytes >= k.len() as u64 {
        return Err("bad setup_sects".into());
    }
    let pm_size = k.len() as u64 - setup_bytes;
    let low_end = layout.low_size;

    if LinuxBootLayout::KERNEL_GPA + pm_size > low_end {
        return Err("kernel does not fit in RAM".into());
    }
    put(mem, LinuxBootLayout::KERNEL_GPA, &k[setup_bytes as usize..], "kernel")?;

    let mut bp = vec![0u8; BOOT_PARAMS_SIZE];
    // Copy the setup header exactly as long as the kernel declares it.
    let hdr_end = 0x202 + usize::from(k[0x201]);
    bp[SETUP_HEADER..hdr_end].copy_from_slice(&k[SETUP_HEADER..hdr_end]);
    bp[TYPE_OF_LOADER] = 0xFF; // undefined/other bootloader
    bp[LOADFLAGS] |= 0x01 | 0x80; // LOADED_HIGH | CAN_USE_HEAP
    le::put_u16(&mut bp, HEAP_END_PTR, 0xFE00);
    le::put_u32(&mut bp, CODE32_START, LinuxBootLayout::KERNEL_GPA as u32);

    let mut cmdline_max = le::u32_at(&bp, CMDLINE_SIZE) as usize;
    if cmdline_max == 0 {
        cmdline_max = 255;
    }
    if cmdline.len() > cmdline_max {
        return Err(format!("kernel command line too long ({} > {cmdline_max})", cmdline.len()));
    }
    let mut cl = cmdline.as_bytes().to_vec();
    cl.push(0);
    put(mem, LinuxBootLayout::CMDLINE_GPA, &cl, "command line")?;
    le::put_u32(&mut bp, CMD_LINE_PTR, LinuxBootLayout::CMDLINE_GPA as u32);

    let mut result = LinuxBootResult {
        entry_gpa: LinuxBootLayout::KERNEL_GPA,
        boot_params_gpa: LinuxBootLayout::BOOT_PARAMS_GPA,
        gdt_gpa: LinuxBootLayout::GDT_GPA,
        ..Default::default()
    };

    if !initrd.is_empty() {
        let size = initrd.len() as u64;
        let max_addr = (u64::from(le::u32_at(&bp, INITRD_ADDR_MAX)) + 1).min(low_end);
        let addr = max_addr
            .checked_sub(size)
            .map(|a| a & !0xF_FFFF)
            .filter(|&a| size < max_addr && a >= KERNEL_RESERVED_END)
            .ok_or("initrd too large for low memory")?;
        put(mem, addr, initrd, "initrd")?;
        le::put_u32(&mut bp, RAMDISK_IMAGE, addr as u32);
        le::put_u32(&mut bp, RAMDISK_SIZE, initrd.len() as u32);
        result.initrd_gpa = addr;
        result.initrd_size = size;
    }

    // E820 map: exactly what is mapped as RAM.
    let mut map = vec![
        (0x0u64, 0x9F000u64, E820_RAM),
        (0x9F000, 0x100000 - 0x9F000, E820_RESERVED), // EBDA, VGA hole, BIOS area (MP table)
        (0x100000, low_end - 0x100000, E820_RAM),
    ];
    if layout.high_size != 0 {
        map.push((LinuxBootLayout::HIGH_RAM_BASE, layout.high_size, E820_RAM));
    }
    for (i, &(addr, size, kind)) in map.iter().enumerate() {
        let e = E820_TABLE + i * 20;
        le::put_u64(&mut bp, e, addr);
        le::put_u64(&mut bp, e + 8, size);
        le::put_u32(&mut bp, e + 16, kind);
    }
    bp[E820_ENTRIES] = map.len() as u8;
    put(mem, LinuxBootLayout::BOOT_PARAMS_GPA, &bp, "boot params")?;

    // Flat GDT for the 32-bit entry: 0x10 = code, 0x18 = data.
    let mut gdt = [0u8; 32];
    le::put_u64(&mut gdt, 16, 0x00CF_9B00_0000_FFFF);
    le::put_u64(&mut gdt, 24, 0x00CF_9300_0000_FFFF);
    put(mem, LinuxBootLayout::GDT_GPA, &gdt, "GDT")?;

    trace!(
        "linux: boot protocol {}.{:02}, kernel {} KiB at 0x{:x}, initrd {} KiB at 0x{:x}, cmdline {} bytes",
        version >> 8,
        version & 0xFF,
        pm_size >> 10,
        LinuxBootLayout::KERNEL_GPA,
        result.initrd_size >> 10,
        result.initrd_gpa,
        cmdline.len()
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::rnd;
    use aetheron_core::VecMemory;

    const MIB: u64 = 1 << 20;

    /// Minimal bzImage: 4 setup sectors (+ boot sector), then a payload.
    fn bzimage(version: u16, payload: usize) -> Vec<u8> {
        let mut k = vec![0u8; 5 * 512];
        k[0x1F1] = 4;
        k[0x1FE..0x200].copy_from_slice(&0xAA55u16.to_le_bytes());
        k[0x202..0x206].copy_from_slice(b"HdrS");
        k[0x206..0x208].copy_from_slice(&version.to_le_bytes());
        k[0x201] = 0x6A; // jump length: header ends at 0x26C
        k[0x211] = 0x02;
        k[0x22C..0x230].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        k[0x238..0x23C].copy_from_slice(&2048u32.to_le_bytes());
        k.extend(rnd(11, payload));
        k
    }

    fn layout() -> MemoryLayout {
        MemoryLayout { low_size: 512 * MIB, high_size: 256 * MIB }
    }

    #[test]
    fn places_everything() {
        let mem = VecMemory::new(512 << 20);
        let k = bzimage(0x020F, 20000);
        let initrd = rnd(12, 100_000);
        let r = load_linux(&mem, &layout(), &k, &initrd, "console=ttyS0 bootconfig").unwrap();
        assert_eq!(r.entry_gpa, 0x100000);
        assert_eq!(r.boot_params_gpa, 0x10000);
        assert_eq!(r.gdt_gpa, 0x1000);

        let mut payload = vec![0u8; 20000];
        assert!(mem.read(0x100000, &mut payload));
        assert_eq!(payload, k[5 * 512..]);

        let mut cl = vec![0u8; 25];
        assert!(mem.read(0x20000, &mut cl));
        assert_eq!(&cl[..24], b"console=ttyS0 bootconfig");
        assert_eq!(cl[24], 0);

        let mut bp = vec![0u8; 0x1000];
        assert!(mem.read(0x10000, &mut bp));
        assert_eq!(bp[0x210], 0xFF);
        assert_eq!(bp[0x211], 0x02 | 0x81);
        assert_eq!(le::u16_at(&bp, 0x224), 0xFE00);
        assert_eq!(le::u32_at(&bp, 0x214), 0x100000);
        assert_eq!(le::u32_at(&bp, 0x228), 0x20000);
        assert_eq!(&bp[0x202..0x206], b"HdrS");
        assert_eq!(le::u32_at(&bp, 0x21C), 100_000);
        let ri = u64::from(le::u32_at(&bp, 0x218));
        assert_eq!(ri, r.initrd_gpa);
        assert_eq!(ri, 511 * MIB); // top of low RAM, 1 MiB aligned
        assert_eq!(r.initrd_size, 100_000);
        let mut got = vec![0u8; initrd.len()];
        assert!(mem.read(ri, &mut got));
        assert_eq!(got, initrd);

        assert_eq!(bp[0x1E8], 4);
        let e = |i: usize| {
            let o = 0x2D0 + i * 20;
            (le::u64_at(&bp, o), le::u64_at(&bp, o + 8), le::u32_at(&bp, o + 16))
        };
        assert_eq!(e(0), (0, 0x9F000, 1));
        assert_eq!(e(1), (0x9F000, 0x61000, 2));
        assert_eq!(e(2), (0x100000, 511 * MIB, 1));
        assert_eq!(e(3), (0x1_0000_0000, 256 * MIB, 1));

        assert_eq!(mem.read_u64(0x1000), Some(0));
        assert_eq!(mem.read_u64(0x1008), Some(0));
        assert_eq!(mem.read_u64(0x1010), Some(0x00CF_9B00_0000_FFFF));
        assert_eq!(mem.read_u64(0x1018), Some(0x00CF_9300_0000_FFFF));
    }

    #[test]
    fn respects_initrd_addr_max_and_no_high_ram() {
        let mem = VecMemory::new(512 << 20);
        let mut k = bzimage(0x020C, 4096);
        k[0x22C..0x230].copy_from_slice(&(0x3FFF_FFFFu32).to_le_bytes());
        let initrd = rnd(13, 5000);
        let l = MemoryLayout { low_size: 512 * MIB, high_size: 0 };
        let r = load_linux(&mem, &l, &k, &initrd, "").unwrap();
        assert_eq!(r.initrd_gpa, 1024 * MIB.min(512) - MIB); // clamped to low RAM
        let l = MemoryLayout { low_size: 2048 * MIB, high_size: 0 };
        let mem = VecMemory::new(1 << 20);
        // Memory too small to hold the placement: reported, not panicked.
        assert!(load_linux(&mem, &l, &k, &initrd, "").unwrap_err().contains("does not fit"));
        let mut bp = [0u8; 4];
        let mem = VecMemory::new(512 << 20);
        let l = MemoryLayout { low_size: 512 * MIB, high_size: 0 };
        load_linux(&mem, &l, &k, &initrd, "x").unwrap();
        assert!(mem.read(0x10000 + 0x1E8, &mut bp[..1]));
        assert_eq!(bp[0], 3);
    }

    #[test]
    fn rejects_bad_input() {
        let mem = VecMemory::new(512 << 20);
        let l = layout();
        let ok = bzimage(0x020F, 4096);
        assert!(load_linux(&mem, &l, &[0u8; 100], &[], "").unwrap_err().contains("not an x86 bzImage"));
        let mut bad = ok.clone();
        bad[0x202] = b'X';
        assert!(load_linux(&mem, &l, &bad, &[], "").is_err());
        assert_eq!(load_linux(&mem, &l, &bzimage(0x020B, 4096), &[], "").unwrap_err(), "boot protocol too old");
        let mut bad = ok.clone();
        bad[0x1F1] = 200;
        assert_eq!(load_linux(&mem, &l, &bad, &[], "").unwrap_err(), "bad setup_sects");
        let tiny = MemoryLayout { low_size: 2 * MIB, high_size: 0 };
        assert_eq!(
            load_linux(&mem, &tiny, &bzimage(0x020F, 3 * MIB as usize), &[], "").unwrap_err(),
            "kernel does not fit in RAM"
        );
        let long = "a".repeat(2049);
        assert!(load_linux(&mem, &l, &ok, &[], &long).unwrap_err().contains("too long"));
        let huge = vec![0u8; 600 * MIB as usize];
        assert_eq!(load_linux(&mem, &l, &ok, &huge, "").unwrap_err(), "initrd too large for low memory");
        // Below the 256 MiB kernel reserve.
        let big = vec![0u8; 300 * MIB as usize];
        assert_eq!(load_linux(&mem, &l, &ok, &big, "").unwrap_err(), "initrd too large for low memory");
    }

    #[test]
    fn zero_setup_sects_means_four() {
        let mem = VecMemory::new(512 << 20);
        let mut k = bzimage(0x020F, 1000);
        k[0x1F1] = 0;
        load_linux(&mem, &layout(), &k, &[], "").unwrap();
        let mut first = [0u8; 8];
        assert!(mem.read(0x100000, &mut first));
        assert_eq!(first, k[5 * 512..5 * 512 + 8]);
    }
}
