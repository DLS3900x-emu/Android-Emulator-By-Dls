//! Ramdisk inspection: list the files of an LZ4-legacy or newc cpio ramdisk,
//! detect a partition image's filesystem and pick the matching fstab.

use aetheron_core::le;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const LZ4_LEGACY_MAGIC: u32 = 0x184C_2102;
const MAX_UNPACKED: usize = 512 << 20;

/// Container format of a ramdisk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RamdiskFormat {
    Cpio,
    Lz4Legacy,
    Unknown,
}

impl RamdiskFormat {
    /// Name used in logs (`cpio`, `lz4-legacy`, `unknown`).
    pub fn as_str(self) -> &'static str {
        match self {
            RamdiskFormat::Cpio => "cpio",
            RamdiskFormat::Lz4Legacy => "lz4-legacy",
            RamdiskFormat::Unknown => "unknown",
        }
    }
}

/// Result of [`list_ramdisk_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamdiskListing {
    pub format: RamdiskFormat,
    pub files: Vec<String>,
}

/// Decodes one LZ4 block, appending to `out`; false on malformed input.
fn lz4_block(src: &[u8], out: &mut Vec<u8>) -> bool {
    let n = src.len();
    let mut i = 0;
    while i < n {
        let token = src[i];
        i += 1;
        let mut lit = usize::from(token >> 4);
        if lit == 15 {
            loop {
                let Some(&b) = src.get(i) else { return false };
                i += 1;
                lit += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        if lit > n - i {
            return false;
        }
        out.extend_from_slice(&src[i..i + lit]);
        i += lit;
        if i >= n {
            break; // the last sequence has literals only
        }
        if n - i < 2 {
            return false;
        }
        let offset = usize::from(src[i]) | (usize::from(src[i + 1]) << 8);
        i += 2;
        let mut len = usize::from(token & 15);
        if len == 15 {
            loop {
                let Some(&b) = src.get(i) else { return false };
                i += 1;
                len += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        len += 4;
        if offset == 0 || offset > out.len() || out.len() + len > MAX_UNPACKED {
            return false;
        }
        let from = out.len() - offset;
        for k in 0..len {
            out.push(out[from + k]); // may overlap
        }
    }
    true
}

/// Unpacks consecutive LZ4-legacy frames (vendor ramdisk fragments are
/// compressed separately and concatenated). A damaged tail is tolerated as
/// long as something was decoded.
fn unpack_lz4_legacy(input: &[u8], out: &mut Vec<u8>) -> bool {
    let mut pos = 0;
    while pos + 4 <= input.len() {
        let v = le::u32_at(input, pos);
        pos += 4;
        if v == LZ4_LEGACY_MAGIC || v == 0 {
            continue; // frame magic, or padding between fragments
        }
        let v = v as usize;
        if v > input.len() - pos {
            return !out.is_empty();
        }
        if !lz4_block(&input[pos..pos + v], out) {
            return !out.is_empty();
        }
        pos += v;
    }
    true
}

fn hex8(p: &[u8]) -> Option<u32> {
    p.iter().take(8).try_fold(0u32, |v, &c| {
        let d = char::from(c).to_digit(16)?;
        Some((v << 4) | d)
    })
}

fn list_cpio(d: &[u8], files: &mut Vec<String>) {
    let mut pos = 0usize;
    while pos + 110 <= d.len() {
        if &d[pos..pos + 6] != b"070701" && &d[pos..pos + 6] != b"070702" {
            pos += 1; // zero padding between concatenated archives
            continue;
        }
        let (Some(filesize), Some(namesize)) = (hex8(&d[pos + 54..pos + 62]), hex8(&d[pos + 94..pos + 102])) else {
            return;
        };
        let (filesize, namesize) = (filesize as usize, namesize as usize);
        if namesize == 0 || namesize > d.len() - pos - 110 {
            return;
        }
        let name = String::from_utf8_lossy(&d[pos + 110..pos + 110 + namesize - 1]).into_owned();
        let data = (pos + 110 + namesize + 3) & !3;
        if data > d.len() || filesize > d.len() - data {
            return;
        }
        if name != "TRAILER!!!" && name != "." {
            files.push(name);
        }
        pos = (data + filesize + 3) & !3;
    }
}

/// Lists the files of a ramdisk: concatenated LZ4-legacy frames holding cpio
/// archives, or plain newc cpio. Anything else yields `Unknown` and no files.
pub fn list_ramdisk_files(ramdisk: &[u8]) -> RamdiskListing {
    let mut files = Vec::new();
    let mut format = RamdiskFormat::Unknown;
    if ramdisk.len() >= 6 {
        if le::u32_at(ramdisk, 0) == LZ4_LEGACY_MAGIC {
            format = RamdiskFormat::Lz4Legacy;
            let mut raw = Vec::new();
            if unpack_lz4_legacy(ramdisk, &mut raw) {
                list_cpio(&raw, &mut files);
            }
        } else if &ramdisk[..4] == b"0707" {
            format = RamdiskFormat::Cpio;
            list_cpio(ramdisk, &mut files);
        }
    }
    RamdiskListing { format, files }
}

/// Reads the superblock at offset 1024 of a partition image and returns
/// `"f2fs"`, `"ext4"` or an empty string when unreadable or unrecognized.
pub fn detect_filesystem(image_path: &Path) -> String {
    let Ok(mut f) = std::fs::File::open(image_path) else {
        return String::new();
    };
    let mut sb = [0u8; 128];
    if f.seek(SeekFrom::Start(1024)).is_err() {
        return String::new();
    }
    let mut n = 0;
    while n < sb.len() {
        match f.read(&mut sb[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    if n < 64 {
        return String::new();
    }
    if le::u32_at(&sb, 0) == 0xF2F5_2010 {
        "f2fs".into()
    } else if sb[56] == 0x53 && sb[57] == 0xEF {
        "ext4".into()
    } else {
        String::new()
    }
}

/// Picks the `fstab.<suffix>` whose suffix best matches the userdata
/// filesystem (name +2, `hctr2` +1). Empty `userdata_fs` means `f2fs`.
/// Returns an empty string when there is no fstab.
pub fn choose_fstab_suffix(files: &[String], userdata_fs: &str) -> String {
    let fs = if userdata_fs.is_empty() { "f2fs" } else { userdata_fs };
    let mut best = "";
    let mut best_score = -1;
    for path in files {
        let base = path.rsplit('/').next().unwrap_or(path);
        let Some(suffix) = base.strip_prefix("fstab.") else { continue };
        if suffix.is_empty() {
            continue;
        }
        // Cuttlefish names them cf.<fs>.<mode>; hctr2 is its default mode on x86_64.
        let score = if suffix.contains(fs) { 2 } else { 0 } + i32::from(suffix.contains("hctr2"));
        if score > best_score {
            best_score = score;
            best = suffix;
        }
    }
    best.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    fn files() -> Vec<String> {
        let a1 = cpio(&[
            ("first_stage_ramdisk/fstab.cf.ext4.hctr2", vec![b'x'; 40]),
            ("first_stage_ramdisk/fstab.cf.f2fs.cts", vec![b'y'; 33]),
            ("lib/modules/big.ko", [b"abcdefgh".repeat(5000), rnd(1, 3000), b"abcdefgh".repeat(100)].concat()),
        ]);
        let a2 = cpio(&[("first_stage_ramdisk/fstab.cf.f2fs.hctr2", vec![b'z'; 77]), ("init", rnd(2, 999))]);
        let rd = [lz4_legacy(&a1, 30000), lz4_legacy(&a2, 8 << 20)].concat();
        let l = list_ramdisk_files(&rd);
        assert_eq!(l.format, RamdiskFormat::Lz4Legacy);
        l.files
    }

    #[test]
    fn lz4_two_frames_listing() {
        let f = files();
        assert_eq!(f.len(), 5);
        assert_eq!(f[2], "lib/modules/big.ko");
        assert_eq!(f[4], "init");
    }

    #[test]
    fn lz4_roundtrip_beyond_window() {
        // Matches farther than 64 KiB cannot be encoded, so literals dominate
        // here, with a short repeated run at the end and a long overlap.
        let mut data = rnd(7, 70000);
        data.extend(b"abcdefgh".repeat(1000));
        data.extend_from_slice(&rnd(7, 70000)[..100]);
        data.extend(vec![0u8; 5000]);
        for blk in [8 << 20, 30000] {
            let mut out = Vec::new();
            assert!(unpack_lz4_legacy(&lz4_legacy(&data, blk), &mut out));
            assert_eq!(out, data, "blk {blk}");
        }
    }

    #[test]
    fn lz4_malformed_is_rejected() {
        let mut out = Vec::new();
        assert!(!lz4_block(&[0x0F, 0x00], &mut out)); // match with no history
        assert!(!lz4_block(&[0xF0], &mut Vec::new())); // truncated literal length
        assert!(!lz4_block(&[0x50, 1, 2], &mut Vec::new())); // literals overrun
        assert!(!lz4_block(&[0x10, b'a', 1], &mut Vec::new())); // truncated offset
        assert!(!lz4_block(&[0x10, b'a', 0, 0], &mut Vec::new())); // offset 0
        assert!(!lz4_block(&[0x1F, b'a', 1, 0], &mut Vec::new())); // truncated match length
        // Truncated tail after a good frame still lists what was decoded.
        let a = cpio(&[("init", vec![1; 10])]);
        let mut rd = lz4_legacy(&a, 8 << 20);
        rd.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0x7F, 1, 2, 3]);
        assert_eq!(list_ramdisk_files(&rd).files, vec!["init"]);
    }

    #[test]
    fn fstab_suffix_choice() {
        let f = files();
        assert_eq!(choose_fstab_suffix(&f, "f2fs"), "cf.f2fs.hctr2");
        assert_eq!(choose_fstab_suffix(&f, "ext4"), "cf.ext4.hctr2");
        assert_eq!(choose_fstab_suffix(&f, ""), "cf.f2fs.hctr2");
        assert_eq!(choose_fstab_suffix(&["fstab.".to_string(), "init".to_string()], "f2fs"), "");
    }

    #[test]
    fn plain_cpio_and_unknown() {
        let a2 = cpio(&[("first_stage_ramdisk/fstab.cf.f2fs.hctr2", vec![b'z'; 77]), ("init", rnd(2, 999))]);
        let l = list_ramdisk_files(&a2);
        assert_eq!((l.format, l.files.len()), (RamdiskFormat::Cpio, 2));
        let l = list_ramdisk_files(&rnd(3, 2000));
        assert_eq!(l.format, RamdiskFormat::Unknown);
        assert!(l.files.is_empty());
        assert_eq!(choose_fstab_suffix(&l.files, "f2fs"), "");
        assert_eq!(list_ramdisk_files(&[]).format, RamdiskFormat::Unknown);
        // Truncated cpio header and bogus sizes must not panic.
        let _ = list_ramdisk_files(&a2[..100]);
        let mut bad = a2.clone();
        bad[94..102].copy_from_slice(b"FFFFFFFF");
        assert!(list_ramdisk_files(&bad).files.is_empty());
    }

    #[test]
    fn filesystem_detection() {
        let dir = temp_dir("fsdetect");
        let mut sb = vec![0u8; 4096];
        sb[1024..1028].copy_from_slice(&0xF2F5_2010u32.to_le_bytes());
        std::fs::write(dir.join("f2fs.raw"), &sb).unwrap();
        let mut sb = vec![0u8; 4096];
        sb[1024 + 56..1024 + 58].copy_from_slice(&[0x53, 0xEF]);
        std::fs::write(dir.join("ext4.raw"), &sb).unwrap();
        std::fs::write(dir.join("odd.img"), rnd(5, 5000)).unwrap();
        std::fs::write(dir.join("tiny.img"), [0u8; 100]).unwrap();
        assert_eq!(detect_filesystem(&dir.join("f2fs.raw")), "f2fs");
        assert_eq!(detect_filesystem(&dir.join("ext4.raw")), "ext4");
        assert_eq!(detect_filesystem(&dir.join("odd.img")), "");
        assert_eq!(detect_filesystem(&dir.join("tiny.img")), "");
        assert_eq!(detect_filesystem(&dir.join("missing.img")), "");
        let _ = std::fs::remove_dir_all(dir);
    }
}
