// Locates a logical partition (e.g. "system") inside an Android disk image:
// a GPT disk holding a "super" partition (Google's emulator system.img), or
// a raw super.img. The super partition uses Android's dynamic partition
// format (LP metadata, AOSP system/core/fs_mgr/liblp/include/liblp/metadata_format.h).
#pragma once
#include <cstdint>
#include <cstdio>
#include <string>
#include <vector>

namespace Aetheron {

struct ByteRange {
    uint64_t offset = 0, size = 0;  // absolute, in bytes, within the image file
};

// Byte ranges (in order) that make up `name` (also accepts name + "_a").
bool FindLogicalPartition(FILE* image, const std::string& name, std::vector<ByteRange>* ranges, std::string* error);

// Reads `key=value` from build.prop text; empty if absent.
std::string BuildProp(const std::string& text, const std::string& key);

}  // namespace Aetheron
