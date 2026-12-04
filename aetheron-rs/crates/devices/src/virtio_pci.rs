//! Virtio 1.x "modern" PCI transport with split virtqueues and INTx.
//!
//! BAR0 layout (16 KiB): common config at 0x0000, ISR at 0x1000, device
//! config at 0x2000, notifications at 0x3000 + 4 * queue.
//!
//! A device is a [`VirtioDevice`] (queue handlers + device config) driven by
//! a [`Core`] (transport state + the device) behind `Arc<Mutex<..>>`.
//! [`VirtioPci`] is the PCI function wrapping that core; it owns the config
//! space (the bus needs plain `&[u8; 256]` access) and mirrors the two bits
//! of it the interrupt path needs (INTx disable, interrupt status).

use aetheron_core::pci::{bar2_base, bar2_base_valid, bar2_config_write, bar2_view, default_config_write, memory_enabled};
use aetheron_core::{le, trace, trace_once, GuestMemory, IrqSink, PciDevice};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub const FEATURE_VERSION_1: u64 = 1 << 32;
pub const BAR0_SIZE: u32 = 0x4000;

const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_ISR: u8 = 3;
const CAP_DEVICE: u8 = 4;
const CAP_SHARED_MEMORY: u8 = 8;
const COMMON_OFF: u32 = 0x0000;
const ISR_OFF: u64 = 0x1000;
const DEVICE_OFF: u64 = 0x2000;
const NOTIFY_OFF: u64 = 0x3000;
const NOTIFY_MULTIPLIER: u32 = 4;

/// Largest readable payload gathered from one chain (guards against absurd lengths).
const MAX_GATHER: usize = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtqBuffer {
    pub gpa: u64,
    pub len: u32,
    pub device_writable: bool,
}

#[derive(Clone, Debug, Default)]
pub struct VirtqChain {
    pub head: u16,
    pub bufs: Vec<VirtqBuffer>,
}

impl VirtqChain {
    /// Total size of the device-writable descriptors.
    pub fn writable_capacity(&self) -> u32 {
        self.bufs
            .iter()
            .filter(|b| b.device_writable)
            .fold(0u32, |a, b| a.saturating_add(b.len))
    }
}

#[derive(Default, Clone)]
struct Queue {
    size: u16,
    max_size: u16,
    msix_vector: u16,
    enabled: bool,
    desc: u64,
    driver: u64,
    device: u64,
    last_avail: u16,
    used_idx: u16,
}

/// The INTx output of one function: honours the command register's INTx
/// disable bit and mirrors the interrupt-status bit for config reads.
pub struct IntxLine {
    sink: Option<Arc<dyn IrqSink>>,
    gsi: u32,
    disabled: bool,
    status: Arc<AtomicBool>,
}

impl IntxLine {
    fn new(status: Arc<AtomicBool>) -> IntxLine {
        IntxLine { sink: None, gsi: 0, disabled: false, status }
    }
    pub fn set(&mut self, level: bool) {
        let level = level && !self.disabled;
        self.status.store(level, Ordering::SeqCst);
        if let Some(s) = &self.sink {
            s.set_irq_level(self.gsi, level);
        }
    }
}

enum CommonEvent {
    None,
    Reset,
    DriverOk,
}

/// Transport state and virtqueue helpers shared by every virtio device.
pub struct Transport {
    pub mem: Arc<dyn GuestMemory>,
    pub device_features: u64,
    pub device_config: Vec<u8>,
    pub config_generation: u8,
    virtio_id: u16,
    pci_class: u32,
    queues: Vec<Queue>,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    config_msix: u16,
    status: u8,
    isr: u8,
    intx: IntxLine,
}

impl Transport {
    pub fn new(
        mem: Arc<dyn GuestMemory>,
        virtio_id: u16,
        pci_class: u32,
        num_queues: u16,
        queue_size: u16,
        device_config_size: usize,
    ) -> Transport {
        let q = Queue { size: queue_size, max_size: queue_size, msix_vector: 0xFFFF, ..Queue::default() };
        Transport {
            mem,
            device_features: FEATURE_VERSION_1,
            device_config: vec![0; device_config_size],
            config_generation: 0,
            virtio_id,
            pci_class,
            queues: vec![q; num_queues as usize],
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            config_msix: 0xFFFF,
            status: 0,
            isr: 0,
            intx: IntxLine::new(Arc::new(AtomicBool::new(false))),
        }
    }

