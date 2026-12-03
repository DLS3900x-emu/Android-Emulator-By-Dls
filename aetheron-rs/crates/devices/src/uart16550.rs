//! 16550A UART (COM1 at 0x3F8, IRQ4). Transmitted bytes go to a log sink and
//! an optional observer; bytes queued with [`Uart16550::inject_input`] arrive
//! in the guest's receive buffer so a console on ttyS0 can be driven by the host.

use aetheron_core::{IrqSink, PortDevice};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};

struct State {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    fcr: u8,
    dll: u8,
    dlm: u8,
    thr_irq_pending: bool,
    rx: VecDeque<u8>,
    irq_line: bool,
    log: Option<Box<dyn Write + Send>>,
    on_tx: Option<Box<dyn Fn(u8) + Send>>,
}

impl State {
    fn iir(&self) -> u8 {
        let fifo = if self.fcr & 1 != 0 { 0xC0 } else { 0 };
        if self.ier & 0x01 != 0 && !self.rx.is_empty() {
            return fifo | 0x04; // received data available
        }
        if self.ier & 0x02 != 0 && self.thr_irq_pending {
            return fifo | 0x02; // THR empty
        }
        fifo | 0x01 // no interrupt pending
    }
}

#[derive(Clone)]
pub struct Uart16550 {
    base: u16,
    gsi: u32,
    irq: Arc<dyn IrqSink>,
    state: Arc<Mutex<State>>,
}

impl Uart16550 {
    /// `log` receives every transmitted byte (flushed on newline).
    pub fn new(base: u16, gsi: u32, irq: Arc<dyn IrqSink>, log: Option<Box<dyn Write + Send>>) -> Uart16550 {
        let state = State {
            ier: 0,
            lcr: 0,
            mcr: 0,
            scr: 0,
            fcr: 0,
            dll: 0x0C,
            dlm: 0,
            thr_irq_pending: false,
            rx: VecDeque::new(),
            irq_line: false,
            log,
            on_tx: None,
        };
        Uart16550 { base, gsi, irq, state: Arc::new(Mutex::new(state)) }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Observer for every transmitted byte. Called with the UART locked, so
    /// it must not call back into the UART.
    pub fn set_tx_observer(&self, f: Box<dyn Fn(u8) + Send>) {
        self.lock().on_tx = Some(f);
    }

    pub fn inject_input(&self, data: &[u8]) {
        let mut g = self.lock();
        g.rx.extend(data.iter().copied());
        self.update_irq(&mut g);
    }

    fn update_irq(&self, g: &mut State) {
        let want = g.iir() & 0x01 == 0 && g.mcr & 0x08 != 0; // OUT2 gates the IRQ on PCs
        if want == g.irq_line {
            return;
        }
        g.irq_line = want;
        self.irq.set_irq_level(self.gsi, want);
    }
}

impl PortDevice for Uart16550 {
    fn port_read(&mut self, port: u16, _size: u8) -> u32 {
        let mut g = self.lock();
        let dlab = g.lcr & 0x80 != 0;
        let v = match port.wrapping_sub(self.base) {
            0 => {
                if dlab {
                    g.dll
                } else {
                    g.rx.pop_front().unwrap_or(0)
                }
            }
            1 => {
                if dlab {
                    g.dlm
                } else {
                    g.ier
                }
            }
            2 => {
                let v = g.iir();
                if v & 0x0F == 0x02 {
                    g.thr_irq_pending = false; // reading IIR clears the THRE source
                }
                v
            }
            3 => g.lcr,
            4 => g.mcr,
            5 => 0x60 | if g.rx.is_empty() { 0 } else { 0x01 }, // THRE | TEMT | DR
            6 => {
                if g.mcr & 0x10 != 0 {
                    (g.mcr & 0x0F) << 4 // loopback
                } else {
                    0xB0 // DCD | DSR | CTS
                }
            }
            7 => g.scr,
            _ => 0,
        };
        self.update_irq(&mut g);
        v as u32
    }

