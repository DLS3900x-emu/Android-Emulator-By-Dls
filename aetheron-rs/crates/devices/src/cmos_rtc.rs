//! MC146818-compatible CMOS RTC + NVRAM (ports 0x70/0x71).
//!
//! Time comes from the host's UTC clock; when the guest sets it, the
//! difference is kept as an offset (like a battery-backed RTC). Periodic,
//! alarm and update interrupts are not implemented and logged when enabled.

use aetheron_core::{trace_once, PortDevice};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// Returns the host time as (unix seconds, nanoseconds within the second).
pub type WallClock = Arc<dyn Fn() -> (i64, u32) + Send + Sync>;

pub fn system_wall_clock() -> WallClock {
    Arc::new(|| match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => (-(e.duration().as_secs() as i64), 0),
    })
}

/// Broken-down UTC time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Civil {
    pub year: i64,
    pub month: i64, // 1..=12
    pub day: i64,   // 1..=31
    pub hour: i64,
    pub min: i64,
    pub sec: i64,
    pub wday: i64, // 0 = Sunday
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_unix(t: i64) -> Civil {
    let days = t.div_euclid(86400);
    let rem = t.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    Civil { year, month, day, hour: rem / 3600, min: rem % 3600 / 60, sec: rem % 60, wday: (days + 4).rem_euclid(7) }
}

/// Like `timegm`: out-of-range fields are normalised by arithmetic.
pub fn unix_from_civil(c: &Civil) -> i64 {
    let m0 = c.month - 1;
    let y = c.year + m0.div_euclid(12);
    let m = m0.rem_euclid(12) + 1;
    (days_from_civil(y, m, 1) + c.day - 1) * 86400 + c.hour * 3600 + c.min * 60 + c.sec
}

struct State {
    index: u8,
    ram: [u8; 128],
    offset_seconds: i64,
}

#[derive(Clone)]
pub struct CmosRtc {
    state: Arc<Mutex<State>>,
    wall: WallClock,
}

impl CmosRtc {
    pub fn new() -> CmosRtc {
        CmosRtc::with_clock(system_wall_clock())
    }

