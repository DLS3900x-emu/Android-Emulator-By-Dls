#include "android_image.h"

#include <cstring>
#include <sstream>

namespace Aetheron {
namespace {

bool ReadAt(FILE* f, uint64_t off, void* buf, size_t len) {
#ifdef _WIN32
    if (_fseeki64(f, int64_t(off), SEEK_SET) != 0) return false;
#else
    if (fseeko(f, off_t(off), SEEK_SET) != 0) return false;
#endif
    return fread(buf, 1, len, f) == len;
}

template <typename T> T Get(const uint8_t* p) {
    T v;
    memcpy(&v, p, sizeof(v));
    return v;
}

constexpr uint32_t kLpGeometryMagic = 0x616c4467;  // "gDla"
constexpr uint32_t kLpHeaderMagic = 0x414C5030;    // "0PLA"
constexpr uint64_t kLpReserved = 4096;              // bytes before the geometry
constexpr uint64_t kLpGeometrySize = 4096;

// Offset of the super partition: 0 for a raw super.img, else the GPT entry named "super".
bool FindSuper(FILE* f, uint64_t* super_off, std::string* error) {
    uint8_t geo[4];
    if (ReadAt(f, kLpReserved, geo, 4) && Get<uint32_t>(geo) == kLpGeometryMagic) {
        *super_off = 0;
        return true;
    }
    uint8_t hdr[92];
    if (!ReadAt(f, 512, hdr, sizeof(hdr)) || memcmp(hdr, "EFI PART", 8) != 0) {
        *error = "not an Android system image (no partition table and no dynamic partitions)";
        return false;
    }
    const uint64_t lba = Get<uint64_t>(hdr + 72);
    const uint32_t count = Get<uint32_t>(hdr + 80), esz = Get<uint32_t>(hdr + 84);
    if (esz < 128 || esz > 4096 || count > 1024) {
        *error = "damaged partition table";
        return false;
    }
    std::vector<uint8_t> e(esz);
    for (uint32_t i = 0; i < count; ++i) {
        if (!ReadAt(f, lba * 512 + uint64_t(i) * esz, e.data(), esz)) break;
        const uint64_t first = Get<uint64_t>(&e[32]);
        if (!first) continue;
        std::string name;
        for (int k = 0; k < 36; ++k) {
            const uint16_t c = Get<uint16_t>(&e[56 + k * 2]);
            if (!c) break;
            name += char(c < 128 ? c : '?');
        }
        if (name == "super" || name == "super_a") {
            *super_off = first * 512;
            return true;
        }
    }
    *error = "the image has no 'super' partition";
    return false;
}

}  // namespace

bool FindLogicalPartition(FILE* f, const std::string& want, std::vector<ByteRange>* ranges, std::string* error) {
    ranges->clear();
    uint64_t base = 0;
    if (!FindSuper(f, &base, error)) return false;

    uint8_t geo[kLpGeometrySize];
    if (!ReadAt(f, base + kLpReserved, geo, sizeof(geo)) || Get<uint32_t>(geo) != kLpGeometryMagic) {
        *error = "dynamic partition metadata not found";
        return false;
    }
    const uint32_t metadata_max = Get<uint32_t>(geo + 40);
    // Primary metadata for slot 0 follows the primary and backup geometry.
    const uint64_t meta = base + kLpReserved + 2 * kLpGeometrySize;
    (void)metadata_max;

    uint8_t h[256];
    if (!ReadAt(f, meta, h, sizeof(h)) || Get<uint32_t>(h) != kLpHeaderMagic) {
        *error = "dynamic partition header not found";
        return false;
    }
    const uint32_t header_size = Get<uint32_t>(h + 8);
    const uint32_t tables_size = Get<uint32_t>(h + 44);
    if (header_size > sizeof(h) || tables_size > (64u << 20)) {
        *error = "dynamic partition header is damaged";
        return false;
    }
    // Table descriptors: offset, num_entries, entry_size.
    const uint32_t p_off = Get<uint32_t>(h + 80), p_num = Get<uint32_t>(h + 84), p_sz = Get<uint32_t>(h + 88);
    const uint32_t e_off = Get<uint32_t>(h + 92), e_num = Get<uint32_t>(h + 96), e_sz = Get<uint32_t>(h + 100);
    std::vector<uint8_t> t(tables_size);
    if (!ReadAt(f, meta + header_size, t.data(), t.size())) {
        *error = "cannot read dynamic partition tables";
        return false;
    }
    auto inside = [&](uint64_t o, uint64_t n) { return o + n <= t.size(); };
    for (uint32_t i = 0; i < p_num; ++i) {
        const uint64_t pe = p_off + uint64_t(i) * p_sz;
        if (p_sz < 52 || !inside(pe, 52)) break;
        char name[37] = {};
        memcpy(name, &t[pe], 36);
        if (want != name && want + "_a" != name) continue;
        const uint32_t first = Get<uint32_t>(&t[pe + 40]), num = Get<uint32_t>(&t[pe + 44]);
        for (uint32_t k = 0; k < num; ++k) {
            const uint64_t ee = e_off + uint64_t(first + k) * e_sz;
            if (first + k >= e_num || e_sz < 24 || !inside(ee, 24)) {
                *error = "dynamic partition extent table is damaged";
                return false;
            }
            const uint64_t sectors = Get<uint64_t>(&t[ee]);
            const uint32_t type = Get<uint32_t>(&t[ee + 8]);
            const uint64_t data = Get<uint64_t>(&t[ee + 12]);
            if (type != 0) {  // only linear extents carry data
                *error = "unsupported (non-linear) extent in partition " + want;
                return false;
            }
            ranges->push_back({base + data * 512, sectors * 512});
        }
        if (ranges->empty()) *error = "partition " + want + " is empty";
        return !ranges->empty();
    }
    *error = "the image has no '" + want + "' partition";
    return false;
}

std::string BuildProp(const std::string& text, const std::string& key) {
    std::istringstream ss(text);
    std::string line, value;
    while (std::getline(ss, line)) {
        if (!line.empty() && line.back() == '\r') line.pop_back();
        if (line.size() > key.size() && line.compare(0, key.size(), key) == 0 && line[key.size()] == '=')
            value = line.substr(key.size() + 1);
    }
    return value;
}

}  // namespace Aetheron
