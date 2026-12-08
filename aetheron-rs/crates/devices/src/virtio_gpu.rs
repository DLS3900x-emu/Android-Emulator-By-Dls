//! virtio-gpu device (virtio spec 5.7), one scanout. The 2D path converts
//! guest pixels to BGRA. With a [`Renderer3d`], OpenGL ES and Vulkan commands
//! run on the host GPU, including contexts, blobs and asynchronous fences.

mod gpu3d;

pub use gpu3d::{Box3d, HostBuffer, Renderer3d, ResourceCreate3d, HOST_VISIBLE_SIZE};

use crate::virtio_pci::{Transport, VirtioDevice, VirtioPci, VirtqChain};
use aetheron_core::{le, trace_once, GuestMapper, GuestMemory};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const GET_DISPLAY_INFO: u32 = 0x0100;
const RES_CREATE_2D: u32 = 0x0101;
const RES_UNREF: u32 = 0x0102;
const SET_SCANOUT: u32 = 0x0103;
const RES_FLUSH: u32 = 0x0104;
const TRANSFER_TO_HOST_2D: u32 = 0x0105;
const RES_ATTACH_BACKING: u32 = 0x0106;
const RES_DETACH_BACKING: u32 = 0x0107;
const UPDATE_CURSOR: u32 = 0x0300;
const MOVE_CURSOR: u32 = 0x0301;
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const RESP_ERR_INVALID_SCANOUT: u32 = 0x1202;
const RESP_ERR_INVALID_RESOURCE: u32 = 0x1203;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;
const FLAG_FENCE: u32 = 1;
const FLAG_RING_IDX: u32 = 2;
const FEATURE_VIRGL: u64 = 1 << 0;
const FEATURE_RESOURCE_BLOB: u64 = 1 << 3;
const FEATURE_CONTEXT_INIT: u64 = 1 << 4;
const MAX_DIMENSION: u32 = 16384;

/// Host-side copy of the guest's visible scanout, read by the renderer.
pub struct ScanoutBuffer {
    pub width: u32,
    pub height: u32,
    /// `width * height` pixels, 0xAARRGGBB.
    pub bgra: Vec<u32>,
    pub enabled: bool,
    /// Bumped on every update that changed visible pixels.
    pub frame: AtomicU64,
}

impl ScanoutBuffer {
    pub fn new() -> ScanoutBuffer {
        ScanoutBuffer { width: 0, height: 0, bgra: Vec::new(), enabled: false, frame: AtomicU64::new(0) }
    }
    pub fn frame(&self) -> u64 {
        self.frame.load(Ordering::SeqCst)
    }
}

impl Default for ScanoutBuffer {
    fn default() -> Self {
        ScanoutBuffer::new()
    }
}

pub type SharedScanout = Arc<Mutex<ScanoutBuffer>>;

fn lock_scanout(s: &SharedScanout) -> MutexGuard<'_, ScanoutBuffer> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

/// virtio_gpu_formats -> byte offsets of (B, G, R) inside a 4-byte pixel.
fn format_offsets(fmt: u32) -> Option<(usize, usize, usize)> {
    match fmt {
        1 | 2 => Some((0, 1, 2)),     // B8G8R8A8 / B8G8R8X8
        3 | 4 => Some((3, 2, 1)),     // A8R8G8B8 / X8R8G8B8
        67 | 134 => Some((2, 1, 0)),  // R8G8B8A8 / R8G8B8X8
        121 | 68 => Some((1, 2, 3)),  // A8B8G8R8 / X8B8G8R8
        _ => None,
    }
}

#[derive(Default)]
struct Resource {
    is_3d: bool,
    blob: bool,
    blob_mem: u32,
    blob_size: u64,
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    pixels: Vec<u8>, // width*height*4, guest format
    backing: Vec<(u64, u32)>,
    iov: Vec<HostBuffer>,
    map_hva: *mut u8,
    map_size: u64,
    map_offset: u64,
    mapped: bool,
}

