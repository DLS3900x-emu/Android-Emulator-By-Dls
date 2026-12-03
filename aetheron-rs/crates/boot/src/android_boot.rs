//! Parsing of Android boot images (header v3/v4): `boot.img`, `init_boot.img`
//! and `vendor_boot.img`, and assembly of the initrd the way an Android
//! bootloader does it: vendor ramdisk(s) + generic ramdisk + bootconfig trailer.

use aetheron_core::{le, trace};
use std::path::Path;

/// Everything extracted from the Android boot partitions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AndroidBootFiles {
    /// Kernel from `boot.img`.
    pub kernel: Vec<u8>,
    /// Generic ramdisk from `init_boot.img` (or `boot.img` without init_boot).
    pub generic_ramdisk: Vec<u8>,
    /// Concatenated vendor ramdisks (normal-boot ones only).
    pub vendor_ramdisk: Vec<u8>,
    /// `boot.img` header command line.
    pub boot_cmdline: String,
    /// `vendor_boot` header command line.
    pub vendor_cmdline: String,
    /// `vendor_boot` bootconfig section, trailing NULs removed.
    pub vendor_bootconfig: String,
    pub boot_header_version: u32,
    pub vendor_header_version: u32,
}

const BOOT_PAGE: u64 = 4096;
const VENDOR_RAMDISK_TYPE_RECOVERY: u32 = 2;

fn align_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

/// Little-endian u32 at `off`, or 0 when out of range (like the C++ helper).
fn u32_at(v: &[u8], off: u64) -> u32 {
    match usize::try_from(off) {
        Ok(o) if o.checked_add(4).is_some_and(|e| e <= v.len()) => le::u32_at(v, o),
        _ => 0,
    }
}

fn c_string(v: &[u8], off: u64, max: usize) -> String {
    let Ok(off) = usize::try_from(off) else {
        return String::new();
    };
    let tail = v.get(off..).unwrap_or(&[]);
    let tail = &tail[..tail.len().min(max)];
    let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    tail[..end].iter().map(|&b| b as char).collect()
}

fn slice(v: &[u8], off: u64, len: u64) -> Option<&[u8]> {
    if off > v.len() as u64 || len > v.len() as u64 - off {
        return None;
    }
    Some(&v[off as usize..(off + len) as usize])
}

struct ParsedBoot {
    kernel: Vec<u8>,
    ramdisk: Vec<u8>,
    cmdline: String,
    version: u32,
}

/// boot.img / init_boot.img, header version 3 or 4 (fixed 4096-byte pages).
fn parse_boot_image(img: &[u8]) -> Result<ParsedBoot, String> {
    if img.len() < 4096 || &img[..8] != b"ANDROID!" {
        return Err("not an Android boot image (missing ANDROID! magic)".into());
    }
    let version = u32_at(img, 40);
    if version < 3 {
        return Err(format!("boot image header v{version} not supported (need v3/v4)"));
    }
    let ksz = u64::from(u32_at(img, 8));
    let rsz = u64::from(u32_at(img, 12));
    let koff = BOOT_PAGE;
    let roff = koff + align_up(ksz, BOOT_PAGE);
    let kernel = slice(img, koff, ksz).ok_or("kernel section out of bounds")?.to_vec();
    let ramdisk = slice(img, roff, rsz).ok_or("ramdisk section out of bounds")?.to_vec();
    Ok(ParsedBoot { kernel, ramdisk, cmdline: c_string(img, 44, 1536), version })
}

/// vendor_boot.img v3/v4. Sections are page aligned: header, vendor
/// ramdisks, dtb, ramdisk table, bootconfig.
fn parse_vendor_boot(img: &[u8], out: &mut AndroidBootFiles) -> Result<(), String> {
    if img.len() < 4096 || &img[..8] != b"VNDRBOOT" {
        return Err("not a vendor_boot image (missing VNDRBOOT magic)".into());
    }
    let hv = u32_at(img, 8);
    let page = u64::from(u32_at(img, 12));
    if hv < 3 || page == 0 {
        return Err("unsupported vendor_boot header".into());
    }
    out.vendor_header_version = hv;
    let rd_size = u64::from(u32_at(img, 24));
    out.vendor_cmdline = c_string(img, 28, 2048);
    let header_size = u64::from(u32_at(img, 2096));
    let dtb_size = u64::from(u32_at(img, 2100));
    let rd_off = align_up(header_size, page);
    let dtb_off = rd_off + align_up(rd_size, page);
    let all_rd = slice(img, rd_off, rd_size).ok_or("vendor ramdisk out of bounds")?.to_vec();
    if hv < 4 {
        out.vendor_ramdisk = all_rd;
        return Ok(());
    }
    let table_size = u64::from(u32_at(img, 2112));
    let entries = u64::from(u32_at(img, 2116));
    let entry_size = u64::from(u32_at(img, 2120));
    let bc_size = u64::from(u32_at(img, 2124));
    let table_off = dtb_off + align_up(dtb_size, page);
    let bc_off = table_off + align_up(table_size, page);
    if bc_size != 0 {
        let bc = slice(img, bc_off, bc_size).ok_or("vendor bootconfig out of bounds")?;
        let mut s: Vec<u8> = bc.to_vec();
        while s.last() == Some(&0) {
            s.pop();
        }
        out.vendor_bootconfig = s.iter().map(|&b| b as char).collect();
    }
    if entries == 0 {
        out.vendor_ramdisk = all_rd;
        return Ok(());
    }
    for i in 0..entries {
        let e = table_off.saturating_add(i.saturating_mul(entry_size));
        let sz = u64::from(u32_at(img, e));
        let off = u64::from(u32_at(img, e.saturating_add(4)));
        let kind = u32_at(img, e.saturating_add(8));
        let name = c_string(img, e.saturating_add(12), 32);
        let load = kind != VENDOR_RAMDISK_TYPE_RECOVERY;
        trace!(
            "vendor_boot: ramdisk[{i}] '{name}' type {kind} size {sz} {}",
            if load { "(loaded)" } else { "(skipped: recovery)" }
        );
        if !load {
            continue;
        }
        let part = slice(&all_rd, off, sz).ok_or("vendor ramdisk table entry out of bounds")?;
        out.vendor_ramdisk.extend_from_slice(part);
    }
    Ok(())
}

