//! virtio-vsock (virtio spec 5.10). The guest is CID 3 and the only peer is
//! the host, CID 2.
//!
//! Host -> guest streams ([`VsockHost::connect`]) are how the host reaches
//! services inside Android, e.g. adbd on vsock port 5555. Guest -> host
//! streams come from Cuttlefish HALs that report to host-side tools; nothing
//! listens for those, so they are accepted and their data is consumed.

use crate::virtio_pci::{lock_core, Core, Transport, VirtioDevice, VirtioPci};
use aetheron_core::{le, trace_once, GuestMemory};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const HOST_CID: u64 = 2;
pub const GUEST_CID: u64 = 3;

/// struct virtio_vsock_hdr, 44 bytes, little endian.
const HDR_LEN: usize = 44;
const OFF_SRC_CID: usize = 0;
const OFF_DST_CID: usize = 8;
const OFF_SRC_PORT: usize = 16;
const OFF_DST_PORT: usize = 20;
const OFF_LEN: usize = 24;
const OFF_TYPE: usize = 28;
const OFF_OP: usize = 30;
const OFF_BUF_ALLOC: usize = 36;
const OFF_FWD_CNT: usize = 40;
const TYPE_STREAM: u16 = 1;
pub const OP_REQUEST: u16 = 1;
pub const OP_RESPONSE: u16 = 2;
pub const OP_RST: u16 = 3;
pub const OP_SHUTDOWN: u16 = 4;
pub const OP_RW: u16 = 5;
pub const OP_CREDIT_UPDATE: u16 = 6;
pub const OP_CREDIT_REQUEST: u16 = 7;
/// Receive window the host advertises per stream.
const BUF_ALLOC: u32 = 256 * 1024;
const MAX_PENDING: usize = 1024;
/// Per stream, host -> guest.
const MAX_QUEUED: usize = 256 * 1024;
const MAX_PAYLOAD: u32 = 64 * 1024;

/// Bytes arriving from the guest on a host-initiated stream.
pub type DataFn = Box<dyn FnMut(&[u8]) + Send>;
/// `true`: the guest accepted the stream; `false`: it was refused or closed.
pub type EventFn = Box<dyn FnMut(bool) + Send>;

struct Conn {
    /// Bytes received from the guest and consumed.
    fwd_cnt: u32,
    /// `fwd_cnt` the guest was last told about.
    last_credit: u32,
}

struct HostConn {
    guest_port: u32,
    established: bool,
    credit_requested: bool,
    on_data: Option<DataFn>,
    on_event: Option<EventFn>,
    rx_cnt: u32,
    last_credit: u32,
    tx_cnt: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    out: VecDeque<u8>,
}

pub struct VsockDev {
    conns: HashMap<(u32, u32), Conn>, // (guest port, host port)
    host_conns: BTreeMap<u32, HostConn>, // by host port (= handle)
    next_host_port: u32,
    pending: VecDeque<Vec<u8>>, // control packets waiting for a receive buffer
}

pub type VirtioVsock = VirtioPci<VsockDev>;

impl VirtioPci<VsockDev> {
    pub fn new_vsock(mem: Arc<dyn GuestMemory>) -> VirtioVsock {
        let mut t = Transport::new(mem, 19, 0x078000, 3, 128, 8);
        le::put_u64(&mut t.device_config, 0, GUEST_CID);
        VirtioPci::new(
            t,
            VsockDev { conns: HashMap::new(), host_conns: BTreeMap::new(), next_host_port: 0x4000_0000, pending: VecDeque::new() },
        )
    }

    pub fn host(&self) -> VsockHost {
        VsockHost(self.core())
    }
}

