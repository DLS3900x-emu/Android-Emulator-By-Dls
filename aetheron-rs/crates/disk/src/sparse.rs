//! Android sparse image detection and expansion.

use aetheron_core::trace;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAGIC: u32 = 0xED26_FF3A;
const CHUNK_RAW: u16 = 0xCAC1;
const CHUNK_FILL: u16 = 0xCAC2;
const CHUNK_DONT_CARE: u16 = 0xCAC3;
const CHUNK_CRC: u16 = 0xCAC4;
const FILE_HDR: u16 = 28;
const CHUNK_HDR: u16 = 12;

struct Header {
    blk_sz: u32,
    total_blks: u32,
    total_chunks: u32,
    chunk_hdr_sz: u16,
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn read_header(f: &mut File) -> Option<Header> {
    let mut b = [0u8; FILE_HDR as usize];
    f.read_exact(&mut b).ok()?;
    let file_hdr_sz = u16le(&b, 8);
    let chunk_hdr_sz = u16le(&b, 10);
    let blk_sz = u32le(&b, 12);
    if u32le(&b, 0) != MAGIC
        || u16le(&b, 4) != 1
        || file_hdr_sz < FILE_HDR
        || chunk_hdr_sz < CHUNK_HDR
        || blk_sz == 0
        || blk_sz % 4 != 0
    {
        return None;
    }
    f.seek(SeekFrom::Current(i64::from(file_hdr_sz - FILE_HDR))).ok()?;
    Some(Header { blk_sz, total_blks: u32le(&b, 16), total_chunks: u32le(&b, 20), chunk_hdr_sz })
}

/// True if the file starts with the Android sparse magic.
pub fn is_sparse(path: &Path) -> bool {
    let mut m = [0u8; 4];
    File::open(path).and_then(|mut f| f.read_exact(&mut m)).is_ok() && u32::from_le_bytes(m) == MAGIC
}

/// Size of the expanded image in bytes, or 0 if the file is not a valid sparse image.
pub fn expanded_size(path: &Path) -> u64 {
    File::open(path)
        .ok()
        .and_then(|mut f| read_header(&mut f))
        .map_or(0, |h| u64::from(h.total_blks) * u64::from(h.blk_sz))
}

fn partial_path(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_owned();
    s.push(".partial");
    PathBuf::from(s)
}

fn expand(src: &Path, tmp: &Path) -> Result<(), String> {
    let mut inp = File::open(src).map_err(|e| format!("cannot open {}: {e}", src.display()))?;
    let hdr = read_header(&mut inp).ok_or_else(|| {
        trace!("sparse: bad header in {}", src.display());
        format!("bad sparse header in {}", src.display())
    })?;
    let mut out = File::create(tmp).map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
    let werr = |e: std::io::Error| format!("write to {} failed: {e}", tmp.display());
    let rerr = |e: std::io::Error| format!("read of {} failed: {e}", src.display());
    let mut buf = vec![0u8; 8 << 20];
    let mut out_pos = 0u64;
    for _ in 0..hdr.total_chunks {
        let mut ch = [0u8; CHUNK_HDR as usize];
        inp.read_exact(&mut ch).map_err(|_| "truncated sparse chunk header".to_string())?;
        let extra = i64::from(hdr.chunk_hdr_sz - CHUNK_HDR);
        if extra != 0 {
            inp.seek(SeekFrom::Current(extra)).map_err(rerr)?;
        }
        let ty = u16le(&ch, 0);
        let bytes = u64::from(u32le(&ch, 4)) * u64::from(hdr.blk_sz);
        let payload = u32le(&ch, 8)
            .checked_sub(u32::from(hdr.chunk_hdr_sz))
            .map(u64::from)
            .ok_or("sparse chunk total size smaller than its header")?;
        out.seek(SeekFrom::Start(out_pos)).map_err(werr)?;
        let mut advance = bytes;
        match ty {
            CHUNK_RAW => {
                if payload != bytes {
                    return Err("sparse RAW chunk size mismatch".into());
                }
                let mut left = bytes;
                while left > 0 {
                    let n = left.min(buf.len() as u64) as usize;
                    inp.read_exact(&mut buf[..n]).map_err(rerr)?;
                    out.write_all(&buf[..n]).map_err(werr)?;
                    left -= n as u64;
                }
            }
            CHUNK_FILL => {
                let mut p = [0u8; 4];
                if payload != 4 {
                    return Err("sparse FILL chunk size mismatch".into());
                }
                inp.read_exact(&mut p).map_err(rerr)?;
                if p != [0; 4] {
                    for c in buf.chunks_exact_mut(4) {
                        c.copy_from_slice(&p);
                    }
                    let mut left = bytes;
                    while left > 0 {
                        let n = left.min(buf.len() as u64) as usize;
                        out.write_all(&buf[..n]).map_err(werr)?;
                        left -= n as u64;
                    }
                }
            }
            CHUNK_DONT_CARE => {
                inp.seek(SeekFrom::Current(payload as i64)).map_err(rerr)?;
            }
            CHUNK_CRC => {
                inp.seek(SeekFrom::Current(payload as i64)).map_err(rerr)?;
                advance = 0;
            }
            t => {
                trace!("sparse: unknown chunk type 0x{t:x} in {}", src.display());
                return Err(format!("unknown sparse chunk type 0x{t:x}"));
            }
        }
        out_pos += advance;
    }
    out.set_len(u64::from(hdr.total_blks) * u64::from(hdr.blk_sz)).map_err(werr)?;
    Ok(())
}

/// Expands the sparse image `src` into the raw file `dst` (via `dst.partial`).
/// Holes (zero fills, DONT_CARE) are skipped, not written.
pub fn unsparse(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = partial_path(dst);
    if let Err(e) = expand(src, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    let _ = fs::remove_file(dst);
    fs::rename(&tmp, dst).map_err(|e| format!("cannot move {} into place: {e}", tmp.display()))
}
