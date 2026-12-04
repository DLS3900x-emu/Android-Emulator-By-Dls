//! Finds a logical partition (e.g. `system`) inside an Android disk image: a GPT
//! disk with a `super` partition (Google emulator system.img) or a raw super.img.
//! Only the LP metadata of slot 0 with linear extents is understood.

use std::io::{Read, Seek, SeekFrom};

const LP_GEOMETRY_MAGIC: u32 = 0x616c_4467;
const LP_HEADER_MAGIC: u32 = 0x414C_5030;
const LP_RESERVED: u64 = 4096;
const LP_GEOMETRY_SIZE: u64 = 4096;

/// A contiguous byte range inside the image file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub offset: u64,
    pub size: u64,
}

fn read_at<R: Read + Seek>(r: &mut R, off: u64, buf: &mut [u8]) -> bool {
    r.seek(SeekFrom::Start(off)).is_ok() && r.read_exact(buf).is_ok()
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Offset of the super partition: 0 for a raw super.img, else the GPT entry named "super".
fn find_super<R: Read + Seek>(r: &mut R) -> Result<u64, String> {
    let mut geo = [0u8; 4];
    if read_at(r, LP_RESERVED, &mut geo) && u32::from_le_bytes(geo) == LP_GEOMETRY_MAGIC {
        return Ok(0);
    }
    let mut hdr = [0u8; 92];
    if !read_at(r, 512, &mut hdr) || &hdr[..8] != b"EFI PART" {
        return Err("not an Android system image (no partition table and no dynamic partitions)".into());
    }
    let lba = u64_at(&hdr, 72);
    let count = u32_at(&hdr, 80);
    let esz = u32_at(&hdr, 84);
    if !(128..=4096).contains(&esz) || count > 1024 {
        return Err("damaged partition table".into());
    }
    let mut e = vec![0u8; esz as usize];
    for i in 0..count as u64 {
        let Some(off) = lba.checked_mul(512).and_then(|o| o.checked_add(i * esz as u64)) else { break };
        if !read_at(r, off, &mut e) {
            break;
        }
        let first = u64_at(&e, 32);
        if first == 0 {
            continue;
        }
        let mut name = String::new();
        for k in 0..36 {
            let c = u16::from_le_bytes([e[56 + k * 2], e[57 + k * 2]]);
            if c == 0 {
                break;
            }
            name.push(if c < 128 { c as u8 as char } else { '?' });
        }
        if name == "super" || name == "super_a" {
            return first.checked_mul(512).ok_or_else(|| "damaged partition table".to_string());
        }
    }
    Err("the image has no 'super' partition".into())
}

/// Returns the byte ranges that make up logical partition `want` (also `want_a`).
pub fn find_logical_partition<R: Read + Seek>(r: &mut R, want: &str) -> Result<Vec<ByteRange>, String> {
    let base = find_super(r)?;
    let mut geo = vec![0u8; LP_GEOMETRY_SIZE as usize];
    if !read_at(r, base + LP_RESERVED, &mut geo) || u32_at(&geo, 0) != LP_GEOMETRY_MAGIC {
        return Err("dynamic partition metadata not found".into());
    }
    let meta = base + LP_RESERVED + 2 * LP_GEOMETRY_SIZE;
    let mut h = [0u8; 256];
    if !read_at(r, meta, &mut h) || u32_at(&h, 0) != LP_HEADER_MAGIC {
        return Err("dynamic partition header not found".into());
    }
    let header_size = u32_at(&h, 8) as u64;
    let tables_size = u32_at(&h, 44) as usize;
    if header_size > h.len() as u64 || tables_size > (64 << 20) {
        return Err("dynamic partition header is damaged".into());
    }
    let (p_off, p_num, p_sz) = (u32_at(&h, 80) as u64, u32_at(&h, 84) as u64, u32_at(&h, 88) as u64);
    let (e_off, e_num, e_sz) = (u32_at(&h, 92) as u64, u32_at(&h, 96) as u64, u32_at(&h, 100) as u64);
    let mut t = vec![0u8; tables_size];
    if !read_at(r, meta + header_size, &mut t) {
        return Err("cannot read dynamic partition tables".into());
    }
    let inside = |o: u64, n: u64| o + n <= t.len() as u64;
    let want_a = format!("{want}_a");
    for i in 0..p_num {
        let pe = p_off + i * p_sz;
        if p_sz < 52 || !inside(pe, 52) {
            break;
        }
        let raw = &t[pe as usize..pe as usize + 36];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(36);
        let name = String::from_utf8_lossy(&raw[..end]);
        if name != want && name != want_a {
            continue;
        }
        let first = u32_at(&t, pe as usize + 40) as u64;
        let num = u32_at(&t, pe as usize + 44) as u64;
        let mut ranges = Vec::new();
        for k in 0..num {
            let ee = e_off + (first + k) * e_sz;
            if first + k >= e_num || e_sz < 24 || !inside(ee, 24) {
                return Err("dynamic partition extent table is damaged".into());
            }
            let ee = ee as usize;
            let sectors = u64_at(&t, ee);
            let ty = u32_at(&t, ee + 8);
            let data = u64_at(&t, ee + 12);
            if ty != 0 {
                return Err(format!("unsupported (non-linear) extent in partition {want}"));
            }
            let (Some(offset), Some(size)) =
                (data.checked_mul(512).and_then(|d| d.checked_add(base)), sectors.checked_mul(512))
            else {
                return Err("dynamic partition extent table is damaged".into());
            };
            ranges.push(ByteRange { offset, size });
        }
        if ranges.is_empty() {
            return Err(format!("partition {want} is empty"));
        }
        return Ok(ranges);
    }
    Err(format!("the image has no '{want}' partition"))
}

/// Value of `key` in build.prop text (the last assignment wins; empty if absent).
pub fn build_prop(text: &str, key: &str) -> String {
    let mut value = String::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix(key).and_then(|r| r.strip_prefix('=')) {
            value = v.to_string();
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// LP metadata at `base` with a 2-extent "system_a" and a 1-extent "vendor".
    fn lp(img: &mut Vec<u8>, base: usize, ext_type: u32) {
        let need = base + 4096 * 4;
        if img.len() < need {
            img.resize(need, 0);
        }
        img[base + 4096..base + 4100].copy_from_slice(&LP_GEOMETRY_MAGIC.to_le_bytes());
        let m = base + 4096 * 3;
        let mut h = vec![0u8; 128];
        h[0..4].copy_from_slice(&LP_HEADER_MAGIC.to_le_bytes());
        h[8..12].copy_from_slice(&128u32.to_le_bytes());
        let parts: [(&str, u32, u32); 2] = [("system_a", 0, 2), ("vendor", 2, 1)];
        let exts: [(u64, u64); 3] = [(8, 100), (16, 300), (4, 500)];
        let et = 2 * 52u32;
        let tables = 2 * 52 + 3 * 24;
        h[44..48].copy_from_slice(&(tables as u32).to_le_bytes());
        for (o, v) in [(80, 0u32), (84, 2), (88, 52), (92, et), (96, 3), (100, 24)] {
            h[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mut t = vec![0u8; tables];
        for (i, (n, f, c)) in parts.iter().enumerate() {
            t[i * 52..i * 52 + n.len()].copy_from_slice(n.as_bytes());
            t[i * 52 + 40..i * 52 + 44].copy_from_slice(&f.to_le_bytes());
            t[i * 52 + 44..i * 52 + 48].copy_from_slice(&c.to_le_bytes());
        }
        for (i, (s, d)) in exts.iter().enumerate() {
            let o = et as usize + i * 24;
            t[o..o + 8].copy_from_slice(&s.to_le_bytes());
            t[o + 8..o + 12].copy_from_slice(&ext_type.to_le_bytes());
            t[o + 12..o + 20].copy_from_slice(&d.to_le_bytes());
        }
        img[m..m + 128].copy_from_slice(&h);
        img[m + 128..m + 128 + tables].copy_from_slice(&t);
    }

    fn gpt(img: &mut Vec<u8>, name: &str, first_lba: u64) {
        img.resize(img.len().max(512 * 40), 0);
        img[512..520].copy_from_slice(b"EFI PART");
        img[512 + 72..512 + 80].copy_from_slice(&2u64.to_le_bytes());
        img[512 + 80..512 + 84].copy_from_slice(&4u32.to_le_bytes());
        img[512 + 84..512 + 88].copy_from_slice(&128u32.to_le_bytes());
        let e = 1024 + 128;
        img[e + 32..e + 40].copy_from_slice(&first_lba.to_le_bytes());
        for (k, c) in name.encode_utf16().enumerate() {
            img[e + 56 + k * 2..e + 58 + k * 2].copy_from_slice(&c.to_le_bytes());
        }
    }

    #[test]
    fn raw_super() {
        let mut img = Vec::new();
        lp(&mut img, 0, 0);
        let r = find_logical_partition(&mut Cursor::new(img), "system").unwrap();
        assert_eq!(r, vec![ByteRange { offset: 100 * 512, size: 8 * 512 }, ByteRange { offset: 300 * 512, size: 16 * 512 }]);
    }

    #[test]
    fn gpt_super_offset() {
        let mut img = Vec::new();
        gpt(&mut img, "super", 64);
        lp(&mut img, 64 * 512, 0);
        let mut c = Cursor::new(img);
        let r = find_logical_partition(&mut c, "vendor").unwrap();
        assert_eq!(r, vec![ByteRange { offset: 64 * 512 + 500 * 512, size: 4 * 512 }]);
        assert!(find_logical_partition(&mut c, "product").unwrap_err().contains("no 'product'"));
    }

    #[test]
    fn errors() {
        let mut img = vec![0u8; 8192];
        assert!(find_logical_partition(&mut Cursor::new(img.clone()), "system").unwrap_err().contains("not an Android"));
        gpt(&mut img, "userdata", 64);
        assert!(find_logical_partition(&mut Cursor::new(img.clone()), "system").unwrap_err().contains("no 'super'"));
        let mut bad = img.clone();
        bad[512 + 84..512 + 88].copy_from_slice(&8u32.to_le_bytes());
        assert!(find_logical_partition(&mut Cursor::new(bad), "system").unwrap_err().contains("damaged partition table"));

        let mut lin = Vec::new();
        lp(&mut lin, 0, 1);
        assert!(find_logical_partition(&mut Cursor::new(lin), "system").unwrap_err().contains("non-linear"));

        let mut nohdr = Vec::new();
        lp(&mut nohdr, 0, 0);
        nohdr[4096 * 3] = 0;
        assert!(find_logical_partition(&mut Cursor::new(nohdr), "system").unwrap_err().contains("header not found"));

        let mut ext = Vec::new();
        lp(&mut ext, 0, 0);
        let m = 4096 * 3;
        ext[m + 96..m + 100].copy_from_slice(&1u32.to_le_bytes());
        assert!(find_logical_partition(&mut Cursor::new(ext), "system").unwrap_err().contains("extent table"));

        let mut big = Vec::new();
        lp(&mut big, 0, 0);
        big[4096 * 3 + 44..4096 * 3 + 48].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(find_logical_partition(&mut Cursor::new(big), "system").unwrap_err().contains("damaged"));
    }

    #[test]
    fn props() {
        let t = "a=1\r\nro.build.version.sdk=34\nro.build.version.sdk=35\nro.build.version.sdkx=9\n";
        assert_eq!(build_prop(t, "ro.build.version.sdk"), "35");
        assert_eq!(build_prop(t, "missing"), "");
    }
}
