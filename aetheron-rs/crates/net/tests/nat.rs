use aetheron_net::{UserNet, DNS_IP, GATEWAY_IP, GATEWAY_MAC, GUEST_IP};
use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
const PAYLOAD_LEN: usize = 1 << 20;

fn csum(data: &[u8], init: u32) -> u16 {
    let mut s = init;
    for c in data.chunks(2) {
        s += u32::from(c[0]) << 8 | u32::from(*c.get(1).unwrap_or(&0));
    }
    while s >> 16 != 0 {
        s = (s & 0xFFFF) + (s >> 16);
    }
    !(s as u16)
}
fn pseudo(src: u32, dst: u32, proto: u8, len: usize) -> u32 {
    let mut ph = [0u8; 12];
    ph[0..4].copy_from_slice(&src.to_be_bytes());
    ph[4..8].copy_from_slice(&dst.to_be_bytes());
    ph[9] = proto;
    ph[10..12].copy_from_slice(&(len as u16).to_be_bytes());
    let mut s = 0u32;
    for c in ph.chunks(2) {
        s += u32::from(c[0]) << 8 | u32::from(c[1]);
    }
    s
}
fn ip_frame(src: u32, dst: u32, proto: u8, l4: &[u8], eth_dst: [u8; 6]) -> Vec<u8> {
    let mut f = vec![0u8; 34 + l4.len()];
    f[0..6].copy_from_slice(&eth_dst);
    f[6..12].copy_from_slice(&MAC);
    f[12..14].copy_from_slice(&[8, 0]);
    f[14] = 0x45;
    f[16..18].copy_from_slice(&((20 + l4.len()) as u16).to_be_bytes());
    f[20..22].copy_from_slice(&[0x40, 0]);
    f[22] = 64;
    f[23] = proto;
    f[26..30].copy_from_slice(&src.to_be_bytes());
    f[30..34].copy_from_slice(&dst.to_be_bytes());
    let c = csum(&f[14..34], 0);
    f[24..26].copy_from_slice(&c.to_be_bytes());
    f[34..].copy_from_slice(l4);
    f
}
fn udp_frame(src: u32, sport: u16, dst: u32, dport: u16, data: &[u8], eth_dst: [u8; 6]) -> Vec<u8> {
    let mut u = vec![0u8; 8 + data.len()];
    u[0..2].copy_from_slice(&sport.to_be_bytes());
    u[2..4].copy_from_slice(&dport.to_be_bytes());
    u[4..6].copy_from_slice(&((8 + data.len()) as u16).to_be_bytes());
    u[8..].copy_from_slice(data);
    let c = csum(&u, pseudo(src, dst, 17, u.len()));
    u[6..8].copy_from_slice(&c.to_be_bytes());
    ip_frame(src, dst, 17, &u, eth_dst)
}

fn tcp_frame(dst: u32, dport: u16, sport: u16, seq: u32, ack: u32, flags: u8, data: &[u8]) -> Vec<u8> {
    let syn_mss = flags & 0x12 == 0x02;
    let hl = if syn_mss { 24 } else { 20 };
    let mut t = vec![0u8; hl + data.len()];
    t[0..2].copy_from_slice(&sport.to_be_bytes());
    t[2..4].copy_from_slice(&dport.to_be_bytes());
    t[4..8].copy_from_slice(&seq.to_be_bytes());
    t[8..12].copy_from_slice(&ack.to_be_bytes());
    t[12] = ((hl / 4) << 4) as u8;
    t[13] = flags;
    t[14..16].copy_from_slice(&65535u16.to_be_bytes());
    if syn_mss {
        t[20..24].copy_from_slice(&[2, 4, 0x05, 0xB4]);
    }
    t[hl..].copy_from_slice(data);
    let c = csum(&t, pseudo(GUEST_IP, dst, 6, t.len()));
    t[16..18].copy_from_slice(&c.to_be_bytes());
    ip_frame(GUEST_IP, dst, 6, &t, GATEWAY_MAC)
}

