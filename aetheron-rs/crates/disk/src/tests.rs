use crate::composite::{crc32, CompositeDisk};
use crate::config::{prepare_disk_partitions, PartitionSpec};
use crate::sparse;
use aetheron_core::BlockBackend;
use std::fs;
use std::path::{Path, PathBuf};

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!("aetheron-disk-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rnd(seed: &mut u64, n: usize) -> Vec<u8> {
    (0..n)
        .map(|_| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            (*seed >> 24) as u8
        })
        .collect()
}

const B: usize = 4096;

/// Writes the fixtures of mkimgs.py (disk part); returns (super.img, expected expansion).
fn make_images(d: &Path) -> (Vec<u8>, Vec<u8>) {
    let mut seed = 0x1234_5678_9abc_def1u64;
    let raw1 = rnd(&mut seed, 3 * B);
    let raw2 = rnd(&mut seed, B);
    let chunk = |ty: u16, sz: u32, tot: u32, payload: &[u8]| {
        let mut v = Vec::new();
        v.extend(ty.to_le_bytes());
        v.extend(0u16.to_le_bytes());
        v.extend(sz.to_le_bytes());
        v.extend(tot.to_le_bytes());
        v.extend(payload);
        v
    };
    let chunks = [
        chunk(0xCAC1, 3, 12 + raw1.len() as u32, &raw1),
        chunk(0xCAC2, 2, 16, &0xAABB_CCDDu32.to_le_bytes()),
        chunk(0xCAC3, 5, 12, &[]),
        chunk(0xCAC1, 1, 12 + raw2.len() as u32, &raw2),
        chunk(0xCAC4, 0, 16, &[0; 4]),
    ];
    let mut img = Vec::new();
    img.extend(0xED26_FF3Au32.to_le_bytes());
    for v in [1u16, 0, 28, 12] {
        img.extend(v.to_le_bytes());
    }
    for v in [B as u32, 11, chunks.len() as u32, 0] {
        img.extend(v.to_le_bytes());
    }
    for c in &chunks {
        img.extend(c);
    }
    let mut expected = raw1.clone();
    for _ in 0..(2 * B / 4) {
        expected.extend(0xAABB_CCDDu32.to_le_bytes());
    }
    expected.extend(vec![0u8; 5 * B]);
    expected.extend(&raw2);
    fs::write(d.join("super.img"), &img).unwrap();
    fs::write(d.join("super.expected"), &expected).unwrap();
    fs::write(d.join("vbmeta.img"), rnd(&mut seed, 12288)).unwrap();
    fs::write(d.join("odd.img"), rnd(&mut seed, 5000)).unwrap();
    let mut avb = b"AVB0".to_vec();
    avb.extend(rnd(&mut seed, 4092));
    avb[120..124].fill(0);
    fs::write(d.join("vbmeta_avb.img"), &avb).unwrap();
    (img, expected)
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[test]
fn crc32_known_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
}

#[test]
fn sparse_detect_and_expand() {
    let t = TempDir::new("sparse");
    let (_, expected) = make_images(&t.0);
    let src = t.0.join("super.img");
    assert!(sparse::is_sparse(&src));
    assert!(!sparse::is_sparse(&t.0.join("odd.img")));
    assert!(!sparse::is_sparse(&t.0.join("nothere")));
    assert_eq!(sparse::expanded_size(&src), 11 * B as u64);
    assert_eq!(sparse::expanded_size(&t.0.join("odd.img")), 0);
    let dst = t.0.join("out.raw");
    sparse::unsparse(&src, &dst).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), expected);
    assert!(!t.0.join("out.raw.partial").exists());
}

#[test]
fn sparse_bad_input_is_an_error() {
    let t = TempDir::new("sparsebad");
    let (img, _) = make_images(&t.0);
    let dst = t.0.join("o.raw");
    fs::write(t.0.join("trunc.img"), &img[..img.len() / 2]).unwrap();
    assert!(sparse::unsparse(&t.0.join("trunc.img"), &dst).is_err());
    assert!(sparse::unsparse(&t.0.join("odd.img"), &dst).is_err());
    assert!(sparse::unsparse(&t.0.join("missing"), &dst).is_err());
    assert!(!t.0.join("o.raw.partial").exists());
}

fn build_test_disk(t: &TempDir) -> (Vec<PartitionSpec>, CompositeDisk) {
    fs::write(
        t.0.join("disk.cfg"),
        "misc blank:1M\nvbmeta_a vbmeta.img\nodd odd.img\nsuper super.img\n\
         missing_a nothere.img ifmissing=blank:64K\nuserdata blank:2M min=3M\n",
    )
    .unwrap();
    let parts = prepare_disk_partitions(&t.0.join("disk.cfg"), &t.0, &t.0.join("cache")).unwrap();
    let disk = CompositeDisk::build(&parts).unwrap();
    (parts, disk)
}

