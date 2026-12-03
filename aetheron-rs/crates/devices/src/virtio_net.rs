//! virtio-net (virtio spec 5.1) in front of a [`NetBackend`] (the user-mode
//! NAT). No offloads: the guest computes its own checksums and sends plain
//! Ethernet frames.

use crate::virtio_pci::{lock_core, Core, Transport, VirtioDevice, VirtioPci};
use aetheron_core::{trace_once, GuestMemory};
use std::sync::{Arc, Mutex};

const F_MAC: u64 = 1 << 5;
const F_STATUS: u64 = 1 << 16;
/// struct virtio_net_hdr with num_buffers (VERSION_1).
const HDR_LEN: usize = 12;

/// The network behind the device: frames from the guest go in, frames for the
/// guest come out. Implemented by the user-mode NAT.
pub trait NetBackend: Send {
    fn from_guest(&self, frame: &[u8]);
    fn pop_to_guest(&self) -> Option<Vec<u8>>;
}

pub struct NetDev {
    backend: Box<dyn NetBackend>,
    held: Option<Vec<u8>>, // a frame waiting for a receive buffer
}

pub type VirtioNet = VirtioPci<NetDev>;

impl VirtioPci<NetDev> {
    pub fn new_net(mem: Arc<dyn GuestMemory>, mac: [u8; 6], backend: Box<dyn NetBackend>) -> VirtioNet {
        let mut t = Transport::new(mem, 1, 0x020000, 2, 256, 8);
        t.device_features |= F_MAC | F_STATUS;
        t.device_config[..6].copy_from_slice(&mac);
        t.device_config[6] = 1; // VIRTIO_NET_S_LINK_UP
        VirtioPci::new(t, NetDev { backend, held: None })
    }

    pub fn host(&self) -> NetHost {
        NetHost(self.core())
    }
}

/// Host-side handle for the NAT thread.
#[derive(Clone)]
pub struct NetHost(Arc<Mutex<Core<NetDev>>>);

impl NetHost {
    /// Moves frames from the backend into guest receive buffers (thread-safe).
    pub fn pump_rx(&self) {
        let mut g = lock_core(&self.0);
        let Core { t, dev } = &mut *g;
        dev.pump_rx(t);
    }
}

impl NetDev {
    fn pump_rx(&mut self, t: &mut Transport) {
        if !t.queue_ready(0) {
            return;
        }
        let mut any = false;
        loop {
            if self.held.is_none() {
                self.held = self.backend.pop_to_guest();
            }
            let Some(frame) = self.held.as_ref() else { break };
            let Some(c) = t.pop_chain(0) else { break }; // no receive buffer: keep the frame for later
            let mut hdr = [0u8; HDR_LEN];
            hdr[10] = 1; // num_buffers = 1
            let cap = c.writable_capacity() as usize;
            let mut n = 0;
            if cap >= HDR_LEN + frame.len() {
                n = t.scatter_writable(&c, &hdr, 0);
                n += t.scatter_writable(&c, frame, HDR_LEN as u32);
            } else {
                trace_once!("net-rx-small", "virtio-net: receive buffer too small ({} bytes) for a {}-byte frame", cap, frame.len());
            }
            t.push_used(0, c.head, n);
            self.held = None;
            any = true;
        }
        if any {
            t.notify_queue(0);
        }
    }
}

impl VirtioDevice for NetDev {
    fn on_queue_notify(&mut self, t: &mut Transport, q: u16) {
        if q == 0 {
            self.pump_rx(t); // guest added receive buffers
            return;
        }
        if q != 1 {
            return;
        }
        let mut any = false;
        while let Some(c) = t.pop_chain(1) {
            let pkt = t.gather_readable(&c);
            if pkt.len() > HDR_LEN {
                self.backend.from_guest(&pkt[HDR_LEN..]);
            }
            t.push_used(1, c.head, 0);
            any = true;
        }
        if any {
            t.notify_queue(1);
        }
        self.pump_rx(t); // replies generated synchronously (ARP, DHCP ...)
    }

