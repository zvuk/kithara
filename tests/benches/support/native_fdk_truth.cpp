#include <aacdecoder_lib.h>
#include <cstdio>
#include <cstdlib>
#include <vector>
#include <stdexcept>

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    FILE *input = fopen(argv[1], "rb");
    if (!input) return 3;
    std::vector<unsigned char> data;
    int byte;
    while ((byte = fgetc(input)) != EOF) data.push_back(static_cast<unsigned char>(byte));
    fclose(input);
    if (data.size() < 7) return 4;
    unsigned config = (((data[2] >> 6) + 1) << 11) | (((data[2] >> 2) & 15) << 7) | ((((data[2] & 1) << 2) | (data[3] >> 6)) << 3);
    unsigned char asc[] = {static_cast<unsigned char>(config >> 8), static_cast<unsigned char>(config)};
    unsigned char *asc_ptr = asc;
    unsigned asc_len = 2;
    auto decoder = aacDecoder_Open(TT_MP4_RAW, 1);
    if (!decoder || aacDecoder_ConfigRaw(decoder, &asc_ptr, &asc_len) != AAC_DEC_OK) return 5;
    std::vector<short> pcm;
    short block[8192];
    unsigned frames = 0, channels = 0, delay = 0;
    for (size_t offset = 0; offset < data.size();) {
        if (offset + 7 > data.size() || data[offset] != 255 || (data[offset+1] & 246) != 240) return 6;
        unsigned length = ((data[offset+3] & 3) << 11) | (data[offset+4] << 3) | (data[offset+5] >> 5);
        unsigned header = (data[offset+1] & 1) ? 7 : 9;
        if (length <= header || offset + length > data.size()) return 7;
        unsigned char *payload = data.data() + offset + header;
        unsigned size = length - header, valid = size;
        if (aacDecoder_Fill(decoder, &payload, &size, &valid) != AAC_DEC_OK || valid != 0) return 8;
        if (aacDecoder_DecodeFrame(decoder, block, 8192, 0) != AAC_DEC_OK) return 9;
        auto info = aacDecoder_GetStreamInfo(decoder);
        channels = info->numChannels;
        delay = info->outputDelay;
        frames += info->frameSize;
        pcm.insert(pcm.end(), block, block + info->frameSize * channels);
        offset += length;
    }
    while (pcm.size() < (frames + delay) * channels) {
        if (aacDecoder_DecodeFrame(decoder, block, 8192, AACDEC_FLUSH) != AAC_DEC_OK) return 10;
        auto info = aacDecoder_GetStreamInfo(decoder);
        pcm.insert(pcm.end(), block, block + info->frameSize * channels);
    }
    aacDecoder_Close(decoder);
    FILE *output = fopen(argv[2], "wb");
    if (!output) return 11;
    for (unsigned i = delay * channels; i < (frames + delay) * channels; ++i) {
        float value = static_cast<float>(pcm[i]) / 32768.0f;
        if (fwrite(&value, sizeof(value), 1, output) != 1) return 12;
    }
    fclose(output);
    fprintf(stderr, "frames=%u channels=%u native_output_delay=%u\n", frames, channels, delay);
}
