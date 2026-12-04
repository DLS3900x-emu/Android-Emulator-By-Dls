// virtio-gpu device (virtio spec 5.7), one scanout.
//
// Without a host renderer it is a 2D device: pixels flushed by the guest are
// converted to BGRA and handed to the host display (Android renders on the CPU).
//
// With a GfxstreamRenderer it is a 3D device (VIRTIO_GPU_F_VIRGL,
// F_RESOURCE_BLOB, F_CONTEXT_INIT): Android's OpenGL ES / Vulkan command
// streams go to gfxstream and run on the PC's GPU, host-visible GPU memory is
// mapped into the guest through the shared memory region in BAR2, and the
// frames Android scans out are read back into the host display.
#pragma once
#include <windows.h>

#include <atomic>
#include <deque>
#include <map>
#include <mutex>
#include <thread>

#include "../gpu/gfxstream_renderer.h"
#include "virtio_pci.h"

namespace Aetheron {

// Host-side copy of the guest's visible scanout, read by the renderer.
struct ScanoutBuffer {
    std::mutex mutex;
    uint32_t width = 0, height = 0;
    std::vector<uint32_t> bgra;  // width*height
    bool enabled = false;
    std::atomic<uint64_t> frame{0};
};

class VirtioGpu : public VirtioPciDevice {
public:
    // `renderer` (already initialized) and `mapper` enable 3D; pass nullptr for 2D only.
    VirtioGpu(GuestMemory* mem, ScanoutBuffer* scanout, uint32_t width, uint32_t height,
              GfxstreamRenderer* renderer = nullptr, GuestMapper* mapper = nullptr);
    ~VirtioGpu() override;

    // Size of the host-visible shared memory region (BAR2) in 3D mode.
    static constexpr uint64_t kHostVisibleSize = 4ULL << 30;
    uint64_t Bar2Size() const override { return renderer_ ? kHostVisibleSize : 0; }
    void OnBar2Changed() override;

    // Called by the renderer (any thread) when a fence passed. Never blocks on the device.
    void SignalFence(uint32_t ctx_id, uint8_t ring, bool per_ring, uint64_t fence_id);

protected:
    void OnQueueNotify(uint16_t q) override;
    void WriteDeviceConfig(uint32_t offset, uint8_t size, uint32_t value) override;
    void OnReset() override;

private:
    struct Resource {
        bool is3d = false;  // lives in the renderer
        bool blob = false;
        uint32_t blob_mem = 0;
        uint64_t blob_size = 0;
        uint32_t format = 0, width = 0, height = 0;
        uint32_t stride = 0, offset = 0;  // blob scanout layout (SET_SCANOUT_BLOB)
        std::vector<uint8_t> pixels;      // 2D: width*height*4; 3D: last read-back frame
        std::vector<std::pair<uint64_t, uint32_t>> backing;  // guest pages
        std::vector<iovec> iov;                              // the same pages as host pointers
        void* map_hva = nullptr;  // mapped blob
        uint64_t map_size = 0, map_offset = 0;
        bool mapped = false;
    };
    // A fenced command whose response is returned once the renderer passes the fence.
    struct PendingFence {
        uint16_t head;
        uint32_t written;
        uint32_t ctx_id;
        uint8_t ring;
        bool per_ring;
        uint64_t fence_id;
    };
    struct SignaledFence {
        uint32_t ctx_id;
        uint8_t ring;
        bool per_ring;
        uint64_t fence_id;
    };

    // Returns true if the response may be returned now (false: held for a fence).
    bool ProcessControl(const VirtqChain& c, uint32_t* written);
    uint32_t Process2d(uint32_t type, const std::vector<uint8_t>& cmd, std::vector<uint8_t>* resp);
    uint32_t Process3d(uint32_t type, const std::vector<uint8_t>& cmd, std::vector<uint8_t>* resp, bool* handled);
    bool CopyFromBacking(const Resource& r, uint64_t offset, void* dst, uint32_t len);
    bool BuildIov(Resource* r);
    bool ReadBack(uint32_t id, Resource& r);
    void FlushToScanout(uint32_t res_id, uint32_t x, uint32_t y, uint32_t w, uint32_t h);
    void DestroyResource(uint32_t id, Resource& r);
    void ReleaseAll();
    void FenceThread();

    ScanoutBuffer* scanout_;
    uint32_t width_, height_;
    std::map<uint32_t, Resource> resources_;
    uint32_t scanout_resource_ = 0;
    uint32_t scan_x_ = 0, scan_y_ = 0, scan_w_ = 0, scan_h_ = 0;  // visible rectangle of that resource

    GfxstreamRenderer* renderer_;
    GuestMapper* mapper_;
    std::map<uint32_t, bool> contexts_;
    uint64_t mapped_base_ = 0;  // guest address the blobs are currently mapped at (BAR2)
    std::deque<PendingFence> pending_;

    std::mutex fence_mutex_;
    std::deque<SignaledFence> signaled_;
    HANDLE fence_event_ = nullptr;
    std::atomic<bool> stop_{false};
    std::thread fence_thread_;
};

}  // namespace Aetheron
