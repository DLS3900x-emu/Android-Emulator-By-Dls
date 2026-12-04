//! GDI / GDI+ helpers: colours, text, anti-aliased shapes, vector icons.
#![allow(non_snake_case, clippy::too_many_arguments)]

use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{COLORREF, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

pub fn mix(a: COLORREF, b: COLORREF, t: f32) -> COLORREF {
    let ch = |x: u32, y: u32| (x as f32 + (y as f32 - x as f32) * t + 0.5) as u8;
    rgb(
        ch(a & 255, b & 255),
        ch((a >> 8) & 255, (b >> 8) & 255),
        ch((a >> 16) & 255, (b >> 16) & 255),
    )
}

fn argb(c: COLORREF, alpha: u8) -> u32 {
    ((alpha as u32) << 24) | ((c & 255) << 16) | (c & 0xff00) | ((c >> 16) & 255)
}

pub fn ensure_gdiplus() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| unsafe {
        let mut token = 0usize;
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: 0,
            SuppressExternalCodecs: 0,
        };
        GdiplusStartup(&mut token, &input, null_mut());
    });
}

pub fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
    RECT { left: l, top: t, right: r, bottom: b }
}

pub fn inset(r: &RECT, dx: i32, dy: i32) -> RECT {
    rect(r.left + dx, r.top + dy, r.right - dx, r.bottom - dy)
}

pub fn contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

pub fn fill(dc: HDC, r: &RECT, c: COLORREF) {
    unsafe {
        SetBkColor(dc, c);
        ExtTextOutW(dc, 0, 0, ETO_OPAQUE, r, null(), 0, null());
    }
}

pub fn make_font(px: i32, weight: i32, face: &str, quality: u32) -> HFONT {
    let f = wide(face);
    unsafe {
        CreateFontW(
            -px, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32, quality, DEFAULT_PITCH as u32, f.as_ptr(),
        )
    }
}

pub fn text(dc: HDC, r: &RECT, s: &str, font: HFONT, c: COLORREF, flags: u32) {
    let w: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, font);
        SetTextColor(dc, c);
        let mut rr = *r;
        DrawTextW(dc, w.as_ptr(), w.len() as i32, &mut rr, flags | DT_NOPREFIX);
        SelectObject(dc, old);
    }
}

pub fn text_width(dc: HDC, s: &str, font: HFONT) -> i32 {
    let w: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, font);
        let mut sz = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(dc, w.as_ptr(), w.len() as i32, &mut sz);
        SelectObject(dc, old);
        sz.cx
    }
}

/// A GDI+ graphics object with anti-aliasing on.
pub struct Gfx {
    g: *mut GpGraphics,
}

impl Gfx {
    pub fn new(dc: HDC) -> Gfx {
        let mut g = null_mut();
        unsafe {
            GdipCreateFromHDC(dc, &mut g);
            GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
            GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);
        }
        Gfx { g }
    }

    fn brush(&self, c: COLORREF, alpha: u8) -> *mut GpSolidFill {
        let mut b = null_mut();
        unsafe { GdipCreateSolidFill(argb(c, alpha), &mut b) };
        b
    }

    pub fn fill_ellipse(&self, x: f32, y: f32, w: f32, h: f32, c: COLORREF, alpha: u8) {
        unsafe {
            let b = self.brush(c, alpha);
            GdipFillEllipse(self.g, b as *mut GpBrush, x, y, w, h);
            GdipDeleteBrush(b as *mut GpBrush);
        }
    }

    fn round_path(x: f32, y: f32, w: f32, h: f32, d: f32) -> *mut GpPath {
        let mut p = null_mut();
        unsafe {
            GdipCreatePath(FillModeAlternate, &mut p);
            GdipAddPathArc(p, x, y, d, d, 180.0, 90.0);
            GdipAddPathArc(p, x + w - d, y, d, d, 270.0, 90.0);
            GdipAddPathArc(p, x + w - d, y + h - d, d, d, 0.0, 90.0);
            GdipAddPathArc(p, x, y + h - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(p);
        }
        p
    }

    pub fn fill_round(&self, r: &RECT, radius: i32, c: COLORREF, alpha: u8) {
        let (x, y) = (r.left as f32, r.top as f32);
        let (w, h) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let d = (radius as f32 * 2.0).min(w.min(h));
        unsafe {
            let b = self.brush(c, alpha);
            if d <= 0.0 {
                GdipFillRectangle(self.g, b as *mut GpBrush, x, y, w, h);
            } else {
                let p = Self::round_path(x, y, w, h, d);
                GdipFillPath(self.g, b as *mut GpBrush, p);
                GdipDeletePath(p);
            }
            GdipDeleteBrush(b as *mut GpBrush);
        }
    }
}

impl Drop for Gfx {
    fn drop(&mut self) {
        unsafe { GdipDeleteGraphics(self.g) };
    }
}

