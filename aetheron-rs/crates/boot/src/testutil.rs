//! Test-only fixture builders (ports of tests/linux_harness/mkimgs.py).

use std::collections::HashMap;
use std::path::PathBuf;

/// Deterministic pseudo-random bytes (LCG).
pub fn rnd(seed: u64, n: usize) -> Vec<u8> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (s >> 56) as u8
        })
        .collect()
}

pub fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("aetheron-boot-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub fn pad(mut b: Vec<u8>, a: usize) -> Vec<u8> {
    b.resize(b.len().next_multiple_of(a), 0);
    b
}

/// newc cpio archive with a trailer, padded to 512 bytes.
pub fn cpio(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut o = Vec::new();
    let trailer = ("TRAILER!!!", Vec::new());
    for (name, data) in files.iter().map(|(n, d)| (*n, d)).chain(std::iter::once((trailer.0, &trailer.1))) {
        let mut n = name.as_bytes().to_vec();
        n.push(0);
        o.extend_from_slice(b"070701");
        for v in [1, 0o100644, 0, 0, 1, 0, data.len() as u32, 0, 0, 0, 0, n.len() as u32, 0] {
            o.extend_from_slice(format!("{v:08X}").as_bytes());
        }
        o.extend_from_slice(&n);
        o.resize(o.len().next_multiple_of(4), 0);
        o.extend_from_slice(data);
        o.resize(o.len().next_multiple_of(4), 0);
    }
    pad(o, 512)
}

fn lz4_emit(out: &mut Vec<u8>, lit: &[u8], off: usize, ml: usize) {
    let t = (lit.len().min(15) << 4) | if off != 0 { (ml - 4).min(15) } else { 0 };
    out.push(t as u8);
    if lit.len() >= 15 {
        let mut r = lit.len() - 15;
        while r >= 255 {
            out.push(255);
            r -= 255;
        }
        out.push(r as u8);
    }
    out.extend_from_slice(lit);
    if off != 0 {
        out.extend_from_slice(&(off as u16).to_le_bytes());
        if ml - 4 >= 15 {
            let mut r = ml - 4 - 15;
            while r >= 255 {
                out.push(255);
                r -= 255;
            }
            out.push(r as u8);
        }
    }
}

/// Simple greedy LZ4 block encoder (single hash-less table, 64 KiB window).
pub fn lz4_encode_block(s: &[u8]) -> Vec<u8> {
    let (mut out, mut table) = (Vec::new(), HashMap::<[u8; 4], usize>::new());
    let (mut i, mut anchor, n) = (0usize, 0usize, s.len());
    while i + 12 < n {
        let k = [s[i], s[i + 1], s[i + 2], s[i + 3]];
        let c = table.insert(k, i);
        match c {
            Some(c) if i - c <= 65535 => {
                let mut m = 4;
                while i + m + 5 < n && s[c + m] == s[i + m] {
                    m += 1;
                }
                lz4_emit(&mut out, &s[anchor..i], i - c, m);
                i += m;
                anchor = i;
            }
            _ => i += 1,
        }
    }
    lz4_emit(&mut out, &s[anchor..], 0, 0);
    out
}

/// LZ4-legacy frame: magic, then (size, block) pairs of `blk`-byte chunks.
pub fn lz4_legacy(s: &[u8], blk: usize) -> Vec<u8> {
    let mut o = 0x184C_2102u32.to_le_bytes().to_vec();
    for chunk in s.chunks(blk) {
        let b = lz4_encode_block(chunk);
        o.extend_from_slice(&(b.len() as u32).to_le_bytes());
        o.extend_from_slice(&b);
    }
    o
}

/// boot.img / init_boot.img v4 with 4096-byte pages.
pub fn boot_img(kernel: &[u8], ramdisk: &[u8], cmdline: &[u8]) -> Vec<u8> {
    let mut h = b"ANDROID!".to_vec();
    for v in [kernel.len() as u32, ramdisk.len() as u32, 0, 1580 + 4] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    h.extend_from_slice(&[0; 16]);
    h.extend_from_slice(&4u32.to_le_bytes());
    let mut c = cmdline.to_vec();
    c.resize(1536, 0);
    h.extend_from_slice(&c);
    h.extend_from_slice(&0u32.to_le_bytes());
    [pad(h, 4096), pad(kernel.to_vec(), 4096), pad(ramdisk.to_vec(), 4096)].concat()
}

/// vendor_boot.img v4 with the given ramdisk table entries `(data, type, name)`.
pub fn vendor_boot_img(parts: &[(&[u8], u32, &str)], cmdline: &[u8], bootconfig: &[u8]) -> Vec<u8> {
    let rds: Vec<u8> = parts.iter().flat_map(|p| p.0.iter().copied()).collect();
    let mut entries = Vec::new();
    let mut off = 0u32;
    for (data, typ, name) in parts {
        for v in [data.len() as u32, off, *typ] {
            entries.extend_from_slice(&v.to_le_bytes());
        }
        let mut nm = name.as_bytes().to_vec();
        nm.resize(32, 0);
        entries.extend_from_slice(&nm);
        entries.extend_from_slice(&[0; 64]);
        off += data.len() as u32;
    }
    let mut h = b"VNDRBOOT".to_vec();
    for v in [4u32, 4096, 0, 0, rds.len() as u32] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    let mut c = cmdline.to_vec();
    c.resize(2048, 0);
    h.extend_from_slice(&c);
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(&[0; 16]);
    h.extend_from_slice(&2128u32.to_le_bytes());
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(&0u64.to_le_bytes());
    for v in [entries.len() as u32, parts.len() as u32, 108, bootconfig.len() as u32] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    assert_eq!(h.len(), 2128);
    [pad(h, 4096), pad(rds, 4096), pad(entries, 4096), pad(bootconfig.to_vec(), 4096)].concat()
}
