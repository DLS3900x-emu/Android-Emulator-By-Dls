//! Key mapping: keyboard keys act as fingers on the Android touch screen. Each
//! held key is its own finger (multi-touch slot), so a joystick and several
//! buttons work at the same time.
//!
//! ```text
//! tap    <key> <x> <y>             finger down while the key is held
//! repeat <key> <x> <y>             taps again and again while the key is held
//! swipe  <key> <x> <y> <x2> <y2>   one swipe from the first to the second spot
//! dpad   on|off <up> <left> <down> <right> <x> <y> <radius>
//! ```
//!
//! Coordinates are fractions of the screen (0..1); the joystick radius is a
//! fraction of the screen height.

use std::collections::BTreeMap;

/// `down = true`: finger down, or moved if the slot is already down.
pub type TouchFn<'a> = &'a mut dyn FnMut(i32, bool, f32, f32);

pub const MOUSE_SLOT: i32 = 0;
pub const DPAD_SLOT: i32 = 1;
pub const FIRST_SLOT: i32 = 2;
pub const SLOTS: i32 = 10;
pub const REPEAT_HALF_MS: u64 = 45;
pub const SWIPE_MS: u64 = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemType {
    Tap,
    Repeat,
    Swipe,
}

#[derive(Clone, Copy, Debug)]
pub struct Item {
    pub kind: ItemType,
    /// 0: no key assigned yet.
    pub vk: u32,
    pub x: f32,
    pub y: f32,
    /// Swipe end.
    pub x2: f32,
    pub y2: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct Dpad {
    pub enabled: bool,
    pub up: u32,
    pub left: u32,
    pub down: u32,
    pub right: u32,
    pub x: f32,
    pub y: f32,
    pub radius: f32,
}

impl Default for Dpad {
    fn default() -> Self {
        Dpad {
            enabled: false,
            up: b'W' as u32,
            left: b'A' as u32,
            down: b'S' as u32,
            right: b'D' as u32,
            x: 0.15,
            y: 0.72,
            radius: 0.10,
        }
    }
}

struct Held {
    slot: i32,
    t0: u64,
    down: bool,
    item: Item,
}

pub struct KeyMapper {
    pub enabled: bool,
    pub hints: bool,
    /// Of the on-screen hints.
    pub opacity: f32,
    /// Screen width / height; keeps the joystick circle round.
    pub aspect: f32,
    pub items: Vec<Item>,
    pub dpad: Dpad,
    dpad_state: u8, // bit 0 up, 1 left, 2 down, 3 right
    held: BTreeMap<u32, Held>,
}

impl Default for KeyMapper {
    fn default() -> Self {
        KeyMapper {
            enabled: true,
            hints: true,
            opacity: 0.7,
            aspect: 16.0 / 9.0,
            items: Vec::new(),
            dpad: Dpad::default(),
            dpad_state: 0,
            held: BTreeMap::new(),
        }
    }
}

// Windows virtual-key codes, kept numeric so this builds on any OS.
const NAMED: [(&str, u32); 12] = [
    ("SPACE", 0x20),
    ("SHIFT", 0x10),
    ("CTRL", 0x11),
    ("ALT", 0x12),
    ("TAB", 0x09),
    ("ENTER", 0x0D),
    ("LEFT", 0x25),
    ("UP", 0x26),
    ("RIGHT", 0x27),
    ("DOWN", 0x28),
    ("CAPS", 0x14),
    ("BACKSPACE", 0x08),
];

fn clamp01(v: f32) -> f32 {
    if v < 0.0 {
        0.0
    } else if v > 1.0 {
        1.0
    } else {
        v
    }
}

fn num(tok: Option<&str>) -> Option<f32> {
    tok?.parse::<f32>().ok().filter(|v| v.is_finite())
}

impl KeyMapper {
    pub fn key_name(vk: u32) -> String {
        if (b'A' as u32..=b'Z' as u32).contains(&vk) || (b'0' as u32..=b'9' as u32).contains(&vk) {
            return char::from(vk as u8).to_string();
        }
        if (0x70..=0x7B).contains(&vk) {
            return format!("F{}", vk - 0x70 + 1);
        }
        for (n, v) in NAMED {
            if v == vk {
                return n.to_string();
            }
        }
        format!("#{vk}")
    }