pub fn fill_round(dc: HDC, r: &RECT, radius: i32, c: COLORREF) {
    Gfx::new(dc).fill_round(r, radius, c, 255);
}

pub fn fill_circle(dc: HDC, cx: f32, cy: f32, radius: f32, c: COLORREF) {
    Gfx::new(dc).fill_ellipse(cx - radius, cy - radius, radius * 2.0, radius * 2.0, c, 255);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Menu, Settings, Back, Home, Recents, Fullscreen, Camera, Console, Folder, Logs, Keyboard,
    Minimize, Maximize, Restore, Close, Prev, Next, Tap, Repeat, Dpad, Swipe, Install, VolUp, VolDown,
}

struct Pen {
    g: *mut GpGraphics,
    pen: *mut GpPen,
    brush: *mut GpSolidFill,
    ox: f32,
    oy: f32,
    u: f32,
}

impl Pen {
    fn x(&self, v: f32) -> f32 { self.ox + v * self.u }
    fn y(&self, v: f32) -> f32 { self.oy + v * self.u }
    fn line(&self, x1: f32, y1: f32, x2: f32, y2: f32) {
        unsafe { GdipDrawLine(self.g, self.pen, self.x(x1), self.y(y1), self.x(x2), self.y(y2)) };
    }
    fn poly(&self, pts: &[f32], closed: bool) {
        let v: Vec<PointF> = pts.chunks(2).map(|p| PointF { X: self.x(p[0]), Y: self.y(p[1]) }).collect();
        unsafe {
            if closed {
                GdipDrawPolygon(self.g, self.pen, v.as_ptr(), v.len() as i32);
            } else {
                GdipDrawLines(self.g, self.pen, v.as_ptr(), v.len() as i32);
            }
        }
    }
    fn boxr(&self, x: f32, y: f32, w: f32, h: f32, rad: f32) {
        let d = rad * 2.0 * self.u;
        let p = Gfx::round_path(self.x(x), self.y(y), w * self.u, h * self.u, d);
        unsafe {
            GdipDrawPath(self.g, self.pen, p);
            GdipDeletePath(p);
        }
    }
    fn dot(&self, x: f32, y: f32, rad: f32) {
        unsafe {
            GdipFillEllipse(self.g, self.brush as *mut GpBrush, self.x(x - rad), self.y(y - rad), rad * 2.0 * self.u, rad * 2.0 * self.u)
        };
    }
    fn ring(&self, x: f32, y: f32, rad: f32) {
        unsafe { GdipDrawEllipse(self.g, self.pen, self.x(x - rad), self.y(y - rad), rad * 2.0 * self.u, rad * 2.0 * self.u) };
    }
}

