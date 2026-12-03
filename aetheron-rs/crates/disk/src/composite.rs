//! A GPT disk assembled on the fly from partition image files.

use crate::config::PartitionSpec;
use crate::io::{read_upto, write_all_at};
use aetheron_core::{trace, trace_once, BlockBackend};
use std::fs::{File, OpenOptions};

const SECTOR: u64 = 512;
const ALIGN: u64 = 1 << 20;
const ENTRIES: usize = 128;
const ENTRY_SIZE: usize = 128;
const ENTRY_BYTES: u64 = (ENTRIES * ENTRY_SIZE) as u64;

pub(crate) fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    !data.iter().fold(!0u32, |c, &b| t[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8))
}

/// Deterministic version-4-style GUID derived from a string (FNV-1a based).
fn name_guid(s: &str) -> [u8; 16] {
    let (mut h1, mut h2) = (1469598103934665603u64, 0x9E37_79B9_7F4A_7C15u64);
    for &ch in s.as_bytes() {
        h1 = (h1 ^ u64::from(ch)).wrapping_mul(1099511628211);
        h2 = (h2 ^ u64::from(ch)).wrapping_mul(0x1_0000_01B3).wrapping_add(0x7F4A_7C15);
    }
    let mut o = [0u8; 16];
    o[..8].copy_from_slice(&h1.to_le_bytes());
    o[8..].copy_from_slice(&h2.to_le_bytes());
    o[7] = (o[7] & 0x0F) | 0x40;
    o[8] = (o[8] & 0x3F) | 0x80;
    o
}

const LINUX_DATA_GUID: [u8; 16] =
    [0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4];

struct HeaderArgs {
    my_lba: u64,
    alt_lba: u64,
    first_usable: u64,
    last_usable: u64,
    entries_lba: u64,
    entries_crc: u32,
}

