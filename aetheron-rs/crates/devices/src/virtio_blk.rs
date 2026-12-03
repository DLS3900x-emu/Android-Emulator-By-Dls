//! virtio-blk (virtio spec 5.2) backed by a [`BlockBackend`].

use crate::virtio_pci::{Transport, VirtioDevice, VirtioPci, VirtqChain};
use aetheron_core::{le, trace, trace_once, BlockBackend, GuestMemory};
use std::sync::Arc;

const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_BLK_SIZE: u64 = 1 << 6;
const F_FLUSH: u64 = 1 << 9;
const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;
const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;
const QUEUE_SIZE: u16 = 256;
const SEG_MAX: u32 = QUEUE_SIZE as u32 - 2;
/// One data descriptor larger than this is refused (guest-controlled length).
const MAX_SEGMENT: u32 = 64 << 20;

pub struct BlkDev {
    backend: Box<dyn BlockBackend>,
    serial: [u8; 20],
    bounce: Vec<u8>,
}

pub type VirtioBlk = VirtioPci<BlkDev>;

impl VirtioPci<BlkDev> {
    /// `read_only` only advertises VIRTIO_BLK_F_RO; writes are always passed to
    /// the backend, which refuses them with an I/O error when it is read-only.
    pub fn new_blk(mem: Arc<dyn GuestMemory>, backend: Box<dyn BlockBackend>, serial: &str, read_only: bool) -> VirtioBlk {
        let mut t = Transport::new(mem, 2, 0x018000, 1, QUEUE_SIZE, 24);
        t.device_features |= F_SEG_MAX | F_BLK_SIZE | F_FLUSH;
        if read_only {
            t.device_features |= F_RO;
        }
        let bytes = backend.size_bytes();
        let sectors = bytes / 512;
        le::put_u64(&mut t.device_config, 0, sectors);
        le::put_u32(&mut t.device_config, 12, SEG_MAX);
        le::put_u32(&mut t.device_config, 20, 512);
        let mut s = [0u8; 20];
        let n = serial.len().min(20);
        s[..n].copy_from_slice(&serial.as_bytes()[..n]);
        trace!("virtio-blk '{}': {} sectors ({} MiB)", serial, sectors, bytes >> 20);
        VirtioPci::new(t, BlkDev { backend, serial: s, bounce: Vec::new() })
    }
}

impl BlkDev {
    fn handle_request(&mut self, t: &Transport, c: &VirtqChain, written: &mut u32) -> u8 {
        *written = 0;
        let Some(first) = c.bufs.first() else { return S_IOERR };
        if c.bufs.len() < 2 || first.device_writable || first.len < 16 {
            trace_once!("blk-malformed", "virtio-blk: malformed request");
            return S_IOERR;
        }
        let mut hdr = [0u8; 16];
        if !t.mem.read(first.gpa, &mut hdr) {
            return S_IOERR;
        }
        let rtype = le::u32_at(&hdr, 0);
        let sector = le::u64_at(&hdr, 8);

        // Data descriptors: everything between the header and the status byte,
        // which is the last byte of the last descriptor.
        let st = c.bufs[c.bufs.len() - 1];
        let mut data: Vec<(u64, u32, bool)> =
            c.bufs[1..c.bufs.len() - 1].iter().map(|b| (b.gpa, b.len, b.device_writable)).collect();
        if st.len > 1 {
            data.push((st.gpa, st.len - 1, st.device_writable));
        }

        match rtype {
            T_IN | T_OUT => {
                let Some(mut off) = sector.checked_mul(512) else { return S_IOERR };
                let size = self.backend.size_bytes();
                for (gpa, len, writable) in data {
                    if (rtype == T_IN) != writable || len > MAX_SEGMENT {
                        return S_IOERR;
                    }
                    if off.checked_add(len as u64).map_or(true, |e| e > size) {
                        return S_IOERR;
                    }
                    self.bounce.resize(len as usize, 0);
                    let ok = if rtype == T_IN {
                        self.backend.read(off, &mut self.bounce) && t.mem.write(gpa, &self.bounce)
                    } else {
                        t.mem.read(gpa, &mut self.bounce) && self.backend.write(off, &self.bounce)
                    };
                    if !ok {
                        trace!("virtio-blk: {} failed at offset 0x{:x} len {}", if rtype == T_IN { "read" } else { "write" }, off, len);
                        return S_IOERR;
                    }
                    if rtype == T_IN {
                        *written += len;
                    }
                    off += len as u64;
                }
                S_OK
            }
            T_FLUSH => {
                if self.backend.flush() {
                    S_OK
                } else {
                    S_IOERR
                }
            }
            T_GET_ID => {
                if let Some(&(gpa, len, _)) = data.iter().find(|d| d.2) {
                    let n = len.min(20);
                    t.mem.write(gpa, &self.serial[..n as usize]);
                    *written += n;
                }
                S_OK
            }
            other => {
                trace_once!(format!("blk-type-{other}"), "virtio-blk: unsupported request type {}", other);
                S_UNSUPP
            }
        }
    }
}

