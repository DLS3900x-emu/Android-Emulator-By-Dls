//! Intel 8254 PIT (ports 0x40-0x43) plus port 0x61 (channel 2 gate / OUT2).
//!
//! Counters are derived from a host monotonic clock at 1.193182 MHz so the
//! guest can calibrate its TSC and LAPIC timer against real time. Channel 0
//! raises ISA IRQ0 (IOAPIC pin 2) from [`Pit::poll`].

use crate::clock::Clock;
use aetheron_core::{trace_once, IrqSink, PortDevice};
use std::sync::{Arc, Mutex, MutexGuard};

pub const FREQ_HZ: u64 = 1_193_182;
const NS: u64 = 1_000_000_000;

#[derive(Clone, Copy)]
struct Channel {
    mode: u8,
    access: u8, // 1 lobyte, 2 hibyte, 3 lo/hi
    bcd: bool,
    reload: u32,
    loaded: bool,
    gate: bool,
    start_ns: u64,
    frozen: u32,
    write_lsb_next: bool,
    pending_lsb: u8,
    read_lsb_next: bool,
    latched: bool,
    latch_value: u16,
    status_latched: bool,
    status: u8,
    fired_index: u64,
}

impl Default for Channel {
    fn default() -> Channel {
        Channel {
            mode: 0,
            access: 3,
            bcd: false,
            reload: 0x10000,
            loaded: false,
            gate: true,
            start_ns: 0,
            frozen: 0,
            write_lsb_next: true,
            pending_lsb: 0,
            read_lsb_next: true,
            latched: false,
            latch_value: 0,
            status_latched: false,
            status: 0,
            fired_index: 0,
        }
    }
}

fn ticks(c: &Channel, now_ns: u64) -> u64 {
    if now_ns <= c.start_ns {
        return 0;
    }
    let d = now_ns - c.start_ns;
    (d / NS).saturating_mul(FREQ_HZ).saturating_add((d % NS) * FREQ_HZ / NS)
}

fn count(c: &Channel, now_ns: u64) -> u16 {
    if !c.loaded {
        return c.reload as u16;
    }
    let gated = matches!(c.mode, 0 | 2 | 3 | 4) && !c.gate;
    if gated && matches!(c.mode, 0 | 4) {
        return c.frozen as u16;
    }
    if gated {
        return c.reload as u16;
    }
    let t = ticks(c, now_ns);
    let r = c.reload as u64;
    match c.mode {
        2 => (r - t % r) as u16,
        3 => {
            // Square wave: counts down by 2, twice per period.
            let half = (r + 1) / 2;
            let ph = t % r;
            let within = if ph < half { ph } else { ph - half };
            let v = r - (within * 2) % r;
            (v & !1) as u16
        }
        _ => (r.wrapping_sub(t) & 0xFFFF) as u16,
    }
}

fn out(c: &Channel, now_ns: u64) -> bool {
    if !c.loaded {
        return c.mode != 0;
    }
    let t = ticks(c, now_ns);
    let r = c.reload as u64;
    match c.mode {
        0 => c.gate && t >= r,
        1 => t >= r,
        2 => t % r != r - 1,
        3 => t % r < (r + 1) / 2,
        4 | 5 => t != r,
        _ => true,
    }
}

fn load(c: &mut Channel, value: u32, now_ns: u64) {
    c.reload = if value != 0 { value } else { 0x10000 };
    if c.mode == 3 && c.reload == 1 {
        c.reload = 2;
    }
    c.loaded = true;
    c.start_ns = now_ns;
    c.frozen = c.reload;
    c.fired_index = 0;
}

fn set_gate(c: &mut Channel, gate: bool, now_ns: u64) {
    if c.gate == gate {
        return;
    }
    if !gate {
        if matches!(c.mode, 0 | 4) {
            c.frozen = count(c, now_ns) as u32;
        }
        c.gate = false;
        return;
    }
    c.gate = true;
    match c.mode {
        1 | 2 | 3 | 5 => c.start_ns = now_ns, // rising gate retriggers / restarts
        0 | 4 => {
            let elapsed_ticks = (c.reload as u64).wrapping_sub(c.frozen as u64) & 0xFFFF;
            let elapsed_ns = elapsed_ticks * NS / FREQ_HZ;
            c.start_ns = now_ns.saturating_sub(elapsed_ns);
        }
        _ => {}
    }
}

#[derive(Default)]
struct State {
    ch: [Channel; 3],
    port61: u8,
}

/// Cloneable handle: the vCPU threads use the port interface, the timer
/// thread calls [`Pit::poll`].
#[derive(Clone)]
pub struct Pit {
    state: Arc<Mutex<State>>,
    irq: Arc<dyn IrqSink>,
    clock: Clock,
}

