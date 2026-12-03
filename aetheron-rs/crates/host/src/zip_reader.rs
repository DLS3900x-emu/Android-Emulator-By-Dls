//! Minimal .zip reader (stored and deflated entries, zip64) used to unpack
//! .xapk app bundles. Entries are streamed, so large files never have to fit
//! in memory; sizes and CRC-32 are verified.

use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const SIG_EOCD: u32 = 0x0605_4b50;
const SIG_EOCD64: u32 = 0x0606_4b50;
const SIG_LOCATOR64: u32 = 0x0706_4b50;
const SIG_CENTRAL: u32 = 0x0201_4b50;
const SIG_LOCAL: u32 = 0x0403_4b50;
const MAX_CENTRAL_DIR: u64 = 64 << 20;
const IO_BUF: usize = 1 << 16;

#[derive(Clone, Debug, Default)]
pub struct ZipEntry {
    /// As stored, '/' separated.
    pub name: String,
    pub method: u16,
    pub flags: u16,
    pub crc: u32,
    pub comp_size: u64,
    pub size: u64,
    pub header_offset: u64,
}

pub struct ZipReader {
    file: File,
    entries: Vec<ZipEntry>,
}

fn r16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}
fn r32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn r64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

fn crc_table() -> &'static [u32; 256] {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *slot = c;
        }
        t
    })
}

