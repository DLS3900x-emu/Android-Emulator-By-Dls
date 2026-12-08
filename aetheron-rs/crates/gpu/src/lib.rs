//! Host GPU rendering through Google's gfxstream renderer.
//!
//! The emulator and all FFI declarations are written in Rust. Google's
//! prebuilt `libgfxstream_backend.dll` is loaded from the user's Android
//! Emulator installation; it is never bundled with Aetheron.

mod bindings;

use aetheron_devices::virtio_gpu::{Box3d, HostBuffer, Renderer3d, ResourceCreate3d};
use bindings::*;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Backend used for Android's OpenGL ES commands. Android Vulkan commands
/// always use the PC's Vulkan driver when it is available.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpuBackend {
    OpenGl,
    DirectX,
    Vulkan,
}

impl GpuBackend {
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenGl => "OpenGL",
            Self::DirectX => "DirectX (ANGLE on Direct3D 11)",
            Self::Vulkan => "Vulkan (ANGLE on Vulkan)",
        }
    }
}

pub type FenceCallback = Arc<dyn Fn(u32, u8, bool, u64) + Send + Sync>;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::CString;
    use std::mem;
    use std::ptr;
    use windows_sys::Win32::System::Environment::SetEnvironmentVariableW;
    use windows_sys::Win32::System::LibraryLoader::*;

    struct Api {
        init: unsafe extern "C" fn(*mut StreamRendererParam, u64) -> i32,
        teardown: unsafe extern "C" fn(),
        resource_create: unsafe extern "C" fn(*mut ResourceCreateArgs, *mut Iovec, u32) -> i32,
        resource_unref: unsafe extern "C" fn(u32),
        context_create: unsafe extern "C" fn(u32, u32, *const i8, u32) -> i32,
        context_destroy: unsafe extern "C" fn(u32),
        submit: unsafe extern "C" fn(*mut RendererCommand) -> i32,
        transfer_read: unsafe extern "C" fn(u32, u32, u32, u32, u32, *mut Box3, u64, *mut Iovec, i32) -> i32,
        transfer_write: unsafe extern "C" fn(u32, u32, i32, u32, u32, *mut Box3, u64, *mut Iovec, u32) -> i32,
        get_cap_set: unsafe extern "C" fn(u32, *mut u32, *mut u32),
        fill_caps: unsafe extern "C" fn(u32, u32, *mut c_void),
        attach_iov: unsafe extern "C" fn(i32, *mut Iovec, i32) -> i32,
        detach_iov: unsafe extern "C" fn(i32, *mut *mut Iovec, *mut i32),
        ctx_attach: unsafe extern "C" fn(i32, i32),
        ctx_detach: unsafe extern "C" fn(i32, i32),
        create_blob: unsafe extern "C" fn(u32, u32, *const CreateBlob, *const Iovec, u32, *const RendererHandle) -> i32,
        map: unsafe extern "C" fn(u32, *mut *mut c_void, *mut u64) -> i32,
        unmap: unsafe extern "C" fn(u32) -> i32,
        map_info: Option<unsafe extern "C" fn(u32, *mut u32) -> i32>,
        create_fence: unsafe extern "C" fn(*const RendererFence) -> i32,
    }

    struct CallbackState {
        fence: FenceCallback,
    }

    pub struct Renderer {
        api: Api,
        backend: GpuBackend,
        capsets: Vec<(u32, u32, u32)>,
        initialized: bool,
        // Stable address: the C callback receives a pointer to this allocation.
        callback: Box<CallbackState>,
    }

    // The loaded renderer is explicitly documented as thread-safe for these
    // entry points. No Windows handle or Rust reference crosses the boundary.
    unsafe impl Send for Renderer {}
    unsafe impl Sync for Renderer {}

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn env(key: &str, value: Option<&str>) {
        let k = wide(key);
        let v = value.map(wide);
        // SAFETY: both strings are NUL terminated and live for the call.
        unsafe { SetEnvironmentVariableW(k.as_ptr(), v.as_ref().map_or(ptr::null(), |v| v.as_ptr())) };
    }

    fn file_exists(path: &Path) -> bool {
        path.is_file()
    }

    fn load_dll(path: &Path) -> Result<*mut c_void, String> {
        let path = wide(&path.to_string_lossy());
        // SAFETY: `path` is NUL terminated; flags restrict dependency lookup.
        let module = unsafe {
            LoadLibraryExW(
                path.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        };
        if module.is_null() {
            Err(format!("Windows error {}", unsafe { windows_sys::Win32::Foundation::GetLastError() }))
        } else {
            Ok(module)
        }
    }

    unsafe fn symbol<T: Copy>(module: *mut c_void, name: &'static [u8]) -> Result<T, String> {
        // SAFETY: the module remains loaded for the lifetime of the process.
        let p = unsafe { GetProcAddress(module, name.as_ptr()) };
        let p = p.ok_or_else(|| format!("missing {}", String::from_utf8_lossy(&name[..name.len() - 1])))?;
        if mem::size_of::<T>() != mem::size_of_val(&p) {
            return Err("invalid function pointer size".into());
        }
        // SAFETY: each caller selects the signature declared by gfxstream's C API.
        Ok(unsafe { mem::transmute_copy(&p) })
    }

    extern "C" fn on_fence(user: *mut c_void, fence: *mut RendererFence) {
        if user.is_null() || fence.is_null() {
            return;
        }
        // SAFETY: `user` points to the boxed CallbackState owned by Renderer.
        let (state, fence) = unsafe { (&*(user as *const CallbackState), &*fence) };
        (state.fence)(
            fence.ctx_id,
            fence.ring_idx,
            fence.flags & FENCE_RING_IDX != 0,
            fence.fence_id,
        );
    }

    extern "C" fn on_debug(_user: *mut c_void, debug: *mut RendererDebug) {
        if debug.is_null() {
            return;
        }
        // SAFETY: gfxstream supplies a valid debug record for this call.
        let message = unsafe { (*debug).message };
        if message.is_null() {
            return;
        }
        // SAFETY: gfxstream messages are NUL-terminated strings.
        let message = unsafe { std::ffi::CStr::from_ptr(message) };
        aetheron_core::log::log(&format!("gfxstream: {}", message.to_string_lossy()));
    }

    impl Renderer {
        pub fn load(dir: &Path, backend: GpuBackend) -> Result<Self, String> {
            let candidates = [dir.join("lib64"), dir.to_path_buf(), dir.join("emulator/lib64")];
            let lib64 = candidates
                .into_iter()
                .find(|p| file_exists(&p.join("libgfxstream_backend.dll")))
                .ok_or_else(|| format!("libgfxstream_backend.dll not found in {}", dir.display()))?;

            // SAFETY: these calls change process-wide DLL search policy before
            // the renderer is loaded. The UI performs renderer setup once.
            unsafe {
                SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
                let lib64w = wide(&lib64.to_string_lossy());
                if AddDllDirectory(lib64w.as_ptr()).is_null() {
                    return Err("cannot add the renderer DLL directory".into());
                }
            }

            if backend == GpuBackend::OpenGl {
                env("ANDROID_EGL_ON_EGL", Some("0"));
                env("ANDROID_GFXSTREAM_EGL", Some("0"));
                env("ANGLE_DEFAULT_PLATFORM", None);
            } else {
                let angle = lib64.join("gles_angle");
                if !file_exists(&angle.join("libEGL.dll")) || !file_exists(&angle.join("libGLESv2.dll")) {
                    return Err("ANGLE is missing from lib64\\gles_angle".into());
                }
                // SAFETY: same process-wide setup as above.
                unsafe {
                    let anglew = wide(&angle.to_string_lossy());
                    if AddDllDirectory(anglew.as_ptr()).is_null() {
                        return Err("cannot add the ANGLE DLL directory".into());
                    }
                }
                env("ANGLE_DEFAULT_PLATFORM", Some(if backend == GpuBackend::DirectX { "d3d11" } else { "vulkan" }));
                env("ANDROID_EGL_ON_EGL", Some("1"));
                env("ANDROID_GFXSTREAM_EGL", Some("1"));
                for name in ["d3dcompiler_47.dll", "libGLESv2.dll", "libEGL.dll"] {
                    let path = angle.join(name);
                    if file_exists(&path) {
                        load_dll(&path).map_err(|e| format!("cannot load {}: {e}", path.display()))?;
                    }
                }
            }

            let path = lib64.join("libgfxstream_backend.dll");
            let module = load_dll(&path).map_err(|e| {
                format!("cannot load {}: {e}; install the Microsoft Visual C++ 2015-2022 x64 runtime", path.display())
            })?;
            // SAFETY: all symbols use the public gfxstream stream_renderer ABI.
            let api = unsafe {
                Api {
                    init: symbol(module, b"stream_renderer_init\0")?,
                    teardown: symbol(module, b"stream_renderer_teardown\0")?,
                    resource_create: symbol(module, b"stream_renderer_resource_create\0")?,
                    resource_unref: symbol(module, b"stream_renderer_resource_unref\0")?,
                    context_create: symbol(module, b"stream_renderer_context_create\0")?,
                    context_destroy: symbol(module, b"stream_renderer_context_destroy\0")?,
                    submit: symbol(module, b"stream_renderer_submit_cmd\0")?,
                    transfer_read: symbol(module, b"stream_renderer_transfer_read_iov\0")?,
                    transfer_write: symbol(module, b"stream_renderer_transfer_write_iov\0")?,
                    get_cap_set: symbol(module, b"stream_renderer_get_cap_set\0")?,
                    fill_caps: symbol(module, b"stream_renderer_fill_caps\0")?,
                    attach_iov: symbol(module, b"stream_renderer_resource_attach_iov\0")?,
                    detach_iov: symbol(module, b"stream_renderer_resource_detach_iov\0")?,
                    ctx_attach: symbol(module, b"stream_renderer_ctx_attach_resource\0")?,
                    ctx_detach: symbol(module, b"stream_renderer_ctx_detach_resource\0")?,
                    create_blob: symbol(module, b"stream_renderer_create_blob\0")?,
                    map: symbol(module, b"stream_renderer_resource_map\0")?,
                    unmap: symbol(module, b"stream_renderer_resource_unmap\0")?,
                    map_info: symbol(module, b"stream_renderer_resource_map_info\0").ok(),
                    create_fence: symbol(module, b"stream_renderer_create_fence\0")?,
                }
            };
            let callback = Box::new(CallbackState { fence: Arc::new(|_, _, _, _| {}) });
            Ok(Self { api, backend, capsets: Vec::new(), initialized: false, callback })
        }

        pub fn init(&mut self, width: u32, height: u32, fence: FenceCallback) -> Result<(), String> {
            if self.initialized {
                return Err("the renderer is already initialized".into());
            }
            self.callback.fence = fence;
            let mut flags = FLAG_GLES | FLAG_VK;
            if self.backend != GpuBackend::OpenGl {
                flags |= FLAG_EGL;
            }
            let mut initialized = false;
            for attempt in 0..2 {
                let mut params = [
                    StreamRendererParam { key: PARAM_USER_DATA, value: (&*self.callback as *const CallbackState) as u64 },
                    StreamRendererParam { key: PARAM_RENDERER_FLAGS, value: flags },
                    StreamRendererParam { key: PARAM_FENCE_CALLBACK, value: on_fence as *const () as usize as u64 },
                    StreamRendererParam { key: PARAM_WIN0_WIDTH, value: width as u64 },
                    StreamRendererParam { key: PARAM_WIN0_HEIGHT, value: height as u64 },
                    StreamRendererParam { key: PARAM_DEBUG_CALLBACK, value: on_debug as *const () as usize as u64 },
                ];
                // SAFETY: the parameter array and callback state outlive the call;
                // the callback state is boxed and never moves.
                let rc = unsafe { (self.api.init)(params.as_mut_ptr(), params.len() as u64) };
                if rc == 0 {
                    initialized = true;
                    self.initialized = true;
                    break;
                }
                if attempt == 0 && flags & FLAG_VK != 0 {
                    flags &= !FLAG_VK;
                } else {
                    break;
                }
            }
            if !initialized {
                return Err(format!("{} could not start; update the graphics driver or choose another renderer", self.backend.name()));
            }
            self.capsets.clear();
            for id in [3, 8, 9] {
                let (mut version, mut size) = (1, 0);
                // SAFETY: both output pointers are valid for u32 writes.
                unsafe { (self.api.get_cap_set)(id, &mut version, &mut size) };
                if size != 0 {
                    self.capsets.push((id, version.max(1), size));
                }
            }
            if self.capsets.is_empty() {
                return Err("the renderer offered no OpenGL ES or Vulkan capabilities".into());
            }
            Ok(())
        }
    }

    impl Drop for Renderer {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: Renderer owns the successfully initialized API instance.
                unsafe { (self.api.teardown)() };
            }
        }
    }

    fn iovecs(buffers: &[HostBuffer]) -> Vec<Iovec> {
        buffers.iter().map(|b| Iovec { base: b.ptr.cast(), len: b.len }).collect()
    }

    fn box3(b: Box3d) -> Box3 {
        Box3 { x: b.x, y: b.y, z: b.z, w: b.w, h: b.h, d: b.d }
    }

    impl Renderer3d for Renderer {
        fn capsets(&self) -> Vec<(u32, u32, u32)> {
            self.capsets.clone()
        }

        fn fill_caps(&self, id: u32, version: u32, out: &mut [u8]) {
            // SAFETY: the caller sizes `out` from get_cap_set's maximum.
            unsafe { (self.api.fill_caps)(id, version, out.as_mut_ptr().cast()) }
        }

        fn context_create(&self, ctx: u32, name: &str, context_init: u32) -> i32 {
            let name = CString::new(name.replace('\0', "")).unwrap_or_default();
            // SAFETY: CString is NUL terminated and lives through the call.
            unsafe { (self.api.context_create)(ctx, name.as_bytes().len() as u32, name.as_ptr(), context_init) }
        }

        fn context_destroy(&self, ctx: u32) {
            // SAFETY: destroying an unknown context is handled by gfxstream.
            unsafe { (self.api.context_destroy)(ctx) }
        }

        fn ctx_attach(&self, ctx: u32, res: u32) {
            unsafe { (self.api.ctx_attach)(ctx as i32, res as i32) }
        }

        fn ctx_detach(&self, ctx: u32, res: u32) {
            unsafe { (self.api.ctx_detach)(ctx as i32, res as i32) }
        }

        fn resource_create(&self, a: &ResourceCreate3d) -> i32 {
            let mut args = ResourceCreateArgs {
                handle: a.handle,
                target: a.target,
                format: a.format,
                bind: a.bind,
                width: a.width,
                height: a.height,
                depth: a.depth,
                array_size: a.array_size,
                last_level: a.last_level,
                nr_samples: a.nr_samples,
                flags: a.flags,
            };
            unsafe { (self.api.resource_create)(&mut args, ptr::null_mut(), 0) }
        }

        fn resource_unref(&self, res: u32) {
            unsafe { (self.api.resource_unref)(res) }
        }

        fn attach_iov(&self, res: u32, buffers: &[HostBuffer]) -> i32 {
            let mut iov = iovecs(buffers);
            unsafe { (self.api.attach_iov)(res as i32, iov.as_mut_ptr(), iov.len() as i32) }
        }

        fn detach_iov(&self, res: u32) {
            unsafe { (self.api.detach_iov)(res as i32, ptr::null_mut(), ptr::null_mut()) }
        }

        fn transfer_write(&self, res: u32, ctx: u32, level: u32, stride: u32, layer: u32, b: Box3d, offset: u64) -> i32 {
            let mut b = box3(b);
            unsafe { (self.api.transfer_write)(res, ctx, level as i32, stride, layer, &mut b, offset, ptr::null_mut(), 0) }
        }

        fn transfer_read(&self, res: u32, ctx: u32, level: u32, stride: u32, layer: u32, b: Box3d, offset: u64, into: Option<&mut [u8]>) -> i32 {
            let mut b = box3(b);
            let mut iov = into.map(|dst| Iovec { base: dst.as_mut_ptr().cast(), len: dst.len() });
            let (p, n) = iov.as_mut().map_or((ptr::null_mut(), 0), |i| (i as *mut Iovec, 1));
            unsafe { (self.api.transfer_read)(res, ctx, level, stride, layer, &mut b, offset, p, n) }
        }

        fn submit(&self, ctx: u32, cmd: &mut [u8]) -> i32 {
            let mut command = RendererCommand {
                ctx_id: ctx,
                cmd_size: cmd.len() as u32,
                cmd: cmd.as_mut_ptr(),
                num_in_fences: 0,
                fences: ptr::null_mut(),
            };
            unsafe { (self.api.submit)(&mut command) }
        }

        fn create_blob(&self, ctx: u32, res: u32, mem: u32, flags: u32, id: u64, size: u64, buffers: &[HostBuffer]) -> i32 {
            let blob = CreateBlob { blob_mem: mem, blob_flags: flags, blob_id: id, size };
            let iov = iovecs(buffers);
            unsafe { (self.api.create_blob)(ctx, res, &blob, iov.as_ptr(), iov.len() as u32, ptr::null()) }
        }

        fn map(&self, res: u32) -> Option<(*mut u8, u64)> {
            let (mut ptr, mut size) = (ptr::null_mut(), 0);
            let rc = unsafe { (self.api.map)(res, &mut ptr, &mut size) };
            (rc == 0 && !ptr.is_null() && size != 0).then_some((ptr.cast(), size))
        }

        fn unmap(&self, res: u32) -> i32 {
            unsafe { (self.api.unmap)(res) }
        }

        fn map_info(&self, res: u32) -> Option<u32> {
            let f = self.api.map_info?;
            let mut info = 1;
            (unsafe { f(res, &mut info) } == 0).then_some(info)
        }

        fn create_fence(&self, ctx: u32, ring: u8, per_ring: bool, id: u64) -> i32 {
            let fence = RendererFence {
                flags: FENCE | if per_ring { FENCE_RING_IDX } else { 0 },
                fence_id: id,
                ctx_id: ctx,
                ring_idx: ring,
            };
            unsafe { (self.api.create_fence)(&fence) }
        }
    }
}