    pub fn driver_ok(&self) -> bool {
        self.status & 0x04 != 0
    }

    pub fn driver_features(&self) -> u64 {
        self.driver_features
    }

    pub fn num_queues(&self) -> u16 {
        self.queues.len() as u16
    }

    pub fn queue_ready(&self, q: u16) -> bool {
        self.queues.get(q as usize).map_or(false, |q| q.enabled) && self.driver_ok()
    }

    fn reset(&mut self) {
        self.status = 0;
        self.isr = 0;
        self.driver_features = 0;
        self.device_feature_select = 0;
        self.driver_feature_select = 0;
        self.queue_select = 0;
        self.config_msix = 0xFFFF;
        for q in &mut self.queues {
            q.size = q.max_size;
            q.enabled = false;
            q.desc = 0;
            q.driver = 0;
            q.device = 0;
            q.last_avail = 0;
            q.used_idx = 0;
            q.msix_vector = 0xFFFF;
        }
        self.intx.set(false);
    }

    /// Little-endian read from the plain device-config bytes.
    pub fn read_config_bytes(&self, offset: u32, size: u8) -> u64 {
        let (o, s) = (offset as usize, size.min(8) as usize);
        match self.device_config.get(o..o + s) {
            Some(b) => b.iter().enumerate().fold(0u64, |a, (i, &x)| a | (x as u64) << (8 * i)),
            None => 0,
        }
    }

    fn common_read(&self, off: u32) -> u32 {
        let q = self.queues.get(self.queue_select as usize);
        match off {
            0x00 => self.device_feature_select,
            0x04 => match self.device_feature_select {
                0 => self.device_features as u32,
                1 => (self.device_features >> 32) as u32,
                _ => 0,
            },
            0x08 => self.driver_feature_select,
            0x0C => match self.driver_feature_select {
                0 => self.driver_features as u32,
                1 => (self.driver_features >> 32) as u32,
                _ => 0,
            },
            0x10 => self.config_msix as u32,
            0x12 => self.queues.len() as u32,
            0x14 => self.status as u32,
            0x15 => self.config_generation as u32,
            0x16 => self.queue_select as u32,
            0x18 => q.map_or(0, |q| q.size as u32),
            0x1A => q.map_or(0xFFFF, |q| q.msix_vector as u32),
            0x1C => q.map_or(0, |q| q.enabled as u32),
            0x1E => q.map_or(0, |_| self.queue_select as u32),
            0x20 => q.map_or(0, |q| q.desc as u32),
            0x24 => q.map_or(0, |q| (q.desc >> 32) as u32),
            0x28 => q.map_or(0, |q| q.driver as u32),
            0x2C => q.map_or(0, |q| (q.driver >> 32) as u32),
            0x30 => q.map_or(0, |q| q.device as u32),
            0x34 => q.map_or(0, |q| (q.device >> 32) as u32),
            _ => 0,
        }
    }

