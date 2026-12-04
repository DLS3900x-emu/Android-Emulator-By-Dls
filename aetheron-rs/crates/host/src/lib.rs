//! Host-side services: adb client, OEM-lock responder, zip reader, key mapper
//! and app-bundle installation.

pub mod adb_client;
pub mod android_image;
pub mod arm_translation;
pub mod bundle;
pub mod keymapper;
pub mod oemlock;
pub mod zip_reader;

pub use adb_client::{AdbClient, ByteStream};
pub use keymapper::KeyMapper;
pub use oemlock::OemLockResponder;
pub use zip_reader::{ZipEntry, ZipReader};