fn make_header(host_port: u32, guest_port: u32, op: u16, len: u32, fwd_cnt: u32) -> Vec<u8> {
    let mut h = vec![0u8; HDR_LEN];
    le::put_u64(&mut h, OFF_SRC_CID, HOST_CID);
    le::put_u64(&mut h, OFF_DST_CID, GUEST_CID);
    le::put_u32(&mut h, OFF_SRC_PORT, host_port);
    le::put_u32(&mut h, OFF_DST_PORT, guest_port);
    le::put_u32(&mut h, OFF_LEN, len);
    le::put_u16(&mut h, OFF_TYPE, TYPE_STREAM);
    le::put_u16(&mut h, OFF_OP, op);
    le::put_u32(&mut h, OFF_BUF_ALLOC, BUF_ALLOC);
    le::put_u32(&mut h, OFF_FWD_CNT, fwd_cnt);
    h
}

fn reply(pending: &mut VecDeque<Vec<u8>>, host_port: u32, guest_port: u32, op: u16, fwd_cnt: u32) {
    if pending.len() >= MAX_PENDING {
        return; // guest stopped reading; nothing useful to add
    }
    pending.push_back(make_header(host_port, guest_port, op, 0, fwd_cnt));
}

/// Host-side handle (cheap to clone, usable from any thread). Callbacks run
/// with the device locked (on a vCPU thread) and must not call back into it.
#[derive(Clone)]
pub struct VsockHost(Arc<Mutex<Core<VsockDev>>>);

impl VsockHost {
    /// Opens a stream to `guest_port`; returns the handle for `send`/`close`.
    pub fn connect(&self, guest_port: u32, on_data: DataFn, on_event: EventFn) -> u32 {
        let mut g = lock_core(&self.0);
        let Core { t, dev } = &mut *g;
        let port = dev.next_host_port;
        dev.next_host_port = dev.next_host_port.wrapping_add(1).max(0x4000_0000);
        dev.host_conns.insert(
            port,
            HostConn {
                guest_port,
                established: false,
                credit_requested: false,
                on_data: Some(on_data),
                on_event: Some(on_event),
                rx_cnt: 0,
                last_credit: 0,
                tx_cnt: 0,
                peer_buf_alloc: 0,
                peer_fwd_cnt: 0,
                out: VecDeque::new(),
            },
        );
        reply(&mut dev.pending, port, guest_port, OP_REQUEST, 0);
        dev.pump_rx(t);
        port
    }

    /// Queues bytes for the guest, waiting while the guest is slow to read.
    /// Returns false once the stream is gone.
    pub fn send(&self, handle: u32, data: &[u8]) -> bool {
        loop {
            {
                let mut g = lock_core(&self.0);
                let Core { t, dev } = &mut *g;
                match dev.host_conns.get_mut(&handle) {
                    None => return false,
                    Some(hc) if hc.out.len() < MAX_QUEUED => {
                        hc.out.extend(data.iter().copied());
                        dev.pump_rx(t);
                        return true;
                    }
                    Some(_) => {}
                }
            }
            std::thread::sleep(Duration::from_millis(2)); // guest is behind; wait outside the lock
        }
    }

    pub fn close(&self, handle: u32) {
        let mut g = lock_core(&self.0);
        let Core { t, dev } = &mut *g;
        if let Some(hc) = dev.host_conns.remove(&handle) {
            reply(&mut dev.pending, handle, hc.guest_port, OP_RST, hc.rx_cnt);
            dev.pump_rx(t);
        }
    }

    /// True while the stream exists (not reset, closed or refused).
    pub fn is_open(&self, handle: u32) -> bool {
        lock_core(&self.0).dev.host_conns.contains_key(&handle)
    }
}