    fn common_write(&mut self, off: u32, v: u32) -> CommonEvent {
        let sel = self.queue_select as usize;
        let lo = |r: &mut u64, v: u32| *r = (*r & 0xFFFF_FFFF_0000_0000) | v as u64;
        let hi = |r: &mut u64, v: u32| *r = (*r & 0xFFFF_FFFF) | (v as u64) << 32;
        match off {
            0x00 => self.device_feature_select = v,
            0x08 => self.driver_feature_select = v,
            0x0C => {
                if self.status & 0x08 == 0 {
                    match self.driver_feature_select {
                        0 => lo(&mut self.driver_features, v),
                        1 => hi(&mut self.driver_features, v),
                        _ => {}
                    }
                }
            }
            0x10 => self.config_msix = v as u16,
            0x14 => {
                let mut nv = v as u8;
                if nv == 0 {
                    self.reset();
                    return CommonEvent::Reset;
                }
                if nv & 0x08 != 0 && self.status & 0x08 == 0 {
                    // FEATURES_OK: only subsets of what is offered, and VERSION_1 is mandatory.
                    if self.driver_features & !self.device_features != 0 || self.driver_features & FEATURE_VERSION_1 == 0 {
                        trace!("virtio {:04x}: driver features 0x{:x} rejected", 0x1040 + self.virtio_id, self.driver_features);
                        nv &= !0x08;
                    }
                }
                let became_ok = nv & 0x04 != 0 && self.status & 0x04 == 0;
                self.status = nv;
                if became_ok {
                    return CommonEvent::DriverOk;
                }
            }
            0x16 => self.queue_select = v as u16,
            0x18 => {
                if let Some(q) = self.queues.get_mut(sel) {
                    if v != 0 && v <= q.max_size as u32 && v & (v - 1) == 0 {
                        q.size = v as u16;
                    }
                }
            }
            0x1A => {
                if let Some(q) = self.queues.get_mut(sel) {
                    q.msix_vector = v as u16;
                }
            }
            0x1C => {
                if let Some(q) = self.queues.get_mut(sel) {
                    if v == 1 {
                        q.enabled = true;
                        q.last_avail = 0;
                        q.used_idx = 0;
                    }
                }
            }
            0x20..=0x34 => {
                if let Some(q) = self.queues.get_mut(sel) {
                    match off {
                        0x20 => lo(&mut q.desc, v),
                        0x24 => hi(&mut q.desc, v),
                        0x28 => lo(&mut q.driver, v),
                        0x2C => hi(&mut q.driver, v),
                        0x30 => lo(&mut q.device, v),
                        0x34 => hi(&mut q.device, v),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        CommonEvent::None
    }

    /// Takes the next available descriptor chain, or `None` if there is none
    /// (or it is malformed, in which case it is dropped and logged once).
    pub fn pop_chain(&mut self, qi: u16) -> Option<VirtqChain> {
        if !self.queue_ready(qi) {
            return None;
        }
        let mem = self.mem.clone();
        let q = &mut self.queues[qi as usize];
        if q.size == 0 {
            return None;
        }
        let avail_idx = mem.read_u16(q.driver.wrapping_add(2))?;
        if avail_idx == q.last_avail {
            return None;
        }
        let slot = (q.last_avail % q.size) as u64;
        let head = mem.read_u16(q.driver.wrapping_add(4 + 2 * slot))?;
        q.last_avail = q.last_avail.wrapping_add(1);

        let mut chain = VirtqChain { head, bufs: Vec::new() };
        let mut idx = head;
        for _ in 0..q.size {
            if idx >= q.size {
                trace_once!("virtq-bad-desc", "virtio: descriptor index {} out of range", idx);
                return None;
            }
            let mut d = [0u8; 16];
            if !mem.read(q.desc.wrapping_add(16 * idx as u64), &mut d) {
                return None;
            }
            let flags = le::u16_at(&d, 12);
            if flags & 4 != 0 {
                trace_once!("virtq-indirect", "virtio: indirect descriptor used but not negotiated");
                return None;
            }
            chain.bufs.push(VirtqBuffer { gpa: le::u64_at(&d, 0), len: le::u32_at(&d, 8), device_writable: flags & 2 != 0 });
            if flags & 1 == 0 {
                return Some(chain);
            }
            idx = le::u16_at(&d, 14);
        }
        trace_once!("virtq-loop", "virtio: descriptor chain loop detected");
        None
    }

    pub fn push_used(&mut self, qi: u16, head: u16, written: u32) {
        let mem = self.mem.clone();
        let Some(q) = self.queues.get_mut(qi as usize) else { return };
        if q.size == 0 {
            return;
        }
        let mut elem = [0u8; 8];
        le::put_u32(&mut elem, 0, head as u32);
        le::put_u32(&mut elem, 4, written);
        mem.write(q.device.wrapping_add(4 + 8 * (q.used_idx % q.size) as u64), &elem);
        q.used_idx = q.used_idx.wrapping_add(1);
        mem.write_u16(q.device.wrapping_add(2), q.used_idx);
    }

    /// Raises the used-buffer interrupt unless the driver suppressed it.
    pub fn notify_queue(&mut self, qi: u16) {
        let Some(q) = self.queues.get(qi as usize) else { return };
        let flags = self.mem.read_u16(q.driver).unwrap_or(0);
        if flags & 1 != 0 {
            return; // VIRTQ_AVAIL_F_NO_INTERRUPT
        }
        self.isr |= 1;
        self.intx.set(true);
    }

    pub fn notify_config_change(&mut self) {
        self.config_generation = self.config_generation.wrapping_add(1);
        self.isr |= 2;
        self.intx.set(true);
    }

    /// Concatenates the device-readable descriptors.
    pub fn gather_readable(&self, c: &VirtqChain) -> Vec<u8> {
        let mut out = Vec::new();
        for b in c.bufs.iter().filter(|b| !b.device_writable) {
            if out.len() + b.len as usize > MAX_GATHER {
                trace_once!("virtq-gather-big", "virtio: readable payload larger than {} bytes ignored", MAX_GATHER);
                break;
            }
            let at = out.len();
            out.resize(at + b.len as usize, 0);
            if !self.mem.read(b.gpa, &mut out[at..]) {
                out.truncate(at);
            }
        }
        out
    }

    /// Copies `data` into the device-writable descriptors, first skipping
    /// `skip` bytes of writable space. Returns the bytes written.
    pub fn scatter_writable(&self, c: &VirtqChain, data: &[u8], skip: u32) -> u32 {
        let mut skip = skip;
        let mut done = 0usize;
        for b in c.bufs.iter().filter(|b| b.device_writable) {
            let mut off = 0u32;
            if skip > 0 {
                let s = skip.min(b.len);
                skip -= s;
                off = s;
                if off == b.len {
                    continue;
                }
            }
            let n = ((b.len - off) as usize).min(data.len() - done);
            if n == 0 {
                break;
            }
            self.mem.write(b.gpa.wrapping_add(off as u64), &data[done..done + n]);
            done += n;
        }
        done as u32
    }
}

/// Device-specific behaviour. Every method runs with the core locked.
pub trait VirtioDevice: Send {
    fn on_queue_notify(&mut self, t: &mut Transport, q: u16);
    fn read_device_config(&mut self, t: &mut Transport, offset: u32, size: u8) -> u64 {
        t.read_config_bytes(offset, size)
    }
    fn write_device_config(&mut self, _t: &mut Transport, _offset: u32, _size: u8, _value: u32) {}
    fn on_reset(&mut self, _t: &mut Transport) {}
    fn on_driver_ok(&mut self, _t: &mut Transport) {}
    /// Access inside the shared-memory BAR2 (offset relative to the BAR).
    fn bar2_read(&mut self, _t: &mut Transport, _offset: u64, _size: u8) -> u64 {
        0
    }
    fn bar2_write(&mut self, _t: &mut Transport, _offset: u64, _size: u8, _value: u64) {}
    /// BAR2 moved or decoding toggled; `base` is the guest address of BAR2, or 0 when it is not usable.
    fn on_bar2_changed(&mut self, _t: &mut Transport, _base: u64) {}
}

/// Transport plus device; what the host-side handles lock.
pub struct Core<D: VirtioDevice> {
    pub t: Transport,
    pub dev: D,
}

impl<D: VirtioDevice> Core<D> {
    pub fn bar_read(&mut self, offset: u64, size: u8) -> u64 {
        if offset < ISR_OFF {
            self.t.common_read(offset as u32) as u64
        } else if offset < DEVICE_OFF {
            if offset != ISR_OFF {
                return 0;
            }
            let v = self.t.isr;
            self.t.isr = 0; // read-to-clear, deasserts INTx
            self.t.intx.set(false);
            v as u64
        } else if offset < NOTIFY_OFF {
            self.dev.read_device_config(&mut self.t, (offset - DEVICE_OFF) as u32, size)
        } else {
            0
        }
    }

    pub fn bar_write(&mut self, offset: u64, size: u8, value: u64) {
        if offset < ISR_OFF {
            match self.t.common_write(offset as u32, value as u32) {
                CommonEvent::Reset => self.dev.on_reset(&mut self.t),
                CommonEvent::DriverOk => self.dev.on_driver_ok(&mut self.t),
                CommonEvent::None => {}
            }
        } else if (DEVICE_OFF..NOTIFY_OFF).contains(&offset) {
            self.dev.write_device_config(&mut self.t, (offset - DEVICE_OFF) as u32, size, value as u32);
        } else if offset >= NOTIFY_OFF {
            let q = (offset - NOTIFY_OFF) / NOTIFY_MULTIPLIER as u64;
            if q < self.t.queues.len() as u64 && self.t.driver_ok() {
                self.dev.on_queue_notify(&mut self.t, q as u16);
            }
        }
    }
}

fn add_capability(c: &mut [u8; 256], ptr: &mut u8, ty: u8, offset: u32, length: u32, extra: u32) {
    let len: u8 = if ty == CAP_NOTIFY { 20 } else { 16 };
    let p = *ptr as usize;
    c[p] = 0x09; // vendor-specific
    c[p + 1] = 0;
    c[p + 2] = len;
    c[p + 3] = ty;
    c[p + 4] = 0; // BAR0
    le::put_u32(c, p + 8, offset);
    le::put_u32(c, p + 12, length);
    if ty == CAP_NOTIFY {
        le::put_u32(c, p + 16, extra);
    }
    if *ptr != 0x40 {
        let mut q = 0x40usize;
        while c[q + 1] != 0 {
            q = c[q + 1] as usize;
        }
        c[q + 1] = *ptr;
    }
    *ptr += (len + 3) & !3;
}

/// Config-space write rules shared by all virtio functions: BAR0, command
/// (I/O, memory, bus master, INTx disable) and the cache/latency/interrupt
/// line bytes are writable, everything else is read-only.
/// Appends a shared-memory capability (virtio 1.2 4.1.4.7, `virtio_pci_cap64`,
/// cfg_type 8, 24 bytes) after the last capability in the list.
pub fn add_shared_memory_cap(c: &mut [u8; 256], bar: u8, shm_id: u8, offset: u64, length: u64) {
    let mut tail = 0x40usize;
    while c[tail + 1] != 0 {
        tail = c[tail + 1] as usize;
    }
    let p = tail + ((c[tail + 2] as usize + 3) & !3);
    c[p] = 0x09;
    c[p + 1] = 0;
    c[p + 2] = 24;
    c[p + 3] = CAP_SHARED_MEMORY;
    c[p + 4] = bar;
    c[p + 5] = shm_id;
    c[p + 6] = 0;
    c[p + 7] = 0;
    le::put_u32(c, p + 8, offset as u32);
    le::put_u32(c, p + 12, length as u32);
    le::put_u32(c, p + 16, (offset >> 32) as u32);
    le::put_u32(c, p + 20, (length >> 32) as u32);
    c[tail + 1] = p as u8;
}

pub fn config_write_rules(c: &mut [u8; 256], bar0_size: u32, offset: u16, size: u8, value: u32) {
    for i in 0..size as usize {
        let o = offset as usize + i;
        if o >= 256 {
            break;
        }
        let b = (value >> (8 * i)) as u8;
        match o {
            0x04 => c[o] = b & 0x07,
            0x05 => c[o] = b & 0x04,
            0x10..=0x13 => default_config_write(c, bar0_size, o as u16, 1, b as u32),
            0x0C | 0x0D | 0x3C => c[o] = b,
            _ => {}
        }
    }
}

/// Config read with the interrupt-status bit (status bit 3) patched in.
pub fn config_read_with_status(c: &[u8; 256], offset: u16, size: u8, int_status: bool) -> u32 {
    let (o, s) = (offset as usize, size as usize);
    if o + s > 256 {
        return 0xFFFF_FFFF;
    }
    let mut v = 0u32;
    for i in 0..s {
        let mut b = c[o + i];
        if o + i == 0x06 {
            b = if int_status { b | 0x08 } else { b & !0x08 };
        }
        v |= (b as u32) << (8 * i);
    }
    v
}

/// A virtio PCI function.
pub struct VirtioPci<D: VirtioDevice> {
    cfg: [u8; 256],
    core: Arc<Mutex<Core<D>>>,
    int_status: Arc<AtomicBool>,
    bar2_size: u64,
}

impl<D: VirtioDevice> VirtioPci<D> {
    pub fn new(mut t: Transport, dev: D) -> VirtioPci<D> {
        let did = 0x1040 + t.virtio_id;
        let mut c = [0u8; 256];
        c[0] = 0xF4;
        c[1] = 0x1A; // Red Hat / virtio
        le::put_u16(&mut c, 2, did);
        c[0x06] = 0x10; // capabilities list
        c[0x08] = 0x01; // revision 1 = modern
        c[0x09] = t.pci_class as u8;
        c[0x0A] = (t.pci_class >> 8) as u8;
        c[0x0B] = (t.pci_class >> 16) as u8;
        c[0x2C] = 0xF4;
        c[0x2D] = 0x1A;
        le::put_u16(&mut c, 0x2E, did);
        c[0x34] = 0x40;
        let mut ptr = 0x40u8;
        add_capability(&mut c, &mut ptr, CAP_COMMON, COMMON_OFF, 0x40, 0);
        add_capability(&mut c, &mut ptr, CAP_NOTIFY, NOTIFY_OFF as u32, 0x1000, NOTIFY_MULTIPLIER);
        add_capability(&mut c, &mut ptr, CAP_ISR, ISR_OFF as u32, 0x4, 0);
        add_capability(&mut c, &mut ptr, CAP_DEVICE, DEVICE_OFF as u32, 0x1000, 0);
        let int_status = Arc::new(AtomicBool::new(false));
        t.intx = IntxLine::new(int_status.clone());
        VirtioPci { cfg: c, core: Arc::new(Mutex::new(Core { t, dev })), int_status, bar2_size: 0 }
    }

    /// Adds a 64-bit prefetchable BAR2 of `size` bytes (a power of two) that is
    /// advertised as shared memory region `shm_id` covering the whole BAR.
    pub fn with_shared_memory(mut self, shm_id: u8, size: u64) -> Self {
        self.bar2_size = size;
        self.cfg[0x18] = 0x0C;
        add_shared_memory_cap(&mut self.cfg, 2, shm_id, 0, size);
        self
    }

    /// The shared core, for host-side handles (input injection, vsock streams ...).
    pub fn core(&self) -> Arc<Mutex<Core<D>>> {
        self.core.clone()
    }

    pub fn lock(&self) -> MutexGuard<'_, Core<D>> {
        lock_core(&self.core)
    }
}

/// Locks a core, recovering from poisoning (a panicking device thread must not wedge the VM).
pub fn lock_core<D: VirtioDevice>(c: &Mutex<Core<D>>) -> MutexGuard<'_, Core<D>> {
    c.lock().unwrap_or_else(|e| e.into_inner())
}

impl<D: VirtioDevice> PciDevice for VirtioPci<D> {
    fn config(&self) -> &[u8; 256] {
        &self.cfg
    }
    fn config_mut(&mut self) -> &mut [u8; 256] {
        &mut self.cfg
    }
    fn bar0_size(&self) -> u32 {
        BAR0_SIZE
    }
    fn bar_read(&mut self, offset: u64, size: u8) -> u64 {
        self.lock().bar_read(offset, size)
    }
    fn bar_write(&mut self, offset: u64, size: u8, value: u64) {
        self.lock().bar_write(offset, size, value)
    }
    fn bar2_size(&self) -> u64 {
        self.bar2_size
    }
    fn bar2_read(&mut self, offset: u64, size: u8) -> u64 {
        let mut g = self.lock();
        let Core { t, dev } = &mut *g;
        dev.bar2_read(t, offset, size)
    }
    fn bar2_write(&mut self, offset: u64, size: u8, value: u64) {
        let mut g = self.lock();
        let Core { t, dev } = &mut *g;
        dev.bar2_write(t, offset, size, value)
    }
    fn on_bar2_changed(&mut self) {
        let base = bar2_base(&self.cfg);
        let usable = memory_enabled(&self.cfg) && bar2_base_valid(base, self.bar2_size);
        let mut g = self.lock();
        let Core { t, dev } = &mut *g;
        dev.on_bar2_changed(t, if usable { base } else { 0 });
    }
    fn set_irq(&mut self, sink: Arc<dyn IrqSink>, gsi: u32) {
        let mut g = self.lock();
        g.t.intx.sink = Some(sink);
        g.t.intx.gsi = gsi;
    }
    fn config_write(&mut self, offset: u16, size: u8, value: u32) {
        let before = bar2_view(&self.cfg);
        config_write_rules(&mut self.cfg, BAR0_SIZE, offset, size, value);
        if self.bar2_size != 0 {
            bar2_config_write(&mut self.cfg, self.bar2_size, offset, size, value);
            if bar2_view(&self.cfg) != before {
                self.on_bar2_changed();
            }
        }
        let disabled = self.cfg[5] & 0x04 != 0;
        self.lock().t.intx.disabled = disabled;
    }
    fn config_read(&self, offset: u16, size: u8) -> u32 {
        config_read_with_status(&self.cfg, offset, size, self.int_status.load(Ordering::SeqCst))
    }
}

/// Test helpers shared by the device test modules.
#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use aetheron_core::VecMemory;

    pub struct RecordingIrq(pub Mutex<Vec<(u32, bool)>>);
    impl RecordingIrq {
        pub fn new() -> Arc<RecordingIrq> {
            Arc::new(RecordingIrq(Mutex::new(Vec::new())))
        }
        pub fn last_level(&self, gsi: u32) -> Option<bool> {
            self.0.lock().unwrap().iter().rev().find(|e| e.0 == gsi).map(|e| e.1)
        }
        pub fn clear(&self) {
            self.0.lock().unwrap().clear();
        }
    }
    impl IrqSink for RecordingIrq {
        fn set_irq_level(&self, gsi: u32, level: bool) {
            self.0.lock().unwrap().push((gsi, level));
        }
    }

    pub fn mem(size: usize) -> Arc<VecMemory> {
        Arc::new(VecMemory::new(size))
    }

    pub const DESC: u64 = 0x1000;
    pub const AVAIL: u64 = 0x2000;
    pub const USED: u64 = 0x3000;
    pub const QSTRIDE: u64 = 0x4000;

    /// Negotiates VERSION_1, programs queue `q` with `size` entries at a
    /// per-queue region and sets DRIVER_OK on the last call.
    pub fn bring_up(dev: &mut dyn PciDevice, num_queues: u16, size: u16) {
        dev.bar_write(0x14, 1, 0x03);
        dev.bar_write(0x08, 4, 1);
        dev.bar_write(0x0C, 4, 1); // VERSION_1
        dev.bar_write(0x14, 1, 0x0B);
        assert_eq!(dev.bar_read(0x14, 1) & 0x08, 0x08, "features accepted");
        for q in 0..num_queues {
            dev.bar_write(0x16, 2, q as u64);
            dev.bar_write(0x18, 2, size as u64);
            let base = q as u64 * QSTRIDE;
            dev.bar_write(0x20, 4, DESC + base);
            dev.bar_write(0x24, 4, 0);
            dev.bar_write(0x28, 4, AVAIL + base);
            dev.bar_write(0x30, 4, USED + base);
            dev.bar_write(0x1C, 2, 1);
        }
        dev.bar_write(0x14, 1, 0x0F);
    }

    pub struct Ring {
        pub mem: Arc<VecMemory>,
        pub q: u16,
        pub avail_idx: u16,
    }

    impl Ring {
        pub fn new(mem: &Arc<VecMemory>, q: u16) -> Ring {
            Ring { mem: mem.clone(), q, avail_idx: 0 }
        }
        fn base(&self) -> u64 {
            self.q as u64 * QSTRIDE
        }
        pub fn desc(&self, i: u16, gpa: u64, len: u32, flags: u16, next: u16) {
            let mut d = [0u8; 16];
            le::put_u64(&mut d, 0, gpa);
            le::put_u32(&mut d, 8, len);
            le::put_u16(&mut d, 12, flags);
            le::put_u16(&mut d, 14, next);
            assert!(self.mem.write(DESC + self.base() + 16 * i as u64, &d));
        }
        pub fn publish(&mut self, head: u16) {
            let slot = self.avail_idx as u64 % 8;
            self.mem.write_u16(AVAIL + self.base() + 4 + 2 * slot, head);
            self.avail_idx += 1;
            self.mem.write_u16(AVAIL + self.base() + 2, self.avail_idx);
        }
        pub fn used_idx(&self) -> u16 {
            self.mem.read_u16(USED + self.base() + 2).unwrap()
        }
        pub fn used_elem(&self, i: u16) -> (u32, u32) {
            let a = USED + self.base() + 4 + 8 * i as u64;
            (self.mem.read_u32(a).unwrap(), self.mem.read_u32(a + 4).unwrap())
        }
    }
}