/// Parses already-loaded images. `init_boot` is optional: without it the
/// generic ramdisk comes from `boot` (pre-Android-13 layout).
pub fn load_android_boot_images_from_bytes(
    boot: &[u8],
    init_boot: Option<&[u8]>,
    vendor_boot: &[u8],
) -> Result<AndroidBootFiles, String> {
    let mut out = AndroidBootFiles::default();
    let parsed = parse_boot_image(boot).map_err(|e| format!("boot.img: {e}"))?;
    out.kernel = parsed.kernel;
    out.boot_cmdline = parsed.cmdline;
    out.boot_header_version = parsed.version;
    out.generic_ramdisk = match init_boot {
        Some(ib) => parse_boot_image(ib).map_err(|e| format!("init_boot.img: {e}"))?.ramdisk,
        None => parsed.ramdisk,
    };
    parse_vendor_boot(vendor_boot, &mut out).map_err(|e| format!("vendor_boot.img: {e}"))?;
    if out.kernel.is_empty() || out.generic_ramdisk.is_empty() || out.vendor_ramdisk.is_empty() {
        return Err("a required section (kernel / generic ramdisk / vendor ramdisk) is empty".into());
    }
    trace!(
        "boot: kernel {} KiB (boot hdr v{}), generic ramdisk {} KiB, vendor ramdisk {} KiB (vendor hdr v{})",
        out.kernel.len() >> 10,
        out.boot_header_version,
        out.generic_ramdisk.len() >> 10,
        out.vendor_ramdisk.len() >> 10,
        out.vendor_header_version
    );
    trace!("boot: boot.img cmdline: '{}'", out.boot_cmdline);
    trace!("boot: vendor cmdline: '{}'", out.vendor_cmdline);
    Ok(out)
}

/// Loads and parses the three images from disk. An unreadable `init_boot_img`
/// is not an error; `boot_img` and `vendor_boot_img` are required.
pub fn load_android_boot_images(
    boot_img: &Path,
    init_boot_img: &Path,
    vendor_boot_img: &Path,
) -> Result<AndroidBootFiles, String> {
    let boot = std::fs::read(boot_img).map_err(|_| "cannot read boot.img".to_string())?;
    let init_boot = std::fs::read(init_boot_img).ok();
    let vendor = std::fs::read(vendor_boot_img).map_err(|_| "cannot read vendor_boot.img".to_string())?;
    load_android_boot_images_from_bytes(&boot, init_boot.as_deref(), &vendor)
}

/// Builds the final initrd: vendor ramdisk + generic ramdisk (each 4-byte
/// aligned) + bootconfig block (`params`, size, checksum, `#BOOTCONFIG\n`)
/// as parsed by the kernel's `get_boot_config_from_initrd()`.
pub fn build_initrd_with_bootconfig(f: &AndroidBootFiles, params: &str) -> Vec<u8> {
    let mut rd = Vec::with_capacity(f.vendor_ramdisk.len() + f.generic_ramdisk.len() + params.len() + 64);
    rd.extend_from_slice(&f.vendor_ramdisk);
    rd.resize(rd.len().next_multiple_of(4), 0);
    rd.extend_from_slice(&f.generic_ramdisk);
    rd.resize(rd.len().next_multiple_of(4), 0);
    if params.is_empty() {
        return rd;
    }
    let mut p = params.as_bytes().to_vec();
    if p.last() != Some(&b'\n') {
        p.push(b'\n');
    }
    // NUL padding keeps the size field 4-byte aligned (as AOSP libbootconfig does).
    p.resize(p.len().next_multiple_of(4), 0);
    let size = p.len() as u32;
    let csum = p.iter().fold(0u32, |a, &c| a.wrapping_add(u32::from(c)));
    rd.extend_from_slice(&p);
    rd.extend_from_slice(&size.to_le_bytes());
    rd.extend_from_slice(&csum.to_le_bytes());
    rd.extend_from_slice(b"#BOOTCONFIG\n");
    rd
}

#[cfg(test)]
#[path = "android_boot_tests.rs"]
mod tests;
