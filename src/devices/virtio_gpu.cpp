#include "virtio_gpu.h"

#include <algorithm>
#include <cstring>

#include "../common/log.h"

namespace Aetheron {

namespace {
enum : uint32_t {
    // 2D
    kGetDisplayInfo = 0x0100,
    kResCreate2d = 0x0101,
    kResUnref = 0x0102,
    kSetScanout = 0x0103,
    kResFlush = 0x0104,
    kTransferToHost2d = 0x0105,
    kResAttachBacking = 0x0106,
    kResDetachBacking = 0x0107,
    kGetCapsetInfo = 0x0108,
    kGetCapset = 0x0109,
    kResCreateBlob = 0x010c,
    kSetScanoutBlob = 0x010d,
    // 3D
    kCtxCreate = 0x0200,
    kCtxDestroy = 0x0201,
    kCtxAttachResource = 0x0202,
    kCtxDetachResource = 0x0203,
    kResCreate3d = 0x0204,
    kTransferToHost3d = 0x0205,
    kTransferFromHost3d = 0x0206,
    kSubmit3d = 0x0207,
    kResMapBlob = 0x0208,
    kResUnmapBlob = 0x0209,
    // cursor
    kUpdateCursor = 0x0300,
    kMoveCursor = 0x0301,
    // responses
    kRespOkNodata = 0x1100,
    kRespOkDisplayInfo = 0x1101,
    kRespOkCapsetInfo = 0x1102,
    kRespOkCapset = 0x1103,
    kRespOkMapInfo = 0x1106,
    kRespErrUnspec = 0x1200,
    kRespErrOutOfMemory = 0x1201,
    kRespErrInvalidScanout = 0x1202,
    kRespErrInvalidResource = 0x1203,
    kRespErrInvalidContext = 0x1204,
    kRespErrInvalidParameter = 0x1205,
};
constexpr uint32_t kFlagFence = 1, kFlagRingIdx = 2;
constexpr uint64_t kFeatureVirgl = 1ULL << 0, kFeatureResourceBlob = 1ULL << 3, kFeatureContextInit = 1ULL << 4;
constexpr uint8_t kShmIdHostVisible = 1;
constexpr uint32_t kBlobMemGuest = 1, kBlobMemHost3d = 2, kBlobMemHost3dGuest = 3;
constexpr uint32_t kMapCacheCached = 1;

// virtio_gpu_formats -> byte offsets of B, G, R inside a 4-byte pixel.
bool FormatOffsets(uint32_t fmt, int* b, int* g, int* r) {
    switch (fmt) {
        case 1: case 2: *b = 0; *g = 1; *r = 2; return true;    // B8G8R8A8 / B8G8R8X8
        case 3: case 4: *b = 3; *g = 2; *r = 1; return true;    // A8R8G8B8 / X8R8G8B8
        case 67: case 134: *b = 2; *g = 1; *r = 0; return true; // R8G8B8A8 / R8G8B8X8
        case 121: case 68: *b = 1; *g = 2; *r = 3; return true; // A8B8G8R8 / X8B8G8R8
        default: return false;
    }
}

uint32_t U32(const std::vector<uint8_t>& v, size_t off) {
    uint32_t x = 0;
    if (off + 4 <= v.size()) std::memcpy(&x, v.data() + off, 4);
    return x;
}
uint64_t U64(const std::vector<uint8_t>& v, size_t off) {
    uint64_t x = 0;
    if (off + 8 <= v.size()) std::memcpy(&x, v.data() + off, 8);
    return x;
}
uint64_t PageUp(uint64_t v) { return (v + 0xFFF) & ~0xFFFull; }
}  // namespace

VirtioGpu::VirtioGpu(GuestMemory* mem, ScanoutBuffer* scanout, uint32_t width, uint32_t height,
                     GfxstreamRenderer* renderer, GuestMapper* mapper)
    : VirtioPciDevice(mem, 16, 0x038000, 2, 256, 16),
      scanout_(scanout),
      width_(width),
      height_(height),
      renderer_(renderer && renderer->ready() && mapper ? renderer : nullptr),
      mapper_(mapper) {
    uint32_t num_scanouts = 1;
    std::memcpy(device_config_.data() + 8, &num_scanouts, 4);
    if (renderer_) {
        device_features_ |= kFeatureVirgl | kFeatureResourceBlob | kFeatureContextInit;
        const uint32_t num_capsets = uint32_t(renderer_->capsets().size());
        std::memcpy(device_config_.data() + 12, &num_capsets, 4);
        AddSharedMemoryCap(2, kShmIdHostVisible, 0, kHostVisibleSize);
        fence_event_ = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        fence_thread_ = std::thread([this] { FenceThread(); });
        Log("virtio-gpu: 3D enabled (%s), %u capsets, %llu MiB host-visible memory",
            GpuBackendName(renderer_->backend()), num_capsets, (unsigned long long)(kHostVisibleSize >> 20));
    }
}

VirtioGpu::~VirtioGpu() {
    stop_ = true;
    if (fence_event_) SetEvent(fence_event_);
    if (fence_thread_.joinable()) fence_thread_.join();
    if (fence_event_) CloseHandle(fence_event_);
}

void VirtioGpu::WriteDeviceConfig(uint32_t offset, uint8_t size, uint32_t value) {
    if (offset == 4) {  // events_clear
        uint32_t ev;
        std::memcpy(&ev, device_config_.data(), 4);
        ev &= ~value;
        std::memcpy(device_config_.data(), &ev, 4);
    }
}

void VirtioGpu::DestroyResource(uint32_t id, Resource& r) {
    if (r.is3d && renderer_) {
        if (r.mapped) {
            if (mapped_base_) mapper_->UnmapHostMemory(mapped_base_ + r.map_offset, PageUp(r.map_size));
            renderer_->Unmap(id);
            r.mapped = false;
        }
        if (!r.iov.empty() && !r.blob) renderer_->DetachIov(id);
        renderer_->UnrefResource(id);
    }
}

void VirtioGpu::ReleaseAll() {
    for (auto& kv : resources_) DestroyResource(kv.first, kv.second);
    resources_.clear();
    if (renderer_)
        for (auto& kv : contexts_) renderer_->DestroyContext(kv.first);
    contexts_.clear();
    scanout_resource_ = 0;
}

void VirtioGpu::OnReset() {
    ReleaseAll();
    // Commands held for fences are dropped with the queues.
    pending_.clear();
    std::lock_guard<std::mutex> lock(scanout_->mutex);
    scanout_->enabled = false;
}

// The guest (re)programmed BAR2 or memory decoding: move every mapped blob.
void VirtioGpu::OnBar2Changed() {
    if (!renderer_) return;
    std::lock_guard<std::recursive_mutex> lock(mutex_);
    const uint64_t base = bar2_valid() && memory_enabled() ? bar2_address() : 0;
    if (base == mapped_base_) return;
    for (auto& kv : resources_) {
        Resource& r = kv.second;
        if (!r.mapped) continue;
        if (mapped_base_) mapper_->UnmapHostMemory(mapped_base_ + r.map_offset, PageUp(r.map_size));
        if (base) mapper_->MapHostMemory(r.map_hva, base + r.map_offset, PageUp(r.map_size), true);
    }
    mapped_base_ = base;
}

void VirtioGpu::SignalFence(uint32_t ctx_id, uint8_t ring, bool per_ring, uint64_t fence_id) {
    {
        std::lock_guard<std::mutex> lock(fence_mutex_);
        signaled_.push_back({ctx_id, ring, per_ring, fence_id});
    }
    if (fence_event_) SetEvent(fence_event_);
}

void VirtioGpu::FenceThread() {
    while (!stop_) {
        WaitForSingleObject(fence_event_, INFINITE);
        std::deque<SignaledFence> done;
        {
            std::lock_guard<std::mutex> lock(fence_mutex_);
            done.swap(signaled_);
        }
        if (done.empty()) continue;
        std::lock_guard<std::recursive_mutex> lock(mutex_);
        bool any = false;
        for (const SignaledFence& s : done) {
            // A fence completes every earlier fence on its timeline.
            for (auto it = pending_.begin(); it != pending_.end();) {
                const bool same = it->per_ring == s.per_ring &&
                                  (!s.per_ring || (it->ctx_id == s.ctx_id && it->ring == s.ring));
                if (same && it->fence_id <= s.fence_id) {
                    PushUsed(0, it->head, it->written);
                    it = pending_.erase(it);
                    any = true;
                } else {
                    ++it;
                }
            }
        }
        if (any) NotifyQueue(0);
    }
}

void VirtioGpu::OnQueueNotify(uint16_t q) {
    VirtqChain c;
    bool any = false;
    while (PopChain(q, &c)) {
        uint32_t written = 0;
        bool complete = true;
        if (q == 0) {
            complete = ProcessControl(c, &written);
        } else {
            // cursor queue: this display has no hardware cursor plane
            std::vector<uint8_t> cmd = GatherReadable(c);
            uint32_t type = U32(cmd, 0);
            if (type != kUpdateCursor && type != kMoveCursor)
                LogOnce("gpu-cursor-" + std::to_string(type), "virtio-gpu: unknown cursor command 0x%x", type);
        }
        if (complete) {
            PushUsed(q, c.head, written);
            any = true;
        }
    }
    if (any) NotifyQueue(q);
}

bool VirtioGpu::CopyFromBacking(const Resource& r, uint64_t offset, void* dst, uint32_t len) {
    uint8_t* out = static_cast<uint8_t*>(dst);
    uint64_t pos = 0;
    for (const auto& e : r.backing) {
        if (len == 0) return true;
        if (offset < pos + e.second) {
            uint64_t within = offset - pos;
            uint32_t n = uint32_t(e.second - within);
            if (n > len) n = len;
            if (!mem_->Read(e.first + within, out, n)) return false;
            out += n;
            offset += n;
            len -= n;
        }
        pos += e.second;
    }
    return len == 0;
}

// Host pointers for the guest pages in r->backing (what gfxstream reads and writes).
bool VirtioGpu::BuildIov(Resource* r) {
    r->iov.clear();
    for (const auto& e : r->backing) {
        uint64_t gpa = e.first, left = e.second;
        while (left) {
            // Never cross the end of a RAM region (low RAM ends below 4 GiB).
            uint64_t n = left;
            if (gpa < GuestMemory::kHighRamBase && gpa + n > mem_->low_size()) n = mem_->low_size() - gpa;
            void* p = n ? mem_->Translate(gpa, n) : nullptr;
            if (!p) {
                LogOnce("gpu-iov", "virtio-gpu: backing page 0x%llx is outside guest RAM", (unsigned long long)gpa);
                r->iov.clear();
                return false;
            }
            r->iov.push_back({p, size_t(n)});
            gpa += n;
            left -= n;
        }
    }
    return true;
}

// Brings the current contents of a 3D or blob resource into r.pixels.
bool VirtioGpu::ReadBack(uint32_t id, Resource& r) {
    if (!r.width || !r.height) return false;
    const size_t bytes = size_t(r.width) * r.height * 4;
    if (r.pixels.size() != bytes) r.pixels.assign(bytes, 0);
    if (r.blob && r.blob_mem == kBlobMemGuest) {
        const uint32_t stride = r.stride ? r.stride : r.width * 4;
        for (uint32_t row = 0; row < r.height; ++row)
            if (!CopyFromBacking(r, r.offset + uint64_t(row) * stride, r.pixels.data() + size_t(row) * r.width * 4,
                                 r.width * 4))
                return false;
        return true;
    }
    if (!renderer_) return false;
    stream_renderer_box box = {0, 0, 0, r.width, r.height, 1};
    iovec iov = {r.pixels.data(), bytes};
    const int rc = renderer_->TransferRead(id, 0, 0, r.width * 4, 0, &box, 0, &iov, 1);
    if (rc != 0) LogOnce("gpu-readback-" + std::to_string(rc), "virtio-gpu: scanout read-back failed (%d)", rc);
    return rc == 0;
}

void VirtioGpu::FlushToScanout(uint32_t res_id, uint32_t x, uint32_t y, uint32_t w, uint32_t h) {
    auto it = resources_.find(res_id);
    if (it == resources_.end() || res_id != scanout_resource_) return;
    Resource& r = it->second;
    int bo, go, ro;
    if (!FormatOffsets(r.format, &bo, &go, &ro)) {
        LogOnce("gpu-scanfmt-" + std::to_string(r.format), "virtio-gpu: cannot show scanout format %u", r.format);
        return;
    }
    if ((r.is3d || r.blob) && !ReadBack(res_id, r)) return;
    if (r.pixels.size() < size_t(r.width) * r.height * 4) return;
    // The visible part is the rectangle given with SET_SCANOUT. The guest's
    // framebuffer can be larger (rows/columns added for alignment), and that
    // padding must not be shown or counted for touch coordinates.
    const uint32_t sx = scan_x_ < r.width ? scan_x_ : 0, sy = scan_y_ < r.height ? scan_y_ : 0;
    const uint32_t sw = scan_w_ && scan_w_ <= r.width - sx ? scan_w_ : r.width - sx;
    const uint32_t sh = scan_h_ && scan_h_ <= r.height - sy ? scan_h_ : r.height - sy;
    if (!sw || !sh) return;
    std::lock_guard<std::mutex> lock(scanout_->mutex);
    if (scanout_->width != sw || scanout_->height != sh) {
        scanout_->width = sw;
        scanout_->height = sh;
        scanout_->bgra.assign(size_t(sw) * sh, 0xFF000000u);
        x = sx;
        y = sy;
        w = sw;
        h = sh;
    }
    // Intersect the flushed rectangle with the visible one.
    const uint64_t x0 = x > sx ? x : sx, y0 = y > sy ? y : sy;
    const uint64_t x1 = uint64_t(x) + w < uint64_t(sx) + sw ? uint64_t(x) + w : uint64_t(sx) + sw;
    const uint64_t y1 = uint64_t(y) + h < uint64_t(sy) + sh ? uint64_t(y) + h : uint64_t(sy) + sh;
    if (x0 >= x1 || y0 >= y1) return;
    for (uint64_t row = y0; row < y1; ++row) {
        const uint8_t* src = r.pixels.data() + (size_t(row) * r.width + x0) * 4;
        uint32_t* dst = scanout_->bgra.data() + size_t(row - sy) * sw + (x0 - sx);
        for (uint64_t i = 0; i < x1 - x0; ++i, src += 4)
            dst[i] = 0xFF000000u | (uint32_t(src[ro]) << 16) | (uint32_t(src[go]) << 8) | src[bo];
    }
    scanout_->enabled = true;
    scanout_->frame++;
}

uint32_t VirtioGpu::Process2d(uint32_t type, const std::vector<uint8_t>& cmd, std::vector<uint8_t>* resp) {
    switch (type) {
        case kGetDisplayInfo: {
            resp->resize(24 + 16 * 24, 0);
            uint32_t mode[6] = {0, 0, width_, height_, 1, 0};  // rect, enabled, flags
            std::memcpy(resp->data() + 24, mode, sizeof(mode));
            return kRespOkDisplayInfo;
        }
        case kResCreate2d: {
            uint32_t id = U32(cmd, 24), fmt = U32(cmd, 28), w = U32(cmd, 32), h = U32(cmd, 36);
            int b, g, r;
            if (!id || !w || !h || w > 16384 || h > 16384) return kRespErrInvalidParameter;
            if (!FormatOffsets(fmt, &b, &g, &r)) {
                LogOnce("gpu-fmt-" + std::to_string(fmt), "virtio-gpu: unsupported format %u", fmt);
                return kRespErrInvalidParameter;
            }
            if (resources_.count(id)) return kRespErrInvalidResource;
            Resource res;
            res.format = fmt;
            res.width = w;
            res.height = h;
            try {
                res.pixels.assign(size_t(w) * h * 4, 0);
                resources_[id] = std::move(res);
            } catch (...) {
                return kRespErrOutOfMemory;
            }
            return kRespOkNodata;
        }
        case kResUnref: {
            uint32_t id = U32(cmd, 24);
            auto it = resources_.find(id);
            if (it == resources_.end()) return kRespErrInvalidResource;
            DestroyResource(id, it->second);
            resources_.erase(it);
            if (id == scanout_resource_) scanout_resource_ = 0;
            return kRespOkNodata;
        }
        case kSetScanout: {
            uint32_t sid = U32(cmd, 40), id = U32(cmd, 44);
            if (sid != 0) return kRespErrInvalidScanout;
            if (id == 0) {
                scanout_resource_ = 0;
                std::lock_guard<std::mutex> lock(scanout_->mutex);
                scanout_->enabled = false;
                return kRespOkNodata;
            }
            auto it = resources_.find(id);
            if (it == resources_.end()) return kRespErrInvalidResource;
            scanout_resource_ = id;
            scan_x_ = U32(cmd, 24);
            scan_y_ = U32(cmd, 28);
            scan_w_ = U32(cmd, 32);
            scan_h_ = U32(cmd, 36);
            FlushToScanout(id, 0, 0, it->second.width, it->second.height);
            return kRespOkNodata;
        }
        case kResFlush: {
            uint32_t x = U32(cmd, 24), y = U32(cmd, 28), w = U32(cmd, 32), h = U32(cmd, 36), id = U32(cmd, 40);
            if (!resources_.count(id)) return kRespErrInvalidResource;
            FlushToScanout(id, x, y, w, h);
            return kRespOkNodata;
        }
        case kTransferToHost2d: {
            uint32_t x = U32(cmd, 24), y = U32(cmd, 28), w = U32(cmd, 32), h = U32(cmd, 36);
            uint64_t offset = U64(cmd, 40);
            uint32_t id = U32(cmd, 48);
            auto it = resources_.find(id);
            if (it == resources_.end()) return kRespErrInvalidResource;
            Resource& r = it->second;
            if (r.is3d) {
                // A renderer resource: let gfxstream copy from the attached pages.
                stream_renderer_box box = {x, y, 0, w, h, 1};
                return renderer_->TransferWrite(id, 0, 0, 0, 0, &box, offset) == 0 ? kRespOkNodata
                                                                                     : kRespErrInvalidParameter;
            }
            if (uint64_t(x) + w > r.width || uint64_t(y) + h > r.height || r.backing.empty())
                return kRespErrInvalidParameter;
            uint32_t stride = r.width * 4;
            for (uint32_t row = 0; row < h; ++row) {
                uint64_t src = offset + uint64_t(row) * stride;
                uint8_t* dst = r.pixels.data() + size_t(y + row) * stride + size_t(x) * 4;
                if (!CopyFromBacking(r, src, dst, w * 4)) return kRespErrInvalidParameter;
            }
            return kRespOkNodata;
        }
        case kResAttachBacking: {
            uint32_t id = U32(cmd, 24), n = U32(cmd, 28);
            auto it = resources_.find(id);
            if (it == resources_.end()) return kRespErrInvalidResource;
            if (32 + size_t(n) * 16 > cmd.size()) return kRespErrInvalidParameter;
            Resource& r = it->second;
            r.backing.clear();
            for (uint32_t i = 0; i < n; ++i) r.backing.emplace_back(U64(cmd, 32 + i * 16), U32(cmd, 32 + i * 16 + 8));
            if (r.is3d) {
                if (!BuildIov(&r)) return kRespErrInvalidParameter;
                if (renderer_->AttachIov(id, r.iov.data(), int(r.iov.size())) != 0) return kRespErrUnspec;
            }
            return kRespOkNodata;
        }
        case kResDetachBacking: {
            uint32_t id = U32(cmd, 24);
            auto it = resources_.find(id);
            if (it == resources_.end()) return kRespErrInvalidResource;
            if (it->second.is3d && !it->second.iov.empty()) renderer_->DetachIov(id);
            it->second.backing.clear();
            it->second.iov.clear();
            return kRespOkNodata;
        }
    }
    LogOnce("gpu-cmd-" + std::to_string(type), "virtio-gpu: unsupported control command 0x%x", type);
    return kRespErrUnspec;
}

uint32_t VirtioGpu::Process3d(uint32_t type, const std::vector<uint8_t>& cmd, std::vector<uint8_t>* resp,
                              bool* handled) {
    *handled = true;
    const uint32_t ctx = U32(cmd, 16);
    switch (type) {
        case kGetCapsetInfo: {
            const uint32_t index = U32(cmd, 24);
            const auto& caps = renderer_->capsets();
            if (index >= caps.size()) return kRespErrInvalidParameter;
            resp->resize(40, 0);
            const uint32_t v[3] = {caps[index].id, caps[index].max_version, caps[index].max_size};
            std::memcpy(resp->data() + 24, v, sizeof(v));
            return kRespOkCapsetInfo;
        }
        case kGetCapset: {
            const uint32_t id = U32(cmd, 24), version = U32(cmd, 28);
            for (const GpuCapset& c : renderer_->capsets()) {
                if (c.id != id) continue;
                resp->resize(24 + c.max_size, 0);
                renderer_->FillCaps(id, version, resp->data() + 24);
                return kRespOkCapset;
            }
            return kRespErrInvalidParameter;
        }
        case kCtxCreate: {
            const uint32_t nlen = std::min<uint32_t>(U32(cmd, 24), 64), context_init = U32(cmd, 28);
            std::string name;
            if (cmd.size() >= 32 + nlen) name.assign(reinterpret_cast<const char*>(cmd.data() + 32), nlen);
            if (!ctx || contexts_.count(ctx)) return kRespErrInvalidContext;
            const int rc = renderer_->CreateContext(ctx, name, context_init);
            if (rc != 0) {
                Log("virtio-gpu: context %u (%s, capset %u) failed: %d", ctx, name.c_str(), context_init & 0xFF, rc);
                return kRespErrUnspec;
            }
            contexts_[ctx] = true;
            return kRespOkNodata;
        }
        case kCtxDestroy:
            if (!contexts_.erase(ctx)) return kRespErrInvalidContext;
            renderer_->DestroyContext(ctx);
            return kRespOkNodata;
        case kCtxAttachResource:
        case kCtxDetachResource: {
            const uint32_t id = U32(cmd, 24);
            if (!contexts_.count(ctx)) return kRespErrInvalidContext;
            auto it = resources_.find(id);
            if (it == resources_.end()) return kRespErrInvalidResource;
            if (!it->second.is3d) return kRespOkNodata;  // CPU-only resource: nothing for the renderer
            if (type == kCtxAttachResource)
                renderer_->AttachResource(ctx, id);
            else
                renderer_->DetachResource(ctx, id);
            return kRespOkNodata;
        }
        case kResCreate3d: {
            stream_renderer_resource_create_args a = {};
            a.handle = U32(cmd, 24);
            a.target = U32(cmd, 28);
            a.format = U32(cmd, 32);
            a.bind = U32(cmd, 36);
            a.width = U32(cmd, 40);
            a.height = U32(cmd, 44);
            a.depth = U32(cmd, 48);
            a.array_size = U32(cmd, 52);
            a.last_level = U32(cmd, 56);
            a.nr_samples = U32(cmd, 60);
            a.flags = U32(cmd, 64);
            if (!a.handle || resources_.count(a.handle)) return kRespErrInvalidResource;
            const int rc = renderer_->CreateResource(&a, nullptr, 0);
            if (rc != 0) return kRespErrUnspec;
            Resource r;
            r.is3d = true;
            r.format = a.format;
            r.width = a.width;
            r.height = a.height;
            resources_[a.handle] = std::move(r);
            return kRespOkNodata;
        }
        case kTransferToHost3d:
        case kTransferFromHost3d: {
            stream_renderer_box box = {U32(cmd, 24), U32(cmd, 28), U32(cmd, 32), U32(cmd, 36), U32(cmd, 40), U32(cmd, 44)};
            const uint64_t offset = U64(cmd, 48);
            const uint32_t id = U32(cmd, 56), level = U32(cmd, 60), stride = U32(cmd, 64), layer = U32(cmd, 68);
            auto it = resources_.find(id);
            if (it == resources_.end() || !it->second.is3d) return kRespErrInvalidResource;
            const int rc = type == kTransferToHost3d
                               ? renderer_->TransferWrite(id, ctx, level, stride, layer, &box, offset)
                               : renderer_->TransferRead(id, ctx, level, stride, layer, &box, offset, nullptr, 0);
            return rc == 0 ? kRespOkNodata : kRespErrInvalidParameter;
        }
        case kSubmit3d: {
            const uint32_t size = U32(cmd, 24);
            if (!contexts_.count(ctx)) return kRespErrInvalidContext;
            if (32 + uint64_t(size) > cmd.size()) return kRespErrInvalidParameter;
            const int rc = renderer_->Submit(ctx, const_cast<uint8_t*>(cmd.data() + 32), size);
            if (rc != 0) LogOnce("gpu-submit-" + std::to_string(rc), "virtio-gpu: submit on context %u failed: %d", ctx, rc);
            return rc == 0 ? kRespOkNodata : kRespErrInvalidParameter;
        }
        case kResCreateBlob: {
            const uint32_t id = U32(cmd, 24), n = U32(cmd, 36);
            struct stream_renderer_create_blob b = {};
            b.blob_mem = U32(cmd, 28);
            b.blob_flags = U32(cmd, 32);
            b.blob_id = U64(cmd, 40);
            b.size = U64(cmd, 48);
            if (!id || resources_.count(id)) return kRespErrInvalidResource;
            if (56 + size_t(n) * 16 > cmd.size()) return kRespErrInvalidParameter;
            Resource r;
            r.is3d = true;
            r.blob = true;
            r.blob_mem = b.blob_mem;
            r.blob_size = b.size;
            for (uint32_t i = 0; i < n; ++i) r.backing.emplace_back(U64(cmd, 56 + i * 16), U32(cmd, 56 + i * 16 + 8));
            if ((b.blob_mem == kBlobMemGuest || b.blob_mem == kBlobMemHost3dGuest) && !BuildIov(&r))
                return kRespErrInvalidParameter;
            const int rc = renderer_->CreateBlob(ctx, id, &b, r.iov.empty() ? nullptr : r.iov.data(),
                                                 uint32_t(r.iov.size()));
            if (rc != 0) {
                LogOnce("gpu-blob-" + std::to_string(rc), "virtio-gpu: blob (mem %u, id %llu) failed: %d", b.blob_mem,
                        (unsigned long long)b.blob_id, rc);
                return kRespErrUnspec;
            }
            resources_[id] = std::move(r);
            return kRespOkNodata;
        }
        case kSetScanoutBlob: {
            const uint32_t sid = U32(cmd, 40), id = U32(cmd, 44);
            if (sid != 0) return kRespErrInvalidScanout;
            if (id == 0) {
                scanout_resource_ = 0;
                std::lock_guard<std::mutex> lock(scanout_->mutex);
                scanout_->enabled = false;
                return kRespOkNodata;
            }
            auto it = resources_.find(id);
            if (it == resources_.end()) return kRespErrInvalidResource;
            Resource& r = it->second;
            r.width = U32(cmd, 48);
            r.height = U32(cmd, 52);
            r.format = U32(cmd, 56);
            r.stride = U32(cmd, 64);
            r.offset = U32(cmd, 80);
            scanout_resource_ = id;
            scan_x_ = U32(cmd, 24);
            scan_y_ = U32(cmd, 28);
            scan_w_ = U32(cmd, 32);
            scan_h_ = U32(cmd, 36);
            FlushToScanout(id, 0, 0, r.width, r.height);
            return kRespOkNodata;
        }
        case kResMapBlob: {
            const uint32_t id = U32(cmd, 24);
            const uint64_t offset = U64(cmd, 32);
            auto it = resources_.find(id);
            if (it == resources_.end() || !it->second.blob) return kRespErrInvalidResource;
            Resource& r = it->second;
            if (r.mapped) return kRespErrInvalidParameter;
            void* hva = nullptr;
            uint64_t size = 0;
            if (renderer_->Map(id, &hva, &size) != 0 || !hva || !size) return kRespErrUnspec;
            if (offset + PageUp(size) > kHostVisibleSize || (offset & 0xFFF)) {
                renderer_->Unmap(id);
                return kRespErrInvalidParameter;
            }
            if (mapped_base_ && !mapper_->MapHostMemory(hva, mapped_base_ + offset, PageUp(size), true)) {
                renderer_->Unmap(id);
                return kRespErrUnspec;
            }
            r.mapped = true;
            r.map_hva = hva;
            r.map_size = size;
            r.map_offset = offset;
            uint32_t info = kMapCacheCached;
            renderer_->MapInfo(id, &info);
            resp->resize(32, 0);
            std::memcpy(resp->data() + 24, &info, 4);
            return kRespOkMapInfo;
        }
        case kResUnmapBlob: {
            const uint32_t id = U32(cmd, 24);
            auto it = resources_.find(id);
            if (it == resources_.end() || !it->second.mapped) return kRespErrInvalidResource;
            Resource& r = it->second;
            if (mapped_base_) mapper_->UnmapHostMemory(mapped_base_ + r.map_offset, PageUp(r.map_size));
            renderer_->Unmap(id);
            r.mapped = false;
            return kRespOkNodata;
        }
    }
    *handled = false;
    return kRespErrUnspec;
}

bool VirtioGpu::ProcessControl(const VirtqChain& c, uint32_t* written) {
    std::vector<uint8_t> cmd = GatherReadable(c);
    if (cmd.size() < 24) return true;
    const uint32_t type = U32(cmd, 0), flags = U32(cmd, 4), ctx = U32(cmd, 16);
    const uint8_t ring = cmd[20];
    const uint64_t fence = U64(cmd, 8);

    std::vector<uint8_t> resp(24, 0);
    uint32_t rtype = kRespErrUnspec;
    bool handled = false;
    if (renderer_) rtype = Process3d(type, cmd, &resp, &handled);
    if (!handled) rtype = Process2d(type, cmd, &resp);

    std::memcpy(resp.data(), &rtype, 4);
    if (flags & kFlagFence) {
        std::memcpy(resp.data() + 4, &flags, 4);
        std::memcpy(resp.data() + 8, &fence, 8);
        std::memcpy(resp.data() + 16, &ctx, 4);
        resp[20] = ring;
    }
    *written = ScatterWritable(c, resp.data(), uint32_t(resp.size()));

    // A fenced command completes only when the GPU work before it has finished.
    if (renderer_ && (flags & kFlagFence)) {
        const bool per_ring = (flags & kFlagRingIdx) != 0;
        if (renderer_->CreateFence(ctx, ring, per_ring, fence) == 0) {
            pending_.push_back({c.head, *written, ctx, ring, per_ring, fence});
            return false;
        }
    }
    return true;
}

}  // namespace Aetheron