/// Draws `icon` centred in `r` on a 16-unit grid.
pub fn draw_icon(dc: HDC, r: &RECT, icon: Icon, color: COLORREF, size: f32) {
    let gfx = Gfx::new(dc);
    let mut pen = null_mut();
    unsafe {
        GdipCreatePen1(argb(color, 255), 1.5, UnitWorld, &mut pen);
        GdipSetPenStartCap(pen, LineCapRound);
        GdipSetPenEndCap(pen, LineCapRound);
        GdipSetPenLineJoin(pen, LineJoinRound);
    }
    let p = Pen {
        g: gfx.g,
        pen,
        brush: gfx.brush(color, 255),
        ox: (r.left + r.right) as f32 / 2.0 - size / 2.0,
        oy: (r.top + r.bottom) as f32 / 2.0 - size / 2.0,
        u: size / 16.0,
    };
    use Icon::*;
    match icon {
        Menu => {
            p.line(2.5, 4.0, 13.5, 4.0);
            p.line(2.5, 8.0, 13.5, 8.0);
            p.line(2.5, 12.0, 13.5, 12.0);
        }
        Settings => {
            p.line(2.0, 4.0, 14.0, 4.0);
            p.line(2.0, 8.0, 14.0, 8.0);
            p.line(2.0, 12.0, 14.0, 12.0);
            p.dot(10.5, 4.0, 2.0);
            p.dot(5.5, 8.0, 2.0);
            p.dot(11.0, 12.0, 2.0);
        }
        Back => {
            p.line(13.0, 8.0, 3.0, 8.0);
            p.poly(&[7.5, 3.5, 3.0, 8.0, 7.5, 12.5], false);
        }
        Home => {
            p.poly(&[1.5, 8.0, 8.0, 2.0, 14.5, 8.0], false);
            p.poly(&[3.5, 7.0, 3.5, 13.5, 12.5, 13.5, 12.5, 7.0], false);
        }
        Recents => {
            p.boxr(2.0, 5.0, 9.0, 9.0, 1.5);
            p.poly(&[5.5, 2.5, 14.0, 2.5, 14.0, 11.0], false);
        }
        Fullscreen => {
            p.poly(&[2.0, 6.0, 2.0, 2.0, 6.0, 2.0], false);
            p.poly(&[10.0, 2.0, 14.0, 2.0, 14.0, 6.0], false);
            p.poly(&[14.0, 10.0, 14.0, 14.0, 10.0, 14.0], false);
            p.poly(&[6.0, 14.0, 2.0, 14.0, 2.0, 10.0], false);
        }
        Camera => {
            p.boxr(1.5, 4.5, 13.0, 9.5, 2.0);
            p.poly(&[5.5, 4.5, 6.5, 2.5, 9.5, 2.5, 10.5, 4.5], false);
            p.ring(8.0, 9.2, 2.6);
        }
        Console => {
            p.boxr(1.5, 2.5, 13.0, 11.0, 2.0);
            p.poly(&[4.5, 6.0, 7.0, 8.0, 4.5, 10.0], false);
            p.line(8.5, 10.5, 11.5, 10.5);
        }
        VolUp | VolDown => {
            p.poly(&[1.5, 6.0, 4.0, 6.0, 7.5, 3.0, 7.5, 13.0, 4.0, 10.0, 1.5, 10.0], true);
            p.line(10.0, 8.0, 15.0, 8.0);
            if icon == VolUp {
                p.line(12.5, 5.5, 12.5, 10.5);
            }
        }
        Folder => p.poly(&[1.5, 13.0, 1.5, 3.5, 6.0, 3.5, 7.5, 5.5, 14.5, 5.5, 14.5, 13.0], true),
        Logs => {
            p.poly(&[3.5, 1.5, 9.5, 1.5, 12.5, 4.5, 12.5, 14.5, 3.5, 14.5], true);
            p.line(5.5, 8.0, 10.5, 8.0);
            p.line(5.5, 11.0, 10.5, 11.0);
        }
        Keyboard => {
            p.boxr(1.0, 3.5, 14.0, 9.0, 2.0);
            p.dot(4.5, 6.7, 0.8);
            p.dot(8.0, 6.7, 0.8);
            p.dot(11.5, 6.7, 0.8);
            p.line(5.0, 10.0, 11.0, 10.0);
        }
        Minimize => p.line(3.5, 8.0, 12.5, 8.0),
        Maximize => p.boxr(3.5, 3.5, 9.0, 9.0, 1.0),
        Restore => {
            p.boxr(3.0, 5.5, 7.5, 7.5, 1.0);
            p.poly(&[5.5, 3.0, 13.0, 3.0, 13.0, 10.5], false);
        }
        Close => {
            p.line(4.0, 4.0, 12.0, 12.0);
            p.line(12.0, 4.0, 4.0, 12.0);
        }
        Prev => p.poly(&[9.5, 4.0, 5.5, 8.0, 9.5, 12.0], false),
        Next => p.poly(&[6.5, 4.0, 10.5, 8.0, 6.5, 12.0], false),
        Tap => {
            p.ring(8.0, 8.0, 5.5);
            p.dot(8.0, 8.0, 1.8);
        }
        Repeat => {
            p.ring(8.0, 8.0, 6.5);
            p.ring(8.0, 8.0, 3.4);
            p.dot(8.0, 8.0, 1.0);
        }
        Dpad => {
            p.ring(8.0, 8.0, 6.8);
            p.dot(8.0, 3.8, 1.1);
            p.dot(8.0, 12.2, 1.1);
            p.dot(3.8, 8.0, 1.1);
            p.dot(12.2, 8.0, 1.1);
        }
        Swipe => {
            p.dot(3.2, 8.0, 1.9);
            p.line(6.5, 8.0, 13.5, 8.0);
            p.poly(&[10.5, 5.0, 13.5, 8.0, 10.5, 11.0], false);
        }
        Install => {
            p.line(8.0, 2.0, 8.0, 9.5);
            p.poly(&[4.5, 6.5, 8.0, 10.0, 11.5, 6.5], false);
            p.poly(&[2.5, 11.0, 2.5, 13.5, 13.5, 13.5, 13.5, 11.0], false);
        }
    }
    unsafe {
        GdipDeleteBrush(p.brush as *mut GpBrush);
        GdipDeletePen(pen);
    }
}

/// A top-down 32-bit DIB with a memory DC.
pub struct Canvas {
    pub dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    pub bits: *mut u8,
    pub w: i32,
    pub h: i32,
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Option<Canvas> {
        if w <= 0 || h <= 0 {
            return None;
        }
        unsafe {
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h;
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB;
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let mut bits = null_mut();
            let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp);
            SetBkMode(dc, TRANSPARENT as i32);
            Some(Canvas { dc, bmp, old, bits: bits as *mut u8, w, h })
        }
    }
    pub fn pixels(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, self.w as usize * self.h as usize * 4) }
    }
    pub fn clear(&mut self) {
        unsafe { std::ptr::write_bytes(self.bits, 0, self.w as usize * self.h as usize * 4) };
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}