    pub fn with_clock(wall: WallClock) -> CmosRtc {
        let mut ram = [0u8; 128];
        ram[0x0A] = 0x26; // 32.768 kHz time base, 1024 Hz rate select
        ram[0x0B] = 0x02; // 24-hour mode, BCD
        ram[0x0D] = 0x80; // valid RAM and time
        CmosRtc { state: Arc::new(Mutex::new(State { index: 0, ram, offset_seconds: 0 })), wall }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stores the memory-size fields BIOSes normally put in CMOS.
    pub fn set_memory_size(&self, low_bytes: u64, high_bytes: u64) {
        let mut g = self.lock();
        let above16 = (if low_bytes > 16 << 20 { (low_bytes - (16 << 20)) >> 16 } else { 0 }).min(0xFFFF);
        g.ram[0x34] = above16 as u8;
        g.ram[0x35] = (above16 >> 8) as u8;
        let above4g = high_bytes >> 16;
        g.ram[0x5B] = above4g as u8;
        g.ram[0x5C] = (above4g >> 8) as u8;
        g.ram[0x5D] = (above4g >> 16) as u8;
    }

    /// Current guest time (host UTC plus the guest's offset), unix seconds.
    pub fn guest_unix_seconds(&self) -> i64 {
        let g = self.lock();
        (self.wall)().0 + g.offset_seconds
    }

    fn to_reg(ram: &[u8; 128], v: i64) -> u8 {
        if ram[0x0B] & 0x04 != 0 {
            v as u8
        } else {
            (((v / 10) << 4) | (v % 10)) as u8
        }
    }

    fn from_reg(ram: &[u8; 128], v: u8) -> i64 {
        if ram[0x0B] & 0x04 != 0 {
            v as i64
        } else {
            ((v >> 4) * 10 + (v & 0x0F)) as i64
        }
    }

    fn read_time_reg(&self, g: &State, index: u8) -> u8 {
        let t = (self.wall)().0 + g.offset_seconds;
        let c = civil_from_unix(t);
        let ram = &g.ram;
        match index {
            0x00 => Self::to_reg(ram, c.sec),
            0x02 => Self::to_reg(ram, c.min),
            0x04 => {
                if ram[0x0B] & 0x02 != 0 {
                    return Self::to_reg(ram, c.hour);
                }
                let pm = c.hour >= 12;
                let mut h = c.hour % 12;
                if h == 0 {
                    h = 12;
                }
                Self::to_reg(ram, h) | if pm { 0x80 } else { 0 }
            }
            0x06 => Self::to_reg(ram, c.wday + 1),
            0x07 => Self::to_reg(ram, c.day),
            0x08 => Self::to_reg(ram, c.month),
            0x09 => Self::to_reg(ram, c.year.rem_euclid(100)),
            0x32 => Self::to_reg(ram, c.year.div_euclid(100)),
            _ => ram[index as usize & 0x7F],
        }
    }

    fn write_time_reg(&self, g: &mut State, index: u8, v: u8) {
        let host = (self.wall)().0;
        let mut c = civil_from_unix(host + g.offset_seconds);
        let ram = &g.ram;
        match index {
            0x00 => c.sec = Self::from_reg(ram, v),
            0x02 => c.min = Self::from_reg(ram, v),
            0x04 => {
                if ram[0x0B] & 0x02 != 0 {
                    c.hour = Self::from_reg(ram, v);
                } else {
                    let h = Self::from_reg(ram, v & 0x7F) % 12;
                    c.hour = h + if v & 0x80 != 0 { 12 } else { 0 };
                }
            }
            0x07 => c.day = Self::from_reg(ram, v),
            0x08 => c.month = Self::from_reg(ram, v),
            0x09 => c.year = c.year.div_euclid(100) * 100 + Self::from_reg(ram, v),
            0x32 => c.year = Self::from_reg(ram, v) * 100 + c.year.rem_euclid(100),
            _ => return,
        }
        g.offset_seconds = unix_from_civil(&c) - host;
    }
}

impl Default for CmosRtc {
    fn default() -> Self {
        CmosRtc::new()
    }
}

impl PortDevice for CmosRtc {
    fn port_read(&mut self, port: u16, _size: u8) -> u32 {
        let mut g = self.lock();
        if port == 0x70 {
            return 0xFF; // index register is write-only
        }
        let idx = g.index;
        let v = match idx {
            0x00 | 0x02 | 0x04 | 0x06 | 0x07 | 0x08 | 0x09 | 0x32 => self.read_time_reg(&g, idx),
            0x0A => {
                // Update-in-progress is set for the last ~244 us before each second.
                let uip = (self.wall)().1 >= 1_000_000_000 - 244_000;
                (g.ram[0x0A] & 0x7F) | if uip { 0x80 } else { 0 }
            }
            0x0C => {
                let v = g.ram[0x0C];
                g.ram[0x0C] = 0; // reading clears interrupt flags
                v
            }
            _ => g.ram[idx as usize & 0x7F],
        };
        v as u32
    }

