//! virtio-input (virtio spec 5.8). Two flavours: an absolute-coordinate
//! multi-touch screen (INPUT_PROP_DIRECT, so Android treats it as a touch
//! screen) and a keyboard. Events use Linux evdev codes.

use crate::virtio_pci::{lock_core, Core, Transport, VirtioDevice, VirtioPci};
use aetheron_core::GuestMemory;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const CFG_ID_NAME: u8 = 0x01;
const CFG_ID_SERIAL: u8 = 0x02;
const CFG_ID_DEVIDS: u8 = 0x03;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;
pub const BTN_TOUCH: u16 = 0x14A;
pub const KEY_APPSELECT: u16 = 580;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_SLOT: u16 = 0x2F;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
const PROP_DIRECT: u8 = 0x01;
pub const TOUCH_SLOTS: u32 = 10;
const MAX_PENDING: usize = 4096;
const CFG_SIZE: usize = 136;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputKind {
    Touchscreen,
    Keyboard,
}

/// One evdev event (`type`, `code`, `value`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputEvent {
    pub etype: u16,
    pub code: u16,
    pub value: i32,
}

impl InputEvent {
    pub fn new(etype: u16, code: u16, value: i32) -> InputEvent {
        InputEvent { etype, code, value }
    }
}

pub struct InputDev {
    kind: InputKind,
    abs_w: u32,
    abs_h: u32,
    name: &'static str,
    select: u8,
    subsel: u8,
    pending: VecDeque<InputEvent>,
}

pub type VirtioInput = VirtioPci<InputDev>;

impl VirtioPci<InputDev> {
    pub fn new_input(mem: Arc<dyn GuestMemory>, kind: InputKind, abs_width: u32, abs_height: u32) -> VirtioInput {
        let t = Transport::new(mem, 18, 0x098000, 2, 64, CFG_SIZE);
        let name = if kind == InputKind::Touchscreen { "Aetheron Touchscreen" } else { "Aetheron Keyboard" };
        let mut dev = InputDev { kind, abs_w: abs_width, abs_h: abs_height, name, select: 0, subsel: 0, pending: VecDeque::new() };
        let mut t = t;
        dev.refresh(&mut t);
        VirtioPci::new(t, dev)
    }

    pub fn host(&self) -> InputHost {
        InputHost(self.core())
    }
}

/// Host-side handle: injects events from any thread.
#[derive(Clone)]
pub struct InputHost(Arc<Mutex<Core<InputDev>>>);

impl InputHost {
    /// Queues a group of events (the caller includes EV_SYN). Dropped until the driver is ready.
    pub fn send(&self, events: &[InputEvent]) {
        let mut g = lock_core(&self.0);
        let Core { t, dev } = &mut *g;
        if !t.driver_ok() {
            return;
        }
        dev.pending.extend(events.iter().copied());
        while dev.pending.len() > MAX_PENDING {
            dev.pending.pop_front();
        }
        dev.pump(t);
    }
}