struct Ip {
    proto: u8,
    src: u32,
    l4: Vec<u8>,
}
/// Validates Ethernet/IPv4/L4 framing and checksums of a frame sent to the guest.
fn parse_ip(f: &[u8]) -> Option<Ip> {
    assert!(f.len() <= 1514, "frame too large: {}", f.len());
    assert!(f[0..6] == MAC || f[0..6] == [0xFF; 6], "ethernet destination");
    if f[12..14] != [8, 0] {
        return None;
    }
    assert_eq!(csum(&f[14..34], 0), 0, "bad IP header checksum");
    let total = usize::from(u16::from_be_bytes([f[16], f[17]]));
    assert_eq!(f.len() - 14, total);
    let ip = Ip {
        proto: f[23],
        src: u32::from_be_bytes(f[26..30].try_into().unwrap()),
        l4: f[34..].to_vec(),
    };
    let dst = u32::from_be_bytes(f[30..34].try_into().unwrap());
    match ip.proto {
        6 | 17 => assert_eq!(csum(&ip.l4, pseudo(ip.src, dst, ip.proto, ip.l4.len())), 0, "bad L4 checksum"),
        1 => assert_eq!(csum(&ip.l4, 0), 0, "bad ICMP checksum"),
        _ => {}
    }
    Some(ip)
}

fn new_net() -> UserNet {
    let n = UserNet::new(MAC, Box::new(|| {}));
    n.start();
    n
}
fn next_ip(n: &UserNet, timeout: Duration) -> Option<Ip> {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if let Some(f) = n.pop_to_guest() {
            if let Some(ip) = parse_ip(&f) {
                return Some(ip);
            }
        } else {
            thread::sleep(Duration::from_millis(1));
        }
    }
    None
}
fn udp_payload(ip: &Ip) -> (u16, u16, Vec<u8>) {
    assert_eq!(ip.proto, 17);
    let l = usize::from(u16::from_be_bytes([ip.l4[4], ip.l4[5]]));
    (
        u16::from_be_bytes([ip.l4[0], ip.l4[1]]),
        u16::from_be_bytes([ip.l4[2], ip.l4[3]]),
        ip.l4[8..l].to_vec(),
    )
}

#[test]
fn arp_gateway_reply() {
    let n = new_net();
    let mut f = vec![0u8; 42];
    f[0..6].fill(0xFF);
    f[6..12].copy_from_slice(&MAC);
    f[12..14].copy_from_slice(&[8, 6]);
    f[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
    f[22..28].copy_from_slice(&MAC);
    f[28..32].copy_from_slice(&GUEST_IP.to_be_bytes());
    f[38..42].copy_from_slice(&GATEWAY_IP.to_be_bytes());
    n.from_guest(&f);
    let r = n.pop_to_guest().expect("arp reply");
    assert_eq!(r.len(), 42);
    assert_eq!(r[0..6], MAC);
    assert_eq!(r[6..12], GATEWAY_MAC);
    assert_eq!(r[20..22], [0, 2]);
    assert_eq!(r[22..28], GATEWAY_MAC);
    assert_eq!(r[28..32], GATEWAY_IP.to_be_bytes());
    assert_eq!(r[32..38], MAC);
    n.stop();
}

fn dhcp(kind: u8) -> Vec<u8> {
    let mut d = vec![0u8; 244];
    d[0] = 1;
    d[1] = 1;
    d[2] = 6;
    d[4..8].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    d[28..34].copy_from_slice(&MAC);
    d[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]);
    d[240..243].copy_from_slice(&[53, 1, kind]);
    d[243] = 255;
    udp_frame(0, 68, 0xFFFF_FFFF, 67, &d, [0xFF; 6])
}