fn read_all(disk: &mut CompositeDisk) -> Vec<u8> {
    let mut all = vec![0u8; disk.size_bytes() as usize];
    for o in (0..all.len()).step_by(65536) {
        let end = (o + 65536).min(all.len());
        assert!(disk.read(o as u64, &mut all[o..end]));
    }
    all
}

#[test]
fn disk_config_build_read_and_gpt() {
    let t = TempDir::new("disk");
    let (_, expected_super) = make_images(&t.0);
    let (parts, mut disk) = build_test_disk(&t);

    assert_eq!(parts.len(), 6);
    let by = |n: &str| parts.iter().find(|p| p.name == n).unwrap();
    assert!(by("misc").writable && by("super").writable && by("missing_a").writable);
    assert!(!by("vbmeta_a").writable && !by("odd").writable);
    assert_eq!(by("vbmeta_a").file, t.0.join("vbmeta.img"));
    assert_eq!(fs::metadata(&by("userdata").file).unwrap().len(), 3 << 20);
    assert_eq!(fs::metadata(&by("missing_a").file).unwrap().len(), 64 << 10);

    let all = read_all(&mut disk);
    assert_eq!(all.len() as u64, disk.size_bytes());

    // protective MBR
    assert_eq!(&all[510..512], &[0x55, 0xAA]);
    assert_eq!(all[446 + 4], 0xEE);

    // primary GPT header
    let h = &all[512..1024];
    assert_eq!(&h[..8], b"EFI PART");
    assert_eq!(le32(h, 12), 92);
    let mut hc = h[..92].to_vec();
    hc[16..20].fill(0);
    assert_eq!(crc32(&hc), le32(h, 16), "header crc");
    let last_lba = all.len() as u64 / 512 - 1;
    assert_eq!(le64(h, 24), 1);
    assert_eq!(le64(h, 32), last_lba);
    assert_eq!(le64(h, 72), 2);
    assert_eq!(le32(h, 80), 128);
    assert_eq!(le32(h, 84), 128);
    let entries = &all[1024..1024 + 128 * 128];
    assert_eq!(crc32(entries), le32(h, 88), "entries crc");

    // backup header agrees
    let bh = &all[all.len() - 512..];
    assert_eq!(&bh[..8], b"EFI PART");
    assert_eq!(le64(bh, 24), last_lba);
    assert_eq!(le64(bh, 32), 1);
    assert_eq!(le32(bh, 88), le32(h, 88));
    let mut bc = bh[..92].to_vec();
    bc[16..20].fill(0);
    assert_eq!(crc32(&bc), le32(bh, 16));
    let bentries_lba = le64(bh, 72);
    let bo = bentries_lba as usize * 512;
    assert_eq!(&all[bo..bo + entries.len()], entries);

    // partitions
    let mut expected_start = 1u64 << 20;
    for (i, p) in parts.iter().enumerate() {
        let e = &entries[i * 128..(i + 1) * 128];
        assert_eq!(&e[..16], &[0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4]);
        let name: Vec<u16> = e[56..128].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
        assert_eq!(String::from_utf16(&name).unwrap(), p.name);
        let (first, last) = (le64(e, 32), le64(e, 40));
        assert_eq!(first * 512, expected_start, "{} start", p.name);
        let flen = fs::metadata(&p.file).unwrap().len();
        let size = flen.div_ceil(512) * 512;
        assert_eq!((last + 1 - first) * 512, size, "{} size", p.name);
        let src = fs::read(&p.file).unwrap();
        let s = first as usize * 512;
        assert_eq!(&all[s..s + src.len()], &src[..], "{} data", p.name);
        assert!(all[s + src.len()..(last as usize + 1) * 512].iter().all(|&b| b == 0));
        expected_start = (expected_start + size).div_ceil(1 << 20) << 20;
    }
    assert_eq!(&entries[parts.len() * 128..], &vec![0u8; (128 - parts.len()) * 128][..]);

    // expected content from the original sources
    let start_of = |i: usize| le64(&entries[i * 128..], 32) as usize * 512;
    let vb = fs::read(t.0.join("vbmeta.img")).unwrap();
    assert_eq!(&all[start_of(1)..start_of(1) + vb.len()], &vb[..]);
    let odd = fs::read(t.0.join("odd.img")).unwrap();
    assert_eq!(&all[start_of(2)..start_of(2) + 5000], &odd[..]);
    assert!(all[start_of(2) + 5000..start_of(2) + 5120].iter().all(|&b| b == 0));
    assert_eq!(&all[start_of(3)..start_of(3) + expected_super.len()], &expected_super[..]);
    assert_eq!(start_of(1), 2 << 20);

    // read-only rejection; writable accepted
    let pat = [0x5Au8; 512];
    assert!(!disk.write(2 << 20, &pat));
    let ws = start_of(0) as u64;
    assert!(disk.write(ws, &pat));
    let mut back = [0u8; 512];
    assert!(disk.read(ws, &mut back));
    assert_eq!(back, pat);
    assert!(disk.flush());
    assert_eq!(&fs::read(&by("misc").file).unwrap()[..512], &pat[..]);

    // gaps read as zeros, out of range fails
    let mut gap = [0xFFu8; 512];
    assert!(disk.read(start_of(2) as u64 + 5120, &mut gap));
    assert!(gap.iter().all(|&b| b == 0));
    let mut one = [0u8; 1];
    assert!(!disk.read(disk.size_bytes(), &mut one));
    assert!(!disk.read(u64::MAX, &mut one));
    // read spanning a partition boundary and the gap
    let mut span = vec![0u8; 3 << 20];
    assert!(disk.read(1 << 20, &mut span));
    let mut expect = all[1 << 20..4 << 20].to_vec();
    expect[..512].copy_from_slice(&pat);
    assert_eq!(span, expect);
}