pub struct GpuDev {
    mem: Arc<dyn GuestMemory>,
    scanout: SharedScanout,
    width: u32,
    height: u32,
    resources: HashMap<u32, Resource>,
    scanout_resource: u32,
    scan: (u32, u32, u32, u32), // visible rectangle x, y, w, h of that resource
    renderer: Option<Arc<dyn Renderer3d>>,
    mapper: Option<Arc<dyn GuestMapper>>,
    contexts: HashMap<u32, bool>,
    mapped_base: u64,
    pending: VecDeque<gpu3d::PendingFence>,
    fence_state: Arc<gpu3d::FenceState>,
}

pub type VirtioGpu = VirtioPci<GpuDev>;

impl VirtioPci<GpuDev> {
    pub fn new_gpu(mem: Arc<dyn GuestMemory>, scanout: SharedScanout, width: u32, height: u32) -> VirtioGpu {
        let mut t = Transport::new(mem.clone(), 16, 0x038000, 2, 256, 16);
        le::put_u32(&mut t.device_config, 8, 1); // num_scanouts
        VirtioPci::new(t, GpuDev::new_2d(mem, scanout, width, height))
    }
}

impl GpuDev {
    fn new_2d(mem: Arc<dyn GuestMemory>, scanout: SharedScanout, width: u32, height: u32) -> Self {
        Self {
            mem,
            scanout,
            width,
            height,
            resources: HashMap::new(),
            scanout_resource: 0,
            scan: (0, 0, 0, 0),
            renderer: None,
            mapper: None,
            contexts: HashMap::new(),
            mapped_base: 0,
            pending: VecDeque::new(),
            fence_state: Arc::new(gpu3d::FenceState::new()),
        }
    }
}

fn copy_from_backing(mem: &dyn GuestMemory, backing: &[(u64, u32)], mut offset: u64, dst: &mut [u8]) -> bool {
    let mut pos = 0u64;
    let mut done = 0usize;
    for &(gpa, len) in backing {
        if done == dst.len() {
            return true;
        }
        if offset < pos + len as u64 {
            let within = offset - pos;
            let n = ((len as u64 - within) as usize).min(dst.len() - done);
            if !mem.read(gpa.wrapping_add(within), &mut dst[done..done + n]) {
                return false;
            }
            done += n;
            offset += n as u64;
        }
        pos += len as u64;
    }
    done == dst.len()
}

