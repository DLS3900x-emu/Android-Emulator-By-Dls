//! A minimal adb protocol client over any byte stream (Aetheron uses vsock).

/// A reliable, ordered byte stream to adbd.
pub trait ByteStream {
    /// Writes all of `data`; false if the stream is closed.
    fn write(&mut self, data: &[u8]) -> bool;
    /// Fills `buf` completely; false on timeout or close.
    fn read_exact(&mut self, buf: &mut [u8], timeout_ms: i32) -> bool;
}

const CNXN: u32 = 0x4E58_4E43;
const AUTH: u32 = 0x4854_5541;
const OPEN: u32 = 0x4E45_504F;
const OKAY: u32 = 0x5941_4B4F;
const CLSE: u32 = 0x4553_4C43;
const WRTE: u32 = 0x4554_5257;
const VERSION: u32 = 0x0100_0001;
const OUR_MAX_PAYLOAD: u32 = 256 * 1024;
const CHUNK: usize = 32 * 1024;
const MAX_OUTPUT: usize = 1 << 20;
const HANDSHAKE_MS: i32 = 10_000;
const SERVICE_MS: i32 = 300_000;

struct Message {
    command: u32,
    arg0: u32,
    arg1: u32,
    data: Vec<u8>,
}

/// Source of input for a service: fills the buffer, returns the byte count (0 = end).
pub type InputFn<'a> = &'a mut dyn FnMut(&mut [u8]) -> usize;

pub struct AdbClient<'a> {
    stream: &'a mut dyn ByteStream,
    max_payload: u32,
    next_local_id: u32,
}

fn closed() -> String {
    "the connection to Android closed".to_string()
}

impl<'a> AdbClient<'a> {
    pub fn new(stream: &'a mut dyn ByteStream) -> Self {
        AdbClient { stream, max_payload: 4096, next_local_id: 1 }
    }

    fn send(&mut self, command: u32, arg0: u32, arg1: u32, data: &[u8]) -> bool {
        let sum = data.iter().fold(0u32, |s, &b| s.wrapping_add(b as u32));
        let mut packet = Vec::with_capacity(24 + data.len());
        for w in [command, arg0, arg1, data.len() as u32, sum, command ^ 0xFFFF_FFFF] {
            packet.extend_from_slice(&w.to_le_bytes());
        }
        packet.extend_from_slice(data);
        self.stream.write(&packet)
    }