    /// 0 if unknown.
    pub fn key_from_name(raw: &str) -> u32 {
        let s = raw.to_ascii_uppercase();
        let b = s.as_bytes();
        if b.len() == 1 && (b[0].is_ascii_uppercase() || b[0].is_ascii_digit()) {
            return b[0] as u32;
        }
        if b.len() >= 2 && b[0] == b'F' && (b'1'..=b'9').contains(&b[1]) {
            let n = leading_int(&s[1..]);
            if (1..=12).contains(&n) {
                return 0x70 + n as u32 - 1;
            }
        }
        if let Some((_, v)) = NAMED.iter().find(|(n, _)| *n == s) {
            return *v;
        }
        if b.len() > 1 && b[0] == b'#' {
            let n = leading_int(&s[1..]);
            if n > 0 && n < 256 {
                return n as u32;
            }
        }
        0
    }

    fn is_dpad_key(&self, vk: u32) -> bool {
        self.dpad.enabled && (vk == self.dpad.up || vk == self.dpad.left || vk == self.dpad.down || vk == self.dpad.right)
    }

    /// Returns the new item's index.
    pub fn add_item(&mut self, kind: ItemType, x: f32, y: f32) -> usize {
        let (x, y) = (clamp01(x), clamp01(y));
        // A swipe starts out pointing right (or left when there is no room).
        let x2 = if x <= 0.8 { x + 0.15 } else { x - 0.15 };
        self.items.push(Item { kind, vk: 0, x, y, x2, y2: y });
        self.items.len() - 1
    }

    /// Gives the item a key, taking it away from any other item. Returns the
    /// item's index afterwards, or `None` if the index is invalid, the key is 0
    /// or the key belongs to the joystick.
    pub fn assign_key(&mut self, index: usize, vk: u32) -> Option<usize> {
        if index >= self.items.len() || vk == 0 || self.is_dpad_key(vk) {
            return None;
        }
        let mut index = index;
        for i in (0..self.items.len()).rev() {
            if i == index || self.items[i].vk != vk {
                continue;
            }
            self.items.remove(i);
            if i < index {
                index -= 1;
            }
        }
        self.items[index].vk = vk;
        Some(index)
    }

    pub fn parse(&mut self, text: &str) {
        self.items.clear();
        self.dpad = Dpad::default();
        self.enabled = true;
        self.hints = true;
        self.opacity = 0.7;
        for raw in text.lines() {
            let mut line = raw;
            // '#' starts a comment unless it is a "#<number>" key name
            if let Some(h) = line.find('#') {
                let next = line.as_bytes().get(h + 1).copied();
                if !matches!(next, Some(b'0'..=b'9')) {
                    line = &line[..h];
                }
            }
            let mut ls = line.split_whitespace();
            let Some(word) = ls.next() else { continue };
            match word {
                "enabled" | "hints" => {
                    let on = ls.next() == Some("on");
                    if word == "enabled" {
                        self.enabled = on;
                    } else {
                        self.hints = on;
                    }
                }
                "opacity" => {
                    if let Some(v) = num(ls.next()) {
                        self.opacity = v.clamp(0.2, 1.0);
                    }
                }
                "tap" | "repeat" | "swipe" => {
                    let key = ls.next();
                    let (Some(key), Some(x), Some(y)) = (key, num(ls.next()), num(ls.next())) else { continue };
                    let vk = Self::key_from_name(key);
                    if vk == 0 {
                        continue;
                    }
                    let kind = match word {
                        "tap" => ItemType::Tap,
                        "repeat" => ItemType::Repeat,
                        _ => ItemType::Swipe,
                    };
                    let mut end = (0.0, 0.0);
                    if kind == ItemType::Swipe {
                        let (Some(x2), Some(y2)) = (num(ls.next()), num(ls.next())) else { continue };
                        end = (x2, y2);
                    }
                    let idx = self.add_item(kind, x, y);
                    match self.assign_key(idx, vk) {
                        None => {
                            self.items.pop(); // the key is one of the joystick's
                        }
                        Some(i) => {
                            if kind == ItemType::Swipe {
                                self.items[i].x2 = clamp01(end.0);
                                self.items[i].y2 = clamp01(end.1);
                            }
                        }
                    }
                }
                "dpad" => {
                    let on = ls.next();
                    let k: Vec<&str> = ls.by_ref().take(4).collect();
                    let (x, y, r) = (num(ls.next()), num(ls.next()), num(ls.next()));
                    if let (Some(on), 4, Some(x), Some(y), Some(r)) = (on, k.len(), x, y, r) {
                        let v: Vec<u32> = k.iter().map(|s| Self::key_from_name(s)).collect();
                        if v.iter().all(|&c| c != 0) && r > 0.0 {
                            self.dpad = Dpad {
                                enabled: on == "on",
                                up: v[0],
                                left: v[1],
                                down: v[2],
                                right: v[3],
                                x: clamp01(x),
                                y: clamp01(y),
                                radius: r.min(0.4),
                            };
                        }
                    }
                }
                _ => {}
            }
        }
        // A key cannot be both a joystick direction and a control.
        let dpad = self.dpad;
        let enabled = dpad.enabled;
        self.items.retain(|it| {
            !(enabled && (it.vk == dpad.up || it.vk == dpad.left || it.vk == dpad.down || it.vk == dpad.right))
        });
    }