impl VirtioDevice for BlkDev {
    fn on_queue_notify(&mut self, t: &mut Transport, q: u16) {
        if q != 0 {
            return;
        }
        let mut any = false;
        while let Some(c) = t.pop_chain(0) {
            let mut written = 0;
            let status = self.handle_request(t, &c, &mut written);
            if let Some(last) = c.bufs.last() {
                if last.device_writable && last.len >= 1 {
                    t.mem.write(last.gpa + last.len as u64 - 1, &[status]);
                    written += 1;
                }
            }
            t.push_used(0, c.head, written);
            any = true;
        }
        if any {
            t.notify_queue(0);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pci_bus::PciBus;
    use crate::virtio_pci::testutil::*;
    use aetheron_core::{PciDevice, VecMemory};

    pub struct MemDisk {
        pub data: Vec<u8>,
        pub read_only: bool,
        pub flushes: u32,
    }

    impl MemDisk {
        pub fn new(sectors: usize) -> MemDisk {
            let mut data = vec![0u8; sectors * 512];
            for (i, b) in data.iter_mut().enumerate() {
                *b = (i / 512) as u8 ^ (i % 251) as u8;
            }
            MemDisk { data, read_only: false, flushes: 0 }
        }
    }

    impl BlockBackend for MemDisk {
        fn size_bytes(&self) -> u64 {
            self.data.len() as u64
        }
        fn read(&mut self, offset: u64, buf: &mut [u8]) -> bool {
            let o = offset as usize;
            match self.data.get(o..o + buf.len()) {
                Some(s) => {
                    buf.copy_from_slice(s);
                    true
                }
                None => false,
            }
        }
        fn write(&mut self, offset: u64, buf: &[u8]) -> bool {
            let o = offset as usize;
            if self.read_only || o + buf.len() > self.data.len() {
                return false;
            }
            self.data[o..o + buf.len()].copy_from_slice(buf);
            true
        }
        fn flush(&mut self) -> bool {
            self.flushes += 1;
            true
        }
    }

    const HDR: u64 = 0x10_000;
    const BUF: u64 = 0x11_000;
    const STATUS: u64 = 0x12_000;

    fn request(m: &VecMemory, ring: &mut Ring, rtype: u32, sector: u64, data_len: u32, data_flags: u16) {
        let mut h = [0u8; 16];
        le::put_u32(&mut h, 0, rtype);
        le::put_u64(&mut h, 8, sector);
        m.write(HDR, &h);
        ring.desc(0, HDR, 16, 1, 1);
        if data_len > 0 {
            ring.desc(1, BUF, data_len, data_flags | 1, 2);
            ring.desc(2, STATUS, 1, 2, 0);
        } else {
            ring.desc(1, STATUS, 1, 2, 0);
        }
        m.write(STATUS, &[0xFF]);
        ring.publish(0);
    }

    fn make(disk: MemDisk) -> (VirtioBlk, Arc<VecMemory>, Arc<RecordingIrq>) {
        let m = mem(1 << 20);
        let mut dev = VirtioBlk::new_blk(m.clone(), Box::new(disk), "AETHERON-DISK-0001-XYZ", false);
        let irq = RecordingIrq::new();
        dev.set_irq(irq.clone(), 17);
        bring_up(&mut dev, 1, 8);
        (dev, m, irq)
    }

    #[test]
    fn transport_round_trip_reads_a_sector() {
        let disk = MemDisk::new(64);
        let expect = disk.data[5 * 512..6 * 512].to_vec();
        let (mut dev, m, irq) = make(disk);
        // Identity: modern virtio-blk, capacity and geometry in device config.
        assert_eq!(dev.config_read(0, 4) & 0xFFFF, 0x1AF4);
        assert_eq!(dev.config_read(2, 2), 0x1042);
        assert_eq!(dev.bar_read(0x2000, 4), 64);
        assert_eq!(dev.bar_read(0x2000 + 12, 4), 254);
        assert_eq!(dev.bar_read(0x2000 + 20, 4), 512);
        assert_eq!(dev.bar_read(0x12, 2), 1);
        assert_eq!(dev.bar_read(0x1E, 2), 0);

        let mut ring = Ring::new(&m, 0);
        request(&m, &mut ring, T_IN, 5, 512, 2);
        dev.bar_write(0x3000, 4, 0);
        assert_eq!(ring.used_idx(), 1);
        assert_eq!(ring.used_elem(0), (0, 513));
        let mut got = vec![0u8; 512];
        m.read(BUF, &mut got);
        assert_eq!(got, expect);
        let mut st = [0u8];
        m.read(STATUS, &mut st);
        assert_eq!(st[0], S_OK);

        // INTx asserted until the ISR is read.
        assert_eq!(irq.last_level(17), Some(true));
        assert_eq!(dev.config_read(0x06, 2) & 0x08, 0x08);
        assert_eq!(dev.bar_read(0x1000, 1), 1);
        assert_eq!(irq.last_level(17), Some(false));
        assert_eq!(dev.config_read(0x06, 2) & 0x08, 0);
    }

    #[test]
    fn write_flush_get_id_and_errors() {
        let (mut dev, m, _) = make(MemDisk::new(64));
        let mut ring = Ring::new(&m, 0);
        let mut st = [0u8];

        m.write(BUF, &[0xAB; 512]);
        request(&m, &mut ring, T_OUT, 9, 512, 0);
        dev.bar_write(0x3000, 4, 0);
        m.read(STATUS, &mut st);
        assert_eq!(st[0], S_OK);
        request(&m, &mut ring, T_IN, 9, 512, 2);
        m.write(BUF, &[0; 512]);
        dev.bar_write(0x3000, 4, 0);
        let mut got = [0u8; 512];
        m.read(BUF, &mut got);
        assert_eq!(got, [0xAB; 512]);

        request(&m, &mut ring, T_FLUSH, 0, 0, 0);
        dev.bar_write(0x3000, 4, 0);
        m.read(STATUS, &mut st);
        assert_eq!(st[0], S_OK);

        request(&m, &mut ring, T_GET_ID, 0, 20, 2);
        dev.bar_write(0x3000, 4, 0);
        let mut id = [0u8; 20];
        m.read(BUF, &mut id);
        assert_eq!(&id, b"AETHERON-DISK-0001-X");

        // out of range, wrong direction, unknown type
        request(&m, &mut ring, T_IN, 64, 512, 2);
        dev.bar_write(0x3000, 4, 0);
        m.read(STATUS, &mut st);
        assert_eq!(st[0], S_IOERR);
        request(&m, &mut ring, T_IN, 0, 512, 0); // buffer not device-writable
        dev.bar_write(0x3000, 4, 0);
        m.read(STATUS, &mut st);
        assert_eq!(st[0], S_IOERR);
        request(&m, &mut ring, 99, 0, 0, 0);
        dev.bar_write(0x3000, 4, 0);
        m.read(STATUS, &mut st);
        assert_eq!(st[0], S_UNSUPP);
        assert_eq!(ring.used_idx(), 7);
    }

    #[test]
    fn read_only_backend_fails_writes() {
        let mut disk = MemDisk::new(8);
        disk.read_only = true;
        let m = mem(1 << 20);
        let mut dev = VirtioBlk::new_blk(m.clone(), Box::new(disk), "ro", true);
        assert_eq!(dev.bar_read(0x04, 4) & 0x20, 0x20, "RO feature offered");
        bring_up(&mut dev, 1, 8);
        let mut ring = Ring::new(&m, 0);
        request(&m, &mut ring, T_OUT, 1, 512, 0);
        dev.bar_write(0x3000, 4, 0);
        let mut st = [0u8];
        m.read(STATUS, &mut st);
        assert_eq!(st[0], S_IOERR);
    }

    #[test]
    fn malformed_chains_do_not_panic() {
        let (mut dev, m, _) = make(MemDisk::new(8));
        let mut ring = Ring::new(&m, 0);
        // single descriptor, no status
        ring.desc(0, HDR, 16, 0, 0);
        ring.publish(0);
        dev.bar_write(0x3000, 4, 0);
        // descriptor loop
        ring.desc(0, HDR, 16, 1, 1);
        ring.desc(1, HDR, 16, 1, 0);
        ring.publish(0);
        dev.bar_write(0x3000, 4, 0);
        // index out of range
        ring.desc(0, HDR, 16, 1, 200);
        ring.publish(0);
        dev.bar_write(0x3000, 4, 0);
        // indirect
        ring.desc(0, HDR, 16, 4, 0);
        ring.publish(0);
        dev.bar_write(0x3000, 4, 0);
        // header pointing outside memory
        ring.desc(0, 1 << 40, 16, 1, 1);
        ring.desc(1, STATUS, 1, 2, 0);
        ring.publish(0);
        dev.bar_write(0x3000, 4, 0);
        // notify for a queue that does not exist, bad offsets
        dev.bar_write(0x3000 + 4 * 7, 4, 0);
        dev.bar_write(0x2FFF, 4, 0);
        assert_eq!(dev.bar_read(0x3FF0, 4), 0);
    }

    #[test]
    fn reset_and_feature_rejection() {
        let m = mem(1 << 20);
        let mut dev = VirtioBlk::new_blk(m, Box::new(MemDisk::new(8)), "x", false);
        dev.bar_write(0x14, 1, 3);
        dev.bar_write(0x08, 4, 0);
        dev.bar_write(0x0C, 4, 1 << 3); // a feature that is not offered, no VERSION_1
        dev.bar_write(0x14, 1, 0x0B);
        assert_eq!(dev.bar_read(0x14, 1) & 0x08, 0, "FEATURES_OK refused");
        dev.bar_write(0x14, 1, 0);
        assert_eq!(dev.bar_read(0x14, 1), 0);
        assert_eq!(dev.bar_read(0x0C, 4), 0);
        // queue size must be a power of two within the maximum
        dev.bar_write(0x16, 2, 0);
        dev.bar_write(0x18, 2, 100);
        assert_eq!(dev.bar_read(0x18, 2), 256);
        dev.bar_write(0x18, 2, 64);
        assert_eq!(dev.bar_read(0x18, 2), 64);
        dev.bar_write(0x16, 2, 5); // nonexistent queue
        assert_eq!(dev.bar_read(0x18, 2), 0);
    }

    #[test]
    fn two_devices_share_one_intx_line() {
        let irq = RecordingIrq::new();
        let mut bus = PciBus::new(irq.clone());
        let m = mem(1 << 20);
        for slot in [1u8, 2] {
            let dev = VirtioBlk::new_blk(m.clone(), Box::new(MemDisk::new(8)), "d", false);
            assert!(bus.add_device(slot, Box::new(dev), 17));
        }
        // Raise both devices' interrupts by completing a request on each.
        let mut ring = Ring::new(&m, 0);
        let mut v = 0u64;
        for slot in [1u32, 2] {
            bus.io_write(0xCF8, 4, 0x8000_0000 | slot << 11 | 0x04);
            bus.io_write(0xCFC, 2, 0x06);
        }
        let bar = |slot: u32| PCI_BASE + (slot as u64 - 1) * 0x4000;
        const PCI_BASE: u64 = 0xC000_0000;
        let mut regs: Vec<(u32, u64)> = Vec::new();
        for slot in [1u32, 2] {
            // Minimal bring-up through MMIO, each device with its own queue region.
            let b = bar(slot);
            let mut w = |off: u64, val: u64| {
                let mut x = val;
                assert!(bus.handle_mmio(b + off, true, 4, &mut x));
            };
            w(0x14, 3);
            w(0x08, 1);
            w(0x0C, 1);
            w(0x14, 0x0B);
            w(0x16, 0);
            w(0x18, 8);
            w(0x20, DESC);
            w(0x28, AVAIL);
            w(0x30, USED);
            w(0x1C, 1);
            w(0x14, 0x0F);
            regs.push((slot, b));
        }
        request(&m, &mut ring, T_IN, 0, 512, 2);
        for &(_, b) in &regs {
            let mut x = 0;
            // Reuse the same ring contents for the second device: reset its avail index view.
            assert!(bus.handle_mmio(b + 0x3000, true, 4, &mut x));
        }
        assert_eq!(irq.last_level(17), Some(true));
        let isr = |bus: &PciBus, b: u64, v: &mut u64| {
            assert!(bus.handle_mmio(b + 0x1000, false, 1, v));
        };
        irq.clear();
        isr(&bus, regs[0].1, &mut v);
        assert!(irq.0.lock().unwrap().is_empty(), "line held by the second device");
        isr(&bus, regs[1].1, &mut v);
        assert_eq!(irq.last_level(17), Some(false));
    }
}