impl Pit {
    pub fn new(irq: Arc<dyn IrqSink>, clock: Clock) -> Pit {
        Pit { state: Arc::new(Mutex::new(State::default())), irq, clock }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Absolute host time of the next channel-0 event, or `u64::MAX`.
    pub fn next_deadline_ns(&self) -> u64 {
        let g = self.lock();
        let c = &g.ch[0];
        if !c.loaded {
            return u64::MAX;
        }
        let period = c.reload as u64 * NS / FREQ_HZ;
        match c.mode {
            2 | 3 => c.start_ns.saturating_add((c.fired_index + 1).saturating_mul(period)),
            0 | 4 if c.fired_index == 0 => c.start_ns.saturating_add(period),
            _ => u64::MAX,
        }
    }

    /// Called by the timer thread: raises IRQ0 when channel 0 has fired.
    pub fn poll(&self, now_ns: u64) {
        let mut fire = false;
        {
            let mut g = self.lock();
            let c = &mut g.ch[0];
            if !c.loaded {
                return;
            }
            let t = ticks(c, now_ns);
            match c.mode {
                2 | 3 => {
                    let idx = t / c.reload as u64;
                    if idx > c.fired_index {
                        // One interrupt even if the host was late; missed periods are skipped.
                        c.fired_index = idx;
                        fire = true;
                    }
                }
                0 | 4 => {
                    if c.fired_index == 0 && t >= c.reload as u64 {
                        c.fired_index = 1;
                        fire = true;
                    }
                }
                _ => {}
            }
        }
        if fire {
            self.irq.pulse_irq(2); // ISA IRQ0 is wired to IOAPIC pin 2
        }
    }
}

impl PortDevice for Pit {
    fn port_read(&mut self, port: u16, _size: u8) -> u32 {
        let now = (self.clock)();
        let mut g = self.lock();
        if port == 0x61 {
            let mut v = g.port61 & 0x0F;
            if (now / 15085) & 1 != 0 {
                v |= 0x10; // DRAM refresh toggle (~15 us)
            }
            if out(&g.ch[2], now) {
                v |= 0x20;
            }
            return v as u32;
        }
        if !(0x40..=0x42).contains(&port) {
            return 0xFF; // 0x43 is write-only
        }
        let c = &mut g.ch[(port - 0x40) as usize];
        if c.status_latched {
            c.status_latched = false;
            return c.status as u32;
        }
        let v = if c.latched { c.latch_value } else { count(c, now) };
        let o = match c.access {
            1 => {
                c.latched = false;
                v as u8
            }
            2 => {
                c.latched = false;
                (v >> 8) as u8
            }
            _ => {
                if c.read_lsb_next {
                    c.read_lsb_next = false;
                    v as u8
                } else {
                    c.read_lsb_next = true;
                    c.latched = false;
                    (v >> 8) as u8
                }
            }
        };
        o as u32
    }