    fn on_reset(&mut self, _t: &mut Transport) {
        self.held = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_pci::testutil::*;
    use aetheron_core::PciDevice;
    use std::collections::VecDeque;

    /// Answers ARP requests for 10.0.2.2 like the NAT gateway does.
    #[derive(Clone, Default)]
    struct FakeNat {
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
        out: Arc<Mutex<VecDeque<Vec<u8>>>>,
    }

    impl NetBackend for FakeNat {
        fn from_guest(&self, f: &[u8]) {
            self.sent.lock().unwrap().push(f.to_vec());
            // ARP request (ethertype 0806, op 1) for 10.0.2.2
            if f.len() >= 42 && f[12] == 0x08 && f[13] == 0x06 && f[21] == 1 && f[38..42] == [10, 0, 2, 2] {
                let gw = [0x52, 0x55, 0x0A, 0x00, 0x02, 0x02];
                let mut r = vec![0u8; 42];
                r[0..6].copy_from_slice(&f[6..12]);
                r[6..12].copy_from_slice(&gw);
                r[12..14].copy_from_slice(&[0x08, 0x06]);
                r[14..20].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
                r[20..22].copy_from_slice(&[0, 2]);
                r[22..28].copy_from_slice(&gw);
                r[28..32].copy_from_slice(&[10, 0, 2, 2]);
                r[32..38].copy_from_slice(&f[22..28]);
                r[38..42].copy_from_slice(&f[28..32]);
                self.out.lock().unwrap().push_back(r);
            }
        }
        fn pop_to_guest(&self) -> Option<Vec<u8>> {
            self.out.lock().unwrap().pop_front()
        }
    }

    fn arp_request(mac: &[u8; 6]) -> Vec<u8> {
        let mut f = vec![0u8; HDR_LEN + 42];
        let e = &mut f[HDR_LEN..];
        e[0..6].fill(0xFF);
        e[6..12].copy_from_slice(mac);
        e[12..14].copy_from_slice(&[0x08, 0x06]);
        e[14..20].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
        e[20..22].copy_from_slice(&[0, 1]);
        e[22..28].copy_from_slice(mac);
        e[28..32].copy_from_slice(&[10, 0, 2, 15]);
        e[38..42].copy_from_slice(&[10, 0, 2, 2]);
        f
    }

    #[test]
    fn arp_round_trip_through_the_queues() {
        let m = mem(1 << 20);
        let mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        let nat = FakeNat::default();
        let mut dev = VirtioNet::new_net(m.clone(), mac, Box::new(nat.clone()));
        assert_eq!(dev.config_read(2, 2), 0x1041);
        for (i, b) in mac.iter().enumerate() {
            assert_eq!(dev.bar_read(0x2000 + i as u64, 1), *b as u64);
        }
        assert_eq!(dev.bar_read(0x2006, 2), 1, "link up");
        bring_up(&mut dev, 2, 8);

        let mut rx = Ring::new(&m, 0);
        rx.desc(0, 0x20_000, 2048, 2, 0);
        rx.publish(0);
        let mut tx = Ring::new(&m, 1);
        let req = arp_request(&mac);
        m.write(0x10_000, &req);
        tx.desc(0, 0x10_000, req.len() as u32, 0, 0);
        tx.publish(0);
        dev.bar_write(0x3004, 4, 1);

        assert_eq!(tx.used_idx(), 1);
        assert_eq!(nat.sent.lock().unwrap()[0], req[HDR_LEN..]);
        assert_eq!(rx.used_idx(), 1);
        assert_eq!(rx.used_elem(0), (0, (HDR_LEN + 42) as u32));
        let mut got = vec![0u8; HDR_LEN + 42];
        m.read(0x20_000, &mut got);
        assert_eq!(&got[..HDR_LEN], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        assert_eq!(&got[HDR_LEN + 6..HDR_LEN + 12], &[0x52, 0x55, 0x0A, 0x00, 0x02, 0x02]);
        assert_eq!(&got[HDR_LEN + 12..HDR_LEN + 14], &[0x08, 0x06]);
        assert_eq!(&got[HDR_LEN + 20..HDR_LEN + 22], &[0, 2], "ARP reply");
    }

    #[test]
    fn frame_is_held_until_a_buffer_is_posted() {
        let m = mem(1 << 20);
        let nat = FakeNat::default();
        let mut dev = VirtioNet::new_net(m.clone(), [2; 6], Box::new(nat.clone()));
        let host = dev.host();
        bring_up(&mut dev, 2, 8);
        nat.out.lock().unwrap().push_back(vec![0xAB; 60]);
        nat.out.lock().unwrap().push_back(vec![0xCD; 30]);
        host.pump_rx(); // no buffers: first frame held, second stays in the backend
        assert_eq!(nat.out.lock().unwrap().len(), 1);
        let mut rx = Ring::new(&m, 0);
        rx.desc(0, 0x20_000, 128, 2, 0);
        rx.publish(0);
        dev.bar_write(0x3000, 4, 0);
        assert_eq!(rx.used_idx(), 1);
        assert_eq!(rx.used_elem(0).1, (HDR_LEN + 60) as u32);
        rx.desc(1, 0x21_000, 128, 2, 0);
        rx.publish(1);
        host.pump_rx();
        assert_eq!(rx.used_idx(), 2);
        assert_eq!(rx.used_elem(1).1, (HDR_LEN + 30) as u32);
    }

    #[test]
    fn oversized_frame_is_dropped_with_empty_completion() {
        let m = mem(1 << 20);
        let nat = FakeNat::default();
        let mut dev = VirtioNet::new_net(m.clone(), [2; 6], Box::new(nat.clone()));
        bring_up(&mut dev, 2, 8);
        nat.out.lock().unwrap().push_back(vec![1; 200]);
        let mut rx = Ring::new(&m, 0);
        rx.desc(0, 0x20_000, 64, 2, 0);
        rx.publish(0);
        dev.bar_write(0x3000, 4, 0);
        assert_eq!(rx.used_idx(), 1);
        assert_eq!(rx.used_elem(0).1, 0);
    }
}