#[test]
fn dhcp_discover_offer_and_request_ack() {
    let n = new_net();
    for (kind, reply) in [(1u8, 2u8), (3, 5)] {
        n.from_guest(&dhcp(kind));
        let ip = next_ip(&n, Duration::from_secs(2)).expect("dhcp reply");
        let (sp, dp, d) = udp_payload(&ip);
        assert_eq!((sp, dp), (67, 68));
        assert_eq!(d[4..8], [0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(d[16..20], GUEST_IP.to_be_bytes());
        assert_eq!(d[240..243], [53, 1, reply]);
        assert!(d.windows(6).any(|w| w == [3, 4, 10, 0, 2, 2]), "router option");
        assert!(d.windows(6).any(|w| w == [6, 4, 10, 0, 2, 3]), "dns option");
        assert!(d.windows(6).any(|w| w == [51, 4, 0, 1, 0x51, 0x80]), "lease option");
    }
    n.stop();
}

fn dns_query(name: &str, id: u16) -> Vec<u8> {
    let mut q = vec![0u8; 12];
    q[0..2].copy_from_slice(&id.to_be_bytes());
    q[2] = 1;
    q[5] = 1;
    for l in name.split('.') {
        q.push(l.len() as u8);
        q.extend_from_slice(l.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    q
}
fn dns(name: &str) -> Vec<u8> {
    let n = new_net();
    let q = dns_query(name, 0x1234);
    n.from_guest(&udp_frame(GUEST_IP, 40000, DNS_IP, 53, &q, GATEWAY_MAC));
    let ip = next_ip(&n, Duration::from_secs(10)).expect("dns reply");
    assert_eq!(ip.src, DNS_IP);
    let (sp, dp, d) = udp_payload(&ip);
    assert_eq!((sp, dp), (53, 40000));
    assert_eq!(d[0..2], [0x12, 0x34]);
    n.stop();
    d
}

#[test]
fn dns_localhost() {
    let d = dns("localhost");
    assert_eq!(d[3] & 0x0F, 0);
    assert!(u16::from_be_bytes([d[6], d[7]]) >= 1);
    assert!(d.windows(4).any(|w| w == [127, 0, 0, 1]));
}

#[test]
fn dns_invalid_name_nxdomain() {
    let d = dns("no-such-host.invalid");
    assert_eq!(d[3] & 0x0F, 3);
    assert_eq!(u16::from_be_bytes([d[6], d[7]]), 0);
}

#[test]
fn ping_gateway() {
    let n = new_net();
    let mut icmp = vec![8u8, 0, 0, 0, 0x12, 0x34, 0, 1, b'p', b'i', b'n', b'g'];
    let c = csum(&icmp, 0);
    icmp[2..4].copy_from_slice(&c.to_be_bytes());
    n.from_guest(&ip_frame(GUEST_IP, GATEWAY_IP, 1, &icmp, GATEWAY_MAC));
    let ip = next_ip(&n, Duration::from_secs(2)).expect("echo reply");
    assert_eq!((ip.proto, ip.src), (1, GATEWAY_IP));
    assert_eq!(ip.l4[0], 0);
    assert_eq!(ip.l4[4..], icmp[4..]);
    n.stop();
}

#[test]
fn bad_checksum_is_dropped() {
    let n = new_net();
    let mut icmp = vec![8u8, 0, 0, 0, 0, 1, 0, 1];
    let c = csum(&icmp, 0);
    icmp[2..4].copy_from_slice(&c.to_be_bytes());
    let mut f = ip_frame(GUEST_IP, GATEWAY_IP, 1, &icmp, GATEWAY_MAC);
    f[36] ^= 0xFF;
    n.from_guest(&f);
    assert!(next_ip(&n, Duration::from_millis(200)).is_none());
    n.stop();
}

#[test]
fn udp_echo_roundtrip() {
    let srv = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = srv.local_addr().unwrap().port();
    srv.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let h = thread::spawn(move || {
        let mut b = [0u8; 2048];
        let (n, from) = srv.recv_from(&mut b).unwrap();
        let mut r = b"echo:".to_vec();
        r.extend_from_slice(&b[..n]);
        srv.send_to(&r, from).unwrap();
    });
    let n = new_net();
    n.from_guest(&udp_frame(GUEST_IP, 41000, GATEWAY_IP, port, b"hello", GATEWAY_MAC));
    let ip = next_ip(&n, Duration::from_secs(5)).expect("udp reply");
    assert_eq!(ip.src, GATEWAY_IP);
    let (sp, dp, d) = udp_payload(&ip);
    assert_eq!((sp, dp), (port, 41000));
    assert_eq!(d, b"echo:hello");
    h.join().unwrap();
    n.stop();
}

fn payload() -> Vec<u8> {
    (0..PAYLOAD_LEN).map(|i| (i * 31 + i / 251) as u8).collect()
}

fn spawn_http() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        if let Ok((mut s, _)) = l.accept() {
            let mut req = [0u8; 1024];
            let _ = s.read(&mut req);
            let _ = s.write_all(&payload());
        }
    });
    port
}

fn send_tcp(n: &UserNet, dport: u16, sport: u16, seq: u32, ack: u32, flags: u8, data: &[u8]) {
    n.from_guest(&tcp_frame(GATEWAY_IP, dport, sport, seq, ack, flags, data));
}
struct Seg {
    seq: u32,
    ack: u32,
    flags: u8,
    data: Vec<u8>,
}
fn next_seg(n: &UserNet, timeout: Duration) -> Option<Seg> {
    let ip = next_ip(n, timeout)?;
    assert_eq!(ip.proto, 6);
    let off = usize::from(ip.l4[12] >> 4) * 4;
    Some(Seg {
        seq: u32::from_be_bytes(ip.l4[4..8].try_into().unwrap()),
        ack: u32::from_be_bytes(ip.l4[8..12].try_into().unwrap()),
        flags: ip.l4[13],
        data: ip.l4[off..].to_vec(),
    })
}

#[test]
fn tcp_download_with_dropped_segment() {
    let port = spawn_http();
    let n = new_net();
    let sport = 42000u16;
    let isn = 1000u32;
    send_tcp(&n, port, sport, isn, 0, 0x02, &[]);
    let sa = next_seg(&n, Duration::from_secs(5)).expect("syn-ack");
    assert_eq!(sa.flags & 0x12, 0x12);
    assert_eq!(sa.ack, isn + 1);
    let mut rcv = sa.seq.wrapping_add(1);
    let req = b"GET /payload.bin HTTP/1.0\r\n\r\n";
    let mut snd = isn + 1;
    send_tcp(&n, port, sport, snd, rcv, 0x10, &[]);
    send_tcp(&n, port, sport, snd, rcv, 0x18, req);
    snd += req.len() as u32;

    let drop_at = rcv.wrapping_add(100 * 1460);
    let mut dropped = false;
    let mut got: Vec<u8> = Vec::new();
    let mut fin = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && !(fin && got.len() == PAYLOAD_LEN) {
        let Some(s) = next_seg(&n, Duration::from_millis(100)) else { continue };
        assert_eq!(s.flags & 0x04, 0, "unexpected RST");
        if s.data.is_empty() && s.flags & 0x01 == 0 {
            continue;
        }
        if !dropped && !s.data.is_empty() && s.seq.wrapping_sub(drop_at) < 1 << 20 {
            dropped = true;
            continue;
        }
        if s.seq == rcv {
            got.extend_from_slice(&s.data);
            rcv = rcv.wrapping_add(s.data.len() as u32);
            if s.flags & 0x01 != 0 {
                fin = true;
                rcv = rcv.wrapping_add(1);
            }
        }
        send_tcp(&n, port, sport, snd, rcv, 0x10, &[]);
    }
    assert!(dropped, "drop point never reached");
    assert!(fin, "no FIN received");
    assert_eq!(got.len(), PAYLOAD_LEN);
    assert!(got == payload(), "payload mismatch");

    // Close our side and expect the ACK of our FIN.
    send_tcp(&n, port, sport, snd, rcv, 0x11, &[]);
    let a = next_seg(&n, Duration::from_secs(2)).expect("ack of fin");
    assert_eq!(a.ack, snd + 1);
    n.stop();
}

#[test]
fn tcp_connect_refused_gets_rst() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let n = new_net();
    send_tcp(&n, port, 43000, 7000, 0, 0x02, &[]);
    let s = next_seg(&n, Duration::from_secs(5)).expect("rst");
    assert_ne!(s.flags & 0x04, 0);
    assert_eq!(s.ack, 7001);
    n.stop();
}
