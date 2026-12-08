//! 3D virtio-gpu commands, host-visible blobs and asynchronous fences.

use super::*;
use crate::virtio_pci::{lock_core, Core};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Condvar, Weak};

pub const HOST_VISIBLE_SIZE: u64 = 4 << 30;
const SHM_HOST_VISIBLE: u8 = 1;
const GET_CAPSET_INFO: u32 = 0x0108;
const GET_CAPSET: u32 = 0x0109;
const RES_CREATE_BLOB: u32 = 0x010c;
const SET_SCANOUT_BLOB: u32 = 0x010d;
const CTX_CREATE: u32 = 0x0200;
const CTX_DESTROY: u32 = 0x0201;
const CTX_ATTACH_RESOURCE: u32 = 0x0202;
const CTX_DETACH_RESOURCE: u32 = 0x0203;
const RES_CREATE_3D: u32 = 0x0204;
const TRANSFER_TO_HOST_3D: u32 = 0x0205;
const TRANSFER_FROM_HOST_3D: u32 = 0x0206;
const SUBMIT_3D: u32 = 0x0207;
const RES_MAP_BLOB: u32 = 0x0208;
const RES_UNMAP_BLOB: u32 = 0x0209;
const RESP_OK_CAPSET_INFO: u32 = 0x1102;
const RESP_OK_CAPSET: u32 = 0x1103;
const RESP_OK_MAP_INFO: u32 = 0x1106;
const RESP_ERR_INVALID_CONTEXT: u32 = 0x1204;
const BLOB_MEM_GUEST: u32 = 1;
const BLOB_MEM_HOST3D_GUEST: u32 = 3;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Box3d {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ResourceCreate3d {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

/// A host pointer to guest RAM used as a renderer I/O vector.
#[derive(Clone, Copy, Debug)]
pub struct HostBuffer {
    pub ptr: *mut u8,
    pub len: usize,
}

// SAFETY: the pointer refers to guest RAM owned by the VM for at least as long
// as the renderer attachment. Access is synchronized by the device lock.
unsafe impl Send for HostBuffer {}
unsafe impl Sync for HostBuffer {}

// SAFETY: mapped pointers are owned by the renderer and only used through the
// mapper while their resource is alive, under the same device lock.
unsafe impl Send for Resource {}

/// Host rendering interface. The real implementation lives in `aetheron-gpu`;
/// tests use a deterministic fake without a graphics driver.
pub trait Renderer3d: Send + Sync {
    fn capsets(&self) -> Vec<(u32, u32, u32)>;
    fn fill_caps(&self, id: u32, version: u32, out: &mut [u8]);
    fn context_create(&self, ctx: u32, name: &str, context_init: u32) -> i32;
    fn context_destroy(&self, ctx: u32);
    fn ctx_attach(&self, ctx: u32, res: u32);
    fn ctx_detach(&self, ctx: u32, res: u32);
    fn resource_create(&self, args: &ResourceCreate3d) -> i32;
    fn resource_unref(&self, res: u32);
    fn attach_iov(&self, res: u32, buffers: &[HostBuffer]) -> i32;
    fn detach_iov(&self, res: u32);
    #[allow(clippy::too_many_arguments)]
    fn transfer_write(&self, res: u32, ctx: u32, level: u32, stride: u32, layer: u32, b: Box3d, offset: u64) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn transfer_read(&self, res: u32, ctx: u32, level: u32, stride: u32, layer: u32, b: Box3d, offset: u64, into: Option<&mut [u8]>) -> i32;
    fn submit(&self, ctx: u32, cmd: &mut [u8]) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn create_blob(&self, ctx: u32, res: u32, mem: u32, flags: u32, id: u64, size: u64, buffers: &[HostBuffer]) -> i32;
    fn map(&self, res: u32) -> Option<(*mut u8, u64)>;
    fn unmap(&self, res: u32) -> i32;
    fn map_info(&self, res: u32) -> Option<u32>;
    fn create_fence(&self, ctx: u32, ring: u8, per_ring: bool, id: u64) -> i32;
}

#[derive(Clone, Copy)]
struct SignaledFence {
    ctx: u32,
    ring: u8,
    per_ring: bool,
    fence: u64,
}

#[derive(Clone, Copy)]
pub(super) struct PendingFence {
    pub head: u16,
    pub written: u32,
    pub ctx: u32,
    pub ring: u8,
    pub per_ring: bool,
    pub fence: u64,
}

pub(super) struct FenceState {
    queue: Mutex<VecDeque<SignaledFence>>,
    wake: Condvar,
    stop: AtomicBool,
}

/// Cloneable fence destination that does not borrow or lock the GPU device.
/// Safe to call directly from gfxstream's callback threads.
#[derive(Clone)]
pub struct GpuFenceSink {
    state: Arc<FenceState>,
}

impl GpuFenceSink {
    pub fn signal(&self, ctx: u32, ring: u8, per_ring: bool, fence: u64) {
        self.state.signal(SignaledFence { ctx, ring, per_ring, fence });
    }
}

impl FenceState {
    pub fn new() -> Self {
        Self { queue: Mutex::new(VecDeque::new()), wake: Condvar::new(), stop: AtomicBool::new(false) }
    }

    fn signal(&self, fence: SignaledFence) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(fence);
        drop(q);
        self.wake.notify_one();
    }

    fn wait(&self) -> VecDeque<SignaledFence> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        while q.is_empty() && !self.stop.load(AtomicOrdering::Acquire) {
            q = self.wake.wait(q).unwrap_or_else(|e| e.into_inner());
        }
        q.drain(..).collect()
    }

    fn shutdown(&self) {
        self.stop.store(true, AtomicOrdering::Release);
        self.wake.notify_all();
    }
}