#[cfg(windows)]
pub use imp::Renderer;

#[cfg(not(windows))]
pub struct Renderer;

#[cfg(not(windows))]
impl Renderer {
    pub fn load(_dir: &Path, _backend: GpuBackend) -> Result<Self, String> {
        Err("gfxstream rendering is available on Windows".into())
    }
}

/// Resolves the renderer directory without assuming Android Studio is installed.
pub fn find_renderer_dir(configured: &Path) -> Option<PathBuf> {
    if configured.as_os_str().is_empty() {
        return None;
    }
    [configured.join("lib64"), configured.to_path_buf(), configured.join("emulator/lib64")]
        .into_iter()
        .any(|p| p.join("libgfxstream_backend.dll").is_file())
        .then(|| configured.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_layouts_match_stream_renderer() {
        assert_eq!(std::mem::size_of::<StreamRendererParam>(), 16);
        assert_eq!(std::mem::size_of::<ResourceCreateArgs>(), 44);
        assert_eq!(std::mem::size_of::<CreateBlob>(), 24);
        assert_eq!(std::mem::size_of::<RendererFence>(), 24);
        assert_eq!(std::mem::size_of::<Box3>(), 24);
        assert_eq!(std::mem::size_of::<RendererCommand>(), 32);
        assert_eq!(std::mem::size_of::<RendererHandle>(), 16);
        assert_eq!(std::mem::size_of::<Iovec>(), 16);
        assert_eq!(std::mem::size_of::<RendererDebug>(), 16);
    }

    #[test]
    fn missing_directory_is_an_error() {
        assert!(find_renderer_dir(Path::new("")).is_none());
    }
}
