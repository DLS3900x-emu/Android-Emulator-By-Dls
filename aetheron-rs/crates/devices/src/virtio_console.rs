//! virtio-console (virtio spec 5.3), single port, no multiport. Appears in the
//! guest as /dev/hvcN. Output goes to a log sink and an optional handler;
//! host input is queued with [`ConsoleHost::send_to_guest`].

use crate::virtio_pci::{lock_core, Core, Transport, VirtioDevice, VirtioPci};
use aetheron_core::{le, GuestMemory};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

/// Called (device locked) with every chunk the guest writes to the port.
pub type OutputHandler = Box<dyn FnMut(&[u8]) + Send>;

pub struct ConsoleDev {
    log: Option<Box<dyn Write + Send>>,
    on_output: Option<OutputHandler>,
    pending_rx: VecDeque<u8>,
}

pub type VirtioConsole = VirtioPci<ConsoleDev>;

impl VirtioPci<ConsoleDev> {
    pub fn new_console(mem: Arc<dyn GuestMemory>, log: Option<Box<dyn Write + Send>>) -> VirtioConsole {
        let mut t = Transport::new(mem, 3, 0x078000, 2, 128, 12);
        le::put_u16(&mut t.device_config, 0, 80); // cols
        le::put_u16(&mut t.device_config, 2, 25); // rows
        VirtioPci::new(t, ConsoleDev { log, on_output: None, pending_rx: VecDeque::new() })
    }

    pub fn host(&self) -> ConsoleHost {
        ConsoleHost(self.core())
    }
}

/// Host-side handle (cheap to clone, usable from any thread).
#[derive(Clone)]
pub struct ConsoleHost(Arc<Mutex<Core<ConsoleDev>>>);

impl ConsoleHost {
    pub fn send_to_guest(&self, data: &[u8]) {
        let mut g = lock_core(&self.0);
        let Core { t, dev } = &mut *g;
        dev.pending_rx.extend(data.iter().copied());
        dev.pump_rx(t);
    }

    /// The handler runs with the device locked and must not call back into it.
    pub fn set_output_handler(&self, f: OutputHandler) {
        lock_core(&self.0).dev.on_output = Some(f);
    }
}

impl ConsoleDev {
    fn pump_rx(&mut self, t: &mut Transport) {
        if self.pending_rx.is_empty() || !t.queue_ready(0) {
            return;
        }
        let mut any = false;
        while !self.pending_rx.is_empty() {
            let Some(c) = t.pop_chain(0) else { break };
            let cap = c.writable_capacity() as usize;
            let n = cap.min(self.pending_rx.len());
            let chunk: Vec<u8> = self.pending_rx.drain(..n).collect();
            let done = t.scatter_writable(&c, &chunk, 0);
            t.push_used(0, c.head, done);
            any = true;
        }
        if any {
            t.notify_queue(0);
        }
    }
}

impl VirtioDevice for ConsoleDev {
    fn on_queue_notify(&mut self, t: &mut Transport, q: u16) {
        if q == 0 {
            self.pump_rx(t); // receiveq: the guest posted buffers
            return;
        }
        if q != 1 {
            return;
        }
        let mut any = false;
        while let Some(c) = t.pop_chain(1) {
            let data = t.gather_readable(&c);
            if !data.is_empty() {
                if let Some(l) = self.log.as_mut() {
                    let _ = l.write_all(&data);
                    let _ = l.flush();
                }
                if let Some(f) = self.on_output.as_mut() {
                    f(&data);
                }
            }
            t.push_used(1, c.head, 0);
            any = true;
        }
        if any {
            t.notify_queue(1);
        }
    }

    fn on_reset(&mut self, _t: &mut Transport) {
        self.pending_rx.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_pci::testutil::*;
    use aetheron_core::PciDevice;

    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn transmit_reaches_log_and_handler_and_receive_fills_buffers() {
        let m = mem(1 << 20);
        let log = Sink(Arc::new(Mutex::new(Vec::new())));
        let mut dev = VirtioConsole::new_console(m.clone(), Some(Box::new(log.clone())));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let host = dev.host();
        host.set_output_handler(Box::new(move |d| s.lock().unwrap().extend_from_slice(d)));
        assert_eq!(dev.bar_read(0x2000, 2), 80);
        assert_eq!(dev.bar_read(0x2002, 2), 25);
        bring_up(&mut dev, 2, 8);

        // tx: two descriptors chained
        m.write(0x10_000, b"hello ");
        m.write(0x10_100, b"world");
        let mut tx = Ring::new(&m, 1);
        tx.desc(0, 0x10_000, 6, 1, 1);
        tx.desc(1, 0x10_100, 5, 0, 0);
        tx.publish(0);
        dev.bar_write(0x3000 + 4, 4, 1);
        assert_eq!(&*log.0.lock().unwrap(), b"hello world");
        assert_eq!(&*seen.lock().unwrap(), b"hello world");
        assert_eq!(tx.used_idx(), 1);

        // rx: data queued before buffers exist is delivered when they appear
        host.send_to_guest(b"0123456789");
        let mut rx = Ring::new(&m, 0);
        rx.desc(0, 0x11_000, 4, 2, 0);
        rx.desc(1, 0x11_100, 16, 2, 0);
        rx.publish(0);
        rx.publish(1);
        dev.bar_write(0x3000, 4, 0);
        assert_eq!(rx.used_idx(), 2);
        assert_eq!(rx.used_elem(0), (0, 4));
        assert_eq!(rx.used_elem(1), (1, 6));
        let mut b = [0u8; 4];
        m.read(0x11_000, &mut b);
        assert_eq!(&b, b"0123");
        let mut b = [0u8; 6];
        m.read(0x11_100, &mut b);
        assert_eq!(&b, b"456789");
    }

    #[test]
    fn reset_drops_pending_input() {
        let m = mem(1 << 16);
        let mut dev = VirtioConsole::new_console(m, None);
        dev.host().send_to_guest(b"x");
        dev.bar_write(0x14, 1, 0);
        assert!(dev.lock().dev.pending_rx.is_empty());
    }
}
