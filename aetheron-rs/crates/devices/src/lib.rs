//! Platform and virtio devices of the Aetheron emulator: IOAPIC, 8254 PIT,
//! CMOS RTC, 16550 UART, 8259 PIC, the PCI bus with wired-OR INTx, the virtio
//! 1.x PCI transport and the virtio devices (blk, console, gpu, input, net,
//! vsock), plus the host-side vsock byte stream.
//!
//! Devices are plain structs; the ones other threads need (IOAPIC, PIT, RTC,
//! UART, virtio cores) are cheap `Arc<Mutex<..>>` handles. Guest-controlled
//! input never panics: malformed descriptors, sizes and commands are logged
//! once and ignored.

pub mod clock;
pub mod cmos_rtc;
pub mod ioapic;
pub mod pci_bus;
pub mod pic8259;
pub mod pit;
pub mod uart16550;
pub mod virtio_blk;
pub mod virtio_console;
pub mod virtio_gpu;
pub mod virtio_input;
pub mod virtio_net;
pub mod virtio_pci;
pub mod virtio_vsock;
pub mod vsock_stream;

pub use clock::{host_clock, host_now_ns, Clock, FakeClock};
pub use cmos_rtc::CmosRtc;
pub use ioapic::Ioapic;
pub use pci_bus::PciBus;
pub use pic8259::Pic8259;
pub use pit::Pit;
pub use uart16550::Uart16550;
pub use virtio_blk::VirtioBlk;
pub use virtio_console::{ConsoleHost, VirtioConsole};
pub use virtio_gpu::{ScanoutBuffer, SharedScanout, VirtioGpu};
pub use virtio_input::{InputEvent, InputHost, InputKind, VirtioInput};
pub use virtio_net::{NetBackend, NetHost, VirtioNet};
pub use virtio_pci::{Core, Transport, VirtioDevice, VirtioPci};
pub use virtio_vsock::{VirtioVsock, VsockHost};
pub use vsock_stream::{ByteStream, VsockStream};
