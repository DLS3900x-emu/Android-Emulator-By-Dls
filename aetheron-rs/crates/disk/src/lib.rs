//! Disk images: Android sparse expansion, `aetheron_disk.cfg` handling and
//! the composite GPT disk presented to the guest.

pub mod composite;
pub mod config;
mod io;
pub mod sparse;

#[cfg(test)]
mod tests;