impl VsockDev {
    fn handle_host_conn_packet(&mut self, host_port: u32, pkt: &[u8]) {
        let len = le::u32_at(pkt, OFF_LEN);
        let op = le::u16_at(pkt, OFF_OP);
        let Some(hc) = self.host_conns.get_mut(&host_port) else { return };
        hc.peer_buf_alloc = le::u32_at(pkt, OFF_BUF_ALLOC);
        hc.peer_fwd_cnt = le::u32_at(pkt, OFF_FWD_CNT);
        hc.credit_requested = false;
        match op {
            OP_RESPONSE => {
                hc.established = true;
                if let Some(f) = hc.on_event.as_mut() {
                    f(true);
                }
            }
            OP_RW => {
                let n = (len as usize).min(pkt.len() - HDR_LEN);
                hc.rx_cnt = hc.rx_cnt.wrapping_add(n as u32);
                if n > 0 {
                    if let Some(f) = hc.on_data.as_mut() {
                        f(&pkt[HDR_LEN..HDR_LEN + n]);
                    }
                }
                if hc.rx_cnt.wrapping_sub(hc.last_credit) >= BUF_ALLOC / 4 {
                    hc.last_credit = hc.rx_cnt;
                    reply(&mut self.pending, host_port, hc.guest_port, OP_CREDIT_UPDATE, hc.rx_cnt);
                }
            }
            OP_CREDIT_REQUEST => {
                hc.last_credit = hc.rx_cnt;
                reply(&mut self.pending, host_port, hc.guest_port, OP_CREDIT_UPDATE, hc.rx_cnt);
            }
            OP_SHUTDOWN | OP_RST => {
                if op == OP_SHUTDOWN {
                    reply(&mut self.pending, host_port, hc.guest_port, OP_RST, hc.rx_cnt);
                }
                if let Some(mut gone) = self.host_conns.remove(&host_port) {
                    if let Some(f) = gone.on_event.as_mut() {
                        f(false);
                    }
                }
            }
            _ => {} // credit update: the new window is already recorded
        }
    }

    fn handle_packet(&mut self, pkt: &[u8]) {
        let dst_cid = le::u64_at(pkt, OFF_DST_CID);
        let guest_port = le::u32_at(pkt, OFF_SRC_PORT);
        let host_port = le::u32_at(pkt, OFF_DST_PORT);
        let len = le::u32_at(pkt, OFF_LEN);
        let ty = le::u16_at(pkt, OFF_TYPE);
        let op = le::u16_at(pkt, OFF_OP);
        let key = (guest_port, host_port);

        if dst_cid != HOST_CID || ty != TYPE_STREAM {
            if dst_cid != HOST_CID {
                trace_once!(
                    format!("vsock-cid-{dst_cid}"),
                    "vsock: guest connected to CID {} (only the host, CID 2, exists)",
                    dst_cid
                );
            }
            if op != OP_RST {
                reply(&mut self.pending, host_port, guest_port, OP_RST, 0);
            }
            return;
        }
        if self.host_conns.get(&host_port).map_or(false, |h| h.guest_port == guest_port) {
            self.handle_host_conn_packet(host_port, pkt);
            return;
        }
        match op {
            OP_REQUEST => {
                trace_once!(
                    format!("vsock-port-{host_port}"),
                    "vsock: guest opened a stream to host port {} (accepted; data is consumed, no host app for it)",
                    host_port
                );
                self.conns.insert(key, Conn { fwd_cnt: 0, last_credit: 0 });
                reply(&mut self.pending, host_port, guest_port, OP_RESPONSE, 0);
            }
            OP_RW => match self.conns.get_mut(&key) {
                None => reply(&mut self.pending, host_port, guest_port, OP_RST, 0),
                Some(c) => {
                    c.fwd_cnt = c.fwd_cnt.wrapping_add(len);
                    // Tell the sender before its view of our free space runs low.
                    if c.fwd_cnt.wrapping_sub(c.last_credit) >= BUF_ALLOC / 4 {
                        c.last_credit = c.fwd_cnt;
                        let f = c.fwd_cnt;
                        reply(&mut self.pending, host_port, guest_port, OP_CREDIT_UPDATE, f);
                    }
                }
            },
            OP_CREDIT_REQUEST => match self.conns.get_mut(&key) {
                None => reply(&mut self.pending, host_port, guest_port, OP_RST, 0),
                Some(c) => {
                    c.last_credit = c.fwd_cnt;
                    let f = c.fwd_cnt;
                    reply(&mut self.pending, host_port, guest_port, OP_CREDIT_UPDATE, f);
                }
            },
            OP_SHUTDOWN => {
                // The peer answers a shutdown with RST to finish the close.
                let f = self.conns.remove(&key).map_or(0, |c| c.fwd_cnt);
                reply(&mut self.pending, host_port, guest_port, OP_RST, f);
            }
            OP_RST => {
                self.conns.remove(&key);
            }
            OP_RESPONSE | OP_CREDIT_UPDATE => {}
            other => {
                trace_once!(format!("vsock-op-{other}"), "vsock: unknown op {}", other);
                reply(&mut self.pending, host_port, guest_port, OP_RST, 0);
            }
        }
    }

