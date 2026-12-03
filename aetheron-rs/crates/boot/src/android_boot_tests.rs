use super::*;
use crate::testutil::*;

struct Fx {
    kernel: Vec<u8>,
    grd: Vec<u8>,
    vrd1: Vec<u8>,
    vrd2: Vec<u8>,
    boot: Vec<u8>,
    init_boot: Vec<u8>,
    vendor: Vec<u8>,
}

const BC: &[u8] = b"androidboot.hardware = cutf_cvm\nandroidboot.foo = \"bar\"\n";

fn fx() -> Fx {
    let (kernel, grd, vrd1, vrd2, vrec) = (rnd(1, 10000), rnd(2, 3000), rnd(3, 2000), rnd(4, 1500), rnd(5, 700));
    Fx {
        boot: boot_img(&kernel, b"", b"console=ttynull bootconfig"),
        init_boot: boot_img(b"", &grd, b""),
        vendor: vendor_boot_img(&[(&vrd1, 1, "base"), (&vrd2, 3, "dlkm"), (&vrec, 2, "recovery")], b"loop.max_part=7", BC),
        kernel,
        grd,
        vrd1,
        vrd2,
    }
}

#[test]
fn parses_images_skipping_recovery() {
    let f = fx();
    let bf = load_android_boot_images_from_bytes(&f.boot, Some(&f.init_boot), &f.vendor).unwrap();
    assert_eq!(bf.kernel, f.kernel);
    assert_eq!(bf.generic_ramdisk, f.grd);
    assert_eq!(bf.vendor_ramdisk, [f.vrd1.clone(), f.vrd2.clone()].concat());
    assert_eq!(bf.boot_cmdline, "console=ttynull bootconfig");
    assert_eq!(bf.vendor_cmdline, "loop.max_part=7");
    assert_eq!(bf.vendor_bootconfig, String::from_utf8_lossy(BC));
    assert_eq!((bf.boot_header_version, bf.vendor_header_version), (4, 4));
}

#[test]
fn loads_from_files_and_falls_back_without_init_boot() {
    let f = fx();
    let dir = temp_dir("android");
    let (b, i, v) = (dir.join("boot.img"), dir.join("init_boot.img"), dir.join("vendor_boot.img"));
    std::fs::write(&b, boot_img(&f.kernel, &f.grd, b"c")).unwrap();
    std::fs::write(&v, &f.vendor).unwrap();
    // No init_boot.img: the boot.img ramdisk is the generic ramdisk.
    assert_eq!(load_android_boot_images(&b, &i, &v).unwrap().generic_ramdisk, f.grd);
    std::fs::write(&i, &f.init_boot).unwrap();
    assert_eq!(load_android_boot_images(&b, &i, &v).unwrap().generic_ramdisk, f.grd);
    assert_eq!(load_android_boot_images(&dir.join("nope"), &i, &v).unwrap_err(), "cannot read boot.img");
    assert_eq!(load_android_boot_images(&b, &i, &dir.join("nope")).unwrap_err(), "cannot read vendor_boot.img");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rejects_malformed_images() {
    let f = fx();
    let err = |b: &[u8], i: Option<&[u8]>, v: &[u8]| load_android_boot_images_from_bytes(b, i, v).unwrap_err();
    assert!(err(&[0; 10], None, &f.vendor).starts_with("boot.img: not an Android"));
    let mut old = f.boot.clone();
    old[40] = 2;
    assert!(err(&old, None, &f.vendor).contains("not supported"));
    assert!(err(&f.boot[..4096], None, &f.vendor).contains("kernel section out of bounds"));
    assert!(err(&f.boot, Some(&[1; 5000]), &f.vendor).starts_with("init_boot.img:"));
    assert!(err(&f.boot, Some(&f.init_boot), &f.boot).starts_with("vendor_boot.img: not a vendor_boot"));
    let patched = |off: usize, v: u32| {
        let mut b = f.vendor.clone();
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        b
    };
    assert!(err(&f.boot, Some(&f.init_boot), &patched(12, 0)).contains("unsupported vendor_boot header"));
    assert!(err(&f.boot, Some(&f.init_boot), &patched(24, u32::MAX)).contains("vendor ramdisk out of bounds"));
    assert!(err(&f.boot, Some(&f.init_boot), &patched(2124, u32::MAX)).contains("bootconfig out of bounds"));
    // Table entry pointing outside the ramdisk blob: header page + 2 ramdisk pages, no dtb.
    let table = 3 * 4096;
    assert!(err(&f.boot, Some(&f.init_boot), &patched(table, u32::MAX)).contains("table entry out of bounds"));
    let empty = boot_img(&f.kernel, b"", b"");
    assert!(err(&empty, None, &f.vendor).contains("is empty"));
}

#[test]
fn initrd_trailer_layout() {
    let f = fx();
    let bf = load_android_boot_images_from_bytes(&f.boot, Some(&f.init_boot), &f.vendor).unwrap();
    let params = "androidboot.a = 1\nandroidboot.bb = x";
    let rd = build_initrd_with_bootconfig(&bf, params);
    let vlen = bf.vendor_ramdisk.len();
    assert_eq!(vlen % 4, 0);
    assert_eq!(&rd[..vlen], &bf.vendor_ramdisk[..]);
    assert_eq!(&rd[vlen..vlen + bf.generic_ramdisk.len()], &bf.generic_ramdisk[..]);
    let body = vlen + bf.generic_ramdisk.len();
    let mut p = params.as_bytes().to_vec();
    p.push(b'\n');
    p.resize(p.len().next_multiple_of(4), 0);
    assert_eq!(rd.len(), body + p.len() + 8 + 12);
    assert_eq!(&rd[body..body + p.len()], &p[..]);
    let t = body + p.len();
    assert_eq!(le::u32_at(&rd, t), p.len() as u32);
    assert_eq!(le::u32_at(&rd, t + 4), p.iter().map(|&c| u32::from(c)).sum::<u32>());
    assert_eq!(&rd[t + 8..], b"#BOOTCONFIG\n");
}

#[test]
fn initrd_alignment_and_newline_handling() {
    let bf = AndroidBootFiles { vendor_ramdisk: vec![1; 5], generic_ramdisk: vec![2; 3], ..Default::default() };
    assert_eq!(build_initrd_with_bootconfig(&bf, ""), [1, 1, 1, 1, 1, 0, 0, 0, 2, 2, 2, 0]);
    let with_nl = build_initrd_with_bootconfig(&bf, "a=1\n");
    assert_eq!(&with_nl[12..16], b"a=1\n");
    assert_eq!(le::u32_at(&with_nl, 16), 4);
}
