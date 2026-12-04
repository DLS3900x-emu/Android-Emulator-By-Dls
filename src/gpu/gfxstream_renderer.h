// Host GPU renderer: Google's gfxstream (libgfxstream_backend.dll from the
// Android Emulator for Windows), loaded at run time through its C API
// (third_party/gfxstream/virtio-gpu-gfxstream-renderer.h). Android's GLES and
// Vulkan calls arrive over virtio-gpu and run on the PC's GPU.
//
// Backends for Android's OpenGL ES:
//   kOpenGL  - gfxstream's GLES translator on the PC's desktop OpenGL driver
//   kDirectX - ANGLE on Direct3D 11
//   kVulkan  - ANGLE on Vulkan
// Android's Vulkan always runs on the PC's Vulkan driver.
#pragma once
#include <windows.h>

#include <cstdint>
#include <functional>
#include <string>
#include <vector>

#include "../../third_party/gfxstream/virtio-gpu-gfxstream-renderer.h"

namespace Aetheron {

enum class GpuBackend { kOpenGL, kDirectX, kVulkan };

const char* GpuBackendName(GpuBackend b);

struct GpuCapset {
    uint32_t id = 0, max_version = 0, max_size = 0;
};

class GfxstreamRenderer {
public:
    using FenceFn = std::function<void(uint32_t ctx_id, uint8_t ring_idx, bool per_ring, uint64_t fence_id)>;

    ~GfxstreamRenderer();

    // Finds the renderer files under `emulator_dir` (an Android Emulator
    // folder, or its lib64 folder), prepares `backend` and loads the library.
    bool Load(const std::wstring& emulator_dir, GpuBackend backend, std::string* error);
    // Starts the renderer for a display of `width` x `height`. `fence` is
    // called from renderer threads when a fence created with CreateFence passes.
    bool Init(uint32_t width, uint32_t height, FenceFn fence, std::string* error);
    bool ready() const { return initialized_; }
    GpuBackend backend() const { return backend_; }

    // Capability sets the renderer offers the guest (ids with a non-zero size).
    const std::vector<GpuCapset>& capsets() const { return capsets_; }
    void FillCaps(uint32_t id, uint32_t version, void* out) { fill_caps_(id, version, out); }

    int CreateContext(uint32_t ctx_id, const std::string& name, uint32_t context_init) {
        return context_create_(ctx_id, uint32_t(name.size()), name.c_str(), context_init);
    }
    void DestroyContext(uint32_t ctx_id) { context_destroy_(ctx_id); }
    void AttachResource(uint32_t ctx_id, uint32_t res) { ctx_attach_(int(ctx_id), int(res)); }
    void DetachResource(uint32_t ctx_id, uint32_t res) { ctx_detach_(int(ctx_id), int(res)); }

    int CreateResource(stream_renderer_resource_create_args* args, iovec* iov, uint32_t n) {
        return resource_create_(args, iov, n);
    }
    void UnrefResource(uint32_t res) { resource_unref_(res); }
    int AttachIov(uint32_t res, iovec* iov, int n) { return attach_iov_(int(res), iov, n); }
    void DetachIov(uint32_t res) { detach_iov_(int(res), nullptr, nullptr); }
    int TransferWrite(uint32_t res, uint32_t ctx, uint32_t level, uint32_t stride, uint32_t layer_stride,
                      stream_renderer_box* box, uint64_t offset) {
        return transfer_write_(res, ctx, int(level), stride, layer_stride, box, offset, nullptr, 0);
    }
    int TransferRead(uint32_t res, uint32_t ctx, uint32_t level, uint32_t stride, uint32_t layer_stride,
                     stream_renderer_box* box, uint64_t offset, iovec* iov, int n) {
        return transfer_read_(res, ctx, level, stride, layer_stride, box, offset, iov, n);
    }
    int Submit(uint32_t ctx_id, uint8_t* cmd, uint32_t size) {
        stream_renderer_command c = {ctx_id, size, cmd, 0, nullptr};
        return submit_(&c);
    }
    int CreateBlob(uint32_t ctx_id, uint32_t res, const struct stream_renderer_create_blob* b, const iovec* iov,
                   uint32_t n) {
        return create_blob_(ctx_id, res, b, iov, n, nullptr);
    }
    int Map(uint32_t res, void** hva, uint64_t* size) { return map_(res, hva, size); }
    int Unmap(uint32_t res) { return unmap_(res); }
    int MapInfo(uint32_t res, uint32_t* info) { return map_info_ ? map_info_(res, info) : -1; }
    int CreateFence(uint32_t ctx_id, uint8_t ring_idx, bool per_ring, uint64_t fence_id);

private:
    static void OnFence(void* self, stream_renderer_fence* f);
    static void OnDebug(void* self, stream_renderer_debug* d);

    HMODULE lib_ = nullptr;
    GpuBackend backend_ = GpuBackend::kOpenGL;
    bool initialized_ = false;
    FenceFn fence_;
    std::vector<GpuCapset> capsets_;

    decltype(&stream_renderer_init) init_ = nullptr;
    decltype(&stream_renderer_teardown) teardown_ = nullptr;
    decltype(&stream_renderer_resource_create) resource_create_ = nullptr;
    decltype(&stream_renderer_resource_unref) resource_unref_ = nullptr;
    decltype(&stream_renderer_context_create) context_create_ = nullptr;
    decltype(&stream_renderer_context_destroy) context_destroy_ = nullptr;
    decltype(&stream_renderer_submit_cmd) submit_ = nullptr;
    decltype(&stream_renderer_transfer_read_iov) transfer_read_ = nullptr;
    decltype(&stream_renderer_transfer_write_iov) transfer_write_ = nullptr;
    decltype(&stream_renderer_get_cap_set) get_cap_set_ = nullptr;
    decltype(&stream_renderer_fill_caps) fill_caps_ = nullptr;
    decltype(&stream_renderer_resource_attach_iov) attach_iov_ = nullptr;
    decltype(&stream_renderer_resource_detach_iov) detach_iov_ = nullptr;
    decltype(&stream_renderer_ctx_attach_resource) ctx_attach_ = nullptr;
    decltype(&stream_renderer_ctx_detach_resource) ctx_detach_ = nullptr;
    decltype(&stream_renderer_create_blob) create_blob_ = nullptr;
    decltype(&stream_renderer_resource_map) map_ = nullptr;
    decltype(&stream_renderer_resource_unmap) unmap_ = nullptr;
    decltype(&stream_renderer_resource_map_info) map_info_ = nullptr;
    decltype(&stream_renderer_create_fence) create_fence_ = nullptr;
};

}  // namespace Aetheron