    fn pump_rx(&mut self, t: &mut Transport) {
        if !t.queue_ready(0) {
            return;
        }
        let mut any = false;
        while !self.pending.is_empty() {
            let Some(c) = t.pop_chain(0) else { break };
            if let Some(front) = self.pending.pop_front() {
                let n = t.scatter_writable(&c, &front, 0);
                t.push_used(0, c.head, n);
                any = true;
            }
        }
        // Stream data, only once every control packet is out (keeps ordering).
        let mut buffers_left = self.pending.is_empty();
        for (&port, hc) in self.host_conns.iter_mut() {
            if !buffers_left {
                break;
            }
            while hc.established && !hc.out.is_empty() {
                let credit = hc.peer_buf_alloc.wrapping_sub(hc.tx_cnt.wrapping_sub(hc.peer_fwd_cnt));
                if credit == 0 || credit > hc.peer_buf_alloc {
                    // Window full: ask once for an update instead of waiting for the guest to volunteer one.
                    if !hc.credit_requested {
                        hc.credit_requested = true;
                        reply(&mut self.pending, port, hc.guest_port, OP_CREDIT_REQUEST, hc.rx_cnt);
                    }
                    break;
                }
                let Some(c) = t.pop_chain(0) else {
                    buffers_left = false;
                    break;
                };
                let cap = c.writable_capacity() as usize;
                if cap <= HDR_LEN {
                    t.push_used(0, c.head, 0);
                    any = true;
                    continue;
                }
                let n = hc.out.len().min(cap - HDR_LEN).min(credit as usize).min(MAX_PAYLOAD as usize);
                let mut pkt = make_header(port, hc.guest_port, OP_RW, n as u32, hc.rx_cnt);
                pkt.extend(hc.out.drain(..n));
                hc.last_credit = hc.rx_cnt;
                hc.tx_cnt = hc.tx_cnt.wrapping_add(n as u32);
                let done = t.scatter_writable(&c, &pkt, 0);
                t.push_used(0, c.head, done);
                any = true;
            }
        }
        // A credit request queued above still needs a buffer.
        while buffers_left && !self.pending.is_empty() {
            let Some(c) = t.pop_chain(0) else { break };
            if let Some(front) = self.pending.pop_front() {
                let n = t.scatter_writable(&c, &front, 0);
                t.push_used(0, c.head, n);
                any = true;
            }
        }
        if any {
            t.notify_queue(0);
        }
    }
}

impl VirtioDevice for VsockDev {
    fn on_queue_notify(&mut self, t: &mut Transport, q: u16) {
        if q == 1 {
            let mut any = false;
            while let Some(c) = t.pop_chain(1) {
                let pkt = t.gather_readable(&c);
                if pkt.len() >= HDR_LEN {
                    self.handle_packet(&pkt);
                }
                t.push_used(1, c.head, 0);
                any = true;
            }
            if any {
                t.notify_queue(1);
            }
        }
        if q != 2 {
            self.pump_rx(t);
        }
    }