impl InputDev {
    /// Rebuilds the device-config window (virtio_input_config) for the current selectors.
    fn refresh(&self, t: &mut Transport) {
        let cfg = &mut t.device_config;
        cfg.iter_mut().for_each(|b| *b = 0);
        cfg[0] = self.select;
        cfg[1] = self.subsel;
        let mut size = 0usize;
        let touch = self.kind == InputKind::Touchscreen;
        {
            let u = &mut cfg[8..];
            let mut set_bit = |bit: usize| {
                u[bit / 8] |= 1 << (bit % 8);
                size = size.max(bit / 8 + 1);
            };
            match self.select {
                CFG_PROP_BITS => {
                    if touch {
                        set_bit(PROP_DIRECT as usize);
                    }
                }
                CFG_EV_BITS => {
                    if touch {
                        if self.subsel as u16 == EV_KEY {
                            set_bit(BTN_TOUCH as usize);
                        }
                        if self.subsel as u16 == EV_ABS {
                            for code in [ABS_X, ABS_Y, ABS_MT_SLOT, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_TRACKING_ID] {
                                set_bit(code as usize);
                            }
                        }
                    } else if self.subsel as u16 == EV_KEY {
                        for k in 1..=248 {
                            set_bit(k);
                        }
                        set_bit(KEY_APPSELECT as usize);
                    }
                }
                _ => {}
            }
        }
        let u = &mut cfg[8..];
        match self.select {
            CFG_ID_NAME => {
                let n = self.name.as_bytes();
                u[..n.len()].copy_from_slice(n);
                size = n.len();
            }
            CFG_ID_SERIAL => {
                let s: &[u8] = if touch { b"aetheron-touch-0" } else { b"aetheron-kbd-0" };
                u[..s.len()].copy_from_slice(s);
                size = s.len();
            }
            CFG_ID_DEVIDS => {
                // bustype BUS_VIRTUAL, vendor, product, version
                let ids = [0x0006u16, 0x1AF4, if touch { 0x0001 } else { 0x0002 }, 0x0001];
                for (i, v) in ids.iter().enumerate() {
                    u[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
                }
                size = 8;
            }
            CFG_ABS_INFO => {
                let code = self.subsel as u16;
                if touch && matches!(code, ABS_X | ABS_Y | ABS_MT_SLOT | ABS_MT_POSITION_X | ABS_MT_POSITION_Y | ABS_MT_TRACKING_ID) {
                    let max = match code {
                        ABS_X | ABS_MT_POSITION_X => self.abs_w.saturating_sub(1),
                        ABS_Y | ABS_MT_POSITION_Y => self.abs_h.saturating_sub(1),
                        ABS_MT_SLOT => TOUCH_SLOTS - 1,
                        _ => 65535,
                    };
                    // virtio_input_absinfo: min, max, fuzz, flat, res
                    u[4..8].copy_from_slice(&max.to_le_bytes());
                    size = 20;
                }
            }
            _ => {}
        }
        cfg[2] = size.min(128) as u8;
    }

    fn pump(&mut self, t: &mut Transport) {
        let mut any = false;
        while !self.pending.is_empty() {
            let Some(c) = t.pop_chain(0) else { break };
            let Some(e) = self.pending.pop_front() else { break };
            let mut ev = [0u8; 8];
            ev[0..2].copy_from_slice(&e.etype.to_le_bytes());
            ev[2..4].copy_from_slice(&e.code.to_le_bytes());
            ev[4..8].copy_from_slice(&e.value.to_le_bytes());
            let n = t.scatter_writable(&c, &ev, 0);
            t.push_used(0, c.head, n);
            any = true;
        }
        if any {
            t.notify_queue(0);
        }
    }
}

impl VirtioDevice for InputDev {
    fn on_queue_notify(&mut self, t: &mut Transport, q: u16) {
        if q == 0 {
            self.pump(t);
            return;
        }
        // statusq: LED state etc. from the guest; acknowledged
        let mut any = false;
        while let Some(c) = t.pop_chain(1) {
            t.push_used(1, c.head, 0);
            any = true;
        }
        if any {
            t.notify_queue(1);
        }
    }

    fn write_device_config(&mut self, t: &mut Transport, offset: u32, size: u8, value: u32) {
        for i in 0..size as u32 {
            let b = (value >> (8 * i)) as u8;
            match offset + i {
                0 => self.select = b,
                1 => self.subsel = b,
                _ => {}
            }
        }
        self.refresh(t);
    }

    fn on_reset(&mut self, _t: &mut Transport) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_pci::testutil::*;
    use aetheron_core::PciDevice;

    fn select(dev: &mut VirtioInput, sel: u8, sub: u8) -> (u8, Vec<u8>) {
        dev.bar_write(0x2000, 1, sel as u64);
        dev.bar_write(0x2001, 1, sub as u64);
        let size = dev.bar_read(0x2002, 1) as u8;
        let data = (0..size as u64).map(|i| dev.bar_read(0x2008 + i, 1) as u8).collect();
        (size, data)
    }

    fn bit(data: &[u8], b: usize) -> bool {
        data.get(b / 8).map_or(false, |x| x & (1 << (b % 8)) != 0)
    }