#[test]
fn sparse_cache_is_reused_and_grown() {
    let t = TempDir::new("cache");
    let (_, expected) = make_images(&t.0);
    fs::write(t.0.join("c.cfg"), "super super.img min=1M\n").unwrap();
    let cache = t.0.join("cache");
    let p = prepare_disk_partitions(&t.0.join("c.cfg"), &t.0, &cache).unwrap();
    let raw = &p[0].file;
    assert_eq!(fs::metadata(raw).unwrap().len(), 1 << 20);
    assert_eq!(&fs::read(raw).unwrap()[..expected.len()], &expected[..]);
    // a guest-style modification survives a second prepare (cache not older than source)
    let mut data = fs::read(raw).unwrap();
    data[0] ^= 0xFF;
    fs::write(raw, &data).unwrap();
    prepare_disk_partitions(&t.0.join("c.cfg"), &t.0, &cache).unwrap();
    assert_eq!(fs::read(raw).unwrap()[0], expected[0] ^ 0xFF);
    // deleting the cache triggers a fresh expansion
    fs::remove_file(raw).unwrap();
    prepare_disk_partitions(&t.0.join("c.cfg"), &t.0, &cache).unwrap();
    assert_eq!(fs::read(raw).unwrap()[0], expected[0]);
}

#[test]
fn config_errors() {
    let t = TempDir::new("cfgerr");
    make_images(&t.0);
    let run = |text: &str| {
        fs::write(t.0.join("e.cfg"), text).unwrap();
        prepare_disk_partitions(&t.0.join("e.cfg"), &t.0, &t.0.join("cache"))
    };
    assert!(run("# only a comment\n\n").unwrap_err().contains("no partitions"));
    assert!(run("a\n").unwrap_err().contains("missing source"));
    assert!(run("a odd.img bogus\n").unwrap_err().contains("unknown option bogus"));
    assert!(run("a nothere.img\n").unwrap_err().contains("not found"));
    assert!(run("a blank:xyz\n").unwrap_err().contains("bad blank size"));
    assert!(prepare_disk_partitions(&t.0.join("none.cfg"), &t.0, &t.0.join("cache")).is_err());
    let ok = run("a odd.img rw # trailing comment\n").unwrap();
    assert!(ok[0].writable);
}

#[test]
fn vbmeta_disable_verification() {
    let t = TempDir::new("vbmeta");
    make_images(&t.0);
    fs::write(t.0.join("disk2.cfg"), "vbmeta_a vbmeta_avb.img disable-verification\n").unwrap();
    let cache = t.0.join("cache");
    let p = prepare_disk_partitions(&t.0.join("disk2.cfg"), &t.0, &cache).unwrap();
    assert_eq!(p.len(), 1);
    assert!(!p[0].writable);
    let src = fs::read(t.0.join("vbmeta_avb.img")).unwrap();
    let mut dst = fs::read(cache.join("vbmeta_a.raw")).unwrap();
    assert_eq!(src.len(), dst.len());
    assert_eq!(&dst[120..124], &[0, 0, 0, 3]);
    dst[123] = 0;
    assert_eq!(src, dst);

    fs::write(t.0.join("disk3.cfg"), "vbmeta_a vbmeta.img disable-verification\n").unwrap();
    let err = prepare_disk_partitions(&t.0.join("disk3.cfg"), &t.0, &cache).unwrap_err();
    assert!(err.contains("AVB0"), "{err}");
}

#[test]
fn build_rejects_bad_specs() {
    let t = TempDir::new("badspec");
    assert!(CompositeDisk::build(&[]).is_err());
    fs::write(t.0.join("empty"), b"").unwrap();
    let spec = |f: &str| PartitionSpec { name: "x".into(), file: t.0.join(f), writable: false };
    assert!(CompositeDisk::build(&[spec("empty")]).unwrap_err().contains("empty"));
    assert!(CompositeDisk::build(&[spec("absent")]).unwrap_err().contains("cannot open"));
}
