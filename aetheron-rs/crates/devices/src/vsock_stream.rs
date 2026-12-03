//! A blocking byte stream from the host to a vsock port inside Android, built
//! on the vsock device's host-initiated streams. Used by the adb client.

use crate::virtio_vsock::VsockHost;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// A bidirectional byte stream (adb talks over any implementation).
pub trait ByteStream {
    /// Writes all of `data`; false once the stream is closed.
    fn write(&mut self, data: &[u8]) -> bool;
    /// Fills `buf`, waiting up to `timeout_ms`; false on timeout or close.
    fn read_exact(&mut self, buf: &mut [u8], timeout_ms: i32) -> bool;
}

#[derive(Default)]
struct State {
    rx: VecDeque<u8>,
    connected: bool,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct VsockStream {
    vsock: VsockHost,
    handle: Option<u32>,
    shared: Arc<Shared>,
}

impl VsockStream {
    pub fn new(vsock: VsockHost) -> VsockStream {
        VsockStream { vsock, handle: None, shared: Arc::new(Shared::default()) }
    }

    /// False if nothing listens on the port (yet) or Android does not answer in time.
    pub fn connect(&mut self, guest_port: u32, timeout_ms: i32) -> bool {
        self.close();
        self.shared = Arc::new(Shared::default());
        // The callbacks run on a vCPU thread with the device locked; they only touch our own state.
        let (s1, s2) = (self.shared.clone(), self.shared.clone());
        let handle = self.vsock.connect(
            guest_port,
            Box::new(move |data| {
                s1.lock().rx.extend(data.iter().copied());
                s1.cv.notify_all();
            }),
            Box::new(move |connected| {
                let mut g = s2.lock();
                if connected {
                    g.connected = true;
                } else {
                    g.closed = true;
                }
                drop(g);
                s2.cv.notify_all();
            }),
        );
        self.handle = Some(handle);
        let timeout = Duration::from_millis(timeout_ms.max(0) as u64);
        let g = self.shared.lock();
        let (g, _) = self
            .shared
            .cv
            .wait_timeout_while(g, timeout, |s| !(s.connected || s.closed))
            .unwrap_or_else(|e| e.into_inner());
        let ok = g.connected && !g.closed;
        drop(g);
        if !ok {
            self.close();
        }
        ok
    }

    pub fn close(&mut self) {
        if let Some(h) = self.handle.take() {
            self.vsock.close(h); // after this no callback runs any more
        }
    }

    pub fn is_open(&self) -> bool {
        self.handle.is_some() && !self.shared.lock().closed
    }
}

impl Drop for VsockStream {
    fn drop(&mut self) {
        self.close();
    }
}

impl ByteStream for VsockStream {
    fn write(&mut self, data: &[u8]) -> bool {
        if self.shared.lock().closed {
            return false;
        }
        match self.handle {
            Some(h) => self.vsock.send(h, data),
            None => false,
        }
    }

    fn read_exact(&mut self, buf: &mut [u8], timeout_ms: i32) -> bool {
        let len = buf.len();
        let timeout = Duration::from_millis(timeout_ms.max(0) as u64);
        let g = self.shared.lock();
        let (mut g, _) = self
            .shared
            .cv
            .wait_timeout_while(g, timeout, |s| s.rx.len() < len && !s.closed)
            .unwrap_or_else(|e| e.into_inner());
        if g.rx.len() < len {
            return false;
        }
        for b in buf.iter_mut() {
            *b = g.rx.pop_front().unwrap_or(0);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_pci::testutil::*;
    use crate::virtio_vsock::*;
    use aetheron_core::{le, GuestMemory, PciDevice};

    fn guest_packet(src_port: u32, dst_port: u32, op: u16, payload: &[u8], buf_alloc: u32) -> Vec<u8> {
        let mut h = vec![0u8; 44];
        le::put_u64(&mut h, 0, GUEST_CID);
        le::put_u64(&mut h, 8, HOST_CID);
        le::put_u32(&mut h, 16, src_port);
        le::put_u32(&mut h, 20, dst_port);
        le::put_u32(&mut h, 24, payload.len() as u32);
        le::put_u16(&mut h, 28, 1);
        le::put_u16(&mut h, 30, op);
        le::put_u32(&mut h, 36, buf_alloc);
        h.extend_from_slice(payload);
        h
    }

    #[test]
    fn connect_times_out_when_nobody_answers() {
        let m = mem(1 << 20);
        let mut dev = VirtioVsock::new_vsock(m);
        bring_up(&mut dev, 3, 8);
        let mut s = VsockStream::new(dev.host());
        assert!(!s.connect(5555, 20));
        assert!(!s.is_open());
        assert!(!s.write(b"x"));
        let mut b = [0u8; 1];
        assert!(!s.read_exact(&mut b, 10));
    }

    #[test]
    fn write_and_read_exact_over_an_established_stream() {
        let m = mem(1 << 20);
        let mut dev = VirtioVsock::new_vsock(m.clone());
        bring_up(&mut dev, 3, 8);
        let mut rx = Ring::new(&m, 0);
        for i in 0..4u16 {
            rx.desc(i, 0x40_000 + 256 * i as u64, 256, 2, 0);
            rx.publish(i);
        }
        let mut tx = Ring::new(&m, 1);
        dev.bar_write(0x3000, 4, 0);

        let host = dev.host();
        let t = std::thread::spawn(move || {
            let mut s = VsockStream::new(host);
            let ok = s.connect(5555, 5000);
            (ok, s)
        });
        // Wait for the REQUEST to appear in the guest's receive buffer.
        let mut spins = 0;
        while rx.used_idx() == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
            spins += 1;
            assert!(spins < 5000, "no REQUEST");
        }
        let mut req = [0u8; 44];
        m.read(0x40_000, &mut req);
        let handle = le::u32_at(&req, 16);
        assert_eq!((le::u16_at(&req, 30), le::u32_at(&req, 20)), (OP_REQUEST, 5555));
        let mut send = |dev: &mut VirtioVsock, pkt: Vec<u8>| {
            m.write(0x20_000, &pkt);
            tx.desc(0, 0x20_000, pkt.len() as u32, 0, 0);
            tx.publish(0);
            dev.bar_write(0x3004, 4, 1);
        };
        send(&mut dev, guest_packet(5555, handle, OP_RESPONSE, &[], 4096));
        let (ok, mut s) = t.join().unwrap();
        assert!(ok);
        assert!(s.is_open());

        assert!(s.write(b"hello"));
        assert_eq!(rx.used_idx(), 2);
        let mut b = [0u8; 44 + 5];
        m.read(0x40_000 + 256, &mut b);
        assert_eq!(le::u16_at(&b, 30), OP_RW);
        assert_eq!(&b[44..], b"hello");

        send(&mut dev, guest_packet(5555, handle, OP_RW, b"xyz12", 4096));
        let mut got = [0u8; 3];
        assert!(s.read_exact(&mut got, 100));
        assert_eq!(&got, b"xyz");
        let mut more = [0u8; 4];
        assert!(!s.read_exact(&mut more, 20), "only two bytes are left");
        let mut two = [0u8; 2];
        assert!(s.read_exact(&mut two, 20));
        assert_eq!(&two, b"12");

        send(&mut dev, guest_packet(5555, handle, OP_SHUTDOWN, &[], 4096));
        assert!(!s.write(b"late"));
        assert!(!s.is_open());
        s.close();
    }
}
