#include <yuby.h>
#include <cmath>
#include <cstdint>

#ifndef KITHARA_YUBY_INIT_ARGS
#error Supply authorized YubyInit arguments in a private local include
#endif

struct DecoderApi {
    void *(*create)();
    uint32_t (*open)(void *, const char *);
    int32_t (*process)(void *, int16_t *);
    void (*destroy)(void *);
};

namespace {
void *create() {
    yuby::YubyInit(KITHARA_YUBY_INIT_ARGS);
    return yuby::Create(yuby::ObjectType::Decoder);
}

uint32_t open_local(void *decoder, const char *path) {
    yuby::Open(decoder, path, 0);
    if (yuby::GetString(decoder, yuby::ErrorMessage)) return 0;
    const double rate = yuby::Get(decoder, yuby::SamplerateHz);
    if (!(rate > 0 && rate <= UINT32_MAX && rate == std::floor(rate))) return 0;
    return static_cast<uint32_t>(rate);
}

int32_t process(void *decoder, int16_t *stereo) {
    if (!yuby::Process(decoder, nullptr, nullptr, reinterpret_cast<float *>(stereo), 0, 4096)
        || yuby::GetString(decoder, yuby::ErrorMessage)) return 0;
    const double frames = yuby::Get(decoder, yuby::FramesCreated);
    if (!(frames >= -1 && frames <= 8192 && frames == std::floor(frames))) return 0;
    return static_cast<int32_t>(frames);
}

void destroy(void *decoder) {
    yuby::Delete(decoder);
}
}

extern "C" const DecoderApi kithara_yuby_v1 = {create, open_local, process, destroy};