    fn receive(&mut self, timeout_ms: i32) -> Option<Message> {
        let mut raw = [0u8; 24];
        if !self.stream.read_exact(&mut raw, timeout_ms) {
            return None;
        }
        let w = |i: usize| u32::from_le_bytes([raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]]);
        let (command, arg0, arg1, len, magic) = (w(0), w(1), w(2), w(3), w(5));
        if magic != command ^ 0xFFFF_FFFF || len > OUR_MAX_PAYLOAD {
            return None; // not adb
        }
        let mut data = vec![0u8; len as usize];
        if len != 0 && !self.stream.read_exact(&mut data, timeout_ms) {
            return None;
        }
        Some(Message { command, arg0, arg1, data })
    }

    pub fn connect(&mut self) -> Result<(), String> {
        if !self.send(CNXN, VERSION, OUR_MAX_PAYLOAD, b"host::\0") {
            return Err(closed());
        }
        let m = self.receive(HANDSHAKE_MS).ok_or("Android's debug service did not answer")?;
        if m.command == AUTH {
            return Err("Android asks for adb key authorisation (ro.adb.secure=1), which Aetheron does not do".into());
        }
        if m.command != CNXN {
            return Err("unexpected reply from Android's debug service".into());
        }
        self.max_payload = m.arg1.min(OUR_MAX_PAYLOAD).max(1024);
        Ok(())
    }

    /// Handles one incoming message for stream `local`; returns true when it was an OKAY.
    fn pump(&mut self, local: u32, remote: &mut u32, done: &mut bool, out: &mut Vec<u8>) -> Result<bool, String> {
        let m = self.receive(SERVICE_MS).ok_or("Android stopped answering")?;
        if m.arg1 != local {
            return Ok(false); // for a stream that no longer exists
        }
        match m.command {
            OKAY => {
                *remote = m.arg0;
                return Ok(true);
            }
            WRTE => {
                if out.len() < MAX_OUTPUT {
                    out.extend_from_slice(&m.data);
                }
                if !self.send(OKAY, local, m.arg0, &[]) {
                    return Err(closed());
                }
            }
            CLSE => *done = true,
            _ => {}
        }
        Ok(false)
    }

    /// Runs `service` (e.g. `shell:ls`), streaming `input` to it and appending its output.
    pub fn run(&mut self, service: &str, input: Option<InputFn<'_>>, output: &mut String) -> Result<(), String> {
        let mut collected = Vec::new();
        let r = self.run_inner(service, input, &mut collected);
        output.push_str(&String::from_utf8_lossy(&collected));
        r
    }

    fn run_inner(&mut self, service: &str, input: Option<InputFn<'_>>, out: &mut Vec<u8>) -> Result<(), String> {
        let local = self.next_local_id;
        self.next_local_id = self.next_local_id.wrapping_add(1);
        let mut name = service.as_bytes().to_vec();
        name.push(0);
        if !self.send(OPEN, local, 0, &name) {
            return Err(closed());
        }
        let (mut remote, mut done) = (0u32, false);
        let mut opened = false;
        while !opened && !done {
            opened = self.pump(local, &mut remote, &mut done, out)?;
        }
        if !opened {
            let short: String = service.chars().take(60).collect();
            return Err(format!("Android refused to run: {short}"));
        }
        if let Some(input) = input {
            let mut buf = vec![0u8; (self.max_payload as usize).min(CHUNK)];
            while !done {
                let n = input(&mut buf).min(buf.len());
                if n == 0 {
                    break;
                }
                let chunk = buf[..n].to_vec();
                if !self.send(WRTE, local, remote, &chunk) {
                    return Err(closed());
                }
                // adb allows one unacknowledged write per stream
                let mut acked = false;
                while !acked && !done {
                    acked = self.pump(local, &mut remote, &mut done, out)?;
                }
            }
        }
        while !done {
            self.pump(local, &mut remote, &mut done, out)?;
        }
        self.send(CLSE, local, remote, &[]);
        Ok(())
    }

    pub fn shell(&mut self, cmd: &str, output: &mut String) -> Result<(), String> {
        self.run(&format!("shell:{cmd}"), None, output)
    }

    /// Rebuilds a client on an already connected stream (see `arm_translation::OwnedSession`).
    pub(crate) fn resume(stream: &'a mut dyn ByteStream, max_payload: u32, next_local_id: u32) -> Self {
        AdbClient { stream, max_payload, next_local_id }
    }

    pub(crate) fn next_local_id(&self) -> u32 {
        self.next_local_id
    }

    pub fn max_payload(&self) -> u32 {
        self.max_payload
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::collections::VecDeque;

    /// A scripted adbd: CNXN/AUTH/OPEN/OKAY/WRTE/CLSE.
    #[derive(Default)]
    pub struct FakeAdbd {
        input: Vec<u8>,
        out: VecDeque<u8>,
        pub auth: bool,
        pub expect: usize,
        pub received: Vec<u8>,
        pub wrtes: i32,
        pub okays: i32,
        pub closes: i32,
        pub opened: Vec<String>,
        pub malformed: bool,
    }

    const INSTALL: &str = "exec:cmd package install -r -S ";

    impl FakeAdbd {
        fn reply(&mut self, c: u32, a0: u32, a1: u32, d: &[u8]) {
            let sum = d.iter().fold(0u32, |s, &b| s + b as u32);
            for w in [c, a0, a1, d.len() as u32, sum, c ^ 0xFFFF_FFFF] {
                self.out.extend(w.to_le_bytes());
            }
            self.out.extend(d.iter().copied());
        }
        fn handle(&mut self, c: u32, a0: u32, data: &[u8]) {
            let remote = 77;
            match c {
                CNXN => {
                    if self.auth {
                        self.reply(AUTH, 1, 0, &[b't'; 20]);
                    } else {
                        self.reply(CNXN, 0x0100_0001, 4096, b"device::\0");
                    }
                }
                OPEN => {
                    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                    let svc = String::from_utf8_lossy(&data[..end]).to_string();
                    self.opened.push(svc.clone());
                    if svc == "shell:echo hi" {
                        self.reply(OKAY, remote, a0, b"");
                        self.reply(OKAY, 5, 999, b""); // a stray packet for another stream
                        self.reply(WRTE, remote, a0, b"hi\n");
                        self.reply(CLSE, remote, a0, b"");
                    } else if let Some(n) = svc.strip_prefix(INSTALL) {
                        self.expect = n.parse().unwrap_or(0);
                        self.reply(OKAY, remote, a0, b"");
                    } else {
                        self.reply(CLSE, 0, a0, b"");
                    }
                }
                WRTE => {
                    self.wrtes += 1;
                    self.received.extend_from_slice(data);
                    self.reply(OKAY, remote, a0, b"");
                    if self.received.len() == self.expect {
                        self.reply(WRTE, remote, a0, b"Success\n");
                        self.reply(CLSE, remote, a0, b"");
                    }
                }
                OKAY => self.okays += 1,
                CLSE => self.closes += 1,
                _ => {}
            }
        }
    }

    impl ByteStream for FakeAdbd {
        fn write(&mut self, d: &[u8]) -> bool {
            self.input.extend_from_slice(d);
            while self.input.len() >= 24 {
                let h: Vec<u32> =
                    (0..6).map(|i| u32::from_le_bytes(self.input[i * 4..i * 4 + 4].try_into().unwrap())).collect();
                let len = h[3] as usize;
                if self.input.len() < 24 + len {
                    break;
                }
                let data = self.input[24..24 + len].to_vec();
                let sum = data.iter().fold(0u32, |s, &b| s + b as u32);
                if h[5] != h[0] ^ 0xFFFF_FFFF || h[4] != sum {
                    self.malformed = true;
                    return false;
                }
                self.input.drain(..24 + len);
                self.handle(h[0], h[1], &data);
            }
            true
        }
        fn read_exact(&mut self, buf: &mut [u8], _t: i32) -> bool {
            if self.out.len() < buf.len() {
                return false;
            }
            for b in buf.iter_mut() {
                *b = self.out.pop_front().unwrap_or(0);
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeAdbd;
    use super::*;

    #[test]
    fn shell_install_refused_and_auth() {
        let mut dev = FakeAdbd::default();
        let mut out = String::new();
        {
            let mut adb = AdbClient::new(&mut dev);
            adb.connect().unwrap();
            assert_eq!(adb.max_payload(), 4096);
            adb.shell("echo hi", &mut out).unwrap();
            assert_eq!(out, "hi\n");
        }
        assert_eq!((dev.okays, dev.closes), (1, 1));

        let apk: Vec<u8> = (0..10000usize).map(|i| (i * 31 + 7) as u8).collect();
        let mut pos = 0;
        out.clear();
        {
            let mut adb = AdbClient::new(&mut dev);
            adb.connect().unwrap();
            let mut feed = |b: &mut [u8]| {
                let n = b.len().min(apk.len() - pos);
                b[..n].copy_from_slice(&apk[pos..pos + n]);
                pos += n;
                n
            };
            adb.run("exec:cmd package install -r -S 10000", Some(&mut feed), &mut out).unwrap();
        }
        assert_eq!(out, "Success\n");
        assert_eq!(dev.received, apk);
        assert_eq!(dev.wrtes, 3); // 4096-byte packets, as the device asked
        assert!(!dev.malformed);

        out.clear();
        let e = AdbClient::new(&mut dev).run("shell:nope", None, &mut out).unwrap_err();
        assert!(e.contains("refused"), "{e}");

        let mut locked = FakeAdbd::default();
        locked.auth = true;
        let e = AdbClient::new(&mut locked).connect().unwrap_err();
        assert!(e.contains("authorisation"), "{e}");
    }

    #[test]
    fn rejects_bad_magic() {
        struct Junk(Vec<u8>);
        impl ByteStream for Junk {
            fn write(&mut self, _: &[u8]) -> bool {
                true
            }
            fn read_exact(&mut self, buf: &mut [u8], _: i32) -> bool {
                if self.0.len() < buf.len() {
                    return false;
                }
                buf.copy_from_slice(&self.0[..buf.len()]);
                self.0.drain(..buf.len());
                true
            }
        }
        let mut j = Junk(vec![0x55; 24]);
        assert!(AdbClient::new(&mut j).connect().is_err());
    }
}
