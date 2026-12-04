#include "gfxstream_renderer.h"

#include <cerrno>

#include "../common/log.h"

namespace Aetheron {

namespace {
constexpr uint32_t kCapsetIds[] = {3 /* GFXSTREAM_VULKAN */, 8 /* GFXSTREAM_GLES */, 9 /* GFXSTREAM_COMPOSER */};

bool FileExists(const std::wstring& p) { return GetFileAttributesW(p.c_str()) != INVALID_FILE_ATTRIBUTES; }

std::string Narrow(const std::wstring& w) {
    std::string s;
    for (wchar_t c : w) s += c < 128 ? char(c) : '?';
    return s;
}
}  // namespace

const char* GpuBackendName(GpuBackend b) {
    switch (b) {
        case GpuBackend::kOpenGL: return "OpenGL";
        case GpuBackend::kDirectX: return "DirectX (ANGLE on Direct3D 11)";
        case GpuBackend::kVulkan: return "Vulkan (ANGLE on Vulkan)";
    }
    return "?";
}

GfxstreamRenderer::~GfxstreamRenderer() {
    if (initialized_ && teardown_) teardown_();
    // The library keeps threads alive; it is intentionally not unloaded.
}

bool GfxstreamRenderer::Load(const std::wstring& emulator_dir, GpuBackend backend, std::string* error) {
    backend_ = backend;
    std::wstring lib64;
    for (const std::wstring& d : {emulator_dir + L"\\lib64", emulator_dir, emulator_dir + L"\\emulator\\lib64"}) {
        if (FileExists(d + L"\\libgfxstream_backend.dll")) {
            lib64 = d;
            break;
        }
    }
    if (lib64.empty()) {
        *error = "libgfxstream_backend.dll not found in " + Narrow(emulator_dir) +
                 " (choose the Android Emulator folder, e.g. %LOCALAPPDATA%\\Android\\Sdk\\emulator)";
        return false;
    }

    // Its helper DLLs (libandroid-emu-*.dll, abseil, protobuf) sit next to it.
    SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
    AddDllDirectory(lib64.c_str());

    if (backend == GpuBackend::kOpenGL) {
        // WGL on the desktop OpenGL driver (opengl32.dll).
        SetEnvironmentVariableW(L"ANDROID_EGL_ON_EGL", L"0");
        SetEnvironmentVariableW(L"ANDROID_GFXSTREAM_EGL", L"0");
        SetEnvironmentVariableW(L"ANGLE_DEFAULT_PLATFORM", nullptr);
    } else {
        // EGL on ANGLE. gfxstream opens libEGL.dll / libGLESv2.dll by name, so
        // the emulator's ANGLE build is loaded first from its own folder.
        const std::wstring angle = lib64 + L"\\gles_angle";
        if (!FileExists(angle + L"\\libEGL.dll") || !FileExists(angle + L"\\libGLESv2.dll")) {
            *error = "ANGLE (lib64\\gles_angle\\libEGL.dll) is missing from the emulator folder";
            return false;
        }
        AddDllDirectory(angle.c_str());
        SetEnvironmentVariableW(L"ANGLE_DEFAULT_PLATFORM", backend == GpuBackend::kDirectX ? L"d3d11" : L"vulkan");
        SetEnvironmentVariableW(L"ANDROID_EGL_ON_EGL", L"1");
        SetEnvironmentVariableW(L"ANDROID_GFXSTREAM_EGL", L"1");
        for (const wchar_t* dll : {L"\\d3dcompiler_47.dll", L"\\libGLESv2.dll", L"\\libEGL.dll"}) {
            const std::wstring p = angle + dll;
            if (FileExists(p) && !LoadLibraryExW(p.c_str(), nullptr, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
                                                                         LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)) {
                *error = "cannot load " + Narrow(p) + " (error " + std::to_string(GetLastError()) + ")";
                return false;
            }
        }
    }

    const std::wstring path = lib64 + L"\\libgfxstream_backend.dll";
    lib_ = LoadLibraryExW(path.c_str(), nullptr, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
    if (!lib_) {
        const DWORD e = GetLastError();
        *error = "cannot load libgfxstream_backend.dll (error " + std::to_string(e) +
                 (e == 126 ? ": a DLL it needs is missing - install the Microsoft Visual C++ 2015-2022 x64 "
                             "redistributable)"
                           : ")");
        return false;
    }
    bool ok = true;
    auto get = [&](auto& fn, const char* name) {
        fn = reinterpret_cast<std::remove_reference_t<decltype(fn)>>(GetProcAddress(lib_, name));
        if (!fn) {
            Log("gpu: %s missing from libgfxstream_backend.dll", name);
            ok = false;
        }
    };
    get(init_, "stream_renderer_init");
    get(teardown_, "stream_renderer_teardown");
    get(resource_create_, "stream_renderer_resource_create");
    get(resource_unref_, "stream_renderer_resource_unref");
    get(context_create_, "stream_renderer_context_create");
    get(context_destroy_, "stream_renderer_context_destroy");
    get(submit_, "stream_renderer_submit_cmd");
    get(transfer_read_, "stream_renderer_transfer_read_iov");
    get(transfer_write_, "stream_renderer_transfer_write_iov");
    get(get_cap_set_, "stream_renderer_get_cap_set");
    get(fill_caps_, "stream_renderer_fill_caps");
    get(attach_iov_, "stream_renderer_resource_attach_iov");
    get(detach_iov_, "stream_renderer_resource_detach_iov");
    get(ctx_attach_, "stream_renderer_ctx_attach_resource");
    get(ctx_detach_, "stream_renderer_ctx_detach_resource");
    get(create_blob_, "stream_renderer_create_blob");
    get(map_, "stream_renderer_resource_map");
    get(unmap_, "stream_renderer_resource_unmap");
    get(create_fence_, "stream_renderer_create_fence");
    map_info_ = reinterpret_cast<decltype(map_info_)>(GetProcAddress(lib_, "stream_renderer_resource_map_info"));
    if (!ok) {
        *error = "libgfxstream_backend.dll is missing functions (see trace.log); use Android Emulator 34 or newer";
        return false;
    }
    Log("gpu: loaded %ls, backend %s", path.c_str(), GpuBackendName(backend));
    return true;
}

void GfxstreamRenderer::OnFence(void* self, stream_renderer_fence* f) {
    auto* r = static_cast<GfxstreamRenderer*>(self);
    if (r->fence_) r->fence_(f->ctx_id, f->ring_idx, (f->flags & STREAM_RENDERER_FLAG_FENCE_RING_IDX) != 0, f->fence_id);
}

void GfxstreamRenderer::OnDebug(void*, stream_renderer_debug* d) {
    if (d && d->message) Log("gfxstream: %s", d->message);
}

bool GfxstreamRenderer::Init(uint32_t width, uint32_t height, FenceFn fence, std::string* error) {
    fence_ = std::move(fence);
    uint64_t flags = STREAM_RENDERER_FLAGS_USE_GLES_BIT | STREAM_RENDERER_FLAGS_USE_VK_BIT;
    if (backend_ != GpuBackend::kOpenGL) flags |= STREAM_RENDERER_FLAGS_USE_EGL_BIT;
    for (int attempt = 0; attempt < 2 && !initialized_; ++attempt) {
        stream_renderer_param params[] = {
            {STREAM_RENDERER_PARAM_USER_DATA, uint64_t(uintptr_t(this))},
            {STREAM_RENDERER_PARAM_RENDERER_FLAGS, flags},
            {STREAM_RENDERER_PARAM_FENCE_CALLBACK, uint64_t(uintptr_t(&GfxstreamRenderer::OnFence))},
            {STREAM_RENDERER_PARAM_WIN0_WIDTH, width},
            {STREAM_RENDERER_PARAM_WIN0_HEIGHT, height},
            {STREAM_RENDERER_PARAM_DEBUG_CALLBACK, uint64_t(uintptr_t(&GfxstreamRenderer::OnDebug))},
        };
        const int r = init_(params, sizeof(params) / sizeof(params[0]));
        Log("gpu: stream_renderer_init(flags 0x%llx, %ux%u) = %d", (unsigned long long)flags, width, height, r);
        if (r == 0) {
            initialized_ = true;
        } else if (flags & STREAM_RENDERER_FLAGS_USE_VK_BIT) {
            // No usable Vulkan driver on this PC: keep OpenGL ES, drop guest Vulkan.
            Log("gpu: retrying without Vulkan for Android apps");
            flags &= ~uint64_t(STREAM_RENDERER_FLAGS_USE_VK_BIT);
        } else {
            break;
        }
    }
    if (!initialized_) {
        *error = std::string("the GPU renderer did not start with ") + GpuBackendName(backend_) +
                 " (update the graphics driver, or pick another renderer)";
        return false;
    }
    capsets_.clear();
    for (uint32_t id : kCapsetIds) {
        uint32_t max_ver = 1, max_size = 0;
        get_cap_set_(id, &max_ver, &max_size);
        if (max_size) capsets_.push_back({id, max_ver ? max_ver : 1, max_size});
        Log("gpu: capset %u: version %u, %u bytes", id, max_ver, max_size);
    }
    if (capsets_.empty()) {
        *error = "the GPU renderer offers no capability sets";
        return false;
    }
    return true;
}

int GfxstreamRenderer::CreateFence(uint32_t ctx_id, uint8_t ring_idx, bool per_ring, uint64_t fence_id) {
    stream_renderer_fence f = {};
    f.flags = STREAM_RENDERER_FLAG_FENCE | (per_ring ? STREAM_RENDERER_FLAG_FENCE_RING_IDX : 0);
    f.fence_id = fence_id;
    f.ctx_id = ctx_id;
    f.ring_idx = ring_idx;
    return create_fence_(&f);
}

}  // namespace Aetheron