    fn on_reset(&mut self, _t: &mut Transport) {
        self.conns.clear();
        self.pending.clear();
        let gone = std::mem::take(&mut self.host_conns);
        for (_, mut hc) in gone {
            if let Some(f) = hc.on_event.as_mut() {
                f(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_pci::testutil::*;
    use aetheron_core::{PciDevice, VecMemory};

    const RX_BUF: u64 = 0x40_000;
    const TX_BUF: u64 = 0x20_000;
    const RX_LEN: u32 = 64;

    struct Pkt {
        op: u16,
        src_port: u32,
        dst_port: u32,
        len: u32,
        fwd_cnt: u32,
        payload: Vec<u8>,
    }

    struct Rig {
        dev: VirtioVsock,
        m: Arc<VecMemory>,
        rx: Ring,
        tx: Ring,
        read_rx: u16,
    }

    fn guest_hdr(dst_cid: u64, src_port: u32, dst_port: u32, op: u16, len: u32, buf_alloc: u32, fwd: u32) -> Vec<u8> {
        let mut h = vec![0u8; HDR_LEN];
        le::put_u64(&mut h, OFF_SRC_CID, GUEST_CID);
        le::put_u64(&mut h, OFF_DST_CID, dst_cid);
        le::put_u32(&mut h, OFF_SRC_PORT, src_port);
        le::put_u32(&mut h, OFF_DST_PORT, dst_port);
        le::put_u32(&mut h, OFF_LEN, len);
        le::put_u16(&mut h, OFF_TYPE, TYPE_STREAM);
        le::put_u16(&mut h, OFF_OP, op);
        le::put_u32(&mut h, OFF_BUF_ALLOC, buf_alloc);
        le::put_u32(&mut h, OFF_FWD_CNT, fwd);
        h
    }

    impl Rig {
        fn new(rx_buffers: u16) -> Rig {
            let m = mem(1 << 20);
            let mut dev = VirtioVsock::new_vsock(m.clone());
            bring_up(&mut dev, 3, 8);
            let mut rx = Ring::new(&m, 0);
            for i in 0..rx_buffers {
                rx.desc(i, RX_BUF + RX_LEN as u64 * i as u64, RX_LEN, 2, 0);
                rx.publish(i);
            }
            let tx = Ring::new(&m, 1);
            let mut rig = Rig { dev, m, rx, tx, read_rx: 0 };
            rig.dev.bar_write(0x3000, 4, 0);
            rig
        }

        fn send(&mut self, bytes: &[u8]) {
            self.m.write(TX_BUF, bytes);
            self.tx.desc(0, TX_BUF, bytes.len() as u32, 0, 0);
            self.tx.publish(0);
            self.dev.bar_write(0x3004, 4, 1);
        }

        fn send_with_payload(&mut self, mut h: Vec<u8>, payload: &[u8]) {
            h.extend_from_slice(payload);
            self.send(&h);
        }

        fn recv(&mut self) -> Option<Pkt> {
            if self.rx.used_idx() == self.read_rx {
                return None;
            }
            let (head, len) = self.rx.used_elem(self.read_rx % 8);
            self.read_rx += 1;
            let mut b = vec![0u8; len as usize];
            self.m.read(RX_BUF + RX_LEN as u64 * head as u64, &mut b);
            assert_eq!(le::u64_at(&b, OFF_SRC_CID), HOST_CID);
            assert_eq!(le::u64_at(&b, OFF_DST_CID), GUEST_CID);
            assert_eq!(le::u32_at(&b, OFF_BUF_ALLOC), BUF_ALLOC);
            Some(Pkt {
                op: le::u16_at(&b, OFF_OP),
                src_port: le::u32_at(&b, OFF_SRC_PORT),
                dst_port: le::u32_at(&b, OFF_DST_PORT),
                len: le::u32_at(&b, OFF_LEN),
                fwd_cnt: le::u32_at(&b, OFF_FWD_CNT),
                payload: b[HDR_LEN..].to_vec(),
            })
        }
    }

    #[test]
    fn guest_initiated_stream() {
        let mut r = Rig::new(8);
        assert_eq!(r.dev.bar_read(0x2000, 4), 3, "guest CID");
        r.send(&guest_hdr(2, 1000, 5000, OP_REQUEST, 0, 65536, 0));
        let p = r.recv().expect("RESPONSE");
        assert_eq!((p.op, p.src_port, p.dst_port), (OP_RESPONSE, 5000, 1000));

        r.send_with_payload(guest_hdr(2, 1000, 5000, OP_RW, 100, 65536, 0), &[9; 100]);
        assert!(r.recv().is_none(), "no credit update below the threshold");
        r.send_with_payload(guest_hdr(2, 1000, 5000, OP_RW, 70000, 65536, 0), &vec![1; 70000]);
        let p = r.recv().expect("CREDIT_UPDATE");
        assert_eq!((p.op, p.fwd_cnt), (OP_CREDIT_UPDATE, 70100));

        r.send(&guest_hdr(2, 1000, 5000, OP_CREDIT_REQUEST, 0, 65536, 0));
        let p = r.recv().expect("CREDIT_UPDATE");
        assert_eq!((p.op, p.fwd_cnt), (OP_CREDIT_UPDATE, 70100));

        // unknown stream and unknown CID are reset
        r.send(&guest_hdr(2, 1001, 5000, OP_RW, 0, 65536, 0));
        let p = r.recv().expect("RST");
        assert_eq!((p.op, p.dst_port), (OP_RST, 1001));
        r.send(&guest_hdr(7, 1002, 5000, OP_REQUEST, 0, 65536, 0));
        let p = r.recv().expect("RST");
        assert_eq!((p.op, p.dst_port), (OP_RST, 1002));
        r.send(&guest_hdr(7, 1002, 5000, OP_RST, 0, 65536, 0));
        assert!(r.recv().is_none(), "a RST is not answered");

        // shutdown is answered with RST and the stream is gone afterwards
        r.send(&guest_hdr(2, 1000, 5000, OP_SHUTDOWN, 0, 65536, 0));
        let p = r.recv().expect("RST");
        assert_eq!((p.op, p.fwd_cnt), (OP_RST, 70100));
        r.send(&guest_hdr(2, 1000, 5000, OP_RW, 1, 65536, 0));
        assert_eq!(r.recv().expect("RST").op, OP_RST);

        // too-short packets are ignored
        r.send(&[0u8; 10]);
        assert!(r.recv().is_none());
    }

    type Log = Arc<Mutex<Vec<u8>>>;
    type Events = Arc<Mutex<Vec<bool>>>;

    fn connect(host: &VsockHost, port: u32) -> (u32, Log, Events) {
        let data: Log = Arc::new(Mutex::new(Vec::new()));
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let (d, e) = (data.clone(), events.clone());
        let h = host.connect(
            port,
            Box::new(move |b| d.lock().unwrap().extend_from_slice(b)),
            Box::new(move |ok| e.lock().unwrap().push(ok)),
        );
        (h, data, events)
    }

    #[test]
    fn host_initiated_stream_with_a_small_window() {
        let mut r = Rig::new(8);
        let host = r.dev.host();
        let (h, data, events) = connect(&host, 5555);
        assert_eq!(h, 0x4000_0000);
        let p = r.recv().expect("REQUEST");
        assert_eq!((p.op, p.src_port, p.dst_port), (OP_REQUEST, h, 5555));

        // data written before the guest answers is held back
        assert!(host.send(h, &[7u8; 50]));
        assert!(r.recv().is_none());

        // the guest accepts with a 30-byte window: 64-byte buffers fit 20-byte payloads
        r.send(&guest_hdr(2, 5555, h, OP_RESPONSE, 0, 30, 0));
        assert_eq!(*events.lock().unwrap(), vec![true]);
        let p = r.recv().expect("first RW");
        assert_eq!((p.op, p.len, p.payload.len()), (OP_RW, 20, 20));
        assert!(p.payload.iter().all(|&b| b == 7));
        let p = r.recv().expect("second RW");
        assert_eq!((p.op, p.len), (OP_RW, 10));
        // window full: one credit request, not one per attempt
        let p = r.recv().expect("CREDIT_REQUEST");
        assert_eq!((p.op, p.src_port, p.dst_port), (OP_CREDIT_REQUEST, h, 5555));
        assert!(r.recv().is_none());
        assert!(host.send(h, &[]));
        assert!(r.recv().is_none());

        // the guest consumed everything: the rest flows
        r.send(&guest_hdr(2, 5555, h, OP_CREDIT_UPDATE, 0, 30, 30));
        let p = r.recv().expect("resumed RW");
        assert_eq!((p.op, p.len), (OP_RW, 20));
        assert!(r.recv().is_none());

        // guest -> host data reaches the callback and is counted
        r.send_with_payload(guest_hdr(2, 5555, h, OP_RW, 7, 30, 50), b"abcdefg");
        assert_eq!(&*data.lock().unwrap(), b"abcdefg");
        r.send(&guest_hdr(2, 5555, h, OP_CREDIT_REQUEST, 0, 30, 50));
        let p = r.recv().expect("CREDIT_UPDATE");
        assert_eq!((p.op, p.fwd_cnt), (OP_CREDIT_UPDATE, 7));

        // SHUTDOWN: RST back, closed event, and the stream is gone
        assert!(host.is_open(h));
        r.send(&guest_hdr(2, 5555, h, OP_SHUTDOWN, 0, 30, 50));
        assert_eq!(r.recv().expect("RST").op, OP_RST);
        assert_eq!(*events.lock().unwrap(), vec![true, false]);
        assert!(!host.is_open(h));
        assert!(!host.send(h, b"x"));
    }

    #[test]
    fn refused_close_and_reset() {
        let mut r = Rig::new(8);
        let host = r.dev.host();
        let (h1, _, ev1) = connect(&host, 1);
        assert_eq!(r.recv().expect("REQUEST").op, OP_REQUEST);
        r.send(&guest_hdr(2, 1, h1, OP_RST, 0, 0, 0)); // refused
        assert_eq!(*ev1.lock().unwrap(), vec![false]);
        assert!(r.recv().is_none());

        let (h2, _, ev2) = connect(&host, 2);
        assert_eq!(h2, h1 + 1);
        r.recv();
        r.send(&guest_hdr(2, 2, h2, OP_RESPONSE, 0, 1000, 0));
        host.close(h2);
        let p = r.recv().expect("RST");
        assert_eq!((p.op, p.src_port, p.dst_port), (OP_RST, h2, 2));
        assert_eq!(*ev2.lock().unwrap(), vec![true]);

        let (_, _, ev3) = connect(&host, 3);
        r.dev.bar_write(0x14, 1, 0); // device reset kills every stream
        assert_eq!(*ev3.lock().unwrap(), vec![false]);
    }

    #[test]
    fn requests_wait_for_a_receive_buffer() {
        let mut r = Rig::new(0);
        let host = r.dev.host();
        let (h, _, _) = connect(&host, 5555);
        assert!(r.recv().is_none());
        r.rx.desc(0, RX_BUF, RX_LEN, 2, 0);
        r.rx.publish(0);
        r.dev.bar_write(0x3000, 4, 0);
        assert_eq!(r.recv().expect("REQUEST").src_port, h);
    }

    #[test]
    fn send_blocks_while_the_stream_queue_is_full() {
        let r = Rig::new(0);
        let host = r.dev.host();
        let (h, _, _) = connect(&host, 5555);
        assert!(host.send(h, &vec![0u8; MAX_QUEUED]));
        let h2 = host.clone();
        let t = std::thread::spawn(move || h2.send(h, b"more"));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!t.is_finished(), "sender waits while the queue is full");
        host.close(h); // the stream disappears: the blocked sender gives up
        assert!(!t.join().unwrap());
    }
}