    #[test]
    fn touchscreen_config() {
        let mut dev = VirtioInput::new_input(mem(1 << 16), InputKind::Touchscreen, 720, 1280);
        let (_, name) = select(&mut dev, CFG_ID_NAME, 0);
        assert_eq!(name, b"Aetheron Touchscreen");
        let (_, serial) = select(&mut dev, CFG_ID_SERIAL, 0);
        assert_eq!(serial, b"aetheron-touch-0");
        let (n, ids) = select(&mut dev, CFG_ID_DEVIDS, 0);
        assert_eq!((n, ids), (8, vec![6, 0, 0xF4, 0x1A, 1, 0, 1, 0]));
        let (_, prop) = select(&mut dev, CFG_PROP_BITS, 0);
        assert_eq!(prop, vec![1 << PROP_DIRECT]);
        let (_, key) = select(&mut dev, CFG_EV_BITS, EV_KEY as u8);
        assert!(bit(&key, BTN_TOUCH as usize) && !bit(&key, 30));
        let (_, abs) = select(&mut dev, CFG_EV_BITS, EV_ABS as u8);
        for c in [ABS_X, ABS_Y, ABS_MT_SLOT, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_TRACKING_ID] {
            assert!(bit(&abs, c as usize), "abs bit {c:#x}");
        }
        assert!(!bit(&abs, 0x30));
        let max = |dev: &mut VirtioInput, code: u8| {
            let (n, d) = select(dev, CFG_ABS_INFO, code);
            assert_eq!(n, 20);
            u32::from_le_bytes([d[4], d[5], d[6], d[7]])
        };
        assert_eq!(max(&mut dev, ABS_X as u8), 719);
        assert_eq!(max(&mut dev, ABS_MT_POSITION_Y as u8), 1279);
        assert_eq!(max(&mut dev, ABS_MT_SLOT as u8), 9);
        assert_eq!(max(&mut dev, ABS_MT_TRACKING_ID as u8), 65535);
        assert_eq!(select(&mut dev, CFG_ABS_INFO, 0x10).0, 0);
        assert_eq!(select(&mut dev, 0x77, 0).0, 0, "unknown selector");
    }

    #[test]
    fn keyboard_config() {
        let mut dev = VirtioInput::new_input(mem(1 << 16), InputKind::Keyboard, 0, 0);
        let (_, name) = select(&mut dev, CFG_ID_NAME, 0);
        assert_eq!(name, b"Aetheron Keyboard");
        let (n, keys) = select(&mut dev, CFG_EV_BITS, EV_KEY as u8);
        assert_eq!(n, 73);
        assert!(bit(&keys, 1) && bit(&keys, 248) && bit(&keys, 580));
        assert!(!bit(&keys, 0) && !bit(&keys, 249));
        assert_eq!(select(&mut dev, CFG_PROP_BITS, 0).0, 0);
        assert_eq!(select(&mut dev, CFG_ABS_INFO, 0).0, 0);
    }

    #[test]
    fn events_flow_to_guest_buffers() {
        let m = mem(1 << 20);
        let mut dev = VirtioInput::new_input(m.clone(), InputKind::Touchscreen, 720, 1280);
        let host = dev.host();
        let ev = |t, c, v| InputEvent::new(t, c, v);
        host.send(&[ev(EV_KEY, BTN_TOUCH, 1)]); // before DRIVER_OK: dropped
        bring_up(&mut dev, 2, 8);
        let touch = [
            ev(EV_ABS, ABS_MT_SLOT, 0),
            ev(EV_ABS, ABS_MT_TRACKING_ID, 5),
            ev(EV_ABS, ABS_MT_POSITION_X, 100),
            ev(EV_ABS, ABS_MT_POSITION_Y, -2),
            ev(EV_KEY, BTN_TOUCH, 1),
            ev(EV_SYN, 0, 0),
        ];
        host.send(&touch); // no buffers yet: queued
        let mut ring = Ring::new(&m, 0);
        for i in 0..8u16 {
            ring.desc(i, 0x10_000 + 16 * i as u64, 8, 2, 0);
            ring.publish(i);
        }
        dev.bar_write(0x3000, 4, 0);
        assert_eq!(ring.used_idx(), 6);
        for (i, e) in touch.iter().enumerate() {
            assert_eq!(ring.used_elem(i as u16), (i as u32, 8));
            let mut b = [0u8; 8];
            m.read(0x10_000 + 16 * i as u64, &mut b);
            assert_eq!(u16::from_le_bytes([b[0], b[1]]), e.etype);
            assert_eq!(u16::from_le_bytes([b[2], b[3]]), e.code);
            assert_eq!(i32::from_le_bytes([b[4], b[5], b[6], b[7]]), e.value);
        }
        // later events use the remaining buffers immediately
        host.send(&[ev(EV_SYN, 0, 0)]);
        assert_eq!(ring.used_idx(), 7);

        // statusq is acknowledged
        let mut st = Ring::new(&m, 1);
        st.desc(0, 0x12_000, 8, 0, 0);
        st.publish(0);
        dev.bar_write(0x3004, 4, 1);
        assert_eq!(st.used_idx(), 1);
    }

    #[test]
    fn pending_events_are_capped() {
        let m = mem(1 << 16);
        let mut dev = VirtioInput::new_input(m, InputKind::Keyboard, 0, 0);
        bring_up(&mut dev, 2, 8);
        let host = dev.host();
        let batch: Vec<InputEvent> = (0..5000).map(|i| InputEvent::new(EV_KEY, 30, i & 1)).collect();
        host.send(&batch);
        assert_eq!(dev.lock().dev.pending.len(), MAX_PENDING);
    }
}