    fn port_write(&mut self, port: u16, _size: u8, value: u32) {
        let mut g = self.lock();
        let dlab = g.lcr & 0x80 != 0;
        let v = value as u8;
        match port.wrapping_sub(self.base) {
            0 => {
                if dlab {
                    g.dll = v;
                } else {
                    if g.mcr & 0x10 != 0 {
                        g.rx.push_back(v); // loopback mode
                    } else {
                        if let Some(l) = g.log.as_mut() {
                            let _ = l.write_all(&[v]);
                            if v == b'\n' {
                                let _ = l.flush();
                            }
                        }
                        if let Some(f) = &g.on_tx {
                            f(v);
                        }
                    }
                    g.thr_irq_pending = true; // transmit completes instantly
                }
            }
            1 => {
                if dlab {
                    g.dlm = v;
                } else {
                    let thri_enabled = g.ier & 0x02 == 0 && v & 0x02 != 0;
                    g.ier = v & 0x0F;
                    if thri_enabled {
                        g.thr_irq_pending = true;
                    }
                }
            }
            2 => {
                g.fcr = v;
                if v & 0x02 != 0 {
                    g.rx.clear();
                }
            }
            3 => g.lcr = v,
            4 => g.mcr = v & 0x1F,
            7 => g.scr = v,
            _ => {}
        }
        self.update_irq(&mut g);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Line(Mutex<Vec<bool>>);
    impl IrqSink for Line {
        fn set_irq_level(&self, _gsi: u32, level: bool) {
            self.0.lock().unwrap().push(level);
        }
    }

    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn setup() -> (Uart16550, Arc<Line>, Buf) {
        let line = Arc::new(Line(Mutex::new(Vec::new())));
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        (Uart16550::new(0x3F8, 4, line.clone(), Some(Box::new(buf.clone()))), line, buf)
    }

    #[test]
    fn transmit_goes_to_log_and_observer() {
        let (mut u, _, buf) = setup();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        u.set_tx_observer(Box::new(move |b| s.lock().unwrap().push(b)));
        for b in b"hi\n" {
            u.port_write(0x3F8, 1, *b as u32);
        }
        assert_eq!(&*buf.0.lock().unwrap(), b"hi\n");
        assert_eq!(&*seen.lock().unwrap(), b"hi\n");
        assert_eq!(u.port_read(0x3FD, 1), 0x60);
    }

    #[test]
    fn rx_interrupt_needs_ier_and_out2() {
        let (mut u, line, _) = setup();
        u.port_write(0x3F9, 1, 0x01); // IER: rx data
        u.inject_input(b"ab");
        assert!(line.0.lock().unwrap().is_empty(), "OUT2 off: no IRQ");
        u.port_write(0x3FC, 1, 0x08); // MCR OUT2
        assert_eq!(*line.0.lock().unwrap(), vec![true]);
        assert_eq!(u.port_read(0x3FA, 1) & 0x0F, 0x04);
        assert_eq!(u.port_read(0x3FD, 1) & 1, 1);
        assert_eq!(u.port_read(0x3F8, 1), b'a' as u32);
        assert_eq!(u.port_read(0x3F8, 1), b'b' as u32);
        assert_eq!(*line.0.lock().unwrap(), vec![true, false]);
        assert_eq!(u.port_read(0x3F8, 1), 0); // empty
    }

    #[test]
    fn thre_interrupt_is_cleared_by_iir_read() {
        let (mut u, line, _) = setup();
        u.port_write(0x3FC, 1, 0x08);
        u.port_write(0x3F9, 1, 0x02);
        assert_eq!(*line.0.lock().unwrap(), vec![true]);
        assert_eq!(u.port_read(0x3FA, 1) & 0x0F, 0x02);
        assert_eq!(u.port_read(0x3FA, 1) & 0x0F, 0x01);
        assert_eq!(*line.0.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn loopback_and_divisor_latch() {
        let (mut u, _, buf) = setup();
        u.port_write(0x3FC, 1, 0x10 | 0x03);
        u.port_write(0x3F8, 1, 0x55);
        assert_eq!(u.port_read(0x3F8, 1), 0x55);
        assert_eq!(u.port_read(0x3FE, 1), 0x30); // DTR/RTS looped to DSR/CTS
        assert!(buf.0.lock().unwrap().is_empty());
        u.port_write(0x3FB, 1, 0x80);
        assert_eq!(u.port_read(0x3F8, 1), 0x0C);
        u.port_write(0x3F9, 1, 0x01);
        assert_eq!(u.port_read(0x3F9, 1), 0x01);
        u.port_write(0x3FB, 1, 0x03);
        u.port_write(0x3FF, 1, 0xA5);
        assert_eq!(u.port_read(0x3FF, 1), 0xA5);
    }
}