/// Continues a CRC-32 (start with 0).
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    let t = crc_table();
    let mut c = !crc;
    for &b in data {
        c = t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

fn read_at(f: &mut File, off: u64, buf: &mut [u8]) -> bool {
    f.seek(SeekFrom::Start(off)).is_ok() && f.read_exact(buf).is_ok()
}

/// Streams `comp_size` raw-deflate bytes from `f` to `sink`.
fn inflate_stream(f: &mut File, comp_size: u64, sink: &mut dyn FnMut(&[u8]) -> bool) -> bool {
    let mut state = InflateState::new_boxed(DataFormat::Raw);
    let mut inbuf = vec![0u8; IO_BUF];
    let mut outbuf = vec![0u8; IO_BUF];
    let mut left = comp_size;
    while left > 0 {
        let n = left.min(IO_BUF as u64) as usize;
        if f.read_exact(&mut inbuf[..n]).is_err() {
            return false;
        }
        left -= n as u64;
        let mut off = 0;
        loop {
            let r = inflate(&mut state, &inbuf[off..n], &mut outbuf, MZFlush::None);
            off += r.bytes_consumed;
            if r.bytes_written > 0 && !sink(&outbuf[..r.bytes_written]) {
                return false;
            }
            match r.status {
                Ok(MZStatus::StreamEnd) => return true,
                Ok(_) => {
                    if off >= n && r.bytes_written < outbuf.len() {
                        break;
                    }
                }
                Err(MZError::Buf) => {
                    if off < n {
                        return false;
                    }
                    break;
                }
                Err(_) => return false,
            }
        }
    }
    false // input ended before the end of the deflate stream
}

impl ZipReader {
    pub fn open(path: &Path) -> Result<ZipReader, String> {
        let mut f = File::open(path).map_err(|_| "cannot open the file".to_string())?;
        let file_size = f.seek(SeekFrom::End(0)).map_err(|_| "cannot open the file".to_string())?;
        let not_zip = || "not a zip archive".to_string();
        // The end-of-central-directory record sits at the end, before an optional comment.
        let tail_len = file_size.min(65536 + 22) as usize;
        if tail_len < 22 {
            return Err(not_zip());
        }
        let mut tail = vec![0u8; tail_len];
        if !read_at(&mut f, file_size - tail_len as u64, &mut tail) {
            return Err(not_zip());
        }
        let eocd = (0..=tail_len - 22).rev().find(|&i| r32(&tail, i) == SIG_EOCD).ok_or_else(not_zip)?;
        let mut count = r16(&tail, eocd + 10) as u64;
        let mut cd_size = r32(&tail, eocd + 12) as u64;
        let mut cd_offset = r32(&tail, eocd + 16) as u64;
        if count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
            let mut e64 = [0u8; 56];
            let ok = eocd >= 20
                && r32(&tail, eocd - 20) == SIG_LOCATOR64
                && read_at(&mut f, r64(&tail, eocd - 20 + 8), &mut e64)
                && r32(&e64, 0) == SIG_EOCD64;
            if !ok {
                return Err("damaged zip archive (zip64 records)".into());
            }
            count = r64(&e64, 32);
            cd_size = r64(&e64, 40);
            cd_offset = r64(&e64, 48);
        }
        let bad_cd = || "damaged zip archive (central directory)".to_string();
        if cd_size > MAX_CENTRAL_DIR || cd_offset > file_size || cd_size > file_size - cd_offset {
            return Err(bad_cd());
        }
        let mut cd = vec![0u8; cd_size as usize];
        if cd_size != 0 && !read_at(&mut f, cd_offset, &mut cd) {
            return Err(bad_cd());
        }
        let bad_list = || "damaged zip archive (entry list)".to_string();
        let mut entries = Vec::new();
        let mut pos = 0usize;
        for _ in 0..count {
            if pos + 46 > cd.len() || r32(&cd, pos) != SIG_CENTRAL {
                return Err(bad_list());
            }
            let p = pos;
            let name_len = r16(&cd, p + 28) as usize;
            let extra_len = r16(&cd, p + 30) as usize;
            let comment_len = r16(&cd, p + 32) as usize;
            if pos + 46 + name_len + extra_len + comment_len > cd.len() {
                return Err(bad_list());
            }
            let mut e = ZipEntry {
                flags: r16(&cd, p + 8),
                method: r16(&cd, p + 10),
                crc: r32(&cd, p + 16),
                comp_size: r32(&cd, p + 20) as u64,
                size: r32(&cd, p + 24) as u64,
                header_offset: r32(&cd, p + 42) as u64,
                name: String::from_utf8_lossy(&cd[p + 46..p + 46 + name_len]).into_owned(),
            };
            // zip64: 8-byte values replace the fields that hold 0xFFFFFFFF, in this order.
            let x = &cd[p + 46 + name_len..p + 46 + name_len + extra_len];
            let mut xo = 0usize;
            while xo + 4 <= x.len() {
                let id = r16(x, xo);
                let len = r16(x, xo + 2) as usize;
                if xo + 4 + len > x.len() {
                    break;
                }
                if id == 0x0001 {
                    let mut fo = xo + 4;
                    let end = xo + 4 + len;
                    if e.size == 0xFFFF_FFFF && fo + 8 <= end {
                        e.size = r64(x, fo);
                        fo += 8;
                    }
                    if e.comp_size == 0xFFFF_FFFF && fo + 8 <= end {
                        e.comp_size = r64(x, fo);
                        fo += 8;
                    }
                    if e.header_offset == 0xFFFF_FFFF && fo + 8 <= end {
                        e.header_offset = r64(x, fo);
                    }
                }
                xo += 4 + len;
            }
            entries.push(e);
            pos += 46 + name_len + extra_len + comment_len;
        }
        Ok(ZipReader { file: f, entries })
    }

    pub fn entries(&self) -> &[ZipEntry] {
        &self.entries
    }

    /// Streams the entry's uncompressed bytes to `sink` (return false to abort).
    pub fn extract(&mut self, e: &ZipEntry, sink: &mut dyn FnMut(&[u8]) -> bool) -> Result<(), String> {
        if e.flags & 1 != 0 {
            return Err("the archive is password protected".into());
        }
        let damaged = || format!("damaged zip archive ({})", e.name);
        let mut lh = [0u8; 30];
        if !read_at(&mut self.file, e.header_offset, &mut lh) || r32(&lh, 0) != SIG_LOCAL {
            return Err(damaged());
        }
        let data = e.header_offset.saturating_add(30 + r16(&lh, 26) as u64 + r16(&lh, 28) as u64);
        if self.file.seek(SeekFrom::Start(data)).is_err() {
            return Err(damaged());
        }
        let (mut crc, mut written) = (0u32, 0u64);
        let size = e.size;
        let mut checked = |d: &[u8]| {
            crc = crc32(crc, d);
            written += d.len() as u64;
            written <= size && sink(d)
        };
        let ok = match e.method {
            0 => {
                let mut buf = vec![0u8; IO_BUF];
                let mut left = e.comp_size;
                let mut ok = true;
                while left > 0 && ok {
                    let n = left.min(IO_BUF as u64) as usize;
                    ok = self.file.read_exact(&mut buf[..n]).is_ok() && checked(&buf[..n]);
                    left -= n as u64;
                }
                ok
            }
            8 => inflate_stream(&mut self.file, e.comp_size, &mut checked),
            _ => return Err(format!("unsupported compression in the archive ({})", e.name)),
        };
        if !ok || written != e.size || crc != e.crc {
            return Err(format!("damaged or incomplete data in the archive ({})", e.name));
        }
        Ok(())
    }

    pub fn extract_to_file(&mut self, e: &ZipEntry, dst: &Path) -> Result<(), String> {
        let mut out = File::create(dst).map_err(|_| "cannot write a temporary file".to_string())?;
        self.extract(e, &mut |d| out.write_all(d).is_ok())?;
        out.flush().map_err(|_| "cannot write a temporary file (disk full?)".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miniz_oxide::deflate::compress_to_vec;

    struct Part {
        name: &'static str,
        data: Vec<u8>,
        deflate: bool,
    }

    fn build(parts: &[Part]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for p in parts {
            let comp = if p.deflate { compress_to_vec(&p.data, 6) } else { p.data.clone() };
            let off = out.len() as u32;
            let crc = crc32(0, &p.data);
            let method: u16 = if p.deflate { 8 } else { 0 };
            out.extend_from_slice(&SIG_LOCAL.to_le_bytes());
            out.extend_from_slice(&[20, 0, 0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(p.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(p.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(p.name.as_bytes());
            out.extend_from_slice(&comp);
            cd.extend_from_slice(&SIG_CENTRAL.to_le_bytes());
            cd.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&[0; 4]);
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(p.data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(p.name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0; 12]);
            cd.extend_from_slice(&off.to_le_bytes());
            cd.extend_from_slice(p.name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&SIG_EOCD.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(parts.len() as u16).to_le_bytes());
        out.extend_from_slice(&(parts.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    fn rng(n: usize) -> Vec<u8> {
        let mut s = 0x1234_5678u32;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 8) as u8
            })
            .collect()
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("aetheron_zip_{}_{name}", std::process::id()))
    }

    fn parts() -> Vec<Part> {
        let text: Vec<u8> = "Aetheron bundle text. ".repeat(5000).into_bytes();
        let mut mixed = Vec::new();
        for i in 0..40000u32 {
            mixed.push(if i % 7 == 0 { (i >> 3) as u8 } else { b"abcabcabd"[(i % 9) as usize] });
        }
        mixed.extend(rng(30000));
        mixed.extend_from_slice(&mixed.clone()[..20000]);
        vec![
            Part { name: "base.apk", data: (0..70000u32).map(|i| (i * 7) as u8).collect(), deflate: false },
            Part { name: "config.x86_64.apk", data: text, deflate: true },
            Part { name: "config.arm64_v8a.apk", data: mixed, deflate: true },
            Part { name: "Android/obb/com.example.game/main.1.com.example.game.obb", data: rng(100_000), deflate: true },
            Part { name: "empty.apk", data: Vec::new(), deflate: true },
            Part { name: "icon.png", data: rng(5000), deflate: false },
        ]
    }

    fn extract_all(z: &mut ZipReader, name: &str) -> Result<Vec<u8>, String> {
        let e = z.entries().iter().find(|e| e.name == name).cloned().ok_or("missing")?;
        let mut v = Vec::new();
        z.extract(&e, &mut |d| {
            v.extend_from_slice(d);
            true
        })?;
        Ok(v)
    }

    #[test]
    fn reads_stored_and_deflated() {
        let ps = parts();
        let path = tmp("ok.xapk");
        std::fs::write(&path, build(&ps)).unwrap();
        let mut z = ZipReader::open(&path).unwrap();
        assert_eq!(z.entries().len(), 6);
        for p in &ps {
            assert_eq!(extract_all(&mut z, p.name).unwrap(), p.data, "{}", p.name);
        }
        let dst = tmp("out");
        let e = z.entries()[1].clone();
        z.extract_to_file(&e, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), ps[1].data);
        let _ = std::fs::remove_file(&dst);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn detects_damage_and_non_zip() {
        let ps = parts();
        let mut bytes = build(&ps);
        // flip one byte inside the deflated config.x86_64.apk data
        let off = 30 + ps[0].name.len() + ps[0].data.len() + 30 + ps[1].name.len() + 40;
        bytes[off] ^= 0x55;
        let path = tmp("bad.xapk");
        std::fs::write(&path, &bytes).unwrap();
        let mut z = ZipReader::open(&path).unwrap();
        let e = extract_all(&mut z, "config.x86_64.apk").unwrap_err();
        assert!(e.contains("damaged"), "{e}");
        let _ = std::fs::remove_file(&path);

        let odd = tmp("odd.img");
        std::fs::write(&odd, rng(100_000)).unwrap();
        assert!(ZipReader::open(&odd).is_err());
        let _ = std::fs::remove_file(&odd);
        let tiny = tmp("tiny");
        std::fs::write(&tiny, b"PK").unwrap();
        assert!(ZipReader::open(&tiny).is_err());
        let _ = std::fs::remove_file(&tiny);
    }

    #[test]
    fn crc32_known_value() {
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xCBF4_3926);
    }
}
