//! User-mode IPv4 NAT ("slirp"-style): gives the guest Internet access through
//! ordinary host sockets with no drivers or admin rights.
//!
//! * guest `10.0.2.15` (DHCP), gateway `10.0.2.2` (reaches host `127.0.0.1`),
//!   DNS `10.0.2.3` (host resolver).
//! * ARP, DHCP, DNS A records, ICMP echo to the gateway/DNS, UDP and TCP NAT.
//! * IPv6 and fragmented IPv4 are dropped.

use aetheron_core::{trace, trace_once};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const GUEST_IP: u32 = 0x0A00_020F;
pub const GATEWAY_IP: u32 = 0x0A00_0202;
pub const DNS_IP: u32 = 0x0A00_0203;
pub const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 0x0A, 0x00, 0x02, 0x02];

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;
const MSS: usize = 1460;
const MAX_BUFFERED: usize = 256 * 1024;
const OUR_WINDOW: u16 = 65535;

fn be16(p: &[u8]) -> u16 {
    u16::from_be_bytes([p[0], p[1]])
}
fn be32(p: &[u8]) -> u32 {
    u32::from_be_bytes([p[0], p[1], p[2], p[3]])
}
fn sum_words(p: &[u8], mut sum: u32) -> u32 {
    let mut chunks = p.chunks_exact(2);
    for c in &mut chunks {
        sum += u32::from(c[0]) << 8 | u32::from(c[1]);
    }
    if let [b] = chunks.remainder() {
        sum += u32::from(*b) << 8;
    }
    sum
}
fn fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}
fn l4_checksum(src: u32, dst: u32, proto: u8, seg: &[u8]) -> u16 {
    let mut ph = [0u8; 12];
    ph[0..4].copy_from_slice(&src.to_be_bytes());
    ph[4..8].copy_from_slice(&dst.to_be_bytes());
    ph[9] = proto;
    ph[10..12].copy_from_slice(&(seg.len() as u16).to_be_bytes());
    fold(sum_words(seg, sum_words(&ph, 0)))
}
fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}
fn ip_str(ip: u32) -> String {
    Ipv4Addr::from(ip).to_string()
}
fn host_addr_for(guest_dst: u32) -> u32 {
    if guest_dst == GATEWAY_IP {
        0x7F00_0001
    } else {
        guest_dst
    }
}

type Key = (u16, u32, u16); // guest port, remote ip, remote port

struct TcpConn {
    stream: Option<TcpStream>,
    connecting: Arc<Mutex<Option<io::Result<TcpStream>>>>,
    connected: bool,
    remote_ip: u32,
    remote_port: u16,
    guest_port: u16,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    guest_win: u32,
    guest_mss: usize,
    buf: Vec<u8>,
    host_eof: bool,
    fin_sent: bool,
    fin_acked: bool,
    guest_fin: bool,
    last_progress: Instant,
}

struct UdpFlow {
    sock: UdpSocket,
    remote_ip: u32,
    remote_port: u16,
    guest_port: u16,
    last_used: Instant,
}

#[derive(Default)]
struct Nat {
    tcp: HashMap<Key, TcpConn>,
    udp: HashMap<Key, UdpFlow>,
}

struct Shared {
    guest_mac: [u8; 6],
    wakeup: Box<dyn Fn() + Send + Sync>,
    nat: Mutex<Nat>,
    out: Mutex<VecDeque<Vec<u8>>>,
    ip_id: AtomicU16,
    dns_inflight: AtomicUsize,
    running: AtomicBool,
    epoch: Instant,
}

/// Thread-safe user-mode NAT for one guest NIC.
pub struct UserNet {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl UserNet {
    pub const GUEST_IP: u32 = GUEST_IP;
    pub const GATEWAY_IP: u32 = GATEWAY_IP;
    pub const DNS_IP: u32 = DNS_IP;

