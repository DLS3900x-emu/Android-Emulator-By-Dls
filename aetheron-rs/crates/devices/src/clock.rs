//! Host monotonic clock used by the timer devices. Injected so tests can run
//! on a fake clock instead of sleeping.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// Returns nanoseconds on a monotonic timeline.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Nanoseconds since the first call in this process.
pub fn host_now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

pub fn host_clock() -> Clock {
    Arc::new(host_now_ns)
}

/// A manually advanced clock (tests, replay).
#[derive(Clone, Default)]
pub struct FakeClock(Arc<AtomicU64>);

impl FakeClock {
    pub fn new(start_ns: u64) -> FakeClock {
        FakeClock(Arc::new(AtomicU64::new(start_ns)))
    }
    pub fn now(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    pub fn set(&self, ns: u64) {
        self.0.store(ns, Ordering::SeqCst);
    }
    pub fn advance(&self, ns: u64) {
        self.0.fetch_add(ns, Ordering::SeqCst);
    }
    pub fn clock(&self) -> Clock {
        let c = self.0.clone();
        Arc::new(move || c.load(Ordering::SeqCst))
    }
}
