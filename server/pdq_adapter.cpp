#include <pdq/cpp/hashing/pdqhashing.h>

// Rust owns the two image-sized buffers. Keep C++ types behind this boundary.
extern "C" int teaparty_pdq(const unsigned char* rgb, int width, int height,
                            float* luma, float* scratch, unsigned char* bytes) {
    using namespace facebook::pdq::hashing;
    float reduced[64][64], intermediate[16][64], frequencies[16][16];
    Hash256 hash;
    int quality = 0;
    auto* p = const_cast<unsigned char*>(rgb);
    fillFloatLumaFromRGB(p, p + 1, p + 2, height, width, width * 3, 3, luma);
    pdqHash256FromFloatLuma(luma, scratch, height, width, reduced, intermediate,
                            frequencies, hash, quality);
    for (int i = 0; i < 16; ++i) {
        auto word = hash.w[15 - i];
        bytes[2 * i] = static_cast<unsigned char>(word >> 8);
        bytes[2 * i + 1] = static_cast<unsigned char>(word);
    }
    return quality;
}
