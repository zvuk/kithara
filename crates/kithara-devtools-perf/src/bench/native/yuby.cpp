#include <yuby.h>
#include <cmath>
#include <cstdint>
#include <dlfcn.h>

#ifndef KITHARA_YUBY_INIT_ARGS
#error Supply authorized YubyInit arguments in a private local include
#endif

struct DecoderApi {
    bool (*linked)();
    void *(*create)();
    uint32_t (*open)(void *, const char *);
    int32_t (*process)(void *, int16_t *);
    void (*destroy)(void *);
};

namespace {
bool linked() {
    Dl_info adapter{};
    if (!dladdr(reinterpret_cast<const void *>(&linked), &adapter)) return false;
    const auto local = [&](auto function) {
        Dl_info implementation{};
        return dladdr(reinterpret_cast<const void *>(function), &implementation)
            && implementation.dli_fbase == adapter.dli_fbase;
    };
    return local(&yuby::YubyInit) && local(&yuby::Create) && local(&yuby::Open)
        && local(&yuby::GetString) && local(&yuby::Get) && local(&yuby::Process)
        && local(&yuby::Delete);
}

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

constexpr int32_t useful_frames(double frames) {
    if (frames < 0) return -1;
    if (!(frames > 0 && frames <= 8192)) return 0;
    const auto count = static_cast<int32_t>(frames);
    return count == frames ? count : 0;
}

static_assert(useful_frames(-2) == -1);
static_assert(useful_frames(0) == 0);
static_assert(useful_frames(4096) == 4096);
static_assert(useful_frames(8193) == 0);

int32_t process(void *decoder, int16_t *stereo) {
    if (!yuby::Process(decoder, nullptr, nullptr, reinterpret_cast<float *>(stereo), 0, 4096)
        || yuby::GetString(decoder, yuby::ErrorMessage)) return 0;
    const double frames = yuby::Get(decoder, yuby::FramesCreated);
    return std::isfinite(frames) ? useful_frames(frames) : 0;
}

void destroy(void *decoder) {
    yuby::Delete(decoder);
}
}

extern "C" const DecoderApi kithara_yuby_v2 = {linked, create, open_local, process, destroy};