    /// `on_rx_ready` is called from the poll thread (holding no NAT locks) when
    /// frames are waiting for the guest. Frames produced synchronously by
    /// [`from_guest`](Self::from_guest) are not signalled; the caller drains them.
    pub fn new(guest_mac: [u8; 6], on_rx_ready: Box<dyn Fn() + Send + Sync>) -> Self {
        UserNet {
            shared: Arc::new(Shared {
                guest_mac,
                wakeup: on_rx_ready,
                nat: Mutex::new(Nat::default()),
                out: Mutex::new(VecDeque::new()),
                ip_id: AtomicU16::new(1),
                dns_inflight: AtomicUsize::new(0),
                running: AtomicBool::new(false),
                epoch: Instant::now(),
            }),
            thread: Mutex::new(None),
        }
    }

    /// Starts the socket polling thread.
    pub fn start(&self) {
        let mut t = self.thread.lock().unwrap();
        if t.is_some() {
            return;
        }
        self.shared.running.store(true, Ordering::SeqCst);
        let sh = self.shared.clone();
        *t = Some(thread::spawn(move || {
            while sh.running.load(Ordering::SeqCst) {
                sh.poll(2);
            }
        }));
    }

    /// Stops the polling thread and waits for outstanding DNS lookups.
    pub fn stop(&self) {
        self.shared.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.thread.lock().unwrap().take() {
            let _ = h.join();
        }
        while self.shared.dns_inflight.load(Ordering::SeqCst) > 0 {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Handles one Ethernet frame sent by the guest. Replies are queued.
    pub fn from_guest(&self, frame: &[u8]) {
        self.shared.from_guest(frame);
    }

    /// Pops the next frame destined to the guest.
    pub fn pop_to_guest(&self) -> Option<Vec<u8>> {
        self.shared.out.lock().unwrap().pop_front()
    }

    pub fn has_to_guest(&self) -> bool {
        !self.shared.out.lock().unwrap().is_empty()
    }

    /// Runs one polling iteration (used by the thread and by tests).
    pub fn poll(&self, timeout_ms: u64) {
        self.shared.poll(timeout_ms);
    }
}

impl Drop for UserNet {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Shared {
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    // ------------------------------------------------------------ output

    fn send_ipv4(&self, src: u32, dst: u32, proto: u8, payload: &[u8], broadcast: bool) {
        let mut f = vec![0u8; 14 + 20 + payload.len()];
        if broadcast {
            f[0..6].fill(0xFF);
        } else {
            f[0..6].copy_from_slice(&self.guest_mac);
        }
        f[6..12].copy_from_slice(&GATEWAY_MAC);
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip = &mut f[14..34];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&((20 + payload.len()) as u16).to_be_bytes());
        let id = self.ip_id.fetch_add(1, Ordering::Relaxed);
        ip[4..6].copy_from_slice(&id.to_be_bytes());
        ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        ip[8] = 64;
        ip[9] = proto;
        ip[12..16].copy_from_slice(&src.to_be_bytes());
        ip[16..20].copy_from_slice(&dst.to_be_bytes());
        let c = fold(sum_words(ip, 0));
        ip[10..12].copy_from_slice(&c.to_be_bytes());
        f[34..].copy_from_slice(payload);
        let mut q = self.out.lock().unwrap();
        if q.len() > 4096 {
            q.pop_front(); // guest stopped reading
        }
        q.push_back(f);
    }

    fn send_udp(&self, src: u32, sport: u16, dst: u32, dport: u16, data: &[u8], broadcast: bool) {
        let mut u = vec![0u8; 8 + data.len()];
        u[0..2].copy_from_slice(&sport.to_be_bytes());
        u[2..4].copy_from_slice(&dport.to_be_bytes());
        u[4..6].copy_from_slice(&((8 + data.len()) as u16).to_be_bytes());
        u[8..].copy_from_slice(data);
        let c = l4_checksum(src, dst, 17, &u);
        u[6..8].copy_from_slice(&(if c == 0 { 0xFFFF } else { c }).to_be_bytes());
        self.send_ipv4(src, dst, 17, &u, broadcast);
    }

    #[allow(clippy::too_many_arguments)]
    fn send_tcp_raw(
        &self,
        remote_ip: u32,
        remote_port: u16,
        guest_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        data: &[u8],
        syn_options: bool,
    ) {
        let hl = if syn_options { 24 } else { 20 };
        let mut t = vec![0u8; hl + data.len()];
        t[0..2].copy_from_slice(&remote_port.to_be_bytes());
        t[2..4].copy_from_slice(&guest_port.to_be_bytes());
        t[4..8].copy_from_slice(&seq.to_be_bytes());
        t[8..12].copy_from_slice(&ack.to_be_bytes());
        t[12] = ((hl / 4) << 4) as u8;
        t[13] = flags;
        t[14..16].copy_from_slice(&OUR_WINDOW.to_be_bytes());
        if syn_options {
            t[20] = 2;
            t[21] = 4;
            t[22..24].copy_from_slice(&(MSS as u16).to_be_bytes());
        }
        t[hl..].copy_from_slice(data);
        let c = l4_checksum(remote_ip, GUEST_IP, 6, &t);
        t[16..18].copy_from_slice(&c.to_be_bytes());
        self.send_ipv4(remote_ip, GUEST_IP, 6, &t, false);
    }

    fn send_tcp(&self, c: &TcpConn, flags: u8, data: &[u8], syn_options: bool) {
        self.send_tcp_raw(c.remote_ip, c.remote_port, c.guest_port, c.snd_nxt, c.rcv_nxt, flags, data, syn_options);
    }

    fn send_rst(&self, remote_ip: u32, remote_port: u16, guest_port: u16, seq: u32, ack: u32, ack_flag: bool) {
        let flags = RST | if ack_flag { ACK } else { 0 };
        self.send_tcp_raw(remote_ip, remote_port, guest_port, seq, ack, flags, &[], false);
    }

    /// Sends as much buffered host data as the guest's window allows, then FIN.
    fn push_tcp_data(&self, c: &mut TcpConn) {
        let mss = c.guest_mss.min(MSS);
        let mut sent = (c.snd_nxt.wrapping_sub(c.snd_una) as usize).min(c.buf.len());
        let win = c.guest_win as usize;
        while sent < c.buf.len() && sent < win {
            let n = (c.buf.len() - sent).min(mss).min(win - sent);
            c.snd_nxt = c.snd_una.wrapping_add(sent as u32);
            self.send_tcp(c, ACK | PSH, &c.buf[sent..sent + n], false);
            sent += n;
            c.snd_nxt = c.snd_una.wrapping_add(sent as u32);
        }
        if c.host_eof && !c.fin_sent && sent == c.buf.len() {
            c.snd_nxt = c.snd_una.wrapping_add(sent as u32);
            self.send_tcp(c, FIN | ACK, &[], false);
            c.snd_nxt = c.snd_nxt.wrapping_add(1);
            c.fin_sent = true;
        }
    }

    // ------------------------------------------------------------ input

    fn from_guest(self: &Arc<Self>, f: &[u8]) {
        if f.len() < 14 {
            return;
        }
        let mut nat = self.nat.lock().unwrap();
        match be16(&f[12..]) {
            0x0806 => self.handle_arp(&f[14..]),
            0x0800 => self.handle_ipv4(&mut nat, &f[14..]),
            0x86DD => trace_once!(
                "net-ipv6",
                "net: guest sent IPv6 traffic; IPv6 is not supported by the user-mode NAT"
            ),
            _ => {}
        }
    }

    fn handle_arp(&self, p: &[u8]) {
        if p.len() < 28 || be16(p) != 1 || be16(&p[2..]) != 0x0800 || be16(&p[6..]) != 1 {
            return; // only requests
        }
        let target = be32(&p[24..]);
        if target & 0xFFFF_FF00 != 0x0A00_0200 || target == GUEST_IP {
            return;
        }
        let mut f = vec![0u8; 42];
        f[0..6].copy_from_slice(&p[8..14]);
        f[6..12].copy_from_slice(&GATEWAY_MAC);
        f[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        let a = &mut f[14..];
        a[0..2].copy_from_slice(&1u16.to_be_bytes());
        a[2..4].copy_from_slice(&0x0800u16.to_be_bytes());
        a[4] = 6;
        a[5] = 4;
        a[6..8].copy_from_slice(&2u16.to_be_bytes());
        a[8..14].copy_from_slice(&GATEWAY_MAC);
        a[14..18].copy_from_slice(&target.to_be_bytes());
        a[18..28].copy_from_slice(&p[8..18]);
        self.out.lock().unwrap().push_back(f);
    }

    fn handle_ipv4(self: &Arc<Self>, nat: &mut Nat, p: &[u8]) {
        if p.len() < 20 || p[0] >> 4 != 4 {
            return;
        }
        let ihl = usize::from(p[0] & 0x0F) * 4;
        let total = usize::from(be16(&p[2..]));
        if ihl < 20 || total < ihl || total > p.len() {
            return;
        }
        if fold(sum_words(&p[..ihl], 0)) != 0 {
            trace_once!("net-ipcsum", "net: IPv4 header checksum mismatch from guest; dropped");
            return;
        }
        if be16(&p[6..]) & 0x3FFF != 0 {
            trace_once!("net-frag", "net: fragmented IPv4 packet from guest dropped");
            return;
        }
        let src = be32(&p[12..]);
        let dst = be32(&p[16..]);
        let l4 = &p[ihl..total];
        match p[9] {
            1 => self.handle_icmp(src, dst, l4),
            6 => self.handle_tcp(nat, src, dst, l4),
            17 => self.handle_udp(nat, src, dst, l4),
            n => trace_once!(format!("net-proto-{n}"), "net: IP protocol {n} not supported"),
        }
    }

    fn handle_icmp(&self, src: u32, dst: u32, p: &[u8]) {
        if p.len() < 8 || p[0] != 8 {
            return;
        }
        if fold(sum_words(p, 0)) != 0 {
            return;
        }
        if dst != GATEWAY_IP && dst != DNS_IP {
            trace_once!(
                "net-icmp",
                "net: ICMP echo to {} not forwarded (needs raw sockets); only 10.0.2.2/3 answer ping",
                ip_str(dst)
            );
            return;
        }
        let mut r = p.to_vec();
        r[0] = 0;
        r[2..4].fill(0);
        let c = fold(sum_words(&r, 0));
        r[2..4].copy_from_slice(&c.to_be_bytes());
        self.send_ipv4(dst, src, 1, &r, false);
    }

    fn handle_udp(self: &Arc<Self>, nat: &mut Nat, src: u32, dst: u32, p: &[u8]) {
        if p.len() < 8 {
            return;
        }
        let sport = be16(p);
        let dport = be16(&p[2..]);
        let ulen = usize::from(be16(&p[4..]));
        if ulen < 8 || ulen > p.len() {
            return;
        }
        if be16(&p[6..]) != 0 && l4_checksum(src, dst, 17, &p[..ulen]) != 0 {
            return;
        }
        let data = &p[8..ulen];
        if dport == 67 {
            self.handle_dhcp(data);
            return;
        }
        if dst == DNS_IP && dport == 53 {
            self.handle_dns(sport, data);
            return;
        }
        if dst == 0xFFFF_FFFF || dst & 0xF000_0000 == 0xE000_0000 {
            return; // broadcast / multicast stay local
        }
        let key = (sport, dst, dport);
        if !nat.udp.contains_key(&key) {
            let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return };
            if sock.set_nonblocking(true).is_err() {
                return;
            }
            nat.udp.insert(
                key,
                UdpFlow { sock, remote_ip: dst, remote_port: dport, guest_port: sport, last_used: Instant::now() },
            );
        }
        let fl = nat.udp.get_mut(&key).unwrap();
        fl.last_used = Instant::now();
        let to = SocketAddrV4::new(Ipv4Addr::from(host_addr_for(dst)), dport);
        let _ = fl.sock.send_to(data, to);
    }

    fn handle_dhcp(&self, p: &[u8]) {
        if p.len() < 240 || p[0] != 1 || be32(&p[236..]) != 0x6382_5363 {
            return;
        }
        let mut ty = 0u8;
        let mut i = 240;
        while i + 1 < p.len() {
            let opt = p[i];
            if opt == 0 {
                i += 1;
                continue;
            }
            if opt == 255 {
                break;
            }
            let olen = usize::from(p[i + 1]);
            if opt == 53 && olen >= 1 && i + 2 < p.len() {
                ty = p[i + 2];
            }
            i += 2 + olen;
        }
        let reply = match ty {
            1 => 2u8, // DISCOVER -> OFFER
            3 => 5u8, // REQUEST -> ACK
            _ => return,
        };
        let mut r = vec![0u8; 300];
        r[0] = 2;
        r[1] = 1;
        r[2] = 6;
        r[4..8].copy_from_slice(&p[4..8]);
        r[10..12].copy_from_slice(&p[10..12]);
        r[16..20].copy_from_slice(&GUEST_IP.to_be_bytes());
        r[20..24].copy_from_slice(&GATEWAY_IP.to_be_bytes());
        r[28..44].copy_from_slice(&p[28..44]);
        r[236..240].copy_from_slice(&0x6382_5363u32.to_be_bytes());
        let mut o = 240;
        let mut opt = |code: u8, v: &[u8]| {
            r[o] = code;
            r[o + 1] = v.len() as u8;
            r[o + 2..o + 2 + v.len()].copy_from_slice(v);
            o += 2 + v.len();
        };
        opt(53, &[reply]);
        opt(54, &GATEWAY_IP.to_be_bytes());
        opt(51, &[0x00, 0x01, 0x51, 0x80]);
        opt(1, &0xFFFF_FF00u32.to_be_bytes());
        opt(3, &GATEWAY_IP.to_be_bytes());
        opt(6, &DNS_IP.to_be_bytes());
        opt(28, &0x0A00_02FFu32.to_be_bytes());
        opt(26, &[0x05, 0xDC]);
        r[o] = 255;
        trace!("net: DHCP {} -> guest 10.0.2.15", if reply == 2 { "OFFER" } else { "ACK" });
        self.send_udp(GATEWAY_IP, 67, 0xFFFF_FFFF, 68, &r, true);
    }

    fn handle_dns(self: &Arc<Self>, sport: u16, p: &[u8]) {
        if p.len() < 12 || be16(&p[4..]) != 1 {
            return;
        }
        let mut name = String::new();
        let mut i = 12;
        while i < p.len() && p[i] != 0 {
            let l = usize::from(p[i]);
            if l & 0xC0 != 0 || i + 1 + l > p.len() {
                return;
            }
            if !name.is_empty() {
                name.push('.');
            }
            name.push_str(&String::from_utf8_lossy(&p[i + 1..i + 1 + l]));
            i += 1 + l;
        }
        if i + 5 > p.len() {
            return;
        }
        let qend = i + 5;
        let qtype = be16(&p[i + 1..]);
        let qclass = be16(&p[i + 3..]);
        let query = p[..qend].to_vec();
        self.dns_inflight.fetch_add(1, Ordering::SeqCst);
        // The worker needs an owning handle; Shared is always behind an Arc.
        let me = Arc::clone(self);
        thread::spawn(move || {
            let mut addrs: Vec<u32> = Vec::new();
            let mut nxdomain = false;
            if qclass == 1 && qtype == 1 {
                match (name.as_str(), 0u16).to_socket_addrs() {
                    Ok(it) => {
                        for a in it {
                            if let SocketAddr::V4(a) = a {
                                let v = u32::from(*a.ip());
                                if addrs.len() < 8 && !addrs.contains(&v) {
                                    addrs.push(v);
                                }
                            }
                        }
                    }
                    // std does not expose EAI_NONAME separately; every failure is NXDOMAIN.
                    Err(_) => nxdomain = true,
                }
            }
            let mut r = query.clone();
            r[2] = 0x81 | (query[2] & 0x01);
            r[3] = if nxdomain { 0x83 } else { 0x80 };
            r[6..8].copy_from_slice(&(addrs.len() as u16).to_be_bytes());
            r[8..12].fill(0);
            for a in addrs {
                let mut rr = [0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 0, 0, 0, 0];
                rr[12..16].copy_from_slice(&a.to_be_bytes());
                r.extend_from_slice(&rr);
            }
            me.send_udp(DNS_IP, 53, GUEST_IP, sport, &r, false);
            me.dns_inflight.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn handle_tcp(&self, nat: &mut Nat, src: u32, dst: u32, p: &[u8]) {
        if p.len() < 20 {
            return;
        }
        let sport = be16(p);
        let dport = be16(&p[2..]);
        let seq = be32(&p[4..]);
        let ack = be32(&p[8..]);
        let off = usize::from(p[12] >> 4) * 4;
        let flags = p[13];
        let win = u32::from(be16(&p[14..]));
        if off < 20 || off > p.len() {
            return;
        }
        if l4_checksum(src, dst, 6, p) != 0 {
            trace_once!("net-tcpcsum", "net: TCP checksum mismatch from guest; dropped");
            return;
        }
        let data = &p[off..];
        let dlen = data.len();
        let key = (sport, dst, dport);

        if flags & SYN != 0 {
            if flags & ACK != 0 {
                return;
            }
            if let Some(old) = nat.tcp.get_mut(&key) {
                if old.rcv_nxt == seq.wrapping_add(1) {
                    // retransmitted SYN
                    if old.connected && old.snd_una == old.snd_nxt && old.buf.is_empty() {
                        old.snd_nxt = old.snd_nxt.wrapping_sub(1);
                        self.send_tcp(old, SYN | ACK, &[], true);
                        old.snd_nxt = old.snd_nxt.wrapping_add(1);
                    }
                    return;
                }
                nat.tcp.remove(&key);
            }
            let mut mss = 536usize;
            let mut i = 20;
            while i + 1 < off {
                let k = p[i];
                if k == 0 {
                    break;
                }
                if k == 1 {
                    i += 1;
                    continue;
                }
                let l = usize::from(p[i + 1]);
                if l < 2 {
                    break;
                }
                if k == 2 && l == 4 && i + 4 <= off {
                    mss = usize::from(be16(&p[i + 2..]));
                }
                i += l;
            }
            let isn = (self.now_ms() as u32).wrapping_mul(2_654_435_761);
            let slot: Arc<Mutex<Option<io::Result<TcpStream>>>> = Arc::new(Mutex::new(None));
            let to = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(host_addr_for(dst)), dport));
            // std has no non-blocking connect: connect on a helper thread.
            let s2 = slot.clone();
            thread::spawn(move || {
                let r = TcpStream::connect_timeout(&to, Duration::from_secs(30));
                *s2.lock().unwrap() = Some(r);
            });
            nat.tcp.insert(
                key,
                TcpConn {
                    stream: None,
                    connecting: slot,
                    connected: false,
                    remote_ip: dst,
                    remote_port: dport,
                    guest_port: sport,
                    snd_una: isn,
                    snd_nxt: isn,
                    rcv_nxt: seq.wrapping_add(1),
                    guest_win: win,
                    guest_mss: mss,
                    buf: Vec::new(),
                    host_eof: false,
                    fin_sent: false,
                    fin_acked: false,
                    guest_fin: false,
                    last_progress: Instant::now(),
                },
            );
            return;
        }

        let Some(c) = nat.tcp.get_mut(&key) else {
            // RFC 793 reset generation for a segment that matches no connection.
            if flags & RST == 0 {
                if flags & ACK != 0 {
                    self.send_rst(dst, dport, sport, ack, 0, false);
                } else {
                    let a = seq.wrapping_add(dlen as u32).wrapping_add(u32::from(flags & FIN != 0));
                    self.send_rst(dst, dport, sport, 0, a, true);
                }
            }
            return;
        };
        if flags & RST != 0 {
            nat.tcp.remove(&key);
            return;
        }
        if !c.connected {
            return;
        }
        c.guest_win = win;

        if flags & ACK != 0 {
            let acked = ack.wrapping_sub(c.snd_una);
            if acked > 0 && seq_le(ack, c.snd_nxt) {
                let n = (acked as usize).min(c.buf.len());
                c.buf.drain(..n);
                c.snd_una = ack;
                c.last_progress = Instant::now();
                if c.fin_sent && ack == c.snd_nxt {
                    c.fin_acked = true;
                }
            }
        }

        let mut need_ack = false;
        if dlen > 0 || flags & FIN != 0 {
            if seq != c.rcv_nxt {
                need_ack = true;
            } else {
                let mut taken = 0usize;
                if dlen > 0 && !c.guest_fin {
                    match c.stream.as_mut().unwrap().write(data) {
                        Ok(n) => taken = n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => {
                            self.send_rst(c.remote_ip, c.remote_port, c.guest_port, c.snd_nxt, c.rcv_nxt, true);
                            nat.tcp.remove(&key);
                            return;
                        }
                    }
                }
                c.rcv_nxt = c.rcv_nxt.wrapping_add(taken as u32);
                if flags & FIN != 0 && taken == dlen && !c.guest_fin {
                    c.guest_fin = true;
                    c.rcv_nxt = c.rcv_nxt.wrapping_add(1);
                    let _ = c.stream.as_ref().unwrap().shutdown(Shutdown::Write);
                }
                need_ack = true;
            }
        }
        if c.fin_acked && c.guest_fin {
            if need_ack {
                self.send_tcp(c, ACK, &[], false);
            }
            nat.tcp.remove(&key);
            return;
        }
        self.push_tcp_data(c);
        if need_ack {
            self.send_tcp(c, ACK, &[], false);
        }
    }

    // ------------------------------------------------------------ host side

    fn poll(&self, timeout_ms: u64) {
        let active = self.poll_once();
        if active {
            // more data may be immediately available
        } else {
            thread::sleep(Duration::from_millis(timeout_ms.min(2)));
        }
        if !self.out.lock().unwrap().is_empty() {
            // Deliver outside the NAT lock so the device may take its own lock.
            (self.wakeup)();
        }
    }

    /// Returns true if any host data moved.
    fn poll_once(&self) -> bool {
        let mut nat = self.nat.lock().unwrap();
        let now = Instant::now();
        let mut active = false;
        nat.udp.retain(|_, f| now.duration_since(f.last_used) <= Duration::from_secs(120));

        let mut dead: Vec<Key> = Vec::new();
        let mut tmp = vec![0u8; 65536];
        for (key, c) in nat.tcp.iter_mut() {
            if !c.connected {
                let res = c.connecting.lock().unwrap().take();
                match res {
                    Some(Ok(s)) => {
                        let _ = s.set_nonblocking(true);
                        let _ = s.set_nodelay(true);
                        c.stream = Some(s);
                        c.connected = true;
                        self.send_tcp(c, SYN | ACK, &[], true);
                        c.snd_nxt = c.snd_nxt.wrapping_add(1);
                        c.snd_una = c.snd_nxt;
                        c.last_progress = now;
                        active = true;
                    }
                    Some(Err(_)) => {
                        self.send_rst(c.remote_ip, c.remote_port, c.guest_port, 0, c.rcv_nxt, true);
                        dead.push(*key);
                    }
                    None => {
                        if now.duration_since(c.last_progress) > Duration::from_secs(30) {
                            self.send_rst(c.remote_ip, c.remote_port, c.guest_port, 0, c.rcv_nxt, true);
                            dead.push(*key);
                        }
                    }
                }
                continue;
            }
            if !c.host_eof && c.buf.len() < MAX_BUFFERED {
                let room = (MAX_BUFFERED - c.buf.len()).min(tmp.len());
                match c.stream.as_mut().unwrap().read(&mut tmp[..room]) {
                    Ok(0) => c.host_eof = true,
                    Ok(n) => {
                        c.buf.extend_from_slice(&tmp[..n]);
                        active = true;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        self.send_rst(c.remote_ip, c.remote_port, c.guest_port, c.snd_nxt, c.rcv_nxt, true);
                        dead.push(*key);
                        continue;
                    }
                }
            }
            // Retransmit (go-back-N) if the guest has not acknowledged for a second.
            if c.snd_nxt != c.snd_una && now.duration_since(c.last_progress) > Duration::from_secs(1) {
                c.snd_nxt = c.snd_una;
                if !c.fin_acked {
                    c.fin_sent = false;
                }
                c.last_progress = now;
            }
            self.push_tcp_data(c);
        }
        for k in dead {
            nat.tcp.remove(&k);
        }

        for fl in nat.udp.values_mut() {
            let mut got = 0;
            while got < 16 {
                match fl.sock.recv_from(&mut tmp) {
                    Ok((n, _)) => {
                        got += 1;
                        if n == 0 || n > 1472 {
                            continue; // larger datagrams would need IP fragmentation
                        }
                        fl.last_used = now;
                        active = true;
                        self.send_udp(fl.remote_ip, fl.remote_port, GUEST_IP, fl.guest_port, &tmp[..n], false);
                    }
                    Err(_) => break,
                }
            }
        }
        active
    }
}
