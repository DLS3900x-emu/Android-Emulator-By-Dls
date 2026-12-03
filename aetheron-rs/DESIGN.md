# Aetheron (Rust) — design

A Windows x64 Android emulator in Rust: real Android (Cuttlefish x86_64
images) in a virtual machine on the Windows Hypervisor Platform (WHPX),
with a BlueStacks-style window. This is a from-scratch rewrite of the C++
version in `../src` (kept for reference while porting; it is not built).

## Crates

| crate | contents | platform |
|---|---|---|
| `core` | `GuestMemory`/`HostRam`, `PortDevice`, `MmioDevice`, `IrqSink`, `ApicSink`, `BlockBackend`, `PciDevice` + config-space helpers, trace log | any |
| `boot` | Android boot images (v3/v4), initrd + bootconfig, ramdisk inspection (LZ4-legacy / cpio, fstab suffix), Linux x86 boot-protocol loader, MP table | any |
| `disk` | Android sparse images, disk config (`aetheron_disk.cfg`), composite GPT disk (`BlockBackend`), vbmeta disable-verification | any |
| `net` | user-mode IPv4 NAT: ARP, DHCP, DNS, ICMP to gateway, TCP (retransmit, flow control), UDP | any (std sockets) |
| `devices` | IOAPIC, 8254 PIT, CMOS RTC, 16550 UART, 8259 PIC, PCI bus (type-1 config, BAR decode, wired-OR INTx), virtio 1.x PCI transport (split virtqueues, INTx), virtio-blk, virtio-console, virtio-gpu (2D), virtio-input (multi-touch + keyboard), virtio-net, virtio-vsock (guest- and host-initiated streams) | any |
| `host` | adb client (install/shell over any byte stream), OEM-lock responder (hvc10), zip reader (.xapk), key mapper | any |
| `whpx` | WHPX partition/vCPU/emulator: run loop, port and MMIO dispatch, CPUID fixups, INIT/SIPI for secondary CPUs, interrupt delivery | Windows |
| `app` | Win32 window, DX12 presenter, own chrome (top bar, sidebar, settings, controls editor), launcher provisioning, config | Windows |

Everything except `whpx` and `app` has unit tests that run on Linux
(`cargo test --workspace --exclude aetheron-whpx --exclude aetheron-app`).
The Windows executable is cross-built with
`cargo build --release --target x86_64-pc-windows-gnu -p aetheron-app`.

## Memory map

- RAM 0 .. min(RAM, 3 GiB); the rest at 4 GiB.
- 3 GiB .. 0xFEC00000: PCI BARs (assigned upwards from 0xC0000000, 16 KiB each).
- 0xFEC00000 IOAPIC, 0xFEE00000 LAPIC (inside the hypervisor).
- Kernel at 1 MiB, boot params at 0x10000, cmdline at 0x20000, GDT at 0x1000,
  MP table at 0xF0000, initrd just below the top of low RAM.

## PCI slots (bus 0)

1 disk, 2–5 hvc0–3, 6 gpu, 7 touchscreen, 8 keyboard, 9 net, 10 vsock,
11–26 hvc4–19. INTA# of slot *s* → GSI 16 + (s−1) mod 8 for slots < 11, the
service consoles share quiet lines. `androidboot.boot_devices` =
`pci0000:00/0000:00:01.0`.

## Threads

One thread per vCPU (WHPX run loop), one timer thread (PIT deadlines,
boot-stage polling), one display thread (DX12 present), the NAT thread, and
short-lived worker threads for adb jobs. Devices are behind mutexes; the
virtio transport's queue helpers are called with the device lock held.

## Conventions

- No panics on guest-controlled input: malformed descriptors, sizes and
  commands are logged once (`trace_once!`) and ignored.
- Guest-visible behaviour that is not implemented is logged, never faked.
- `unsafe` only in `core::memory` (shared RAM), `whpx` (FFI) and `app` (Win32).
