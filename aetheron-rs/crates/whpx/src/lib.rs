//! Windows Hypervisor Platform backend. The pure helpers (ICR decoding, CPUID
//! fixups) build everywhere so they can be unit-tested on Linux; the VM itself
//! is Windows-only.

pub mod pure;

pub use aetheron_core::ApicMessage;

#[cfg(windows)]
mod vm;
#[cfg(windows)]
pub use vm::Vm;

/// Device dispatch implemented by the application; the VM only forwards accesses.
/// Unclaimed ports/addresses (all-ones reads, logging) are the bus's business.
pub trait VmBus: Send + Sync {
    fn port_read(&self, port: u16, size: u8) -> u32;
    fn port_write(&self, port: u16, size: u8, value: u32);
    fn mmio_read(&self, gpa: u64, size: u8) -> u64;
    fn mmio_write(&self, gpa: u64, size: u8, value: u64);
    fn apic_eoi(&self, vector: u8);
}