    pub fn serialize(&self) -> String {
        let onoff = |b: bool| if b { "on" } else { "off" };
        let mut out = String::from(
            "# Aetheron key mapping. Edit here or in the controls editor (keyboard button in the sidebar).\n\
             # tap|repeat <key> <x> <y>    swipe <key> <x> <y> <x2> <y2>\n\
             # dpad on|off <up> <left> <down> <right> <x> <y> <radius>\n",
        );
        out += &format!("enabled {}\nhints {}\nopacity {:.2}\n", onoff(self.enabled), onoff(self.hints), self.opacity);
        let d = &self.dpad;
        out += &format!(
            "dpad {} {} {} {} {} {:.3} {:.3} {:.3}\n",
            onoff(d.enabled),
            Self::key_name(d.up),
            Self::key_name(d.left),
            Self::key_name(d.down),
            Self::key_name(d.right),
            d.x,
            d.y,
            d.radius
        );
        for t in &self.items {
            if t.vk == 0 {
                continue;
            }
            let name = Self::key_name(t.vk);
            match t.kind {
                ItemType::Swipe => {
                    out += &format!("swipe {name} {:.3} {:.3} {:.3} {:.3}\n", t.x, t.y, t.x2, t.y2);
                }
                ItemType::Tap => out += &format!("tap {name} {:.3} {:.3}\n", t.x, t.y),
                ItemType::Repeat => out += &format!("repeat {name} {:.3} {:.3}\n", t.x, t.y),
            }
        }
        out
    }

    fn update_dpad(&self, before: u8, touch: TouchFn<'_>) {
        let d = &self.dpad;
        if self.dpad_state == 0 {
            if before != 0 {
                touch(DPAD_SLOT, false, d.x, d.y);
            }
            return;
        }
        // A real thumb lands on the stick's centre and then slides.
        if before == 0 {
            touch(DPAD_SLOT, true, d.x, d.y);
        }
        let bit = |n: u8| ((self.dpad_state >> n) & 1) as f32;
        let mut dx = bit(3) - bit(1);
        let mut dy = bit(2) - bit(0);
        let len = (dx * dx + dy * dy).sqrt();
        if len > 0.0 {
            dx /= len;
            dy /= len;
        }
        touch(DPAD_SLOT, true, clamp01(d.x + dx * d.radius / self.aspect), clamp01(d.y + dy * d.radius));
    }

    /// Feeds a key press/release (Windows virtual-key code). Returns true if the
    /// key is mapped and must not reach Android as a keyboard key.
    pub fn on_key(&mut self, vk: u32, down: bool, now_ms: u64, touch: TouchFn<'_>) -> bool {
        if !self.enabled || vk == 0 {
            return false;
        }
        if self.dpad.enabled {
            let d = &self.dpad;
            let bit = if vk == d.up {
                Some(0)
            } else if vk == d.left {
                Some(1)
            } else if vk == d.down {
                Some(2)
            } else if vk == d.right {
                Some(3)
            } else {
                None
            };
            if let Some(bit) = bit {
                let before = self.dpad_state;
                if down {
                    self.dpad_state |= 1 << bit;
                } else {
                    self.dpad_state &= !(1 << bit);
                }
                if self.dpad_state != before {
                    self.update_dpad(before, touch); // key repeat changes nothing
                }
                return true;
            }
        }
        let Some(t) = self.items.iter().find(|t| t.vk == vk).copied() else { return false };
        if down {
            if self.held.contains_key(&vk) {
                return true; // key repeat
            }
            let mut used = [false; SLOTS as usize];
            for h in self.held.values() {
                if h.down || h.item.kind == ItemType::Repeat {
                    used[h.slot as usize] = true;
                }
            }
            if let Some(slot) = (FIRST_SLOT..SLOTS).find(|&s| !used[s as usize]) {
                self.held.insert(vk, Held { slot, t0: now_ms, down: true, item: t });
                touch(slot, true, t.x, t.y);
            }
        } else if let Some(h) = self.held.remove(&vk) {
            if h.down {
                touch(h.slot, false, t.x, t.y);
            }
        }
        true
    }

