//! Boot-time machinery: Android boot image parsing, initrd/bootconfig
//! assembly, ramdisk inspection, the Linux x86 boot protocol loader and the
//! Intel MultiProcessor table.

pub mod android_boot;
pub mod linux_loader;
pub mod mptable;
pub mod ramdisk;

pub use android_boot::{
    build_initrd_with_bootconfig, load_android_boot_images, load_android_boot_images_from_bytes, AndroidBootFiles,
};
pub use linux_loader::{load_linux, LinuxBootLayout, LinuxBootResult, MemoryLayout};
pub use mptable::{build_mp_table, write_mp_table, MpPciIrq};
pub use ramdisk::{choose_fstab_suffix, detect_filesystem, list_ramdisk_files, RamdiskFormat, RamdiskListing};

#[cfg(test)]
mod testutil;