fn make_header(h: &mut [u8], a: &HeaderArgs, disk_guid: &[u8; 16]) {
    h[..SECTOR as usize].fill(0);
    h[..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&a.my_lba.to_le_bytes());
    h[32..40].copy_from_slice(&a.alt_lba.to_le_bytes());
    h[40..48].copy_from_slice(&a.first_usable.to_le_bytes());
    h[48..56].copy_from_slice(&a.last_usable.to_le_bytes());
    h[56..72].copy_from_slice(disk_guid);
    h[72..80].copy_from_slice(&a.entries_lba.to_le_bytes());
    h[80..84].copy_from_slice(&(ENTRIES as u32).to_le_bytes());
    h[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
    h[88..92].copy_from_slice(&a.entries_crc.to_le_bytes());
    let crc = crc32(&h[..92]);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
}

#[derive(Debug)]
struct Extent {
    name: String,
    file: File,
    writable: bool,
    start: u64,
    size: u64,
}

/// GPT disk whose partitions are backed directly by image files.
#[derive(Debug)]
pub struct CompositeDisk {
    extents: Vec<Extent>,
    total_bytes: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
    tail_start: u64,
}

impl CompositeDisk {
    pub fn build(parts: &[PartitionSpec]) -> Result<CompositeDisk, String> {
        if parts.is_empty() || parts.len() > ENTRIES {
            return Err(format!("a disk needs 1 to {ENTRIES} partitions, got {}", parts.len()));
        }
        let mut extents = Vec::new();
        let mut pos = ALIGN;
        for p in parts {
            let file = OpenOptions::new()
                .read(true)
                .write(p.writable)
                .open(&p.file)
                .map_err(|e| format!("cannot open {} for partition '{}': {e}", p.file.display(), p.name))?;
            let len = file.metadata().map_err(|e| format!("cannot stat {}: {e}", p.file.display()))?.len();
            let size = len.div_ceil(SECTOR) * SECTOR;
            if size == 0 {
                return Err(format!("partition '{}' backing file is empty", p.name));
            }
            trace!(
                "disk: {:<22} LBA {:>10}  {:>8} KiB  {}  <- {}",
                p.name,
                pos / SECTOR,
                size >> 10,
                if p.writable { "rw" } else { "ro" },
                p.file.display()
            );
            extents.push(Extent { name: p.name.clone(), file, writable: p.writable, start: pos, size });
            pos = (pos + size).div_ceil(ALIGN) * ALIGN;
        }
        let total_bytes = pos + ENTRY_BYTES + SECTOR;
        let last_lba = total_bytes / SECTOR - 1;
        let backup_entries_lba = last_lba - ENTRY_BYTES / SECTOR;
        let first_usable = 2 + ENTRY_BYTES / SECTOR;
        let last_usable = backup_entries_lba - 1;

        let mut entries = vec![0u8; ENTRY_BYTES as usize];
        for (i, e) in extents.iter().enumerate() {
            let b = &mut entries[i * ENTRY_SIZE..(i + 1) * ENTRY_SIZE];
            b[..16].copy_from_slice(&LINUX_DATA_GUID);
            b[16..32].copy_from_slice(&name_guid(&format!("aetheron-part-{}", e.name)));
            b[32..40].copy_from_slice(&(e.start / SECTOR).to_le_bytes());
            b[40..48].copy_from_slice(&((e.start + e.size) / SECTOR - 1).to_le_bytes());
            for (c, u) in e.name.encode_utf16().take(36).enumerate() {
                b[56 + c * 2..58 + c * 2].copy_from_slice(&u.to_le_bytes());
            }
        }
        let entries_crc = crc32(&entries);
        let disk_guid = name_guid("aetheron-os-disk");

        let mut head = vec![0u8; ALIGN as usize];
        head[446 + 2] = 0x02; // CHS of LBA 1
        head[446 + 4] = 0xEE; // GPT protective
        head[446 + 5..446 + 8].fill(0xFF);
        head[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        let mbr_len = u32::try_from(last_lba).unwrap_or(u32::MAX);
        head[446 + 12..446 + 16].copy_from_slice(&mbr_len.to_le_bytes());
        head[510] = 0x55;
        head[511] = 0xAA;
        let primary = HeaderArgs { my_lba: 1, alt_lba: last_lba, first_usable, last_usable, entries_lba: 2, entries_crc };
        make_header(&mut head[SECTOR as usize..], &primary, &disk_guid);
        head[2 * SECTOR as usize..2 * SECTOR as usize + entries.len()].copy_from_slice(&entries);

        let mut tail = vec![0u8; (ENTRY_BYTES + SECTOR) as usize];
        tail[..entries.len()].copy_from_slice(&entries);
        let backup = HeaderArgs {
            my_lba: last_lba,
            alt_lba: 1,
            first_usable,
            last_usable,
            entries_lba: backup_entries_lba,
            entries_crc,
        };
        make_header(&mut tail[ENTRY_BYTES as usize..], &backup, &disk_guid);
        trace!("disk: composite GPT disk ready, {} partitions, {} MiB", extents.len(), total_bytes >> 20);
        Ok(CompositeDisk { extents, total_bytes, head, tail, tail_start: backup_entries_lba * SECTOR })
    }

    fn access(&mut self, offset: u64, buf: &mut [u8], write: bool) -> bool {
        let Some(end) = offset.checked_add(buf.len() as u64) else { return false };
        if end > self.total_bytes {
            return false;
        }
        let mut offset = offset;
        let mut done = 0usize;
        while offset < end {
            let mut n = (end - offset) as usize;
            let chunk = &mut buf[done..];
            if offset < self.head.len() as u64 {
                n = n.min(self.head.len() - offset as usize);
                let area = &mut self.head[offset as usize..offset as usize + n];
                if write {
                    trace_once!("gpt-write", "disk: guest wrote to the partition table area (kept in memory only)");
                    area.copy_from_slice(&chunk[..n]);
                } else {
                    chunk[..n].copy_from_slice(area);
                }
            } else if offset >= self.tail_start {
                let o = (offset - self.tail_start) as usize;
                if write {
                    self.tail[o..o + n].copy_from_slice(&chunk[..n]);
                } else {
                    chunk[..n].copy_from_slice(&self.tail[o..o + n]);
                }
            } else {
                let mut next_start = self.tail_start;
                let mut hit = None;
                for e in &self.extents {
                    if offset >= e.start && offset < e.start + e.size {
                        hit = Some(e);
                        break;
                    }
                    if e.start > offset && e.start < next_start {
                        next_start = e.start;
                    }
                }
                if let Some(e) = hit {
                    n = n.min((e.start + e.size - offset) as usize);
                    if write && !e.writable {
                        trace_once!(
                            format!("ro-{}", e.name),
                            "disk: guest write to read-only partition '{}' rejected",
                            e.name
                        );
                        return false;
                    }
                    let fo = offset - e.start;
                    if write {
                        if write_all_at(&e.file, &chunk[..n], fo).is_err() {
                            return false;
                        }
                    } else {
                        match read_upto(&e.file, &mut chunk[..n], fo) {
                            // The last partial sector of an image reads as zeros.
                            Ok(got) => chunk[got..n].fill(0),
                            Err(_) => return false,
                        }
                    }
                } else {
                    n = n.min((next_start - offset) as usize);
                    if !write {
                        chunk[..n].fill(0);
                    }
                }
            }
            offset += n as u64;
            done += n;
        }
        true
    }
}

impl BlockBackend for CompositeDisk {
    fn size_bytes(&self) -> u64 {
        self.total_bytes
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        self.access(offset, buf, false)
    }

    fn write(&mut self, offset: u64, buf: &[u8]) -> bool {
        let mut tmp = buf.to_vec();
        self.access(offset, &mut tmp, true)
    }

    fn flush(&mut self) -> bool {
        for e in self.extents.iter().filter(|e| e.writable) {
            let _ = e.file.sync_all();
        }
        true
    }
}