impl GpuDev {
    fn flush_to_scanout(&mut self, res_id: u32, x: u32, y: u32, w: u32, h: u32) {
        let needs_readback = self.resources.get(&res_id).is_some_and(|r| r.is_3d || r.blob);
        if needs_readback && !self.read_back_3d(res_id) {
            return;
        }
        let Some(r) = self.resources.get(&res_id) else { return };
        if res_id != self.scanout_resource {
            return;
        }
        let Some((bo, go, ro)) = format_offsets(r.format) else { return };
        // The visible part is the rectangle given with SET_SCANOUT. The guest's
        // framebuffer can be larger (rows/columns added for alignment); that
        // padding must not be shown or counted for touch coordinates.
        let (scan_x, scan_y, scan_w, scan_h) = self.scan;
        let sx = if scan_x < r.width { scan_x } else { 0 };
        let sy = if scan_y < r.height { scan_y } else { 0 };
        let sw = if scan_w != 0 && scan_w <= r.width - sx { scan_w } else { r.width - sx };
        let sh = if scan_h != 0 && scan_h <= r.height - sy { scan_h } else { r.height - sy };
        if sw == 0 || sh == 0 {
            return;
        }
        let mut so = lock_scanout(&self.scanout);
        let (mut x, mut y, mut w, mut h) = (x as u64, y as u64, w as u64, h as u64);
        if so.width != sw || so.height != sh {
            so.width = sw;
            so.height = sh;
            so.bgra = vec![0xFF00_0000; sw as usize * sh as usize];
            (x, y, w, h) = (sx as u64, sy as u64, sw as u64, sh as u64);
        }
        // Intersect the flushed rectangle with the visible one.
        let (sx, sy, sw, sh) = (sx as u64, sy as u64, sw as u64, sh as u64);
        let x0 = x.max(sx);
        let y0 = y.max(sy);
        let x1 = (x + w).min(sx + sw);
        let y1 = (y + h).min(sy + sh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let rw = r.width as usize;
        for row in y0..y1 {
            let src_start = (row as usize * rw + x0 as usize) * 4;
            let dst_start = (row - sy) as usize * sw as usize + (x0 - sx) as usize;
            let n = (x1 - x0) as usize;
            let (Some(src), Some(dst)) = (
                r.pixels.get(src_start..src_start + n * 4),
                so.bgra.get_mut(dst_start..dst_start + n),
            ) else {
                continue;
            };
            for (d, p) in dst.iter_mut().zip(src.chunks_exact(4)) {
                *d = 0xFF00_0000 | (p[ro] as u32) << 16 | (p[go] as u32) << 8 | p[bo] as u32;
            }
        }
        so.enabled = true;
        so.frame.fetch_add(1, Ordering::SeqCst);
    }

    fn process_control(&mut self, t: &Transport, c: &VirtqChain, written: &mut u32) -> bool {
        let mut cmd = t.gather_readable(c);
        if cmd.len() < 24 {
            return true;
        }
        let (ty, flags, ctx) = (le::u32_at(&cmd, 0), le::u32_at(&cmd, 4), le::u32_at(&cmd, 16));
        let fence = le::u64_at(&cmd, 8);
        let ring = cmd[20];
        let u = |off: usize| le::u32_at(&cmd, off);

        let mut resp = vec![0u8; 24];
        let mut rtype = RESP_OK_NODATA;

        if let Some(response) = self.process_3d(t, ty, &mut cmd, &mut resp) {
            rtype = response;
        } else {
        match ty {
            GET_DISPLAY_INFO => {
                rtype = RESP_OK_DISPLAY_INFO;
                resp.resize(24 + 16 * 24, 0);
                // rect (x, y, w, h), enabled, flags
                for (i, v) in [0, 0, self.width, self.height, 1, 0].into_iter().enumerate() {
                    le::put_u32(&mut resp, 24 + 4 * i, v);
                }
            }
            RES_CREATE_2D => {
                let (id, fmt, w, h) = (u(24), u(28), u(32), u(36));
                if id == 0 || w == 0 || h == 0 || w > MAX_DIMENSION || h > MAX_DIMENSION {
                    rtype = RESP_ERR_INVALID_PARAMETER;
                } else if format_offsets(fmt).is_none() {
                    trace_once!(format!("gpu-fmt-{fmt}"), "virtio-gpu: unsupported format {}", fmt);
                    rtype = RESP_ERR_INVALID_PARAMETER;
                } else if self.resources.contains_key(&id) {
                    rtype = RESP_ERR_INVALID_RESOURCE;
                } else {
                    let mut pixels = Vec::new();
                    if pixels.try_reserve_exact(w as usize * h as usize * 4).is_err() {
                        rtype = RESP_ERR_OUT_OF_MEMORY;
                    } else {
                        pixels.resize(w as usize * h as usize * 4, 0);
                        self.resources.insert(id, Resource { format: fmt, width: w, height: h, pixels, backing: Vec::new(), ..Resource::default() });
                    }
                }
            }
            RES_UNREF => {
                let id = u(24);
                if !self.resources.contains_key(&id) {
                    rtype = RESP_ERR_INVALID_RESOURCE;
                } else {
                    self.destroy_resource(id);
                    self.resources.remove(&id);
                }
                if id == self.scanout_resource {
                    self.scanout_resource = 0;
                }
            }
            SET_SCANOUT => {
                let (sid, id) = (u(40), u(44));
                if sid != 0 {
                    rtype = RESP_ERR_INVALID_SCANOUT;
                } else if id == 0 {
                    self.scanout_resource = 0;
                    lock_scanout(&self.scanout).enabled = false;
                } else if let Some(r) = self.resources.get(&id) {
                    let (rw, rh) = (r.width, r.height);
                    self.scanout_resource = id;
                    self.scan = (u(24), u(28), u(32), u(36));
                    self.flush_to_scanout(id, 0, 0, rw, rh);
                } else {
                    rtype = RESP_ERR_INVALID_RESOURCE;
                }
            }
            RES_FLUSH => {
                let (x, y, w, h, id) = (u(24), u(28), u(32), u(36), u(40));
                if self.resources.contains_key(&id) {
                    self.flush_to_scanout(id, x, y, w, h);
                } else {
                    rtype = RESP_ERR_INVALID_RESOURCE;
                }
            }
            TRANSFER_TO_HOST_2D => {
                let (x, y, w, h) = (u(24) as u64, u(28) as u64, u(32) as u64, u(36) as u64);
                let offset = le::u64_at(&cmd, 40);
                let id = u(48);
                match self.resources.get_mut(&id) {
                    None => rtype = RESP_ERR_INVALID_RESOURCE,
                    Some(r) => {
                        if r.is_3d {
                            let renderer = self.renderer.as_ref().expect("3D resource without renderer").clone();
                            let b = Box3d { x: x as u32, y: y as u32, z: 0, w: w as u32, h: h as u32, d: 1 };
                            rtype = match renderer.transfer_write(id, 0, 0, 0, 0, b, offset) {
                                0 => RESP_OK_NODATA,
                                _ => RESP_ERR_INVALID_PARAMETER,
                            };
                        } else if x + w > r.width as u64 || y + h > r.height as u64 || r.backing.is_empty() {
                            rtype = RESP_ERR_INVALID_PARAMETER;
                        } else {
                            let stride = r.width as u64 * 4;
                            let mut line = vec![0u8; w as usize * 4];
                            for row in 0..h {
                                let src = offset.wrapping_add(row * stride);
                                if !copy_from_backing(&*t.mem, &r.backing, src, &mut line) {
                                    rtype = RESP_ERR_INVALID_PARAMETER;
                                    break;
                                }
                                let dst = ((y + row) * stride + x * 4) as usize;
                                if let Some(d) = r.pixels.get_mut(dst..dst + line.len()) {
                                    d.copy_from_slice(&line);
                                }
                            }
                        }
                    }
                }
            }
            RES_ATTACH_BACKING => {
                let (id, n) = (u(24), u(28) as usize);
                match self.resources.get_mut(&id) {
                    None => rtype = RESP_ERR_INVALID_RESOURCE,
                    Some(r) => {
                        if 32usize.saturating_add(n.saturating_mul(16)) > cmd.len() {
                            rtype = RESP_ERR_INVALID_PARAMETER;
                        } else {
                            r.backing = (0..n).map(|i| (le::u64_at(&cmd, 32 + i * 16), le::u32_at(&cmd, 32 + i * 16 + 8))).collect();
                            if r.is_3d {
                                if !self.build_iov(t, id) {
                                    rtype = RESP_ERR_INVALID_PARAMETER;
                                } else {
                                    let renderer = self.renderer.as_ref().expect("3D resource without renderer").clone();
                                    let r = self.resources.get(&id).expect("resource disappeared");
                                    if renderer.attach_iov(id, &r.iov) != 0 {
                                        rtype = RESP_ERR_UNSPEC;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            RES_DETACH_BACKING => {
                let id = u(24);
                if self.resources.get(&id).is_some_and(|r| r.is_3d) {
                    if let Some(renderer) = self.renderer.clone() {
                        renderer.detach_iov(id);
                    }
                }
                match self.resources.get_mut(&id) {
                    None => rtype = RESP_ERR_INVALID_RESOURCE,
                    Some(r) => {
                        r.backing.clear();
                        r.iov.clear();
                    }
                }
            }
            other => {
                trace_once!(format!("gpu-cmd-{other:x}"), "virtio-gpu: unsupported control command 0x{:x}", other);
                rtype = RESP_ERR_UNSPEC;
            }
        }
        }

        self.finish_control(t, c, resp, rtype, flags, fence, ctx, ring, written)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_control(
        &mut self,
        t: &Transport,
        c: &VirtqChain,
        mut resp: Vec<u8>,
        rtype: u32,
        flags: u32,
        fence: u64,
        ctx: u32,
        ring: u8,
        written: &mut u32,
    ) -> bool {

        le::put_u32(&mut resp, 0, rtype);
        if flags & FLAG_FENCE != 0 {
            le::put_u32(&mut resp, 4, flags);
            le::put_u64(&mut resp, 8, fence);
            le::put_u32(&mut resp, 16, ctx);
            resp[20] = ring;
        }
        *written = t.scatter_writable(c, &resp, 0);
        if let Some(renderer) = self.renderer.clone() {
            if flags & FLAG_FENCE != 0 {
                let per_ring = flags & FLAG_RING_IDX != 0;
                if renderer.create_fence(ctx, ring, per_ring, fence) == 0 {
                    self.pending.push_back(gpu3d::PendingFence { head: c.head, written: *written, ctx, ring, per_ring, fence });
                    return false;
                }
            }
        }
        true
    }
}

impl VirtioDevice for GpuDev {
    fn on_queue_notify(&mut self, t: &mut Transport, q: u16) {
        let mut any = false;
        while let Some(c) = t.pop_chain(q) {
            let mut written = 0;
            let complete = if q == 0 {
                self.process_control(t, &c, &mut written)
            } else {
                // cursor queue: this display has no hardware cursor plane
                let cmd = t.gather_readable(&c);
                let ty = le::u32_at(&cmd, 0);
                if ty != UPDATE_CURSOR && ty != MOVE_CURSOR {
                    trace_once!(format!("gpu-cursor-{ty:x}"), "virtio-gpu: unknown cursor command 0x{:x}", ty);
                }
                true
            };
            if complete {
                t.push_used(q, c.head, written);
                any = true;
            }
        }
        if any {
            t.notify_queue(q);
        }
    }

    fn write_device_config(&mut self, t: &mut Transport, offset: u32, _size: u8, value: u32) {
        if offset == 4 {
            // events_clear
            let ev = le::u32_at(&t.device_config, 0) & !value;
            le::put_u32(&mut t.device_config, 0, ev);
        }
    }

    fn on_reset(&mut self, _t: &mut Transport) {
        self.release_3d();
        self.resources.clear();
        self.pending.clear();
        self.scanout_resource = 0;
        lock_scanout(&self.scanout).enabled = false;
    }

    fn on_bar2_changed(&mut self, _t: &mut Transport, base: u64) {
        self.remap_blobs(base);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_pci::testutil::*;
    use aetheron_core::{PciDevice, VecMemory};

    const CMD: u64 = 0x10_000;
    const RESP: u64 = 0x11_000;
    const FB: u64 = 0x20_000;

    fn gpu(w: u32, h: u32) -> (VirtioGpu, Arc<VecMemory>, SharedScanout) {
        let m = mem(1 << 20);
        let so: SharedScanout = Arc::new(Mutex::new(ScanoutBuffer::new()));
        let mut dev = VirtioGpu::new_gpu(m.clone(), so.clone(), w, h);
        bring_up(&mut dev, 2, 8);
        (dev, m, so)
    }

    fn send(dev: &mut VirtioGpu, m: &VecMemory, ring: &mut Ring, cmd: &[u32], extra: &[u8]) -> u32 {
        let mut bytes: Vec<u8> = cmd.iter().flat_map(|v| v.to_le_bytes()).collect();
        bytes.extend_from_slice(extra);
        m.write(CMD, &bytes);
        ring.desc(0, CMD, bytes.len() as u32, 1, 1);
        ring.desc(1, RESP, 24 + 16 * 24, 2, 0);
        ring.publish(0);
        dev.bar_write(0x3000, 4, 0);
        m.read_u32(RESP).unwrap()
    }

    // header = type, flags, fence lo/hi, ctx, ring_idx(pad) -> 6 words
    fn hdr(ty: u32) -> Vec<u32> {
        vec![ty, 0, 0, 0, 0, 0]
    }
    fn with(mut h: Vec<u32>, rest: &[u32]) -> Vec<u32> {
        h.extend_from_slice(rest);
        h
    }

    #[test]
    fn scanout_rectangle_hides_padding() {
        let (mut dev, m, so) = gpu(8, 4);
        let mut ring = Ring::new(&m, 0);
        assert_eq!(send(&mut dev, &m, &mut ring, &hdr(GET_DISPLAY_INFO), &[]), RESP_OK_DISPLAY_INFO);
        assert_eq!(m.read_u32(RESP + 24 + 8), Some(8));
        assert_eq!(m.read_u32(RESP + 24 + 12), Some(4));
        assert_eq!(m.read_u32(RESP + 24 + 16), Some(1));

        // 8x6 framebuffer (B8G8R8A8), padded below the 8x4 scanout
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_CREATE_2D), &[1, 1, 8, 6]), &[]), RESP_OK_NODATA);
        let mut attach = Vec::new();
        attach.extend_from_slice(&FB.to_le_bytes());
        attach.extend_from_slice(&(8 * 6 * 4u32).to_le_bytes());
        attach.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_ATTACH_BACKING), &[1, 1]), &attach), RESP_OK_NODATA);
        // paint rows: row r filled with 0x00_RR_GG_BB where B=r+1
        for row in 0..6u32 {
            for col in 0..8u32 {
                let px = [row as u8 + 1, 0x20, 0x30, 0xFF]; // B, G, R, A
                m.write(FB + ((row * 8 + col) * 4) as u64, &px);
            }
        }
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(TRANSFER_TO_HOST_2D), &[0, 0, 8, 6, 0, 0, 1, 0]), &[]), RESP_OK_NODATA);
        // scanout 8x4 of resource 1 (rect x y w h, scanout id 0, resource 1)
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(SET_SCANOUT), &[0, 0, 8, 4, 0, 1]), &[]), RESP_OK_NODATA);
        {
            let s = so.lock().unwrap();
            assert!(s.enabled);
            assert_eq!((s.width, s.height), (8, 4));
            assert_eq!(s.bgra.len(), 32);
            assert_eq!(s.bgra[0], 0xFF30_2001);
            assert_eq!(s.bgra[3 * 8 + 7], 0xFF30_2004);
            assert_eq!(s.frame(), 1);
        }

        // change the hidden rows and flush them: nothing visible, no new frame
        for row in 4..6u32 {
            for col in 0..8u32 {
                m.write(FB + ((row * 8 + col) * 4) as u64, &[0x99, 0x99, 0x99, 0xFF]);
            }
        }
        send(&mut dev, &m, &mut ring, &with(hdr(TRANSFER_TO_HOST_2D), &[0, 4, 8, 2, 4 * 8 * 4, 0, 1, 0]), &[]);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_FLUSH), &[0, 4, 8, 2, 1, 0]), &[]), RESP_OK_NODATA);
        assert_eq!(so.lock().unwrap().frame(), 1);

        // a partial flush intersects the visible rectangle
        m.write(FB + ((2 * 8 + 3) * 4) as u64, &[0x11, 0x22, 0x33, 0xFF]);
        send(&mut dev, &m, &mut ring, &with(hdr(TRANSFER_TO_HOST_2D), &[0, 0, 8, 6, 0, 0, 1, 0]), &[]);
        // flush rows 2..6: only rows 2..4 are visible; row 0 stays as it was
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_FLUSH), &[0, 2, 8, 4, 1, 0]), &[]), RESP_OK_NODATA);
        let s = so.lock().unwrap();
        assert_eq!(s.frame(), 2);
        assert_eq!(s.bgra[2 * 8 + 3], 0xFF33_2211);
        assert_eq!(s.bgra.len(), 32);
    }

    #[test]
    fn invalid_commands_return_errors() {
        let (mut dev, m, so) = gpu(8, 4);
        let mut ring = Ring::new(&m, 0);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_CREATE_2D), &[0, 1, 8, 6]), &[]), RESP_ERR_INVALID_PARAMETER);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_CREATE_2D), &[1, 77, 8, 6]), &[]), RESP_ERR_INVALID_PARAMETER);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_CREATE_2D), &[1, 1, 99999, 6]), &[]), RESP_ERR_INVALID_PARAMETER);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_CREATE_2D), &[1, 1, 4, 4]), &[]), RESP_OK_NODATA);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_CREATE_2D), &[1, 1, 4, 4]), &[]), RESP_ERR_INVALID_RESOURCE);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_FLUSH), &[0, 0, 4, 4, 9, 0]), &[]), RESP_ERR_INVALID_RESOURCE);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(SET_SCANOUT), &[0, 0, 4, 4, 3, 1]), &[]), RESP_ERR_INVALID_SCANOUT);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(SET_SCANOUT), &[0, 0, 4, 4, 0, 9]), &[]), RESP_ERR_INVALID_RESOURCE);
        // transfer without backing, or beyond the resource
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(TRANSFER_TO_HOST_2D), &[0, 0, 4, 4, 0, 0, 1, 0]), &[]), RESP_ERR_INVALID_PARAMETER);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(TRANSFER_TO_HOST_2D), &[2, 0, 4, 4, 0, 0, 1, 0]), &[]), RESP_ERR_INVALID_PARAMETER);
        // attach with an entry count larger than the command
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_ATTACH_BACKING), &[1, 0xFFFF_FFFF]), &[]), RESP_ERR_INVALID_PARAMETER);
        // backing pointing outside RAM
        let mut attach = Vec::new();
        attach.extend_from_slice(&(1u64 << 40).to_le_bytes());
        attach.extend_from_slice(&64u32.to_le_bytes());
        attach.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_ATTACH_BACKING), &[1, 1]), &attach), RESP_OK_NODATA);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(TRANSFER_TO_HOST_2D), &[0, 0, 4, 4, 0, 0, 1, 0]), &[]), RESP_ERR_INVALID_PARAMETER);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_DETACH_BACKING), &[1]), &[]), RESP_OK_NODATA);
        assert_eq!(send(&mut dev, &m, &mut ring, &hdr(0x7777), &[]), RESP_ERR_UNSPEC);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_UNREF), &[1]), &[]), RESP_OK_NODATA);
        assert_eq!(send(&mut dev, &m, &mut ring, &with(hdr(RES_UNREF), &[1]), &[]), RESP_ERR_INVALID_RESOURCE);
        assert!(!so.lock().unwrap().enabled);
    }

    #[test]
    fn fences_are_echoed_and_cursor_queue_is_acknowledged() {
        let (mut dev, m, _) = gpu(8, 4);
        let mut ring = Ring::new(&m, 0);
        let cmd = [GET_DISPLAY_INFO, FLAG_FENCE, 0xAA, 0xBB, 7, 0];
        send(&mut dev, &m, &mut ring, &cmd, &[]);
        assert_eq!(m.read_u32(RESP + 4), Some(FLAG_FENCE));
        assert_eq!(m.read_u32(RESP + 8), Some(0xAA));
        assert_eq!(m.read_u32(RESP + 12), Some(0xBB));
        assert_eq!(m.read_u32(RESP + 16), Some(7));

        let mut cur = Ring::new(&m, 1);
        m.write(CMD, &MOVE_CURSOR.to_le_bytes());
        cur.desc(0, CMD, 24, 0, 0);
        cur.publish(0);
        dev.bar_write(0x3000 + 4, 4, 1);
        assert_eq!(cur.used_idx(), 1);
    }

    #[test]
    fn reset_disables_the_scanout() {
        let (mut dev, m, so) = gpu(8, 4);
        let mut ring = Ring::new(&m, 0);
        send(&mut dev, &m, &mut ring, &with(hdr(RES_CREATE_2D), &[1, 1, 8, 4]), &[]);
        send(&mut dev, &m, &mut ring, &with(hdr(SET_SCANOUT), &[0, 0, 8, 4, 0, 1]), &[]);
        assert!(so.lock().unwrap().enabled);
        dev.bar_write(0x14, 1, 0);
        assert!(!so.lock().unwrap().enabled);
    }
}
