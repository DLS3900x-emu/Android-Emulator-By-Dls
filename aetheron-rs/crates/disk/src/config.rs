//! `aetheron_disk.cfg` parsing and preparation of the partition backing files.

use crate::sparse;
use aetheron_core::trace;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct PartitionSpec {
    pub name: String,
    pub file: PathBuf,
    pub writable: bool,
}

fn parse_size(s: &str) -> Option<u64> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    let v: u64 = if digits == 0 { 0 } else { s[..digits].parse().ok()? };
    let mul = match &s[digits..] {
        "" => 1,
        "K" | "k" => 1 << 10,
        "M" | "m" => 1 << 20,
        "G" | "g" => 1 << 30,
        _ => return None,
    };
    let r = v.checked_mul(mul)?;
    (r > 0).then_some(r)
}

fn is_file(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

/// Creates the file if needed and grows it to at least `size` bytes.
fn ensure_file_size(path: &Path, size: u64) -> bool {
    let Ok(f) = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path) else {
        return false;
    };
    match f.metadata() {
        Ok(m) if m.len() >= size => true,
        Ok(_) => f.set_len(size).is_ok(),
        Err(_) => false,
    }
}

/// Writes a copy of a vbmeta image with the AVB "verification disabled" and
/// "hashtree disabled" flags set.
fn write_vbmeta_disabled(src: &Path, dst: &Path) -> Result<(), String> {
    const FLAGS: usize = 120;
    let mut img = fs::read(src).map_err(|_| "cannot read the vbmeta image".to_string())?;
    if img.len() < 256 || &img[..4] != b"AVB0" {
        return Err("not an AVB vbmeta image (missing AVB0 magic)".into());
    }
    let before = u32::from_be_bytes([img[FLAGS], img[FLAGS + 1], img[FLAGS + 2], img[FLAGS + 3]]);
    let after = before | 3;
    img[FLAGS..FLAGS + 4].copy_from_slice(&after.to_be_bytes());
    fs::write(dst, &img).map_err(|_| "cannot write the vbmeta copy into the cache".to_string())?;
    trace!("disk: vbmeta flags 0x{before:x} -> 0x{after:x} (verification disabled) in {}", dst.display());
    Ok(())
}

/// Reads the config and returns the partitions, expanding/creating cache files as needed.
pub fn prepare_disk_partitions(
    config_path: &Path,
    images_dir: &Path,
    cache_dir: &Path,
) -> Result<Vec<PartitionSpec>, String> {
    let text = fs::read_to_string(config_path).map_err(|_| "cannot open disk config".to_string())?;
    let _ = fs::create_dir_all(cache_dir);
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let lineno = i + 1;
        let line = raw.split('#').next().unwrap_or("");
        let mut tok = line.split_whitespace();
        let Some(name) = tok.next() else { continue };
        let mut source = tok.next().ok_or_else(|| format!("line {lineno}: missing source"))?.to_string();
        let (mut rw, mut disable_verification, mut min_size) = (false, false, 0u64);
        let mut ifmissing = String::new();
        for opt in tok {
            if opt == "rw" {
                rw = true;
            } else if opt == "disable-verification" {
                disable_verification = true;
            } else if let Some(v) = opt.strip_prefix("min=") {
                min_size = parse_size(v).unwrap_or(0);
            } else if let Some(v) = opt.strip_prefix("ifmissing=") {
                ifmissing = v.to_string();
            } else {
                return Err(format!("line {lineno}: unknown option {opt}"));
            }
        }
        let cache_file = cache_dir.join(format!("{name}.raw"));
        let spec = |file: PathBuf, writable: bool| PartitionSpec { name: name.to_string(), file, writable };

        if !source.starts_with("blank:") {
            let src = images_dir.join(&source);
            if !is_file(&src) {
                if ifmissing.is_empty() {
                    return Err(format!("partition '{name}': image {source} not found in the images folder"));
                }
                trace!("disk: {source} not found, partition '{name}' will be {ifmissing}");
                source = ifmissing;
            } else if sparse::is_sparse(&src) {
                let expanded = sparse::expanded_size(&src);
                let stale = match fs::metadata(&cache_file).ok().filter(|m| m.is_file()) {
                    None => true,
                    Some(m) => {
                        let src_mtime = fs::metadata(&src).and_then(|s| s.modified());
                        m.len() < expanded || matches!((m.modified(), src_mtime), (Ok(c), Ok(s)) if c < s)
                    }
                };
                if stale {
                    trace!("disk: expanding sparse {source} ({} MiB) into cache, first run only...", expanded >> 20);
                    sparse::unsparse(&src, &cache_file)
                        .map_err(|e| format!("failed to expand sparse image {source}: {e}"))?;
                }
                if min_size > 0 && !ensure_file_size(&cache_file, min_size) {
                    return Err(format!("cannot grow {name}"));
                }
                out.push(spec(cache_file, true));
                continue;
            } else if disable_verification {
                write_vbmeta_disabled(&src, &cache_file).map_err(|why| format!("partition '{name}': {why}"))?;
                out.push(spec(cache_file, rw));
                continue;
            } else {
                out.push(spec(src, rw));
                continue;
            }
        }
        let size = source
            .strip_prefix("blank:")
            .and_then(parse_size)
            .ok_or_else(|| format!("partition '{name}': bad blank size"))?
            .max(min_size);
        if !ensure_file_size(&cache_file, size) {
            return Err(format!("cannot create blank partition file for {name}"));
        }
        out.push(spec(cache_file, true));
    }
    if out.is_empty() {
        return Err("disk config lists no partitions".into());
    }
    Ok(out)
}