    fn port_write(&mut self, port: u16, _size: u8, value: u32) {
        let now = (self.clock)();
        let mut g = self.lock();
        let v = value as u8;
        if port == 0x61 {
            g.port61 = v & 0x0F;
            set_gate(&mut g.ch[2], v & 1 != 0, now);
            return;
        }
        if port == 0x43 {
            let sel = (v >> 6) as usize;
            if sel == 3 {
                // read-back command
                for i in 0..3 {
                    if v & (2 << i) == 0 {
                        continue;
                    }
                    let c = &mut g.ch[i];
                    if v & 0x20 == 0 && !c.latched {
                        c.latched = true;
                        c.latch_value = count(c, now);
                        c.read_lsb_next = true;
                    }
                    if v & 0x10 == 0 && !c.status_latched {
                        c.status_latched = true;
                        c.status = (if out(c, now) { 0x80 } else { 0 })
                            | (if c.loaded { 0 } else { 0x40 })
                            | (c.access << 4)
                            | (c.mode << 1)
                            | c.bcd as u8;
                    }
                }
                return;
            }
            let c = &mut g.ch[sel];
            let access = (v >> 4) & 3;
            if access == 0 {
                // counter latch command
                if !c.latched {
                    c.latched = true;
                    c.latch_value = count(c, now);
                    c.read_lsb_next = true;
                }
                return;
            }
            c.access = access;
            c.mode = (v >> 1) & 7;
            if c.mode > 5 {
                c.mode -= 4; // 6,7 alias 2,3
            }
            c.bcd = v & 1 != 0;
            if c.bcd {
                trace_once!("pit-bcd", "PIT: BCD counting requested (unimplemented, using binary)");
            }
            c.loaded = false;
            c.write_lsb_next = true;
            c.read_lsb_next = true;
            c.latched = false;
            return;
        }
        if !(0x40..=0x42).contains(&port) {
            return;
        }
        let c = &mut g.ch[(port - 0x40) as usize];
        match c.access {
            1 => load(c, v as u32, now),
            2 => load(c, (v as u32) << 8, now),
            _ => {
                if c.write_lsb_next {
                    c.pending_lsb = v;
                    c.write_lsb_next = false;
                    if c.mode == 0 {
                        c.loaded = false; // mode 0 stops counting on LSB write
                    }
                } else {
                    c.write_lsb_next = true;
                    let lsb = c.pending_lsb as u32;
                    load(c, lsb | (v as u32) << 8, now);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FakeClock;

    struct Pulses(Mutex<Vec<(u32, bool)>>);
    impl IrqSink for Pulses {
        fn set_irq_level(&self, gsi: u32, level: bool) {
            self.0.lock().unwrap().push((gsi, level));
        }
    }

    fn setup() -> (Pit, FakeClock, Arc<Pulses>) {
        let clk = FakeClock::new(1_000_000);
        let irq = Arc::new(Pulses(Mutex::new(Vec::new())));
        (Pit::new(irq.clone(), clk.clock()), clk, irq)
    }

    fn read16(p: &mut Pit) -> u16 {
        let lo = p.port_read(0x42, 1) as u16;
        lo | (p.port_read(0x42, 1) as u16) << 8
    }

    #[test]
    fn channel2_mode0_output_goes_high_after_count() {
        let (mut p, clk, _) = setup();
        p.port_write(0x61, 1, 0x01); // gate on, speaker off
        p.port_write(0x43, 1, 0xB0); // ch2, lo/hi, mode 0
        let n = (FREQ_HZ / 100) as u32; // 10 ms
        p.port_write(0x42, 1, n & 0xFF);
        p.port_write(0x42, 1, n >> 8);
        assert_eq!(p.port_read(0x61, 1) & 0x20, 0);
        clk.advance(9_500_000);
        assert_eq!(p.port_read(0x61, 1) & 0x20, 0);
        clk.advance(1_000_000);
        assert_eq!(p.port_read(0x61, 1) & 0x20, 0x20);
    }

    #[test]
    fn latch_gives_consistent_count() {
        let (mut p, clk, _) = setup();
        p.port_write(0x61, 1, 0x01);
        p.port_write(0x43, 1, 0xB4); // ch2 mode 2
        p.port_write(0x42, 1, 0);
        p.port_write(0x42, 1, 0); // reload 65536
        clk.advance(1_000_000); // a count of 65536 reads back as 0, so start a little later
        p.port_write(0x43, 1, 0x80); // latch ch2
        let a = read16(&mut p);
        clk.advance(2_000_000);
        p.port_write(0x43, 1, 0x80);
        let b = read16(&mut p);
        let d = a.wrapping_sub(b);
        assert!(a > b && d > 2000 && d < 3200, "delta {d} (expect ~2386)");
        // the latched value stays frozen until read out
        p.port_write(0x43, 1, 0x80);
        clk.advance(5_000_000);
        let x = read16(&mut p);
        let y = read16(&mut p); // not latched any more: live count
        assert!(x > y);
    }

    #[test]
    fn channel0_1khz_pulses_irq0() {
        let (mut p, clk, irq) = setup();
        p.port_write(0x43, 1, 0x34); // ch0 mode 2
        let n = (FREQ_HZ / 1000) as u32;
        p.port_write(0x40, 1, n & 0xFF);
        p.port_write(0x40, 1, n >> 8);
        assert_ne!(p.next_deadline_ns(), u64::MAX);
        let end = clk.now() + 100_000_000;
        let mut pulses = 0;
        while clk.now() < end {
            let d = p.next_deadline_ns();
            // The deadline is truncated to whole ns, so look a tick later.
            clk.set(d + 1000);
            p.poll(d + 1000);
            pulses = irq.0.lock().unwrap().iter().filter(|e| e.1).count();
        }
        assert!((98..=101).contains(&pulses), "{pulses} pulses in 100 ms");
        assert!(irq.0.lock().unwrap().iter().all(|e| e.0 == 2));
    }

    #[test]
    fn late_poll_skips_missed_periods() {
        let (mut p, clk, irq) = setup();
        p.port_write(0x43, 1, 0x34);
        p.port_write(0x40, 1, 0xA9);
        p.port_write(0x40, 1, 0x04); // ~1 kHz
        clk.advance(50_000_000);
        p.poll(clk.now());
        assert_eq!(irq.0.lock().unwrap().iter().filter(|e| e.1).count(), 1);
    }

    #[test]
    fn mode0_one_shot_and_read_back_status() {
        let (mut p, clk, irq) = setup();
        p.port_write(0x43, 1, 0x30); // ch0 mode 0 lo/hi
        p.port_write(0x40, 1, 100);
        p.port_write(0x40, 1, 0);
        clk.advance(1_000_000);
        p.poll(clk.now());
        p.poll(clk.now());
        assert_eq!(irq.0.lock().unwrap().iter().filter(|e| e.1).count(), 1);
        assert_eq!(p.next_deadline_ns(), u64::MAX);
        p.port_write(0x43, 1, 0xE2); // read-back: status of ch0, no count
        let st = p.port_read(0x40, 1);
        assert_eq!(st & 0x80, 0x80, "OUT high after terminal count");
        assert_eq!(p.port_read(0x43, 1), 0xFF);
    }
}