impl Drop for GpuDev {
    fn drop(&mut self) {
        self.fence_state.shutdown();
    }
}

impl VirtioPci<GpuDev> {
    /// Fence callback destination independent of the device lock.
    pub fn fence_sink(&self) -> GpuFenceSink {
        GpuFenceSink { state: self.lock().dev.fence_state.clone() }
    }

    /// Creates a 3D-capable GPU. The renderer and mapper are shared with the
    /// machine, which also receives renderer fence callbacks.
    pub fn new_gpu_3d(
        mem: Arc<dyn GuestMemory>,
        scanout: SharedScanout,
        width: u32,
        height: u32,
        renderer: Arc<dyn Renderer3d>,
        mapper: Arc<dyn GuestMapper>,
    ) -> VirtioGpu {
        let capsets = renderer.capsets();
        let gpu = Self::new_gpu(mem, scanout, width, height).with_shared_memory(SHM_HOST_VISIBLE, HOST_VISIBLE_SIZE);
        let core = gpu.core();
        {
            let mut g = lock_core(&core);
            g.t.device_features |= FEATURE_VIRGL | FEATURE_RESOURCE_BLOB | FEATURE_CONTEXT_INIT;
            le::put_u32(&mut g.t.device_config, 12, capsets.len() as u32);
            g.dev.renderer = Some(renderer);
            g.dev.mapper = Some(mapper);
            g.dev.start_fence_worker(Arc::downgrade(&core));
        }
        gpu
    }
}

impl GpuDev {
    /// Called by the renderer on any thread. It only queues the signal; the
    /// renderer's internal lock is never held while completing descriptors.
    pub fn signal_fence(&self, ctx: u32, ring: u8, per_ring: bool, fence: u64) {
        self.fence_state.signal(SignaledFence { ctx, ring, per_ring, fence });
    }

    fn start_fence_worker(&self, core: Weak<Mutex<Core<GpuDev>>>) {
        let state = self.fence_state.clone();
        std::thread::spawn(move || {
            while !state.stop.load(AtomicOrdering::Acquire) {
                let signals = state.wait();
                if signals.is_empty() {
                    continue;
                }
                let Some(core) = core.upgrade() else { break };
                let mut g = lock_core(&core);
                let Core { t, dev } = &mut *g;
                dev.complete_fences(t, signals);
            }
        });
    }