    fn port_write(&mut self, port: u16, _size: u8, value: u32) {
        let mut g = self.lock();
        let v = value as u8;
        if port == 0x70 {
            g.index = v & 0x7F; // bit 7 is the NMI mask
            return;
        }
        let idx = g.index;
        match idx {
            0x00 | 0x02 | 0x04 | 0x07 | 0x08 | 0x09 | 0x32 => self.write_time_reg(&mut g, idx, v),
            0x0B => {
                g.ram[0x0B] = v;
                if v & 0x70 != 0 {
                    trace_once!(
                        "rtc-irq",
                        "RTC: guest enabled periodic/alarm/update interrupts (reg B=0x{:02x}) - UNIMPLEMENTED, no IRQ8 will be generated",
                        v
                    );
                }
            }
            0x0C | 0x0D => {}
            _ => g.ram[idx as usize] = v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn fixed(t: i64) -> (CmosRtc, Arc<AtomicI64>) {
        let now = Arc::new(AtomicI64::new(t));
        let n = now.clone();
        (CmosRtc::with_clock(Arc::new(move || (n.load(Ordering::SeqCst), 0))), now)
    }

    fn rd(r: &mut CmosRtc, i: u8) -> u8 {
        r.port_write(0x70, 1, i as u32);
        r.port_read(0x71, 1) as u8
    }

    fn wr(r: &mut CmosRtc, i: u8, v: u8) {
        r.port_write(0x70, 1, i as u32);
        r.port_write(0x71, 1, v as u32);
    }

    // 2024-02-29 13:45:10 UTC, a Thursday.
    const T: i64 = 1_709_214_310;

    #[test]
    fn civil_round_trip() {
        let c = civil_from_unix(T);
        assert_eq!((c.year, c.month, c.day, c.hour, c.min, c.sec, c.wday), (2024, 2, 29, 13, 45, 10, 4));
        assert_eq!(unix_from_civil(&c), T);
        assert_eq!(civil_from_unix(0).year, 1970);
        assert_eq!(civil_from_unix(-1).year, 1969);
        // month 14 of 2024 is February 2025
        let feb25 = Civil { year: 2025, month: 2, day: 1, hour: 0, min: 0, sec: 0, wday: 0 };
        let over = Civil { year: 2024, month: 14, ..feb25 };
        assert_eq!(unix_from_civil(&over), unix_from_civil(&feb25));
    }

    #[test]
    fn bcd_24h_time_registers() {
        let (mut r, _) = fixed(T);
        assert_eq!(rd(&mut r, 0x00), 0x10);
        assert_eq!(rd(&mut r, 0x02), 0x45);
        assert_eq!(rd(&mut r, 0x04), 0x13);
        assert_eq!(rd(&mut r, 0x06), 5);
        assert_eq!(rd(&mut r, 0x07), 0x29);
        assert_eq!(rd(&mut r, 0x08), 0x02);
        assert_eq!(rd(&mut r, 0x09), 0x24);
        assert_eq!(rd(&mut r, 0x32), 0x20);
        assert_eq!(rd(&mut r, 0x0D), 0x80);
    }

    #[test]
    fn binary_12h_mode() {
        let (mut r, _) = fixed(T);
        wr(&mut r, 0x0B, 0x04); // binary, 12 hour
        assert_eq!(rd(&mut r, 0x04), 1 | 0x80); // 1 PM
        assert_eq!(rd(&mut r, 0x09), 24);
    }

    #[test]
    fn guest_writes_become_an_offset() {
        let (mut r, now) = fixed(T);
        wr(&mut r, 0x04, 0x08); // set hour to 08
        assert_eq!(rd(&mut r, 0x04), 0x08);
        assert_eq!(r.guest_unix_seconds(), T - 5 * 3600);
        now.fetch_add(60, Ordering::SeqCst); // host time moves on, the offset stays
        assert_eq!(rd(&mut r, 0x02), 0x46);
    }

    #[test]
    fn memory_size_and_nvram() {
        let (mut r, _) = fixed(0);
        r.set_memory_size(3 << 30, 5 << 30); // 5 GiB above 4 GiB = 0x14000 units
        let above16 = (((3u64 << 30) - (16 << 20)) >> 16) as u16;
        assert_eq!(rd(&mut r, 0x34), above16 as u8);
        assert_eq!(rd(&mut r, 0x35), (above16 >> 8) as u8);
        assert_eq!(rd(&mut r, 0x5B), 0x00);
        assert_eq!(rd(&mut r, 0x5C), 0x40);
        assert_eq!(rd(&mut r, 0x5D), 0x01);
        wr(&mut r, 0x40, 0xAB);
        assert_eq!(rd(&mut r, 0x40), 0xAB);
        wr(&mut r, 0x0D, 0); // read-only
        assert_eq!(rd(&mut r, 0x0D), 0x80);
        assert_eq!(r.port_read(0x70, 1), 0xFF);
        wr(&mut r, 0x0B, 0x42); // periodic enable: logged, no panic
    }
}