    /// Advances repeated taps and swipes; call every ~15 ms while `needs_tick()`.
    pub fn tick(&mut self, now_ms: u64, touch: TouchFn<'_>) {
        for h in self.held.values_mut() {
            let dt = now_ms.wrapping_sub(h.t0);
            let it = h.item;
            if it.kind == ItemType::Repeat {
                let want = (dt / REPEAT_HALF_MS) % 2 == 0;
                if want != h.down {
                    h.down = want;
                    touch(h.slot, want, it.x, it.y);
                }
            } else if it.kind == ItemType::Swipe && h.down {
                let p = dt as f32 / SWIPE_MS as f32;
                if p >= 1.0 {
                    touch(h.slot, true, it.x2, it.y2);
                    touch(h.slot, false, it.x2, it.y2);
                    h.down = false; // one swipe per key press
                } else {
                    touch(h.slot, true, it.x + (it.x2 - it.x) * p, it.y + (it.y2 - it.y) * p);
                }
            }
        }
    }

    pub fn needs_tick(&self) -> bool {
        self.held.values().any(|h| h.item.kind == ItemType::Repeat || (h.item.kind == ItemType::Swipe && h.down))
    }

    pub fn release_all(&mut self, touch: TouchFn<'_>) {
        if self.dpad_state != 0 {
            touch(DPAD_SLOT, false, self.dpad.x, self.dpad.y);
        }
        self.dpad_state = 0;
        for h in self.held.values() {
            if h.down {
                touch(h.slot, false, h.item.x, h.item.y);
            }
        }
        self.held.clear();
    }
}

/// Like C `atoi`: optional digits at the start, 0 if none.
fn leading_int(s: &str) -> i64 {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).take(9).collect();
    digits.parse().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(ev: &mut Vec<String>) -> impl FnMut(i32, bool, f32, f32) + '_ {
        move |s, d, x, y| ev.push(format!("{s} {} {x:.2} {y:.2}", d as i32))
    }

    #[test]
    fn key_mapping() {
        let mut km = KeyMapper { aspect: 2.0, ..Default::default() };
        km.parse(
            "# c\nenabled on\nhints off\nopacity 0.5\ndpad on W A S D 0.200 0.700 0.100\ntap F 0.850 0.600\nrepeat space 0.9 0.9\n\
             swipe E 0.5 0.5 0.7 0.5\ntap bogus 1 1\ntap W 0.1 0.1\n",
        );
        assert!(km.items.len() == 3 && km.items[1].vk == 0x20 && km.items[1].kind == ItemType::Repeat);
        assert!(!km.hints && km.dpad.enabled);
        assert_eq!(km.opacity, 0.5); // "tap W" dropped: W is a joystick key
        let mut again = KeyMapper::default();
        again.parse(&km.serialize());
        assert_eq!(again.serialize(), km.serialize());
        assert_eq!(again.items.len(), 3);

        let mut ev: Vec<String> = Vec::new();
        macro_rules! t {
            () => {
                &mut rec(&mut ev)
            };
        }
        assert!(!km.on_key(b'Q' as u32, true, 0, t!()));
        assert!(ev.is_empty()); // unmapped keys pass through
        assert!(km.on_key(b'F' as u32, true, 0, t!()));
        assert!(km.on_key(b'F' as u32, true, 5, t!()));
        assert!(ev.len() == 1 && ev[0] == "2 1 0.85 0.60"); // key repeat ignored
        assert!(!km.needs_tick());
        assert!(km.on_key(b'W' as u32, true, 0, t!()));
        assert!(ev.len() == 3 && ev[1] == "1 1 0.20 0.70" && ev[2] == "1 1 0.20 0.60"); // lands on centre, slides up
        assert!(km.on_key(b'D' as u32, true, 0, t!()));
        assert_eq!(ev.last().unwrap(), "1 1 0.24 0.63"); // diagonal, x scaled by aspect
        assert!(km.on_key(b'W' as u32, false, 0, t!()));
        assert_eq!(ev.last().unwrap(), "1 1 0.25 0.70");
        assert!(km.on_key(b'D' as u32, false, 0, t!()));
        assert_eq!(ev.last().unwrap(), "1 0 0.20 0.70"); // all released: finger up

        // repeated tap: down at once, up after 45 ms, down again after 90 ms, while held
        assert!(km.on_key(0x20, true, 1000, t!()));
        assert_eq!(ev.last().unwrap(), "3 1 0.90 0.90");
        assert!(km.needs_tick());
        let mut n = ev.len();
        km.tick(1020, t!());
        assert_eq!(ev.len(), n);
        km.tick(1050, t!());
        assert_eq!(ev.last().unwrap(), "3 0 0.90 0.90");
        km.tick(1095, t!());
        assert_eq!(ev.last().unwrap(), "3 1 0.90 0.90");
        km.tick(1140, t!());
        assert_eq!(ev.last().unwrap(), "3 0 0.90 0.90");
        n = ev.len();
        assert!(km.on_key(0x20, false, 1150, t!()));
        assert_eq!(ev.len(), n);
        assert!(!km.needs_tick()); // released between taps

        // swipe: one stroke per key press, finished by the timer
        assert!(km.on_key(b'E' as u32, true, 2000, t!()));
        assert_eq!(ev.last().unwrap(), "3 1 0.50 0.50");
        assert!(km.needs_tick());
        km.tick(2080, t!());
        assert_eq!(ev.last().unwrap(), "3 1 0.60 0.50");
        n = ev.len();
        km.tick(2200, t!());
        assert!(ev.len() == n + 2 && ev[n] == "3 1 0.70 0.50" && ev[n + 1] == "3 0 0.70 0.50");
        assert!(!km.needs_tick());
        n = ev.len();
        km.tick(2300, t!());
        assert!(km.on_key(b'E' as u32, false, 2310, t!()));
        assert_eq!(ev.len(), n);

        assert!(km.on_key(b'F' as u32, false, 0, t!()));
        assert_eq!(ev.last().unwrap(), "2 0 0.85 0.60");
        assert!(km.on_key(b'F' as u32, true, 0, t!()));
        n = ev.len();
        km.release_all(t!());
        assert!(ev.len() == n + 1 && ev.last().unwrap().starts_with("2 0"));

        // editing: a key belongs to one control only, and never to the joystick's keys
        let i = km.add_item(ItemType::Tap, 0.3, 0.3);
        assert!(i == 3 && km.items[3].vk == 0);
        assert!(!km.on_key(0, true, 0, t!()));
        assert_eq!(km.assign_key(i, b'A' as u32), None);
        let i = km.assign_key(i, b'F' as u32).unwrap();
        assert!(i == 2 && km.items.len() == 3 && km.items[2].vk == b'F' as u32 && km.items[2].x == 0.3);
        let s = km.add_item(ItemType::Swipe, 0.9, 0.5);
        assert!(km.items[s].x2 < 0.9); // no room on the right: points left
        let ser = km.serialize();
        assert_eq!(ser.find("\nswipe "), ser.rfind("\nswipe ")); // the unassigned swipe is not saved
        km.enabled = false;
        assert!(!km.on_key(b'F' as u32, true, 0, t!()));
        assert!(KeyMapper::key_name(0x70) == "F1" && KeyMapper::key_from_name("f12") == 0x7B);
        assert_eq!(KeyMapper::key_from_name(&KeyMapper::key_name(191)), 191);
    }

    #[test]
    fn parse_edge_cases() {
        let mut km = KeyMapper::default();
        km.parse("tap #191 0.5 0.5 # comment\nopacity nan\nopacity 9\ndpad on W A S D 0 0 5\ntap\nswipe E 1 1\nrepeat 7 -3 9\n");
        assert_eq!(km.items.len(), 2);
        assert_eq!(km.items[0].vk, 191);
        assert_eq!((km.items[1].x, km.items[1].y), (0.0, 1.0));
        assert_eq!(km.opacity, 1.0);
        assert_eq!(km.dpad.radius, 0.4);
        assert_eq!(KeyMapper::key_from_name("bogus"), 0);
        assert_eq!(KeyMapper::key_from_name("#0"), 0);
        assert_eq!(KeyMapper::key_from_name("#999999999999999999999"), 0);
        assert_eq!(KeyMapper::key_from_name("ctrl"), 0x11);
        assert_eq!(KeyMapper::key_name(0x08), "BACKSPACE");
    }
}