    fn complete_fences(&mut self, t: &mut Transport, signals: VecDeque<SignaledFence>) {
        let mut completed = Vec::new();
        for signal in signals {
            let mut i = 0;
            while i < self.pending.len() {
                let p = self.pending[i];
                let same_timeline = p.per_ring == signal.per_ring
                    && (!p.per_ring || (p.ctx == signal.ctx && p.ring == signal.ring));
                if same_timeline && p.fence <= signal.fence {
                    completed.push(p);
                    self.pending.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        if completed.is_empty() {
            return;
        }
        for p in completed {
            t.push_used(0, p.head, p.written);
        }
        t.notify_queue(0);
    }

    fn renderer(&self) -> Option<Arc<dyn Renderer3d>> {
        self.renderer.clone()
    }

    pub(super) fn process_3d(&mut self, t: &Transport, ty: u32, cmd: &mut Vec<u8>, resp: &mut Vec<u8>) -> Option<u32> {
        let renderer = self.renderer()?;
        let u = |off: usize| le::u32_at(cmd, off);
        let ctx = u(16);
        let response = match ty {
            GET_CAPSET_INFO => {
                let index = u(24) as usize;
                let Some(&(id, version, size)) = renderer.capsets().get(index) else {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                };
                resp.resize(40, 0);
                for (i, value) in [id, version, size].into_iter().enumerate() {
                    le::put_u32(resp, 24 + i * 4, value);
                }
                RESP_OK_CAPSET_INFO
            }
            GET_CAPSET => {
                let (id, version) = (u(24), u(28));
                let Some(&(_, _, size)) = renderer.capsets().iter().find(|c| c.0 == id) else {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                };
                resp.resize(24 + size as usize, 0);
                renderer.fill_caps(id, version, &mut resp[24..]);
                RESP_OK_CAPSET
            }
            CTX_CREATE => {
                let n = (u(24) as usize).min(64);
                if ctx == 0 || self.contexts.contains_key(&ctx) || 32usize.saturating_add(n) > cmd.len() {
                    RESP_ERR_INVALID_CONTEXT
                } else {
                    let name = String::from_utf8_lossy(&cmd[32..32 + n]);
                    match renderer.context_create(ctx, &name, u(28)) {
                        0 => {
                            self.contexts.insert(ctx, true);
                            RESP_OK_NODATA
                        }
                        rc => {
                            trace_once!(format!("gpu-context-{ctx}-{rc}"), "virtio-gpu: context {ctx} creation failed: {rc}");
                            RESP_ERR_UNSPEC
                        }
                    }
                }
            }
            CTX_DESTROY => {
                if self.contexts.remove(&ctx).is_none() {
                    RESP_ERR_INVALID_CONTEXT
                } else {
                    renderer.context_destroy(ctx);
                    RESP_OK_NODATA
                }
            }
            CTX_ATTACH_RESOURCE | CTX_DETACH_RESOURCE => {
                let id = u(24);
                if !self.contexts.contains_key(&ctx) {
                    RESP_ERR_INVALID_CONTEXT
                } else if !self.resources.contains_key(&id) {
                    RESP_ERR_INVALID_RESOURCE
                } else {
                    if self.resources.get(&id).is_some_and(|r| r.is_3d) {
                        if ty == CTX_ATTACH_RESOURCE {
                            renderer.ctx_attach(ctx, id);
                        } else {
                            renderer.ctx_detach(ctx, id);
                        }
                    }
                    RESP_OK_NODATA
                }
            }
            RES_CREATE_3D => {
                if cmd.len() < 68 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let args = ResourceCreate3d {
                    handle: u(24),
                    target: u(28),
                    format: u(32),
                    bind: u(36),
                    width: u(40),
                    height: u(44),
                    depth: u(48),
                    array_size: u(52),
                    last_level: u(56),
                    nr_samples: u(60),
                    flags: u(64),
                };
                if args.handle == 0 || self.resources.contains_key(&args.handle) {
                    RESP_ERR_INVALID_RESOURCE
                } else if renderer.resource_create(&args) != 0 {
                    RESP_ERR_UNSPEC
                } else {
                    self.resources.insert(
                        args.handle,
                        Resource { is_3d: true, format: args.format, width: args.width, height: args.height, ..Resource::default() },
                    );
                    RESP_OK_NODATA
                }
            }
            TRANSFER_TO_HOST_3D | TRANSFER_FROM_HOST_3D => {
                if cmd.len() < 72 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let b = Box3d { x: u(24), y: u(28), z: u(32), w: u(36), h: u(40), d: u(44) };
                let (offset, id, level, stride, layer) = (le::u64_at(cmd, 48), u(56), u(60), u(64), u(68));
                if !self.resources.get(&id).is_some_and(|r| r.is_3d) {
                    RESP_ERR_INVALID_RESOURCE
                } else {
                    let rc = if ty == TRANSFER_TO_HOST_3D {
                        renderer.transfer_write(id, ctx, level, stride, layer, b, offset)
                    } else {
                        renderer.transfer_read(id, ctx, level, stride, layer, b, offset, None)
                    };
                    if rc == 0 { RESP_OK_NODATA } else { RESP_ERR_INVALID_PARAMETER }
                }
            }
            SUBMIT_3D => {
                let size = u(24) as usize;
                if !self.contexts.contains_key(&ctx) {
                    RESP_ERR_INVALID_CONTEXT
                } else if 32usize.saturating_add(size) > cmd.len() {
                    RESP_ERR_INVALID_PARAMETER
                } else {
                    match renderer.submit(ctx, &mut cmd[32..32 + size]) {
                        0 => RESP_OK_NODATA,
                        rc => {
                            trace_once!(format!("gpu-submit-{ctx}-{rc}"), "virtio-gpu: submit on context {ctx} failed: {rc}");
                            RESP_ERR_INVALID_PARAMETER
                        }
                    }
                }
            }
            RES_CREATE_BLOB => {
                let (id, mem, flags, n) = (u(24), u(28), u(32), u(36) as usize);
                let (blob_id, size) = (le::u64_at(cmd, 40), le::u64_at(cmd, 48));
                if id == 0 || self.resources.contains_key(&id) {
                    RESP_ERR_INVALID_RESOURCE
                } else if 56usize.saturating_add(n.saturating_mul(16)) > cmd.len() {
                    RESP_ERR_INVALID_PARAMETER
                } else {
                    let backing = (0..n).map(|i| (le::u64_at(cmd, 56 + i * 16), le::u32_at(cmd, 56 + i * 16 + 8))).collect();
                    self.resources.insert(
                        id,
                        Resource { is_3d: true, blob: true, blob_mem: mem, backing, ..Resource::default() },
                    );
                    let valid = !matches!(mem, BLOB_MEM_GUEST | BLOB_MEM_HOST3D_GUEST) || self.build_iov(t, id);
                    if !valid {
                        self.resources.remove(&id);
                        RESP_ERR_INVALID_PARAMETER
                    } else {
                        let iov = self.resources.get(&id).map_or(&[][..], |r| &r.iov[..]);
                        match renderer.create_blob(ctx, id, mem, flags, blob_id, size, iov) {
                            0 => RESP_OK_NODATA,
                            rc => {
                                self.resources.remove(&id);
                                trace_once!(format!("gpu-blob-{rc}"), "virtio-gpu: blob creation failed: {rc}");
                                RESP_ERR_UNSPEC
                            }
                        }
                    }
                }
            }
            SET_SCANOUT_BLOB => {
                if cmd.len() < 84 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let (scanout, id) = (u(40), u(44));
                if scanout != 0 {
                    RESP_ERR_INVALID_SCANOUT
                } else if id == 0 {
                    self.scanout_resource = 0;
                    lock_scanout(&self.scanout).enabled = false;
                    RESP_OK_NODATA
                } else if !self.resources.contains_key(&id) {
                    RESP_ERR_INVALID_RESOURCE
                } else {
                    let (w, h) = (u(48), u(52));
                    if let Some(r) = self.resources.get_mut(&id) {
                        r.width = w;
                        r.height = h;
                        r.format = u(56);
                        r.stride = u(64);
                        r.offset = u(80);
                    }
                    self.scanout_resource = id;
                    self.scan = (u(24), u(28), u(32), u(36));
                    self.flush_to_scanout(id, 0, 0, w, h);
                    RESP_OK_NODATA
                }
            }
            RES_MAP_BLOB => {
                let id = u(24);
                let offset = le::u64_at(cmd, 32);
                if !self.resources.get(&id).is_some_and(|r| r.blob) {
                    RESP_ERR_INVALID_RESOURCE
                } else if self.resources.get(&id).is_some_and(|r| r.mapped) {
                    RESP_ERR_INVALID_PARAMETER
                } else if let Some((hva, size)) = renderer.map(id) {
                    let mapped_size = page_up(size);
                    if offset & 0xfff != 0 || offset.checked_add(mapped_size).is_none_or(|end| end > HOST_VISIBLE_SIZE) {
                        renderer.unmap(id);
                        RESP_ERR_INVALID_PARAMETER
                    } else {
                        let mapped = self.mapped_base == 0
                            || self.mapper.as_ref().is_some_and(|m| m.map(hva, self.mapped_base + offset, mapped_size, true));
                        if !mapped {
                            renderer.unmap(id);
                            RESP_ERR_UNSPEC
                        } else {
                            if let Some(r) = self.resources.get_mut(&id) {
                                r.mapped = true;
                                r.map_hva = hva;
                                r.map_size = size;
                                r.map_offset = offset;
                            }
                            resp.resize(32, 0);
                            le::put_u32(resp, 24, renderer.map_info(id).unwrap_or(1));
                            RESP_OK_MAP_INFO
                        }
                    }
                } else {
                    RESP_ERR_UNSPEC
                }
            }
            RES_UNMAP_BLOB => {
                let id = u(24);
                if !self.resources.get(&id).is_some_and(|r| r.mapped) {
                    RESP_ERR_INVALID_RESOURCE
                } else {
                    self.unmap_blob(id);
                    RESP_OK_NODATA
                }
            }
            _ => return None,
        };
        Some(response)
    }

    pub(super) fn build_iov(&mut self, t: &Transport, id: u32) -> bool {
        let Some(r) = self.resources.get_mut(&id) else { return false };
        r.iov.clear();
        for &(start, len) in &r.backing {
            let (mut gpa, mut left) = (start, len as u64);
            while left != 0 {
                // Start with a large vector and shrink only at RAM region
                // boundaries. This avoids one vector per 4 KiB page.
                let mut n = left.min(64 << 20);
                while n > 4096 && t.mem.host_ptr(gpa, n as usize).is_none() {
                    n /= 2;
                }
                let Some(ptr) = t.mem.host_ptr(gpa, n as usize) else {
                    r.iov.clear();
                    trace_once!("gpu-iov", "virtio-gpu: backing at 0x{gpa:x} is outside guest RAM");
                    return false;
                };
                r.iov.push(HostBuffer { ptr, len: n as usize });
                gpa = gpa.saturating_add(n);
                left -= n;
            }
        }
        true
    }

    pub(super) fn read_back_3d(&mut self, id: u32) -> bool {
        let Some(renderer) = self.renderer() else { return false };
        let mem = self.mem.clone();
        let Some(r) = self.resources.get_mut(&id) else { return false };
        if r.width == 0 || r.height == 0 {
            return false;
        }
        let bytes = (r.width as usize).saturating_mul(r.height as usize).saturating_mul(4);
        if r.pixels.len() != bytes {
            r.pixels.resize(bytes, 0);
        }
        if r.blob && r.blob_mem == BLOB_MEM_GUEST {
            let stride = if r.stride == 0 { r.width * 4 } else { r.stride };
            for row in 0..r.height {
                let src = r.offset as u64 + row as u64 * stride as u64;
                let start = row as usize * r.width as usize * 4;
                let end = start + r.width as usize * 4;
                if !copy_from_backing(&*mem, &r.backing, src, &mut r.pixels[start..end]) {
                    return false;
                }
            }
            true
        } else {
            let b = Box3d { x: 0, y: 0, z: 0, w: r.width, h: r.height, d: 1 };
            renderer.transfer_read(id, 0, 0, r.width * 4, 0, b, 0, Some(&mut r.pixels)) == 0
        }
    }

    fn unmap_blob(&mut self, id: u32) {
        let renderer = self.renderer();
        let mapper = self.mapper.clone();
        let Some(r) = self.resources.get_mut(&id) else { return };
        if !r.mapped {
            return;
        }
        if self.mapped_base != 0 {
            if let Some(mapper) = &mapper {
                mapper.unmap(self.mapped_base + r.map_offset, page_up(r.map_size));
            }
        }
        if let Some(renderer) = renderer {
            renderer.unmap(id);
        }
        r.mapped = false;
        r.map_hva = std::ptr::null_mut();
    }

    pub(super) fn destroy_resource(&mut self, id: u32) {
        self.unmap_blob(id);
        if let Some(renderer) = self.renderer() {
            if self.resources.get(&id).is_some_and(|r| r.is_3d && !r.blob && !r.iov.is_empty()) {
                renderer.detach_iov(id);
            }
            renderer.resource_unref(id);
        }
    }

    pub(super) fn release_3d(&mut self) {
        let ids: Vec<u32> = self.resources.keys().copied().collect();
        for id in ids {
            self.destroy_resource(id);
        }
        if let Some(renderer) = self.renderer() {
            for (&ctx, _) in &self.contexts {
                renderer.context_destroy(ctx);
            }
        }
        self.contexts.clear();
    }

    pub(super) fn remap_blobs(&mut self, base: u64) {
        if base == self.mapped_base {
            return;
        }
        let old = self.mapped_base;
        for r in self.resources.values_mut().filter(|r| r.mapped) {
            if old != 0 {
                if let Some(mapper) = &self.mapper {
                    mapper.unmap(old + r.map_offset, page_up(r.map_size));
                }
            }
            if base != 0 {
                if let Some(mapper) = &self.mapper {
                    mapper.map(r.map_hva, base + r.map_offset, page_up(r.map_size), true);
                }
            }
        }
        self.mapped_base = base;
    }
}

fn page_up(size: u64) -> u64 {
    size.saturating_add(0xfff) & !0xfff
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_pci::testutil::*;
    use aetheron_core::{PciDevice, VecMemory};
    use std::sync::Mutex as StdMutex;

    const CMD: u64 = 0x10_000;
    const RESP: u64 = 0x20_000;
    const BAR2: u64 = 0x40_0000_0000;

    #[derive(Default)]
    struct FakeRenderer {
        blobs: StdMutex<HashMap<u32, Vec<u8>>>,
        submissions: StdMutex<Vec<Vec<u8>>>,
    }

    impl Renderer3d for FakeRenderer {
        fn capsets(&self) -> Vec<(u32, u32, u32)> {
            vec![(3, 1, 116), (8, 1, 16), (9, 1, 16)]
        }
        fn fill_caps(&self, id: u32, _version: u32, out: &mut [u8]) {
            out.fill(id as u8);
        }
        fn context_create(&self, _ctx: u32, _name: &str, _init: u32) -> i32 { 0 }
        fn context_destroy(&self, _ctx: u32) {}
        fn ctx_attach(&self, _ctx: u32, _res: u32) {}
        fn ctx_detach(&self, _ctx: u32, _res: u32) {}
        fn resource_create(&self, _args: &ResourceCreate3d) -> i32 { 0 }
        fn resource_unref(&self, _res: u32) {}
        fn attach_iov(&self, _res: u32, _buffers: &[HostBuffer]) -> i32 { 0 }
        fn detach_iov(&self, _res: u32) {}
        fn transfer_write(&self, _r: u32, _c: u32, _l: u32, _s: u32, _t: u32, _b: Box3d, _o: u64) -> i32 { 0 }
        fn transfer_read(&self, _r: u32, _c: u32, _l: u32, _s: u32, _t: u32, _b: Box3d, _o: u64, into: Option<&mut [u8]>) -> i32 {
            if let Some(out) = into {
                out.fill(0x80);
            }
            0
        }
        fn submit(&self, _ctx: u32, cmd: &mut [u8]) -> i32 {
            self.submissions.lock().unwrap().push(cmd.to_vec());
            0
        }
        fn create_blob(&self, _c: u32, _r: u32, _m: u32, _f: u32, _i: u64, _s: u64, _b: &[HostBuffer]) -> i32 { 0 }
        fn map(&self, res: u32) -> Option<(*mut u8, u64)> {
            let mut blobs = self.blobs.lock().unwrap();
            let data = blobs.entry(res).or_insert_with(|| vec![0; 8192]);
            Some((data.as_mut_ptr(), data.len() as u64))
        }
        fn unmap(&self, _res: u32) -> i32 { 0 }
        fn map_info(&self, _res: u32) -> Option<u32> { Some(1) }
        fn create_fence(&self, _ctx: u32, _ring: u8, _per_ring: bool, _id: u64) -> i32 { 0 }
    }

    #[derive(Default)]
    struct FakeMapper {
        mapped: StdMutex<Vec<(u64, u64)>>,
        unmapped: StdMutex<Vec<(u64, u64)>>,
    }

    impl GuestMapper for FakeMapper {
        fn map(&self, _host: *mut u8, gpa: u64, size: u64, _writable: bool) -> bool {
            self.mapped.lock().unwrap().push((gpa, size));
            true
        }
        fn unmap(&self, gpa: u64, size: u64) {
            self.unmapped.lock().unwrap().push((gpa, size));
        }
    }

    fn machine() -> (VirtioGpu, Arc<VecMemory>, Arc<FakeRenderer>, Arc<FakeMapper>) {
        let mem = mem(1 << 20);
        let scanout = Arc::new(Mutex::new(ScanoutBuffer::new()));
        let renderer = Arc::new(FakeRenderer::default());
        let mapper = Arc::new(FakeMapper::default());
        let mut gpu = VirtioGpu::new_gpu_3d(mem.clone(), scanout, 1280, 720, renderer.clone(), mapper.clone());
        bring_up(&mut gpu, 2, 8);
        (gpu, mem, renderer, mapper)
    }

    fn send(dev: &mut VirtioGpu, mem: &VecMemory, ring: &mut Ring, words: &[u32], extra: &[u8]) -> u32 {
        let mut bytes: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
        bytes.extend_from_slice(extra);
        mem.write(CMD, &bytes);
        ring.desc(0, CMD, bytes.len() as u32, 1, 1);
        ring.desc(1, RESP, 16384, 2, 0);
        ring.publish(0);
        dev.bar_write(0x3000, 4, 0);
        mem.read_u32(RESP).unwrap()
    }

    #[test]
    fn capsets_contexts_and_submission_reach_the_renderer() {
        let (mut dev, mem, renderer, _) = machine();
        let mut ring = Ring::new(&mem, 0);
        assert_eq!(send(&mut dev, &mem, &mut ring, &[GET_CAPSET_INFO, 0, 0, 0, 0, 0, 0], &[]), RESP_OK_CAPSET_INFO);
        assert_eq!(mem.read_u32(RESP + 24), Some(3));
        assert_eq!(mem.read_u32(RESP + 32), Some(116));
        assert_eq!(send(&mut dev, &mem, &mut ring, &[GET_CAPSET, 0, 0, 0, 0, 0, 8, 1], &[]), RESP_OK_CAPSET);
        assert_eq!(mem.read_u32(RESP + 24), Some(0x0808_0808));
        assert_eq!(send(&mut dev, &mem, &mut ring, &[CTX_CREATE, 0, 0, 0, 7, 0, 4, 8], b"game"), RESP_OK_NODATA);
        assert_eq!(send(&mut dev, &mem, &mut ring, &[SUBMIT_3D, 0, 0, 0, 7, 0, 4, 0], &[1, 2, 3, 4]), RESP_OK_NODATA);
        assert_eq!(renderer.submissions.lock().unwrap().as_slice(), &[vec![1, 2, 3, 4]]);
    }

    #[test]
    fn blob_mapping_tracks_bar2_moves() {
        let (mut dev, mem, _, mapper) = machine();
        let mut ring = Ring::new(&mem, 0);
        dev.lock().dev.remap_blobs(BAR2);
        // resource 4, host3d memory, no guest backing, blob id 1, 8 KiB.
        let create = [RES_CREATE_BLOB, 0, 0, 0, 0, 0, 4, 2, 0, 0, 1, 0, 8192, 0];
        assert_eq!(send(&mut dev, &mem, &mut ring, &create, &[]), RESP_OK_NODATA);
        let map = [RES_MAP_BLOB, 0, 0, 0, 0, 0, 4, 0, 0x2000, 0];
        assert_eq!(send(&mut dev, &mem, &mut ring, &map, &[]), RESP_OK_MAP_INFO);
        assert_eq!(mapper.mapped.lock().unwrap().as_slice(), &[(BAR2 + 0x2000, 8192)]);
        dev.lock().dev.remap_blobs(BAR2 + HOST_VISIBLE_SIZE);
        assert_eq!(mapper.unmapped.lock().unwrap().as_slice(), &[(BAR2 + 0x2000, 8192)]);
        assert_eq!(mapper.mapped.lock().unwrap().last(), Some(&(BAR2 + HOST_VISIBLE_SIZE + 0x2000, 8192)));
    }

    #[test]
    fn fence_completes_without_taking_the_device_lock_in_the_callback() {
        let (mut dev, mem, _, _) = machine();
        let mut ring = Ring::new(&mem, 0);
        let sink = dev.fence_sink();
        // Fenced submit: response is written, descriptor stays pending.
        let submit = [SUBMIT_3D, FLAG_FENCE, 11, 0, 7, 0, 4, 0];
        assert_eq!(send(&mut dev, &mem, &mut ring, &[CTX_CREATE, 0, 0, 0, 7, 0, 0, 8], &[]), RESP_OK_NODATA);
        let before = ring.used_idx();
        assert_eq!(send(&mut dev, &mem, &mut ring, &submit, &[1, 2, 3, 4]), RESP_OK_NODATA);
        assert_eq!(ring.used_idx(), before);
        sink.signal(7, 0, false, 11);
        for _ in 0..100 {
            if ring.used_idx() == before + 1 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("fence did not complete the control descriptor");
    }
}
