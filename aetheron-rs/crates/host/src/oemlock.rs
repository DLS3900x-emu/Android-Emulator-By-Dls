//! Responder for the Cuttlefish secure_env OEM-lock HAL protocol (guest `/dev/hvc10`).
//!
//! Wire format: `u32 command:31 | is_response:1`, `u32 payload_size`, payload.
//! An empty payload reads a field, a 1-byte payload sets it; the reply is the
//! request's command with the response bit set and one bool byte.

use aetheron_core::trace_once;
use std::path::PathBuf;

const HEADER_LEN: usize = 8;
const MAX_PAYLOAD: u32 = 4096;

pub const ALLOWED_BY_CARRIER: u32 = 0;
pub const ALLOWED_BY_DEVICE: u32 = 1;
pub const ALLOWED: u32 = 2;
pub const LOCKED: u32 = 3;

pub struct OemLockResponder {
    state_path: Option<PathBuf>,
    buf: Vec<u8>,
    allowed_by_carrier: bool,
    allowed_by_device: bool,
    locked: bool,
}

impl OemLockResponder {
    /// `state_path` persists the three flags in a 3-byte file; `None` keeps them in memory.
    pub fn new(state_path: Option<PathBuf>) -> Self {
        let mut r = OemLockResponder {
            state_path,
            buf: Vec::new(),
            allowed_by_carrier: true,
            allowed_by_device: true,
            locked: false,
        };
        r.load();
        r
    }

    fn load(&mut self) {
        let Some(p) = &self.state_path else { return };
        if let Ok(b) = std::fs::read(p) {
            if b.len() >= 3 {
                self.allowed_by_carrier = b[0] != 0;
                self.allowed_by_device = b[1] != 0;
                self.locked = b[2] != 0;
            }
        }
    }

    fn save(&self) {
        if let Some(p) = &self.state_path {
            let _ = std::fs::write(p, [self.allowed_by_carrier as u8, self.allowed_by_device as u8, self.locked as u8]);
        }
    }

    /// Feeds bytes from the guest; returns the bytes to send back.
    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        self.buf.extend_from_slice(data);
        while self.buf.len() >= HEADER_LEN {
            let word = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
            let size = u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
            if size > MAX_PAYLOAD {
                // Not this protocol (e.g. tty noise); a resync is impossible, so start over.
                trace_once!("oemlock-desync", "oemlock: dropped {} bytes that are not a valid request", self.buf.len());
                self.buf.clear();
                break;
            }
            let total = HEADER_LEN + size as usize;
            if self.buf.len() < total {
                break;
            }
            let command = word & 0x7FFF_FFFF;
            if word & 0x8000_0000 != 0 {
                // Our own reply echoed by a tty that is not in raw mode yet; never answer it.
                self.buf.drain(..total);
                continue;
            }
            let set = size == 1;
            let value = set && self.buf[HEADER_LEN] != 0;
            let result = match command {
                ALLOWED_BY_CARRIER => {
                    if set {
                        self.allowed_by_carrier = value;
                    }
                    self.allowed_by_carrier
                }
                ALLOWED_BY_DEVICE => {
                    if set {
                        self.allowed_by_device = value;
                    }
                    self.allowed_by_device
                }
                ALLOWED => self.allowed_by_carrier && self.allowed_by_device,
                LOCKED => {
                    if set {
                        self.locked = value;
                    }
                    self.locked
                }
                _ => {
                    trace_once!(format!("oemlock-cmd-{command}"), "oemlock: unknown command {command} (answered false)");
                    false
                }
            };
            if set && command != ALLOWED {
                self.save();
            }
            trace_once!(
                "oemlock-first",
                "oemlock: guest HAL connected on hvc10 (first request: field {command} {})",
                if set { "set" } else { "get" }
            );
            out.extend_from_slice(&(command | 0x8000_0000).to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out.push(result as u8);
            self.buf.drain(..total);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(cmd: u32, set: i32) -> Vec<u8> {
        let mut m = cmd.to_le_bytes().to_vec();
        m.extend_from_slice(&(if set < 0 { 0u32 } else { 1 }).to_le_bytes());
        if set >= 0 {
            m.push(set as u8);
        }
        m
    }
    fn val(r: &[u8], cmd: u32) -> i32 {
        if r.len() != 9 {
            return -1;
        }
        let w = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
        let s = u32::from_le_bytes([r[4], r[5], r[6], r[7]]);
        if w == cmd | 0x8000_0000 && s == 1 {
            r[8] as i32
        } else {
            -1
        }
    }

    #[test]
    fn protocol_and_persistence() {
        let path = std::env::temp_dir().join(format!("aetheron_oemlock_{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let mut o = OemLockResponder::new(Some(path.clone()));
            assert_eq!(val(&o.feed(&msg(2, -1)), 2), 1);
            assert_eq!(val(&o.feed(&msg(3, -1)), 3), 0);
            let m = msg(0, 0);
            assert!(o.feed(&m[..5]).is_empty());
            assert_eq!(val(&o.feed(&m[5..]), 0), 0);
            assert_eq!(val(&o.feed(&msg(2, -1)), 2), 0);
            let mut a = msg(1, -1);
            a.extend(msg(3, 1));
            let r = o.feed(&a);
            assert!(r.len() == 18 && r[8] == 1 && r[17] == 1);
            let mut e = Vec::new();
            e.extend_from_slice(&0x8000_0002u32.to_le_bytes());
            e.extend_from_slice(&1u32.to_le_bytes());
            e.push(1);
            assert!(o.feed(&e).is_empty());
        }
        {
            let mut o = OemLockResponder::new(Some(path.clone()));
            assert_eq!(val(&o.feed(&msg(0, -1)), 0), 0);
            assert_eq!(val(&o.feed(&msg(3, -1)), 3), 1);
        }
        assert_eq!(std::fs::read(&path).unwrap().len(), 3);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn desync_and_unknown() {
        let mut o = OemLockResponder::new(None);
        let mut junk = vec![0u8; 4];
        junk.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        assert!(o.feed(&junk).is_empty());
        assert_eq!(val(&o.feed(&msg(9, -1)), 9), 0);
        assert_eq!(val(&o.feed(&msg(3, -1)), 3), 0);
    }
}
